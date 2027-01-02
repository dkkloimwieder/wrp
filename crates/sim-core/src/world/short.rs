//! Orders that lose units, and what the loss changes.
//!
//! Only a lost unit makes the quantity of a real order smaller. Late goods never do. With
//! short production, each released order that waits for a lost unit gets smaller too, level
//! by level. MRP reads only the present quantities, so it plans each missing unit once.
//!
//! A loss at a sale, a forecast or a planned lot waits as [LostUnits] for the next plan. The
//! rule of [World::share_losses] then says who misses these units:
//!
//! > A need misses a unit because of a loss if the unit comes after the need date, and if it
//! > would come earlier with the lost units in their old place in the line. Each lost unit
//! > counts once at each level, for the first of these needs. A sale and a forecast use their
//! > part up, a released order runs without it, and a planned lot keeps it for the next plan.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use chrono::{Days, NaiveDate};
use mrp_core::{ExtKey, PlannedOrderId, PoolNodeKey, ReqId};
use rust_decimal::Decimal;

use super::{Job, JobOperation, OperationStatus, World, found};
use crate::assign::{Claim, NeedRow, PartsArrival, PegRow};
use crate::engine::PartUse;
use crate::ids::{JobId, NeedKey, PegSupply, SupplyKey, TransferId, WorkRef};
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

/// Lost units of an item at a site that a need misses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LostUnits {
    /// Number of the lost units.
    pub units: Decimal,
    /// Date on which MRP expected them. Absent if nobody knew it.
    pub ready: Option<NaiveDate>,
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

/// Units with the date on which they come, for a part of a line of needs.
type Dated = (NaiveDate, Decimal);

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

/// Takes the first units out of a line.
fn take_first(line: &mut VecDeque<Dated>, quantity: Decimal) -> Result<Vec<Dated>, SimError> {
    let mut rest = quantity;
    let mut rows = Vec::new();
    while rest > Decimal::ZERO
        && let Some((date, units)) = line.front_mut()
    {
        let taken = rest.min(*units);
        rows.push((*date, taken));
        rest = subtract(rest, taken)?;
        *units = subtract(*units, taken)?;
        if units.is_zero() {
            line.pop_front();
        }
    }
    Ok(rows)
}

/// Returns the units that come after a date and later than in the other list.
///
/// Both lists have the same number of units, and each unit has a partner by its place.
fn delayed(mut now: Vec<Dated>, mut without: Vec<Dated>, after: NaiveDate) -> Decimal {
    now.sort_unstable();
    without.sort_unstable();
    let mut partners = without.into_iter();
    let mut partner = partners.next();
    let mut sum = Decimal::ZERO;
    for (date, mut units) in now {
        while units > Decimal::ZERO
            && let Some((other, rest)) = &mut partner
        {
            let both = units.min(*rest);
            if date > after && date > *other {
                sum += both;
            }
            units -= both;
            *rest -= both;
            if rest.is_zero() {
                partner = partners.next();
            }
        }
    }
    sum
}

/// Returns the needs of one node that miss lost units, with their share.
///
/// The needs have the order in which MRP serves them, each one with the units that it gets.
/// The losses are in the order of their dates.
fn shares(
    needs: &[(&NeedRow, Vec<Dated>)],
    mut losses: Vec<LostUnits>,
) -> Result<Vec<(NeedKey, Vec<LostUnits>)>, SimError> {
    // The line of the units as it would be without the loss.
    let mut line: Vec<Dated> = needs.iter().flat_map(|row| row.1.iter().copied()).collect();
    for loss in &losses {
        let date = loss.ready.unwrap_or(NaiveDate::MAX);
        let place = line.iter().position(|row| row.0 > date);
        line.insert(place.unwrap_or(line.len()), (date, loss.units));
    }
    let mut line = VecDeque::from(line);
    let mut found = Vec::new();
    for (need, units) in needs {
        let without = take_first(&mut line, need.quantity)?;
        let mut rest = delayed(units.clone(), without, need.need_date);
        let mut share = Vec::new();
        while rest > Decimal::ZERO
            && let Some(first) = losses.first_mut()
        {
            let units = rest.min(first.units);
            share.push(LostUnits { units, ..*first });
            rest = subtract(rest, units)?;
            first.units = subtract(first.units, units)?;
            if first.units.is_zero() {
                losses.remove(0);
            }
        }
        // Nobody makes a sale or a forecast smaller, but its part of the loss is used up.
        let ends = matches!(need.key, NeedKey::Sale(..) | NeedKey::Other(_));
        if !share.is_empty() && !ends {
            found.push((need.key, share));
        }
    }
    Ok(found)
}

