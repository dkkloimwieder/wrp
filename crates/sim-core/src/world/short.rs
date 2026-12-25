//! Orders that lose units, and what the loss changes.
//!
//! Only a lost unit makes the quantity of a real order smaller. Late goods never do.

use std::sync::Arc;

use mrp_core::{ExtKey, PoolNodeKey};
use rust_decimal::Decimal;

use super::{Job, JobOperation, OperationStatus, World, found};
use crate::SimError;
use crate::ids::{JobId, SupplyKey, WorkRef};
use crate::stock::add;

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
}

/// What a loss of units changed in the factory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LossEffects {
    /// Orders whose good units fell for the first time.
    pub reduced: Vec<SupplyKey>,
    /// Item, site and pool of units that became free.
    pub freed: Vec<Arc<PoolNodeKey>>,
}

impl World {
    /// Scraps units of a job at the end of one of its operations.
    ///
    /// The parts that the job has not taken follow the units that are left. The planned loss
    /// is used first, so the good units fall only below it. The last claims on the job then
    /// lose their units.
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
        self.fit_parts(id, needs, &mut effects)?;
        self.lower_job(id, &mut effects)?;
        Ok(effects)
    }

    // Lowers the need of each part that the job has not taken to the units in work.
    fn fit_parts(
        &mut self,
        id: JobId,
        needs: &impl PartNeeds,
        effects: &mut LossEffects,
    ) -> Result<(), SimError> {
        let job = found(self.jobs.get(&id), "job", id);
        let units = job.units();
        let mut rows = Vec::new();
        for (index, line) in job.lines.iter().enumerate().filter(|(_, line)| !line.taken) {
            let need = needs.need(&job.item_source_id, &line.path, &line.node, units)?;
            if need < line.needed {
                rows.push((index, need, line.node.clone()));
            }
        }
        for (index, need, node) in rows {
            let free = self.stock.balance(&node).free();
            self.set_needed(id, index, need)?;
            if self.stock.balance(&node).free() > free {
                effects.freed.push(node);
            }
        }
        Ok(())
    }

    // The good units are never above the units in work.
    fn lower_job(&mut self, id: JobId, effects: &mut LossEffects) -> Result<(), SimError> {
        let job = found(self.jobs.get_mut(&id), "job", id);
        let units = job.units();
        if units >= job.quantity {
            return Ok(());
        }
        job.quantity = units;
        let supply = SupplyKey::Job(id);
        if !std::mem::replace(&mut job.reduced, true) {
            effects.reduced.push(supply);
        }
        self.assignments.cut(supply, units)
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
}
