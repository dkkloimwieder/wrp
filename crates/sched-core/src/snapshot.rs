//! Normalized scheduling inputs supplied by the caller.

use std::collections::BTreeMap;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::{
    AssignmentPolicy, ExtKey, NodeKey, OrderRef, RequirementPhase, ResourceType, SchedTime,
    SetupFrom, TimeInterval, TransferRef,
};

/// How scheduling treats resource contention.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum CapacityMode {
    /// Project demand without delaying for contention.
    Infinite,
    /// Respect available capacity during placement.
    Finite,
}

/// The preferred direction for placing work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Direction {
    /// Place work as early as feasible.
    Forward,
    /// Work back from due dates and successor constraints.
    Backward,
}

/// Whether external material readiness constrains placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum MaterialConstraintMode {
    /// Ignore external material readiness.
    Off,
    /// Wait for known arrivals and block uncovered demand.
    On,
}

/// Priority rule for finite placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum PriorityPolicy {
    /// Earliest due date first.
    DueDate,
    /// Priority followed by earliest due date.
    PriorityDueDate,
    /// Rank by critical ratio.
    CriticalRatio,
    /// Earliest latest start first.
    ///
    /// The latest start is the due time minus the work of this and all later operations
    /// of the order. [weekly_open_s](PreExpandedCalendar::weekly_open_s) turns the work
    /// into elapsed time, so days that pass never change the order of waiting work.
    LatestStart,
    /// Consider setup changes among imminent candidates.
    SetupAwareDueDate {
        /// Length of the candidate window in seconds.
        lookahead_s: u64,
    },
}

/// Policies and time horizon for one run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleConfig {
    /// Treatment of resource limits.
    pub capacity_mode: CapacityMode,
    /// Preferred placement direction.
    pub direction: Direction,
    /// Treatment of external supply.
    pub material_mode: MaterialConstraintMode,
    /// Priority rule for finite scheduling, ignored in infinite mode.
    pub priority_policy: PriorityPolicy,
    /// Positive end of the scheduling horizon.
    pub horizon_end_at: SchedTime,
}

/// Resource availability expanded to elapsed seconds by the caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreExpandedCalendar {
    /// Calendar identifier.
    pub calendar_id: ExtKey,
    /// Sorted disjoint open intervals within the horizon.
    pub intervals: Vec<TimeInterval>,
    /// Open seconds of the normal week, at most 604,800.
    ///
    /// Exceptions do not count, so this value never comes from the intervals.
    /// Only [PriorityPolicy::LatestStart] reads it.
    #[serde(default)]
    pub weekly_open_s: u32,
}

/// One working day expressed in elapsed seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteWorkingDay {
    /// Inclusive start of the day.
    pub day_start_at: SchedTime,
    /// Exclusive end of the day.
    pub day_end_at: SchedTime,
    /// Receiving cutoff used for working-day lags.
    pub cutoff_at: SchedTime,
}

/// Pre-expanded working days for one lag calendar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteDayTable {
    /// Table identifier referenced by working-day edges.
    pub id: ExtKey,
    /// Non-overlapping days ordered by start time.
    pub working_days: Vec<SiteWorkingDay>,
}

/// One date of the planning time zone, open or closed.
///
/// These days let a transfer keep its local time across a clock change. The
/// length of the day gives the size of the change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalDay {
    /// Local midnight, or the first instant of the date if midnight does not exist.
    pub start_at: SchedTime,
    /// Start of the next date.
    pub end_at: SchedTime,
    /// First instant with the new clock, absent on a day of exactly 24 hours.
    ///
    /// The change can fall on either boundary of the day.
    pub clock_change_at: Option<SchedTime>,
}

/// A reporting interval for load and capacity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadBucketDef {
    /// Unique bucket identifier.
    pub bucket_id: ExtKey,
    /// Inclusive start, unique together with the end.
    pub start_at: SchedTime,
    /// Exclusive end strictly after the start.
    pub end_at: SchedTime,
}

/// A qualification a resource can hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capability {
    /// Qualification identifier.
    pub id: ExtKey,
    /// Unique business code used for ordering.
    pub durable_key: String,
}

/// A resource that can run one operation at a time.
///
/// Group distinct resources in a [ResourceGroup] to model parallel work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resource {
    /// Resource identifier.
    pub id: ExtKey,
    /// Unique business key used for ordering.
    pub durable_key: String,
    /// Type of capacity supplied.
    pub resource_type: ResourceType,
    /// Site hosting the resource.
    pub site_location_id: ExtKey,
    /// Availability calendar identifier.
    pub calendar_id: ExtKey,
    /// Positive multiplier applied to hourly rates.
    pub efficiency_factor: Decimal,
}

/// A group of resources at a site.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceGroup {
    /// Group identifier.
    pub id: ExtKey,
    /// Unique business key used for ordering.
    pub durable_key: String,
    /// Site hosting the group.
    pub site_location_id: ExtKey,
    /// Identifiers of the contributing resources.
    pub member_resource_ids: Vec<ExtKey>,
}