/// Needs of one order for the same item, site and pool, with their open units.
struct SamePart {
    needs: Missing,
    /// Units that the order can have without the lost ones.
    most: Decimal,
}

/// Returns the largest number of units of an order whose parts are enough.
///
/// All needs of the order for one part share its units, because the order can use them at
/// each of its operations. `need` gives the units of a need for some units of the order.
fn units_for(
    limit: Decimal,
    whole: bool,
    parts: &[SamePart],
    need: impl Fn(NeedKey, Decimal) -> Result<Decimal, SimError>,
) -> Result<Decimal, SimError> {
    largest_units(limit, whole, |units| {
        for part in parts {
            // Nothing is left of this part, so the order can have no unit.
            if part.most <= Decimal::ZERO && !units.is_zero() {
                return Ok(false);
            }
            let mut sum = Decimal::ZERO;
            for (key, open) in &part.needs {
                sum = add(sum, need(*key, units)?.min(*open))?;
            }
            if sum > part.most {
                return Ok(false);
            }
        }
        Ok(true)
    })
}

// Returns the new need of each line for these units, grouped as before.
fn new_needs(
    parts: &[SamePart],
    units: Decimal,
    need: impl Fn(NeedKey, Decimal) -> Result<Decimal, SimError>,
) -> Result<Vec<Missing>, SimError> {
    let mut found = Vec::with_capacity(parts.len());
    for part in parts {
        let mut rows = Vec::with_capacity(part.needs.len());
        for (key, open) in &part.needs {
            rows.push((*key, need(*key, units)?.min(*open)));
        }
        found.push(rows);
    }
    Ok(found)
}

fn last_started(job: &Job) -> Option<usize> {
    let started = job
        .operations
        .iter()
        .rposition(|row| row.status != OperationStatus::Waiting || row.before_s != (0, 0));
    let issued = job
        .lines
        .iter()
        .filter(|l| !l.before.is_zero())
        .map(|l| l.operation)
        .max();
    started.max(issued)
}

impl Job {
    fn limit_claims(&mut self, id: JobId, effects: &mut LossEffects, fallen: &mut Fallen) {
        let (total, claimable) = self.after_loss();
        if total < self.facts.promised {
            let supply = SupplyKey::Job(id);
            fallen.push_back((supply, claimable));
            if !self.loss_counted {
                effects.reduced.push(supply);
                self.loss_counted = true;
            }
        }
    }

    // Forecast a candidate size before committing a reduction.
    pub(crate) fn with_units(&self, units: Decimal) -> Result<mrp_core::open_job::Work, SimError> {
        let mut facts = self.facts.clone();
        let lost = subtract(self.units(), units)?;
        if let Some(i) = last_started(self) {
            facts.steps[i].scrap = add(facts.steps[i].scrap, lost)?;
        } else {
            facts.started = units;
        }
        Ok(facts.forecast()?)
    }
}

// Try the same posting that reduce_job would make.
pub(crate) fn job_need(
    job: &Job,
    key: NeedKey,
    units: Decimal,
    needs: &impl PartNeeds,
) -> Result<Decimal, SimError> {
    let NeedKey::JobLine(_, line) = key else {
        unreachable!("{key:?} is not a part of a job")
    };
    let work = job.with_units(units)?;
    part_need(job, line, &work.steps, needs)
}

fn part_need(
    job: &Job,
    index: usize,
    steps: &[mrp_core::open_job::Step],
    needs: &impl PartNeeds,
) -> Result<Decimal, SimError> {
    let line = &job.lines[index];
    if let Some((i, start, part)) = line.stored {
        return Ok((part.balance(start, steps[i].material_input) - line.issued).max(Decimal::ZERO));
    }
    let input = steps[line.operation].units;
    let need = match line.factors {
        Some(part) => part.need(input, needs.is_whole(&line.node.item_id))?,
        None => needs.need(&job.item_source_id, &line.path, &line.node, input)?,
    };
    Ok((need - line.before - line.issued).max(Decimal::ZERO))
}

