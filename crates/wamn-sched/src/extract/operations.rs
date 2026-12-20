//! Resolve operation policies and requirements independently, one whole set at a time.

use std::collections::BTreeMap;

use rust_decimal::Decimal;
use sched_core::{
    Continuity, MaterialStatus, RequirementPhase, ResourceRequirement, ResourceSelector,
    RunDuration, SchedOperation, SchedTime,
};
use sqlx::{PgConnection, Row, postgres::PgRow};
use uuid::Uuid;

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
    policies: BTreeMap<Source, PgRow>,
    requirements: BTreeMap<Source, Vec<PgRow>>,
}

pub(super) async fn load(
    db: &mut PgConnection,
    centers: BTreeMap<Uuid, ResourceSelector>,
) -> Result<Routes, Error> {
    let rows = sqlx::query(
        "SELECT true AS work, work_order_operation_id AS operation_id, setup_family_id,
                fixed_run_seconds, setup_interruptible, run_interruptible,
                queue_seconds, move_seconds, wait_seconds
         FROM sched_work_order_operation_policy
         UNION ALL
         SELECT false, bom_operation_id, setup_family_id, fixed_run_seconds,
                setup_interruptible, run_interruptible, queue_seconds, move_seconds, wait_seconds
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
                resource_id, group_id, quantity, phase, continuity, is_primary,
                ARRAY(SELECT capability_id FROM sched_work_order_operation_req_capability
                      WHERE req_id = r.id ORDER BY capability_id) AS capabilities
         FROM sched_work_order_operation_resource_req r
         UNION ALL
         SELECT false, bom_operation_id, line_number, resource_id, group_id, quantity,
                phase, continuity, is_primary,
                ARRAY(SELECT capability_id FROM sched_bom_operation_req_capability
                      WHERE req_id = r.id ORDER BY capability_id)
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
        policies,
        requirements,
    })
}

fn requirement(row: &PgRow, operation: &str) -> Result<ResourceRequirement, Error> {
    let caps: Vec<Uuid> = row.try_get("capabilities")?;
    let selector = if let Some(resource) = row.try_get("resource_id")? {
        if !caps.is_empty() {
            return Err(error::unknown(
                "resource group for capability filter on operation",
                operation,
            ));
        }
        ResourceSelector::Specific(key(resource))
    } else {
        ResourceSelector::Pool {
            group_id: key(row.try_get("group_id")?),
            required_capabilities: caps.into_iter().map(key).collect(),
        }
    };
    let quantity: i32 = row.try_get("quantity")?;
    Ok(ResourceRequirement {
        line_number: row.try_get("line_number")?,
        selector,
        quantity: u32::try_from(quantity).map_err(|_| error::quantity(operation))?,
        phase: match row.try_get("phase")? {
            "setup_only" => RequirementPhase::SetupOnly,
            "run_only" => RequirementPhase::RunOnly,
            "setup_and_run" => RequirementPhase::SetupAndRun,
            other => return Err(error::unknown("requirement phase", other)),
        },
        continuity: match row.try_get("continuity")? {
            "same_instance" => Continuity::SameInstance,
            "any_qualified_per_segment" => Continuity::AnyQualifiedPerSegment,
            other => return Err(error::unknown("requirement continuity", other)),
        },
        is_primary: row.try_get("is_primary")?,
    })
}

impl Routes {
    pub(super) fn operation(
        &self,
        row: &PgRow,
        order: &str,
        remaining_qty: Decimal,
        prior_planned_start_s: Option<SchedTime>,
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
        let seconds = |value: i32| u64::try_from(value).map_err(|_| invalid("negative duration"));
        let setup: Option<Decimal> = row
            .try_get("setup_seconds")
            .map_err(|_| invalid("invalid setup time"))?;
        let setup = setup.unwrap_or_default();
        if setup < Decimal::ZERO {
            return Err(invalid("negative setup time"));
        }
        let mut op = SchedOperation {
            op_id: key(id),
            durable_key: name.into(),
            line_number: row.try_get("line_number")?,
            remaining_qty,
            run_duration: match policy
                .map(|p| p.try_get("fixed_run_seconds"))
                .transpose()?
                .flatten()
            {
                Some(fixed) => RunDuration::FixedSeconds(seconds(fixed)?),
                None => {
                    let rate: Option<Decimal> = row
                        .try_get("run_rate")
                        .map_err(|_| invalid("invalid run rate"))?;
                    let rate = rate.ok_or_else(|| invalid("missing run rate"))?;
                    if rate <= Decimal::ZERO {
                        return Err(invalid("run rate must be positive after truncation"));
                    }
                    RunDuration::RatePerHour(rate)
                }
            },
            base_setup_seconds: u64::try_from(setup)
                .map_err(|_| invalid("setup time exceeds u64"))?,
            setup_family_id: None,
            queue_seconds: 0,
            move_seconds: 0,
            wait_seconds: 0,
            setup_interruptible: false,
            run_interruptible: true,
            prior_planned_start_s,
            material_status: MaterialStatus::NotRequired,
            requirements: match sources.find_map(|s| self.requirements.get(&s)) {
                Some(lines) => lines
                    .iter()
                    .map(|r| requirement(r, name))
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
                        continuity: Continuity::SameInstance,
                        is_primary: true,
                    }]
                }
            },
            pin: None,
        };
        if let Some(p) = policy {
            op.setup_family_id = p.try_get::<Option<Uuid>, _>("setup_family_id")?.map(key);
            op.setup_interruptible = p.try_get("setup_interruptible")?;
            op.run_interruptible = p.try_get("run_interruptible")?;
            op.queue_seconds = seconds(p.try_get("queue_seconds")?)?;
            op.move_seconds = seconds(p.try_get("move_seconds")?)?;
            op.wait_seconds = seconds(p.try_get("wait_seconds")?)?;
        }
        Ok(op)
    }
}
