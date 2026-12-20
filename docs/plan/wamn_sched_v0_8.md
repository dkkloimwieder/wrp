# Production Scheduling Engine (`sched-core`) — Specification & Implementation Plan

**Status:** Draft v0.8 — Locked for Milestone 1 implementation. Aligned with WAMN Operational Base Schema v0.101 and MRP Engine Specification v2.3.

**Scope:** Headless pure native Rust scheduling engine (`sched-core`) supporting **Tier 1 (Infinite-Capacity CRP)** and **Tier 2 (Finite-Capacity Heuristic Scheduling)**, forward and backward directions, generalized multi-resource constraints (work centers, equipment, tooling, certified operators), sequence-dependent setup/changeover matrices, toggleable material constraints (with or without MRP), pinned WIP, an independent schedule feasibility verifier, and `wamn_sched` PostgreSQL persistence. UI and WAMN Wasm/workflow integration are out of scope for this headless phase.

## 1. Core Architectural Contract (3-Stage Decoupled Pipeline)

Like `mrp-core`, the scheduling engine is a **100% pure, stateless, deterministic, timezone-free native Rust crate (`sched-core`)** with zero PostgreSQL, `chrono`, `chrono-tz`, network, clock, or async dependencies (`rust_decimal`, `serde`, `thiserror` only):

```
[1. EXTRACT — PG / TZ EXPANSION]      [2. SCHEDULE — PURE RUST]           [3. PERSIST, APPLY & DISPATCH]
wamn-sched (PostgreSQL)               sched-core (zero DB / zero TZ)      wamn-sched (PostgreSQL)
REPEATABLE READ READ ONLY tx     ──►  schedule(&SchedulingSnapshot)  ──►  READ COMMITTED tx
Expand local shifts/DST/cutoffs       -> Result<SchedulingResult,         Write immutable sched_* rows;
into UTC [start_s, end_s) intervals      SchedError>                      explicit apply_schedule (WO dates)
(From MRP run + WOs, or standalone)   verify_schedule(&snap, &res)        & dispatch_schedule (assignments)

```

### Strict Separation from `mrp-core`

* **No BOM Netting Inside `sched-core`:** Inventory netting, lot sizing, and supply pegging stay strictly in `mrp-core`.

* **No Cross-Engine Control Lock:** `wamn-sched` coordinates its own authoritative runs via `sched_planning_control` and locks operational rows in canonical UUID order (`sched_planning_control` $\to$ `work_order` $\to$ `work_order_operation` $\to$ `production_assignment`). It never locks `mrp_planning_control` (full cross-command lock alignment across all WAMN writers remains a platform integration prerequisite matching `docs/wamn-adaptation.md`).

* **Single Planning Timezone:** `wamn-sched` always reads `mrp_planning_control.planning_timezone` and snapshots `planning_timezone` onto each `sched_run` for provenance.

* **Standalone or MRP-Fed:** `sched-core` schedules any normalized `SchedOrder`—whether originating from a firm `work_order`, an advisory `mrp_commitment`, an advisory `mrp_planned_order`, or a standalone `what_if` order with no prior MRP run.

* **Deterministic Business-Result Equivalence:** Given equivalent normalized inputs (regardless of input row ordering or database UUIDs), `sched-core` produces identical start/end timestamps, resource assignments, changeover durations, load profiles, and exceptions in defined UUID-independent canonical sort orders.

### What a Scheduling Run Promises

1. **Feasibility (Tier 2 / Finite):** Every non-pinned scheduled operation satisfies all precedence edges, shift calendars (including planned overtime exceptions), resource capacities, capability/certification validity windows, and (when enabled) material constraints; pinned operations are always preserved and any violated constraint is explicitly reported—verified independently by `verify_schedule`.

2. **Load Visibility (Tier 1 / Infinite CRP):** Projects required setup and run hours onto resource and pool shift calendars without shifting for contention, reporting load and capacity for each target and bucket with positive load, from which utilization can be calculated, and non-capacity lateness/root causes.

3. **Explainability:** Every late, conflicted, or unscheduled operation reports its concrete blocking root cause (`overdue_start`, `insufficient_lead_time`, `material_delayed`, `material_unavailable`, `predecessor_delayed`, `predecessor_unscheduled`, `capacity_constrained`, `pinned_overlap`, `pinned_precedence_violation`, `pinned_material_violation`, `pinned_capability_violation`, `pinned_late`, `no_qualified_resource`, `unschedulable_window`, `capacity_overload`, `late_finish`).

## 2. Locked Policy Decisions

1. **Both Tier 1 & Tier 2 in One Engine (`CapacityMode::Infinite | Finite`):** Share the exact same snapshot validation, pre-expanded UTC intervals, duration math, precedence graph, and output types; only the placement pass differs. Infinite runs (`CapacityMode::Infinite`) are strictly advisory (`simulation = true`) and cannot be published as authoritative or applied to operational work orders.

2. **Operation Metadata via `wamn_sched` Extension Tables:** Scheduling-only operation attributes (`setup_family_id`, `fixed_run_seconds`, `setup_interruptible`, `run_interruptible`, `queue_seconds`, `move_seconds`, `wait_seconds`, `pinned`) and multi-resource requirements live in `wamn_sched`-owned extension tables (`sched_bom_operation_*`, `sched_work_order_operation_*`), leaving `wamn_schema_v0_101` untouched.

   * **Whole-Row Policy Fallback:** A `sched_work_order_operation_policy` row replaces `sched_bom_operation_policy` whole (no column-by-column merging); if absent, fall back to `sched_bom_operation_policy` (via `bom_operation_id`), then defaults (`setup_interruptible = false`, `run_interruptible = true`, `queue/move/wait = 0`, `pinned = false`).

   * **Whole-Set Requirement Fallback:** If any row exists in `sched_work_order_operation_resource_req` for an operation, that set replaces the entire BOM requirement set; otherwise fall back to `sched_bom_operation_resource_req` (if present); otherwise synthesize one 1-unit requirement with `SetupAndRun`, `SameInstance`, `is_primary = true`. Its selector is the `Pool` of the work center (no required capabilities) when the work center has a group (`sched_resource_group.work_center_id`), else `Specific(resource_for(op.work_center_id))`.

3. **Two-Step Write-Back (`apply_schedule`** $\to$ **`dispatch_schedule`):**

   * **`apply_schedule(sched_run_id, strict: bool)`:** Locks `sched_planning_control` and affected `work_order` / `work_order_operation` rows in canonical UUID order; verifies the run is the authoritative finite run (`status = 'published'`, `capacity_mode = 'finite'`); compares target work orders against `sched_run_work_order_input` baselines. By default (`strict = false`), drifted work orders and work orders with any unscheduled operation are **skipped and reported** in `ApplySummary`; when `strict = true`, any drifted work order rejects the entire apply. Writes `planned_start_at` / `planned_end_at` back to eligible firm `work_order` and `work_order_operation` rows, sets `sched_planning_control.applied_run_id`, and supersedes only the prior `applied_run_id` (a mere `publish` never supersedes `applied_run_id`). `mrp_planned_order` and `mrp_commitment` schedules are **advisory only**.

   * **`dispatch_schedule(sched_run_id, scope)`:** Operates strictly against `sched_planning_control.applied_run_id`. Idempotent via `sched_dispatch_record (UNIQUE (sched_run_id, work_order_operation_id))`. `production_assignment_operation` stores the operation envelope (`planned_start_at`, `planned_end_at`, primary work center, `_employee`, `_equipment`), while per-shift segments and non-equipment resources remain authoritative in `sched_resource_booking`.

4. **Material Constraint Toggle (`MaterialConstraintMode::Off | On`):**

   * **`Off`:** Material readiness is ignored (pure capacity/precedence scheduling).

   * **`On`:** A non-pinned operation cannot start before its `external_material_ready_s` timestamp and any upstream inter-order precedence edges. If required material is uncovered or has an unknown arrival (`MaterialStatus::UnknownBlocked`), the non-pinned operation is held unscheduled (`MaterialUnavailable`, or `PredecessorUnscheduled` if a direct predecessor is `Unscheduled`), and non-pinned successors are held unscheduled (`PredecessorUnscheduled`) until a pinned operation is reached.

   * **No Double-Counting with MRP:** When fed by `wamn-mrp`, the extractor computes `external_material_ready_s` strictly from **non-scheduled pegs** (`inventory`, `purchase_order_line*`, `transfer_*`, or out-of-scope orders) using peg-level `effective_avail_date` mapped to `sched_site_policy.receiving_cutoff_time` in the planning timezone. Pegs whose supply **is** a scheduled `SchedOrder` in the snapshot are omitted from `external_material_ready_s` and enforced solely as dynamic inter-order precedence edges.

   * **Running Work Has Its Material:** The extractor gives an `InProgress` operation `MaterialStatus::NotRequired`, because its material is already issued.

5. **Pins Always Win, Freeze Window & Overdue Unstarted Operations:**

   * **Pins Always Win:** Any pinned operation (`InProgress` or `FrozenSchedule`) is **always** placed at its pinned schedule and never turned `Unscheduled`—even if an overdue predecessor shifts past it, a predecessor is `Unscheduled`, a required capability/cert has lapsed, or its `MaterialStatus` is `UnknownBlocked` / `ReadyAt(t) > pinned.start_s`. Violated constraints emit `PinnedPrecedenceViolation`, `PinnedMaterialViolation`, `PinnedCapabilityViolation`, or `PinnedOverlap`. Unscheduled propagation **stops at pinned operations** (successors after a pinned operation remain schedulable).

   * **Non-Interruptible `InProgress` Work:** If an `InProgress` pin has `run_interruptible = false` (or `setup_interruptible = false` while `setup_complete = false`), book the remaining duration of that phase contiguously on wall-clock time from `0` (a run that follows setup starts at the end of setup), exempting it from shift-calendar containment in Check 1b.

   * **A Pin Must Finish Inside the Horizon:** If the remaining work of an `InProgress` pin does not fit by `horizon_end_s`, or a `FrozenSchedule` ends after `horizon_end_s`, `schedule()` returns `SchedError::is_invalid_snapshot`. The message names the order and the operation by `durable_key` and gives the missing seconds. The engine never shortens the work. Example: an interruptible `InProgress` pin has 11 seconds of work left. With calendar `[0, 10)` and horizon 10, it is rejected with 1 second missing. With calendar `[0, 11)` and horizon 11, it is `Pinned` and ends at 11. The horizon is an input of the run. The extractor does not extend it, and such a run fails with this message.

   * **Auto-Freeze Provenance:** Auto-freeze applies **only** to unstarted operations whose `work_order_operation.(planned_start_at, planned_end_at)` match `sched_planning_control.applied_run_id`'s `sched_operation_schedule` row (so skipped drifted work orders are never auto-frozen; carrying exact `PinnedBooking`s from `sched_resource_booking`) and whose start lies inside `as_of_at <= planned_start_at < as_of_at + freeze_window_seconds` (with `planned_end_at > as_of_at`). Unverified day-level MRP conversion dates are never auto-frozen.

   * **Unstarted Overdue Operations:** Any unstarted overdue operation (`pin.is_none()` and `prior_planned_start_s < 0`) remains **unpinned**, schedules at `>= 0`, and emits `OverdueStart`.

   * **Explicit User `FrozenSchedule`:** May straddle `as_of_at` (`start_s < 0 < end_s`), but any `FrozenSchedule` with `end_s <= 0`, empty `bookings`, or `start_s`/`end_s` disagreeing with `min(bookings.start_s)` / `max(bookings.end_s)` is rejected at snapshot validation.

