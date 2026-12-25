//! Orders that lose units, and what the loss changes.
//!
//! Only a lost unit makes the quantity of a real order smaller. Late goods never do. With
//! short production, each released order that waits for a lost unit gets smaller too, level
//! by level. A loss at a sale, a forecast or a planned lot waits as [LostUnits] for the next
//! plan. MRP reads only the present quantities, so it plans each missing unit once.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use mrp_core::{ExtKey, PlannedOrderId, PoolNodeKey, ReqId};
use rust_decimal::Decimal;

use super::{Job, JobOperation, OperationStatus, World, found};
use crate::engine::PartUse;
use crate::ids::{JobId, NeedKey, SupplyKey, TransferId, WorkRef};
use crate::stock::{add, subtract};
use crate::{SimError, error};

/// Decimal places of an order of an item without whole units.
const PLACES: u32 = 6;

/// The needs of an order with fewer units than planned.
///
/// Only the planner knows the BOM. The rule is the one of MRP, with one rounding for each
/// line. More units never need fewer parts.
pub trait PartNeeds {
    /// Returns the units of a part that some started units of a make source need.
    ///
    /// The path has the BOM line keys from the product to the part.
    ///
    /// # Errors
    ///
    /// Any error ends the trial.
    fn need(
        &self,
        source: &ExtKey,
        path: &[Arc<str>],
        part: &PoolNodeKey,
        units: Decimal,
    ) -> Result<Decimal, SimError>;

    /// Whether the quantities of an item are whole numbers.
    fn is_whole(&self, item: &ExtKey) -> bool;
}

/// Lost units of an item at a site that no newer order replaced until now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LostUnits {
    /// Units that an order above can still miss.
    pub units: Decimal,
    /// Number of the last real order at the time of the loss. Only later orders replace
    /// these units.
    pub after: u64,
}

impl LostUnits {
    fn is_replaced_by(&self, order: SupplyKey) -> bool {
        match order {
            SupplyKey::Planned(_) => true,
            SupplyKey::Purchase(id) => id.0 > self.after,
            SupplyKey::Job(id) => id.0 > self.after,
            SupplyKey::Transfer(id) => id.0 > self.after,
        }
    }
}

/// What a loss of units changed in the factory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LossEffects {
    /// Jobs with their scrapped units.
    pub scrapped: Vec<(JobId, Decimal)>,
    /// Orders whose good units fell for the first time.
    pub reduced: Vec<SupplyKey>,
    /// Orders that need fewer parts or got other ones. Perhaps they can start now.
    pub changed: Vec<SupplyKey>,
    /// Orders that ended before their start.
    pub canceled: Vec<SupplyKey>,
    /// Started jobs without units and without a running operation. They must close.
    pub empty: Vec<JobId>,
    /// Item, site and pool of units that became free.
    pub freed: Vec<Arc<PoolNodeKey>>,
}

/// Needs with the units that nobody brings any more.
type Missing = Vec<(NeedKey, Decimal)>;

/// Orders whose quantity fell, with the units that they still bring.
type Fallen = VecDeque<(SupplyKey, Decimal)>;

/// Returns the largest number of units from zero to the limit that fits.
///
/// If a number fits, each smaller one must fit too. Zero always fits. The answer is a whole
/// number for a whole item, and else a number with six decimal places. The limit itself can
/// have more places.
pub(crate) fn largest_units(
    limit: Decimal,
    whole: bool,
    mut fits: impl FnMut(Decimal) -> Result<bool, SimError>,
) -> Result<Decimal, SimError> {
    if fits(limit)? {
        return Ok(limit);
    }
    let scale = if whole { 0 } else { PLACES };
    let mut grid = limit.trunc_with_scale(scale);
    grid.rescale(scale);
    if grid.scale() != scale {
        return Err(error::arithmetic_overflow("number of units"));
    }
    let at = |steps| Decimal::from_i128_with_scale(steps, scale);
    // The lower number fits. The higher one does not fit or is above the limit.
    let (mut low, mut high) = (0, grid.mantissa() + 1);
    while high - low > 1 {
        let middle = low + (high - low) / 2;
        if fits(at(middle))? {
            low = middle;
        } else {
            high = middle;
        }
    }
    Ok(at(low).normalize())
}

