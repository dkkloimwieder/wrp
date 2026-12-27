//! Extra hours of a policy against a database whose shifts really are longer.

#[path = "common/factory.rs"]
mod factory;

use std::collections::BTreeMap;

use factory::{Factory, TestResult, decimal, prepare, settings};
use mrp_core::{CapacityDay, ExtKey};
use serde_json::json;
use sim_core::input::StartData;
use sim_core::matrix::matrix;
use sim_core::runner::{NoRunWatch, run};
use sim_core::settings::{ExtraHours, Range, RunSettings, StopVariant};
use sqlx::PgPool;
use wamn_sim::{check_settings, parse_settings, start_data};

const PRESS: &str = "test-press";

fn with_hours(hours: &str) -> RunSettings {
    let mut settings = settings(27, &["base", "longer"]);
    settings.trials = 2;
    settings.max_extra_days = 20;
    for policy in &mut settings.policies {
        policy.plan_capacity = Some(true);
    }
    settings.policies[1].extra_hours = vec![ExtraHours {
        work_center: PRESS.to_owned(),
        site: "test-site".to_owned(),
        hours: decimal(hours),
    }];
    settings.event_variants.station_stops = vec![StopVariant {
        mean_open_hours: 60.into(),
        repair_hours: Range::normal(2.into(), 9.into()),
    }];
    settings.conditions = matrix(&settings.conditions, &settings.event_variants);
    settings
}

