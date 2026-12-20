//! Milestone support checks, snapshot indexes and precedence (section 4.1).

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    AssignmentPolicy, Capability, CapacityMode, Direction, EdgeLag, ExtKey, LoadBucketDef,
    LoadTarget, LockedState, OpKey, OrderRef, PreExpandedCalendar, PrecedenceEdge, PriorityPolicy,
    RequirementPhase, Resource, ResourceGroup, ResourceRequirement, ResourceSelector, SchedError,
    SchedOperation, SchedOrder, SchedTime, SchedulingSnapshot, SiteDayTable, duration, error,
};

/// Borrowed snapshot rows and the complete directed graph for CRP (C8, C14).
///
/// Both adjacency maps include every operation, even isolated vertices.
/// Retain each dependency with its own lag. Map order is for lookup only.
#[derive(Debug)]
pub(crate) struct Validated<'a> {
    /// Resource calendars by calendar identifier.
    pub(crate) calendars: BTreeMap<ExtKey, &'a PreExpandedCalendar>,
    /// Receiving days by table identifier.
    pub(crate) site_day_tables: BTreeMap<ExtKey, &'a SiteDayTable>,
    /// Bucket definitions by bucket identifier.
    pub(crate) load_buckets: BTreeMap<ExtKey, &'a LoadBucketDef>,
    /// Qualifications by capability identifier.
    pub(crate) capabilities: BTreeMap<ExtKey, &'a Capability>,
    /// Individual resources by resource identifier.
    pub(crate) resources: BTreeMap<ExtKey, &'a Resource>,
    /// Groups by group identifier.
    pub(crate) resource_groups: BTreeMap<ExtKey, &'a ResourceGroup>,
    /// Orders by source-qualified identity.
    pub(crate) orders: BTreeMap<OrderRef, &'a SchedOrder>,
    /// Operations by order and operation identity.
    pub(crate) operations: BTreeMap<OpKey, &'a SchedOperation>,
    /// Incoming edges as predecessor and lag, ordered by predecessor sort key.
    pub(crate) predecessors: BTreeMap<OpKey, Vec<(OpKey, EdgeLag)>>,
    /// Outgoing edges as successor and lag, ordered by successor sort key.
    pub(crate) successors: BTreeMap<OpKey, Vec<(OpKey, EdgeLag)>>,
    /// Kahn traversal with the smallest ready operation sort key first.
    pub(crate) topological_order: Vec<OpKey>,
}

/// Checks supported inputs and builds the view used by both modes (C1, C8, C10, C14).
///
/// Check identities per collection and per order for operations (C16).
/// Check section 4.1 references, intervals, bucket uniqueness,
/// resource constraints, rate and efficiency precision (C17), durations,
/// unique routing lines and one unit primary.
/// Compile adjacent lines in increasing order with wall lag equal to the
/// predecessor's wait plus move plus the successor's queue. Add explicit
/// edges within and between orders, keeping each edge's own lag.
/// Break topological ties with [op_sort_key].
///
/// Check mode and horizon first, then identities, time ranges and resources.
/// Check routing lines before individual operations in canonical order.
/// Resolve explicit edges before computing lags and looking for cycles.
///
/// # Errors
///
/// Reject secondary lines, partial phases, per-segment assignment policy and
/// capability filters as unsupported. Finite mode also rejects backward
/// direction, setup-aware selection and matrix rows. Infinite mode ignores
/// the policy and the matrix. Both modes ignore setup families (K17).
/// Check a lock after the other fields of its operation (K16). Its horizon
/// check needs remaining work and belongs to the `locked` module (K10).
/// Report duplicate keys, missing references, invalid durations (including
/// lag sum overflow), other invalid input or a cycle with a readable path.
pub(crate) fn validate(snapshot: &SchedulingSnapshot) -> Result<Validated<'_>, SchedError> {
    if snapshot.config.capacity_mode == CapacityMode::Finite {
        check_finite(snapshot)?;
    }
    if snapshot.config.horizon_end_at.0 <= 0 {
        return Err(error::invalid_snapshot("horizon_end_at must be positive"));
    }

    let mut view = Validated {
        calendars: index(&snapshot.calendars, |c| &c.calendar_id, "calendar_id")?,
        site_day_tables: index(&snapshot.site_day_tables, |t| &t.id, "site day table id")?,
        load_buckets: index(&snapshot.load_buckets, |b| &b.bucket_id, "bucket_id")?,
        capabilities: index(&snapshot.capabilities, |c| &c.id, "capability id")?,
        resources: index(&snapshot.resources, |r| &r.id, "resource id")?,
        resource_groups: index(&snapshot.resource_groups, |g| &g.id, "group id")?,
        orders: index(&snapshot.orders, |o| &o.order_ref, "order reference")?,
        operations: BTreeMap::new(),
        predecessors: BTreeMap::new(),
        successors: BTreeMap::new(),
        topological_order: Vec::new(),
    };
    for order in &snapshot.orders {
        for op in &order.operations {
            let key = OpKey {
                order_ref: order.order_ref.clone(),
                op_id: op.op_id.clone(),
            };
            if view.operations.insert(key, op).is_some() {
                return Err(error::duplicate_key("operation id"));
            }
        }
    }
    check_durable_keys(&snapshot.orders, |o| &o.durable_key)?;
    for order in &snapshot.orders {
        check_durable_keys(&order.operations, |op| &op.durable_key)?;
    }
    check_durable_keys(&snapshot.resources, |r| &r.durable_key)?;
    check_durable_keys(&snapshot.resource_groups, |g| &g.durable_key)?;
    check_durable_keys(&snapshot.capabilities, |c| &c.durable_key)?;
    check_times(&view, snapshot.config.horizon_end_at)?;
    check_resources(snapshot, &view)?;
    compile_graph(&mut view, &snapshot.precedence_edges)?;
    view.topological_order = topological_order(&view)?;
    Ok(view)
}

/// Returns the durable key of a known order (section 3.4, C14).
///
/// Infallible for keys in the view. An unknown key is a caller bug.
pub(crate) fn order_sort_key<'a>(view: &Validated<'a>, order_ref: &OrderRef) -> &'a str {
    &view.orders[order_ref].durable_key
}

/// Returns order business key, line number and operation business key (C14).
///
/// Infallible for keys in the view. An unknown key is a caller bug.
pub(crate) fn op_sort_key<'a>(view: &Validated<'a>, op_key: &OpKey) -> (&'a str, i32, &'a str) {
    let op = view.operations[op_key];
    (
        order_sort_key(view, &op_key.order_ref),
        op.line_number,
        &op.durable_key,
    )
}

/// Returns the canonical resource or group projection (section 3.4, C14).
///
/// Resources yield rank zero, durable key and an empty list. Groups yield
/// rank one, group durable key and sorted capability durable keys. Infallible
/// for references in the view. An unknown reference is a caller bug.
pub(crate) fn target_sort_key<'a>(
    view: &Validated<'a>,
    target: &LoadTarget,
) -> (u8, &'a str, Vec<&'a str>) {
    match target {
        LoadTarget::Resource(id) => (0, &view.resources[id].durable_key, Vec::new()),
        LoadTarget::Group {
            group_id,
            required_capabilities,
        } => {
            let mut keys: Vec<_> = required_capabilities
                .iter()
                .map(|id| view.capabilities[id].durable_key.as_str())
                .collect();
            keys.sort_unstable();
            (1, &view.resource_groups[group_id].durable_key, keys)
        }
    }
}

