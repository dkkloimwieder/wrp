//! Check catalog edits at one planning instant without demand or daily capacity.

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error as _,
    fmt::Display,
};

use chrono::{DateTime, Utc};
use mrp_core::{
    CapacityInput, ExtKey, ItemPlanningPolicy, ItemSource, LotSizingRule, NodeKey, PlanError,
    PlanningSnapshot, lot_sizing,
};
use sqlx::PgConnection;
use uuid::Uuid;

use super::{ExtractOptions, capacity, horizon::RouteFault, key, master, read_inputs, work_orders};
use crate::{
    Error, error,
    persist::{check_quantity, uuid},
};

// Runs stop at the first failure. For edits, put the failing item on hold
// in memory and retry the graph so a second, independent error stays visible.
#[derive(Default, Debug)]
pub(super) struct Faults {
    // A cycle or one item and site, with the source that failed.
    routes: BTreeMap<(Vec<NodeKey>, Option<ExtKey>), Error>,
    held: BTreeSet<NodeKey>,
    /// Sites without an active calendar.
    pub(super) sites: Vec<Uuid>,
    /// Plan these sites with a stand-in calendar so that they hide no other error.
    pub(super) stand_in: bool,
}

impl Faults {
    pub(super) fn record_cycle(
        &mut self,
        snapshot: &mut PlanningSnapshot,
        error: Error,
    ) -> Result<(), Error> {
        let Some(path) = error
            .source()
            .and_then(|e| e.downcast_ref::<PlanError>())
            .and_then(PlanError::cycle_path)
            .map(<[NodeKey]>::to_vec)
        else {
            return Err(error);
        };
        let first = path[0].clone();
        if !self.hold(snapshot, BTreeSet::from([first])) {
            return Err(error);
        }
        self.routes.insert((path, None), error);
        Ok(())
    }

    pub(super) fn record_routes(
        &mut self,
        snapshot: &mut PlanningSnapshot,
        failed: Vec<RouteFault>,
    ) {
        self.hold(
            snapshot,
            failed.iter().map(|(node, ..)| node.clone()).collect(),
        );
        for (node, source, error) in failed {
            self.routes.entry((vec![node], source)).or_insert(error);
        }
    }

    // Returns whether at least one of the items was planned until now.
    fn hold(&mut self, snapshot: &mut PlanningSnapshot, nodes: BTreeSet<NodeKey>) -> bool {
        let mut changed = false;
        if nodes.is_empty() {
            return changed;
        }
        for policy in snapshot.policies.iter_mut().filter(|p| p.requires_route()) {
            if nodes.contains(&policy_node(policy)) {
                policy.requires_engineering_def = true;
                changed = true;
            }
        }
        self.held.extend(nodes);
        changed
    }

    // Restore the stored policies before checking the records themselves.
    fn release(&self, snapshot: &mut PlanningSnapshot) {
        if self.held.is_empty() {
            return;
        }
        for policy in &mut snapshot.policies {
            if self.held.contains(&policy_node(policy)) {
                policy.requires_engineering_def = false;
            }
        }
    }
}

fn policy_node(policy: &ItemPlanningPolicy) -> NodeKey {
    NodeKey {
        item_id: policy.item_id.clone(),
        site_location_id: policy.site_location_id.clone(),
    }
}

/// One planning error of the stored catalog.
#[derive(Debug)]
pub struct CatalogFault {
    /// Record and rule, equal before and after an edit even if the message differs.
    pub key: String,
    /// Business numbers of the record, or empty if the error already names it.
    pub subject: String,
    /// The error that stops the next run.
    pub error: Error,
}

impl CatalogFault {
    pub(super) fn new(record: &str, id: impl Display, rule: &str, error: Error) -> Self {
        Self {
            key: format!("{record} {id} {rule}"),
            subject: String::new(),
            error,
        }
    }
}

/// All planning errors of the stored catalog.
#[derive(Debug, Default)]
pub struct CatalogFaults {
    /// Errors in a stable order, starting with those that affect whole sites.
    pub faults: Vec<CatalogFault>,
    /// BOM revisions of the items for which the next plan can create work orders.
    pub revisions: Vec<Uuid>,
}

