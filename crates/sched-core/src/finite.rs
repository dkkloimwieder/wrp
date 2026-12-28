//! Finite-capacity forward placement (section 4.4).

use crate::shared::Profile;
use rust_decimal::Decimal;
use std::cmp::Ordering;

use std::collections::BTreeMap;

use crate::crp::{OperationWindow, Placement, Projection};
use crate::validate::{Validated, op_sort_key};
use crate::{
    BookingPhase, Direction, ExceptionType, ExtKey, LoadTarget, MaterialConstraintMode,
    MaterialStatus, NodeKey, PriorityPolicy, ResourceBooking, RunDuration, SchedError, SchedTime,
    ScheduleConfig, SchedulingResult, SchedulingSnapshot, TimeInterval, crp,
};

struct Need {
    required: Decimal,
    date: SchedTime,
    consumed: Decimal,
}
type Needs<'a> = BTreeMap<&'a NodeKey, BTreeMap<usize, Need>>;

#[derive(Default)]
pub(crate) struct Limits {
    pub parts: BTreeMap<NodeKey, crate::material::PartDates>,
    pub makers: BTreeMap<NodeKey, (NodeKey, crate::EdgeLag)>,
}

/// Places ready work in priority order.
///
/// A ready transfer precedes every pick, because it uses no resource. Its
/// receiving work then takes part in the next pick.
///
/// Also return the operations and transfers in the order of their placement,
/// including those without a place. Each one follows its predecessors.
///
/// # Errors
///
/// Return an error for unrepresentable arithmetic.
/// Infeasible placements are operation outcomes.
pub(crate) fn schedule<'v>(
    snapshot: &SchedulingSnapshot,
    view: &'v Validated<'_>,
    mut limits: Option<&mut Limits>,
) -> Result<(SchedulingResult, Vec<&'v NodeKey>), SchedError> {
    let config = &snapshot.config;
    let mut placements = BTreeMap::new();
    let mut sequence = Vec::with_capacity(view.topological_order.len());
    let mut occupied = Occupancy::new();
    let baselines = crp::baselines(view, config)?;
    let mut pending = BTreeMap::new();
    let mut ready = BTreeMap::new();
    for (rank, key) in pick_order(view, config.priority_policy)?
        .into_iter()
        .enumerate()
    {
        let count = view.predecessors[key].len();
        pending.insert(key, (rank, count));
        if count == 0 {
            ready.insert(rank, key);
        }
    }

    let mut profiles = Vec::new();
    let mut consumers = Vec::new();
    let mut needs = Needs::new();
    let mut outputs = BTreeMap::new();
    if config.material_mode == MaterialConstraintMode::On {
        for (i, p) in snapshot.pools.iter().enumerate() {
            profiles.push(crate::shared::Profile::new(p, config.horizon_end_at)?);
            let mut ranks = BTreeMap::new();
            for (k, q, t) in &p.needs {
                let Some(&(rank, _)) = pending.get(k) else {
                    return Err(crate::error::missing_reference("unknown shared consumer"));
                };
                ranks.insert(rank, k);
                for target in std::iter::once(k).chain(p.upfront.get(k)) {
                    let row = needs.entry(target).or_default().entry(i).or_insert(Need {
                        required: Decimal::ZERO,
                        date: *t,
                        consumed: Decimal::ZERO,
                    });
                    let increase = |amount: Decimal| {
                        amount
                            .checked_add(*q)
                            .ok_or_else(|| crate::error::invalid_snapshot("shared need overflow"))
                    };
                    row.required = increase(row.required)?;
                    row.date = row.date.min(*t);
                    if target == k {
                        row.consumed = increase(row.consumed)?;
                    }
                }
            }
            consumers.push(ranks);
            for (k, q, lag) in &p.outputs {
                outputs
                    .entry(k)
                    .or_insert_with(Vec::new)
                    .push((i, *q, lag.as_ref()));
            }
        }
    }
    let mut arrivals: BTreeMap<_, (&str, &NodeKey, Option<&crate::EdgeLag>)> = BTreeMap::new();
    let mut waits = BTreeMap::new();
    let mut waiting: BTreeMap<usize, &NodeKey> = BTreeMap::new();
    let mut blocked = vec![std::collections::BTreeSet::new(); profiles.len()];
    let mut reasons: BTreeMap<&NodeKey, (usize, String)> = BTreeMap::new();
    let mut retry = false;
    let mut progress = false;
    let mut claims: BTreeMap<usize, (usize, Profile)> = BTreeMap::new();
    'pick: while !ready.is_empty() || !waiting.is_empty() {
        if ready.is_empty() {
            if retry && !progress {
                for (_, key) in waiting {
                    let Some(&(i, _)) = reasons.get(key) else {
                        placements
                            .insert(key, unscheduled(view, key, ExceptionType::NoFitInHorizon)?);
                        sequence.push(key);
                        continue;
                    };
                    if let Some(trace) = limits.as_mut() {
                        let pool = &snapshot.pools[i];
                        trace.parts.entry(key.clone()).or_default().insert(
                            std::sync::Arc::new(crate::material::PartItem {
                                number: pool.item.clone(),
                                id: pool.item_id.clone(),
                            }),
                            None,
                        );
                    }
                    placements.insert(
                        key,
                        unscheduled(view, key, ExceptionType::MaterialUnavailable)?,
                    );
                    sequence.push(key);
                }
                break;
            }
            progress = false;
            claims.clear();
            retry = true;
            ready.append(&mut waiting);
        }
        let Some((rank, key)) = ready.pop_first() else {
            break;
        };
        let mut at = SchedTime(0);
        let mut limit_by = None;
        let placement = loop {
            let from = at;
            let mut shortage = None;
            if let Some(parts) = needs.get(key) {
                let status = match key {
                    NodeKey::Operation(k) => view.operations[k].material_status,
                    NodeKey::Transfer(k) => view.transfers[k].material_status,
                };
                if let MaterialStatus::ReadyAt(t) = status {
                    at = at.max(t);
                }
                let Some(t) =
                    crp::earliest_without_material(view, key, config.horizon_end_at, |k| {
                        placements
                            .get(k)
                            .and_then(|p: &Placement| p.window.ok().map(|w| w.1))
                    })
                else {
                    break unscheduled(
                        view,
                        key,
                        if status == MaterialStatus::UnknownBlocked {
                            ExceptionType::MaterialUnavailable
                        } else {
                            ExceptionType::NoFitInHorizon
                        },
                    )?;
                };
                at = at.max(t);
                for (&i, need) in parts {
                    let q = need.required;
                    // In a run of waiting candidates, add each earlier claim only once.
                    if !retry
                        && profiles[i].can_cover(q)
                        && consumers[i]
                            .first_key_value()
                            .is_some_and(|(&r, _)| r < rank)
                    {
                        let (next, profile) =
                            claims.entry(i).or_insert_with(|| (0, profiles[i].clone()));
                        for &other in consumers[i].range(*next..rank).map(|(_, k)| k) {
                            let earlier = &needs[other][&i];
                            if let Some(limit) = claim_time(
                                view,
                                snapshot,
                                other,
                                &placements,
                                &needs,
                                &profiles,
                                (i, earlier.date),
                            )? {
                                profile.take(limit, earlier.consumed)?;
                            }
                        }
                        *next = rank;
                    }
                    let profile = claims.get(&i).map_or(&profiles[i], |c| &c.1);
                    let first = profile.first(at, q)?;
                    match first {
                        Ok(t) => {
                            if t > at {
                                limit_by = Some((i, Some(t)));
                            }
                            at = t;
                        }
                        Err(missing) => {
                            blocked[i].insert(rank);
                            shortage = Some((
                                i,
                                format!("{} missing {missing} units", snapshot.pools[i].item),
                            ));
                            break;
                        }
                    }
                }
            }
            if let Some(reason) = shortage {
                reasons.insert(key, reason);
                waiting.insert(rank, key);
                continue 'pick;
            }
            let deadline = limit_by
                .and_then(|_| baselines.get(key))
                .map(|b| b.latest_finish_at);
            let placement = place(
                view,
                config,
                key,
                &placements,
                &occupied,
                (at, deadline),
                |time| {
                    if let Some(parts) = needs.get(key) {
                        for (&i, need) in parts {
                            let q = need.required;
                            let profile = claims.get(&i).map_or(&profiles[i], |c| &c.1);
                            if profile.expires_between(from, time)
                                && profile.first(time, q)? != Ok(time)
                            {
                                return Ok(false);
                            }
                        }
                    }
                    Ok(true)
                },
            )?;
            if placement.window == Err(ExceptionType::NoFitInHorizon)
                && let Some((i, _)) = limit_by
                && (!retry || pending_maker(&snapshot.pools[i], &placements))
            {
                reasons.remove(key);
                waiting.insert(rank, key);
                for &pool in needs[key].keys() {
                    blocked[pool].insert(rank);
                }
                continue 'pick;
            }
            // Another part or a closed shift can move the start past expiry.
            // Every retry moves the lower bound strictly forward.
            if let Ok((start, _)) = placement.window
                && start > from
                && needs.get(key).is_some_and(|parts| {
                    parts
                        .keys()
                        .any(|&i| profiles[i].expires_between(from, start))
                })
            {
                at = start;
                continue;
            }
            break placement;
        };
        claims.clear();
        progress = true;
        if let Some((i, ready)) = limit_by {
            let pool = &snapshot.pools[i];
            if let Some(trace) = limits.as_mut() {
                if let Some((_, maker, lag)) = ready.and_then(|t| arrivals.get(&(i, t))) {
                    trace.makers.insert(
                        key.clone(),
                        (
                            (*maker).clone(),
                            lag.cloned().unwrap_or(crate::EdgeLag::WallSeconds(0)),
                        ),
                    );
                } else {
                    let item = std::sync::Arc::new(crate::material::PartItem {
                        number: pool.item.clone(),
                        id: pool.item_id.clone(),
                    });
                    trace
                        .parts
                        .entry(key.clone())
                        .or_default()
                        .insert(item, ready);
                }
            }
            if let Some(t) = ready {
                let name = arrivals.get(&(i, t)).map(|r| r.0).or_else(|| {
                    pool.receipts
                        .iter()
                        .find(|r| r.at == t)
                        .map(|r| r.name.as_str())
                });
                if let Some(name) = name {
                    waits.insert(key, format!("{} ready from {name}", pool.item));
                }
            }
        }
        if let Some(parts) = needs.get(key) {
            for &i in parts.keys() {
                consumers[i].remove(&rank);
            }
        }
        if let Ok((start, end)) = placement.window {
            if start < end
                && let Some(LoadTarget::Resource(id)) =
                    placement.bookings.first().map(|b| &b.target)
            {
                let busy = occupied.entry(id.clone()).or_default();
                // Merge touching neighbors so a run of consecutive jobs costs one retry.
                let first = busy.partition_point(|i| i.end_at < start);
                let limit = busy.partition_point(|i| i.start_at <= end);
                let mut span = TimeInterval {
                    start_at: start,
                    end_at: end,
                };
                for neighbor in &busy[first..limit] {
                    span.start_at = span.start_at.min(neighbor.start_at);
                    span.end_at = span.end_at.max(neighbor.end_at);
                }
                busy.splice(first..limit, [span]);
            }

            if let Some(parts) = needs.get(key) {
                for (&i, need) in parts {
                    if !need.consumed.is_zero() {
                        profiles[i].take(start, need.consumed)?;
                    }
                }
            }
            if let Some(rows) = outputs.get(key) {
                for &(i, q, lag) in rows {
                    if let Some(t) = crate::shared::usable(snapshot, end, lag) {
                        profiles[i].change(t, q)?;
                        let name = match key {
                            NodeKey::Operation(k) => view.orders[&k.order_ref].durable_key.as_str(),
                            NodeKey::Transfer(id) => view.transfers[id].durable_key.as_str(),
                        };
                        arrivals.insert((i, t), (name, key, lag));
                        for rank in std::mem::take(&mut blocked[i]) {
                            if let Some(k) = waiting.remove(&rank) {
                                ready.insert(rank, k);
                            }
                        }
                    }
                }
            }
        }
        let scheduled = placement.window.is_ok();
        placements.insert(key, placement);
        sequence.push(key);
        if !scheduled {
            continue;
        }
        if outputs.contains_key(key) {
            retry = false;
        }
        for (succ, _) in &view.successors[key] {
            let Some((rank, count)) = pending.get_mut(succ) else {
                unreachable!("every successor has a rank");
            };
            *count = count.checked_sub(1).unwrap_or_else(|| {
                unreachable!("each outgoing edge must match a pending predecessor")
            });
            if *count == 0 {
                ready.insert(*rank, succ);
            }
        }
    }
    // Only successful placements release successors. Visit the blocked
    // remainder in graph order so each failure reaches its direct successors.
    for key in &view.topological_order {
        if !placements.contains_key(key) {
            assert!(
                view.predecessors[key]
                    .iter()
                    .any(|(p, _)| placements[p].window.is_err()),
                "selection missed a ready operation {key:?}"
            );
            placements.insert(
                key,
                unscheduled(view, key, ExceptionType::PredecessorUnscheduled)?,
            );
            sequence.push(key);
        }
    }
    let mut result = crp::report(view, placements, &baselines)?;
    if !profiles.is_empty() {
        result.placement_order = sequence.iter().copied().cloned().collect();
    }
    for e in &mut result.exceptions {
        let Some(k) = e
            .op_key
            .clone()
            .map(NodeKey::Operation)
            .or_else(|| e.transfer_ref.clone().map(NodeKey::Transfer))
        else {
            continue;
        };
        if e.exception_type == ExceptionType::MaterialUnavailable
            && let Some((_, reason)) = reasons.get(&k)
        {
            e.reason.clone_from(reason);
        } else if let Some(wait) = waits.get(&k) {
            e.reason.push_str(". ");
            e.reason.push_str(wait);
        }
    }
    Ok((result, sequence))
}

