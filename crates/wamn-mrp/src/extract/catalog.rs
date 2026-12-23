//! Compare route coverage at one planning instant without loading orders or capacity.

use std::{collections::BTreeMap, error::Error as _};

use chrono::Utc;
use mrp_core::{LotSizingRule, NodeKey, PlanError, PlanningSnapshot, lot_sizing};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{ExtractOptions, key, master, read_inputs};
use crate::{
    Error,
    persist::{check_quantity, uuid},
};

// Runs stop at the first failure. For edits, put the failing item on hold
// in memory and retry the graph so a second, independent error stays visible.
#[derive(Default, Debug)]
pub(super) struct Faults(BTreeMap<Vec<NodeKey>, Error>);

impl Faults {
    pub(super) fn record(
        &mut self,
        snapshot: &mut PlanningSnapshot,
        node: Option<NodeKey>,
        error: Error,
    ) -> Result<(), Error> {
        let path = match node {
            Some(key) => vec![key],
            None => {
                let Some(path) = error
                    .source()
                    .and_then(|e| e.downcast_ref::<PlanError>())
                    .and_then(PlanError::cycle_path)
                else {
                    return Err(error);
                };
                path.to_vec()
            }
        };
        let first = &path[0];
        let Some(policy) = snapshot.policies.iter_mut().find(|p| {
            p.item_id == first.item_id
                && p.site_location_id == first.site_location_id
                && p.requires_route()
        }) else {
            return Err(error);
        };
        policy.requires_engineering_def = true;
        self.0.insert(path, error);
        Ok(())
    }
}

/// Catalog state captured under the import lock before a single-row edit.
#[derive(Debug)]
pub struct Catalog {
    options: ExtractOptions,
    snapshot: PlanningSnapshot,
    faults: Faults,
    plan_capacity: bool,
}

impl Catalog {
    /// Reads the starting routes for the default planning date and horizon.
    pub async fn before_edit(db: &mut PgConnection) -> Result<Self, Error> {
        Self::load(db, ExtractOptions::new(Utc::now())).await
    }

    async fn load(db: &mut PgConnection, options: ExtractOptions) -> Result<Self, Error> {
        let mut faults = Faults::default();
        let (data, capacity) = read_inputs(db, &options, &mut None, Some(&mut faults)).await?;
        Ok(Self {
            options,
            snapshot: data.snapshot,
            faults,
            plan_capacity: capacity.is_some(),
        })
    }

    /// Checks the edited item and routes affected by its new horizon before commit.
    /// Pass None when deleting a policy to check only newly introduced errors.
    pub async fn validate_edit(
        &self,
        db: &mut PgConnection,
        edited: Option<(Uuid, Uuid)>,
    ) -> Result<(), Error> {
        let edited = edited.map(|(item, site)| NodeKey {
            item_id: key(item),
            site_location_id: key(site),
        });
        let current = Self::load(db, self.options.clone()).await?;
        for (path, error) in current.faults.0 {
            if edited.as_ref().is_some_and(|node| path.contains(node))
                || !self.faults.0.contains_key(&path)
            {
                return Err(error);
            }
        }
        let mut after = current.snapshot;
        let routes = mrp_core::validate_catalog_change(&self.snapshot, &after, edited.as_ref())?;
        let policies: BTreeMap<_, _> = after
            .policies
            .iter()
            .filter(|p| {
                p.replenishes_stock()
                    && matches!(
                        p.lot_sizing_rule,
                        LotSizingRule::Foq | LotSizingRule::MinMax
                    )
            })
            .map(|p| ((&p.item_id, &p.site_location_id), p))
            .collect();
        let mut revisions = Vec::new();
        for source in routes {
            if let Some(id) = &source.bom_revision_id {
                revisions.push(uuid(id)?);
            }
            let bounds = lot_sizing::validate(source)?;
            check_quantity("minimum lot", bounds.lower())?;
            if let Some(policy) = policies.get(&(&source.item_id, &source.site_location_id)) {
                // A min/max reorder is smallest exactly at the reorder point.
                let quantity =
                    policy.reorder_target(policy.reorder_point_qty.unwrap_or_default())?;
                let total = bounds.split_total(quantity)?;
                if bounds.upper().is_none() {
                    check_quantity("uncapped lot", total)?;
                }
            }
        }
        if !revisions.is_empty() {
            let operations = master::operations(db, revisions).await?;
            // Preserve capacity mode's fallback to fixed leads for missing shifts.
            // No center needs bookings or daily hours for this check.
            after.capacity = current.plan_capacity.then(Default::default);
            master::load_durations(db, operations, &Default::default(), &mut after).await?;
        }
        Ok(())
    }
}
