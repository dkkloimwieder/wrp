mod common;

use common::{Fixture, SchedFixture};
use sched_core::{ResourceType, SchedTime, SetupFrom};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sched::extract;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

#[sqlx::test(migrations = "../../migrations")]
async fn resource_keys_distinguish_slashes_in_sites_and_codes(pool: PgPool) -> TestResult {
    let first = Fixture::new(pool.clone()).await?;
    let second = Fixture::named(pool.clone(), "second").await?;
    let s = SchedFixture { base: &first };
    let calendar = s.calendar("shift").await?;
    for (site, number, code) in [(&first, "A/B", "C"), (&second, "A", "B/C")] {
        sqlx::query("UPDATE location SET number = $1 WHERE id = $2")
            .bind(number)
            .bind(site.site.id)
            .execute(&pool)
            .await?;
        let fixture = SchedFixture { base: site };
        fixture.resource(code, calendar, "other", None).await?;
        fixture.group(&format!(r"{code}\group"), None).await?;
    }
    let snapshot = extract(&pool, &s.options()).await?.snapshot;
    sched_core::schedule(&snapshot)?;
    let resources: Vec<_> = snapshot
        .resources
        .iter()
        .map(|r| r.durable_key.as_str())
        .collect();
    let groups: Vec<_> = snapshot
        .resource_groups
        .iter()
        .map(|g| g.durable_key.as_str())
        .collect();
    assert_eq!(resources, [r"A\/B/C", r"A/B\/C"]);
    assert_eq!(groups, [r"A\/B/C\\group", r"A/B\/C\\group"]);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn inactive_resources_have_no_capacity_or_membership(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let s = SchedFixture { base: &f };
    let cal = s.calendar("shift").await?;
    let live = s
        .resource("lathe", cal, "work_center", Some(f.site.work_center))
        .await?;
    let idle = s.resource("spare", cal, "other", None).await?;
    let group = s.group("turn", Some(f.site.work_center)).await?;
    s.member(group, live).await?;
    s.member(group, idle).await?;
    sqlx::query("UPDATE sched_resource SET active = false WHERE id = $1")
        .bind(idle)
        .execute(&pool)
        .await?;
    let snap = extract(&pool, &s.options()).await?.snapshot;
    assert_eq!(snap.resources.len(), 2);
    let first = snap
        .resources
        .iter()
        .find(|r| r.id.0 == live.to_string())
        .ok_or("missing lathe")?;
    assert_eq!(first.durable_key, "test-site/lathe");
    assert_eq!(first.calendar_id.0, cal.to_string());
    assert_eq!(first.resource_type, ResourceType::WorkCenter);
    let spare = snap
        .resources
        .iter()
        .find(|r| r.id.0 == idle.to_string())
        .ok_or("missing spare")?;
    assert_eq!(spare.resource_type, ResourceType::Other("other".into()));
    assert_eq!(spare.calendar_id.0, "inactive");
    assert!(
        snap.calendars
            .iter()
            .any(|c| c.calendar_id == spare.calendar_id && c.intervals.is_empty())
    );
    let resource_group = &snap.resource_groups[0];
    assert_eq!(resource_group.id.0, group.to_string());
    assert_eq!(resource_group.durable_key, "test-site/turn");
    assert_eq!(
        resource_group.member_resource_ids,
        std::slice::from_ref(&first.id)
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn active_resource_needs_an_active_shift_calendar(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let s = SchedFixture { base: &f };
    s.resource("jig", s.calendar("shift").await?, "tooling", None)
        .await?;
    sqlx::query("UPDATE shift_calendar SET active = false")
        .execute(&pool)
        .await?;
    let err = extract(&pool, &s.options())
        .await
        .err()
        .ok_or("accepted inactive calendar")?;
    assert!(err.is_missing_calendar());
    assert!(err.to_string().contains("test-site/jig"));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn qualification_windows_and_resource_specific_changeovers(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let s = SchedFixture { base: &f };
    let cal = s.calendar("shift").await?;
    let group = s.group("tools", None).await?;
    let a = s.resource("a", cal, "tooling", None).await?;
    let b = s.resource("b", cal, "tooling", None).await?;
    s.member(group, a).await?;
    s.member(group, b).await?;
    let cap: Uuid = sqlx::query_scalar(
        "INSERT INTO sched_capability VALUES (uuidv7(), 'weld', 'Weld') RETURNING id",
    )
    .fetch_one(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO sched_resource_capability VALUES
                (uuidv7(), $1, $2, '2026-01-04 23:59:59.9Z', '2026-01-05 01:00Z'),
                (uuidv7(), $1, $2, '2026-01-05 02:00Z', '2026-01-05 02:00:00.1Z')",
    )
    .bind(a)
    .bind(cap)
    .execute(&pool)
    .await?;
    let family: Uuid = sqlx::query_scalar(
        "INSERT INTO sched_setup_family VALUES (uuidv7(), 'red', 'Red') RETURNING id",
    )
    .fetch_one(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO sched_setup_matrix VALUES
                (uuidv7(), NULL, $1, 'no_prior_setup', NULL, $3, 90),
                (uuidv7(), $2, NULL, 'no_prior_setup', NULL, $3, 20)",
    )
    .bind(group)
    .bind(a)
    .bind(family)
    .execute(&pool)
    .await?;
    let snap = extract(&pool, &s.options()).await?.snapshot;
    assert_eq!(snap.capabilities.len(), 1);
    assert_eq!(snap.capabilities[0].durable_key, "weld");
    assert_eq!(snap.capability_windows.len(), 1);
    let window = &snap.capability_windows[0];
    assert_eq!(window.capability_id.0, cap.to_string());
    assert_eq!(window.resource_id.0, a.to_string());
    assert_eq!(window.effective_at, Some(SchedTime(-1)));
    assert_eq!(window.expiration_at, Some(SchedTime(3600)));
    assert_eq!(snap.setup_matrix.len(), 2);
    for (resource, seconds) in [(a, 20), (b, 90)] {
        assert!(
            snap.setup_matrix
                .iter()
                .any(|e| e.resource_id.0 == resource.to_string()
                    && e.from == SetupFrom::NoPriorSetup
                    && e.to_family_id.0 == family.to_string()
                    && e.setup_s == seconds)
        );
    }
    // Only a resource override suppresses a group's entry.
    let other = s.group("spares", None).await?;
    s.member(other, b).await?;
    sqlx::query(
        "INSERT INTO sched_setup_matrix VALUES
                 (uuidv7(), NULL, $1, 'no_prior_setup', NULL, $2, 60)",
    )
    .bind(other)
    .bind(family)
    .execute(&pool)
    .await?;
    let snap = extract(&pool, &s.options()).await?.snapshot;
    assert_eq!(snap.setup_matrix.len(), 3);
    assert!(
        snap.setup_matrix
            .iter()
            .any(|e| e.resource_id.0 == b.to_string() && e.setup_s == 60)
    );
    Ok(())
}