fn pending_maker(pool: &crate::shared::Pool, placed: &BTreeMap<&NodeKey, Placement>) -> bool {
    pool.outputs.iter().any(|(k, _, _)| !placed.contains_key(k))
}

// Project unfinished predecessors with their own parts and calendars.
fn claim_time(
    view: &Validated<'_>,
    snapshot: &SchedulingSnapshot,
    key: &NodeKey,
    placed: &BTreeMap<&NodeKey, Placement>,
    needs: &Needs<'_>,
    profiles: &[Profile],
    (pool, date): (usize, SchedTime),
) -> Result<Option<SchedTime>, SchedError> {
    let config = &snapshot.config;
    let mut ends = BTreeMap::new();
    let mut stack = vec![key];
    while let Some(node) = stack.pop() {
        if ends.contains_key(node) {
            continue;
        }
        if let Some(pred) = view.predecessors[node]
            .iter()
            .map(|(k, _)| k)
            .find(|k| !placed.contains_key(k) && !ends.contains_key(k))
        {
            stack.push(node);
            stack.push(pred);
            continue;
        }
        let finish = |k: &NodeKey| {
            placed
                .get(k)
                .and_then(|p| p.window.ok().map(|w| w.1))
                .or_else(|| ends.get(k).copied())
        };
        let Some(mut at) =
            crp::earliest_without_material(view, node, config.horizon_end_at, finish)
        else {
            return Ok(None);
        };
        let status = match node {
            NodeKey::Operation(k) => view.operations[k].material_status,
            NodeKey::Transfer(k) => view.transfers[k].material_status,
        };
        match status {
            MaterialStatus::UnknownBlocked => return Ok(None),
            MaterialStatus::ReadyAt(t) => at = at.max(t),
            MaterialStatus::NotRequired => {}
        }
        if node == key {
            at = at.max(date);
        }
        loop {
            let from = at;
            if let Some(parts) = needs.get(node) {
                for (&i, need) in parts {
                    let q = need.required;
                    if node == key && pool == i {
                        continue;
                    }
                    match profiles[i].first(at, q)? {
                        Ok(t) => at = t,
                        Err(_) if pending_maker(&snapshot.pools[i], placed) => {}
                        Err(_) => return Ok(None),
                    }
                }
            }
            if at > config.horizon_end_at {
                return Ok(None);
            }
            if at != from {
                continue;
            }
            if node == key {
                return Ok(Some(at));
            }
            let window = match node {
                NodeKey::Operation(op) => crp::projections(view, op)?
                    .into_iter()
                    .filter_map(|p| p.place(Direction::Forward, at))
                    .map(|w| (w.end_at, w.start_at))
                    .min(),
                NodeKey::Transfer(id) => {
                    let mut trip = view.transfers[id].clone();
                    trip.material_status = MaterialStatus::ReadyAt(at);
                    crp::place_transfer(view, node, &trip, config.horizon_end_at, true, finish)
                        .ok()
                        .map(|(w, _)| (w.arrival_at, w.dispatch_at))
                }
            };
            let Some((end, start)) = window else {
                return Ok(None);
            };
            if start > at {
                at = start;
                continue;
            }
            ends.insert(node, end);
            break;
        }
    }
    Ok(None)
}