fn check_durable_keys<T>(rows: &[T], key: impl Fn(&T) -> &str) -> Result<(), SchedError> {
    let mut keys = BTreeSet::new();
    if rows.iter().any(|row| !keys.insert(key(row))) {
        return Err(error::duplicate_key("durable_key"));
    }
    Ok(())
}

fn index<'a, T, K: Clone + Ord>(
    rows: &'a [T],
    id: impl Fn(&T) -> &K,
    name: &str,
) -> Result<BTreeMap<K, &'a T>, SchedError> {
    let mut map = BTreeMap::new();
    for row in rows {
        if map.insert(id(row).clone(), row).is_some() {
            return Err(error::duplicate_key(name));
        }
    }
    Ok(map)
}

fn disjoint_in_order(intervals: impl Iterator<Item = (SchedTime, SchedTime)>) -> bool {
    let mut previous_end = None;
    for (start, end) in intervals {
        if start >= end || previous_end.is_some_and(|t| t > start) {
            return false;
        }
        previous_end = Some(end);
    }
    true
}

fn check_times(view: &Validated<'_>, horizon: SchedTime) -> Result<(), SchedError> {
    for calendar in view.calendars.values() {
        let intervals = &calendar.intervals;
        if intervals.first().is_some_and(|i| i.start_at.0 < 0)
            || intervals.last().is_some_and(|i| i.end_at > horizon)
            || !disjoint_in_order(intervals.iter().map(|i| (i.start_at, i.end_at)))
        {
            return Err(error::invalid_snapshot(
                "calendar intervals must be positive, ordered, disjoint and within the horizon",
            ));
        }
    }
    for table in view.site_day_tables.values() {
        if !disjoint_in_order(
            table
                .working_days
                .iter()
                .map(|d| (d.day_start_at, d.day_end_at)),
        ) {
            return Err(error::invalid_snapshot(
                "working days must be positive, ordered and disjoint",
            ));
        }
        // Ordered, disjoint days make in-range cutoffs nondecreasing.
        if table
            .working_days
            .iter()
            .any(|day| !(day.day_start_at..=day.day_end_at).contains(&day.cutoff_at))
        {
            return Err(error::invalid_snapshot(
                "working-day cutoff must be within its day, including both endpoints",
            ));
        }
    }
    if view.load_buckets.values().any(|b| b.start_at >= b.end_at) {
        return Err(error::invalid_snapshot(
            "load bucket must end after it starts",
        ));
    }
    let mut spans = BTreeSet::new();
    if view
        .load_buckets
        .values()
        .any(|b| !spans.insert((b.start_at, b.end_at)))
    {
        return Err(error::duplicate_key("load bucket interval"));
    }
    Ok(())
}

fn check_resources(snapshot: &SchedulingSnapshot, view: &Validated<'_>) -> Result<(), SchedError> {
    let mut resources: Vec<_> = snapshot.resources.iter().collect();
    resources.sort_unstable_by_key(|r| &r.durable_key);
    for r in resources {
        duration::efficiency(&r.durable_key, r.efficiency_factor)?;
        if !view.calendars.contains_key(&r.calendar_id) {
            return Err(error::missing_reference(format!(
                "calendar for {}",
                r.durable_key
            )));
        }
    }
    for group in &snapshot.resource_groups {
        let mut seen = BTreeSet::new();
        if group.member_resource_ids.iter().any(|id| !seen.insert(id)) {
            return Err(error::duplicate_key("resource group member"));
        }
    }
    if snapshot
        .resource_groups
        .iter()
        .flat_map(|g| &g.member_resource_ids)
        .any(|id| !view.resources.contains_key(id))
    {
        return Err(error::missing_reference("resource group member"));
    }
    if snapshot.capability_windows.iter().any(|w| {
        !view.resources.contains_key(&w.resource_id)
            || !view.capabilities.contains_key(&w.capability_id)
    }) {
        return Err(error::missing_reference(
            "resource or capability of a qualification window",
        ));
    }
    Ok(())
}

fn check_finite(snapshot: &SchedulingSnapshot) -> Result<(), SchedError> {
    if snapshot.config.direction == Direction::Backward {
        return Err(error::unsupported_feature(
            "backward direction in finite mode",
        ));
    }
    if matches!(
        snapshot.config.priority_policy,
        PriorityPolicy::SetupAwareDueDate { .. }
    ) {
        return Err(error::unsupported_feature("setup-aware selection"));
    }
    if !snapshot.setup_matrix.is_empty() {
        return Err(error::unsupported_feature("setup matrix in finite mode"));
    }
    Ok(())
}

fn check_operation(view: &Validated<'_>, key: &OpKey) -> Result<(), SchedError> {
    let op = view.operations[key];
    let name = &op.durable_key;
    duration::check_run(order_sort_key(view, &key.order_ref), op)?;

    if op.requirements.len() > 1 {
        let mut lines = BTreeSet::new();
        if op
            .requirements
            .iter()
            .any(|req| !lines.insert(req.line_number))
        {
            return Err(error::duplicate_key(format!("requirement line on {name}")));
        }
    }
    let mut primaries = op.requirements.iter().filter(|req| req.is_primary);
    let primary = match (primaries.next(), primaries.next()) {
        (Some(req), None) if req.quantity == 1 => req,
        _ => {
            return Err(error::invalid_snapshot(format!(
                "{name} needs exactly one primary of quantity one"
            )));
        }
    };
    if op.requirements.len() > 1 {
        return Err(error::unsupported_feature(format!(
            "secondary requirement on {name}"
        )));
    }
    if primary.phase != RequirementPhase::SetupAndRun {
        return Err(error::unsupported_feature(format!(
            "partial primary phase on {name}"
        )));
    }
    if primary.assignment_policy == AssignmentPolicy::AnyQualifiedPerSegment {
        return Err(error::unsupported_feature(format!(
            "per-segment assignment policy on {name}"
        )));
    }
    match &primary.selector {
        ResourceSelector::Specific(id) => {
            if !view.resources.contains_key(id) {
                return Err(error::missing_reference(format!("resource for {name}")));
            }
        }
        ResourceSelector::Group {
            group_id,
            required_capabilities,
        } => {
            if !required_capabilities.is_empty() {
                return Err(error::unsupported_feature(format!(
                    "capability filter on {name}"
                )));
            }
            if !view.resource_groups.contains_key(group_id) {
                return Err(error::missing_reference(format!("group for {name}")));
            }
        }
    }
    if let Some(lock) = &op.lock {
        let label = format!("{}/{name}", order_sort_key(view, &key.order_ref));
        check_lock(view, &label, primary, lock)?;
    }
    Ok(())
}

