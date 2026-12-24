//! Resolve operation policies and requirements independently, one whole set at a time.

use std::collections::BTreeMap;

use rust_decimal::Decimal;
use sched_core::{
    AssignmentPolicy, ExtKey, MaterialStatus, RequirementPhase, ResourceRequirement,
    ResourceSelector, RunDuration, SchedOperation, SchedTime, StaticSchedule,
};
use sqlx::{PgConnection, Row, postgres::PgRow};
use uuid::Uuid;

use super::Faults;
use crate::{Error, convert::key, error};

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Source {
    Work(Uuid),
    Bom(Uuid),
}

fn source(row: &PgRow) -> Result<Source, Error> {
    let id = row.try_get("operation_id")?;
    Ok(if row.try_get("work")? {
        Source::Work(id)
    } else {
        Source::Bom(id)
    })
}

pub(super) struct Routes {
    centers: BTreeMap<Uuid, ResourceSelector>,
    efficiency: BTreeMap<ExtKey, Decimal>,
    group_efficiencies: BTreeMap<ExtKey, Vec<Decimal>>,
    policies: BTreeMap<Source, PgRow>,
    requirements: BTreeMap<Source, Vec<PgRow>>,
}

pub(super) async fn load(
    db: &mut PgConnection,
    centers: BTreeMap<Uuid, ResourceSelector>,
    schedule: &StaticSchedule,
) -> Result<Routes, Error> {
    let efficiency: BTreeMap<_, _> = schedule
        .resources
        .iter()
        .map(|r| (r.id.clone(), r.efficiency_factor))
        .collect();
    let mut group_efficiencies = BTreeMap::new();
    for group in &schedule.resource_groups {
        let factors = match group.member_resource_ids.as_slice() {
            [] => vec![Decimal::ONE],
            members => members
                .iter()
                .map(|id| {
                    efficiency
                        .get(id)
                        .copied()
                        .ok_or_else(|| error::unknown("resource", &id.0))
                })
                .collect::<Result<_, _>>()?,
        };
        group_efficiencies.insert(group.id.clone(), factors);
    }
    let rows = sqlx::query(
        "SELECT true AS work, work_order_operation_id AS operation_id, setup_family_id,
                fixed_run_s, setup_interruptible, run_interruptible,
                queue_s, move_s, wait_s
         FROM sched_work_order_operation_policy
         UNION ALL
         SELECT false, bom_operation_id, setup_family_id, fixed_run_s,
                setup_interruptible, run_interruptible, queue_s, move_s, wait_s
         FROM sched_bom_operation_policy ORDER BY work, operation_id",
    )
    .fetch_all(&mut *db)
    .await?;
    let mut policies = BTreeMap::new();
    for row in rows {
        policies.insert(source(&row)?, row);
    }
    let rows = sqlx::query(
        "SELECT true AS work, work_order_operation_id AS operation_id, line_number,
                resource_id, group_id, quantity, phase, assignment_policy, is_primary,
                ARRAY(SELECT capability_id FROM sched_work_order_operation_req_capability
                      WHERE req_id = r.id ORDER BY capability_id) AS capabilities,
                ARRAY(SELECT c.code FROM sched_work_order_operation_req_capability f
                      JOIN sched_capability c ON c.id = f.capability_id
                      WHERE f.req_id = r.id ORDER BY c.code) AS codes
         FROM sched_work_order_operation_resource_req r
         UNION ALL
         SELECT false, bom_operation_id, line_number, resource_id, group_id, quantity,
                phase, assignment_policy, is_primary,
                ARRAY(SELECT capability_id FROM sched_bom_operation_req_capability
                      WHERE req_id = r.id ORDER BY capability_id),
                ARRAY(SELECT c.code FROM sched_bom_operation_req_capability f
                      JOIN sched_capability c ON c.id = f.capability_id
                      WHERE f.req_id = r.id ORDER BY c.code)
         FROM sched_bom_operation_resource_req r ORDER BY work, operation_id, line_number",
    )
    .fetch_all(db)
    .await?;
    let mut requirements = BTreeMap::new();
    for row in rows {
        requirements
            .entry(source(&row)?)
            .or_insert_with(Vec::new)
            .push(row);
    }
    Ok(Routes {
        centers,
        efficiency,
        group_efficiencies,
        policies,
        requirements,
    })
}