6. **Shift-Spanning Interruptibility & Planned Overtime:**

   * `setup_interruptible: bool` (per operation, default `false`) and `run_interruptible: bool` (per operation, default `true`).

   * **Calendar-Gap-Only Splitting:** Interruptible phases pause across shift breaks and calendar downtime only—**never** around another operation's booking on the same resource. This preserves one unbroken occupancy sequence per resource for sequence-dependent changeovers and Backward Pass 2.

   * Planned overtime is modeled explicitly via `shift_calendar_exception (available = true)`. Exception precedence during expansion: **`downtime (available = false) > overtime (available = true) > base shift`**.

7. **Unsupported-Feature Rejection (Per Milestone):** `sched-core` locks its generalized snapshot/result types in Milestone 1 and explicitly rejects snapshots requesting features not yet implemented in the current milestone via `SchedError::is_unsupported_feature()` (see Milestone Support Matrix in §6).

8. **One Operation per Resource:** Every resource runs one operation at a time. Capacity above one is modelled as several resources in a `ResourceGroup`.

9. **Priority Direction:** A lower `SchedOrder.priority` number is more urgent, as in `mrp-core`.

## 3. Core Domain Model, Time Representation & Locked Rust Types

### 3.1 Exact Integer-Second Time Model & Pre-Expanded UTC Inputs

* **`SchedTime(i64)`:** Exact integer seconds offset from `as_of_at` (`SchedTime(0) == as_of_at`).

* **Timezone-Free `sched-core` (DST Handled in `wamn-sched` / PostgreSQL):**

  * `shift_calendar_window` supports both factory conventions via mutually exclusive columns:

    * **Wall-clock (default, 7h/9h on DST nights):** `start_time` + `end_time` (where `end_time <= start_time` means `end_time` falls on `local_date + 1 day`).

    * **Fixed elapsed duration (8h/8h on DST nights):** `start_time` + `duration_minutes` (`1..=1440`).

  * `wamn-sched` expands `shift_calendar_window` + `shift_calendar_exception` (applying `downtime > overtime > base shift`) in `mrp_planning_control.planning_timezone` via PostgreSQL `AT TIME ZONE` into sorted, coalesced, non-overlapping UTC availability intervals `[start_s, end_s)` over `[0, horizon_end_s]`, plus pre-expanded `SiteDayTable` entries and local-day/week `LoadBucketDef` UTC intervals.

* **Self-Contained `apply_lag` & `invert_lag`:**

  * `EdgeLag::WallSeconds(u64)`:

    * Forward: `pred_end_s + lag_s` (if `> horizon_end_s`, yields `None` $\to$ `UnschedulableWindow`).

    * Inverse: `Some(succ_start_s - lag_s)` if `succ_start_s - lag_s >= 0`, else `None`. The result is the largest feasible predecessor end only when `succ_start_s <= horizon_end_s`. Example: with horizon 10 and lag 5, `succ_start_s = 11` gives 6, but the forward lag of 6 is past the horizon.

  * `EdgeLag::WorkingDays { site_day_table_id, days }` over sorted, non-overlapping half-open `SiteWorkingDay { day_start_s, day_end_s, cutoff_s }` entries. Each `SiteWorkingDay` satisfies `day_start_s <= cutoff_s <= day_end_s`.

    * **Forward `apply_working_days_lag(pred_end_s, days) -> Option<SchedTime>`:**

      * `days == 0`: find the first index `idx` with `day_end_s > pred_end_s` (first working day on or after `pred_end_s`); return `Some(max(pred_end_s, table[idx].cutoff_s))`.

      * `days >= 1`: find the first index `idx` with `day_start_s > pred_end_s` (first working day strictly after `pred_end_s`), then `target = idx + (days - 1)`; return `Some(max(pred_end_s, table[target].cutoff_s))`. (From Saturday overtime with `days = 1`, `idx` is Monday and `target` is Monday, matching `mrp-core`.)

      * If `idx` or `target` exceeds `table.len()`, return `None` (marking the successor operation `Unscheduled(UnschedulableWindow)` rather than failing the whole run).

    * **Inverse `invert_working_days_lag(succ_start_s, days) -> Option<SchedTime>`** (used by backward CRP and `latest_finish_s`):

      * Find the largest index `k_max` with `table[k_max].cutoff_s <= succ_start_s` (if none, return `None`).

      * `days == 0`: let `t = min(succ_start_s, table[k_max].day_end_s - 1)`; return `Some(t)` if `t >= 0`, else `None`.

      * `days >= 1`: let `k_next = k_max.checked_sub(days - 1)?`; let `t = min(succ_start_s, table[k_next].day_start_s - 1)`; return `Some(t)` if `t >= 0`, else `None`.

    * **Handling `None` from `invert_lag`:** When `invert_lag` returns `None` (meaning no finish time `t >= 0` can satisfy the successor), clamp that edge's target to `SchedTime(0)`. Thus `latest_finish_s` becomes the earlier of `order.due_s` and `SchedTime(0)` (and `latest_start_s = SchedTime(0)`), any scheduled operation with `end_s > latest_finish_s` has `tardiness_seconds = end_s - latest_finish_s`, and backward placement falls back to the Pass 1 forward window.

* **`earliest_allowed_start(op)`:**
  

  $$
  \max\!\Big(0,\; \text{order.earliest\_start\_s},\; \text{op.external\_material\_ready\_s},\; \max_{p \in \text{preds}(op)} \text{apply\_lag}(p.\text{end\_s},\; \text{edge.lag})\Big)
  $$

### 3.2 Durations, `InProgress` Remaining Work & `SetupFrom` Lookup

* `base_setup_seconds` defaults to `0`.

* Operation run duration is `RunDuration::FixedSeconds(u64)` or `RunDuration::RatePerHour(Decimal)` (`> 0` whenever `remaining_qty > 0`).

* Single-round checked ceiling run duration using the `efficiency_factor` of the operation's mandatory primary resource. For a `Pool` primary, this is the member that holds the operation (§4.3 step 2, §4.4 step 4). The baseline uses the `efficiency_factor` of each candidate member (§4.3 step 3). For an unscheduled pool operation, it is the first member by `durable_key`, or efficiency `1` when the group has no member:
  

  $$
  \text{run\_seconds} = \left\lceil \frac{\text{remaining\_qty} \times 3600}{\text{run\_rate\_per\_hour} \times \text{efficiency\_factor}} \right\rceil
  $$

* **Digit Limits:** `RatePerHour` has at most 6 decimal places and `efficiency_factor` has at most 4. Trailing zeros do not count. The limit on the rate also applies when `remaining_qty` is 0. Validation rejects more digits with `SchedError::is_invalid_duration`. An `is_invalid_duration` from a run duration names the order and the operation by `durable_key`. One from an efficiency factor names the resource by `durable_key`.

* **`InProgress` Remaining Work Formula (shared by scheduler and Check 6):**

  * `wamn-sched` pre-computes `elapsed_setup_seconds` and `elapsed_run_seconds` over `[actual_started_at_s, as_of_at_s)` so `sched-core` needs no calendar data before `0`:

    * `rem_setup = if setup_complete { 0 } else { base_setup_seconds.saturating_sub(elapsed_setup_seconds) }`.

    * `rem_run`: for `FixedSeconds(total_s)` $\to$ `total_s.saturating_sub(elapsed_run_seconds)`; for `RatePerHour(rate)` $\to$ single-round ceiling over `remaining_qty` (already `max(0, qty - completed_qty)` from the snapshot; full `qty` when `completed_qty == 0`). The efficiency is the `efficiency_factor` of the assigned resource.

  * An `InProgress` row reports `setup_seconds = rem_setup` and `run_seconds = rem_run`. A `FrozenSchedule` row reports the sums of the seconds of its `Setup` bookings and of its `Run` bookings, with the part before `0`.

* **Flattened Per-Resource `SetupMatrix` & `SetupFrom` Lookup Order:**

  * `SetupFrom` is `Family(ExtKey)` | `ColdStart` | `Any`.

  * Resolution for `(prev_family: Option<&ExtKey>, curr_family: &ExtKey)`:

    1. `prev == Some(curr)` $\to$ exact `(Family(curr), curr)` row if present, else **`0`**.

    2. `prev == Some(p)` (`p != curr`) $\to$ `(Family(p), curr)` $\to$ `(Any, curr)` $\to$ `op.base_setup_seconds`.

    3. `prev == None` $\to$ `(ColdStart, curr)` $\to$ `(Any, curr)` $\to$ `op.base_setup_seconds`.

### 3.3 Locked Rust Types (`crates/sched-core`)

