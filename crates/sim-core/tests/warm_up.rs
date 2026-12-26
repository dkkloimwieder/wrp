//! The longest chain of lead times.

#![expect(clippy::unwrap_used, reason = "a failed step stops the test")]

use std::collections::BTreeSet;

use mrp_core::fixture::SnapshotBuilder;
use mrp_core::{NodeKey, PlanningSnapshot, PoolNodeKey};
use sim_core::conditions::apply;
use sim_core::input::{PlanningInputs, SalesDetails};
use sim_core::settings::{Change, Condition};
use sim_core::warm_up::longest_chain;

fn chain(snapshot: &PlanningSnapshot, sold: &[&PoolNodeKey]) -> u32 {
    let sold: BTreeSet<_> = sold
        .iter()
        .map(|node| NodeKey {
            item_id: node.item_id.clone(),
            site_location_id: node.site_location_id.clone(),
        })
        .collect();
    longest_chain(snapshot, &sold).unwrap()
}

struct Chain {
    pump: PoolNodeKey,
    frame: PoolNodeKey,
    snapshot: PlanningSnapshot,
}

/// A pump from a frame and a cheap part. Another site buys the steel of the frame.
fn pump(steel_days: u32) -> Chain {
    let mut b = SnapshotBuilder::default();
    let calendar = b.calendar(0b111_1111);
    let other = b.site(&calendar);
    let [pump, frame, steel, screw] = ["pump", "frame", "steel", "screw"].map(|n| b.item(n));
    let far = b.item_at("steel", &other);
    b.buy(&far, steel_days);
    b.transfer(&steel, &other, 3);
    b.buy(&screw, 9);
    let revision = b.bom(&frame);
    b.component(&revision, &steel, 2);
    b.make(&frame, &revision, 5);
    let revision = b.bom(&pump);
    b.component(&revision, &frame, 1);
    b.component(&revision, &screw, 4);
    b.make(&pump, &revision, 2);
    Chain {
        pump,
        frame,
        snapshot: b.build(),
    }
}

#[test]
fn the_parts_come_first_and_the_longest_path_counts() {
    let chains = pump(20);
    assert_eq!(chain(&chains.snapshot, &[&chains.frame]), 20 + 3 + 5);
    let both = [&chains.pump, &chains.frame];
    assert_eq!(chain(&chains.snapshot, &both), 20 + 3 + 5 + 2);
    // Now the screw is the slow part.
    let chains = pump(0);
    assert_eq!(chain(&chains.snapshot, &[&chains.pump]), 9 + 2);
    assert_eq!(chain(&chains.snapshot, &[]), 0);
}

#[test]
fn working_days_goods_processing_and_the_preferred_source_count() {
    let mut chains = pump(20);
    let data = &mut chains.snapshot;
    let days = |data: &PlanningSnapshot, node: &PoolNodeKey| chain(data, &[node]);
    // The steel is ready after 23 days, on a Wednesday. The frame then needs one working week.
    data.calendars[0].workday_mask = 0b001_1111;
    assert_eq!(days(data, &chains.frame), 30);
    let steel = data
        .policies
        .iter_mut()
        .find(|row| row.item_id.0 == "steel" && row.site_location_id.0 == "site");
    steel.unwrap().gr_processing_days = 3;
    // Three more working days, so the frame starts on the Monday.
    assert_eq!(days(data, &chains.frame), 28 + 7);

    // A second source of the frame counts only if it is the preferred one.
    let frame = data.sources.iter().position(|row| row.item_id.0 == "frame");
    let mut quick = data.sources[frame.unwrap()].clone();
    quick.id.0 = "quick".into();
    quick.lead_time_days = 0;
    quick.priority = 2;
    data.sources.push(quick);
    assert_eq!(days(data, &chains.frame), 28 + 7);
    data.sources[frame.unwrap()].priority = 3;
    assert_eq!(days(data, &chains.frame), 28);
}

#[test]
fn a_slow_condition_makes_the_chain_longer() {
    let chains = pump(20);
    let of = |condition: &Condition| {
        let details = SalesDetails::default();
        let mut inputs = PlanningInputs::new(chains.snapshot.clone(), &details, vec![]).unwrap();
        apply(&mut inputs, condition, 1).unwrap();
        chain(&inputs.snapshot, &[&chains.pump])
    };
    let stored = Condition::new("stored data");
    assert_eq!(of(&stored), 20 + 3 + 5 + 2);
    let suppliers = Condition {
        supplier_lead_time_days: Some(Change::Percent(50.into())),
        ..stored.clone()
    };
    assert_eq!(of(&suppliers), 30 + 3 + 5 + 2);
    let transfers = Condition {
        transfer_days: Some(Change::Set(14)),
        ..suppliers
    };
    assert_eq!(of(&transfers), 30 + 14 + 5 + 2);
}

#[test]
fn a_phantom_passes_on_the_dates_of_its_parts() {
    let mut chains = pump(20);
    let mut policies = chains.snapshot.policies.iter_mut();
    let frame = policies.find(|row| row.item_id.0 == "frame").unwrap();
    frame.phantom = true;
    assert_eq!(chain(&chains.snapshot, &[&chains.pump]), 23 + 2);
}