/// Reads the active operations of each BOM revision in line number order.
pub(super) async fn bom_steps(
    db: &mut PgConnection,
    revisions: &[Uuid],
) -> Result<BTreeMap<Uuid, Vec<PgRow>>, Error> {
    let steps = sqlx::query(
        "SELECT o.bom_revision_id, NULL::uuid AS work_operation_id, o.id AS bom_operation_id,
                o.number AS operation_number, o.line_number, o.work_center_id,
                c.number AS center_number, o.setup_time::text AS raw_setup, o.run_rate::text AS raw_rate,
                CASE WHEN o.setup_time < 0 THEN -1 ELSE ceil(o.setup_time) END AS setup_s,
                trunc(o.run_rate, 6) AS run_rate
         FROM bom_operation o JOIN bom_operation_status s ON s.id = o.status_id
         JOIN work_center c ON c.id = o.work_center_id
         WHERE s.code = 'active' AND o.bom_revision_id = ANY($1)
         ORDER BY o.bom_revision_id, o.line_number",
    )
    .bind(revisions)
    .fetch_all(db)
    .await?;
    let mut by_revision = BTreeMap::new();
    for step in steps {
        let revision: Uuid = step.try_get("bom_revision_id")?;
        by_revision
            .entry(revision)
            .or_insert_with(Vec::new)
            .push(step);
    }
    Ok(by_revision)
}

/// Builds the route of each BOM revision for one unit.
///
/// Faults name the revision in place of an order.
pub(super) async fn templates(
    db: &mut PgConnection,
    routes: &Routes,
    revisions: &[Uuid],
) -> Result<BTreeMap<ExtKey, Vec<SchedOperation>>, Error> {
    let names: BTreeMap<Uuid, String> =
        sqlx::query_as("SELECT id, number FROM bom_revision WHERE id = ANY($1) ORDER BY id")
            .bind(revisions)
            .fetch_all(&mut *db)
            .await?
            .into_iter()
            .collect();
    let mut steps = bom_steps(db, revisions).await?;
    let mut templates = BTreeMap::new();
    for id in revisions {
        let name = names
            .get(id)
            .ok_or_else(|| error::unknown("BOM revision", id))?;
        // A repeated revision needs only one route.
        if templates.contains_key(&key(*id)) {
            continue;
        }
        let steps = steps.remove(id).ok_or_else(|| {
            error::missing_bom_operation(name, "The BOM revision has no active operation.")
        })?;
        let mut faults = Faults {
            fail_fast: true,
            ..Faults::default()
        };
        let mut operations = Vec::with_capacity(steps.len());
        for step in &steps {
            faults.line_number = step.try_get("line_number")?;
            operations.push(routes.operation(step, name, Decimal::ONE, None, &mut faults)?);
        }
        templates.insert(key(*id), operations);
    }
    Ok(templates)
}

fn operation_table(work: bool) -> &'static str {
    if work {
        "work_order_operation"
    } else {
        "bom_operation"
    }
}