```rust
use std::collections::BTreeMap;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ExtKey(pub String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SchedTime(pub i64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TimeInterval {
    pub start_s: SchedTime,
    pub end_s: SchedTime, // strictly > start_s
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum OrderRef {
    WorkOrder(ExtKey),
    Commitment(ExtKey),
    PlannedOrder(ExtKey),
    WhatIf(ExtKey),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct OpKey {
    pub order_ref: OrderRef,
    pub op_id: ExtKey,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum CapacityMode { Infinite, Finite }

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Direction { Forward, Backward }

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum MaterialConstraintMode { Off, On }

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum DispatchPolicy {
    Edd,
    PriorityEdd,
    CriticalRatio,
    SetupAwareEdd { lookahead_seconds: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleConfig {
    pub capacity_mode: CapacityMode,
    pub direction: Direction,
    pub material_mode: MaterialConstraintMode,
    pub dispatch_policy: DispatchPolicy,
    pub horizon_end_s: SchedTime, // strictly > 0
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ResourceType {
    WorkCenter,
    Equipment,
    Operator,
    Tooling,
    Other(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum RequirementPhase { SetupOnly, RunOnly, SetupAndRun }

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum BookingPhase { Setup, Run }

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Continuity { SameInstance, AnyQualifiedPerSegment }

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum SetupFrom {
    Family(ExtKey),
    ColdStart,
    Any,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum LoadTarget {
    Resource(ExtKey),
    Pool {
        group_id: ExtKey,
        required_capabilities: Vec<ExtKey>, // sorted, deduplicated
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreExpandedCalendar {
    pub calendar_id: ExtKey,
    pub intervals: Vec<TimeInterval>, // sorted, non-overlapping, end_s > start_s, within [0, horizon_end_s]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteWorkingDay {
    pub day_start_s: SchedTime,
    pub day_end_s: SchedTime,
    pub cutoff_s: SchedTime,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteDayTable {
    pub id: ExtKey,
    pub working_days: Vec<SiteWorkingDay>, // sorted by day_start_s, non-overlapping
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadBucketDef {
    pub bucket_id: ExtKey, // unique
    pub start_s: SchedTime, // (start_s, end_s) unique across load_buckets
    pub end_s: SchedTime, // strictly > start_s
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capability {
    pub id: ExtKey,
    pub durable_key: String, // unique business code
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resource {
    pub id: ExtKey,
    pub durable_key: String, // unique business key (e.g., site/code)
    pub resource_type: ResourceType,
    pub site_location_id: ExtKey,
    pub calendar_id: ExtKey,
    pub efficiency_factor: Decimal, // > 0
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceGroup {
    pub id: ExtKey,
    pub durable_key: String, // unique business key (e.g., site/code)
    pub site_location_id: ExtKey,
    pub member_resource_ids: Vec<ExtKey>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceCapabilityWindow {
    pub id: ExtKey,
    pub resource_id: ExtKey,
    pub capability_id: ExtKey,
    pub effective_from_s: Option<SchedTime>,
    pub expires_at_s: Option<SchedTime>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupMatrixEntry {
    pub resource_id: ExtKey,
    pub from: SetupFrom,
    pub to_family_id: ExtKey,
    pub setup_seconds: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResourceSelector {
    Specific(ExtKey),
    Pool {
        group_id: ExtKey,
        required_capabilities: Vec<ExtKey>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceRequirement {
    pub line_number: i32,
    pub selector: ResourceSelector,
    pub quantity: u32, // >= 1; must be 1 when is_primary
    pub phase: RequirementPhase,
    pub continuity: Continuity,
    pub is_primary: bool, // exactly one per operation
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunDuration {
    FixedSeconds(u64),
    RatePerHour(Decimal),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MaterialStatus {
    NotRequired,
    ReadyAt(SchedTime),
    UnknownBlocked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedBooking {
    pub req_line_number: i32,
    pub resource_id: ExtKey,
    pub phase: BookingPhase,
    pub quantity: u32,
    pub start_s: SchedTime,
    pub end_s: SchedTime,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedAssignment {
    pub req_line_number: i32,
    pub resource_id: ExtKey,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PinnedState {
    InProgress {
        actual_started_at_s: SchedTime,
        setup_complete: bool,
        elapsed_setup_seconds: u64,
        elapsed_run_seconds: u64,
        assignments: Vec<PinnedAssignment>,
    },
    FrozenSchedule {
        start_s: SchedTime,
        end_s: SchedTime, // must be > 0, == max(bookings.end_s)
        bookings: Vec<PinnedBooking>, // non-empty; start_s == min(bookings.start_s)
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedOperation {
    pub op_id: ExtKey,
    pub durable_key: String,
    pub line_number: i32,
    pub remaining_qty: Decimal,
    pub run_duration: RunDuration,
    pub base_setup_seconds: u64,
    pub setup_family_id: Option<ExtKey>,
    pub queue_seconds: u64,
    pub move_seconds: u64,
    pub wait_seconds: u64,
    pub setup_interruptible: bool,
    pub run_interruptible: bool,
    pub prior_planned_start_s: Option<SchedTime>,
    pub material_status: MaterialStatus,
    pub requirements: Vec<ResourceRequirement>,
    pub pin: Option<PinnedState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedOrder {
    pub order_ref: OrderRef,
    pub durable_key: String,
    pub site_location_id: ExtKey,
    pub item_id: ExtKey,
    pub quantity: Decimal,
    pub priority: i32,
    pub earliest_start_s: Option<SchedTime>,
    pub due_s: SchedTime,
    pub operations: Vec<SchedOperation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EdgeLag {
    WallSeconds(u64),
    WorkingDays { site_day_table_id: ExtKey, days: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrecedenceEdge {
    pub predecessor: OpKey,
    pub successor: OpKey,
    pub lag: EdgeLag,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulingSnapshot {
    pub config: ScheduleConfig,
    pub calendars: Vec<PreExpandedCalendar>,
    pub site_day_tables: Vec<SiteDayTable>,
    pub load_buckets: Vec<LoadBucketDef>,
    pub capabilities: Vec<Capability>,
    pub resources: Vec<Resource>,
    pub resource_groups: Vec<ResourceGroup>,
    pub capability_windows: Vec<ResourceCapabilityWindow>,
    pub setup_matrix: Vec<SetupMatrixEntry>,
    pub initial_setup_families: BTreeMap<ExtKey, ExtKey>,
    pub orders: Vec<SchedOrder>,
    pub precedence_edges: Vec<PrecedenceEdge>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum OperationScheduleStatus { Scheduled, Pinned, Unscheduled }

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ExceptionType {
    OverdueStart,
    InsufficientLeadTime,
    MaterialDelayed,
    MaterialUnavailable,
    PredecessorDelayed,
    PredecessorUnscheduled,
    CapacityConstrained,
    PinnedOverlap,
    PinnedPrecedenceViolation,
    PinnedMaterialViolation,
    PinnedCapabilityViolation,
    PinnedLate,
    NoQualifiedResource,
    UnschedulableWindow,
    CapacityOverload,
    LateFinish,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledOperation {
    pub op_key: OpKey,
    pub scheduled_start_s: Option<SchedTime>,
    pub scheduled_end_s: Option<SchedTime>,
    pub setup_seconds: u64,
    pub run_seconds: u64,
    pub tardiness_seconds: u64, // max(0, scheduled_end_s - latest_finish_s)
    pub status: OperationScheduleStatus,
    pub blocking_reason: Option<ExceptionType>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceBooking {
    pub op_key: OpKey,
    pub req_line_number: i32,
    pub target: LoadTarget,
    pub phase: BookingPhase,
    pub quantity: u32,
    pub start_s: SchedTime,
    pub end_s: SchedTime,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceLoadBucket {
    pub target: LoadTarget,
    pub bucket_id: ExtKey,
    pub bucket_start_s: SchedTime,
    pub bucket_end_s: SchedTime,
    pub capacity_seconds: u64,
    pub load_seconds: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedException {
    pub exception_type: ExceptionType,
    pub order_ref: Option<OrderRef>,
    pub op_key: Option<OpKey>,
    pub target: Option<LoadTarget>,
    pub timestamp_s: Option<SchedTime>,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulingResult {
    pub operations: Vec<ScheduledOperation>,
    pub bookings: Vec<ResourceBooking>,
    pub load_buckets: Vec<ResourceLoadBucket>,
    pub exceptions: Vec<SchedException>,
}
```

Fields that each `ExceptionType` fills in `SchedException` (`reason` is always a fixed English sentence for its type, with numbers and `durable_key` values only, never an `ExtKey` value):

| `ExceptionType` | `order_ref` | `op_key` | `target` | `timestamp_s` |
| ----- | ----- | ----- | ----- | ----- |
| `OverdueStart` | order | operation | `None` | `prior_planned_start_s` |
| `InsufficientLeadTime`, `MaterialDelayed`, `PredecessorDelayed` | order | operation | `None` | `scheduled_end_s` |
| `MaterialUnavailable`, `PredecessorUnscheduled`, `UnschedulableWindow` | order | operation | `None` | `None` |
| `NoQualifiedResource` | order | operation | `Pool` target of the primary requirement | `None` |
| `LateFinish` | order | final operation of the order | `None` | `scheduled_end_s` |
| `CapacityOverload` | `None` | `None` | target of the load row | `bucket_start_s` |
| `CapacityConstrained` | order | operation | `None` | `scheduled_end_s` |
| `PinnedOverlap` | order | pinned operation | `Resource` target on which the bookings overlap | start of the first overlap at or after `0` |
| `PinnedPrecedenceViolation` | order | pinned operation | `None` | `scheduled_start_s` |
| `PinnedMaterialViolation` | order | pinned operation | `None` | `scheduled_start_s` |
| `PinnedLate` | order | pinned operation | `None` | `scheduled_end_s` |
| `PinnedCapabilityViolation` | Milestone 5 defines this | | | |

### 3.4 UUID-Independent Canonical Result Sort Orders

Define three deterministic sort projections strictly over `durable_key`s (never raw `ExtKey` UUIDs):

* `order_sort_key(order_ref)` = `order.durable_key`

* `op_sort_key(op_key)` = `(order.durable_key, op.line_number, op.durable_key)`

* `target_sort_key(target)`:

  * `LoadTarget::Resource(id)` $\to$ `(0u8, resource[id].durable_key, vec![])`

  * `LoadTarget::Pool { group_id, required_capabilities }` $\to$ `(1u8, group[group_id].durable_key, sorted_cap_durable_keys)`

Canonical output ordering:

* **`operations`:** `op_sort_key(op.op_key)`

* **`bookings`:** `(op_sort_key(b.op_key), b.start_s, b.end_s, b.req_line_number, target_sort_key(b.target), b.phase)`

* **`load_buckets`:** `(target_sort_key(l.target), l.bucket_start_s, l.bucket_end_s)`

* **`exceptions`:** `(e.exception_type, e.op_key.map(op_sort_key), e.order_ref.map(order_sort_key), e.target.as_ref().map(target_sort_key), e.timestamp_s, e.reason)`

## 4. Scheduling Algorithms & Independent Verifier (`sched-core`)

### 4.1 Validation & Precedence DAG