/// Period during which a resource holds a qualification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceCapabilityWindow {
    /// Window identifier.
    pub id: ExtKey,
    /// Qualified resource.
    pub resource_id: ExtKey,
    /// Qualification held.
    pub capability_id: ExtKey,
    /// Optional inclusive lower bound.
    pub effective_at: Option<SchedTime>,
    /// Optional exclusive upper bound.
    pub expiration_at: Option<SchedTime>,
}

/// A resource-specific changeover duration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupMatrixEntry {
    /// Resource whose setup changes.
    pub resource_id: ExtKey,
    /// Previous state matched by this entry.
    pub from: SetupFrom,
    /// Family required next.
    pub to_family_id: ExtKey,
    /// Duration of the changeover.
    pub setup_s: u64,
}

/// Source of capacity for a requirement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResourceSelector {
    /// Use the identified resource.
    Specific(
        /// Required resource identifier.
        ExtKey,
    ),
    /// Select from qualified group members.
    Group {
        /// Group to select from.
        group_id: ExtKey,
        /// Qualifications a member must hold.
        required_capabilities: Vec<ExtKey>,
    },
}

/// One line of an operation's resource demand.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceRequirement {
    /// Unique line within the operation.
    pub line_number: i32,
    /// Resource or group requested.
    pub selector: ResourceSelector,
    /// Positive units required, exactly one for the primary.
    pub quantity: u32,
    /// Phases requiring this capacity.
    pub phase: RequirementPhase,
    /// Resource assignment policy across bookings.
    pub assignment_policy: AssignmentPolicy,
    /// Whether this is the operation's sole primary requirement.
    pub is_primary: bool,
}

/// How to measure production time excluding setup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunDuration {
    /// Work with a rounded quantity in operation units.
    ConvertedRate {
        /// Operation units per hour.
        rate: Decimal,
        /// Base units per operation unit.
        conversion: Decimal,
        /// Exact remaining work.
        base_units: Decimal,
    },
    /// A fixed number of elapsed work seconds.
    FixedSeconds(
        /// Duration in seconds.
        u64,
    ),
    /// Units per hour before the efficiency adjustment.
    RatePerHour(
        /// Nominal rate, positive for positive remaining quantity.
        Decimal,
    ),
}

/// Readiness of material supplied outside the scheduled orders.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MaterialStatus {
    /// No external material constraint.
    NotRequired,
    /// Earliest instant when external material is ready.
    ReadyAt(
        /// External material availability time.
        SchedTime,
    ),
    /// Required material has no known arrival.
    UnknownBlocked,
}

/// One routing step to schedule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedOperation {
    /// Identifier within the order.
    pub op_id: ExtKey,
    /// Stable business key for sorting.
    pub durable_key: String,
    /// Unique position in the order's routing.
    pub line_number: i32,
    /// Units still to process, including later scrap.
    pub remaining_qty: Decimal,
    /// Fixed time or nominal rate.
    pub run_duration: RunDuration,
    /// Setup duration before changeover adjustments.
    pub base_setup_s: u64,
    /// Optional setup family for changeovers.
    pub setup_family_id: Option<ExtKey>,
    /// Passive time before this step in the routing.
    pub queue_s: u64,
    /// Transfer time after this step.
    pub move_s: u64,
    /// Wait time after this step.
    pub wait_s: u64,
    /// Whether setup can pause across calendar gaps.
    pub setup_interruptible: bool,
    /// Whether production can pause across calendar gaps.
    pub run_interruptible: bool,
    /// Start from the previous plan, used to detect a past-due start.
    pub prior_planned_start_at: Option<SchedTime>,
    /// External material constraint.
    pub material_status: MaterialStatus,
    /// Resource demand including one primary line.
    pub requirements: Vec<ResourceRequirement>,
}

/// An order and its routing steps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedOrder {
    /// Source-qualified order identifier.
    pub order_ref: OrderRef,
    /// Stable business key for sorting.
    pub durable_key: String,
    /// Site where the order is produced.
    pub site_location_id: ExtKey,
    /// Item to produce.
    pub item_id: ExtKey,
    /// Ordered quantity.
    pub quantity: Decimal,
    /// Scheduling priority.
    pub priority: i32,
    /// Optional lower bound on starting work.
    pub earliest_start_at: Option<SchedTime>,
    /// Requested completion time.
    pub due_at: SchedTime,
    /// The order has no due time, and `due_at` is only the end of the horizon.
    ///
    /// [PriorityPolicy::LatestStart] picks such an order after all orders with a due
    /// time, because the end of the horizon moves with each day. No other rule reads it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub without_due_time: bool,
    /// Routing steps sequenced by line number.
    pub operations: Vec<SchedOperation>,
}