impl World {
    /// Returns the units that needs miss because of a loss, by item, site and pool.
    pub fn lost(&self) -> BTreeMap<&PoolNodeKey, Decimal> {
        let mut nodes = BTreeMap::new();
        for (key, rows) in &self.lost {
            if let Some(need) = self.assignments.need(*key) {
                let sum: Decimal = rows.iter().map(|row| row.units).sum();
                *nodes.entry(need.node()).or_default() += sum;
            }
        }
        nodes
    }

    fn lost_of(&self, key: NeedKey) -> Decimal {
        let rows = self.lost.get(&key).into_iter().flatten();
        rows.map(|row| row.units).sum()
    }

    pub(super) fn rename_need(&mut self, old: NeedKey, new: NeedKey) {
        self.assignments.rename_need(old, new);
        if let Some(rows) = self.lost.remove(&old) {
            self.lost.insert(new, rows);
        }
    }

    /// Finds the needs of a new plan that miss the lost units.
    ///
    /// The lost units go back to their old place in the line: before the first unit with a
    /// later date. The needs then take the units of this line again, in the order of MRP. A
    /// unit that comes after the need date, and later than the one in its place, is missed
    /// because of the loss. The first needs count until all lost units have a need.
    ///
    /// Units that nobody misses now are forgotten. Newer orders replaced them in time.
    pub(super) fn share_losses(
        &self,
        needs: &[NeedRow],
        pegs: &[PegRow],
    ) -> Result<BTreeMap<NeedKey, Vec<LostUnits>>, SimError> {
        let mut losses = BTreeMap::<&PoolNodeKey, Vec<LostUnits>>::new();
        for (key, rows) in &self.lost {
            // If the need is closed, free units covered it.
            if let Some(need) = self.assignments.need(*key) {
                losses.entry(need.node()).or_default().extend(rows);
            }
        }
        if losses.is_empty() {
            return Ok(BTreeMap::new());
        }
        let mut lines = BTreeMap::<&PoolNodeKey, Vec<&NeedRow>>::new();
        let mut units = BTreeMap::<NeedKey, Vec<Dated>>::new();
        for need in needs.iter().filter(|row| losses.contains_key(&*row.node)) {
            lines.entry(&need.node).or_default().push(need);
            units.insert(need.key, Vec::new());
        }
        for peg in pegs {
            if let Some(rows) = units.get_mut(&peg.need) {
                let date = match peg.supply {
                    PegSupply::Stock => NaiveDate::MIN,
                    PegSupply::Order(_) => peg.ready.unwrap_or(NaiveDate::MAX),
                };
                rows.push((date, peg.quantity));
            }
        }
        let mut found = BTreeMap::new();
        for (node, mut rows) in lines {
            rows.sort_unstable_by_key(|row| (row.rank, row.key));
            let mut needs = Vec::with_capacity(rows.len());
            for need in rows {
                let mut units = units.remove(&need.key).unwrap_or_default();
                units.sort_unstable();
                let mut known = units.iter();
                let known = known.try_fold(Decimal::ZERO, |sum, row| add(sum, row.1))?;
                // Nobody brings the others.
                units.push((NaiveDate::MAX, subtract(need.quantity, known)?));
                units.retain(|row| !row.1.is_zero());
                needs.push((need, units));
            }
            let mut losses = losses.remove(node).unwrap_or_default();
            losses.sort_unstable_by_key(|row| (row.ready.unwrap_or(NaiveDate::MAX), row.units));
            found.extend(shares(&needs, losses)?);
        }
        Ok(found)
    }

