//! Section 3.4 ordering with external identifiers in reverse lexical order.

use sched_core::fixture::{SnapshotBuilder, op_key};
use sched_core::{
    Capability, EdgeLag, ExceptionType, LoadTarget, ResourceCapabilityWindow, ResourceSelector,
    SchedError, SchedTime, SchedulingResult, SchedulingSnapshot, SetupFrom, SetupMatrixEntry,
};

use super::{
    common::{keys::check_shuffle_and_replacement, shuffle},
    fixed, key,
};

fn shop() -> SchedulingSnapshot {
    let mut b = SnapshotBuilder::default();
    let split = b.calendar("split", &[(0, 2), (3, 10)]);
    let full = b.calendar("full", &[(0, 10)]);
    let saw = b.resource("saw", &split);
    let mill = b.resource("mill", &full);
    let members = [saw.clone(), mill.clone()];
    let team = b.pool("team", &members);
    let crew = b.pool("crew", &members);
    let saw = ResourceSelector::Specific(saw);
    let mill = ResourceSelector::Specific(mill);
    b.bucket("whole", 0, 10);
    b.bucket("early", 0, 2);
    let receiving = b.site_day_table("receiving", &[(0, 10, 5)]);
    b.site_day_table("shipping", &[(0, 10, 8)]);

    // Line numbers deliberately disagree with the operation names.
    let mut cut = fixed("z-cut", 1, &saw, 2);
    cut.prior_planned_start_s = Some(SchedTime(-1));
    cut.base_setup_seconds = 1;
    cut.setup_family_id = Some(key("blue"));
    let parts = b.order("parts", 5, [cut, fixed("a-trim", 2, &mill, 2)]);
    let mut pack = fixed("y-pack", 1, &team, 2);
    pack.prior_planned_start_s = Some(SchedTime(-2));
    let goods = b.order("goods", 9, [pack, fixed("b-ship", 2, &crew, 1)]);
    b.edge(
        op_key(&parts, "a-trim"),
        op_key(&goods, "y-pack"),
        EdgeLag::WallSeconds(1),
    );
    b.edge(
        op_key(&parts, "z-cut"),
        op_key(&goods, "y-pack"),
        EdgeLag::WorkingDays {
            site_day_table_id: receiving,
            days: 0,
        },
    );
    b.order("extra", 3, [fixed("rip", 1, &saw, 3)]);
    b.order("rush", 10, [fixed("bore", 1, &mill, 3)]);
    b.order("spare", 10, [fixed("slot", 1, &mill, 3)]);

    let mut s = b.build();
    for (resource, skill, window) in [("saw", "cutting", "w1"), ("mill", "milling", "w2")] {
        s.capabilities.push(Capability {
            id: key(skill),
            durable_key: skill.into(),
        });
        s.capability_windows.push(ResourceCapabilityWindow {
            id: key(window),
            resource_id: key(resource),
            capability_id: key(skill),
            effective_from_s: None,
            expires_at_s: None,
        });
        s.initial_setup_families.insert(key(resource), key("red"));
        s.setup_matrix.push(SetupMatrixEntry {
            resource_id: key(resource),
            from: SetupFrom::Family(key("red")),
            to_family_id: key("blue"),
            setup_seconds: 8,
        });
    }
    s
}

fn target_name(t: &LoadTarget) -> &str {
    match t {
        LoadTarget::Resource(id) | LoadTarget::Pool { group_id: id, .. } => &id.0,
    }
}

fn assert_canonical(result: &SchedulingResult) {
    use ExceptionType::{CapacityOverload, InsufficientLeadTime, LateFinish, OverdueStart};
    let ops: Vec<_> = result
        .operations
        .iter()
        .map(|op| op.op_key.op_id.0.as_str())
        .collect();
    assert_eq!(
        ops,
        ["rip", "y-pack", "b-ship", "z-cut", "a-trim", "bore", "slot"]
    );
    let bookings: Vec<_> = result
        .bookings
        .iter()
        .map(|b| (b.op_key.op_id.0.as_str(), b.start_s.0))
        .collect();
    assert_eq!(
        bookings,
        [
            ("rip", 0),
            ("rip", 3),
            ("y-pack", 7),
            ("b-ship", 9),
            ("z-cut", 0),
            ("z-cut", 1),
            ("z-cut", 3),
            ("a-trim", 4),
            ("bore", 0),
            ("slot", 0),
        ]
    );
    let loads: Vec<_> = result
        .load_buckets
        .iter()
        .map(|b| (target_name(&b.target), b.bucket_end_s.0))
        .collect();
    assert_eq!(
        loads,
        [
            ("mill", 2),
            ("mill", 10),
            ("saw", 2),
            ("saw", 10),
            ("crew", 10),
            ("team", 10)
        ]
    );
    let exceptions: Vec<_> = result
        .exceptions
        .iter()
        .map(|e| {
            let subject = e
                .op_key
                .as_ref()
                .map(|op| op.op_id.0.as_str())
                .or_else(|| e.target.as_ref().map(target_name));
            (e.exception_type, subject)
        })
        .collect();
    assert_eq!(
        exceptions,
        [
            (OverdueStart, Some("y-pack")),
            (OverdueStart, Some("z-cut")),
            (InsufficientLeadTime, Some("rip")),
            (InsufficientLeadTime, Some("y-pack")),
            (InsufficientLeadTime, Some("b-ship")),
            (InsufficientLeadTime, Some("z-cut")),
            (InsufficientLeadTime, Some("a-trim")),
            (CapacityOverload, Some("mill")),
            (CapacityOverload, Some("saw")),
            (LateFinish, Some("rip")),
            (LateFinish, Some("b-ship")),
            (LateFinish, Some("a-trim")),
        ]
    );
}