1. Validate pre-expanded intervals (sorted, non-overlapping, `end_s > start_s`, within `[0, horizon_end_s]`), `day_start_s <= cutoff_s <= day_end_s` for every `SiteWorkingDay`, unique `load_buckets` `(start_s, end_s)` and `bucket_id`, `efficiency_factor > 0`, `RunDuration` positivity, **exactly one `is_primary = true` (`quantity == 1`) requirement per operation**, unique `req.line_number` per operation, `FrozenSchedule` (`!bookings.is_empty()`, `end_s > 0`, `start_s == min(bookings.start_s)`, `end_s == max(bookings.end_s)`), valid `PinnedAssignment`/`PinnedBooking` requirement references, keys unique per type, and milestone support checks (`SchedError::is_unsupported_feature`).

   * **Keys per type (`SchedError::is_duplicate_key`):** `order_ref` and `durable_key` are unique among orders. `op_id`, `durable_key` and `line_number` are unique inside their order. For resources, groups and capabilities, `id` and `durable_key` are unique inside their own collection. Two types can use the same key, and so can operations of two orders.

   * A `ResourceGroup` that lists one member twice is rejected (`SchedError::is_duplicate_key`).

   * **Checks on a pin:** A pinned booking or assignment names the requirement line of the primary and a known resource, else `SchedError::is_missing_reference`. The pinned resource is the `Specific` resource or a member of the `Pool`, else `SchedError::is_invalid_snapshot`. An `InProgress` pin has exactly one assignment and `actual_started_at_s <= 0`. The bookings of a `FrozenSchedule` have `quantity == 1`, use one resource, have `end_s > start_s`, and do not overlap each other. A fault in these points is `SchedError::is_invalid_snapshot`.

   * **Horizon of a pin:** A pin that does not finish by `horizon_end_s` is `SchedError::is_invalid_snapshot` (§2 decision 5). This check needs the remaining work, so it runs after all other checks, in canonical order of the operations.

   * **Checks in Finite mode:** `Direction::Backward`, `DispatchPolicy::SetupAwareEdd` and a `setup_matrix` with rows are `SchedError::is_unsupported_feature`. Infinite mode ignores the policy and the matrix.

   * **Order of the checks:** capacity mode, horizon, keys, time ranges, resources and groups, `line_number` of operations, operations in canonical order, references of explicit edges, routing lag arithmetic, cycles, then the horizon of the pins. Inside one operation: run duration, requirement structure, milestone support, the selector reference, then the pin. The first failed check decides the error.

2. Compile intra-order `line_number` chains (`lag = WallSeconds(pred.wait + pred.move + succ.queue)`) + inter-order `PrecedenceEdge`s into one DAG; reject cycles via Kahn's algorithm with a readable path (`SchedError::is_precedence_cycle`).

   * Duplicate `PrecedenceEdge`s are kept, each with its lag. An explicit edge between two operations of one order adds a constraint to the routing chain. An edge from an operation to itself is a cycle.

3. Detect pinned-vs-pinned overlaps (two bookings of two pinned operations overlap on one resource at any $t \ge 0$) in both capacity modes. Emit one `PinnedOverlap` for each pinned operation and each resource on which it overlaps another one.

### 4.2 Intra-Operation Placement (Setup $\to$ Run)

* Setup runs first; run starts at the earliest feasible instant `>= setup_end_s`. Run may start in a later availability interval than setup when setup ends at a shift boundary, run is non-interruptible and cannot fit in the remaining shift tail, or a `RunOnly` resource opens later.

