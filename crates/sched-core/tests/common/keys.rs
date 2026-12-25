//! Relabel external keys in reverse lexical order without rewriting business keys.

use super::{checked, shuffle};
use sched_core::{
    EdgeLag, ExtKey, LoadTarget, NodeKey, OpKey, OrderRef, ResourceSelector, SchedError,
    SchedulingResult, SchedulingSnapshot, SetupFrom, TransferRef,
};
use std::collections::BTreeMap;

pub fn source_key(order: &mut OrderRef) -> &mut ExtKey {
    match order {
        OrderRef::WorkOrder(id) | OrderRef::FirmPlannedOrder(id) | OrderRef::PlannedOrder(id) => id,
    }
}

pub fn visit_op(op: &mut OpKey, visit: &mut impl FnMut(&mut ExtKey)) {
    visit(source_key(&mut op.order_ref));
    visit(&mut op.op_id);
}

pub fn transfer_key(transfer: &mut TransferRef) -> &mut ExtKey {
    match transfer {
        TransferRef::PlannedOrder(id)
        | TransferRef::FirmPlannedOrder(id)
        | TransferRef::TransferOrderLine(id) => id,
    }
}

pub fn visit_node(node: &mut NodeKey, visit: &mut impl FnMut(&mut ExtKey)) {
    match node {
        NodeKey::Operation(op) => visit_op(op, visit),
        NodeKey::Transfer(id) => visit(transfer_key(id)),
    }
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
        visit(source_key(&mut order.order_ref));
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
        visit_node(&mut edge.predecessor, &mut visit);
        visit_node(&mut edge.successor, &mut visit);
        if let EdgeLag::WorkingDays {
            site_day_table_id, ..
        } = &mut edge.lag
        {
            visit(site_day_table_id);
        }
    }
    for transfer in &mut s.transfers {
        visit(transfer_key(&mut transfer.transfer_ref));
        visit(&mut transfer.item_id);
        visit(&mut transfer.src_site_location_id);
        visit(&mut transfer.dst_site_location_id);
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
    for t in &mut result.transfers {
        id(transfer_key(&mut t.transfer_ref));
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
            id(source_key(order));
        }
        if let Some(op) = &mut e.op_key {
            visit_op(op, &mut id);
        }
        if let Some(transfer) = &mut e.transfer_ref {
            id(transfer_key(transfer));
        }
        if let Some(t) = &mut e.target {
            target(t);
        }
    }
}

/// Replaces every external key and returns the new key of each old one.
pub fn relabel(input: &mut SchedulingSnapshot) -> BTreeMap<ExtKey, ExtKey> {
    let mut keys = std::collections::BTreeSet::new();
    visit_input(input, |k| {
        keys.insert(k.clone());
    });
    let replacements: BTreeMap<_, _> = keys
        .into_iter()
        .rev()
        .enumerate()
        .map(|(i, old)| (old, ExtKey(format!("new-{i:04}"))))
        .collect();
    visit_input(input, |k| *k = replacements[k].clone());
    replacements
}

/// Compares all canonical result vectors before and after shuffling and relabeling.
pub fn check_shuffle_and_replacement(
    mut input: SchedulingSnapshot,
    seed: [u8; 32],
) -> Result<SchedulingResult, SchedError> {
    let baseline = checked(&input)?;
    shuffle(&mut input, seed);
    assert_eq!(checked(&input)?, baseline);

    let replacements = relabel(&mut input);
    let mut result = checked(&input)?;
    let inverse = replacements.into_iter().map(|(a, b)| (b, a)).collect();
    restore(&mut result, &inverse);
    assert_eq!(result, baseline);
    Ok(baseline)
}