fn check_lock(
    view: &Validated<'_>,
    label: &str,
    primary: &ResourceRequirement,
    lock: &LockedState,
) -> Result<(), SchedError> {
    let invalid = |problem: &str| Err(error::invalid_snapshot(format!("{label}: {problem}")));
    // Missing references take precedence over ineligible resources across the whole lock.
    let check_reference = |line: i32, id: &ExtKey| {
        if line != primary.line_number || !view.resources.contains_key(id) {
            return Err(error::missing_reference(format!(
                "requirement line or resource of the lock on {label}"
            )));
        }
        Ok(())
    };
    let check_eligibility = |id: &ExtKey| {
        let eligible = match &primary.selector {
            ResourceSelector::Specific(required) => required == id,
            ResourceSelector::Group { group_id, .. } => view.resource_groups[group_id]
                .member_resource_ids
                .contains(id),
        };
        if eligible {
            Ok(())
        } else {
            invalid("the requirement does not allow the locked resource")
        }
    };
    match lock {
        LockedState::InProgress {
            actual_started_at,
            assignments,
            ..
        } => {
            for assignment in assignments {
                check_reference(assignment.req_line_number, &assignment.resource_id)?;
            }
            for assignment in assignments {
                check_eligibility(&assignment.resource_id)?;
            }
            if assignments.len() != 1 {
                return invalid("work in progress needs exactly one assignment");
            }
            if actual_started_at.0 > 0 {
                return invalid("work in progress cannot start after the scheduling origin");
            }
        }
        LockedState::FrozenSchedule {
            start_at,
            end_at,
            bookings,
        } => {
            for booking in bookings {
                check_reference(booking.req_line_number, &booking.resource_id)?;
            }
            for booking in bookings {
                check_eligibility(&booking.resource_id)?;
            }
            if bookings.iter().any(|b| b.quantity != primary.quantity) {
                return invalid("frozen bookings must use the required quantity");
            }
            if bookings
                .array_windows()
                .any(|[a, b]| a.resource_id != b.resource_id)
            {
                return invalid("frozen bookings must stay on one resource");
            }
            let mut spans: Vec<_> = bookings.iter().map(|b| (b.start_at, b.end_at)).collect();
            spans.sort_unstable();
            if !disjoint_in_order(spans.iter().copied()) {
                return invalid("frozen bookings must be positive and disjoint");
            }
            // Disjoint spans in start order are also in end order.
            let envelope = spans.first().zip(spans.last()).map(|(a, b)| (a.0, b.1));
            if envelope != Some((*start_at, *end_at)) {
                return invalid("a frozen schedule must span exactly its bookings");
            }
            if end_at.0 <= 0 {
                return invalid("a frozen schedule must end after the scheduling origin");
            }
        }
    }
    Ok(())
}

// The table ID only distinguishes parallel lags with identical endpoints and
// day counts in the internal view. It never selects a vertex for traversal.
fn lag_key(lag: &EdgeLag) -> (u8, u64, Option<&ExtKey>) {
    match lag {
        EdgeLag::WallSeconds(s) => (0, *s, None),
        EdgeLag::WorkingDays {
            site_day_table_id,
            days,
        } => (1, u64::from(*days), Some(site_day_table_id)),
    }
}

fn compile_graph(view: &mut Validated<'_>, explicit: &[PrecedenceEdge]) -> Result<(), SchedError> {
    let mut routing: Vec<_> = view.operations.keys().collect();
    routing.sort_by_cached_key(|key| op_sort_key(view, key));
    let adjacent = routing
        .array_windows()
        .filter(|[a, b]| a.order_ref == b.order_ref);
    for &[pred, succ] in adjacent.clone() {
        let line = view.operations[pred].line_number;
        if line == view.operations[succ].line_number {
            return Err(error::duplicate_key(format!(
                "operation line {line} on {}",
                order_sort_key(view, &pred.order_ref)
            )));
        }
    }
    for key in &routing {
        check_operation(view, key)?;
    }
    if explicit.iter().any(|edge| {
        !view.operations.contains_key(&edge.predecessor)
            || !view.operations.contains_key(&edge.successor)
    }) {
        return Err(error::missing_reference("precedence edge endpoint"));
    }
    if explicit.iter().any(|edge| match &edge.lag {
        EdgeLag::WallSeconds(_) => false,
        EdgeLag::WorkingDays {
            site_day_table_id, ..
        } => !view.site_day_tables.contains_key(site_day_table_id),
    }) {
        return Err(error::missing_reference("working-day lag table"));
    }

    let mut edges = Vec::new();
    for &[pred, succ] in adjacent {
        let from = view.operations[pred];
        let to = view.operations[succ];
        let seconds = from
            .wait_s
            .checked_add(from.move_s)
            .and_then(|sum| sum.checked_add(to.queue_s))
            .ok_or_else(|| {
                error::invalid_duration(format!(
                    "lag from {} to {} overflows",
                    from.durable_key, to.durable_key
                ))
            })?;
        edges.push((pred, succ, EdgeLag::WallSeconds(seconds)));
    }
    // Keep every constraint, including repeated and same-order edges.
    edges.extend(
        explicit
            .iter()
            .map(|e| (&e.predecessor, &e.successor, e.lag.clone())),
    );
    // Sorting once by both endpoints orders both adjacency lists.
    edges.sort_unstable_by(|(p, s, l), (q, t, m)| {
        op_sort_key(view, p)
            .cmp(&op_sort_key(view, q))
            .then_with(|| op_sort_key(view, s).cmp(&op_sort_key(view, t)))
            .then_with(|| lag_key(l).cmp(&lag_key(m)))
    });
    for key in routing {
        view.predecessors.insert(key.clone(), Vec::new());
        view.successors.insert(key.clone(), Vec::new());
    }
    for (pred, succ, lag) in edges {
        let Some(incoming) = view.predecessors.get_mut(succ) else {
            unreachable!("every validated successor has an incoming list")
        };
        let Some(outgoing) = view.successors.get_mut(pred) else {
            unreachable!("every validated predecessor has an outgoing list")
        };
        incoming.push((pred.clone(), lag.clone()));
        outgoing.push((succ.clone(), lag));
    }
    Ok(())
}

fn topological_order(view: &Validated<'_>) -> Result<Vec<OpKey>, SchedError> {
    let mut order = Vec::with_capacity(view.operations.len());
    let mut ready = BTreeMap::new();
    let mut remaining = BTreeMap::new();
    for (key, incoming) in &view.predecessors {
        remaining.insert(key, incoming.len());
        if incoming.is_empty() {
            ready.insert(op_sort_key(view, key), key);
        }
    }
    while let Some((_, key)) = ready.pop_first() {
        order.push(key.clone());
        for (succ, _) in &view.successors[key] {
            let Some(count) = remaining.get_mut(succ) else {
                unreachable!("every successor has a predecessor count")
            };
            let Some(next) = count.checked_sub(1) else {
                unreachable!("each outgoing edge must have a matching incoming edge")
            };
            *count = next;
            if next == 0 {
                ready.insert(op_sort_key(view, succ), succ);
            }
        }
    }
    if let Some(start) = remaining
        .iter()
        .filter_map(|(&key, &count)| (count > 0).then_some(key))
        .min_by_key(|key| op_sort_key(view, key))
    {
        return Err(cycle_error(view, &remaining, start));
    }
    Ok(order)
}