fn requirement(
    row: &PgRow,
    operation: &str,
    faults: &mut Faults,
) -> Result<ResourceRequirement, Error> {
    let table = operation_table(row.try_get("work")?);
    let line_number = row.try_get("line_number")?;
    let caps: Vec<Uuid> = row.try_get("capabilities")?;
    let invalid = |column: &str, value: &str, rule: &str| {
        format!(
            "sched_{table}_resource_req.{column} is {value}. Requirement line {line_number} {rule}."
        )
    };
    let selector = if let Some(resource) = row.try_get("resource_id")? {
        if !caps.is_empty() {
            let codes: Vec<String> = row.try_get("codes")?;
            faults.report(
                error::unknown("resource group for capability filter on operation", operation),
                format!("sched_{table}_req_capability.capability_id is {}. Requirement line {line_number} must select a group to filter by capability.", codes.join(", ")),
            )?;
        }
        ResourceSelector::Specific(key(resource))
    } else {
        ResourceSelector::Group {
            group_id: key(row.try_get("group_id")?),
            required_capabilities: caps.into_iter().map(key).collect(),
        }
    };
    let quantity: i32 = row.try_get("quantity")?;
    let quantity = match u32::try_from(quantity) {
        Ok(q) => q,
        Err(_) => {
            faults.report(
                error::quantity(operation),
                invalid(
                    "quantity",
                    &quantity.to_string(),
                    "needs a positive quantity",
                ),
            )?;
            0
        }
    };
    Ok(ResourceRequirement {
        line_number,
        selector,
        quantity,
        phase: match row.try_get("phase")? {
            "setup_only" => RequirementPhase::SetupOnly,
            "run_only" => RequirementPhase::RunOnly,
            "setup_and_run" => RequirementPhase::SetupAndRun,
            other => {
                faults.report(
                    error::unknown("requirement phase", other),
                    invalid(
                        "phase",
                        other,
                        "must use setup_only, run_only or setup_and_run",
                    ),
                )?;
                RequirementPhase::SetupAndRun
            }
        },
        assignment_policy: match row.try_get("assignment_policy")? {
            "same_resource" => AssignmentPolicy::SameResource,
            "any_qualified_per_segment" => AssignmentPolicy::AnyQualifiedPerSegment,
            other => {
                faults.report(
                    error::unknown("requirement assignment policy", other),
                    invalid(
                        "assignment_policy",
                        other,
                        "must use same_resource or any_qualified_per_segment",
                    ),
                )?;
                AssignmentPolicy::SameResource
            }
        },
        is_primary: row.try_get("is_primary")?,
    })
}

fn seconds(
    policy: &PgRow,
    column: &str,
    value: i32,
    order: &str,
    name: &str,
    faults: &mut Faults,
) -> Result<u64, Error> {
    if let Ok(seconds) = u64::try_from(value) {
        return Ok(seconds);
    }
    let table = operation_table(policy.try_get("work")?);
    faults.report(
        error::invalid_duration(order, name, "negative duration"),
        format!("sched_{table}_policy.{column} is {value}. It must be nonnegative."),
    )?;
    Ok(0)
}

