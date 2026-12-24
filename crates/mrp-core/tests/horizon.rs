//! Calculation horizon of any planning day from one long snapshot.

use chrono::{Days, NaiveDate};
use mrp_core::fixture::{SnapshotBuilder, day};
use mrp_core::horizon::{calculation_horizon, calculation_horizons};
use mrp_core::{ExtKey, ItemSource, PlanError, PlanningSnapshot, plan};

fn source<'a>(snapshot: &'a mut PlanningSnapshot, id: &ExtKey) -> &'a mut ItemSource {
    let Some(source) = snapshot.sources.iter_mut().find(|s| s.id == *id) else {
        unreachable!("the fixture must add source {id:?}")
    };
    source
}

// Lead of 2 days through day 50, then 40 days.
fn changing_lead() -> PlanningSnapshot {
    let mut f = SnapshotBuilder::default();
    let item = f.item("motor");
    let first = f.buy(&item, 2);
    let second = f.buy(&item, 40);
    let mut snapshot = f.build();
    source(&mut snapshot, &first).expiration_date = Some(day(50));
    source(&mut snapshot, &second).effective_date = Some(day(51));
    snapshot
}

#[test]
fn a_later_source_counts_from_the_day_its_start_enters_the_horizon() -> Result<(), PlanError> {
    let snapshot = changing_lead();
    for (start, display, expected) in [
        (0, 10, 12),
        (30, 48, 50),
        // The lead of the first source brings in the second one.
        (30, 49, 89),
        (40, 50, 90),
        (51, 60, 100),
    ] {
        assert_eq!(
            calculation_horizon(&snapshot, day(start), day(display))?,
            day(expected),
            "start {start}, display {display}"
        );
    }
    Ok(())
}

#[test]
fn an_expired_source_no_longer_counts() -> Result<(), PlanError> {
    let mut f = SnapshotBuilder::default();
    let item = f.item("motor");
    let slow = f.buy(&item, 60);
    f.buy(&item, 3);
    let mut snapshot = f.build();
    source(&mut snapshot, &slow).expiration_date = Some(day(20));
    assert_eq!(
        calculation_horizon(&snapshot, day(20), day(30))?,
        day(90),
        "last day of the slow source"
    );
    assert_eq!(calculation_horizon(&snapshot, day(21), day(31))?, day(34));
    Ok(())
}

#[test]
fn a_chain_of_parts_adds_the_lead_of_each_level() -> Result<(), PlanError> {
    let mut f = SnapshotBuilder::default();
    let motor = f.item("motor");
    let coil = f.item("coil");
    let copper = f.item("copper");
    let revision = f.bom(&motor);
    f.component(&revision, &coil, 1);
    f.make(&motor, &revision, 5);
    let revision = f.bom(&coil);
    f.component(&revision, &copper, 1);
    f.make(&coil, &revision, 7);
    f.buy(&copper, 11);
    let snapshot = f.build();
    assert_eq!(calculation_horizon(&snapshot, day(0), day(10))?, day(33));
    assert_eq!(calculation_horizon(&snapshot, day(70), day(80))?, day(103));
    Ok(())
}

#[test]
fn a_make_source_without_a_revision_does_not_extend_the_horizon() -> Result<(), PlanError> {
    let mut f = SnapshotBuilder::default();
    let item = f.item("motor");
    f.buy(&item, 4);
    let revision = f.bom(&item);
    let make = f.make(&item, &revision, 90);
    let mut snapshot = f.build();
    assert_eq!(calculation_horizon(&snapshot, day(0), day(10))?, day(100));
    source(&mut snapshot, &make).bom_revision_id = None;
    assert_eq!(calculation_horizon(&snapshot, day(0), day(10))?, day(14));
    Ok(())
}