// Every vertex left by Kahn has an unprocessed predecessor. Walk backwards
// until a vertex repeats, then report only the closed walk in forward order.
// This also handles a long acyclic tail without recursion.
fn cycle_error<'a>(
    view: &'a Validated<'_>,
    remaining: &BTreeMap<&OpKey, usize>,
    mut key: &'a OpKey,
) -> SchedError {
    let mut path = Vec::new();
    let mut seen = BTreeMap::new();
    loop {
        if let Some(start) = seen.insert(key, path.len()) {
            path.push(key);
            let labels: Vec<_> = path[start..]
                .iter()
                .rev()
                .map(|k| {
                    let (order, line, op) = op_sort_key(view, k);
                    format!("{order}/{line}/{op}")
                })
                .collect();
            return error::precedence_cycle(labels.join(" -> "));
        }
        path.push(key);
        let Some((pred, _)) = view.predecessors[key]
            .iter()
            .find(|(p, _)| remaining[p] > 0)
        else {
            unreachable!("a blocked vertex must have a blocked predecessor")
        };
        key = pred;
    }
}

#[cfg(test)]
mod tests {
    use rust_decimal::Decimal;

    use super::*;
    use crate::fixture::{SnapshotBuilder, op_key, operation};
    use crate::{
        BookingPhase, LockedAssignment, LockedBooking, MaterialConstraintMode,
        ResourceCapabilityWindow, RunDuration, SetupFrom, SetupMatrixEntry,
    };

    fn id(name: &str) -> ExtKey {
        ExtKey(name.into())
    }

    fn key(order: &str, op: &str) -> OpKey {
        op_key(&OrderRef::WorkOrder(id(order)), op)
    }

    // A/cut feeds both A/pack and B/coat. C/ship needs both, D/tag is isolated.
    fn snapshot() -> SchedulingSnapshot {
        let mut b = SnapshotBuilder::default();
        b.config(Direction::Forward, MaterialConstraintMode::Off, 20);
        let cal = b.calendar("open", &[(0, 8), (8, 20)]);
        let table = b.site_day_table("days", &[(0, 10, 2), (10, 20, 12)]);
        b.bucket("early", 0, 10);
        b.bucket("late", 8, 20);
        let saw = b.resource("saw", &cal);
        let bench = b.resource("bench", &cal);
        let group = b.group("shop", &[saw.clone(), bench]);
        let specific = ResourceSelector::Specific(saw);
        let step =
            |name, line| operation(name, line, specific.clone(), RunDuration::FixedSeconds(1));
        let mut cut = step("cut", 1);
        cut.wait_s = 2;
        cut.move_s = 3;
        let mut pack = step("pack", 3);
        pack.queue_s = 4;
        b.order("A", 20, [cut, pack]);
        b.order(
            "B",
            20,
            [operation(
                "coat",
                1,
                group,
                RunDuration::RatePerHour(Decimal::ONE),
            )],
        );
        b.order("C", 20, [step("ship", 1)]);
        b.order("D", 20, [step("tag", 1)]);
        b.edge(key("A", "cut"), key("B", "coat"), EdgeLag::WallSeconds(1));
        b.edge(
            key("B", "coat"),
            key("C", "ship"),
            EdgeLag::WorkingDays {
                site_day_table_id: table,
                days: 1,
            },
        );
        b.edge(key("A", "pack"), key("C", "ship"), EdgeLag::WallSeconds(0));
        let mut s = b.build();
        s.capabilities = vec![
            Capability {
                id: id("cap1"),
                durable_key: "weld".into(),
            },
            Capability {
                id: id("cap2"),
                durable_key: "drill".into(),
            },
        ];
        s.capability_windows.push(ResourceCapabilityWindow {
            id: id("window"),
            resource_id: id("bench"),
            capability_id: id("cap1"),
            effective_at: None,
            expiration_at: None,
        });
        s
    }

    fn reject(change: impl FnOnce(&mut SchedulingSnapshot)) -> SchedError {
        let mut s = snapshot();
        change(&mut s);
        validate(&s).expect_err("the edited snapshot must fail validation")
    }

    fn cut(s: &mut SchedulingSnapshot) -> &mut SchedOperation {
        &mut s.orders[0].operations[0]
    }

    #[test]
    fn positive_horizon() {
        let mut s = SnapshotBuilder::default().build();
        assert!(validate(&s).is_ok());
        s.config.horizon_end_at = SchedTime(0);
        assert!(validate(&s).unwrap_err().is_invalid_snapshot());
    }

    #[test]
    fn ordered_intervals() {
        assert!(reject(|s| s.calendars[0].intervals.reverse()).is_invalid_snapshot());
    }

    #[test]
    fn disjoint_intervals() {
        assert!(
            reject(|s| s.calendars[0].intervals[0].end_at = SchedTime(9)).is_invalid_snapshot()
        );
    }

    #[test]
    fn nonempty_intervals() {
        assert!(
            reject(|s| s.calendars[0].intervals[0].end_at = SchedTime(0)).is_invalid_snapshot()
        );
    }

    #[test]
    fn interval_before_origin() {
        assert!(
            reject(|s| s.calendars[0].intervals[0].start_at = SchedTime(-1)).is_invalid_snapshot()
        );
    }

    #[test]
    fn interval_after_horizon() {
        assert!(
            reject(|s| s.calendars[0].intervals[1].end_at = SchedTime(21)).is_invalid_snapshot()
        );
    }

    #[test]
    fn unique_calendar_id() {
        assert!(reject(|s| s.calendars.push(s.calendars[0].clone())).is_duplicate_key());
    }

    #[test]
    fn ordered_days() {
        assert!(reject(|s| s.site_day_tables[0].working_days.reverse()).is_invalid_snapshot());
    }

    #[test]
    fn disjoint_days() {
        assert!(
            reject(|s| s.site_day_tables[0].working_days[0].day_end_at = SchedTime(11))
                .is_invalid_snapshot()
        );
    }

    #[test]
    fn nonempty_days() {
        assert!(
            reject(|s| {
                let day = &mut s.site_day_tables[0].working_days[1];
                day.day_end_at = day.day_start_at;
                day.cutoff_at = day.day_start_at;
            })
            .is_invalid_snapshot()
        );
    }

    #[test]
    fn cutoff_before_day_start() {
        let mut b = SnapshotBuilder::default();
        b.site_day_table("days", &[(0, 10, 5), (20, 30, 15), (40, 50, 45)]);
        assert!(validate(&b.build()).is_err_and(|e| e.is_invalid_snapshot()));
    }

    #[test]
    fn cutoff_after_day_end() {
        let mut b = SnapshotBuilder::default();
        b.site_day_table("days", &[(0, 10, 5), (20, 30, 31), (40, 50, 45)]);
        assert!(validate(&b.build()).is_err_and(|e| e.is_invalid_snapshot()));
    }

    #[test]
    fn cutoff_at_either_day_boundary() {
        let mut b = SnapshotBuilder::default();
        b.site_day_table("days", &[(0, 10, 10), (10, 20, 10)]);
        assert!(validate(&b.build()).is_ok());
    }