    // Keep the forecast of later steps when the loss is exactly as planned.
    // Restarting the percentage product here would round it a second time.
    pub(crate) fn complete_as_planned(
        &mut self,
        id: JobId,
        index: usize,
        short: bool,
        needs: &impl PartNeeds,
    ) -> Result<LossEffects, SimError> {
        let job = found(self.jobs.get_mut(&id), "job", id);
        let step = job.step(index);
        let lost = step.loss.min(job.units());
        let row = &mut job.operations[index];
        row.scrapped = add(row.scrapped, lost)?;
        let post = &mut job.facts.steps[index];
        // The posting includes the built share. The trial pays only for work left.
        post.scrap = subtract(step.material_input, step.output)?;
        post.completed = step.input;
        post.finished = true;
        row.work = Some(mrp_core::open_job::Step {
            open: Decimal::ZERO,
            loss: Decimal::ZERO,
            done: step.units,
            ..step
        });
        let mut effects = LossEffects::default();
        if !lost.is_zero() {
            effects.scrapped.push((id, lost));
            // A policy can promise more than the stored yields deliver.
            if job.quantity + job.facts.built < job.facts.promised {
                let mut fallen = Fallen::new();
                job.limit_claims(id, &mut effects, &mut fallen);
                self.spread(fallen, short, needs, &mut effects)?;
            }
        }
        Ok(effects)
    }