/// A quantity of one item to move between two sites.
///
/// The transfer dispatches at the latest of the origin of the snapshot, the
/// planned dispatch, the bound of every incoming edge and its external parts.
/// It uses no resource. Goods processing at either site belongs to the lag of
/// an edge and never to the transfer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedTransfer {
    /// Source-qualified transfer identifier.
    pub transfer_ref: TransferRef,
    /// Business key for sorting, unique among transfers.
    pub durable_key: String,
    /// Item to move.
    pub item_id: ExtKey,
    /// Positive quantity to dispatch.
    pub quantity: Decimal,
    /// Origin site, which is also the identifier of its [SiteDayTable].
    pub src_site_location_id: ExtKey,
    /// Destination site, which is also the identifier of its [SiteDayTable].
    pub dst_site_location_id: ExtKey,
    /// Lower bound on the dispatch, absent if the goods can leave at once.
    pub planned_dispatch_at: Option<SchedTime>,
    /// Calendar days in transit at the same local time.
    pub transit_days: u32,
    /// Latest arrival that is on time.
    pub due_at: SchedTime,
    /// External parts that must be ready before the dispatch.
    pub material_status: MaterialStatus,
}

/// Minimum delay from predecessor finish to successor start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EdgeLag {
    /// Elapsed seconds independent of availability.
    WallSeconds(
        /// Minimum delay in seconds.
        u64,
    ),
    /// Delay measured using a receiving site's working days.
    WorkingDays {
        /// Identifier of the receiving calendar's day table.
        site_day_table_id: ExtKey,
        /// Working days to advance before applying the cutoff.
        days: u32,
    },
}

/// A directed dependency between operations and transfers.
///
/// A transfer finishes when it arrives and starts when it dispatches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrecedenceEdge {
    /// Operation or transfer that must finish first.
    pub predecessor: NodeKey,
    /// Operation or transfer constrained by the finish.
    pub successor: NodeKey,
    /// Delay after the predecessor finishes.
    pub lag: EdgeLag,
}

/// Scheduling inputs that do not depend on orders or on a plan.
///
/// One caller can read them once for many schedules. All instants count from one
/// origin, so a schedule with a later origin needs shifted copies.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaticSchedule {
    /// Pre-expanded resource calendars.
    pub calendars: Vec<PreExpandedCalendar>,
    /// Working days of each site that has a calendar.
    pub site_day_tables: Vec<SiteDayTable>,
    /// Receiving cutoffs of the same sites, one for each entry of `local_days`.
    ///
    /// These include closed days and are not cut to the bounds of the day.
    pub receiving_cutoffs: BTreeMap<ExtKey, Vec<SchedTime>>,
    /// Every date from the origin past the end of the range, open or closed.
    pub local_days: Vec<LocalDay>,
    /// Qualification catalog.
    pub capabilities: Vec<Capability>,
    /// Individual sources of capacity.
    pub resources: Vec<Resource>,
    /// Groups of resources.
    pub resource_groups: Vec<ResourceGroup>,
    /// Periods of resource qualification.
    pub capability_windows: Vec<ResourceCapabilityWindow>,
    /// Changeover rules by resource.
    pub setup_matrix: Vec<SetupMatrixEntry>,
    /// Route of each requested BOM revision for one unit, in line number order.
    ///
    /// For a lot, change only the remaining quantity of each copy.
    pub operations: BTreeMap<ExtKey, Vec<SchedOperation>>,
}

/// All inputs to one deterministic scheduling run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulingSnapshot {
    /// Shared material by item, site and demand pool.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pools: Vec<crate::shared::Pool>,
    /// Run policies and horizon.
    pub config: ScheduleConfig,
    /// Pre-expanded resource calendars.
    pub calendars: Vec<PreExpandedCalendar>,
    /// Working days for edge lags within and between orders.
    pub site_day_tables: Vec<SiteDayTable>,
    /// Intervals for reporting load and capacity.
    pub load_buckets: Vec<LoadBucketDef>,
    /// Qualification catalog.
    pub capabilities: Vec<Capability>,
    /// Individual sources of capacity.
    pub resources: Vec<Resource>,
    /// Groups of resources.
    pub resource_groups: Vec<ResourceGroup>,
    /// Periods of resource qualification.
    pub capability_windows: Vec<ResourceCapabilityWindow>,
    /// Changeover rules by resource.
    pub setup_matrix: Vec<SetupMatrixEntry>,
    /// Known starting family by resource identifier.
    pub initial_setup_families: BTreeMap<ExtKey, ExtKey>,
    /// Orders and their routing steps.
    pub orders: Vec<SchedOrder>,
    /// Explicit dependencies within and between orders and transfers.
    ///
    /// These edges supplement the routing chains. Each edge keeps its own lag.
    pub precedence_edges: Vec<PrecedenceEdge>,
    /// Transfers that await dispatch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transfers: Vec<SchedTransfer>,
    /// Every date from the origin past the horizon, needed only with transfers.
    ///
    /// The days are in order without a gap. Each working day of a site that
    /// takes part in a transfer has the bounds of one of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub local_days: Vec<LocalDay>,
}