    #[test]
    fn nondecreasing_cutoffs() {
        let mut builder = SnapshotBuilder::default();
        builder.site_day_table("days", &[(0, 10, 1), (10, 20, 18), (20, 30, 15)]);
        let mut s = builder.build();
        assert!(validate(&s).unwrap_err().is_invalid_snapshot());

        // The repeated cutoff precedes the third day's start.
        s.site_day_tables[0].working_days[2].cutoff_at = SchedTime(18);
        assert!(validate(&s).is_err_and(|e| e.is_invalid_snapshot()));

        // Equal cutoffs are valid at the shared boundary.
        s.site_day_tables[0].working_days[1].cutoff_at = SchedTime(20);
        s.site_day_tables[0].working_days[2].cutoff_at = SchedTime(20);
        assert!(validate(&s).is_ok());
    }

    #[test]
    fn unique_table_id() {
        assert!(
            reject(|s| s.site_day_tables.push(s.site_day_tables[0].clone())).is_duplicate_key()
        );
    }

    #[test]
    fn unique_bucket_id() {
        assert!(reject(|s| s.load_buckets[1].bucket_id = id("early")).is_duplicate_key());
    }

    #[test]
    fn unique_bucket_span() {
        let err = reject(|s| {
            s.load_buckets[1].start_at = SchedTime(0);
            s.load_buckets[1].end_at = SchedTime(10);
        });
        assert!(err.is_duplicate_key());
    }

    #[test]
    fn nonempty_bucket() {
        assert!(reject(|s| s.load_buckets[1].end_at = SchedTime(8)).is_invalid_snapshot());
    }

    #[test]
    fn positive_efficiency() {
        assert!(reject(|s| s.resources[0].efficiency_factor = Decimal::ZERO).is_invalid_duration());
    }

    fn rated_cut() -> SchedulingSnapshot {
        let mut b = SnapshotBuilder::default();
        let cal = b.calendar("open", &[(0, 60)]);
        let saw = b.resource("saw", &cal);
        let mut op = operation(
            "cut",
            1,
            ResourceSelector::Specific(saw),
            RunDuration::RatePerHour(Decimal::new(514_285_714, 6)),
        );
        op.remaining_qty = Decimal::from(7);
        op.durable_key = "rough-cut".into();
        b.order("A", 60, [op]);
        let mut s = b.build();
        s.orders[0].durable_key = "batch-42".into();
        s.resources[0].durable_key = "bandsaw-3".into();
        s.resources[0].efficiency_factor = Decimal::new(95, 2);
        s
    }

    #[test]
    fn repeating_rate_names_order_and_operation() {
        let mut s = rated_cut();
        cut(&mut s).run_duration = RunDuration::RatePerHour(Decimal::from(3600) / Decimal::from(7));
        let err = crate::schedule(&s).expect_err("repeating rate must fail");
        assert!(err.is_invalid_duration());
        assert_eq!(
            message(&err),
            "invalid duration: batch-42/rough-cut: run rate exceeds 6 decimal places"
        );
        assert!(validate(&s).is_err_and(|e| e.is_invalid_duration()));
    }

    #[test]
    fn rate_precision_applies_even_without_work() {
        let mut s = rated_cut();
        cut(&mut s).remaining_qty = Decimal::ZERO;
        cut(&mut s).run_duration = RunDuration::RatePerHour(Decimal::new(1, 7));
        assert!(validate(&s).is_err_and(|e| e.is_invalid_duration()));
    }

    #[test]
    fn efficiency_precision_names_the_resource() {
        let mut s = rated_cut();
        s.resources[0].efficiency_factor = Decimal::new(95_001, 5);
        let err = validate(&s).expect_err("five decimal places must fail");
        assert!(err.is_invalid_duration());
        assert_eq!(
            message(&err),
            "invalid duration: bandsaw-3: efficiency exceeds 4 decimal places"
        );
    }

    #[test]
    fn six_place_rate_rounds_once_and_ignores_trailing_zeros() -> Result<(), SchedError> {
        let mut s = rated_cut();
        for (rate, efficiency) in [
            (Decimal::new(514_285_714, 6), Decimal::new(95, 2)),
            (Decimal::new(51_428_571_400, 8), Decimal::new(950_000, 6)),
            (Decimal::new(514_285_714, 6), Decimal::new(950_100, 6)),
        ] {
            cut(&mut s).run_duration = RunDuration::RatePerHour(rate);
            s.resources[0].efficiency_factor = efficiency;
            let result = crate::schedule(&s)?;
            assert_eq!(result.operations[0].run_s, 52);
            crate::verify_schedule(&s, &result)?;
        }
        Ok(())
    }

    #[test]
    fn verifier_names_invalid_efficiency_without_validation() -> Result<(), SchedError> {
        let mut s = rated_cut();
        let result = crate::schedule(&s)?;
        for factor in [Decimal::ZERO, Decimal::new(95_001, 5)] {
            s.resources[0].efficiency_factor = factor;
            let err = crate::verify_schedule(&s, &result).expect_err("invalid efficiency");
            assert!(err.is_invalid_duration());
            assert!(message(&err).contains("bandsaw-3"), "{err}");
        }
        Ok(())
    }

    #[test]
    fn run_errors_name_order_and_operation_in_both_paths() -> Result<(), SchedError> {
        let mut s = rated_cut();
        let result = crate::schedule(&s)?;
        for (qty, rate) in [
            (Decimal::MAX, Decimal::ONE),
            (Decimal::from(u64::MAX), Decimal::ONE),
            (Decimal::NEGATIVE_ONE, Decimal::ONE),
            (Decimal::ONE, Decimal::ZERO),
            (Decimal::ZERO, Decimal::new(1, 7)),
        ] {
            cut(&mut s).remaining_qty = qty;
            cut(&mut s).run_duration = RunDuration::RatePerHour(rate);
            for err in [
                crate::schedule(&s).expect_err("invalid run"),
                crate::verify_schedule(&s, &result).expect_err("invalid run"),
            ] {
                assert!(err.is_invalid_duration(), "{err}");
                assert!(message(&err).contains("batch-42/rough-cut"), "{err}");
            }
        }
        Ok(())
    }

    #[test]
    fn nonnegative_quantity() {
        assert!(reject(|s| cut(s).remaining_qty = Decimal::NEGATIVE_ONE).is_invalid_duration());
    }

    #[test]
    fn positive_rate_for_work() {
        assert!(
            reject(|s| cut(s).run_duration = RunDuration::RatePerHour(Decimal::ZERO))
                .is_invalid_duration()
        );
    }

    #[test]
    fn zero_work() {
        let mut s = snapshot();
        cut(&mut s).run_duration = RunDuration::RatePerHour(Decimal::ZERO);
        cut(&mut s).remaining_qty = Decimal::ZERO;
        s.orders[0].operations[1].run_duration = RunDuration::FixedSeconds(0);
        assert!(validate(&s).is_ok());
    }

