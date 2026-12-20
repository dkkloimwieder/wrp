//! Section 3.4 ordering with external identifiers in reverse lexical order.

use std::collections::BTreeMap;

use sched_core::fixture::{SnapshotBuilder, op_key};
use sched_core::{
    Capability, EdgeLag, ExceptionType, ExtKey, LoadTarget, OpKey, OrderRef,
    ResourceCapabilityWindow, ResourceSelector, SchedError, SchedTime, SchedulingResult,
    SchedulingSnapshot, SetupFrom, SetupMatrixEntry,
};

use super::{
    common::{checked, shuffle},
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

fn order_id(order: &mut OrderRef) -> &mut ExtKey {
    match order {
        OrderRef::WorkOrder(id)
        | OrderRef::Commitment(id)
        | OrderRef::PlannedOrder(id)
        | OrderRef::WhatIf(id) => id,
    }
}

fn visit_op(op: &mut OpKey, visit: &mut impl FnMut(&mut ExtKey)) {
    visit(order_id(&mut op.order_ref));
    visit(&mut op.op_id);
}

// Visit only typed keys. Durable names and exception text must be untouched.
fn visit_input(s: &mut SchedulingSnapshot, mut visit: impl FnMut(&mut ExtKey)) {
    for c in &mut s.calendars {
        visit(&mut c.calendar_id);
    }
    for table in &mut s.site_day_tables {
        visit(&mut table.id);
    }
    for bucket in &mut s.load_buckets {
        visit(&mut bucket.bucket_id);
    }
    for cap in &mut s.capabilities {
        visit(&mut cap.id);
    }
    for r in &mut s.resources {
        visit(&mut r.id);
        visit(&mut r.site_location_id);
        visit(&mut r.calendar_id);
    }
    for g in &mut s.resource_groups {
        visit(&mut g.id);
        visit(&mut g.site_location_id);
        g.member_resource_ids.iter_mut().for_each(&mut visit);
    }
    for w in &mut s.capability_windows {
        visit(&mut w.id);
        visit(&mut w.resource_id);
        visit(&mut w.capability_id);
    }
    for row in &mut s.setup_matrix {
        visit(&mut row.resource_id);
        if let SetupFrom::Family(id) = &mut row.from {
            visit(id);
        }
        visit(&mut row.to_family_id);
    }
    for (mut resource, mut family) in std::mem::take(&mut s.initial_setup_families) {
        visit(&mut resource);
        visit(&mut family);
        s.initial_setup_families.insert(resource, family);
    }
    for order in &mut s.orders {
        visit(order_id(&mut order.order_ref));
        visit(&mut order.site_location_id);
        visit(&mut order.item_id);
        for op in &mut order.operations {
            visit(&mut op.op_id);
            if let Some(id) = &mut op.setup_family_id {
                visit(id);
            }
            for req in &mut op.requirements {
                match &mut req.selector {
                    ResourceSelector::Specific(id) => visit(id),
                    ResourceSelector::Pool {
                        group_id,
                        required_capabilities,
                    } => {
                        visit(group_id);
                        required_capabilities.iter_mut().for_each(&mut visit);
                    }
                }
            }
        }
    }
    for edge in &mut s.precedence_edges {
        visit_op(&mut edge.predecessor, &mut visit);
        visit_op(&mut edge.successor, &mut visit);
        if let EdgeLag::WorkingDays {
            site_day_table_id, ..
        } = &mut edge.lag
        {
            visit(site_day_table_id);
        }
    }
}

fn restore(result: &mut SchedulingResult, original: &BTreeMap<ExtKey, ExtKey>) {
    let mut id = |k: &mut ExtKey| *k = original[k].clone();
    let target = move |t: &mut LoadTarget| match t {
        LoadTarget::Resource(resource) => id(resource),
        LoadTarget::Pool {
            group_id,
            required_capabilities,
        } => {
            id(group_id);
            required_capabilities.iter_mut().for_each(id);
        }
    };
    for op in &mut result.operations {
        visit_op(&mut op.op_key, &mut id);
    }
    for b in &mut result.bookings {
        visit_op(&mut b.op_key, &mut id);
        target(&mut b.target);
    }
    for row in &mut result.load_buckets {
        target(&mut row.target);
        id(&mut row.bucket_id);
    }
    for e in &mut result.exceptions {
        if let Some(order) = &mut e.order_ref {
            id(order_id(order));
        }
        if let Some(op) = &mut e.op_key {
            visit_op(op, &mut id);
        }
        if let Some(t) = &mut e.target {
            target(t);
        }
    }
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

fn check_shuffle_and_replacement(
    mut input: SchedulingSnapshot,
) -> Result<SchedulingResult, SchedError> {
    let baseline = checked(&input)?;
    shuffle(&mut input, [14; 32]);
    assert_eq!(checked(&input)?, baseline);

    let mut keys = std::collections::BTreeSet::new();
    visit_input(&mut input, |k| {
        keys.insert(k.clone());
    });
    let replacements: BTreeMap<_, _> = keys
        .into_iter()
        .rev()
        .enumerate()
        .map(|(i, old)| (old, key(&format!("new-{i:04}"))))
        .collect();
    visit_input(&mut input, |k| *k = replacements[k].clone());
    let mut result = checked(&input)?;
    let inverse = replacements.into_iter().map(|(a, b)| (b, a)).collect();
    restore(&mut result, &inverse);
    assert_eq!(result, baseline);
    Ok(baseline)
}

#[test]
fn scenario_14_shuffle_and_key_replacement_preserve_canonical_vectors() -> Result<(), SchedError> {
    assert_canonical(&check_shuffle_and_replacement(shop())?);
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

    let result = check_shuffle_and_replacement(b.build())?;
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