#[test]
fn a_gap_between_sources_extends_the_horizon_to_the_next_source() -> Result<(), PlanError> {
    let mut f = SnapshotBuilder::default();
    let item = f.item("motor");
    let first = f.buy(&item, 1);
    let second = f.buy(&item, 1);
    let mut snapshot = f.build();
    source(&mut snapshot, &first).expiration_date = Some(day(30));
    source(&mut snapshot, &second).effective_date = Some(day(45));
    assert_eq!(calculation_horizon(&snapshot, day(0), day(20))?, day(21));
    assert_eq!(calculation_horizon(&snapshot, day(15), day(35))?, day(45));
    // The gap has passed when the first source has expired.
    assert_eq!(calculation_horizon(&snapshot, day(31), day(51))?, day(52));
    Ok(())
}

#[test]
fn many_days_equal_one_call_for_each_day() -> Result<(), PlanError> {
    let mut snapshot = changing_lead();
    let days: Vec<_> = (0..90).map(|n| (day(n), day(n + 14))).collect();
    let single = days
        .iter()
        .map(|&(start, display)| calculation_horizon(&snapshot, start, display))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(calculation_horizons(&snapshot, days.clone())?, single);
    snapshot.sources.reverse();
    // The dates of the snapshot itself have no influence.
    snapshot.snapshot_date = day(500);
    snapshot.display_horizon_date = day(501);
    snapshot.calc_horizon_date = day(502);
    assert_eq!(calculation_horizons(&snapshot, days)?, single);
    Ok(())
}

#[test]
fn a_plan_does_not_depend_on_sources_and_revisions_outside_its_interval() -> Result<(), PlanError> {
    let mut f = SnapshotBuilder::default();
    let motor = f.item("motor");
    let bolt = f.item("bolt");
    let first = f.buy(&motor, 2);
    f.buy(&bolt, 3);
    f.sale(&motor, 5, 8);
    f.sale(&bolt, 2, 9);
    let mut short = f.build();
    source(&mut short, &first).expiration_date = Some(day(60));
    let mut f = SnapshotBuilder::default();
    let motor = f.item("motor");
    let bolt = f.item("bolt");
    let first = f.buy(&motor, 2);
    f.buy(&bolt, 3);
    f.sale(&motor, 5, 8);
    f.sale(&bolt, 2, 9);
    let revision = f.bom(&motor);
    f.component(&revision, &bolt, 4);
    let later = f.make(&motor, &revision, 6);
    let mut long = f.build();
    source(&mut long, &first).expiration_date = Some(day(60));
    source(&mut long, &later).effective_date = Some(day(61));
    for snapshot in [&mut short, &mut long] {
        snapshot.display_horizon_date = day(20);
        snapshot.calc_horizon_date = calculation_horizon(snapshot, day(0), day(20))?;
    }
    assert_eq!(short.calc_horizon_date, day(23));
    assert_eq!(plan(&long)?, plan(&short)?);
    Ok(())
}

#[test]
fn a_cycle_fails_only_on_days_on_which_all_its_sources_apply() -> Result<(), PlanError> {
    let mut f = SnapshotBuilder::default();
    let a = f.item("a");
    let b = f.item("b");
    f.buy(&b, 1);
    let revision = f.bom(&a);
    f.component(&revision, &b, 1);
    f.make(&a, &revision, 1);
    let revision = f.bom(&b);
    f.component(&revision, &a, 1);
    let later = f.make(&b, &revision, 1);
    let mut snapshot = f.build();
    source(&mut snapshot, &later).effective_date = Some(day(60));
    assert_eq!(calculation_horizon(&snapshot, day(0), day(10))?, day(12));
    let error = calculation_horizon(&snapshot, day(50), day(60)).expect_err("a needs b needs a");
    assert!(error.is_cycle());
    Ok(())
}

#[test]
fn a_horizon_beyond_the_calendar_range_is_an_error() {
    let mut f = SnapshotBuilder::default();
    let item = f.item("motor");
    f.buy(&item, 0);
    let snapshot = f.build();
    let start = NaiveDate::MAX - Days::new(5);
    let error = calculation_horizon(&snapshot, start, NaiveDate::MAX).expect_err("no next day");
    assert!(error.is_horizon_out_of_range());
    assert_eq!(
        error.to_string().lines().next(),
        Some("planning horizon is out of range")
    );
}