    #[test]
    fn primary_required() {
        assert!(reject(|s| cut(s).requirements.clear()).is_invalid_snapshot());
        assert!(reject(|s| cut(s).requirements[0].is_primary = false).is_invalid_snapshot());
    }

    fn add_requirement(s: &mut SchedulingSnapshot, line: i32, primary: bool) {
        let reqs = &mut cut(s).requirements;
        let mut extra = reqs[0].clone();
        extra.line_number = line;
        extra.is_primary = primary;
        reqs.push(extra);
    }

    #[test]
    fn sole_primary() {
        assert!(reject(|s| add_requirement(s, 2, true)).is_invalid_snapshot());
    }

    #[test]
    fn unit_primary() {
        assert!(reject(|s| cut(s).requirements[0].quantity = 2).is_invalid_snapshot());
    }

    #[test]
    fn unique_requirement_line() {
        assert!(reject(|s| add_requirement(s, 1, false)).is_duplicate_key());
    }

    #[test]
    fn unique_operation_line() {
        assert!(reject(|s| cut(s).line_number = 3).is_duplicate_key());
    }

    #[test]
    fn order_reference_includes_its_source() -> Result<(), SchedError> {
        let mut s = snapshot();
        s.orders[3].order_ref = OrderRef::PlannedOrder(id("A"));
        let view = validate(&s)?;
        assert_eq!(order_sort_key(&view, &OrderRef::WorkOrder(id("A"))), "A");
        assert_eq!(order_sort_key(&view, &OrderRef::PlannedOrder(id("A"))), "D");
        Ok(())
    }

    #[test]
    fn operation_keys_are_local_to_the_order() -> Result<(), SchedError> {
        let mut s = snapshot();
        let tag = &mut s.orders[3].operations[0];
        tag.op_id = id("cut");
        tag.durable_key = "cut".into();
        let view = validate(&s)?;
        assert_eq!(op_sort_key(&view, &key("A", "cut")), ("A", 1, "cut"));
        assert_eq!(op_sort_key(&view, &key("D", "cut")), ("D", 1, "cut"));
        Ok(())
    }

    #[test]
    fn group_resource_and_capability_can_share_keys() -> Result<(), SchedError> {
        let mut s = snapshot();
        s.resource_groups[0].id = id("saw");
        s.resource_groups[0].durable_key = "saw".into();
        s.orders[1].operations[0].requirements[0].selector = ResourceSelector::Group {
            group_id: id("saw"),
            required_capabilities: vec![],
        };
        s.capabilities[1].id = id("saw");
        s.capabilities[1].durable_key = "saw".into();
        let view = validate(&s)?;
        assert_eq!(view.resources[&id("saw")].durable_key, "saw");
        assert_eq!(view.resource_groups[&id("saw")].durable_key, "saw");
        assert_eq!(view.capabilities[&id("saw")].durable_key, "saw");
        Ok(())
    }

    #[test]
    fn durable_keys_can_repeat_with_distinct_external_ids() -> Result<(), SchedError> {
        let mut s = snapshot();
        s.orders[0].durable_key = "coat".into();
        cut(&mut s).durable_key = "coat".into();
        s.resource_groups[0].durable_key = "saw".into();
        let view = validate(&s)?;
        assert_eq!(op_sort_key(&view, &key("A", "cut")), ("coat", 1, "coat"));
        assert_eq!(op_sort_key(&view, &key("B", "coat")), ("B", 1, "coat"));
        Ok(())
    }

    #[test]
    fn unique_external_ids() {
        assert!(
            reject(|s| s.orders[3].order_ref = OrderRef::WorkOrder(id("A"))).is_duplicate_key()
        );
        assert!(reject(|s| cut(s).op_id = id("pack")).is_duplicate_key());
        assert!(reject(|s| s.resources[0].id = id("bench")).is_duplicate_key());
        let err = reject(|s| {
            let mut group = s.resource_groups[0].clone();
            group.durable_key = "other".into();
            s.resource_groups.push(group);
        });
        assert!(err.is_duplicate_key());
        assert!(reject(|s| s.capabilities[1].id = id("cap1")).is_duplicate_key());
    }

    #[test]
    fn unique_business_keys() {
        assert!(reject(|s| s.orders[1].durable_key = "A".into()).is_duplicate_key());
        assert!(reject(|s| cut(s).durable_key = "pack".into()).is_duplicate_key());
        assert!(reject(|s| s.resources[0].durable_key = "bench".into()).is_duplicate_key());
        let err = reject(|s| {
            let mut group = s.resource_groups[0].clone();
            group.id = id("other");
            s.resource_groups.push(group);
        });
        assert!(err.is_duplicate_key());
        assert!(reject(|s| s.capabilities[0].durable_key = "drill".into()).is_duplicate_key());
    }

    #[test]
    fn resource_calendar() {
        assert!(reject(|s| s.resources[0].calendar_id = id("missing")).is_missing_reference());
    }

    #[test]
    fn duplicate_group_member_is_rejected() {
        let mut s = snapshot();
        s.resource_groups[0].member_resource_ids.push(id("saw"));
        assert!(validate(&s).is_err_and(|e| e.is_duplicate_key()));
    }

    #[test]
    fn group_member() {
        assert!(
            reject(|s| s.resource_groups[0].member_resource_ids.push(id("missing")))
                .is_missing_reference()
        );
    }

    #[test]
    fn specific_resource() {
        assert!(
            reject(|s| cut(s).requirements[0].selector = ResourceSelector::Specific(id("missing")))
                .is_missing_reference()
        );
    }

    #[test]
    fn missing_resource_group() {
        assert!(reject(|s| s.resource_groups.clear()).is_missing_reference());
    }

    #[test]
    fn qualification_window() {
        assert!(
            reject(|s| s.capability_windows[0].resource_id = id("missing")).is_missing_reference()
        );
        assert!(
            reject(|s| s.capability_windows[0].capability_id = id("missing"))
                .is_missing_reference()
        );
    }

    #[test]
    fn lag_table() {
        assert!(reject(|s| s.site_day_tables.clear()).is_missing_reference());
    }

    #[test]
    fn edge_predecessor() {
        assert!(
            reject(|s| s.precedence_edges[0].predecessor = key("A", "coat")).is_missing_reference()
        );
    }

    #[test]
    fn edge_successor() {
        assert!(
            reject(|s| s.precedence_edges[0].successor = key("missing", "coat"))
                .is_missing_reference()
        );
    }

    #[test]
    fn finite_forward() {
        let mut s = snapshot();
        s.config.capacity_mode = CapacityMode::Finite;
        for policy in [
            PriorityPolicy::DueDate,
            PriorityPolicy::PriorityDueDate,
            PriorityPolicy::CriticalRatio,
        ] {
            s.config.priority_policy = policy;
            assert!(validate(&s).is_ok());
        }
    }