    /// Posts an actual loss, including zero at completion.
    ///
    /// Only a real shortage cuts the last claims.
    /// With short production the orders behind these claims can shrink too.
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
            quantity >= Decimal::ZERO && quantity <= job.units(),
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
        let post = &mut job.facts.steps[operation];
        post.scrap = add(post.scrap, quantity)?;
        post.finished = matches!(row.status, OperationStatus::Done(_));
        if post.finished {
            post.completed = row.work.map_or(post.completed, |step| step.input);
        }
        if !quantity.is_zero() {
            effects.scrapped.push((id, quantity));
        }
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
        lost: Vec<Claim>,
        needs: &impl PartNeeds,
        effects: &mut LossEffects,
        fallen: &mut Fallen,
    ) -> Result<(), SimError> {
        // All parts of an order count together, in the place of its first need.
        let mut orders: Vec<(Option<SupplyKey>, Vec<Claim>)> = Vec::new();
        for claim in lost {
            let order = owner(claim.need);
            match orders
                .iter_mut()
                .find(|row| order.is_some() && row.0 == order)
            {
                Some((_, rows)) => rows.push(claim),
                None => orders.push((order, vec![claim])),
            }
        }
        for (order, rows) in orders {
            let mut missing = Vec::with_capacity(rows.len());
            for Claim {
                need,
                quantity,
                ready,
                ..
            } in rows
            {
                // A forecast never takes units, so it gets no free ones.
                let covered = match need {
                    NeedKey::Other(_) => Decimal::ZERO,
                    _ => self.assignments.cover(&mut self.stock, need, quantity)?,
                };
                let units = subtract(quantity, covered)?;
                if units.is_zero() {
                    continue;
                }
                missing.push((need, units));
                if order.is_none() {
                    let rows = self.lost.entry(need).or_default();
                    match rows.iter_mut().find(|row| row.ready == ready) {
                        Some(row) => row.units = add(row.units, units)?,
                        None => rows.push(LostUnits { units, ready }),
                    }
                }
            }
            if let Some(order) = order {
                effects.changed.push(order);
                self.shorten(order, &missing, needs, effects, fallen)?;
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
        if missing.is_empty() {
            return Ok(());
        }
        let mut parts = BTreeMap::<Arc<PoolNodeKey>, SamePart>::new();
        for key in self.parts_of(order) {
            let need = found(self.assignments.need(key), "need", key);
            let part = parts.entry(need.shared_node()).or_insert(SamePart {
                needs: Vec::new(),
                most: Decimal::ZERO,
            });
            part.needs.push((key, need.open()));
            part.most = add(part.most, need.open())?;
        }
        let mut short = BTreeSet::new();
        for (key, units) in missing {
            let node = found(self.assignments.need(*key), "need", key).shared_node();
            let part = found(parts.get_mut(&node), "part", key);
            part.most = subtract(part.most, *units)?;
            short.insert(node);
        }
        parts.retain(|node, _| short.contains(node));
        let parts: Vec<_> = parts.into_values().collect();
        match order {
            SupplyKey::Job(id) => {
                let job = found(self.jobs.get(&id), "job", id);
                let whole = needs.is_whole(&job.node.item_id);
                let need = |key, units| job_need(job, key, units, needs);
                let units = units_for(job.units(), whole, &parts, need)?;
                let new = new_needs(&parts, units, need)?;
                self.balance(&new)?;
                self.reduce_job(id, units, needs, effects, fallen)
            }
            SupplyKey::Transfer(id) => {
                let row = found(self.ordered.get(&id), "ordered transfer", id);
                let whole = needs.is_whole(&row.node.item_id);
                let need = |key, units| self.transfer_need(id, key, units, needs);
                let units = units_for(row.quantity, whole, &parts, need)?;
                let new = new_needs(&parts, units, need)?;
                self.balance(&new)?;
                self.reduce_transfer(id, units, needs, effects, fallen)
            }
            SupplyKey::Planned(_) | SupplyKey::Purchase(_) => {
                unreachable!("{order:?} has no parts of a real order")
            }
        }
    }

    // The open needs of a real order in the order of its parts.
    fn parts_of(&self, order: SupplyKey) -> Vec<NeedKey> {
        match order {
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
        }
    }

    // Gives the units that one line of a part does not need any more to the other lines of
    // the same part. Give the new need of each line, grouped by part.
    fn balance(&mut self, parts: &[Missing]) -> Result<(), SimError> {
        for lines in parts {
            let mut more = Vec::new();
            let mut less = Vec::new();
            for (key, new) in lines {
                let open = found(self.assignments.need(*key), "need", key).open();
                let there = subtract(open, self.assignments.uncovered(*key)?)?;
                let rest = subtract(there, *new)?;
                if rest > Decimal::ZERO {
                    more.push((*key, rest));
                } else if rest < Decimal::ZERO {
                    less.push((*key, -rest));
                }
            }
            for (to, missing) in &mut less {
                for (from, rest) in &mut more {
                    let units = (*missing).min(*rest);
                    if units > Decimal::ZERO {
                        self.assignments.hand_over(*from, *to, units)?;
                        *missing = subtract(*missing, units)?;
                        *rest = subtract(*rest, units)?;
                    }
                }
            }
        }
        Ok(())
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
            variable: false,
            yield_factor: Decimal::ONE,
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
        let last = last_started(job);
        if lost > Decimal::ZERO {
            if let Some(last) = last {
                // These units already passed an operation.
                let row = &mut job.operations[last];
                row.scrapped = add(row.scrapped, lost)?;
                job.facts.steps[last].scrap = add(job.facts.steps[last].scrap, lost)?;
                effects.scrapped.push((id, lost));
            } else {
                job.start_qty = units;
                job.facts.started = units;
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

    // A smaller loss can raise both the receipt and the next need.
    fn fit_job(
        &mut self,
        id: JobId,
        needs: &impl PartNeeds,
        effects: &mut LossEffects,
        fallen: &mut Fallen,
    ) -> Result<(), SimError> {
        let job = found(self.jobs.get_mut(&id), "job", id);
        job.facts.whole = needs.is_whole(&job.node.item_id);
        let work = job.facts.forecast()?;
        let mut rows = Vec::new();
        for (index, line) in job.lines.iter().enumerate() {
            // A job can take all its parts at the first operation. A later
            // operation can still need more when extra units reach it.
            if line.taken
                && (job.operations[line.operation].status != OperationStatus::Waiting
                    || job.operations[line.operation].work.is_none_or(|old| {
                        old.material_input >= work.steps[line.operation].material_input
                    }))
            {
                continue;
            }
            let need = part_need(job, index, &work.steps, needs)?;
            if line.taken {
                if !need.is_zero() {
                    self.assignments.reopen(
                        NeedKey::JobLine(id, index),
                        line.node.clone(),
                        line.need_date,
                        need,
                    );
                    rows.push((index, need));
                }
            } else if need != line.needed {
                rows.push((index, need));
            }
        }
        for &(i, _) in &rows {
            job.lines[i].taken = false;
        }
        job.limit_claims(id, effects, fallen);
        job.set_work(work);
        for (index, need) in rows {
            effects.freed.extend(self.change_need(id, index, need)?);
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

    // ---- The release ----

    /// Returns the orders that miss lost units since the last plan, by their first such need.
    ///
    /// The list has jobs, ordered transfers and planned lots.
    pub fn orders_behind_losses(&self) -> Vec<SupplyKey> {
        let mut first = BTreeMap::<SupplyKey, ReqId>::new();
        for key in self.lost.keys() {
            let order = match key {
                NeedKey::PlannedLine(id, _) => Some(SupplyKey::Planned(*id)),
                key => owner(*key),
            };
            if let Some((order, need)) = order.zip(self.assignments.need(*key)) {
                let rank = first.entry(order).or_insert(need.rank());
                *rank = need.rank().min(*rank);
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
        // Units that come too late, and those of them that are lost.
        let mut parts = BTreeMap::<&PoolNodeKey, (SamePart, Decimal)>::new();
        for line in &lot.lines {
            let key = NeedKey::PlannedLine(id, line.requirement);
            let (late, lost) = (self.late_units(key)?, self.lost_of(key));
            if late > lost || self.assignments.uncovered(key)? > Decimal::ZERO {
                return Ok(false);
            }
            let (part, missing) = parts.entry(&line.node).or_insert_with(|| {
                let part = SamePart {
                    needs: Vec::new(),
                    most: Decimal::ZERO,
                };
                (part, Decimal::ZERO)
            });
            part.needs.push((key, line.quantity));
            part.most = add(part.most, line.quantity)?;
            *missing = add(*missing, late)?;
        }
        let mut short = Vec::new();
        for (node, (mut part, missing)) in parts {
            let free = self.assignments.spare(&self.stock, node)?;
            let missing = subtract(missing, missing.min(free))?;
            if missing > Decimal::ZERO {
                part.most = subtract(part.most, missing)?;
                short.push(part);
            }
        }
        let whole = needs.is_whole(&lot.node.item_id);
        let units = units_for(lot.start_qty, whole, &short, |key, units| {
            let NeedKey::PlannedLine(_, requirement) = key else {
                unreachable!("{key:?} is not a part of a planned lot")
            };
            let line = found(lot.line(requirement), "part", key);
            needs.need(&lot.item_source_id, &line.path, &line.node, units)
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
    /// This uses up the lost units, so no other order gets smaller for them. If the order gets
    /// smaller, its own units are lost one level higher. Nothing happens if the order is not
    /// there any more.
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
        let mut missing = Vec::new();
        let parts = self.parts_of(order);
        let before = self.assignments.arrival(&parts)?;
        for key in parts {
            let units = self.lost_of(key).min(self.late_units(key)?);
            self.lost.remove(&key);
            if units.is_zero() {
                continue;
            }
            if effects.changed.is_empty() {
                effects.changed.push(order);
            }
            self.assignments.drop_late(key, units)?;
            let covered = self.assignments.cover(&mut self.stock, key, units)?;
            let units = subtract(units, covered)?;
            if units > Decimal::ZERO {
                missing.push((key, units));
            }
        }
        let mut fallen = Fallen::new();
        self.shorten(order, &missing, needs, &mut effects, &mut fallen)?;
        if !effects.changed.is_empty() {
            self.end_delay(order, before)?;
        }
        self.spread(fallen, true, needs, &mut effects)?;
        Ok(effects)
    }

    // An order that does not wait for its late lost parts any more brings its units earlier
    // than in the plan. The orders above it then see their lost units in time again, so the
    // loss can go on to the next level.
    //
    // If other parts are still late, the units come earlier only by the days that the last
    // part comes earlier. The real orders above follow in the same way.
    fn end_delay(&mut self, order: SupplyKey, before: PartsArrival) -> Result<(), SimError> {
        let mut orders = VecDeque::from([(order, before)]);
        while let Some((order, before)) = orders.pop_front() {
            let after = self.assignments.arrival(&self.parts_of(order))?;
            let days = if !before.late {
                continue;
            } else if !after.late {
                None
            } else {
                let dates = before.last.zip(after.last);
                let days = dates.map_or(0, |(before, after)| (before - after).num_days());
                match u64::try_from(days) {
                    Ok(days) if days > 0 => Some(Days::new(days)),
                    _ => continue,
                }
            };
            let above = self.assignments.claims(order).iter();
            let above: BTreeSet<_> = above.filter_map(|claim| owner(claim.need)).collect();
            for order in above {
                let before = self.assignments.arrival(&self.parts_of(order))?;
                orders.push_back((order, before));
            }
            self.assignments.hasten(order, days);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Units with the day on which they come. Day 0 is stock.
    type Units = &'static [(u32, i64)];

    /// Needs, lost units and the missing units of each need.
    type Case = (&'static [(u32, Units)], Units, &'static [i64]);

    fn day(number: u32) -> NaiveDate {
        NaiveDate::from_num_days_from_ce_opt(730_000 + i32::try_from(number).unwrap_or(0))
            .unwrap_or(NaiveDate::MAX)
    }

    /// Give the last day and the units of each need, and the lost units. A need with the last
    /// day 0 is a forecast for day 5. Returns the missing units of each need.
    fn missing(rows: &[(u32, Units)], losses: Units) -> Result<Vec<i64>, SimError> {
        let node = Arc::new(PoolNodeKey {
            item_id: ExtKey("motor".into()),
            site_location_id: ExtKey("site".into()),
            demand_pool_id: ExtKey("pool".into()),
        });
        let mut needs = Vec::new();
        for (number, (last, units)) in (0..).zip(rows) {
            let rank = ReqId(number);
            let need = NeedRow {
                key: match last {
                    0 => NeedKey::Other(rank),
                    _ => NeedKey::PlannedLine(PlannedOrderId(number), rank),
                },
                node: node.clone(),
                rank,
                need_date: day(if *last == 0 { 5 } else { *last }),
                quantity: units.iter().map(|row| Decimal::from(row.1)).sum(),
            };
            needs.push(need);
        }
        let dated = |units: Units| -> Vec<Dated> {
            let rows = units.iter();
            rows.map(|row| (day(row.0), row.1.into())).collect()
        };
        let lines: Vec<_> = needs
            .iter()
            .zip(rows)
            .map(|(need, row)| (need, dated(row.1)))
            .collect();
        let losses = dated(losses).into_iter().map(|(date, units)| LostUnits {
            units,
            ready: Some(date),
        });
        let found: BTreeMap<_, _> = shares(&lines, losses.collect())?.into_iter().collect();
        let of = |need: &NeedRow| -> Decimal {
            let rows = found.get(&need.key).into_iter().flatten();
            rows.map(|row| row.units).sum()
        };
        Ok(needs
            .iter()
            .map(|need| i64::try_from(of(need)).unwrap_or(-1))
            .collect())
    }

    #[test]
    fn a_need_misses_the_units_that_come_later_than_without_the_loss() -> Result<(), SimError> {
        let cases: [Case; 10] = [
            // Units of an older job come late, and the next lot gets the new ones.
            (
                &[(12, &[(11, 98), (14, 2)]), (14, &[(14, 98), (20, 2)])],
                &[(11, 2)],
                &[2, 0],
            ),
            // A planned lot moved to the first need and comes in time.
            (
                &[(12, &[(11, 98), (12, 2)]), (14, &[(12, 98), (20, 2)])],
                &[(11, 2)],
                &[0, 2],
            ),
            // The new units come in time.
            (&[(12, &[(11, 98), (12, 2)])], &[(11, 2)], &[0]),
            // A forecast uses the loss up. The next need gets the same units as without it.
            (&[(0, &[(20, 30)]), (9, &[(20, 2)])], &[(5, 30)], &[0, 0]),
            (
                &[(0, &[(4, 28), (8, 2)]), (9, &[(20, 2)])],
                &[(4, 3)],
                &[0, 1],
            ),
            // The first need waits for its own late job. The second one lost units.
            (
                &[(3, &[(5, 100)]), (12, &[(11, 98), (20, 2)])],
                &[(11, 2)],
                &[0, 2],
            ),
            // The rest of the lost job is late too. The lost units still come later than it.
            (&[(3, &[(11, 98), (20, 2)])], &[(11, 2)], &[2]),
            // Two losses, and one need that misses more than one of them.
            (
                &[(12, &[(11, 95), (20, 5)]), (14, &[(20, 100)])],
                &[(10, 2), (11, 3)],
                &[5, 0],
            ),
            // The need misses more units than the factory lost.
            (&[(12, &[(11, 10), (20, 90)])], &[(11, 2)], &[2]),
            (&[(12, &[(11, 100)])], &[], &[0]),
        ];
        for (rows, losses, expected) in cases {
            assert_eq!(
                missing(rows, losses)?,
                expected,
                "{rows:?} without {losses:?}"
            );
        }
        Ok(())
    }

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