#[test]
fn scenario_14_shuffle_and_key_replacement_preserve_canonical_vectors() -> Result<(), SchedError> {
    assert_canonical(&check_shuffle_and_replacement(shop(), [14; 32])?);
    Ok(())
}

#[test]
fn scenario_14_shared_keys_preserve_orders_and_targets() -> Result<(), SchedError> {
    let mut b = SnapshotBuilder::default();
    let open = b.calendar("open", &[(0, 10)]);
    let saw = b.resource("cut", &open);
    let group = b.pool("cut", std::slice::from_ref(&saw));
    let machine = ResourceSelector::Specific(saw.clone());
    let parts = b.order("parts", 10, [fixed("cut", 1, &machine, 2)]);
    let mut finish = fixed("cut", 1, &group, 3);
    finish.prior_planned_start_s = Some(SchedTime(-1));
    let cut = b.order("cut", 10, [finish]);
    let first = op_key(&parts, "cut");
    let last = op_key(&cut, "cut");
    b.edge(first.clone(), last.clone(), EdgeLag::WallSeconds(1));
    b.bucket("all", 0, 10);

    let result = check_shuffle_and_replacement(b.build(), [14; 32])?;
    let resource = LoadTarget::Resource(saw);
    let pool = LoadTarget::Pool {
        group_id: key("cut"),
        required_capabilities: vec![],
    };
    // The dependent order sorts first. Resource loads precede pool loads.
    assert_eq!(super::windows(&result), [Some((3, 6)), Some((0, 2))]);
    let bookings: Vec<_> = result
        .bookings
        .iter()
        .map(|b| (&b.op_key, &b.target))
        .collect();
    assert_eq!(bookings, [(&last, &pool), (&first, &resource)]);
    let loads: Vec<_> = result
        .load_buckets
        .iter()
        .map(|b| (&b.target, b.load_seconds, b.capacity_seconds))
        .collect();
    assert_eq!(loads, [(&resource, 2, 10), (&pool, 3, 10)]);
    assert_eq!(
        super::exceptions(&result),
        [(ExceptionType::OverdueStart, Some(-1))]
    );
    assert_eq!(result.exceptions[0].op_key.as_ref(), Some(&last));
    assert_eq!(result.exceptions[0].order_ref.as_ref(), Some(&cut));
    Ok(())
}

#[test]
fn scenario_14_finite_ties_use_order_keys_with_shuffled_pins() -> Result<(), SchedError> {
    use sched_core::fixture::{frozen, in_progress};
    use sched_core::{
        BookingPhase::{Run, Setup},
        DispatchPolicy::{CriticalRatio, Edd, PriorityEdd},
        OperationScheduleStatus::{Pinned, Scheduled},
    };
    for policy in [Edd, PriorityEdd, CriticalRatio] {
        let mut b = SnapshotBuilder::default();
        b.finite(policy);
        let cal = b.calendar("open", &[(0, 20)]);
        let id = b.resource("saw", &cal);
        let machine = ResourceSelector::Specific(id.clone());
        let mut freeze = fixed("freeze", 1, &machine, 9);
        freeze.pin = Some(frozen(&id, &[(Setup, 6, 7), (Run, 7, 9)]));
        let mut wip = fixed("started", 1, &machine, 3);
        wip.pin = Some(in_progress(&id, -1, 1));
        b.order("D", 20, [freeze]);
        b.order("C", 20, [wip]);
        b.order("B", 10, [fixed("first", 1, &machine, 2)]);
        b.order("A", 10, [fixed("last", 1, &machine, 2)]);
        let result = check_shuffle_and_replacement(b.build(), [14; 32])?;
        let rows: Vec<_> = result
            .operations
            .iter()
            .map(|o| {
                (
                    o.op_key.op_id.0.as_str(),
                    o.status,
                    o.tardiness_seconds,
                    o.blocking_reason,
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("last", Scheduled, 0, None),
                ("first", Scheduled, 0, None),
                ("started", Pinned, 0, None),
                ("freeze", Pinned, 0, None)
            ]
        );
        assert_eq!(
            super::windows(&result),
            [Some((2, 4)), Some((4, 6)), Some((-1, 2)), Some((6, 9))]
        );
        assert!(result.exceptions.is_empty());
        let bookings: Vec<_> = result
            .bookings
            .iter()
            .map(|b| {
                assert_eq!(b.target, LoadTarget::Resource(id.clone()));
                (b.op_key.op_id.0.as_str(), b.phase, b.start_s.0, b.end_s.0)
            })
            .collect();
        assert_eq!(
            bookings,
            [
                ("last", Run, 2, 4),
                ("first", Run, 4, 6),
                ("started", Run, 0, 2),
                ("freeze", Setup, 6, 7),
                ("freeze", Run, 7, 9)
            ]
        );
    }
    Ok(())
}

#[test]
fn scenario_14_permutation_moves_frozen_segments() {
    use sched_core::{BookingPhase::Run, PinnedState};
    let mut s = super::single();
    s.orders[0].operations[0].pin = Some(sched_core::fixture::frozen(
        &key("saw"),
        &[(Run, 0, 1), (Run, 2, 4)],
    ));
    shuffle(&mut s, [14; 32]);
    let Some(PinnedState::FrozenSchedule { bookings, .. }) = &s.orders[0].operations[0].pin else {
        unreachable!("missing frozen schedule")
    };
    assert_eq!(bookings[0].start_s, SchedTime(2));
}