    #[test]
    fn unbuilt_finite_features() {
        let changes: [fn(&mut SchedulingSnapshot); 3] = [
            |s| s.config.direction = Direction::Backward,
            |s| s.config.priority_policy = PriorityPolicy::SetupAwareDueDate { lookahead_s: 0 },
            |s| {
                s.setup_matrix.push(SetupMatrixEntry {
                    resource_id: id("saw"),
                    from: SetupFrom::Any,
                    to_family_id: id("blue"),
                    setup_s: 1,
                })
            },
        ];
        for change in changes {
            let mut s = snapshot();
            change(&mut s);
            assert!(validate(&s).is_ok());
            s.config.capacity_mode = CapacityMode::Finite;
            assert!(validate(&s).unwrap_err().is_unsupported_feature());
        }
    }

    fn booking(resource: &str, phase: BookingPhase, start: i64, end: i64) -> LockedBooking {
        LockedBooking {
            req_line_number: 1,
            resource_id: id(resource),
            phase,
            quantity: 1,
            start_at: SchedTime(start),
            end_at: SchedTime(end),
        }
    }

    fn frozen(start: i64, end: i64, bookings: Vec<LockedBooking>) -> Option<LockedState> {
        Some(LockedState::FrozenSchedule {
            start_at: SchedTime(start),
            end_at: SchedTime(end),
            bookings,
        })
    }

    fn in_progress(start: i64, assignments: &[(i32, &str)]) -> Option<LockedState> {
        Some(LockedState::InProgress {
            actual_started_at: SchedTime(start),
            setup_complete: true,
            elapsed_setup_s: 0,
            elapsed_run_s: 0,
            assignments: assignments
                .iter()
                .map(|&(req_line_number, resource)| LockedAssignment {
                    req_line_number,
                    resource_id: id(resource),
                })
                .collect(),
        })
    }

    #[test]
    fn valid_locks() {
        let mut s = snapshot();
        let setup = booking("saw", BookingPhase::Setup, -3, -1);
        let run = booking("saw", BookingPhase::Run, 1, 2);
        cut(&mut s).lock = frozen(-3, 2, vec![run, setup]);
        // The group holds both resources, so either one can carry its lock.
        s.orders[1].operations[0].lock = in_progress(0, &[(1, "bench")]);
        assert!(validate(&s).is_ok());
        s.config.capacity_mode = CapacityMode::Finite;
        assert!(validate(&s).is_ok());
    }

    #[test]
    fn malformed_frozen_schedule() {
        let run = |start, end| booking("saw", BookingPhase::Run, start, end);
        let mut double = run(0, 2);
        double.quantity = 2;
        for lock in [
            frozen(0, 1, vec![]),
            frozen(-2, 0, vec![run(-2, 0)]),
            frozen(0, 2, vec![run(1, 2)]),
            frozen(1, 3, vec![run(1, 2)]),
            frozen(1, 2, vec![run(1, 2), run(2, 2)]),
            frozen(0, 2, vec![double]),
            frozen(0, 3, vec![run(0, 2), run(1, 3)]),
        ] {
            let err = reject(|s| cut(s).lock = lock);
            assert!(err.is_invalid_snapshot(), "{err}");
            assert!(err.to_string().contains("A/cut"), "{err}");
        }
    }

    #[test]
    fn frozen_schedule_uses_one_resource() {
        let bookings = vec![
            booking("saw", BookingPhase::Setup, 0, 1),
            booking("bench", BookingPhase::Run, 1, 2),
        ];
        let err = reject(|s| s.orders[1].operations[0].lock = frozen(0, 2, bookings));
        assert!(err.is_invalid_snapshot());
    }

    #[test]
    fn malformed_in_progress() {
        for lock in [
            in_progress(1, &[(1, "saw")]),
            in_progress(0, &[]),
            in_progress(0, &[(1, "saw"), (1, "saw")]),
        ] {
            assert!(reject(|s| cut(s).lock = lock).is_invalid_snapshot());
        }
    }

    #[test]
    fn locked_resource_outside_the_requirement() {
        let run = || vec![booking("bench", BookingPhase::Run, 0, 1)];
        for lock in [frozen(0, 1, run()), in_progress(0, &[(1, "bench")])] {
            assert!(reject(|s| cut(s).lock = lock).is_invalid_snapshot());
        }
        let err = reject(|s| {
            s.resource_groups[0].member_resource_ids = vec![id("saw")];
            s.orders[1].operations[0].lock = frozen(0, 1, run());
        });
        assert!(err.is_invalid_snapshot());
    }

    #[test]
    fn frozen_references_precede_eligibility_in_both_orders() {
        let bench = booking("bench", BookingPhase::Run, 0, 1);
        for (line, resource) in [(1, "missing"), (2, "saw")] {
            let mut dangling = booking(resource, BookingPhase::Run, 1, 2);
            dangling.req_line_number = line;
            let mut bookings = vec![bench.clone(), dangling];
            let first = reject(|s| cut(s).lock = frozen(0, 2, bookings.clone()));
            bookings.reverse();
            let reversed = reject(|s| cut(s).lock = frozen(0, 2, bookings));
            assert!(first.is_missing_reference(), "{first}");
            assert!(reversed.is_missing_reference(), "{reversed}");
        }
    }

    #[test]
    fn assignment_references_precede_eligibility_in_both_orders() {
        for dangling in [(1, "missing"), (2, "saw")] {
            for assignments in [[(1, "bench"), dangling], [dangling, (1, "bench")]] {
                let err = reject(|s| cut(s).lock = in_progress(0, &assignments));
                assert!(err.is_missing_reference(), "{err}");
            }
        }
    }

    #[test]
    fn dangling_lock_references() {
        let mut other_line = booking("saw", BookingPhase::Run, 0, 1);
        other_line.req_line_number = 2;
        for lock in [
            in_progress(0, &[(2, "saw")]),
            in_progress(0, &[(1, "missing")]),
            frozen(0, 1, vec![other_line]),
            frozen(0, 1, vec![booking("missing", BookingPhase::Run, 0, 1)]),
        ] {
            assert!(reject(|s| cut(s).lock = lock).is_missing_reference());
        }
    }

    #[test]
    fn secondary_requirement() {
        assert!(reject(|s| add_requirement(s, 2, false)).is_unsupported_feature());
    }

    #[test]
    fn partial_phase() {
        for phase in [RequirementPhase::SetupOnly, RequirementPhase::RunOnly] {
            assert!(reject(|s| cut(s).requirements[0].phase = phase).is_unsupported_feature());
        }
    }

    #[test]
    fn per_segment() {
        assert!(
            reject(|s| cut(s).requirements[0].assignment_policy =
                AssignmentPolicy::AnyQualifiedPerSegment)
            .is_unsupported_feature()
        );
    }

    #[test]
    fn capability_filter() {
        let err = reject(|s| {
            cut(s).requirements[0].selector = ResourceSelector::Group {
                group_id: id("shop"),
                required_capabilities: vec![id("cap1")],
            }
        });
        assert!(err.is_unsupported_feature());
    }

    #[test]
    fn specific_setup_on_a_group_member() {
        let mut s = snapshot();
        cut(&mut s).base_setup_s = 1;
        assert!(validate(&s).is_ok());
    }

