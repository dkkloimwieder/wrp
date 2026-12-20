//! Relabel external keys in reverse lexical order without rewriting business keys.

use super::{checked, shuffle};
use sched_core::{
    EdgeLag, ExtKey, LoadTarget, LockedState, OpKey, OrderRef, ResourceSelector, SchedError,
    SchedulingResult, SchedulingSnapshot, SetupFrom,
};
use std::collections::BTreeMap;

fn order_id(order: &mut OrderRef) -> &mut ExtKey {
    match order {
        OrderRef::WorkOrder(id)
        | OrderRef::FirmPlannedOrder(id)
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
            match &mut op.lock {
                Some(LockedState::FrozenSchedule { bookings, .. }) => {
                    for booking in bookings {
                        visit(&mut booking.resource_id);
                    }
                }
                Some(LockedState::InProgress { assignments, .. }) => {
                    for assignment in assignments {
                        visit(&mut assignment.resource_id);
                    }
                }
                None => {}
            }
            for req in &mut op.requirements {
                match &mut req.selector {
                    ResourceSelector::Specific(id) => visit(id),
                    ResourceSelector::Group {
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
        LoadTarget::Group {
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

/// Compares all canonical result vectors before and after shuffling and relabeling.
pub fn check_shuffle_and_replacement(
    mut input: SchedulingSnapshot,
    seed: [u8; 32],
) -> Result<SchedulingResult, SchedError> {
    let baseline = checked(&input)?;
    shuffle(&mut input, seed);
    assert_eq!(checked(&input)?, baseline);

    let mut keys = std::collections::BTreeSet::new();
    visit_input(&mut input, |k| {
        keys.insert(k.clone());
    });
    let replacements: BTreeMap<_, _> = keys
        .into_iter()
        .rev()
        .enumerate()
        .map(|(i, old)| (old, ExtKey(format!("new-{i:04}"))))
        .collect();
    visit_input(&mut input, |k| *k = replacements[k].clone());
    let mut result = checked(&input)?;
    let inverse = replacements.into_iter().map(|(a, b)| (b, a)).collect();
    restore(&mut result, &inverse);
    assert_eq!(result, baseline);
    Ok(baseline)
}
