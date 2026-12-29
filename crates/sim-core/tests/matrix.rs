//! The matrix of the conditions and the variants of the random events.

use rust_decimal::Decimal;
use serde_json::json;
use sim_core::fixture::settings;
use sim_core::matrix::matrix;
use sim_core::settings::{
    Change, Condition, Distribution, EventChoice, EventVariants, Events, LateVariant, Range,
    STORED_DATA, StopVariant,
};

fn range(low: i64, high: i64) -> Range {
    Range::normal(low.into(), high.into())
}

fn late(percent: i64, days: Range) -> LateVariant {
    LateVariant {
        percent: percent.into(),
        days,
    }
}

fn stored() -> Vec<Condition> {
    vec![Condition::new(STORED_DATA)]
}

fn names(matrix: &[Condition]) -> Vec<&str> {
    matrix.iter().map(|row| row.name.as_str()).collect()
}

/// The numbers of the variants as the stored settings have them.
fn choice(condition: &Condition) -> serde_json::Value {
    json!(condition.event_variants)
}

#[test]
fn without_events_the_entries_stay() {
    let mut entries = stored();
    entries.push(Condition {
        transfer_days: Some(Change::Set(3)),
        ..Condition::new("slow")
    });
    assert_eq!(matrix(&entries, &EventVariants::default()), entries);
}

#[test]
fn one_variant_counts_in_every_case_and_not_in_the_name() {
    let variants = EventVariants {
        run_time_pct: vec![range(0, 5)],
        ..EventVariants::default()
    };
    let made = matrix(&stored(), &variants);
    assert_eq!(names(&made), [STORED_DATA]);
    assert_eq!(choice(&made[0]), json!({"run_time_pct": 1}));
    let mut run = settings(10, &["base"]);
    run.event_variants = variants;
    assert!(!run.has_matrix());
    run.conditions = made;
    assert!(run.has_matrix());
    let expected = Events {
        run_time_pct: Some(range(0, 5)),
        ..Events::default()
    };
    assert_eq!(run.events_of(0), expected);
}

#[test]
fn the_entries_change_slowest_and_the_last_event_fastest() {
    let mut variants = EventVariants {
        setup_time_pct: vec![range(-10, 25)],
        run_time_pct: vec![range(10, 30), range(5, 5)],
        late_purchases: vec![late(20, range(1, 5)), late(40, range(5, 15))],
        ..EventVariants::default()
    };
    variants.late_purchases[1].days.distribution = Distribution::LongTail;
    let slow = Condition {
        supplier_lead_time_days: Some(Change::Percent(20.into())),
        ..Condition::new("slow")
    };
    let made = matrix(&[Condition::new("today"), slow], &variants);
    let run = ["Random run time: +10 to +30 %", "Random run time: +5 %"];
    let purchases = [
        "Late purchases: 20 %, 1 to 5 days",
        "Late purchases: 40 %, 5 to 15 days, long tail",
    ];
    let mut expected = Vec::new();
    for entry in ["today", "slow"] {
        for run in run {
            for purchases in purchases {
                expected.push(format!("{entry}; {run}; {purchases}"));
            }
        }
    }
    assert_eq!(names(&made), expected);
    assert_eq!(
        choice(&made[6]),
        json!({"setup_time_pct": 1, "run_time_pct": 2, "late_purchases": 1})
    );
    // The changes of the entry stay in each of its conditions.
    assert!(
        made[..4]
            .iter()
            .all(|row| row.supplier_lead_time_days.is_none())
    );
    assert!(
        made[4..]
            .iter()
            .all(|row| row.supplier_lead_time_days.is_some())
    );
}

#[test]
fn a_name_has_the_values_of_each_event() {
    let even = |range: Range| Range {
        distribution: Distribution::Even,
        ..range
    };
    let variants = EventVariants {
        setup_time_pct: vec![range(-10, 0), even(range(7, 7))],
        ..EventVariants::default()
    };
    // The stored data is left out before the events. A fixed value has no distribution.
    assert_eq!(
        names(&matrix(&stored(), &variants)),
        ["Random setup time: -10 to 0 %", "Random setup time: +7 %"]
    );
    let stop = |mean, repair_hours| StopVariant {
        mean_open_hours: Decimal::new(mean, 1),
        repair_hours,
    };
    let variants = EventVariants {
        assembly_scrap_pct: vec![range(0, 8), range(3, 3)],
        ..EventVariants::default()
    };
    assert_eq!(
        names(&matrix(&stored(), &variants)),
        ["Scrap of assemblies: 0 to 8 %", "Scrap of assemblies: 3 %"]
    );
    let variants = EventVariants {
        station_stops: vec![
            stop(2_000, even(range(1, 8))),
            stop(1_005, range(2, 2)),
            stop(10, range(0, 1)),
        ],
        ..EventVariants::default()
    };
    assert_eq!(
        names(&matrix(&stored(), &variants)),
        [
            "Station stops: every 200 open hours, repair 1 to 8 hours, even",
            "Station stops: every 100.5 open hours, repair 2 hours",
            "Station stops: every 1 open hour, repair 0 to 1 hour"
        ]
    );
    let variants = EventVariants {
        late_purchases: vec![late(10, range(1, 1)), late(10, even(range(0, 1)))],
        ..EventVariants::default()
    };
    assert_eq!(
        names(&matrix(&stored(), &variants)),
        [
            "Late purchases: 10 %, 1 day",
            "Late purchases: 10 %, 0 to 1 day, even"
        ]
    );
}

#[test]
fn a_name_that_exists_already_gets_a_number() {
    let variants = EventVariants {
        run_time_pct: vec![range(0, 0), range(5, 5)],
        ..EventVariants::default()
    };
    let entries = ["a", "a; Random run time: 0 %"].map(Condition::new);
    let without = EventVariants::default();
    let doubled = [entries[0].clone(), entries[0].clone()];
    assert_eq!(names(&matrix(&doubled, &without)), ["a", "a (2)"]);
    let made = matrix(&entries, &variants);
    let different: std::collections::BTreeSet<_> = names(&made).into_iter().collect();
    assert_eq!(different.len(), 4);
}

#[test]
fn the_matrix_of_valid_settings_is_valid() {
    let mut run = settings(10, &["base"]);
    run.conditions[0].name = "x".repeat(200);
    run.event_variants.run_time_pct = (0..1000).map(|n| range(n, n)).collect();
    assert!(run.validate(8).is_ok());
    run.conditions = matrix(&run.conditions, &run.event_variants);
    assert_eq!((run.cases(), run.replans()), (1000, Some(10000)));
    // The names of the matrix are longer than the limit for a name.
    assert!(run.validate(8).is_ok());
    run.conditions[3].event_variants = EventChoice::default();
    assert!(run.validate(8).is_err());
    run.conditions.truncate(1);
    run.event_variants.run_time_pct = (0..1001).map(|n| range(n, n)).collect();
    run.conditions = vec![Condition::new("one")];
    assert!(run.validate(8).is_err());
}