    #[test]
    fn ignored_setup_and_priority_policy() {
        let mut s = snapshot();
        s.orders[1].operations[0].base_setup_s = 1;
        cut(&mut s).setup_family_id = Some(id("blue"));
        s.setup_matrix.push(SetupMatrixEntry {
            resource_id: id("unused"),
            from: SetupFrom::Any,
            to_family_id: id("blue"),
            setup_s: 9,
        });
        s.initial_setup_families.insert(id("unused"), id("red"));
        s.config.priority_policy = PriorityPolicy::SetupAwareDueDate { lookahead_s: 5 };
        assert!(validate(&s).is_ok());
    }

    #[test]
    fn lag_overflow() {
        assert!(reject(|s| cut(s).wait_s = u64::MAX).is_invalid_duration());
        assert!(reject(|s| s.orders[0].operations[1].queue_s = u64::MAX).is_invalid_duration());
    }

    #[test]
    fn adjacency_and_lags() -> Result<(), SchedError> {
        let mut s = snapshot();
        s.orders[0].operations.reverse();
        let view = validate(&s)?;
        assert_eq!(
            view.successors[&key("A", "cut")],
            [
                (key("A", "pack"), EdgeLag::WallSeconds(9)),
                (key("B", "coat"), EdgeLag::WallSeconds(1)),
            ]
        );
        assert_eq!(
            view.predecessors[&key("C", "ship")],
            [
                (key("A", "pack"), EdgeLag::WallSeconds(0)),
                (
                    key("B", "coat"),
                    EdgeLag::WorkingDays {
                        site_day_table_id: id("days"),
                        days: 1
                    }
                ),
            ]
        );
        assert!(view.predecessors[&key("D", "tag")].is_empty());
        assert!(view.successors[&key("D", "tag")].is_empty());
        Ok(())
    }

    fn link(s: &mut SchedulingSnapshot, predecessor: OpKey, successor: OpKey, seconds: u64) {
        s.precedence_edges.push(PrecedenceEdge {
            predecessor,
            successor,
            lag: EdgeLag::WallSeconds(seconds),
        });
    }

    #[test]
    fn parallel_edges() -> Result<(), SchedError> {
        let mut s = snapshot();
        s.precedence_edges.push(s.precedence_edges[0].clone());
        link(&mut s, key("A", "cut"), key("A", "pack"), 2);
        let view = validate(&s)?;
        let cut = key("A", "cut");
        assert_eq!(
            view.predecessors[&key("B", "coat")],
            [
                (cut.clone(), EdgeLag::WallSeconds(1)),
                (cut.clone(), EdgeLag::WallSeconds(1)),
            ]
        );
        assert_eq!(
            view.predecessors[&key("A", "pack")],
            [
                (cut.clone(), EdgeLag::WallSeconds(2)),
                (cut, EdgeLag::WallSeconds(9)),
            ]
        );
        assert_eq!(view.topological_order.len(), 5);
        Ok(())
    }

    fn message(err: &SchedError) -> String {
        // Display may append a backtrace when the test process requests one.
        err.to_string()
            .lines()
            .next()
            .expect("diagnostic has a first line")
            .to_owned()
    }

    #[test]
    fn self_loop() {
        let err = reject(|s| link(s, key("B", "coat"), key("B", "coat"), 0));
        assert!(err.is_precedence_cycle());
        assert_eq!(message(&err), "precedence cycle: B/1/coat -> B/1/coat");
    }

    #[test]
    fn cycle_path() {
        let mut s = snapshot();
        link(&mut s, key("C", "ship"), key("A", "cut"), 0);
        // A smaller blocked vertex downstream of the cycle must be omitted.
        s.orders[3].durable_key = "0".into();
        link(&mut s, key("A", "cut"), key("D", "tag"), 0);
        let err = validate(&s).unwrap_err();
        assert!(err.is_precedence_cycle());
        assert_eq!(
            message(&err),
            "precedence cycle: A/1/cut -> A/3/pack -> C/1/ship -> A/1/cut"
        );
        shuffle(&mut s);
        assert_eq!(message(&validate(&s).unwrap_err()), message(&err));
    }

    #[test]
    fn durable_sort_keys() -> Result<(), SchedError> {
        let mut s = snapshot();
        s.orders[0].durable_key = "order".into();
        cut(&mut s).durable_key = "step".into();
        s.resources[0].durable_key = "machine".into();
        s.resource_groups[0].durable_key = "group".into();
        let view = validate(&s)?;
        let op = key("A", "cut");
        assert_eq!(order_sort_key(&view, &op.order_ref), "order");
        assert_eq!(op_sort_key(&view, &op), ("order", 1, "step"));
        assert_eq!(
            target_sort_key(&view, &LoadTarget::Resource(id("saw"))),
            (0, "machine", vec![])
        );
        let group = LoadTarget::Group {
            group_id: id("shop"),
            required_capabilities: vec![id("cap1"), id("cap2")],
        };
        assert_eq!(
            target_sort_key(&view, &group),
            (1, "group", vec!["drill", "weld"])
        );
        Ok(())
    }

    fn traversal(s: &SchedulingSnapshot) -> Vec<&str> {
        let view = validate(s).expect("valid graph");
        view.topological_order
            .iter()
            .map(|k| view.operations[k].durable_key.as_str())
            .collect()
    }

    #[test]
    fn smallest_ready_key() {
        let mut s = snapshot();
        // Newly released A/pack must beat both B/coat and the waiting D/tag.
        let expected = ["cut", "pack", "coat", "ship", "tag"];
        assert_eq!(traversal(&s), expected);
        // Put D and B before A by ID, preserving all business keys.
        let remap = |order: &mut OrderRef| {
            if let OrderRef::WorkOrder(value) = order {
                *value = id(match value.0.as_str() {
                    "A" => "4",
                    "B" => "3",
                    "C" => "2",
                    "D" => "1",
                    _ => unreachable!("fixture contains only orders A to D"),
                });
            }
        };
        for order in &mut s.orders {
            remap(&mut order.order_ref);
            for op in &mut order.operations {
                op.op_id.0.insert(0, 'x');
            }
        }
        for edge in &mut s.precedence_edges {
            for k in [&mut edge.predecessor, &mut edge.successor] {
                remap(&mut k.order_ref);
                k.op_id.0.insert(0, 'x');
            }
        }
        assert_eq!(traversal(&s), expected);
    }

    fn shuffle(s: &mut SchedulingSnapshot) {
        for order in &mut s.orders {
            order.operations.reverse();
        }
        s.orders.reverse();
        s.precedence_edges.reverse();
        s.resources.reverse();
        s.resource_groups[0].member_resource_ids.reverse();
        s.capabilities.reverse();
        s.load_buckets.reverse();
    }

    #[test]
    fn shuffled_rows() {
        let mut s = snapshot();
        let expected = ["cut", "pack", "coat", "ship", "tag"];
        assert_eq!(traversal(&s), expected);
        shuffle(&mut s);
        assert_eq!(traversal(&s), expected);
        shuffle(&mut s);
        cut(&mut s).remaining_qty = Decimal::NEGATIVE_ONE;
        s.orders[3].operations[0].requirements.clear();
        let err = validate(&s).unwrap_err();
        assert!(err.is_invalid_duration());
        shuffle(&mut s);
        assert_eq!(message(&validate(&s).unwrap_err()), message(&err));
    }
}