/// Returns the real order that has a need.
fn owner(need: NeedKey) -> Option<SupplyKey> {
    match need {
        NeedKey::JobLine(id, _) => Some(SupplyKey::Job(id)),
        NeedKey::Transfer(id, _) => Some(SupplyKey::Transfer(id)),
        NeedKey::PlannedLine(..)
        | NeedKey::PlannedTransfer(..)
        | NeedKey::Sale(..)
        | NeedKey::Other(_) => None,
    }
}

impl World {
    /// Returns the lost units that no newer order replaced until now, oldest first.
    pub fn lost(&self) -> &BTreeMap<Arc<PoolNodeKey>, Vec<LostUnits>> {
        &self.lost
    }

    fn lost_at(&self, node: &PoolNodeKey) -> Decimal {
        let rows = self.lost.get(node).into_iter().flatten();
        rows.map(|row| row.units).sum()
    }

    /// Scraps units of a job at the end of one of its operations.
    ///
    /// The parts that the job has not taken follow the units that are left. The planned loss
    /// is used first, so the good units fall only below it. The last claims on the job then
    /// lose their units. With `short`, the orders behind these claims get smaller too.
    ///
    /// # Errors
    ///
    /// Returns the errors of `needs`, or an error if a sum is too large.
    ///
    /// # Panics
    ///
    /// Panics if the job has fewer units or if the operation has not started.
    pub fn scrap(
        &mut self,
        id: JobId,
        operation: usize,
        quantity: Decimal,
        short: bool,
        needs: &impl PartNeeds,
    ) -> Result<LossEffects, SimError> {
        let job = found(self.jobs.get_mut(&id), "job", id);
        assert!(
            quantity > Decimal::ZERO && quantity <= job.units(),
            "{id:?} cannot lose {quantity} of {} units",
            job.units()
        );
        let row = found(job.operations.get_mut(operation), "operation", operation);
        assert!(
            row.status != OperationStatus::Waiting,
            "operation {operation} of {id:?} loses units before its start"
        );
        row.scrapped = add(row.scrapped, quantity)?;
        let mut effects = LossEffects::default();
        effects.scrapped.push((id, quantity));
        let mut fallen = Fallen::new();
        self.fit_job(id, needs, &mut effects, &mut fallen)?;
        self.spread(fallen, short, needs, &mut effects)?;
        Ok(effects)
    }

    /// Lets a job run with fewer units, because its parts allow no more.
    ///
    /// Before the first operation, fewer units start. Later, the other units are scrap. The
    /// orders above follow the rule of short production.
    ///
    /// # Errors
    ///
    /// Returns the errors of `needs`, or an error if a sum is too large.
    ///
    /// # Panics
    ///
    /// Panics if the job does not exist or has fewer units.
    pub fn reduce(
        &mut self,
        id: JobId,
        units: Decimal,
        needs: &impl PartNeeds,
    ) -> Result<LossEffects, SimError> {
        let mut effects = LossEffects::default();
        let mut fallen = Fallen::new();
        self.reduce_job(id, units, needs, &mut effects, &mut fallen)?;
        self.spread(fallen, true, needs, &mut effects)?;
        Ok(effects)
    }

    // The BOM has no cycle, so each step goes up and the list ends.
    fn spread(
        &mut self,
        mut fallen: Fallen,
        short: bool,
        needs: &impl PartNeeds,
        effects: &mut LossEffects,
    ) -> Result<(), SimError> {
        while let Some((supply, units)) = fallen.pop_front() {
            let lost = self.assignments.cut(supply, units)?;
            if short {
                self.miss(lost, needs, effects, &mut fallen)?;
            }
        }
        Ok(())
    }