* **Calendar-Gap-Only Splitting:** When `*_interruptible = true`, the phase pauses across shift breaks and calendar downtime only (never around another operation's booking on the same resource). Every calendar-open second in `[phase_start_s, phase_end_s)` must be covered by the operation's own bookings (zero unforced idle time).

* When `*_interruptible = false`: the phase must occupy a single contiguous segment of exact length `duration`.

* A phase of 0 seconds has no booking. An operation with zero setup and zero run has no booking and `start_s == end_s`.

* **Forward placement from `t`:** Place setup at the earliest feasible instant `>= t`. Then place run at the earliest feasible instant `>= setup_end_s` (`>= t` when setup is 0 seconds).

* **Backward placement from a target `t`:**

  1. Place run as late as possible with `run_end_s <= t`.

  2. Place setup as late as possible with `setup_end_s <= run_start_s`.

  3. If setup is longer than 0 seconds, place run again, forward from `setup_end_s`, so that run starts at the earliest feasible instant. With zero setup, run stays at the placement of step 1.

### 4.3 Tier 1 — Infinite-Capacity CRP (`CapacityMode::Infinite`)

1. Place `PinnedState` operations at their fixed schedules, in both capacity modes. Their `status` is `Pinned`:

   * **`FrozenSchedule`:** Start, end and bookings are exactly as given.

   * **`InProgress`:** `scheduled_start_s = actual_started_at_s`. Place the remaining setup from `0` and then the remaining run from the end of setup (§3.2). An interruptible phase uses the calendar of the assigned resource. A phase that cannot be interrupted uses wall-clock time. `scheduled_end_s` is the end of the last booking, or `0` if no work remains.

   * Every pinned booking has `target = LoadTarget::Resource(resource_id)`, also when the primary is a `Pool`.

   * In every baseline, a pinned operation keeps its pinned start and end. Step 2 gives the one exception.

   * Emit `PinnedPrecedenceViolation` if the pin starts before `apply_lag` of a direct predecessor, if `apply_lag` returns `None`, or if a direct predecessor is `Unscheduled`. When `MaterialConstraintMode::On`, emit `PinnedMaterialViolation` if the status is `UnknownBlocked` or `ReadyAt(t)` with `t > scheduled_start_s`. A pin gets at most one exception of each of these two types. `PinnedCapabilityViolation` arrives in Milestone 5.

2. **Pass 1 (Forward topological pass — always executed):** Compute each non-pinned operation's earliest feasible window `[ef_start_s, ef_end_s)` using `base_setup_seconds` (never setup matrices) and `earliest_allowed_start(op)`. When `MaterialConstraintMode::On`, also compute a parallel unconstrained forward finish `unconstrained_finish_s` (ignoring `external_material_ready_s` and `UnknownBlocked`) so step 5 can separate `InsufficientLeadTime` from `MaterialDelayed`. When `MaterialConstraintMode::Off` and the snapshot has no pin, `unconstrained_finish_s` equals `ef_end_s`. In this parallel pass, a pinned operation counts with the earlier of its pinned end and its `latest_finish_s` (step 3), so that a late pin does not turn the delay of its successors into `InsufficientLeadTime`:

   * Emit exactly one `OverdueStart` for each unpinned op with `prior_planned_start_s < 0`, scheduled or not.

   * If any direct predecessor is `Unscheduled`, mark the non-pinned op `Unscheduled(PredecessorUnscheduled)` (stopping at any pinned op). Else if `MaterialConstraintMode::On` and `material_status == UnknownBlocked`, mark `Unscheduled(MaterialUnavailable)`. Else if the primary is a `Pool` whose group has no member or whose member calendars are all empty, mark `Unscheduled(NoQualifiedResource)`. Else if `apply_lag` exceeds `SiteDayTable` or placement exceeds `horizon_end_s`, mark `Unscheduled(UnschedulableWindow)`. The first reason that applies in this order is the `blocking_reason`, and the operation gets exactly one exception of that type.

   * **`Specific(resource_id)` primary:** Project onto `resource_id`'s calendar using `resource.efficiency_factor`; emit `ResourceBooking` with `target = LoadTarget::Resource(resource_id)`.

   * **`Pool { group_id, required_capabilities }` primary:** Place the operation whole, setup and run, on one qualified member. Emit `ResourceBooking` with `target = LoadTarget::Pool { group_id, required_capabilities }`. The result does not name the member.

     * Place the operation on each member's own calendar, with the run seconds of that member's `efficiency_factor`. Choose the member with the earliest end, then the earliest start, then the smallest `durable_key`.

     * Step 4 uses the member that this pass chose. Step 3 uses every candidate member. The parallel pass without material constraints chooses its own member in the same way.

     * Use the order of the reasons above. If the group has no member, or every member calendar is empty, the reason is `NoQualifiedResource`. If members have open time but none can hold the operation, the reason is `UnschedulableWindow`.

3. **Backward Unconstrained Baseline (`latest_finish_s` & `latest_start_s`):** Walk reverse topological order across intra-order and inter-order edges. For each operation, compute `latest_finish_s = min(order.due_s, min_{s in scheduled_direct_succs} invert_lag(s.latest_start_s, edge.lag).unwrap_or(SchedTime(0)))` (always bounding by `order.due_s` even when scheduled successors exist), and place its duration backward from `latest_finish_s` on its primary calendar to obtain `latest_start_s` (clamped to `SchedTime(0)` if no backward placement fits at `>= 0`).

   * For a `Pool` primary, every qualified member with a calendar that is not empty is a candidate. Place the operation backward from `latest_finish_s` on each candidate, with the calendar and the run seconds of that candidate. `latest_start_s` is the latest start over all candidates. If no candidate fits, `latest_start_s` is `SchedTime(0)`.

   * A pinned operation gets `latest_finish_s` from the same formula. Its `latest_start_s` is its pinned start. A pinned successor counts in the minimum like a scheduled one.

4. **Pass 2 (`Direction::Backward` only — reverse topological pass):** Walk scheduled non-pinned operations in reverse topological order. Compute `target_end_s = min(latest_finish_s, horizon_end_s, min_{s in scheduled_direct_succs} invert_lag(s.start_s, edge.lag).unwrap_or(SchedTime(0)))`. The backward pass never unschedules an operation that the forward pass placed:

   * If `ef_end_s <= target_end_s`, place backward ending at `<= target_end_s` (§4.2). If the backward placement does not fit, starts before `ef_start_s`, or breaks the forward lag toward a scheduled direct successor, retain the Pass 1 forward window.

   * If `ef_end_s > target_end_s`, retain the Pass 1 forward window `[ef_start_s, ef_end_s)`. An operation that is already late in Pass 1 keeps its late window. The backward pass never creates or increases tardiness.

5. **Tardiness, Exceptions & Load Buckets:**

   * Set `tardiness_seconds = max(0, end_s - latest_finish_s)`.

   * The final operation of an order is the one with the highest `line_number`. When it has an end time (status `Scheduled` or `Pinned`) and `end_s > order.due_s`, emit exactly one `LateFinish` for it. For any scheduled op with `end_s > latest_finish_s`, emit: `InsufficientLeadTime` if `unconstrained_finish_s > latest_finish_s`, else `MaterialDelayed` if caused by this op's own `external_material_ready_s`, else `PredecessorDelayed`. If the parallel pass without material constraints cannot place the op, the `InsufficientLeadTime` test is false. The op's own `external_material_ready_s` is the cause if it is later than every other term of `earliest_allowed_start(op)`. Root causes use the forward-pass finish times of predecessors. `status`, `tardiness_seconds` and `blocking_reason` of an operation are the same in `Forward` and `Backward`.

   * For a pinned op with `end_s > latest_finish_s`, set `blocking_reason` to `PinnedLate` and emit one `PinnedLate`. A pinned op has no other `blocking_reason`. It never gets `OverdueStart`.

   * Aggregate booked seconds per `(LoadTarget, LoadBucketDef)` (a booking counts only from `0`, and capacity is the open seconds of the resource for `Resource` and the sum of the open seconds of the eligible members for `Pool`), emitting `ResourceLoadBucket` rows and `CapacityOverload` exceptions (with `target = Some(bucket.target)`) wherever `load_seconds > capacity_seconds`. An overload is reported when the booked seconds of one target in one bucket exceed its capacity. Overlap inside a bucket is not reported. The rows of a resource and the rows of a pool that contains it are separate totals.

### 4.4 Tier 2 — Finite-Capacity Heuristic Scheduling (`CapacityMode::Finite`)

1. **Reserve Pinned WIP & Freeze Window:** Each resource holds one booking at a time for $t \ge 0$. Place `PinnedState` operations first (§4.3 step 1). Each pinned operation occupies its resource over its window `[max(scheduled_start_s, 0), scheduled_end_s)`, also between its bookings. Only `PinnedOverlap` compares two pins by their bookings. Pinned ops are never unscheduled. Milestone 4 also updates `last_setup_family` on primary resources.

2. **Unscheduled Propagation:** The reasons and their order are those of §4.3 step 2. When `MaterialConstraintMode::On`, mark any non-pinned `UnknownBlocked` op `Unscheduled(MaterialUnavailable)`. Whenever a direct predecessor is `Unscheduled`, mark non-pinned successors `Unscheduled(PredecessorUnscheduled)`, which is the first reason in the order. This stops at a pinned operation, and the successors of a pin stay schedulable.

3. **Infinite-Capacity Forward & Backward Baselines (for Root-Cause Attribution):** These are the values of Tier 1 for the same snapshot, also for a `Pool` primary. A pinned operation keeps its pinned start and end, with the one exception of §4.3 step 2 for `unconstrained_finish_s`.

   * Forward unconstrained baseline (`unconstrained_finish_s`, no material constraint) and forward material-constrained baseline (`material_only_finish_s`).

   * Backward unconstrained baseline from `order.due_s` across both intra-order and inter-order edges using `invert_lag` (same formula as §4.3 step 3, clamping `None` to `SchedTime(0)`) to compute each operation's **`latest_finish_s`**.

4. **Forward Dispatching (`Direction::Forward`):**

   * **Ready list:** An op is ready when it has no pin, is not marked `Unscheduled`, and every direct predecessor has an end time. One list holds the ready ops of all orders. Pick one, place it, then add the successors that became ready. A ready op with zero setup and zero run is placed at once at `earliest_allowed_start(op)`, with no booking, before the next pick.

   * **Pick order by `DispatchPolicy` (the lowest key is first):**

     * `Edd`: `order.due_s`.

     * `PriorityEdd`: `order.priority`, then `order.due_s`.

     * `CriticalRatio`: `order.due_s` divided by the work left. The work left is the setup plus run seconds of this op and of all later ops of the same order. A `Pool` primary uses its first member by `durable_key` for this sum. A pinned later op counts with its remaining work, and a `FrozenSchedule` with the seconds of its bookings. The sum stops at `u64::MAX`. The ratio is computed once before the first pick. Two ratios are compared by exact `i128` cross-multiplication.

     * Equal keys of every policy are decided by `order.due_s`, then by `op_sort_key`.

     * `SetupAwareEdd { lookahead_seconds }` arrives in Milestone 4.

   * **Placement on one resource:** Find the earliest `t >= earliest_allowed_start(op)` for which the forward placement of §4.2 from `t`, on the calendar of the resource, gives a window that ends by `horizon_end_s` and overlaps no existing booking of that resource. A free gap before an existing booking is usable. A phase pauses only at a calendar gap, never around another booking. A placed op holds its resource from its start to its end, also in open time between its setup and its run. A pin holds its window in the same way. Example: a machine is open in `[0, 20)`, and a `FrozenSchedule` has setup `[0, 2)` and run `[5, 8)`. A new operation of 3 seconds runs in `[8, 11)`, not in `[2, 5)`.

   * **`Pool` primary:** Try each member whose calendar is not empty. Choose the earliest end, then the earliest start, then the smallest `durable_key`. The bookings name the member: `target = LoadTarget::Resource(member)`. `run_seconds` uses the efficiency of that member. If the group has no member, or every member calendar is empty, the reason is `NoQualifiedResource`. If no member fits, the reason is `UnschedulableWindow`.

   * **Milestone 5:** Starting at `earliest_allowed_start(op)`, intersect free intervals across primary + secondary requirements (`SetupOnly`, `RunOnly`, `SetupAndRun`, `setup_interruptible`, `run_interruptible`, calendar-gap-only splitting, `SameInstance` vs. `AnyQualifiedPerSegment`, capability windows). If `apply_lag` exceeds `SiteDayTable` or no window fits before `horizon_end_s`, mark `Unscheduled(UnschedulableWindow | NoQualifiedResource)` and propagate `PredecessorUnscheduled` to non-pinned successors.

   * **Per-Operation Tardiness & Root-Cause Attribution:** Set `tardiness_seconds = max(0, end_s - latest_finish_s)`. Emit `OverdueStart` when `pin.is_none()` and `prior_planned_start_s < 0`. For a pinned op with `end_s > latest_finish_s`, emit `PinnedLate` (§4.3 step 5). For any non-pinned op with `end_s > latest_finish_s`:

     1. `unconstrained_finish_s > latest_finish_s` $\to$ `InsufficientLeadTime`.

     2. `material_only_finish_s > latest_finish_s` $\to$ `MaterialDelayed` (if caused by this op's own `external_material_ready_s`) else `PredecessorDelayed`.

     3. Finite `end_s > latest_finish_s` while `material_only_finish_s <= latest_finish_s` $\to$ `CapacityConstrained` (if this op waited on its own busy resources past its finite `ready_s`) else `PredecessorDelayed`. The finite `ready_s` is `earliest_allowed_start(op)` in the finite schedule. The op waited if its window differs from the window that it gets from `ready_s` with no booking on any candidate. Also emit `LateFinish` on the order's final operation, pinned or not, whenever `end_s > due_s`.

   * Load rows and `CapacityOverload` use the sums of §4.3 step 5, by the target of each booking.

5. **Two-Pass Backward Finite Scheduling (`Direction::Backward`):**

   * **Pass 1 (Backward Sequence & Feasibility):** Walk reverse topological order placing each non-pinned op backward from `min(due_s, min_{s in scheduled_direct_succs} invert_lag(s.start_s, edge.lag).unwrap_or(SchedTime(0)))` using setup upper bound `max(op.base_setup_seconds, max matrix entry where to_family == op.setup_family)`. Flip chains hitting `earliest_allowed_start` forward from `earliest_allowed_start`. Record per-resource sequences $(o_1, \dots, o_k)$ for every resource.

   * **Pass 2 (Exact Setup — Phase 2a Before Phase 2b):**

     * **Phase 2a — Tardy/flipped chains (`end_s > due_s`) FIRST:** Left-shift forward in topological order over the fixed Pass 1 sequence using exact changeover durations.

     * **Phase 2b — On-time chains (`end_s <= due_s`) SECOND:** Right-shift in reverse topological order as close as possible to `min(due_s, min_succ_target, next_on_resource_start)` while maintaining `start_s >= earliest_allowed_start`.

     * **Testable Optimality Claim:** No non-pinned on-time operation can shift later without violating `due_s`, a precedence edge, the next operation on a shared resource, or resource availability (calendars, capability windows, pool capacity); no non-pinned tardy operation can shift earlier without violating `earliest_allowed_start`, a predecessor, the previous operation on a shared resource, or resource availability.

### 4.5 Independent Schedule Verifier (`verify_schedule`)

`verify_schedule(&SchedulingSnapshot, &SchedulingResult) -> Result<(), SchedError>` checks emitted bookings directly against raw snapshot intervals and raw `SetupMatrix` rows:

| Check | `CapacityMode::Infinite` (Tier 1) | `CapacityMode::Finite` (Tier 2) | 
| ----- | ----- | ----- | 
| **1a. Sweep-Line Concurrency** | Skipped (overload allowed; verify `ResourceLoadBucket` sums & `CapacityOverload` iff `load > cap`). | Required for every `Resource` at $t \ge 0$: wherever two bookings of two operations overlap on one resource, assert that both are pinned and that each has `PinnedOverlap` for that resource. No booking of another operation lies inside `[scheduled_start_s, scheduled_end_s)` of a scheduled non-pinned operation on its resource. No booking of a non-pinned operation lies inside `[max(scheduled_start_s, 0), scheduled_end_s)` of a pinned operation on its resource. Each case is `is_concurrency_violation`. | 
| **1b. Calendar & No-Idle** | Non-pinned `Specific` segments inside resource calendar, non-pinned `Pool` operations whole on one qualified member, future `[max(start, 0), end)` of interruptible `InProgress` pins inside calendar; every calendar-open second in `[phase_start_s, phase_end_s)` is covered by the operation's own bookings (zero unforced idle time, calendar-gap-only splitting); single contiguous segment for non-interruptible phases; run starts at the earliest feasible instant after setup (§4.2). A scheduled pool operation passes if one member satisfies three conditions together. Every booking lies in that member's calendar. The placement checks of §4.2 hold on that calendar. `run_seconds` equals the formula with that member's efficiency. Exempts `FrozenSchedule`, `< 0` prefixes, and non-interruptible `InProgress` wall-clock remainders. | Same as Infinite, but all Tier 2 bookings are `LoadTarget::Resource`. Every booking of a pool operation names one resource, and that resource is a member of the pool. The three conditions hold for that member. | 
| **2. Capability & Continuity** | Non-pinned `Specific` / `Pool` segments covered by active `ResourceCapabilityWindow`s (`SameInstance` uses one `resource_id`). Pinned ops violating a capability window must emit `PinnedCapabilityViolation`. | Same as Infinite. | 
| **3. Unified Precedence** | Non-pinned successors satisfy `succ.start_s >= apply_lag(pred.end_s, edge.lag)` and have no `Unscheduled` direct predecessor (else `Unscheduled(PredecessorUnscheduled)`). Non-pinned scheduled operations satisfy `start_s >= max(0, order.earliest_start_s)`. Violated pins emit `PinnedPrecedenceViolation`. | Same as Infinite. | 
| **4. Material Constraint** | Required when `MaterialConstraintMode::On`: non-pinned ops satisfy `start_s >= external_material_ready_s` and non-pinned `UnknownBlocked` ops are `Unscheduled(MaterialUnavailable)`, or `Unscheduled(PredecessorUnscheduled)` if a direct predecessor is `Unscheduled`. With `Off`, no op is `Unscheduled(MaterialUnavailable)`. Violated pins emit `PinnedMaterialViolation`. | Same as Infinite. | 
| **5. Setup & Duration** | Non-pinned ops: `setup_seconds == op.base_setup_seconds` (no matrix lookup); `run_seconds` equals single-round ceiling formula. An unscheduled operation reports both values too (§3.2 gives the efficiency of an unscheduled pool operation). (`FrozenSchedule` & `InProgress` exempt from `base_setup_seconds` check.) | Before Milestone 4, same as Infinite. From Milestone 4, non-pinned ops & `InProgress(setup_complete = false)`: matrix-exact `setup_seconds` on primary resources; `run_seconds` equals single-round ceiling formula. (`FrozenSchedule` & `InProgress(setup_complete = true)` exempt while still updating trailing `setup_family`.) | 
| **6. Pinned Integrity** | Every pinned op is `status == Pinned`; `FrozenSchedule` matches exact `(start_s, end_s, bookings)`; `InProgress` matches `(actual_started_at_s, assignments)`, `setup_seconds == 0` if `setup_complete`, and future duration matches the §3.2 remaining-work formula using `elapsed_setup_seconds` / `elapsed_run_seconds`. Each difference is `is_pin_violation`. A pin that does not finish inside the horizon is `is_invalid_snapshot`. | Same as Infinite. | 
| **7. Lateness Reports** | `LateFinish`: exactly one for the final operation of an order (highest `line_number`) when it has an end time (status `Scheduled` or `Pinned`) and `scheduled_end_s > order.due_s`, none otherwise. `OverdueStart`: exactly one for each operation without a pin whose `prior_planned_start_s < 0`, scheduled or not, none otherwise. For a scheduled operation, `tardiness_seconds > 0`, a `blocking_reason` of `InsufficientLeadTime`, `MaterialDelayed` or `PredecessorDelayed`, and exactly one exception of that type occur together or not at all. A scheduled operation has no other `blocking_reason`. For a pinned operation, `tardiness_seconds > 0`, the `blocking_reason` `PinnedLate` and exactly one `PinnedLate` occur together or not at all. A pinned operation has no other `blocking_reason`. If a scheduled or pinned operation ends after `order.due_s`, its `tardiness_seconds` is at least `scheduled_end_s - order.due_s`, because `latest_finish_s` is never later than `order.due_s`. The verifier does not recompute `latest_finish_s`, the tardiness value, or which root cause applies. | Same as Infinite, and `CapacityConstrained` is also a valid root cause of a non-pinned operation (§4.4 step 4). In Infinite mode it is `is_invalid_result`. | 

Rules for these checks:

* **Segmentation:** Every split of a phase into bookings with the same union is accepted, except for a `FrozenSchedule`, whose bookings match exactly. Two bookings of one operation and phase must not overlap.

* **Unscheduled operations:** `NoQualifiedResource` is valid only when the group has no member or every member calendar is empty. Each unscheduled operation has exactly one exception of the type of its `blocking_reason`. The verifier does not search for a placement, so it does not test that an `UnschedulableWindow` is true or that a start is the earliest possible.

* **Pinned exceptions:** The verifier derives `PinnedOverlap`, `PinnedPrecedenceViolation` and `PinnedMaterialViolation` from the snapshot and the reported rows. Each one that is missing, surplus or wrong is `is_missing_exception`. In Finite mode, two pins that overlap without both `PinnedOverlap` exceptions are `is_concurrency_violation`.

* **No test of the dispatch:** The verifier does not test the pick order or whether an operation waited.

* **Load rows:** A `ResourceLoadBucket` row exists only for a `(target, bucket)` pair with `load_seconds > 0`. Only the part of a booking at or after `0` counts. A booking that crosses a bucket edge counts in each bucket only for the seconds inside that bucket. Seconds outside every bucket count nowhere. Buckets can overlap, and each bucket counts on its own.

* **Overloads:** Each row with `load_seconds > capacity_seconds` has exactly one `CapacityOverload`. Other rows have none.

* **Exceptions:** An exception matches by its type and by the fields of the table in §3.3. The verifier does not test `reason`.

## 5. `wamn_sched` PostgreSQL Schema (Milestone 3 — Headless Persistence)

> **Base Schema Note:** Targets `wamn_schema_v0_101.md` + `0002_wamn_mrp.sql`. On `mrp-poc`, Milestone 3 adds a stand-in migration for `employee`, `equipment`, `production_assignment*`, and `production_execution*`. Closed engine enums use `text CHECK`; immutable `sched_run` outputs use restrictive FKs, a `BEFORE UPDATE` transition trigger on `sched_run`, and statement-level write-once guards. For `InProgress` pins, Milestone 3 will source `setup_complete` and the setup/run elapsed split from a `production_execution_event` (`setup_completed` event type, defaulting to `setup_complete = false` if absent). The extractor rounds `run_rate` down to 6 decimal places (§3.2).

```sql
CREATE TABLE sched_planning_control (
    singleton_key           boolean PRIMARY KEY DEFAULT true CHECK (singleton_key),
    authoritative_run_id    uuid, -- FK added after sched_run
    applied_run_id          uuid, -- FK added after sched_run
    next_admission_seq      bigint NOT NULL DEFAULT 0,
    published_admission_seq bigint NOT NULL DEFAULT 0
);

CREATE TABLE sched_site_policy (
    site_location_id      uuid PRIMARY KEY REFERENCES location(id),
    receiving_cutoff_time time NOT NULL DEFAULT '00:00:00',
    freeze_window_seconds integer NOT NULL DEFAULT 0 CHECK (freeze_window_seconds >= 0)
);

-- Shift calendars: wall-clock (end_time, 7h/9h on DST) OR fixed elapsed (duration_minutes, 8h/8h)
CREATE TABLE shift_calendar (
    id     uuid PRIMARY KEY,
    code   text NOT NULL UNIQUE,
    name   text NOT NULL,
    active boolean NOT NULL DEFAULT true
);

CREATE TABLE shift_calendar_window (
    id                uuid PRIMARY KEY,
    shift_calendar_id uuid NOT NULL REFERENCES shift_calendar(id),
    weekday           smallint NOT NULL CHECK (weekday BETWEEN 0 AND 6),
    start_time        time NOT NULL,
    end_time          time,
    duration_minutes  integer CHECK (duration_minutes BETWEEN 1 AND 1440),
    CHECK ((end_time IS NULL) <> (duration_minutes IS NULL))
);

CREATE TABLE shift_calendar_exception (
    id                uuid PRIMARY KEY,
    shift_calendar_id uuid NOT NULL REFERENCES shift_calendar(id),
    start_at          timestamptz NOT NULL,
    end_at            timestamptz NOT NULL,
    available         boolean NOT NULL, -- Precedence: false (downtime) > true (overtime) > base shift
    reason            text,
    CHECK (end_at > start_at)
);

CREATE TABLE sched_resource (
    id                uuid PRIMARY KEY,
    site_location_id  uuid NOT NULL REFERENCES location(id),
    resource_type     text NOT NULL CHECK (resource_type IN ('work_center', 'equipment', 'operator', 'tooling', 'other')),
    work_center_id    uuid REFERENCES work_center(id),
    equipment_id      uuid REFERENCES equipment(id),
    employee_id       uuid REFERENCES employee(id),
    code              text NOT NULL,
    name              text NOT NULL,
    shift_calendar_id uuid NOT NULL REFERENCES shift_calendar(id),
    efficiency_factor numeric(7, 4) NOT NULL DEFAULT 1.0000 CHECK (efficiency_factor > 0),
    active            boolean NOT NULL DEFAULT true,
    UNIQUE (site_location_id, code),
    CHECK (
        (resource_type = 'work_center' AND work_center_id IS NOT NULL AND equipment_id IS NULL AND employee_id IS NULL) OR
        (resource_type = 'equipment'   AND equipment_id IS NOT NULL   AND work_center_id IS NULL AND employee_id IS NULL) OR
        (resource_type = 'operator'    AND employee_id IS NOT NULL    AND work_center_id IS NULL AND equipment_id IS NULL) OR
        (resource_type IN ('tooling', 'other') AND work_center_id IS NULL AND employee_id IS NULL)
    )
);
CREATE UNIQUE INDEX sched_resource_wc_uq  ON sched_resource (work_center_id) WHERE work_center_id IS NOT NULL;
CREATE UNIQUE INDEX sched_resource_eq_uq  ON sched_resource (equipment_id)   WHERE equipment_id IS NOT NULL;
CREATE UNIQUE INDEX sched_resource_emp_uq ON sched_resource (employee_id)    WHERE employee_id IS NOT NULL;

CREATE TABLE sched_resource_group (
    id               uuid PRIMARY KEY,
    site_location_id uuid NOT NULL REFERENCES location(id),
    work_center_id   uuid REFERENCES work_center(id),
    code             text NOT NULL,
    name             text NOT NULL,
    UNIQUE (site_location_id, code)
);
CREATE UNIQUE INDEX sched_resource_group_wc_uq ON sched_resource_group (work_center_id) WHERE work_center_id IS NOT NULL;

CREATE TABLE sched_resource_group_member (
    group_id    uuid NOT NULL REFERENCES sched_resource_group(id),
    resource_id uuid NOT NULL REFERENCES sched_resource(id),
    PRIMARY KEY (group_id, resource_id)
);

CREATE TABLE sched_capability (
    id   uuid PRIMARY KEY,
    code text NOT NULL UNIQUE,
    name text NOT NULL
);

CREATE TABLE sched_resource_capability (
    id             uuid PRIMARY KEY,
    resource_id    uuid NOT NULL REFERENCES sched_resource(id),
    capability_id  uuid NOT NULL REFERENCES sched_capability(id),
    effective_from timestamptz,
    expires_at     timestamptz,
    CHECK (expires_at IS NULL OR effective_from IS NULL OR expires_at > effective_from)
);

CREATE TABLE sched_setup_family (
    id   uuid PRIMARY KEY,
    code text NOT NULL UNIQUE,
    name text NOT NULL
);

CREATE TABLE sched_setup_matrix (
    id                   uuid PRIMARY KEY,
    resource_id          uuid REFERENCES sched_resource(id),
    group_id             uuid REFERENCES sched_resource_group(id),
    from_type            text NOT NULL CHECK (from_type IN ('family', 'cold_start', 'any')),
    from_setup_family_id uuid REFERENCES sched_setup_family(id),
    to_setup_family_id   uuid NOT NULL REFERENCES sched_setup_family(id),
    setup_seconds        integer NOT NULL CHECK (setup_seconds >= 0),
    CHECK ((resource_id IS NULL) <> (group_id IS NULL)),
    CHECK ((from_type = 'family') = (from_setup_family_id IS NOT NULL)),
    UNIQUE NULLS NOT DISTINCT (resource_id, group_id, from_type, from_setup_family_id, to_setup_family_id)
);

-- Operation scheduling extension tables (v0.101 untouched)
CREATE TABLE sched_bom_operation_policy (
    bom_operation_id    uuid PRIMARY KEY REFERENCES bom_operation(id),
    setup_family_id     uuid REFERENCES sched_setup_family(id),
    fixed_run_seconds   integer CHECK (fixed_run_seconds IS NULL OR fixed_run_seconds >= 0),
    setup_interruptible boolean NOT NULL DEFAULT false,
    run_interruptible   boolean NOT NULL DEFAULT true,
    queue_seconds       integer NOT NULL DEFAULT 0 CHECK (queue_seconds >= 0),
    move_seconds        integer NOT NULL DEFAULT 0 CHECK (move_seconds >= 0),
    wait_seconds        integer NOT NULL DEFAULT 0 CHECK (wait_seconds >= 0)
);

CREATE TABLE sched_bom_operation_resource_req (
    id               uuid PRIMARY KEY,
    bom_operation_id uuid NOT NULL REFERENCES bom_operation(id),
    line_number      integer NOT NULL,
    resource_id      uuid REFERENCES sched_resource(id),
    group_id         uuid REFERENCES sched_resource_group(id),
    quantity         integer NOT NULL DEFAULT 1 CHECK (quantity >= 1),
    phase            text NOT NULL DEFAULT 'setup_and_run' CHECK (phase IN ('setup_only', 'run_only', 'setup_and_run')),
    continuity       text NOT NULL DEFAULT 'same_instance' CHECK (continuity IN ('same_instance', 'any_qualified_per_segment')),
    is_primary       boolean NOT NULL DEFAULT false,
    UNIQUE (bom_operation_id, line_number),
    CHECK ((resource_id IS NULL) <> (group_id IS NULL)),
    CHECK (NOT is_primary OR quantity = 1)
);
CREATE UNIQUE INDEX sched_bom_op_primary_uq
    ON sched_bom_operation_resource_req (bom_operation_id) WHERE is_primary;

CREATE TABLE sched_bom_operation_req_capability (
    req_id        uuid NOT NULL REFERENCES sched_bom_operation_resource_req(id),
    capability_id uuid NOT NULL REFERENCES sched_capability(id),
    PRIMARY KEY (req_id, capability_id)
);

CREATE TABLE sched_work_order_operation_policy (
    work_order_operation_id uuid PRIMARY KEY REFERENCES work_order_operation(id),
    setup_family_id         uuid REFERENCES sched_setup_family(id),
    fixed_run_seconds       integer CHECK (fixed_run_seconds IS NULL OR fixed_run_seconds >= 0),
    setup_interruptible     boolean NOT NULL DEFAULT false,
    run_interruptible       boolean NOT NULL DEFAULT true,
    queue_seconds           integer NOT NULL DEFAULT 0 CHECK (queue_seconds >= 0),
    move_seconds            integer NOT NULL DEFAULT 0 CHECK (move_seconds >= 0),
    wait_seconds            integer NOT NULL DEFAULT 0 CHECK (wait_seconds >= 0),
    pinned                  boolean NOT NULL DEFAULT false
);

CREATE TABLE sched_work_order_operation_resource_req (
    id                      uuid PRIMARY KEY,
    work_order_operation_id uuid NOT NULL REFERENCES work_order_operation(id),
    line_number             integer NOT NULL,
    resource_id             uuid REFERENCES sched_resource(id),
    group_id                uuid REFERENCES sched_resource_group(id),
    quantity                integer NOT NULL DEFAULT 1 CHECK (quantity >= 1),
    phase                   text NOT NULL DEFAULT 'setup_and_run' CHECK (phase IN ('setup_only', 'run_only', 'setup_and_run')),
    continuity              text NOT NULL DEFAULT 'same_instance' CHECK (continuity IN ('same_instance', 'any_qualified_per_segment')),
    is_primary              boolean NOT NULL DEFAULT false,
    UNIQUE (work_order_operation_id, line_number),
    CHECK ((resource_id IS NULL) <> (group_id IS NULL)),
    CHECK (NOT is_primary OR quantity = 1)
);
CREATE UNIQUE INDEX sched_wo_op_primary_uq
    ON sched_work_order_operation_resource_req (work_order_operation_id) WHERE is_primary;

CREATE TABLE sched_work_order_operation_req_capability (
    req_id        uuid NOT NULL REFERENCES sched_work_order_operation_resource_req(id),
    capability_id uuid NOT NULL REFERENCES sched_capability(id),
    PRIMARY KEY (req_id, capability_id)
);

CREATE TABLE sched_run (
    id                    uuid PRIMARY KEY,
    mrp_run_id            uuid REFERENCES mrp_run(id),
    admission_seq         bigint NOT NULL DEFAULT 0,
    simulation            boolean NOT NULL DEFAULT false,
    status                text NOT NULL CHECK (
                              status IN ('running', 'failed')
                              OR (simulation AND status = 'completed')
                              OR (NOT simulation AND status IN ('published', 'applied', 'stale', 'superseded'))
                          ),
    engine_version        text NOT NULL,
    planning_timezone     text NOT NULL,
    capacity_mode         text NOT NULL CHECK (capacity_mode IN ('infinite', 'finite')),
    direction             text NOT NULL CHECK (direction IN ('forward', 'backward')),
    material_mode         text NOT NULL CHECK (material_mode IN ('off', 'on')),
    dispatch_policy       text NOT NULL,
    lookahead_seconds     integer CHECK (lookahead_seconds IS NULL OR lookahead_seconds >= 0),
    respect_freeze_window boolean NOT NULL DEFAULT true,
    as_of_at              timestamptz NOT NULL,
    horizon_end_at        timestamptz NOT NULL,
    snapshot_uri          text,
    started_at            timestamptz NOT NULL DEFAULT now(),
    completed_at          timestamptz,
    error_message         text,
    CHECK (horizon_end_at > as_of_at),
    CHECK (capacity_mode <> 'infinite' OR simulation)
);

ALTER TABLE sched_planning_control
    ADD CONSTRAINT sched_control_auth_run_fk    FOREIGN KEY (authoritative_run_id) REFERENCES sched_run(id),
    ADD CONSTRAINT sched_control_applied_run_fk FOREIGN KEY (applied_run_id)       REFERENCES sched_run(id);

CREATE TABLE sched_run_work_order_input (
    sched_run_id            uuid NOT NULL REFERENCES sched_run(id),
    work_order_id           uuid NOT NULL REFERENCES work_order(id),
    captured_updated_at     timestamptz, -- nullable on 0001 stand-in
    captured_status_id      integer NOT NULL,
    captured_quantity       numeric(18, 6) NOT NULL,
    captured_built_quantity numeric(18, 6) NOT NULL,
    captured_ops_hash       text NOT NULL,
    captured_exec_count     integer NOT NULL,
    PRIMARY KEY (sched_run_id, work_order_id)
);

CREATE TABLE sched_operation_schedule (
    id                 uuid PRIMARY KEY,
    sched_run_id       uuid NOT NULL REFERENCES sched_run(id),
    order_type         text NOT NULL CHECK (order_type IN ('work_order', 'commitment', 'planned_order', 'what_if')),
    order_id           uuid NOT NULL,
    operation_id       uuid NOT NULL,
    scheduled_start_at timestamptz,
    scheduled_end_at   timestamptz,
    setup_seconds      integer NOT NULL DEFAULT 0 CHECK (setup_seconds >= 0),
    run_seconds        integer NOT NULL DEFAULT 0 CHECK (run_seconds >= 0),
    tardiness_seconds  bigint NOT NULL DEFAULT 0 CHECK (tardiness_seconds >= 0),
    status             text NOT NULL CHECK (status IN ('scheduled', 'pinned', 'unscheduled')),
    blocking_reason    text,
    UNIQUE (sched_run_id, order_type, order_id, operation_id)
);

CREATE TABLE sched_resource_booking (
    id                    uuid PRIMARY KEY,
    sched_run_id          uuid NOT NULL REFERENCES sched_run(id),
    operation_schedule_id uuid NOT NULL REFERENCES sched_operation_schedule(id),
    req_line_number       integer NOT NULL,
    resource_id           uuid REFERENCES sched_resource(id),
    group_id              uuid REFERENCES sched_resource_group(id),
    phase                 text NOT NULL CHECK (phase IN ('setup', 'run')),
    quantity              integer NOT NULL DEFAULT 1 CHECK (quantity >= 1),
    segment_start_at      timestamptz NOT NULL,
    segment_end_at        timestamptz NOT NULL,
    CHECK ((resource_id IS NULL) <> (group_id IS NULL)),
    CHECK (segment_end_at > segment_start_at)
);

CREATE TABLE sched_capacity_load (
    id               uuid PRIMARY KEY,
    sched_run_id     uuid NOT NULL REFERENCES sched_run(id),
    resource_id      uuid REFERENCES sched_resource(id),
    group_id         uuid REFERENCES sched_resource_group(id),
    bucket_start_at  timestamptz NOT NULL,
    bucket_end_at    timestamptz NOT NULL,
    capacity_seconds bigint NOT NULL CHECK (capacity_seconds >= 0),
    load_seconds     bigint NOT NULL CHECK (load_seconds >= 0),
    CHECK ((resource_id IS NULL) <> (group_id IS NULL)),
    CHECK (bucket_end_at > bucket_start_at)
);

CREATE TABLE sched_capacity_load_capability (
    capacity_load_id uuid NOT NULL REFERENCES sched_capacity_load(id),
    capability_id    uuid NOT NULL REFERENCES sched_capability(id),
    PRIMARY KEY (capacity_load_id, capability_id)
);

CREATE TABLE sched_exception (
    id             uuid PRIMARY KEY,
    sched_run_id   uuid NOT NULL REFERENCES sched_run(id),
    order_type     text,
    order_id       uuid,
    operation_id   uuid,
    resource_id    uuid REFERENCES sched_resource(id),
    group_id       uuid REFERENCES sched_resource_group(id),
    exception_type text NOT NULL CHECK (exception_type IN (
                       'overdue_start', 'insufficient_lead_time', 'material_delayed',
                       'material_unavailable', 'predecessor_delayed', 'predecessor_unscheduled',
                       'capacity_constrained', 'pinned_overlap', 'pinned_precedence_violation',
                       'pinned_material_violation', 'pinned_capability_violation', 'pinned_late',
                       'no_qualified_resource', 'unschedulable_window', 'capacity_overload',
                       'late_finish'
                   )),
    reason         text NOT NULL,
    timestamp_at   timestamptz, -- timestamp_s of the exception (§3.3), NULL if it has none
    CHECK (resource_id IS NULL OR group_id IS NULL)
);

CREATE TABLE sched_dispatch_record (
    sched_run_id                       uuid NOT NULL REFERENCES sched_run(id),
    work_order_operation_id            uuid NOT NULL REFERENCES work_order_operation(id),
    production_assignment_id           uuid NOT NULL REFERENCES production_assignment(id),
    production_assignment_operation_id uuid NOT NULL REFERENCES production_assignment_operation(id),
    PRIMARY KEY (sched_run_id, work_order_operation_id)
);
```

## 6. Six-Milestone Delivery Sequence, Support Matrix & Regression Suite

### Milestone Support Matrix (`validate.rs` rejects unbuilt features with `SchedError::is_unsupported_feature()`)

| Feature | Mode(s) | Activates In | 
| ----- | ----- | ----- | 
| Pre-expanded UTC intervals, single-round durations, unified precedence DAG (`WallSeconds` + `WorkingDays` forward & inverse), `OverdueStart`, `PredecessorUnscheduled`, `setup_interruptible` (`true`/`false`), `run_interruptible` (`true`/`false`), `MaterialConstraintMode::{Off, On}` | Infinite | **Milestone 1** | 
| `CapacityMode::Infinite` (Forward & Two-Pass Backward CRP, `latest_finish_s`, `tardiness_seconds`, `Specific` & `Pool` load buckets with empty capabilities, `verify_schedule` Infinite checks) | Infinite | **Milestone 1** | 
| `CapacityMode::Finite` (Forward, 1 primary requirement/op: `Specific`, or `Pool` with `required_capabilities.is_empty()`, calendar-gap-only splitting, `Edd` / `PriorityEdd` / `CriticalRatio`, `PinnedState` in both Infinite & Finite, `MaterialConstraintMode::{Off, On}` in Finite, baseline root-cause attribution, `verify_schedule` Finite checks) | Infinite & Finite | **Milestone 2** | 
| PostgreSQL persistence, PG `AT TIME ZONE` shift/DST extractor, `apply_schedule`, `dispatch_schedule` | Infinite & Finite | **Milestone 3** | 
| `SetupMatrix` (`SetupFrom::{Family, ColdStart, Any}`), `initial_setup_families`, `SetupAwareEdd` | Finite | **Milestone 4** | 
| Secondary requirements (`reqs.len() > 1`, `SetupOnly` / `RunOnly` / `SetupAndRun`), `Capability` + `ResourceCapabilityWindow`s (`!required_capabilities.is_empty()`), `AnyQualifiedPerSegment` | Infinite & Finite | **Milestone 5** | 
| `Direction::Backward` under `CapacityMode::Finite` (Pass 1 upper-bound + forward flip, Pass 2a tardy left-shift $\to$ Pass 2b on-time right-shift) | Finite | **Milestone 6** | 

### Mandatory Regression & Property Suite

* **Property Test (`proptest`):** Every `schedule(&snapshot)` returning `Ok(result)` across randomized orders, intervals, capabilities, pins, and setup matrices passes `verify_schedule(&snapshot, &result)`.

* **Negative Verifier Tests:** Feed `verify_schedule` corrupted results (sweep-line concurrency breach, segment outside the shift calendar, pool bookings that fit no single member, unforced idle time in an interruptible phase, expired cert, broken `WallSeconds`/`WorkingDays` lag, wrong changeover duration, moved pin, scheduled non-pinned `UnknownBlocked` op or unscheduled predecessor's successor, violated pin missing its exception) and assert exact `SchedError` rejections.

* **Core Functional Scenarios:**

   1. Unsupported-feature rejection per milestone (`SchedError::is_unsupported_feature`).

   2. Tier 1 infinite CRP (Forward & Two-Pass Backward with `WorkingDays` inverse lag, `capacity_overload`, `tardiness_seconds`, `LateFinish`, `Specific` projection, `Pool` placement whole on one member of several resources) vs. Tier 2 finite forward (zero overlap, calendar-gap-only splitting).

   3. Wall-clock overnight shift (`22:00–06:00` $\to$ 7h spring-forward / 9h fall-back) vs. fixed elapsed (`22:00` + `480m` $\to$ 8h/8h), plus `downtime > overtime > base shift` exception precedence.

   4. Pin-wins semantics: `InProgress` (with extractor-supplied `elapsed_setup_seconds` / `elapsed_run_seconds`) / `FrozenSchedule` with overdue predecessor (`PinnedPrecedenceViolation`), `UnknownBlocked` material (`PinnedMaterialViolation`), lapsed cert (`PinnedCapabilityViolation`), overlapping pins (`PinnedOverlap`), non-interruptible `InProgress` crossing a shift end (wall-clock remainder), and successors after a pin staying schedulable.

   5. Freeze window: unstarted overdue op (`prior_planned_start_s < 0`) stays unpinned (`OverdueStart`); op matching `applied_run_id`'s `sched_operation_schedule` dates inside `[as_of_at, as_of_at + freeze_window)` auto-freezes with exact `PinnedBooking`s; skipped drifted WOs and MRP day-level conversion dates never auto-freeze; explicit `FrozenSchedule` ending $\le$ `as_of_at` or disagreeing with `bookings` rejected.

   6. Setup lookup precedence: `Dark -> Dark` returns `0` (not `ColdStart`); `Light -> Dark` uses exact matrix $\to$ `Any` $\to$ `base`; `None -> Dark` uses `ColdStart` $\to$ `Any` $\to$ `base`.

   7. `WorkingDays` forward & inverse lag across weekends/holidays (including Saturday overtime + `days = 1` $\to$ Monday, matching `mrp-core`) vs. `WallSeconds(u64)` passive wait/move/queue lag, and per-operation `UnschedulableWindow` on horizon overflow.

   8. Per-operation baseline root-cause attribution: `OverdueStart` vs. `InsufficientLeadTime` vs. `MaterialDelayed` vs. mid-route `CapacityConstrained` (via backward `latest_finish_s`) vs. `PredecessorDelayed` vs. `PredecessorUnscheduled`.

   9. Dual resource + expiring cert (`AnyQualifiedPerSegment` handoff vs. `SameInstance` wait vs. `NoQualifiedResource`) and `SetupOnly` lights-out run.

  10. Anonymous pool of several resources (parallel jobs fit on different members, sweep-line check passes, no sequence edges between jobs on different members).

  11. Two-pass backward: Phase 2a tardy left-shift runs before Phase 2b on-time right-shift so on-time ops never block tardy chains (satisfying the testable optimality claim including resource availability).

  12. Material constraint `Off` vs. `On`, `UnknownBlocked` (`MaterialUnavailable`) + `PredecessorUnscheduled`, and non-double-counted MRP inter-order precedence.

  13. Closed-loop DB test (`wamn-mrp run` $\to$ `wamn-sched run` $\to$ `apply_schedule` $\to$ `dispatch_schedule` $\to$ `wamn-mrp run`), including drift skip-and-report vs. `strict: true` rejection and `applied_run_id` preservation on mere `publish`.

  14. Input-shuffle & UUID-replacement determinism across orders, resources, groups, capabilities, and matrix rows verifying exact canonical sort orders.

## 7. `sched-core` Crate Layout & Error Contract

```
crates/sched-core/
├── Cargo.toml            # Dependencies: rust_decimal, serde, thiserror (zero chrono / chrono-tz)
└── src/
    ├── lib.rs            # schedule(&SchedulingSnapshot), verify_schedule(&snap, &res)
    ├── ids.rs            # ExtKey, SchedTime(i64), OrderRef, OpKey, ResourceType, SetupFrom, RequirementPhase, BookingPhase, Continuity, LoadTarget
    ├── snapshot.rs       # SchedulingSnapshot, ScheduleConfig, PreExpandedCalendar, SiteDayTable, LoadBucketDef, Capability, Resource, ResourceGroup, SchedOrder, PinnedState, PinnedBooking
    ├── result.rs         # SchedulingResult, ScheduledOperation, ResourceBooking, ResourceLoadBucket, SchedException
    ├── error.rs          # Opaque SchedError struct with Backtrace + is_*() predicates (mirrors PlanError)
    ├── validate.rs       # Master-data validation, mandatory is_primary, DAG cycle check, milestone support checks
    ├── intervals.rs      # Sorted half-open [start_s, end_s) interval union, intersection, and working-duration projection
    ├── duration.rs       # Single-round ceiling run_seconds, InProgress remaining work, SetupFrom matrix lookup
    ├── pin.rs            # Rows, bookings, horizon check and exceptions of pinned operations (both modes)
    ├── crp.rs            # Tier 1 infinite-capacity forward & two-pass backward projection & ResourceLoadBucket aggregation
    ├── dispatch.rs       # Tier 2 finite forward dispatcher (M2: 1 primary requirement/op, pools; M4: setup; M5: secondary requirements, capabilities)
    ├── backward.rs       # Tier 2 finite two-pass backward scheduler (M6: Pass 1 + Phase 2a left-shift + Phase 2b right-shift)
    ├── verify.rs         # Independent schedule verifier (Checks 1a/1b–7 across Infinite & Finite modes)
    └── tests/            # Synthetic fixture builder, negative verifier tests, proptest, and milestone regression suite
```

### `SchedError` Predicates (`error.rs`, opaque struct with `Backtrace`)

* **Validation & Input:** `is_unsupported_feature`, `is_precedence_cycle`, `is_invalid_snapshot`, `is_duplicate_key`, `is_missing_reference`, `is_invalid_duration`.
* **Verification (`verify_schedule`):** `is_concurrency_violation`, `is_calendar_violation`, `is_idle_time_violation`, `is_capability_violation`, `is_precedence_violation`, `is_material_violation`, `is_setup_violation`, `is_pin_violation`, `is_load_bucket_mismatch`, `is_missing_exception`, `is_invalid_result`.

  * `is_concurrency_violation`: in Finite mode, two operations that hold one resource at the same time, except two pins with their `PinnedOverlap` exceptions. Also two overlapping bookings of one non-pinned operation.

  * `is_pin_violation`: a pinned operation whose status, start, end, setup seconds, run seconds or bookings differ from its pin.

  * `is_invalid_result`: a malformed result or a wrong status. Examples are a missing or surplus operation row, a wrong start or end, a wrong booking line or quantity, a wrong `blocking_reason`, and a tardiness value that disagrees with it. `is_invalid_snapshot` reports only a fault of the snapshot.

  * `is_calendar_violation`: also pool bookings that fit no single member.

  * `is_capability_violation`: also a wrong booking target.

  * `is_setup_violation`: also a wrong setup or run duration, a wrong phase order, and, in Infinite mode, overlapping bookings of one operation and phase.

  * `is_load_bucket_mismatch`: a missing, surplus or wrong load row.

  * `is_missing_exception`: a missing, surplus, duplicate or wrongly attributed exception.

  * `is_duplicate_key` and `is_missing_reference`: also a duplicate operation row and a booking of an unknown operation in a result.