// One operation with every value of its rank. Lookups in the maps of the view
// for each comparison take most of the time in a large snapshot.
struct Candidate<'v> {
    node: &'v NodeKey,
    has_work: bool,
    // Only for latest_start, an order whose due time is just the end of the horizon.
    undated: bool,
    // The priority, the latest start, or the work of this and all later operations.
    value: i128,
    due_at: SchedTime,
    sort_key: (&'v str, i32, &'v str),
}

// Assign each operation a unique rank once. Zero work outranks every pick,
// including when a zero-length chain becomes ready during placement.
// Transfers come first in graph order and never affect each other's trip.
fn pick_order<'v>(
    view: &'v Validated<'_>,
    policy: PriorityPolicy,
) -> Result<Vec<&'v NodeKey>, SchedError> {
    let mut totals = BTreeMap::new();
    let mut ranked = Vec::with_capacity(view.operations.len());
    // Routing edges guarantee reverse line order within each order.
    for node in view.topological_order.iter().rev() {
        let NodeKey::Operation(key) = node else {
            continue;
        };
        let op = view.operations[key];
        let order = view.orders[&key.order_ref];
        // Adds the seconds to those of the later operations of the order.
        let mut left = |seconds: u64| {
            let total = totals.entry(&key.order_ref).or_insert(0_u64);
            *total = total.saturating_add(seconds);
            i128::from(*total)
        };
        let value = match policy {
            PriorityPolicy::DueDate => 0,
            PriorityPolicy::PriorityDueDate => i128::from(order.priority),
            PriorityPolicy::CriticalRatio => {
                let run = crp::unscheduled_run_s(view, key)?;
                left(op.base_setup_s.saturating_add(run))
            }
            // An i64 due time minus a u64 total fits in i128.
            PriorityPolicy::LatestStart => {
                i128::from(order.due_at.0) - left(crp::elapsed_work_s(view, key)?)
            }
            PriorityPolicy::SetupAwareDueDate { .. } => {
                unreachable!("validation rejects setup-aware selection")
            }
        };
        let has_work = op.base_setup_s > 0
            || match op.run_duration {
                RunDuration::FixedSeconds(s) => s > 0,
                RunDuration::RatePerHour(_) => !op.remaining_qty.is_zero(),
            };
        ranked.push(Candidate {
            node,
            has_work,
            undated: policy == PriorityPolicy::LatestStart && order.without_due_time,
            value,
            due_at: order.due_at,
            sort_key: op_sort_key(view, key),
        });
    }
    ranked.sort_unstable_by(|a, b| {
        a.has_work
            .cmp(&b.has_work)
            .then_with(|| a.undated.cmp(&b.undated))
            .then_with(|| match policy {
                PriorityPolicy::CriticalRatio if !a.has_work => Ordering::Equal,
                PriorityPolicy::CriticalRatio => {
                    // Each product of an i64 due time and a u64 work total fits in i128.
                    (i128::from(a.due_at.0) * b.value).cmp(&(i128::from(b.due_at.0) * a.value))
                }
                _ => a.value.cmp(&b.value),
            })
            .then_with(|| a.due_at.cmp(&b.due_at))
            .then_with(|| a.sort_key.cmp(&b.sort_key))
    });
    let transfers = view
        .topological_order
        .iter()
        .filter(|key| matches!(key, NodeKey::Transfer(_)));
    Ok(transfers
        .chain(ranked.into_iter().map(|row| row.node))
        .collect())
}