/// Collects the errors that would stop an MRP run, without stopping at the first.
///
/// Reads sites, calendars, policies, sources, BOMs, shifts and open production
/// for the default horizon and the stored capacity setting. Does not simulate
/// demand or expand daily capacity. Compare the keys before and after an edit
/// to find new errors.
///
/// # Errors
///
/// Returns database failures only. Any other failure is part of the result.
pub async fn catalog_faults(
    db: &mut PgConnection,
    snapshot_at: DateTime<Utc>,
) -> Result<CatalogFaults, Error> {
    let mut found = CatalogFaults::default();
    match collect(db, ExtractOptions::new(snapshot_at), &mut found).await {
        Err(error) if !error.is_database() => {
            found
                .faults
                .push(CatalogFault::new("catalog", "", "", error));
        }
        result => result?,
    }
    Ok(found)
}

async fn collect(
    db: &mut PgConnection,
    options: ExtractOptions,
    found: &mut CatalogFaults,
) -> Result<(), Error> {
    let stand_ins = Faults {
        stand_in: true,
        ..Faults::default()
    };
    let current = Catalog::load(db, options, stand_ins).await?;
    let CatalogFaults { faults, revisions } = found;
    let mut snapshot = current.snapshot;
    current.faults.release(&mut snapshot);
    if !current.faults.sites.is_empty() {
        let sites: Vec<(Uuid, String)> =
            sqlx::query_as("SELECT id, number FROM location WHERE id = ANY($1) ORDER BY id")
                .bind(&current.faults.sites)
                .fetch_all(&mut *db)
                .await?;
        for (id, number) in sites {
            faults.push(CatalogFault {
                subject: format!("site {number}"),
                ..CatalogFault::new("site", id, "", error::missing_calendar(id))
            });
        }
    }
    let mut items = Vec::new();
    for ((path, source), error) in current.faults.routes {
        let rule = if path.len() > 1 { "cycle" } else { "route" };
        items.push((path, source, rule, error));
    }
    for fault in mrp_core::catalog_faults(&snapshot)? {
        // Tell apart two rules that fail for the same record.
        let fraction = fault.error.fraction().map(|(field, ..)| field);
        let sign = fault.error.invalid_quantity().map(|(field, _)| field);
        let rule = fraction.or(sign).unwrap_or("record");
        items.push((vec![fault.node], fault.record, rule, fault.error.into()));
    }
    let policies: BTreeMap<_, _> = snapshot
        .policies
        .iter()
        .map(|p| (policy_node(p), p))
        .collect();
    let lines: BTreeMap<_, _> = if items.is_empty() {
        BTreeMap::new()
    } else {
        let components = snapshot.boms.iter().flat_map(|b| &b.components);
        components
            .map(|l| (&l.bom_operation_line_id, &l.durable_key))
            .collect()
    };
    for (path, record, rule, error) in items {
        let line = record.as_ref().and_then(|id| lines.get(id));
        let mut subject = String::new();
        if let Some(number) = line {
            subject = format!("BOM line {number}, ");
        }
        match policies
            .get(&path[0])
            .and_then(|p| p.durable_key.split_once('\0'))
        {
            Some((item, site)) => subject += &format!("item {item} at site {site}"),
            None => subject += &format!("item {}", path[0].item_id.0),
        }
        // A shared line is reported for one of its parents. Its key omits them.
        let id = match &record {
            Some(id) => id.0.clone(),
            None => format!("{path:?}"),
        };
        faults.push(CatalogFault {
            subject,
            ..CatalogFault::new("record", id, rule, error)
        });
    }
    let replenishing = capacity::replenishing_revisions(&snapshot);
    *revisions = replenishing.iter().map(uuid).collect::<Result<_, _>>()?;

    // A run also reads the steps of items that it does not plan.
    let selected: BTreeSet<_> = snapshot
        .sources
        .iter()
        .filter_map(|s| s.bom_revision_id.as_ref())
        .collect();
    let selected = selected.into_iter().map(uuid).collect::<Result<_, _>>()?;
    let operations = master::operations(db, selected).await?;
    let timezone: String =
        sqlx::query_scalar("SELECT timezone FROM system_setting WHERE singleton_key")
            .fetch_one(&mut *db)
            .await?;
    if !current.plan_capacity {
        master::operation_faults(db, &operations, None, faults).await?;
        return work_orders::undated_faults(db, &timezone, &snapshot, faults).await;
    }
    let mut input = CapacityInput {
        work_centers: capacity::regular_week(db, None, None, &mut Vec::new()).await?,
        ..CapacityInput::default()
    };
    let hours = Some((&input, &replenishing));
    master::operation_faults(db, &operations, hours, faults).await?;
    setup_faults(&snapshot, &input, &replenishing, &operations, faults)?;
    let centers = BTreeSet::new();
    let progress = crate::progress::Progress::read(db).await?;
    work_orders::load_capacity(
        db,
        &current.options,
        &timezone,
        super::WorkHours {
            progress: &progress,
            schedule: &Default::default(),
            stored: None,
        },
        centers,
        &mut input,
        Some(faults),
    )
    .await?;
    for order in &input.existing_orders {
        for (index, op) in order.operations.iter().enumerate() {
            if let Err(error) = capacity::check_center(&input, &op.work_center_id) {
                faults.push(CatalogFault {
                    subject: format!("open order {}", order.id.0),
                    ..CatalogFault::new("order step", &order.id.0, &index.to_string(), error)
                });
            }
        }
    }
    Ok(())
}