    // Gives free stock to needs that lost their units, and then makes their orders smaller.
    fn miss(
        &mut self,
        lost: Missing,
        needs: &impl PartNeeds,
        effects: &mut LossEffects,
        fallen: &mut Fallen,
    ) -> Result<(), SimError> {
        // All parts of an order count together, in the place of its first need.
        let mut orders: Vec<(Option<SupplyKey>, Missing)> = Vec::new();
        for (key, units) in lost {
            let order = owner(key);
            match orders
                .iter_mut()
                .find(|row| order.is_some() && row.0 == order)
            {
                Some((_, rows)) => rows.push((key, units)),
                None => orders.push((order, vec![(key, units)])),
            }
        }
        for (order, rows) in orders {
            let mut missing = Vec::with_capacity(rows.len());
            for (key, units) in rows {
                // A forecast never takes units, so it gets no free ones.
                let covered = match key {
                    NeedKey::Other(_) => Decimal::ZERO,
                    _ => self.assignments.cover(&mut self.stock, key, units)?,
                };
                let units = subtract(units, covered)?;
                if units > Decimal::ZERO {
                    missing.push((key, units));
                }
            }
            match order {
                Some(order) => {
                    effects.changed.push(order);
                    self.shorten(order, &missing, needs, effects, fallen)?;
                }
                None => {
                    for (key, units) in missing {
                        let node = found(self.assignments.need(key), "need", key).shared_node();
                        self.count_lost(node, units)?;
                    }
                }
            }
        }
        Ok(())
    }