/// Gives the second press a night shift that touches the shift of the next morning. It has no
/// work in a part of one night.
async fn night_shift(pool: &PgPool) -> TestResult {
    sqlx::raw_sql(
        "INSERT INTO shift_calendar_window
             SELECT uuidv7(), id, d, '22:00', '06:00', NULL
             FROM shift_calendar, generate_series(0, 4) d WHERE code = 'early';
         INSERT INTO shift_calendar_exception (id, shift_calendar_id, start_at, end_at, available)
             SELECT uuidv7(), id, '2026-01-17T00:00Z', '2026-01-17T02:00Z', false
             FROM shift_calendar WHERE code = 'early';",
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Lets both stations of the presses work three hours longer in the stored shifts.
async fn longer_shifts(pool: &PgPool) -> TestResult {
    sqlx::raw_sql(
        "INSERT INTO shift_calendar VALUES (uuidv7(), 'early+3', 'Early'), (uuidv7(), 'both+3', 'Both');
         INSERT INTO shift_calendar_window
             SELECT uuidv7(), c.id, d, w.s, w.e, NULL
             FROM shift_calendar c CROSS JOIN generate_series(0, 4) d
             JOIN (VALUES ('early+3', time '06:00', time '14:00'), ('early+3', '22:00', '09:00'),
                          ('both+3', '06:00', '14:00'),
                          ('both+3', '14:00', '01:00')) w(code, s, e) ON w.code = c.code;
         INSERT INTO shift_calendar_exception (id, shift_calendar_id, start_at, end_at, available)
             SELECT uuidv7(), c.id, e.start_at, e.end_at, false
             FROM shift_calendar_exception e JOIN shift_calendar o ON o.id = e.shift_calendar_id
             JOIN shift_calendar c ON c.code = o.code || '+3';
         UPDATE sched_resource r SET shift_calendar_id = n.id
             FROM shift_calendar o, shift_calendar n
             WHERE o.id = r.shift_calendar_id AND n.code = o.code || '+3'
               AND r.code IN ('test-press', 'press-2');",
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// The hours of MRP on every date, and the calendar and the normal week of every station.
type Hours = (
    BTreeMap<ExtKey, Vec<CapacityDay>>,
    BTreeMap<String, (Vec<sched_core::TimeInterval>, u32)>,
);

fn hours_of(data: &StartData, case: usize) -> TestResult<Hours> {
    let start = &data.cases[case];
    let inputs = data.inputs(start)?;
    let capacity = inputs.snapshot.capacity.as_ref().ok_or("no capacity")?;
    let first = inputs.snapshot.snapshot_date;
    let last = inputs.snapshot.calc_horizon_date;
    let centers = capacity.work_centers.iter().map(|(id, center)| {
        let dates = first.iter_days().take_while(|date| *date < last);
        (id.clone(), dates.map(|date| center.on(date)).collect())
    });
    let schedule = &data.factory_of(start).schedule;
    let stations = schedule.resources.iter().filter_map(|row| {
        let mut calendars = schedule.calendars.iter();
        let calendar = calendars.find(|calendar| calendar.calendar_id == row.calendar_id)?;
        let open = calendar.intervals.clone();
        Some((row.id.0.clone(), (open, calendar.weekly_open_s)))
    });
    Ok((centers.collect(), stations.collect()))
}

#[sqlx::test(migrations = "../../migrations")]
async fn extra_hours_work_as_longer_stored_shifts(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "Europe/Berlin").await?;
    f.demand().await?;
    sqlx::query("UPDATE work_center SET capacity_limit_pct = 85.5 WHERE number = $1")
        .bind(PRESS)
        .execute(&pool)
        .await?;
    night_shift(&pool).await?;
    let settings = prepare(&pool, with_hours("3")).await?;
    let policy = start_data(&pool, &settings).await?;
    assert!(
        policy
            .warnings
            .iter()
            .any(|row| row.contains("are shorter on some days")),
        "{:?}",
        policy.warnings
    );
    let same = start_data(&pool, &prepare(&pool, with_hours("0")).await?).await?;
    longer_shifts(&pool).await?;
    let shifts = start_data(&pool, &prepare(&pool, with_hours("0")).await?).await?;

    let (stored, longer) = (hours_of(&policy, 0)?, hours_of(&policy, 1)?);
    let expected = hours_of(&shifts, 1)?;
    for (id, days) in &expected.0 {
        for (day, hours) in days.iter().enumerate() {
            assert_eq!(longer.0[id].get(day), Some(hours), "day {day} of {id:?}");
        }
    }
    for (id, station) in &expected.1 {
        assert_eq!(longer.1[id].1, station.1, "the normal week of {id}");
        let (own, stored) = (&longer.1[id].0, &station.0);
        assert_eq!(own.len(), stored.len());
        for (index, shift) in stored.iter().enumerate() {
            assert_eq!(own.get(index), Some(shift), "shift {index} of {id}");
        }
    }
    assert_eq!(stored, hours_of(&same, 1)?);
    assert_ne!(stored, longer);

    let runs = [&policy, &same, &shifts].map(|data| run(data, &NoRunWatch));
    let [policy, same, shifts] = runs;
    let (policy, same, shifts) = (policy?, same?, shifts?);
    // Every value of the trials and the open hours of the work centers.
    assert_eq!(policy.cases[1].outcome, shifts.cases[1].outcome);
    assert_eq!(policy.cases[0].outcome, same.cases[0].outcome);
    assert_eq!(policy.cases[0].outcome, same.cases[1].outcome);
    assert_ne!(policy.cases[0].outcome, policy.cases[1].outcome);
    let centers = |run: &sim_core::result::SimulationResult, number| {
        let rows = run.charts.centers.iter();
        let rows = rows.filter(|row| row.policy_number == number);
        rows.cloned().collect::<Vec<_>>()
    };
    assert_eq!(centers(&policy, 2), centers(&shifts, 2));
    assert_eq!(centers(&policy, 1), centers(&same, 1));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn wrong_extra_hours_have_a_fault_and_unusual_ones_a_warning(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let document = |hours: serde_json::Value| {
        json!({"start_date": mrp_core::fixture::day(0), "warm_up_days": 0, "days": 5,
               "max_extra_days": 0, "policies": [{"name": "a", "extra_hours": hours}]})
    };
    let entry = |center: &str, hours: &str| json!({"work_center": center, "site": "test-site", "hours": hours});
    let faults = |hours| {
        let error = parse_settings(&document(hours)).err();
        let faults = error.map(|error| error.setting_faults().to_vec());
        let faults = faults.unwrap_or_default().into_iter();
        faults.map(|fault| fault.to_string()).collect::<Vec<_>>()
    };
    assert_eq!(
        faults(json!([entry(PRESS, "24.5"), entry(PRESS, "1.255")])),
        [
            "policies[0].extra_hours[0].hours must be from 0 to 24",
            "policies[0].extra_hours[1].hours must have at most 2 decimal places",
            "policies[0].extra_hours[1] is equal to the work center and the site of entry 1",
        ]
    );
    let answer = check_settings(&pool, &document(json!([entry("nobody", "1")]))).await?;
    assert_eq!(
        answer.errors[0]["field"],
        "policies[0].extra_hours[0].work_center"
    );

    // The second station of the presses works for another work center too, and the next shift
    // starts 8 hours after the end of the last one.
    sqlx::query(
        "WITH new AS (
             INSERT INTO sched_resource_group (id, site_location_id, work_center_id, code, name)
             SELECT uuidv7(), site_location_id, id, 'more', 'more' FROM work_center WHERE id = $1
             RETURNING id, site_location_id
         )
         INSERT INTO sched_resource_group_member (group_id, resource_id, site_location_id)
         SELECT new.id, r.id, new.site_location_id FROM new, sched_resource r
         WHERE r.code = 'press-2' OR r.work_center_id = $1",
    )
    .bind(f.west.site.work_center)
    .execute(&pool)
    .await?;
    let answer = check_settings(&pool, &document(json!([entry(PRESS, "9")]))).await?;
    assert_eq!(answer.errors, Vec::<serde_json::Value>::new());
    for text in [
        "Policy a: a station of test-press at test-site also belongs to another work center, which gets its extra hours too.",
        "Policy a: the extra hours of test-press at test-site are shorter on some days, because the next shift starts before their end.",
    ] {
        assert!(
            answer.warnings.iter().any(|row| row == text),
            "{:?}",
            answer.warnings
        );
    }
    Ok(())
}
