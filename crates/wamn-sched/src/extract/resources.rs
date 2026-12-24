//! Resources and the default selector for each work center.

use std::collections::BTreeMap;

use sched_core::{
    Capability, ExtKey, PreExpandedCalendar, Resource, ResourceCapabilityWindow, ResourceGroup,
    ResourceSelector, ResourceType, SchedulingSnapshot, SetupFrom, SetupMatrixEntry,
};
use sqlx::{PgConnection, Row};
use uuid::Uuid;

use super::{Clock, catalog::CatalogFault};
use crate::{
    Error,
    convert::{joined_key, key},
    error,
};

pub(super) async fn load(
    db: &mut PgConnection,
    clock: Clock,
    snapshot: &mut SchedulingSnapshot,
    mut faults: Option<&mut Vec<CatalogFault>>,
) -> Result<BTreeMap<Uuid, ResourceSelector>, Error> {
    let mut centers = BTreeMap::new();
    let mut inactive = false;
    let rows = sqlx::query(
        "SELECT r.id, r.site_location_id, l.number AS site_number, r.code,
                r.resource_type, r.work_center_id, r.efficiency_factor, r.active,
                c.id AS calendar_id, c.active AS calendar_active
         FROM sched_resource r JOIN location l ON l.id = r.site_location_id
         JOIN shift_calendar c ON c.id = r.shift_calendar_id ORDER BY r.id",
    )
    .fetch_all(&mut *db)
    .await?;
    for row in rows {
        let id = key(row.try_get("id")?);
        let durable_key = joined_key(&[row.try_get("site_number")?, row.try_get("code")?]);
        let calendar_id = if !row.try_get::<bool, _>("active")? {
            inactive = true;
            ExtKey("inactive".into())
        } else if row.try_get("calendar_active")? {
            key(row.try_get("calendar_id")?)
        } else {
            let error = error::missing_calendar("resource", &durable_key);
            let Some(faults) = &mut faults else {
                return Err(error);
            };
            faults.push(CatalogFault::new(format!("resource {}", id.0), error));
            inactive = true;
            ExtKey("inactive".into())
        };
        if let Some(center) = row.try_get("work_center_id")? {
            centers.insert(center, ResourceSelector::Specific(id.clone()));
        }
        snapshot.resources.push(Resource {
            id,
            durable_key,
            resource_type: match row.try_get("resource_type")? {
                "work_center" => ResourceType::WorkCenter,
                "equipment" => ResourceType::Equipment,
                "operator" => ResourceType::Operator,
                "tooling" => ResourceType::Tooling,
                "other" => ResourceType::Other("other".into()),
                other => return Err(error::unknown("resource type", other)),
            },
            site_location_id: key(row.try_get("site_location_id")?),
            calendar_id,
            efficiency_factor: row.try_get("efficiency_factor")?,
        });
    }
    if inactive
        && !snapshot
            .calendars
            .iter()
            .any(|c| c.calendar_id.0 == "inactive")
    {
        snapshot.calendars.push(PreExpandedCalendar {
            calendar_id: ExtKey("inactive".into()),
            intervals: Vec::new(),
        });
    }

    // Groups replace individual resources for the same work center.
    let rows = sqlx::query(
        "SELECT g.id, g.site_location_id, g.work_center_id, l.number AS site_number, g.code,
                ARRAY(SELECT r.id FROM sched_resource_group_member m
                      JOIN sched_resource r ON r.id = m.resource_id
                      WHERE m.group_id = g.id AND r.active ORDER BY r.id) AS members
         FROM sched_resource_group g JOIN location l ON l.id = g.site_location_id ORDER BY g.id",
    )
    .fetch_all(&mut *db)
    .await?;
    for row in rows {
        let id = key(row.try_get("id")?);
        if let Some(center) = row.try_get("work_center_id")? {
            centers.insert(
                center,
                ResourceSelector::Group {
                    group_id: id.clone(),
                    required_capabilities: Vec::new(),
                },
            );
        }
        let members: Vec<Uuid> = row.try_get("members")?;
        snapshot.resource_groups.push(ResourceGroup {
            id,
            durable_key: joined_key(&[row.try_get("site_number")?, row.try_get("code")?]),
            site_location_id: key(row.try_get("site_location_id")?),
            member_resource_ids: members.into_iter().map(key).collect(),
        });
    }
    capabilities(db, clock, snapshot).await?;
    setup_matrix(db, snapshot).await?;
    Ok(centers)
}

async fn capabilities(
    db: &mut PgConnection,
    clock: Clock,
    snapshot: &mut SchedulingSnapshot,
) -> Result<(), Error> {
    let rows =
        sqlx::query_as::<_, (Uuid, String)>("SELECT id, code FROM sched_capability ORDER BY id")
            .fetch_all(&mut *db)
            .await?;
    for (id, durable_key) in rows {
        snapshot.capabilities.push(Capability {
            id: key(id),
            durable_key,
        });
    }
    let rows = sqlx::query(
        "SELECT id, resource_id, capability_id, effective_at, expiration_at
         FROM sched_resource_capability ORDER BY id",
    )
    .fetch_all(db)
    .await?;
    for row in rows {
        let start: Option<_> = row.try_get("effective_at")?;
        let end: Option<_> = row.try_get("expiration_at")?;
        let effective_at = start.map(|at| clock.to_sched(at)).transpose()?;
        let expiration_at = end.map(|at| clock.to_sched(at)).transpose()?;
        if effective_at.zip(expiration_at).is_some_and(|(a, b)| a >= b) {
            continue;
        }
        snapshot.capability_windows.push(ResourceCapabilityWindow {
            id: key(row.try_get("id")?),
            resource_id: key(row.try_get("resource_id")?),
            capability_id: key(row.try_get("capability_id")?),
            effective_at,
            expiration_at,
        });
    }
    Ok(())
}

async fn setup_matrix(
    db: &mut PgConnection,
    snapshot: &mut SchedulingSnapshot,
) -> Result<(), Error> {
    let rows = sqlx::query(
        "SELECT coalesce(s.resource_id, r.id) AS target, s.from_type, s.from_setup_family_id,
                s.to_setup_family_id, s.setup_s
         FROM sched_setup_matrix s
         LEFT JOIN sched_resource_group_member m ON m.group_id = s.group_id
         LEFT JOIN sched_resource r ON r.id = m.resource_id AND r.active
         WHERE s.resource_id IS NOT NULL OR (r.id IS NOT NULL AND NOT EXISTS (
             SELECT 1 FROM sched_setup_matrix direct
             WHERE direct.resource_id = r.id AND direct.from_type = s.from_type
               AND direct.from_setup_family_id IS NOT DISTINCT FROM s.from_setup_family_id
               AND direct.to_setup_family_id = s.to_setup_family_id
         ))
         ORDER BY target, s.from_type, s.from_setup_family_id, s.to_setup_family_id, s.id",
    )
    .fetch_all(db)
    .await?;
    for row in rows {
        let seconds: i32 = row.try_get("setup_s")?;
        snapshot.setup_matrix.push(SetupMatrixEntry {
            resource_id: key(row.try_get("target")?),
            from: match row.try_get("from_type")? {
                "family" => SetupFrom::Family(key(row.try_get("from_setup_family_id")?)),
                "no_prior_setup" => SetupFrom::NoPriorSetup,
                "any" => SetupFrom::Any,
                other => return Err(error::unknown("setup matrix source", other)),
            },
            to_family_id: key(row.try_get("to_setup_family_id")?),
            setup_s: u64::try_from(seconds)
                .map_err(|_| error::unknown("setup seconds", seconds))?,
        });
    }
    Ok(())
}