// Place each setup alone in an empty shop with the regular hours. A lot of any
// size then runs out of the search window of capacity planning.
fn setup_faults(
    snapshot: &PlanningSnapshot,
    input: &CapacityInput,
    replenishing: &BTreeSet<ExtKey>,
    operations: &[master::Operation],
    faults: &mut Vec<CatalogFault>,
) -> Result<(), Error> {
    let (first, horizon) = (snapshot.snapshot_date, snapshot.calc_horizon_date);
    for steps in operations.chunk_by(master::Operation::same_revision) {
        let mut route = Vec::new();
        let mut single = false;
        for step in steps {
            // The checks above report invalid timing and centers without hours.
            let Some(op) = step.capacity(input, replenishing) else {
                continue;
            };
            if let Err(error) = input.check_setups(std::slice::from_ref(&op), first, horizon) {
                single = true;
                faults.push(CatalogFault {
                    subject: format!("operation {}", step.number()),
                    ..CatalogFault::new("operation", &op.bom_operation_id.0, "setup", error.into())
                });
            }
            route.push(op);
        }
        if !single && let Err(error) = input.check_setups(&route, first, horizon) {
            let last = &steps[steps.len() - 1];
            faults.push(CatalogFault {
                subject: format!("route up to operation {}", last.number()),
                ..CatalogFault::new("revision", last.revision(), "setup", error.into())
            });
        }
    }
    Ok(())
}

// Check the smallest and the fixed lot of one source against storage and splitting.
fn check_lots(source: &ItemSource, policy: Option<&ItemPlanningPolicy>) -> Result<(), Error> {
    let bounds = lot_sizing::validate(source)?;
    check_quantity("minimum lot", bounds.lower())?;
    if let Some(policy) = policy.filter(|p| {
        p.replenishes_stock()
            && matches!(
                p.lot_sizing_rule,
                LotSizingRule::Foq | LotSizingRule::MinMax
            )
    }) {
        // A min/max reorder is smallest exactly at the reorder point.
        let target = policy.reorder_target(policy.reorder_point_qty.unwrap_or_default())?;
        let total = bounds.split_total(target.starts(&bounds)?)?;
        if bounds.upper().is_none() {
            check_quantity("uncapped lot", total.start)?;
            check_quantity("uncapped lot", total.good)?;
        }
    }
    Ok(())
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
        Self::load(db, ExtractOptions::new(Utc::now()), Faults::default()).await
    }

    async fn load(
        db: &mut PgConnection,
        options: ExtractOptions,
        mut faults: Faults,
    ) -> Result<Self, Error> {
        let (data, capacity) =
            read_inputs(db, &options, &mut None, Some(&mut faults), None).await?;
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
        let current = Self::load(db, self.options.clone(), Faults::default()).await?;
        let known: BTreeSet<_> = self.faults.routes.keys().map(|(path, _)| path).collect();
        for ((path, _), error) in current.faults.routes {
            if edited.as_ref().is_some_and(|node| path.contains(node)) || !known.contains(&path) {
                return Err(error);
            }
        }
        let mut after = current.snapshot;
        let routes = mrp_core::validate_catalog_change(&self.snapshot, &after, edited.as_ref())?;
        let policies: BTreeMap<_, _> = after
            .policies
            .iter()
            .map(|p| ((&p.item_id, &p.site_location_id), p))
            .collect();
        let mut revisions = Vec::new();
        for source in routes {
            if let Some(id) = &source.bom_revision_id {
                revisions.push(uuid(id)?);
            }
            let node = (&source.item_id, &source.site_location_id);
            check_lots(source, policies.get(&node).copied())?;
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