// Sorted, disjoint intervals covering whole operation windows at or after zero.
type Occupancy = BTreeMap<ExtKey, Vec<TimeInterval>>;

fn unscheduled(
    view: &Validated<'_>,
    key: &NodeKey,
    reason: ExceptionType,
) -> Result<Placement, SchedError> {
    Ok(Placement {
        window: Err(reason),
        run_s: match key {
            NodeKey::Operation(op) => crp::unscheduled_run_s(view, op)?,
            NodeKey::Transfer(_) => 0,
        },
        bookings: Vec::new(),
        waited: false,
        delayed_by: None,
    })
}

fn place(
    view: &Validated<'_>,
    config: &ScheduleConfig,
    node: &NodeKey,
    placements: &BTreeMap<&NodeKey, Placement>,
    occupied: &Occupancy,
    (shared, deadline): (SchedTime, Option<SchedTime>),
    usable: impl Fn(SchedTime) -> Result<bool, SchedError>,
) -> Result<Placement, SchedError> {
    let finish = |pred: &NodeKey| placements[pred].window.ok().map(|(_, end)| end);
    let material = config.material_mode == MaterialConstraintMode::On;
    let horizon = config.horizon_end_at;
    let key = match node {
        NodeKey::Operation(key) => key,
        NodeKey::Transfer(id) => {
            let mut input = view.transfers[id].clone();
            if shared > SchedTime(0) && input.material_status != MaterialStatus::UnknownBlocked {
                input.material_status = MaterialStatus::ReadyAt(shared);
            }
            let input = &input;
            return match crp::place_transfer(view, node, input, horizon, material, finish) {
                Ok((trip, delayed_by)) => Ok(Placement {
                    window: Ok((trip.dispatch_at, trip.arrival_at)),
                    run_s: 0,
                    bookings: Vec::new(),
                    waited: false,
                    delayed_by,
                }),
                Err(reason) => unscheduled(view, node, reason),
            };
        }
    };
    let op = view.operations[key];
    if material && op.material_status == MaterialStatus::UnknownBlocked {
        return unscheduled(view, node, ExceptionType::MaterialUnavailable);
    }
    let candidates = crp::projections(view, key)?;
    if candidates.is_empty() {
        return unscheduled(view, node, ExceptionType::NoQualifiedResource);
    }
    let Some(mut start) = crp::earliest_without_material(view, node, horizon, finish) else {
        return unscheduled(view, node, ExceptionType::NoFitInHorizon);
    };
    if material && let MaterialStatus::ReadyAt(ready) = op.material_status {
        start = start.max(ready);
    }
    start = start.max(shared);
    if start > horizon {
        return unscheduled(view, node, ExceptionType::NoFitInHorizon);
    }

    let mut free = None;
    let mut missed = None;
    let mut best: Option<(Projection<'_>, OperationWindow)> = None;
    // Projections are in durable-key order, so keep the first exact tie.
    for candidate in candidates {
        let Some(window) = candidate.place(Direction::Forward, start) else {
            continue;
        };
        let times = (window.end_at, window.start_at);
        free = Some(free.map_or(times, |old| times.min(old)));
        let busy = occupied
            .get(candidate.resource_id)
            .map_or(&[][..], Vec::as_slice);
        let Some(w) = avoid_collisions(candidate, window, busy) else {
            continue;
        };
        if !usable(w.start_at)? {
            if missed
                .as_ref()
                .is_none_or(|(_, old): &(_, OperationWindow)| w.start_at < old.start_at)
            {
                missed = Some((candidate, w));
            }
            continue;
        }
        if best
            .as_ref()
            .is_none_or(|(_, old)| (w.end_at, w.start_at) < (old.end_at, old.start_at))
        {
            best = Some((candidate, w));
        }
    }
    let Some((winner, w)) = best.or(missed) else {
        return unscheduled(view, node, ExceptionType::NoFitInHorizon);
    };
    let mut bookings = Vec::new();
    for (phase, segments) in [(BookingPhase::Setup, w.setup), (BookingPhase::Run, w.run)] {
        bookings.extend(segments.into_iter().map(|segment| ResourceBooking {
            op_key: key.clone(),
            req_line_number: op.requirements[0].line_number,
            target: LoadTarget::Resource(winner.resource_id.clone()),
            phase,
            quantity: op.requirements[0].quantity,
            start_at: segment.start_at,
            end_at: segment.end_at,
        }));
    }
    Ok(Placement {
        window: Ok((w.start_at, w.end_at)),
        run_s: winner.run_s,
        bookings,
        waited: free != Some((w.end_at, w.start_at)),
        delayed_by: free
            .zip(deadline)
            .and_then(|((end, _), due)| (end > due).then_some(ExceptionType::MaterialDelayed)),
    })
}

pub(crate) fn avoid_collisions(
    candidate: Projection<'_>,
    mut window: OperationWindow,
    busy: &[TimeInterval],
) -> Option<OperationWindow> {
    if window.start_at == window.end_at {
        return Some(window);
    }
    let first = busy.partition_point(|i| i.end_at <= window.start_at);
    for interval in &busy[first..] {
        if window.end_at <= interval.start_at {
            break;
        }
        if window.start_at < interval.end_at {
            // Delaying either phase cannot advance the finish, so every
            // remaining start before this interval ends would still collide.
            window = candidate.place(Direction::Forward, interval.end_at)?;
        }
    }
    Some(window)
}

#[cfg(test)]
mod latest_start;

#[cfg(test)]
mod tests {
    use rust_decimal::Decimal;

    use crate::fixture::{SnapshotBuilder, op_key, operation};
    use crate::{
        CapacityMode, Direction, EdgeLag, ExceptionType, ExtKey, LoadTarget,
        MaterialConstraintMode, MaterialStatus, OperationScheduleStatus, PriorityPolicy,
        ResourceSelector, RunDuration, SchedError, SchedOperation, SchedTime, SchedulingResult,
        SchedulingSnapshot, schedule,
    };

    fn shop(windows: &[(i64, i64)]) -> (SnapshotBuilder, ExtKey) {
        let mut b = SnapshotBuilder::default();
        b.config(Direction::Forward, MaterialConstraintMode::On, 20);
        let shifts = b.calendar("shifts", windows);
        let machine = b.resource("machine", &shifts);
        (b, machine)
    }

    fn finite(b: SnapshotBuilder, policy: PriorityPolicy) -> SchedulingSnapshot {
        let mut s = b.build();
        s.config.capacity_mode = CapacityMode::Finite;
        s.config.priority_policy = policy;
        s
    }

    fn job(machine: &ExtKey, seconds: u64) -> SchedOperation {
        operation(
            "work",
            1,
            ResourceSelector::Specific(machine.clone()),
            RunDuration::FixedSeconds(seconds),
        )
    }

    // Rows in canonical order, regardless of selection order.
    fn windows(r: &SchedulingResult) -> Vec<Option<(i64, i64)>> {
        r.operations
            .iter()
            .map(|op| {
                op.scheduled_start_at
                    .zip(op.scheduled_end_at)
                    .map(|(s, e)| (s.0, e.0))
            })
            .collect()
    }

    #[test]
    fn three_policies_on_one_machine() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 20)]);
        b.order("A", 10, [job(&m, 6)]);
        let second = b.order("B", 8, [job(&m, 4)]);
        let mut s = finite(b, PriorityPolicy::DueDate);
        s.orders[0].priority = 5;
        s.orders[1].priority = 9;
        let r = schedule(&s)?;
        assert_eq!(windows(&r), [Some((4, 10)), Some((0, 4))]);
        assert!(r.exceptions.is_empty());

        // A has lower priority number and lower ratio (10/6 < 8/4).
        for policy in [
            PriorityPolicy::PriorityDueDate,
            PriorityPolicy::CriticalRatio,
        ] {
            s.config.priority_policy = policy;
            let r = schedule(&s)?;
            assert_eq!(windows(&r), [Some((0, 6)), Some((6, 10))]);
            assert_eq!(r.operations[1].late_s, 2);
            assert_eq!(
                r.operations[1].status_reason,
                Some(ExceptionType::CapacityConstrained)
            );
            assert_eq!(r.exceptions.len(), 2);
            for (e, exception_type) in r.exceptions.iter().zip([
                ExceptionType::CapacityConstrained,
                ExceptionType::LateFinish,
            ]) {
                assert_eq!(e.exception_type, exception_type);
                assert_eq!(e.op_key, Some(op_key(&second, "work")));
                assert_eq!(e.occur_at, Some(SchedTime(10)));
                assert_eq!(e.target, None);
            }
        }
        Ok(())
    }

    #[test]
    fn ratio_counts_later_setup_and_first_group_members_run() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 20)]);
        let shifts = b.calendar("group", &[(0, 20)]);
        let slow = b.resource("a", &shifts);
        let fast = b.resource("z", &shifts);
        let group = b.group("both", &[fast.clone(), slow]);
        let mut finish = operation(
            "finish",
            2,
            group,
            RunDuration::RatePerHour(Decimal::from(600)),
        );
        finish.base_setup_s = 2;
        b.order("A", 18, [finish, job(&m, 2)]);
        b.order("B", 8, [job(&m, 4)]);
        let mut s = finite(b, PriorityPolicy::CriticalRatio);
        s.resources[2].efficiency_factor = Decimal::from(2);
        // 18/(2+2+6) < 8/4. Placement actually uses the faster 3 s run.
        let r = schedule(&s)?;
        assert_eq!(windows(&r), [Some((0, 2)), Some((2, 7)), Some((2, 6))]);
        assert_eq!(r.operations[1].run_s, 3);
        assert_eq!(r.bookings[2].target, LoadTarget::Resource(fast));
        Ok(())
    }

    #[test]
    fn ratio_compares_signed_due_times_exactly() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 20)]);
        b.order("A", 0, [job(&m, 1)]);
        b.order("B", -3, [job(&m, 6)]);
        b.order("C", -2, [job(&m, 3)]);
        // -2/3 < -3/6 < 0, even though integer division gives three zeros.
        let r = schedule(&finite(b, PriorityPolicy::CriticalRatio))?;
        assert_eq!(windows(&r), [Some((9, 10)), Some((3, 9)), Some((0, 3))]);
        Ok(())
    }

    #[test]
    fn equal_keys_use_due_then_business_order_despite_reversed_ids() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 20)]);
        b.order("id1", 4, [job(&m, 2)]);
        b.order("id2", 4, [job(&m, 2)]);
        b.order("id3", 8, [job(&m, 4)]);
        let mut s = finite(b, PriorityPolicy::CriticalRatio);
        for (order, name) in s.orders.iter_mut().zip(["C", "B", "A"]) {
            order.durable_key = name.into();
        }
        // All ratios are 2. B and C are due first, then A.
        for policy in [
            PriorityPolicy::CriticalRatio,
            PriorityPolicy::PriorityDueDate,
            PriorityPolicy::DueDate,
        ] {
            s.config.priority_policy = policy;
            let r = schedule(&s)?;
            assert_eq!(windows(&r), [Some((4, 8)), Some((0, 2)), Some((2, 4))]);
            s.orders.reverse();
            assert_eq!(schedule(&s)?, r);
        }
        Ok(())
    }

    #[test]
    fn ratio_distinguishes_work_one_second_above_i64_max() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, i64::MAX)]);
        b.config(Direction::Forward, MaterialConstraintMode::On, i64::MAX);
        let seconds = i64::MAX.unsigned_abs();
        let later = operation(
            "later",
            2,
            ResourceSelector::Specific(m.clone()),
            RunDuration::FixedSeconds(seconds),
        );
        b.order("A", 1, [job(&m, seconds)]);
        b.order("B", 1, [job(&m, 1), later]);
        // With M = i64::MAX, 1/(M+1) < 1/M. After B starts, neither M-second run fits.
        let r = schedule(&finite(b, PriorityPolicy::CriticalRatio))?;
        assert_eq!(windows(&r), [None, Some((0, 1)), None]);
        assert_eq!(r.operations[0].status, OperationScheduleStatus::Unscheduled);
        assert_eq!(
            r.operations[0].status_reason,
            Some(ExceptionType::NoFitInHorizon)
        );
        Ok(())
    }

    #[test]
    fn huge_fixed_work_saturates_before_ratio_comparison() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 20)]);
        let mut huge = operation(
            "later",
            2,
            ResourceSelector::Specific(m.clone()),
            RunDuration::FixedSeconds(u64::MAX),
        );
        huge.base_setup_s = u64::MAX;
        b.order("A", i64::MAX, [job(&m, 2), huge.clone()]);
        b.order("B", i64::MAX, [job(&m, 1), huge]);
        b.order("C", i64::MIN, [job(&m, 1)]);
        // C first, then A and B tie because both totals exceed u64::MAX.
        let r = schedule(&finite(b, PriorityPolicy::CriticalRatio))?;
        assert_eq!(
            windows(&r),
            [Some((1, 3)), None, Some((3, 4)), None, Some((0, 1))]
        );
        assert_eq!(r.operations[1].run_s, u64::MAX);
        assert_eq!(
            r.operations[1].status_reason,
            Some(ExceptionType::NoFitInHorizon)
        );
        Ok(())
    }

    #[test]
    fn use_the_gap_before_a_job_without_splitting_around_it() -> Result<(), SchedError> {
        for interruptible in [false, true] {
            let (mut b, m) = shop(&[(0, 20)]);
            let mut long = job(&m, 6);
            long.run_interruptible = interruptible;
            b.order("A", 10, [long]);
            let mut short = job(&m, 4);
            short.run_interruptible = interruptible;
            b.order("B", 12, [short]);
            let mut p = job(&m, 4);
            p.material_status = MaterialStatus::ReadyAt(SchedTime(5));
            b.order("P", 9, [p]);
            let r = schedule(&finite(b, PriorityPolicy::DueDate))?;
            assert_eq!(windows(&r), [Some((9, 15)), Some((0, 4)), Some((5, 9))]);
        }
        Ok(())
    }

    #[test]
    fn open_s_between_setup_and_run_are_held_but_not_loaded() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 4), (6, 12)]);
        let mut work = job(&m, 5);
        work.run_interruptible = false;
        work.base_setup_s = 2;
        b.order("A", 11, [work]);
        b.order("B", 12, [job(&m, 2)]);
        b.bucket("day", 0, 12);
        // Setup [0,2), run [6,11). Only one second is free after A.
        let r = schedule(&finite(b, PriorityPolicy::DueDate))?;
        assert_eq!(windows(&r), [Some((0, 11)), None]);
        assert_eq!(
            r.operations[1].status_reason,
            Some(ExceptionType::NoFitInHorizon)
        );
        assert_eq!(r.load_buckets[0].load_s, 7);
        Ok(())
    }

    #[test]
    fn equal_group_jobs_use_both_members_and_load_each_separately() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let cal = b.calendar("open", &[(0, 20)]);
        let a = b.resource("id2", &cal);
        let z = b.resource("id1", &cal);
        let group = b.group("group", &[z.clone(), a.clone()]);
        b.bucket("day", 0, 20);
        for name in ["C", "B", "A"] {
            b.order(
                name,
                20,
                [operation(
                    "cut",
                    1,
                    group.clone(),
                    RunDuration::FixedSeconds(4),
                )],
            );
        }
        let mut s = finite(b, PriorityPolicy::DueDate);
        s.resources[0].durable_key = "a".into();
        s.resources[1].durable_key = "z".into();
        let r = schedule(&s)?;
        assert_eq!(windows(&r), [Some((0, 4)), Some((0, 4)), Some((4, 8))]);
        let a = LoadTarget::Resource(a);
        let z = LoadTarget::Resource(z);
        assert_eq!(
            r.bookings.iter().map(|b| &b.target).collect::<Vec<_>>(),
            [&a, &z, &a]
        );
        assert_eq!(
            r.load_buckets
                .iter()
                .map(|l| (&l.target, l.load_s, l.capacity_s))
                .collect::<Vec<_>>(),
            [(&a, 8, 20), (&z, 4, 20)]
        );
        s.resource_groups[0].member_resource_ids.reverse();
        s.resources.reverse();
        s.orders.reverse();
        assert_eq!(schedule(&s)?, r);
        Ok(())
    }

    #[test]
    fn group_uses_earliest_end_then_start_and_compares_wait_to_best_free_member()
    -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let cal = b.calendar("open", &[(0, 20)]);
        let fast = b.resource("a", &cal);
        let slow = b.resource("b", &cal);
        let shut = b.calendar("shut", &[]);
        let closed = b.resource("c", &shut);
        let group = b.group("group", &[closed, slow.clone(), fast.clone()]);
        b.order(
            "A",
            5,
            [operation(
                "cut",
                1,
                group,
                RunDuration::RatePerHour(Decimal::from(600)),
            )],
        );
        b.order("P", 3, [job(&fast, 3)]);
        let mut s = finite(b, PriorityPolicy::DueDate);
        s.resources[0].efficiency_factor = Decimal::from(2);
        s.resources[2].efficiency_factor = Decimal::from(10);
        // Slow [0,6) beats fast [3,6). The free choice was fast [0,3).
        let r = schedule(&s)?;
        assert_eq!(windows(&r)[0], Some((0, 6)));
        assert_eq!(r.bookings[0].target, LoadTarget::Resource(slow));
        assert_eq!(r.operations[0].run_s, 6);
        assert_eq!(
            r.operations[0].status_reason,
            Some(ExceptionType::CapacityConstrained)
        );

        s.orders[1].operations[0] = job(&fast, 2);
        let r = schedule(&s)?;
        assert_eq!(windows(&r)[0], Some((2, 5)));
        assert_eq!(r.bookings[0].target, LoadTarget::Resource(fast));
        assert_eq!(r.operations[0].run_s, 3);
        Ok(())
    }

    #[test]
    fn no_fit_reports_first_members_run_even_if_closed() -> Result<(), SchedError> {
        let mut b = SnapshotBuilder::default();
        let shut = b.calendar("shut", &[]);
        let open = b.calendar("short", &[(0, 5)]);
        let a = b.resource("a", &shut);
        let z = b.resource("z", &open);
        let group = b.group("group", &[z, a]);
        b.order(
            "A",
            10,
            [operation(
                "cut",
                1,
                group,
                RunDuration::RatePerHour(Decimal::from(600)),
            )],
        );
        let mut s = finite(b, PriorityPolicy::DueDate);
        s.resources[0].efficiency_factor = Decimal::from(2);
        // Open member needs 6 s. Closed member would need 3 s.
        let r = schedule(&s)?;
        assert_eq!(windows(&r), [None]);
        assert_eq!(
            r.operations[0].status_reason,
            Some(ExceptionType::NoFitInHorizon)
        );
        assert_eq!(r.operations[0].run_s, 3);
        s.calendars[1].intervals.clear();
        let r = schedule(&s)?;
        assert_eq!(
            r.operations[0].status_reason,
            Some(ExceptionType::NoQualifiedResource)
        );
        Ok(())
    }

    #[test]
    fn zero_chain_releases_urgent_successor_before_the_next_pick() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 20)]);
        b.order("A", 10, [job(&m, 4)]);
        let mut zero = job(&m, 0);
        zero.material_status = MaterialStatus::ReadyAt(SchedTime(2));
        let second = operation(
            "second",
            2,
            ResourceSelector::Specific(m.clone()),
            RunDuration::FixedSeconds(0),
        );
        let chain = b.order("Z", 20, [zero, second]);
        let urgent = b.order("B", 6, [job(&m, 2)]);
        b.edge(
            op_key(&chain, "second"),
            op_key(&urgent, "work"),
            EdgeLag::WallSeconds(0),
        );
        b.order("P", 3, [job(&m, 3)]);
        let mut snapshot = finite(b, PriorityPolicy::DueDate);
        for policy in [PriorityPolicy::DueDate, PriorityPolicy::CriticalRatio] {
            snapshot.config.priority_policy = policy;
            if policy == PriorityPolicy::CriticalRatio {
                // A wins at 10/4 < 6/2. At 14/4 it must yield to the newly ready B.
                assert_eq!(
                    windows(&schedule(&snapshot)?),
                    [
                        Some((3, 7)),
                        Some((7, 9)),
                        Some((0, 3)),
                        Some((2, 2)),
                        Some((2, 2))
                    ]
                );
                snapshot.orders[0].due_at = SchedTime(14);
            }
            let r = schedule(&snapshot)?;
            assert_eq!(
                windows(&r),
                [
                    Some((5, 9)),
                    Some((3, 5)),
                    Some((0, 3)),
                    Some((2, 2)),
                    Some((2, 2))
                ]
            );
            assert_eq!(r.bookings.len(), 3);
            assert!(
                r.operations[3..]
                    .iter()
                    .all(|o| o.status == OperationScheduleStatus::Scheduled)
            );
        }
        Ok(())
    }

    #[test]
    fn zero_work_needs_no_open_second_but_must_be_inside_horizon() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[]);
        b.order("A", 20, [job(&m, 0)]);
        b.order("B", 21, [job(&m, 0)]);
        let mut s = finite(b, PriorityPolicy::DueDate);
        s.orders[0].earliest_start_at = Some(SchedTime(20));
        s.orders[1].earliest_start_at = Some(SchedTime(21));
        let r = schedule(&s)?;
        assert_eq!(windows(&r), [Some((20, 20)), None]);
        assert!(r.bookings.is_empty());
        assert_eq!(
            r.operations[1].status_reason,
            Some(ExceptionType::NoFitInHorizon)
        );
        Ok(())
    }

    #[test]
    fn unscheduled_reasons_take_precedence() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 20)]);
        let empty = b.group("empty", &[]);
        let mut blocked = operation("work", 1, empty.clone(), RunDuration::FixedSeconds(1));
        blocked.material_status = MaterialStatus::UnknownBlocked;
        let a = b.order("A", 20, [blocked.clone()]);
        let c = b.order("C", 20, [blocked]);
        let d = b.order(
            "D",
            20,
            [operation("work", 1, empty, RunDuration::FixedSeconds(1))],
        );
        let mut work = job(&m, 4);
        work.material_status = MaterialStatus::ReadyAt(SchedTime(5));
        let p = b.order("P", 20, [work]);
        let s = b.order("S", 20, [job(&m, 2)]);
        for (from, to) in [(&a, &c), (&p, &s)] {
            b.edge(
                op_key(from, "work"),
                op_key(to, "work"),
                EdgeLag::WallSeconds(1),
            );
        }
        // No member takes precedence over an impossible lag.
        b.edge(
            op_key(&p, "work"),
            op_key(&d, "work"),
            EdgeLag::WallSeconds(20),
        );
        let mut snapshot = finite(b, PriorityPolicy::DueDate);
        let r = schedule(&snapshot)?;
        assert_eq!(
            windows(&r),
            [None, None, None, Some((5, 9)), Some((10, 12))]
        );
        assert_eq!(
            r.operations[0].status_reason,
            Some(ExceptionType::MaterialUnavailable)
        );
        assert_eq!(
            r.operations[1].status_reason,
            Some(ExceptionType::PredecessorUnscheduled)
        );
        assert_eq!(
            r.operations[2].status_reason,
            Some(ExceptionType::NoQualifiedResource)
        );
        snapshot.config.material_mode = MaterialConstraintMode::Off;
        let r = schedule(&snapshot)?;
        assert_eq!(
            r.operations[0].status_reason,
            Some(ExceptionType::NoQualifiedResource)
        );
        Ok(())
    }

    #[test]
    fn finite_failure_blocks_a_successor_even_when_material_is_missing() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 20)]);
        b.order("A", 12, [job(&m, 12)]);
        let mut next = operation(
            "next",
            2,
            ResourceSelector::Specific(m.clone()),
            RunDuration::FixedSeconds(1),
        );
        next.material_status = MaterialStatus::UnknownBlocked;
        b.order("B", 20, [job(&m, 10), next]);
        let r = schedule(&finite(b, PriorityPolicy::DueDate))?;
        assert_eq!(windows(&r), [Some((0, 12)), None, None]);
        assert_eq!(
            r.operations[1].status_reason,
            Some(ExceptionType::NoFitInHorizon)
        );
        assert_eq!(
            r.operations[2].status_reason,
            Some(ExceptionType::PredecessorUnscheduled)
        );
        Ok(())
    }

    #[test]
    fn successor_waits_for_both_predecessors_and_every_lag() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 20)]);
        let a = b.order("A", 5, [job(&m, 2)]);
        let b_order = b.order("B", 12, [job(&m, 4)]);
        let c = b.order("C", 3, [job(&m, 1)]);
        for (pred, lag) in [(&a, 3), (&b_order, 4), (&b_order, 1)] {
            b.edge(
                op_key(pred, "work"),
                op_key(&c, "work"),
                EdgeLag::WallSeconds(lag),
            );
        }
        // C is most urgent but cannot start before max(2+3, 6+4, 6+1).
        let r = schedule(&finite(b, PriorityPolicy::DueDate))?;
        assert_eq!(windows(&r), [Some((0, 2)), Some((2, 6)), Some((10, 11))]);
        Ok(())
    }

    #[test]
    fn material_ready_and_insufficient_lead_time_outrank_contention() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 20)]);
        let mut op = job(&m, 3);
        op.material_status = MaterialStatus::ReadyAt(SchedTime(4));
        b.order("A", 2, [op.clone()]);
        b.order("B", 6, [op]);
        let mut s = finite(b, PriorityPolicy::DueDate);
        // Both finish at 3 without material or bookings, at 7 with material alone.
        let r = schedule(&s)?;
        assert_eq!(windows(&r), [Some((4, 7)), Some((7, 10))]);
        assert_eq!(
            r.operations[0].status_reason,
            Some(ExceptionType::InsufficientLeadTime)
        );
        assert_eq!(
            r.operations[1].status_reason,
            Some(ExceptionType::MaterialDelayed)
        );
        s.config.material_mode = MaterialConstraintMode::Off;
        assert_eq!(windows(&schedule(&s)?), [Some((0, 3)), Some((3, 6))]);
        Ok(())
    }

    #[test]
    fn calendar_gap_after_delayed_predecessor_is_not_capacity_wait() -> Result<(), SchedError> {
        let (mut b, m) = shop(&[(0, 20)]);
        let cal = b.calendar("split", &[(0, 4), (10, 20)]);
        let next = b.resource("next", &cal);
        b.order("A", 3, [job(&m, 3)]);
        let pred = b.order("B", 7, [job(&m, 2)]);
        let succ = b.order("C", 7, [job(&next, 2)]);
        b.edge(
            op_key(&pred, "work"),
            op_key(&succ, "work"),
            EdgeLag::WallSeconds(0),
        );
        // Without A, C fits [2,4). From B's finite end 5, even idle C starts at 10.
        let r = schedule(&finite(b, PriorityPolicy::DueDate))?;
        assert_eq!(windows(&r), [Some((0, 3)), Some((3, 5)), Some((10, 12))]);
        assert_eq!(
            r.operations[1].status_reason,
            Some(ExceptionType::CapacityConstrained)
        );
        assert_eq!(
            r.operations[2].status_reason,
            Some(ExceptionType::PredecessorDelayed)
        );
        Ok(())
    }
}