    // Makes an order so small that its parts are enough without these missing units. The
    // order still waits for units that are late for another reason.
    fn shorten(
        &mut self,
        order: SupplyKey,
        missing: &[(NeedKey, Decimal)],
        needs: &impl PartNeeds,
        effects: &mut LossEffects,
        fallen: &mut Fallen,
    ) -> Result<(), SimError> {
        let mut most = Vec::with_capacity(missing.len());
        for (key, units) in missing {
            let need = found(self.assignments.need(*key), "need", key);
            most.push((*key, subtract(need.open(), *units)?));
        }
        if most.is_empty() {
            return Ok(());
        }
        match order {
            SupplyKey::Job(id) => {
                let job = found(self.jobs.get(&id), "job", id);
                let whole = needs.is_whole(&job.node.item_id);
                let units = largest_units(job.units(), whole, |units| {
                    for (key, most) in &most {
                        let NeedKey::JobLine(_, line) = key else {
                            continue;
                        };
                        let line = &job.lines[*line];
                        let source = &job.item_source_id;
                        if needs.need(source, &line.path, &line.node, units)? > *most {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                })?;
                self.reduce_job(id, units, needs, effects, fallen)
            }
            SupplyKey::Transfer(id) => {
                let row = found(self.ordered.get(&id), "ordered transfer", id);
                let whole = needs.is_whole(&row.node.item_id);
                let units = largest_units(row.quantity, whole, |units| {
                    for (key, most) in &most {
                        if self.transfer_need(id, *key, units, needs)? > *most {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                })?;
                self.reduce_transfer(id, units, needs, effects, fallen)
            }
            SupplyKey::Planned(_) | SupplyKey::Purchase(_) => {
                unreachable!("{order:?} has no parts of a real order")
            }
        }
    }

    // An item that is a phantom at the origin leaves as its parts. Only the plan knows them,
    // so their present need gives the ratio.
    fn transfer_need(
        &self,
        id: TransferId,
        key: NeedKey,
        units: Decimal,
        needs: &impl PartNeeds,
    ) -> Result<Decimal, SimError> {
        let row = found(self.ordered.get(&id), "ordered transfer", id);
        let need = found(self.assignments.need(key), "need", key);
        if need.node().item_id == row.node.item_id {
            return Ok(units);
        }
        let part = PartUse {
            numerator: need.open(),
            denominator: row.quantity,
            allowance: Decimal::ZERO,
        };
        part.need(units, needs.is_whole(&need.node().item_id))
    }

    fn reduce_transfer(
        &mut self,
        id: TransferId,
        units: Decimal,
        needs: &impl PartNeeds,
        effects: &mut LossEffects,
        fallen: &mut Fallen,
    ) -> Result<(), SimError> {
        let row = found(self.ordered.get(&id), "ordered transfer", id);
        if units >= row.quantity {
            return Ok(());
        }
        let mut parts = Vec::new();
        for (key, _) in self.assignments.of_transfer(id) {
            parts.push((key, self.transfer_need(id, key, units, needs)?));
        }
        for (key, need) in parts {
            let node = found(self.assignments.need(key), "need", key).shared_node();
            let free = self.stock.balance(&node).free();
            self.assignments.resize(&mut self.stock, key, need)?;
            if self.stock.balance(&node).free() > free {
                effects.freed.push(node);
            }
        }
        let row = found(self.ordered.get_mut(&id), "ordered transfer", id);
        row.quantity = units;
        let supply = SupplyKey::Transfer(id);
        if !std::mem::replace(&mut row.reduced, true) {
            effects.reduced.push(supply);
        }
        if units.is_zero() {
            self.ordered.remove(&id);
            effects.canceled.push(supply);
        }
        fallen.push_back((supply, units));
        Ok(())
    }

    fn reduce_job(
        &mut self,
        id: JobId,
        units: Decimal,
        needs: &impl PartNeeds,
        effects: &mut LossEffects,
        fallen: &mut Fallen,
    ) -> Result<(), SimError> {
        let job = found(self.jobs.get_mut(&id), "job", id);
        let lost = subtract(job.units(), units)?;
        assert!(
            units >= Decimal::ZERO && lost >= Decimal::ZERO,
            "{id:?} has fewer than {units} units"
        );
        let started = |row: &JobOperation| row.status != OperationStatus::Waiting;
        let last = job.operations.iter().rposition(started);
        if lost > Decimal::ZERO {
            if let Some(last) = last {
                // These units already passed an operation.
                let row = &mut job.operations[last];
                row.scrapped = add(row.scrapped, lost)?;
                effects.scrapped.push((id, lost));
            } else {
                job.start_qty = units;
            }
        }
        let runs = last
            .is_some_and(|last| matches!(job.operations[last].status, OperationStatus::Running(_)));
        self.fit_job(id, needs, effects, fallen)?;
        if units.is_zero() {
            if last.is_none() {
                let job = found(self.jobs.remove(&id), "job", id);
                self.leave_queues(id, &job);
                effects.canceled.push(SupplyKey::Job(id));
            } else if !runs {
                effects.empty.push(id);
            }
        }
        Ok(())
    }

    // Lowers the need of each part that the job has not taken to the units in work, and
    // the good units too.
    fn fit_job(
        &mut self,
        id: JobId,
        needs: &impl PartNeeds,
        effects: &mut LossEffects,
        fallen: &mut Fallen,
    ) -> Result<(), SimError> {
        let job = found(self.jobs.get(&id), "job", id);
        let units = job.units();
        let mut rows = Vec::new();
        for (index, line) in job.lines.iter().enumerate().filter(|(_, line)| !line.taken) {
            let need = needs.need(&job.item_source_id, &line.path, &line.node, units)?;
            if need < line.needed {
                rows.push((index, need));
            }
        }
        for (index, need) in rows {
            effects.freed.extend(self.change_need(id, index, need)?);
        }
        let job = found(self.jobs.get_mut(&id), "job", id);
        if units < job.quantity {
            job.quantity = units;
            let supply = SupplyKey::Job(id);
            if !std::mem::replace(&mut job.reduced, true) {
                effects.reduced.push(supply);
            }
            fallen.push_back((supply, units));
        }
        Ok(())
    }

    /// Changes the need of a part as [Self::set_needed] does. Returns its place if units
    /// became free.
    ///
    /// # Errors
    ///
    /// Returns an error if a sum is too large.
    ///
    /// # Panics
    ///
    /// Panics as [Self::set_needed] does.
    pub fn change_need(
        &mut self,
        id: JobId,
        line: usize,
        quantity: Decimal,
    ) -> Result<Option<Arc<PoolNodeKey>>, SimError> {
        let job = found(self.jobs.get(&id), "job", id);
        let node = found(job.lines.get(line), "part of the job at", line);
        let node = node.node.clone();
        let free = self.stock.balance(&node).free();
        self.set_needed(id, line, quantity)?;
        let more = self.stock.balance(&node).free() > free;
        Ok(more.then_some(node))
    }

    /// Whether a job finds these units of its parts now, reserved for it or free.
    ///
    /// Each entry has the position of the part and its units. They can be more than planned.
    ///
    /// # Errors
    ///
    /// Returns an error if a sum is too large.
    ///
    /// # Panics
    ///
    /// Panics if the job has taken one of the parts.
    pub fn covers(&self, id: JobId, parts: &[(usize, Decimal)]) -> Result<bool, SimError> {
        let parts = parts.iter();
        let parts: Vec<_> = parts
            .map(|(line, units)| (NeedKey::JobLine(id, *line), *units))
            .collect();
        self.assignments.covers(&self.stock, &parts)
    }

    // Takes the waiting operations of a closed job out of every queue.
    pub(super) fn leave_queues(&mut self, id: JobId, job: &Job) {
        let waits = |row: &JobOperation| row.status == OperationStatus::Waiting;
        if job.operations.iter().any(waits) {
            let queues = self.stations.values_mut().map(|station| &mut station.queue);
            for queue in queues.chain([&mut self.without_station]) {
                queue.retain(|entry| entry.work != WorkRef::Job(id));
            }
        }
    }

    // ---- Lost units without an order that can get smaller ----

    fn count_lost(&mut self, node: Arc<PoolNodeKey>, units: Decimal) -> Result<(), SimError> {
        let after = self.counters.order;
        let rows = self.lost.entry(node).or_default();
        match rows.last_mut().filter(|row| row.after == after) {
            Some(row) => row.units = add(row.units, units)?,
            None => rows.push(LostUnits { units, after }),
        }
        Ok(())
    }

    // Uses up lost units, the oldest first. The filter chooses the rows.
    fn lower_lost(
        &mut self,
        node: &PoolNodeKey,
        quantity: Decimal,
        counts: impl Fn(&LostUnits) -> bool,
    ) -> Result<(), SimError> {
        let Some(rows) = self.lost.get_mut(node) else {
            return Ok(());
        };
        let mut rest = quantity;
        for row in rows.iter_mut().filter(|row| counts(row)) {
            let units = rest.min(row.units);
            row.units = subtract(row.units, units)?;
            rest = subtract(rest, units)?;
        }
        rows.retain(|row| !row.units.is_zero());
        if rows.is_empty() {
            self.lost.remove(node);
        }
        Ok(())
    }

    /// Usable goods of a newer order replace the lost units.
    pub(super) fn replace_lost(
        &mut self,
        supply: SupplyKey,
        node: &PoolNodeKey,
        quantity: Decimal,
    ) -> Result<(), SimError> {
        self.lower_lost(node, quantity, |row| row.is_replaced_by(supply))
    }

    /// Counts the lost units again after a plan.
    ///
    /// MRP serves the needs by date, first from stock, then from real orders and then from new
    /// lots. So the first units of newer orders replace the lost ones. If they come in time,
    /// or if nobody needs them, the loss delays no order. The sum never grows here.
    pub(super) fn count_lost_again(&mut self) -> Result<(), SimError> {
        if self.lost.is_empty() {
            return Ok(());
        }
        let mut claims = BTreeMap::<&PoolNodeKey, Vec<_>>::new();
        for (supply, rows) in self.assignments.coming() {
            for claim in rows {
                let need = found(self.assignments.need(claim.need), "need", claim.need);
                if self.lost.contains_key(need.node()) {
                    let row = (claim.rank, claim.need, supply, claim.late, claim.quantity);
                    claims.entry(need.node()).or_default().push(row);
                }
            }
        }
        for (node, rows) in &mut self.lost {
            let mut claims = claims.remove(&**node).unwrap_or_default();
            claims.sort_unstable();
            for row in rows.iter_mut() {
                let (mut rest, mut late) = (row.units, Decimal::ZERO);
                let newer = claims.iter_mut();
                for claim in newer.filter(|claim| row.is_replaced_by(claim.2)) {
                    let units = rest.min(claim.4);
                    claim.4 = subtract(claim.4, units)?;
                    rest = subtract(rest, units)?;
                    if claim.3 {
                        late = add(late, units)?;
                    }
                }
                row.units = late;
            }
            rows.retain(|row| !row.units.is_zero());
        }
        self.lost.retain(|_, rows| !rows.is_empty());
        Ok(())
    }

    /// Returns the orders with late units of an item that lost some, by the first of these needs.
    ///
    /// The list has jobs, ordered transfers and planned lots. A loss can stop any of them,
    /// also if MRP gave it units of another order.
    pub fn orders_behind_losses(&self) -> Vec<SupplyKey> {
        if self.lost.is_empty() {
            return Vec::new();
        }
        let mut first = BTreeMap::<SupplyKey, ReqId>::new();
        for claim in self.assignments.coming().flat_map(|(_, rows)| rows) {
            let order = match claim.need {
                NeedKey::PlannedLine(id, _) => Some(SupplyKey::Planned(id)),
                key => owner(key),
            };
            let Some(order) = order.filter(|_| claim.late) else {
                continue;
            };
            let need = found(self.assignments.need(claim.need), "need", claim.need);
            if self.lost.contains_key(need.node()) {
                let rank = first.entry(order).or_insert(claim.rank);
                *rank = claim.rank.min(*rank);
            }
        }
        let mut orders: Vec<_> = first.into_iter().map(|(key, rank)| (rank, key)).collect();
        orders.sort_unstable();
        orders.into_iter().map(|(_, key)| key).collect()
    }

    /// Whether a planned lot misses only lost units and can start with some of its units.
    ///
    /// # Errors
    ///
    /// Returns the errors of `needs`, or an error if a sum is too large.
    ///
    /// # Panics
    ///
    /// Panics if the plan has no such lot.
    pub fn can_start_short(
        &self,
        id: PlannedOrderId,
        needs: &impl PartNeeds,
    ) -> Result<bool, SimError> {
        let lot = found(self.lots.get(&id), "planned lot", id);
        let mut lost = BTreeMap::new();
        let mut free = BTreeMap::new();
        let mut most = Vec::new();
        for line in &lot.lines {
            let key = NeedKey::PlannedLine(id, line.requirement);
            if self.assignments.uncovered(key)? > Decimal::ZERO {
                return Ok(false);
            }
            let late = self.late_units(key)?;
            let lost = lost
                .entry(&line.node)
                .or_insert_with(|| self.lost_at(&line.node));
            if late > *lost {
                return Ok(false);
            }
            *lost = subtract(*lost, late)?;
            let free = free
                .entry(&line.node)
                .or_insert_with(|| self.stock.balance(&line.node).free());
            let covered = late.min(*free);
            *free = subtract(*free, covered)?;
            let there = subtract(line.quantity, subtract(late, covered)?)?;
            if there < line.quantity {
                most.push((line, there));
            }
        }
        let whole = needs.is_whole(&lot.node.item_id);
        let units = largest_units(lot.start_qty, whole, |units| {
            for (line, there) in &most {
                let need = needs.need(&lot.item_source_id, &line.path, &line.node, units)?;
                if need > *there {
                    return Ok(false);
                }
            }
            Ok(true)
        })?;
        Ok(units > Decimal::ZERO)
    }

    fn late_units(&self, key: NeedKey) -> Result<Decimal, SimError> {
        let claims = self.assignments.claims_of(key);
        let mut late = claims.filter(|(_, claim)| claim.late);
        late.try_fold(Decimal::ZERO, |sum, (_, claim)| add(sum, claim.quantity))
    }

    /// Lets a real order run without the lost units that come too late for it.
    ///
    /// This uses up the lost units, so the next plan does not make another order smaller
    /// for them. If the order gets smaller, its own units are lost one level higher.
    /// Nothing happens if the order is not there any more.
    ///
    /// # Errors
    ///
    /// Returns the errors of `needs`, or an error if a sum is too large.
    pub fn leave_out_losses(
        &mut self,
        order: SupplyKey,
        needs: &impl PartNeeds,
    ) -> Result<LossEffects, SimError> {
        let mut effects = LossEffects::default();
        let parts: Vec<_> = match order {
            SupplyKey::Job(id) => {
                let lines = self.jobs.get(&id).map(|job| job.lines.iter().enumerate());
                let open = lines.into_iter().flatten().filter(|(_, line)| !line.taken);
                open.map(|(line, _)| NeedKey::JobLine(id, line)).collect()
            }
            SupplyKey::Transfer(id) => {
                let needs = self.assignments.of_transfer(id).into_iter();
                needs.map(|(key, _)| key).collect()
            }
            SupplyKey::Planned(_) | SupplyKey::Purchase(_) => Vec::new(),
        };
        let mut rows = Vec::with_capacity(parts.len());
        for key in parts {
            let need = found(self.assignments.need(key), "need", key);
            rows.push((need.rank(), key, need.shared_node()));
        }
        rows.sort_unstable();
        let mut missing = Vec::new();
        for (_, key, node) in rows {
            let units = self.late_units(key)?.min(self.lost_at(&node));
            if units.is_zero() {
                continue;
            }
            if effects.changed.is_empty() {
                effects.changed.push(order);
            }
            self.lower_lost(&node, units, |_| true)?;
            self.assignments.drop_late(key, units)?;
            let covered = self.assignments.cover(&mut self.stock, key, units)?;
            let units = subtract(units, covered)?;
            if units > Decimal::ZERO {
                missing.push((key, units));
            }
        }
        let mut fallen = Fallen::new();
        self.shorten(order, &missing, needs, &mut effects, &mut fallen)?;
        self.spread(fallen, true, needs, &mut effects)?;
        Ok(effects)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_largest_number_that_fits_is_on_the_grid_of_the_item() -> Result<(), SimError> {
        let number = |text: &str| text.parse::<Decimal>().unwrap_or_default();
        for (limit, whole, most, answer) in [
            ("100", true, "98.5", "98"),
            ("100", true, "100", "100"),
            ("100", true, "0.9", "0"),
            ("0", true, "0", "0"),
            ("1", true, "0.5", "0"),
            ("100", false, "98.5", "98.5"),
            ("100", false, "33.3333333", "33.333333"),
            ("0.0000025", false, "0.0000022", "0.000002"),
            ("0.0000025", false, "9", "0.0000025"),
        ] {
            let mut calls = 0;
            let found = largest_units(number(limit), whole, |units| {
                calls += 1;
                assert!(units <= number(limit));
                Ok(units <= number(most))
            })?;
            assert_eq!(found, number(answer), "{most} of {limit}");
            assert!(calls < 40);
        }
        Ok(())
    }
}
