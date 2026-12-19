//! Milestone support checks, snapshot indexes and precedence (section 4.1).

#![expect(dead_code, reason = "S5 will consume the S3 indexes and sort keys")]

use std::collections::BTreeMap;

use crate::{
    Capability, EdgeLag, ExtKey, LoadBucketDef, LoadTarget, OpKey, OrderRef, PreExpandedCalendar,
    Resource, ResourceGroup, SchedError, SchedOperation, SchedOrder, SchedulingSnapshot,
    SiteDayTable, error,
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
    /// Pools by group identifier.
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

/// Checks milestone 1 inputs and builds the view used by CRP (C1, C8, C10, C14).
///
/// Check section 4.1 identities, references, intervals, bucket uniqueness,
/// resource constraints, durations, unique routing lines and one unit primary.
/// Compile adjacent lines in increasing order with wall lag equal to the
/// predecessor's wait plus move plus the successor's queue. Include explicit
/// inter-order edges and break topological ties with [op_sort_key].
///
/// # Errors
///
/// Reject finite mode, pins, secondary lines, partial phases, per-segment
/// continuity and capability filters as unsupported. Ignore setup families,
/// matrices, initial families and dispatch policy in infinite mode.
/// Report duplicate keys, missing references, invalid durations (including
/// lag sum overflow), other invalid input or a cycle with a readable path.
pub(crate) fn validate(snapshot: &SchedulingSnapshot) -> Result<Validated<'_>, SchedError> {
    // PLACEHOLDER(step 0)
    let _ = snapshot;
    Err(error::unsupported_feature("validation is pending S3"))
}

/// Returns the durable key of a known order (section 3.4, C14).
///
/// Infallible for keys in the view. An unknown key is a caller bug.
pub(crate) fn order_sort_key<'a>(view: &Validated<'a>, order_ref: &OrderRef) -> &'a str {
    // PLACEHOLDER(step 0)
    let _ = (view, order_ref);
    unimplemented!("S3 order sort key")
}

/// Returns order business key, line number and operation business key (C14).
///
/// Infallible for keys in the view. An unknown key is a caller bug.
pub(crate) fn op_sort_key<'a>(view: &Validated<'a>, op_key: &OpKey) -> (&'a str, i32, &'a str) {
    // PLACEHOLDER(step 0)
    let _ = (view, op_key);
    unimplemented!("S3 operation sort key")
}

/// Returns the canonical resource or pool projection (section 3.4, C14).
///
/// Resources yield rank zero, durable key and an empty list. Pools yield
/// rank one, group durable key and sorted capability durable keys. Infallible
/// for references in the view. An unknown reference is a caller bug.
pub(crate) fn target_sort_key<'a>(
    view: &Validated<'a>,
    target: &LoadTarget,
) -> (u8, &'a str, Vec<&'a str>) {
    // PLACEHOLDER(step 0)
    let _ = (view, target);
    unimplemented!("S3 target sort key")
}