impl Routes {
    pub(super) fn operation(
        &self,
        row: &PgRow,
        order: &str,
        remaining_qty: Decimal,
        prior_planned_start_at: Option<SchedTime>,
        faults: &mut Faults,
    ) -> Result<SchedOperation, Error> {
        let work: Option<Uuid> = row.try_get("work_operation_id")?;
        let bom: Option<Uuid> = row.try_get("bom_operation_id")?;
        let id = work
            .or(bom)
            .ok_or_else(|| error::unknown("operation for order", order))?;
        let mut sources = work
            .map(Source::Work)
            .into_iter()
            .chain(bom.map(Source::Bom));
        let policy = sources.clone().find_map(|s| self.policies.get(&s));
        let name: &str = row.try_get("operation_number")?;
        let invalid = |reason| error::invalid_duration(order, name, reason);
        let table = operation_table(work.is_some());
        let base_setup_s = match row.try_get::<Option<Decimal>, _>("setup_s") {
            Ok(None) => 0,
            Ok(Some(value))
                if let Ok(seconds) = u64::try_from(value)
                    && i32::try_from(seconds).is_ok() =>
            {
                seconds
            }
            Err(e) if !matches!(e, sqlx::Error::ColumnDecode { .. }) => return Err(e.into()),
            Ok(Some(value)) if value < Decimal::ZERO => {
                let raw: &str = row.try_get("raw_setup")?;
                faults.report(
                    invalid("negative setup time"),
                    format!(
                        "{table}.setup_time is {raw}. It must be a finite nonnegative duration."
                    ),
                )?;
                0
            }
            _ => {
                let raw: &str = row.try_get("raw_setup")?;
                let reason = format!(
                    "{table}.setup_time is {raw}. It must be finite and at most {} seconds.",
                    i32::MAX
                );
                faults.report(error::invalid_duration(order, name, &reason), reason)?;
                0
            }
        };
        let run_duration = if let Some(p) = policy
            && let Some(fixed) = p.try_get("fixed_run_s")?
        {
            RunDuration::FixedSeconds(seconds(p, "fixed_run_s", fixed, order, name, faults)?)
        } else {
            let rate = match row.try_get::<Option<Decimal>, _>("run_rate") {
                Ok(Some(rate)) if rate > Decimal::ZERO => rate,
                result => {
                    let raw = row
                        .try_get::<Option<&str>, _>("raw_rate")?
                        .unwrap_or("missing");
                    let (reason, rule) = match result {
                        Ok(None) => ("missing run rate", "The operation has no fixed_run_s."),
                        Ok(Some(_)) => (
                            "run rate must be positive after truncation",
                            "It must be positive after it is cut to 6 decimal places.",
                        ),
                        Err(e) if !matches!(e, sqlx::Error::ColumnDecode { .. }) => {
                            return Err(e.into());
                        }
                        Err(_) => (
                            "invalid run rate",
                            "It must be a finite rate within the supported range.",
                        ),
                    };
                    faults.report(
                        invalid(reason),
                        format!("{table}.run_rate is {raw}. {rule}"),
                    )?;
                    Decimal::ZERO
                }
            };
            RunDuration::RatePerHour(rate)
        };
        let lines = sources.find_map(|s| self.requirements.get(&s));
        let mut op = SchedOperation {
            op_id: key(id),
            durable_key: name.into(),
            line_number: faults.line_number,
            remaining_qty,
            run_duration,
            base_setup_s,
            setup_family_id: None,
            queue_s: 0,
            move_s: 0,
            wait_s: 0,
            setup_interruptible: false,
            run_interruptible: true,
            prior_planned_start_at,
            material_status: MaterialStatus::NotRequired,
            requirements: match lines {
                Some(lines) => lines
                    .iter()
                    .map(|r| requirement(r, name, faults))
                    .collect::<Result<_, _>>()?,
                None => {
                    let center: Uuid = row.try_get("work_center_id")?;
                    let number: &str = row.try_get("center_number")?;
                    let selector = self
                        .centers
                        .get(&center)
                        .ok_or_else(|| error::missing_resource(name, number))?;
                    vec![ResourceRequirement {
                        line_number: 1,
                        selector: selector.clone(),
                        quantity: 1,
                        phase: RequirementPhase::SetupAndRun,
                        assignment_policy: AssignmentPolicy::SameResource,
                        is_primary: true,
                    }]
                }
            },
        };
        if let Some(p) = policy {
            op.setup_family_id = p.try_get::<Option<Uuid>, _>("setup_family_id")?.map(key);
            op.setup_interruptible = p.try_get("setup_interruptible")?;
            op.run_interruptible = p.try_get("run_interruptible")?;
            op.queue_s = seconds(p, "queue_s", p.try_get("queue_s")?, order, name, faults)?;
            op.move_s = seconds(p, "move_s", p.try_get("move_s")?, order, name, faults)?;
            op.wait_s = seconds(p, "wait_s", p.try_get("wait_s")?, order, name, faults)?;
        }
        if let Some(first) = lines.and_then(|rows| rows.first()) {
            let count = op.requirements.iter().filter(|req| req.is_primary).count();
            if count != 1 {
                let table = operation_table(first.try_get("work")?);
                let reason = format!(
                    "sched_{table}_resource_req has {count} primary lines. Exactly one is required."
                );
                faults.report(error::invalid_requirements(order, name, &reason), reason)?;
                return Ok(op);
            }
        }
        // A zero rate stands in for a rate fault already reported above.
        if op.run_duration != RunDuration::RatePerHour(Decimal::ZERO)
            && let Some(primary) = op.requirements.iter().find(|req| req.is_primary)
        {
            let factors = match &primary.selector {
                ResourceSelector::Specific(id) => self
                    .efficiency
                    .get(id)
                    .map(std::slice::from_ref)
                    .ok_or_else(|| error::unknown("resource", &id.0))?,
                ResourceSelector::Group { group_id, .. } => self
                    .group_efficiencies
                    .get(group_id)
                    .map(Vec::as_slice)
                    .ok_or_else(|| error::unknown("resource group", &group_id.0))?,
            };
            if factors.iter().any(|&factor| {
                !sched_core::run_s(order, &op, factor).is_ok_and(|s| i32::try_from(s).is_ok())
            }) {
                let reason = format!(
                    "sched_operation_schedule.run_s exceeds {} seconds or cannot be represented.",
                    i32::MAX
                );
                faults.report(error::invalid_duration(order, name, &reason), reason)?;
            }
        }
        Ok(op)
    }
}
