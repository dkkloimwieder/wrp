# Production Scheduling Engine (`sched-core`) — Specification & Implementation Plan

**Status:** Draft v0.8 — Locked for Milestone 1 implementation. Aligned with WAMN Operational Base Schema v0.101 and MRP Engine Specification v2.3.

**Scope:** Headless pure native Rust scheduling engine (`sched-core`) supporting **Tier 1 (Infinite-Capacity CRP)** and **Tier 2 (Finite-Capacity Heuristic Scheduling)**, forward and backward directions, generalized multi-resource constraints (work centers, equipment, tooling, certified operators), sequence-dependent setup/changeover matrices, toggleable material constraints (with or without MRP), locked WIP, an independent schedule feasibility verifier, and `wamn_sched` PostgreSQL persistence. UI and WAMN Wasm/workflow integration are out of scope for this headless phase.

## 1. Core Architectural Contract (3-Stage Decoupled Pipeline)

Like `mrp-core`, the scheduling engine is a **100% pure, stateless, deterministic, timezone-free native Rust crate (`sched-core`)** with zero PostgreSQL, `chrono`, `chrono-tz`, network, clock, or async dependencies (`rust_decimal`, `serde`, `thiserror` only):

```
[1. EXTRACT — PG / TZ EXPANSION]      [2. SCHEDULE — PURE RUST]           [3. PERSIST, APPLY & ASSIGN]
wamn-sched (PostgreSQL)               sched-core (zero DB / zero TZ)      wamn-sched (PostgreSQL)
REPEATABLE READ READ ONLY tx     ──►  schedule(&SchedulingSnapshot)  ──►  READ COMMITTED tx
Expand local shifts/DST/cutoffs       -> Result<SchedulingResult,         Write immutable sched_* rows;
into UTC [start_at, end_at) intervals      SchedError>                      explicit apply_schedule (WO dates)
(Work orders, optional MRP run)       verify_schedule(&snap, &res)        & assign_schedule (assignments)

```

### Strict Separation from `mrp-core`

* **No BOM Netting Inside `sched-core`:** Inventory netting, lot sizing, and supply pegging stay strictly in `mrp-core`.

* **No Cross-Engine Control Lock:** `wamn-sched` coordinates its own authoritative runs via `sched_planning_control` and locks operational rows in canonical UUID order (`sched_planning_control` $\to$ `work_order` $\to$ `work_order_operation` $\to$ `production_assignment`). It never locks `mrp_planning_control` (full cross-command lock alignment across all WAMN writers remains a platform integration prerequisite matching `docs/wamn-adaptation.md`).

* **Single Planning Timezone:** `wamn-sched` always reads `mrp_planning_control.planning_timezone` and snapshots `planning_timezone` onto each `sched_run` for provenance.

* **Order sources.** A run can schedule work orders without an MRP run. With an MRP run, it can also schedule firm planned orders and unclaimed planned orders. Both types of planned order are advisory.

* **Deterministic Business-Result Equivalence:** Given equivalent normalized inputs (regardless of input row ordering or database UUIDs), `sched-core` produces identical start/end timestamps, resource assignments, changeover durations, load profiles, and exceptions in defined UUID-independent canonical sort orders.

### What a Scheduling Run Promises

1. **Feasibility (Tier 2 / Finite):** Every unlocked scheduled operation satisfies all precedence edges, shift calendars (including planned overtime exceptions), resource capacities, capability/certification validity windows, and (when enabled) material constraints; locked operations are always preserved and any violated constraint is explicitly reported—verified independently by `verify_schedule`.

2. **Load Visibility (Tier 1 / Infinite CRP):** Projects required setup and run hours onto resource and group shift calendars without shifting for contention, reporting load and capacity for each target and bucket with positive load, from which utilization can be calculated, and non-capacity lateness/root causes.

3. **Explainability:** `sched-core` explains every late, conflicted or unscheduled operation in the snapshot. It uses these exception codes (`past_due_start`, `insufficient_lead_time`, `material_delayed`, `material_unavailable`, `predecessor_delayed`, `predecessor_unscheduled`, `capacity_constrained`, `locked_overlap`, `locked_precedence_violation`, `locked_material_violation`, `locked_capability_violation`, `locked_late`, `no_qualified_resource`, `no_fit_in_horizon`, `capacity_overload`, `late_finish`). Only `wamn-sched` reports `invalid_data` for ejected orders (§2, point 10).

## 2. Locked Policy Decisions

1. **Both Tier 1 & Tier 2 in One Engine (`CapacityMode::Infinite | Finite`):** Share the exact same snapshot validation, pre-expanded UTC intervals, duration math, precedence graph, and output types; only the placement pass differs. Infinite runs (`CapacityMode::Infinite`) are strictly advisory (`simulation = true`) and cannot be published as authoritative or applied to operational work orders.

2. **Operation Metadata via `wamn_sched` Extension Tables:** Scheduling-only operation attributes (`setup_family_id`, `fixed_run_s`, `setup_interruptible`, `run_interruptible`, `queue_s`, `move_s`, `wait_s`, `locked`) and multi-resource requirements live in `wamn_sched`-owned extension tables (`sched_bom_operation_*`, `sched_work_order_operation_*`), leaving `wamn_schema_v0_101` untouched.

   * **Whole-Row Policy Fallback:** A `sched_work_order_operation_policy` row replaces `sched_bom_operation_policy` whole (no column-by-column merging); if absent, fall back to `sched_bom_operation_policy` (via `bom_operation_id`), then defaults (`setup_interruptible = false`, `run_interruptible = true`, `queue_s = move_s = wait_s = 0`, `locked = false`).

   * **Whole-Set Requirement Fallback:** If any row exists in `sched_work_order_operation_resource_req` for an operation, that set replaces the entire BOM requirement set; otherwise fall back to `sched_bom_operation_resource_req` (if present); otherwise synthesize one 1-unit requirement with `SetupAndRun`, `SameResource`, `is_primary = true`. Its selector is the `Group` of the work center (no required capabilities) when the work center has a group (`sched_resource_group.work_center_id`), else `Specific(resource_for(op.work_center_id))`.

3. **Two-Step Write-Back (`apply_schedule`** $\to$ **`assign_schedule`):**

   * **`apply_schedule(sched_run_id, strict: bool)`** locks `sched_planning_control` and the affected `work_order` and `work_order_operation` rows in canonical UUID order. It verifies that the run is the authoritative finite run (`status = 'published'`, `capacity_mode = 'finite'`). It compares each work order with the `captured_*` values in its `sched_order` row. By default, it skips changed orders and orders with any unscheduled operation and reports them in `ApplySummary`. With `strict = true`, any changed order rejects the whole apply. It leaves `planned_start_at` and `planned_end_at` unchanged on each ejected work order and its operations. For eligible work orders, it writes `planned_start_at` and `planned_end_at` to the order and its operations. It sets `sched_planning_control.applied_run_id` and supersedes only the previously applied run. Publishing alone never supersedes the applied run. Schedules for `mrp_planned_order` and `mrp_firm_planned_order` remain advisory.

   * **`assign_schedule(sched_run_id, scope)`:** Operates strictly against `sched_planning_control.applied_run_id`. Idempotent via `sched_assignment_record (UNIQUE (sched_run_id, work_order_operation_id))`. `production_assignment_operation` stores the operation envelope (`planned_start_at`, `planned_end_at`, primary work center, `_employee`, `_equipment`), while per-shift segments and non-equipment resources remain authoritative in `sched_resource_booking`.

4. **Material Constraint Toggle (`MaterialConstraintMode::Off | On`):**

   * **`Off`:** Material readiness is ignored (pure capacity/precedence scheduling).

   * **`On`:** An unlocked operation must wait for `external_material_ready_at` and satisfy all precedence constraints from other orders. If required material is uncovered or has an unknown arrival (`MaterialStatus::UnknownBlocked`), the unlocked operation is held unscheduled (`MaterialUnavailable`, or `PredecessorUnscheduled` if a direct predecessor is `Unscheduled`), and unlocked successors are held unscheduled (`PredecessorUnscheduled`) until a locked operation is reached.

   * **No Double-Counting with MRP:** When fed by `wamn-mrp`, the extractor computes `external_material_ready_at` strictly from **non-scheduled pegs** (`inventory`, `purchase_order_line*`, `transfer_*`, or out-of-scope orders) using peg-level `effective_avail_date` mapped to `sched_site_policy.receiving_cutoff_time` in the planning timezone. Pegs whose supply **is** a scheduled `SchedOrder` in the snapshot are omitted from `external_material_ready_at` and enforced solely as dynamic inter-order precedence edges.

     After resolving firming and conversion, the extractor checks for an ejected supply order before it checks the peg for uncertainty. For an ejected supply, it sets `MaterialStatus::UnknownBlocked` on the waiting operation. It adds no precedence edge or `ReadyAt` date for that peg. With material constraints on, this blocks the unlocked operation. When the engine reports `material_unavailable`, `wamn-sched` appends one sentence to the stored reason. It names each ejected supply order once, in durable key order.

   * **Running Work Has Its Material:** The extractor gives an `InProgress` operation `MaterialStatus::NotRequired`, because its material is already issued.

5. **Locked Operations, the Frozen Time Fence and Past-Due Starts:**

   * **Locked operations keep their schedule.** An `InProgress` or `FrozenSchedule` operation never becomes `Unscheduled`. This holds even if a predecessor runs late or is `Unscheduled`, a required qualification has expired, or material is unavailable (`UnknownBlocked` or `ReadyAt(t)` with `t > scheduled_start_at`). Violated constraints emit `LockedPrecedenceViolation`, `LockedMaterialViolation`, `LockedCapabilityViolation`, or `LockedOverlap`. Unscheduled propagation **stops at locked operations** (successors after a locked operation remain schedulable).

   * **Non-Interruptible `InProgress` Work:** If an `InProgress` lock has `run_interruptible = false` (or `setup_interruptible = false` while `setup_complete = false`), book the remaining duration of that phase contiguously on wall-clock time from `0` (a run that follows setup starts at the end of setup), exempting it from shift-calendar containment in Check 1b.

   * **Locked operations must finish within the horizon.** If the remaining work of an `InProgress` lock does not fit by `horizon_end_at`, or a `FrozenSchedule` ends after `horizon_end_at`, `schedule()` returns `SchedError::is_invalid_snapshot`. The message names the order and the operation by `durable_key` and gives the missing seconds. The engine never shortens the work. Example: an interruptible `InProgress` lock has 11 seconds of work left. With calendar `[0, 10)` and horizon 10, it is rejected with 1 second missing. With calendar `[0, 11)` and horizon 11, it is `Locked` and ends at 11. The horizon is an input of the run. The extractor does not extend it, and such a run fails with this message.

   * **Automatic freeze.** When `respect_frozen_time_fence` is true, freeze an unstarted operation only if its `planned_start_at` and `planned_end_at` in `work_order_operation` match the `sched_operation_schedule` row for `sched_planning_control.applied_run_id`. The start must satisfy `snapshot_at <= planned_start_at < snapshot_at + frozen_time_fence_s` and the end must be after `snapshot_at`. Copy the exact bookings from `sched_resource_booking` into `LockedBooking` entries. Never freeze a skipped work order or unverified day-level MRP conversion dates automatically.

   * **Past-due starts.** An unstarted operation with `lock.is_none()` and `prior_planned_start_at < 0` stays unlocked. It emits `PastDueStart` even if it cannot be scheduled. If scheduled, it starts at or after `0`.

   * **Explicit User `FrozenSchedule`:** May straddle `snapshot_at` (`start_at < 0 < end_at`), but any `FrozenSchedule` with `end_at <= 0`, empty `bookings`, or `start_at`/`end_at` disagreeing with `min(bookings.start_at)` / `max(bookings.end_at)` is rejected at snapshot validation.

6. **Shift-Spanning Interruptibility & Planned Overtime:**

   * `setup_interruptible: bool` (per operation, default `false`) and `run_interruptible: bool` (per operation, default `true`).

   * **Calendar-Gap-Only Splitting:** Interruptible phases pause across shift breaks and calendar downtime only—**never** around another operation's booking on the same resource. This preserves one unbroken occupancy sequence per resource for sequence-dependent changeovers and Backward Pass 2.

   * Planned overtime is modeled explicitly via `shift_calendar_exception (available = true)`. Exception precedence during expansion: **`downtime (available = false) > overtime (available = true) > base shift`**.

7. **Unsupported-Feature Rejection (Per Milestone):** `sched-core` locks its generalized snapshot/result types in Milestone 1 and explicitly rejects snapshots requesting features not yet implemented in the current milestone via `SchedError::is_unsupported_feature()` (see Milestone Support Matrix in §6).

8. **One Operation per Resource:** Every resource runs one operation at a time. Capacity above one is modelled as several resources in a `ResourceGroup`.

9. **Priority Direction:** A lower `SchedOrder.priority` number is more urgent, as in `mrp-core`.

10. **Invalid data.** `ExtractOptions.fail_fast` defaults to `false`. The `run` command sets it to `true` with `--fail-fast`. At admission, `wamn-sched` records the input in `sched_run.fail_fast`.

    * An order failure occurs when the extractor finds a missing or invalid value in one order or its route. With `fail_fast = false`, the extractor collects every independent fault, ejects the whole order and continues. An authoritative run can still publish its results. With `fail_fast = true`, the first order failure stops the run with the original error and no result rows.

    * All other errors are configuration failures. They stop the run regardless of `fail_fast`, even when the same operation also has order faults. They include errors in resources, groups, work centers, capabilities, the setup matrix, calendars, sites, the planning time zone, horizon and MRP run status. They also include every database error and every `SchedError` from `schedule()` or `verify_schedule()`.

    The extractor checks these tables for order failures. It checks units before it skips work order operations with zero remaining quantity and no running execution.

    | Order or route tables | Order failures |
    | --- | --- |
    | `work_order`, `work_order_operation` | The order or operation unit falls outside the quantity family of the item. The extractor cannot decode `work_order.required_completion_at` or `work_order_operation.planned_start_at`. |
    | `mrp_firm_planned_order`, `mrp_planned_order` | `release_date`, `receipt_date` or `quantity` is not finite. The stored row then uses no earliest start, the horizon end or quantity 0. An order without operations gets a run warning instead of a message. Each advisory order inherits faults in its BOM route. |
    | `bom_operation`, `work_order_operation` | Setup time is negative, nonfinite or outside the supported range. Without `fixed_run_s`, the run rate is missing, invalid or nonpositive after truncation to six decimal places. |
    | `sched_bom_operation_policy`, `sched_work_order_operation_policy` | `fixed_run_s`, `queue_s`, `move_s` or `wait_s` is negative. |
    | `sched_bom_operation_resource_req`, `sched_work_order_operation_resource_req` | A quantity falls outside the `u32` range, or a line specifies an unknown phase or assignment policy. A running operation lacks a primary requirement. |
    | `sched_bom_operation_req_capability`, `sched_work_order_operation_req_capability` | A requirement filters by capability but selects a specific resource. |

    An invalid execution unit (`production_execution_operation.uom_id`), conversion rate (`unit_of_measure.conversion_rate`) or completed quantity (`production_execution_operation.completed_quantity`) counts as a configuration failure. A null execution unit inherits the operation unit. If the extractor cannot decode the remaining quantity, the run fails. If an unstarted operation lacks a primary requirement, `schedule()` rejects the snapshot. A work center without a resource or group fails the run when the extractor needs the fallback in point 2.

    `Extracted.ejected_orders` holds ejected orders outside the snapshot. None of their operations, locks, precedence edges or material inputs reach `sched-core`. The rule in point 5 that a locked operation never becomes `Unscheduled` does not apply to ejected orders. `Extracted.work_order_inputs` retains their work order inputs. `Extracted.ejected_supplies` maps each waiting operation to the durable keys of its ejected supplies.

    `persist()` writes the ejected orders and engine results in one transaction. In each table, the ejected rows follow the engine results in order of `durable_key` then `line_number`. `PersistSummary` includes these rows in its counts.

    * One `sched_order` row keeps the usual order values, including the captured inputs for a work order.
    * Each operation that otherwise qualifies for the snapshot gets a `sched_operation_schedule` row with `status = 'unscheduled'` and `status_reason = 'invalid_data'`. Both `scheduled_start_at` and `scheduled_end_at` are null. `setup_s`, `run_s` and `late_s` are zero. The order contributes no booking or load rows.
    * Each independent fault gets a `sched_exception_message` row with `exception_type = 'invalid_data'` and null `occur_at`. Its `operation_schedule_id` points to the faulty operation. The extractor reports each header fault once, on the first open operation by `line_number` that qualifies for the snapshot. The reason names the table, column, original value and rule. It includes the line number for a requirement.
    * Each running operation gets one extra `invalid_data` message after its faults, even if the operation itself has none. The message uses the same resource selection as `running::lock` and leaves `resource_id` null if it finds no resource. It names the actual or default resource by durable key when possible. It explains that the schedule holds no resource for the running operation.

## 3. Core Domain Model, Time Representation & Locked Rust Types

### 3.1 Exact Integer-Second Time Model & Pre-Expanded UTC Inputs

* **`SchedTime(i64)`:** Exact integer seconds offset from `snapshot_at` (`SchedTime(0) == snapshot_at`).

* **Timezone-Free `sched-core` (DST Handled in `wamn-sched` / PostgreSQL):**

  * `shift_calendar_window` supports both factory conventions via mutually exclusive columns:

    * **Wall-clock (default, 7h/9h on DST nights):** `start_time` + `end_time` (where `end_time <= start_time` means `end_time` falls on `local_date + 1 day`).

    * **Fixed elapsed duration (8h/8h on DST nights):** `start_time` + `duration_s` (1 to 86400 seconds).

  * `wamn-sched` expands `shift_calendar_window` + `shift_calendar_exception` (applying `downtime > overtime > base shift`) in `mrp_planning_control.planning_timezone` via PostgreSQL `AT TIME ZONE` into sorted, coalesced, non-overlapping UTC availability intervals `[start_at, end_at)` over `[0, horizon_end_at]`, plus pre-expanded `SiteDayTable` entries and local-day/week `LoadBucketDef` UTC intervals.

* **Self-Contained `apply_lag` & `invert_lag`:**

  * `EdgeLag::WallSeconds(u64)`:

    * Forward: `pred_end_at + lag_s` (if `> horizon_end_at`, yields `None` $\to$ `NoFitInHorizon`).

    * Inverse: `Some(succ_start_at - lag_s)` if `succ_start_at - lag_s >= 0`, else `None`. The result is the largest feasible predecessor end only when `succ_start_at <= horizon_end_at`. Example: with horizon 10 and lag 5, `succ_start_at = 11` gives 6, but the forward lag of 6 is past the horizon.

  * `EdgeLag::WorkingDays { site_day_table_id, days }` over sorted, non-overlapping half-open `SiteWorkingDay { day_start_at, day_end_at, cutoff_at }` entries. Each `SiteWorkingDay` satisfies `day_start_at <= cutoff_at <= day_end_at`.

    * **Forward `apply_working_days_lag(pred_end_at, days) -> Option<SchedTime>`:**

      * `days == 0`: find the first index `idx` with `day_end_at > pred_end_at` (first working day on or after `pred_end_at`); return `Some(max(pred_end_at, table[idx].cutoff_at))`.

      * `days >= 1`: find the first index `idx` with `day_start_at > pred_end_at` (first working day strictly after `pred_end_at`), then `target = idx + (days - 1)`; return `Some(max(pred_end_at, table[target].cutoff_at))`. (From Saturday overtime with `days = 1`, `idx` is Monday and `target` is Monday, matching `mrp-core`.)

      * If `idx` or `target` exceeds `table.len()`, return `None` (marking the successor operation `Unscheduled(NoFitInHorizon)` rather than failing the whole run).

    * **Inverse `invert_working_days_lag(succ_start_at, days) -> Option<SchedTime>`** (used by backward CRP and `latest_finish_at`):

      * Find the largest index `k_max` with `table[k_max].cutoff_at <= succ_start_at` (if none, return `None`).

      * `days == 0`: let `t = min(succ_start_at, table[k_max].day_end_at - 1)`; return `Some(t)` if `t >= 0`, else `None`.

      * `days >= 1`: let `k_next = k_max.checked_sub(days - 1)?`; let `t = min(succ_start_at, table[k_next].day_start_at - 1)`; return `Some(t)` if `t >= 0`, else `None`.

    * **Handling `None` from `invert_lag`:** When `invert_lag` returns `None` (meaning no finish time `t >= 0` can satisfy the successor), clamp that edge's target to `SchedTime(0)`. Thus `latest_finish_at` becomes the earlier of `order.due_at` and `SchedTime(0)` (and `latest_start_at = SchedTime(0)`), any scheduled operation with `end_at > latest_finish_at` has `late_s = end_at - latest_finish_at`, and backward placement falls back to the Pass 1 forward window.

* **`earliest_allowed_start(op)`:**
  

  $$
  \max\!\Big(0,\; \text{order.earliest\_start\_at},\; \text{op.external\_material\_ready\_at},\; \max_{p \in \text{preds}(op)} \text{apply\_lag}(p.\text{end\_at},\; \text{edge.lag})\Big)
  $$

### 3.2 Durations, `InProgress` Remaining Work & `SetupFrom` Lookup

* `base_setup_s` defaults to `0`.

* Operation run duration is `RunDuration::FixedSeconds(u64)` or `RunDuration::RatePerHour(Decimal)` (`> 0` whenever `remaining_qty > 0`).

* Single-round checked ceiling run duration using the `efficiency_factor` of the operation's mandatory primary resource. For a `Group` primary, this is the member that holds the operation (§4.3 step 2, §4.4 step 4). The baseline uses the `efficiency_factor` of each candidate member (§4.3 step 3). For an unscheduled group operation, it is the first member by `durable_key`, or efficiency `1` when the group has no member:
  

  $$
  \text{run\_s} = \left\lceil \frac{\text{remaining\_qty} \times 3600}{\text{run\_rate\_per\_hour} \times \text{efficiency\_factor}} \right\rceil
  $$

* **Digit Limits:** `RatePerHour` has at most 6 decimal places and `efficiency_factor` has at most 4. Trailing zeros do not count. The limit on the rate also applies when `remaining_qty` is 0. Validation rejects more digits with `SchedError::is_invalid_duration`. An `is_invalid_duration` from a run duration names the order and the operation by `durable_key`. One from an efficiency factor names the resource by `durable_key`.

* **`InProgress` Remaining Work Formula (shared by scheduler and Check 6):**

  * `wamn-sched` pre-computes `elapsed_setup_s` and `elapsed_run_s` over `[actual_started_at, snapshot_at)` so `sched-core` needs no calendar data before `0`:

    * `rem_setup_s = if setup_complete { 0 } else { base_setup_s.saturating_sub(elapsed_setup_s) }`.

    * `rem_run_s`: for `FixedSeconds(total_s)` $\to$ `total_s.saturating_sub(elapsed_run_s)`; for `RatePerHour(rate)` $\to$ single-round ceiling over `remaining_qty` (already `max(0, qty - completed_qty)` from the snapshot; full `qty` when `completed_qty == 0`). The efficiency is the `efficiency_factor` of the assigned resource.

  * An `InProgress` row reports `setup_s = rem_setup_s` and `run_s = rem_run_s`. A `FrozenSchedule` row reports the total seconds booked for each phase, including work before `0`.

* **Flattened Per-Resource `SetupMatrix` & `SetupFrom` Lookup Order:**

  * `SetupFrom` is `Family(ExtKey)` | `NoPriorSetup` | `Any`.

  * Resolution for `(prev_family: Option<&ExtKey>, curr_family: &ExtKey)`:

    1. `prev == Some(curr)` $\to$ exact `(Family(curr), curr)` row if present, else **`0`**.

    2. `prev == Some(p)` (`p != curr`) $\to$ `(Family(p), curr)` $\to$ `(Any, curr)` $\to$ `op.base_setup_s`.

    3. `prev == None` $\to$ `(NoPriorSetup, curr)` $\to$ `(Any, curr)` $\to$ `op.base_setup_s`.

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
    pub start_at: SchedTime,
    pub end_at: SchedTime, // strictly > start_at
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum OrderRef {
    WorkOrder(ExtKey),
    FirmPlannedOrder(ExtKey),
    PlannedOrder(ExtKey),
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
pub enum PriorityPolicy {
    DueDate,
    PriorityDueDate,
    CriticalRatio,
    SetupAwareDueDate { lookahead_s: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleConfig {
    pub capacity_mode: CapacityMode,
    pub direction: Direction,
    pub material_mode: MaterialConstraintMode,
    pub priority_policy: PriorityPolicy,
    pub horizon_end_at: SchedTime, // strictly > 0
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
pub enum AssignmentPolicy { SameResource, AnyQualifiedPerSegment }

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum SetupFrom {
    Family(ExtKey),
    NoPriorSetup,
    Any,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum LoadTarget {
    Resource(ExtKey),
    Group {
        group_id: ExtKey,
        required_capabilities: Vec<ExtKey>, // sorted, deduplicated
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreExpandedCalendar {
    pub calendar_id: ExtKey,
    pub intervals: Vec<TimeInterval>, // sorted, non-overlapping, end_at > start_at, within [0, horizon_end_at]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteWorkingDay {
    pub day_start_at: SchedTime,
    pub day_end_at: SchedTime,
    pub cutoff_at: SchedTime,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteDayTable {
    pub id: ExtKey,
    pub working_days: Vec<SiteWorkingDay>, // sorted by day_start_at, non-overlapping
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadBucketDef {
    pub bucket_id: ExtKey, // unique
    pub start_at: SchedTime, // (start_at, end_at) unique across load_buckets
    pub end_at: SchedTime, // strictly > start_at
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
    pub effective_at: Option<SchedTime>,
    pub expiration_at: Option<SchedTime>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupMatrixEntry {
    pub resource_id: ExtKey,
    pub from: SetupFrom,
    pub to_family_id: ExtKey,
    pub setup_s: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResourceSelector {
    Specific(ExtKey),
    Group {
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
    pub assignment_policy: AssignmentPolicy,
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
pub struct LockedBooking {
    pub req_line_number: i32,
    pub resource_id: ExtKey,
    pub phase: BookingPhase,
    pub quantity: u32,
    pub start_at: SchedTime,
    pub end_at: SchedTime,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockedAssignment {
    pub req_line_number: i32,
    pub resource_id: ExtKey,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LockedState {
    InProgress {
        actual_started_at: SchedTime,
        setup_complete: bool,
        elapsed_setup_s: u64,
        elapsed_run_s: u64,
        assignments: Vec<LockedAssignment>,
    },
    FrozenSchedule {
        start_at: SchedTime,
        end_at: SchedTime, // must be > 0, == max(bookings.end_at)
        bookings: Vec<LockedBooking>, // non-empty; start_at == min(bookings.start_at)
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedOperation {
    pub op_id: ExtKey,
    pub durable_key: String,
    pub line_number: i32,
    pub remaining_qty: Decimal,
    pub run_duration: RunDuration,
    pub base_setup_s: u64,
    pub setup_family_id: Option<ExtKey>,
    pub queue_s: u64,
    pub move_s: u64,
    pub wait_s: u64,
    pub setup_interruptible: bool,
    pub run_interruptible: bool,
    pub prior_planned_start_at: Option<SchedTime>,
    pub material_status: MaterialStatus,
    pub requirements: Vec<ResourceRequirement>,
    pub lock: Option<LockedState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedOrder {
    pub order_ref: OrderRef,
    pub durable_key: String,
    pub site_location_id: ExtKey,
    pub item_id: ExtKey,
    pub quantity: Decimal,
    pub priority: i32,
    pub earliest_start_at: Option<SchedTime>,
    pub due_at: SchedTime,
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
pub enum OperationScheduleStatus { Scheduled, Locked, Unscheduled }

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ExceptionType {
    PastDueStart,
    InsufficientLeadTime,
    MaterialDelayed,
    MaterialUnavailable,
    PredecessorDelayed,
    PredecessorUnscheduled,
    CapacityConstrained,
    LockedOverlap,
    LockedPrecedenceViolation,
    LockedMaterialViolation,
    LockedCapabilityViolation,
    LockedLate,
    NoQualifiedResource,
    NoFitInHorizon,
    CapacityOverload,
    LateFinish,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledOperation {
    pub op_key: OpKey,
    pub scheduled_start_at: Option<SchedTime>,
    pub scheduled_end_at: Option<SchedTime>,
    pub setup_s: u64,
    pub run_s: u64,
    pub late_s: u64, // max(0, scheduled_end_at - latest_finish_at)
    pub status: OperationScheduleStatus,
    pub status_reason: Option<ExceptionType>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceBooking {
    pub op_key: OpKey,
    pub req_line_number: i32,
    pub target: LoadTarget,
    pub phase: BookingPhase,
    pub quantity: u32,
    pub start_at: SchedTime,
    pub end_at: SchedTime,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceLoadBucket {
    pub target: LoadTarget,
    pub bucket_id: ExtKey,
    pub bucket_start_at: SchedTime,
    pub bucket_end_at: SchedTime,
    pub capacity_s: u64,
    pub load_s: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedExceptionMessage {
    pub exception_type: ExceptionType,
    pub order_ref: Option<OrderRef>,
    pub op_key: Option<OpKey>,
    pub target: Option<LoadTarget>,
    pub occur_at: Option<SchedTime>,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulingResult {
    pub operations: Vec<ScheduledOperation>,
    pub bookings: Vec<ResourceBooking>,
    pub load_buckets: Vec<ResourceLoadBucket>,
    pub exceptions: Vec<SchedExceptionMessage>,
}
```

Fields that each `ExceptionType` fills in `SchedExceptionMessage` (`reason` is always a fixed English sentence for its type, with numbers and `durable_key` values only, never an `ExtKey` value):

| `ExceptionType` | `order_ref` | `op_key` | `target` | `occur_at` |
| ----- | ----- | ----- | ----- | ----- |
| `PastDueStart` | order | operation | `None` | `prior_planned_start_at` |
| `InsufficientLeadTime`, `MaterialDelayed`, `PredecessorDelayed` | order | operation | `None` | `scheduled_end_at` |
| `MaterialUnavailable`, `PredecessorUnscheduled`, `NoFitInHorizon` | order | operation | `None` | `None` |
| `NoQualifiedResource` | order | operation | `Group` target of the primary requirement | `None` |
| `LateFinish` | order | final operation of the order | `None` | `scheduled_end_at` |
| `CapacityOverload` | `None` | `None` | target of the load row | `bucket_start_at` |
| `CapacityConstrained` | order | operation | `None` | `scheduled_end_at` |
| `LockedOverlap` | order | locked operation | `Resource` target on which the bookings overlap | start of the first overlap at or after `0` |
| `LockedPrecedenceViolation` | order | locked operation | `None` | `scheduled_start_at` |
| `LockedMaterialViolation` | order | locked operation | `None` | `scheduled_start_at` |
| `LockedLate` | order | locked operation | `None` | `scheduled_end_at` |
| `LockedCapabilityViolation` | Milestone 5 defines this | | | |

### 3.4 UUID-Independent Canonical Result Sort Orders

Define three deterministic sort projections strictly over `durable_key`s (never raw `ExtKey` UUIDs):

* `order_sort_key(order_ref)` = `order.durable_key`

* `op_sort_key(op_key)` = `(order.durable_key, op.line_number, op.durable_key)`

* `target_sort_key(target)`:

  * `LoadTarget::Resource(id)` $\to$ `(0u8, resource[id].durable_key, vec![])`

  * `LoadTarget::Group { group_id, required_capabilities }` $\to$ `(1u8, group[group_id].durable_key, sorted_cap_durable_keys)`

Canonical output ordering:

* **`operations`:** `op_sort_key(op.op_key)`

* **`bookings`:** `(op_sort_key(b.op_key), b.start_at, b.end_at, b.req_line_number, target_sort_key(b.target), b.phase)`

* **`load_buckets`:** `(target_sort_key(l.target), l.bucket_start_at, l.bucket_end_at)`

* **`exceptions`:** `(e.exception_type, e.op_key.map(op_sort_key), e.order_ref.map(order_sort_key), e.target.as_ref().map(target_sort_key), e.occur_at, e.reason)`

## 4. Scheduling Algorithms & Independent Verifier (`sched-core`)

### 4.1 Validation & Precedence DAG

1. Validate pre-expanded intervals (sorted, non-overlapping, `end_at > start_at`, within `[0, horizon_end_at]`), `day_start_at <= cutoff_at <= day_end_at` for every `SiteWorkingDay`, unique `load_buckets` `(start_at, end_at)` and `bucket_id`, `efficiency_factor > 0`, `RunDuration` positivity, **exactly one `is_primary = true` (`quantity == 1`) requirement per operation**, unique `req.line_number` per operation, `FrozenSchedule` (`!bookings.is_empty()`, `end_at > 0`, `start_at == min(bookings.start_at)`, `end_at == max(bookings.end_at)`), valid `LockedAssignment`/`LockedBooking` requirement references, keys unique per type, and milestone support checks (`SchedError::is_unsupported_feature`).

   * **Keys per type (`SchedError::is_duplicate_key`):** `order_ref` and `durable_key` are unique among orders. `op_id`, `durable_key` and `line_number` are unique inside their order. For resources, groups and capabilities, `id` and `durable_key` are unique inside their own collection. Two types can use the same key, and so can operations of two orders.

   * A `ResourceGroup` that lists one member twice is rejected (`SchedError::is_duplicate_key`).

   * **Checks on a lock:** A locked booking or assignment names the requirement line of the primary and a known resource, else `SchedError::is_missing_reference`. The locked resource is the `Specific` resource or a member of the `Group`, else `SchedError::is_invalid_snapshot`. An `InProgress` lock has exactly one assignment and `actual_started_at <= 0`. The bookings of a `FrozenSchedule` have `quantity == 1`, use one resource, have `end_at > start_at`, and do not overlap each other. A fault in these points is `SchedError::is_invalid_snapshot`.

   * **Horizon check.** A locked operation that does not finish by `horizon_end_at` is `SchedError::is_invalid_snapshot` (§2 decision 5). This check needs the remaining work, so it runs after all other checks, in canonical order of the operations.

   * **Checks in Finite mode:** `Direction::Backward`, `PriorityPolicy::SetupAwareDueDate` and a `setup_matrix` with rows are `SchedError::is_unsupported_feature`. Infinite mode ignores the policy and the matrix.

   * **Order of the checks:** capacity mode, horizon, keys, time ranges, resources and groups, `line_number` of operations, operations in canonical order, references of explicit edges, routing lag arithmetic, cycles, then the horizon of the locks. Inside one operation: run duration, requirement structure, milestone support, the selector reference, then the lock. The first failed check decides the error.

2. Compile intra-order `line_number` chains (`lag = WallSeconds(pred.wait_s + pred.move_s + succ.queue_s)`) + inter-order `PrecedenceEdge`s into one DAG; reject cycles via Kahn's algorithm with a readable path (`SchedError::is_precedence_cycle`).

   * Duplicate `PrecedenceEdge`s are kept, each with its lag. An explicit edge between two operations of one order adds a constraint to the routing chain. An edge from an operation to itself is a cycle.

3. In both capacity modes, check for overlapping bookings of two locked operations on one resource at any $t \ge 0$. Emit one `LockedOverlap` for each locked operation and each resource on which it overlaps another one.

### 4.2 Intra-Operation Placement (Setup $\to$ Run)

* Setup runs first; run starts at the earliest feasible instant `>= setup_end_at`. Run may start in a later availability interval than setup when setup ends at a shift boundary, run is non-interruptible and cannot fit in the remaining shift tail, or a `RunOnly` resource opens later.

* **Calendar-Gap-Only Splitting:** When `*_interruptible = true`, the phase pauses across shift breaks and calendar downtime only (never around another operation's booking on the same resource). Every calendar-open second in `[phase_start_at, phase_end_at)` must be covered by the operation's own bookings (zero unforced idle time).

* When `*_interruptible = false`: the phase must occupy a single contiguous segment of exact length `duration`.

* A phase of 0 seconds has no booking. An operation with zero setup and zero run has no booking and `start_at == end_at`.

* **Forward placement from `t`:** Place setup at the earliest feasible instant `>= t`. Then place run at the earliest feasible instant `>= setup_end_at` (`>= t` when setup is 0 seconds).

* **Backward placement from a target `t`:**

  1. Place run as late as possible with `run_end_at <= t`.

  2. Place setup as late as possible with `setup_end_at <= run_start_at`.

  3. If setup is longer than 0 seconds, place run again, forward from `setup_end_at`, so that run starts at the earliest feasible instant. With zero setup, run stays at the placement of step 1.

### 4.3 Tier 1 — Infinite-Capacity CRP (`CapacityMode::Infinite`)

1. Place `LockedState` operations at their fixed schedules, in both capacity modes. Their `status` is `Locked`:

   * **`FrozenSchedule`:** Start, end and bookings are exactly as given.

   * **`InProgress`:** `scheduled_start_at = actual_started_at`. Place the remaining setup from `0` and then the remaining run from the end of setup (§3.2). An interruptible phase uses the calendar of the assigned resource. A phase that cannot be interrupted uses wall-clock time. `scheduled_end_at` is the end of the last booking, or `0` if no work remains.

   * Every locked booking has `target = LoadTarget::Resource(resource_id)`, also when the primary is a `Group`.

   * In every baseline, a locked operation keeps its locked start and end. Step 2 gives the one exception.

   * Emit `LockedPrecedenceViolation` if the lock starts before `apply_lag` of a direct predecessor, if `apply_lag` returns `None`, or if a direct predecessor is `Unscheduled`. When `MaterialConstraintMode::On`, emit `LockedMaterialViolation` if the status is `UnknownBlocked` or `ReadyAt(t)` with `t > scheduled_start_at`. A lock gets at most one exception of each of these two types. `LockedCapabilityViolation` arrives in Milestone 5.

2. **Pass 1 (Forward topological pass — always executed):** Compute each unlocked operation's earliest feasible window `[ef_start_at, ef_end_at)` using `base_setup_s` (never setup matrices) and `earliest_allowed_start(op)`. When `MaterialConstraintMode::On`, also compute a parallel unconstrained forward finish `unconstrained_finish_at` (ignoring `external_material_ready_at` and `UnknownBlocked`) so step 5 can separate `InsufficientLeadTime` from `MaterialDelayed`. When `MaterialConstraintMode::Off` and the snapshot has no lock, `unconstrained_finish_at` equals `ef_end_at`. In this parallel pass, a locked operation counts with the earlier of its locked end and its `latest_finish_at` (step 3), so that a late lock does not turn the delay of its successors into `InsufficientLeadTime`:

   * Emit exactly one `PastDueStart` for each unlocked op with `prior_planned_start_at < 0`, scheduled or not.

   * If any direct predecessor is `Unscheduled`, mark the unlocked op `Unscheduled(PredecessorUnscheduled)` (stopping at any locked op). Else if `MaterialConstraintMode::On` and `material_status == UnknownBlocked`, mark `Unscheduled(MaterialUnavailable)`. Else if the primary is a `Group` whose group has no member or whose member calendars are all empty, mark `Unscheduled(NoQualifiedResource)`. Else if `apply_lag` exceeds `SiteDayTable` or placement exceeds `horizon_end_at`, mark `Unscheduled(NoFitInHorizon)`. The first reason that applies in this order is the `status_reason`, and the operation gets exactly one exception of that type.

   * **`Specific(resource_id)` primary:** Project onto `resource_id`'s calendar using `resource.efficiency_factor`; emit `ResourceBooking` with `target = LoadTarget::Resource(resource_id)`.

   * **`Group { group_id, required_capabilities }` primary:** Place the operation whole, setup and run, on one qualified member. Emit `ResourceBooking` with `target = LoadTarget::Group { group_id, required_capabilities }`. The result does not name the member.

     * Place the operation on each member's own calendar, with the run seconds of that member's `efficiency_factor`. Choose the member with the earliest end, then the earliest start, then the smallest `durable_key`.

     * Step 4 uses the member that this pass chose. Step 3 uses every candidate member. The parallel pass without material constraints chooses its own member in the same way.

     * Use the order of the reasons above. If the group has no member, or every member calendar is empty, the reason is `NoQualifiedResource`. If members have open time but none can hold the operation, the reason is `NoFitInHorizon`.

3. **Backward Unconstrained Baseline (`latest_finish_at` & `latest_start_at`):** Walk reverse topological order across intra-order and inter-order edges. For each operation, compute `latest_finish_at = min(order.due_at, min_{s in scheduled_direct_succs} invert_lag(s.latest_start_at, edge.lag).unwrap_or(SchedTime(0)))` (always bounding by `order.due_at` even when scheduled successors exist), and place its duration backward from `latest_finish_at` on its primary calendar to obtain `latest_start_at` (clamped to `SchedTime(0)` if no backward placement fits at `>= 0`).

   * For a `Group` primary, every qualified member with a calendar that is not empty is a candidate. Place the operation backward from `latest_finish_at` on each candidate, with the calendar and the run seconds of that candidate. `latest_start_at` is the latest start over all candidates. If no candidate fits, `latest_start_at` is `SchedTime(0)`.

   * A locked operation gets `latest_finish_at` from the same formula. Its `latest_start_at` is its locked start. A locked successor counts in the minimum like a scheduled one.

4. **Pass 2 (`Direction::Backward` only — reverse topological pass):** Walk scheduled unlocked operations in reverse topological order. Compute `target_end_at = min(latest_finish_at, horizon_end_at, min_{s in scheduled_direct_succs} invert_lag(s.start_at, edge.lag).unwrap_or(SchedTime(0)))`. The backward pass never unschedules an operation that the forward pass placed:

   * If `ef_end_at <= target_end_at`, place backward ending at `<= target_end_at` (§4.2). If the backward placement does not fit, starts before `ef_start_at`, or breaks the forward lag toward a scheduled direct successor, retain the Pass 1 forward window.

   * If `ef_end_at > target_end_at`, retain the Pass 1 forward window `[ef_start_at, ef_end_at)`. An operation that is already late in Pass 1 keeps its late window. The backward pass never creates or increases `late_s`.

5. **Lateness, Exceptions & Load Buckets:**

   * Set `late_s = max(0, end_at - latest_finish_at)`.

   * The final operation of an order is the one with the highest `line_number`. When it has an end time (status `Scheduled` or `Locked`) and `end_at > order.due_at`, emit exactly one `LateFinish` for it. For any scheduled op with `end_at > latest_finish_at`, emit: `InsufficientLeadTime` if `unconstrained_finish_at > latest_finish_at`, else `MaterialDelayed` if caused by this op's own `external_material_ready_at`, else `PredecessorDelayed`. If the parallel pass without material constraints cannot place the op, the `InsufficientLeadTime` test is false. The op's own `external_material_ready_at` is the cause if it is later than every other term of `earliest_allowed_start(op)`. Root causes use the forward-pass finish times of predecessors. `status`, `late_s` and `status_reason` of an operation are the same in `Forward` and `Backward`.

   * For a locked op with `end_at > latest_finish_at`, set `status_reason` to `LockedLate` and emit one `LockedLate`. A locked op has no other `status_reason`. It never gets `PastDueStart`.

   * Aggregate booked seconds per `(LoadTarget, LoadBucketDef)` (a booking counts only from `0`, and capacity is the open seconds of the resource for `Resource` and the sum of the open seconds of the eligible members for `Group`), emitting `ResourceLoadBucket` rows and `CapacityOverload` exceptions (with `target = Some(bucket.target)`) wherever `load_s > capacity_s`. An overload is reported when the booked seconds of one target in one bucket exceed its capacity. Overlap inside a bucket is not reported. The rows of a resource and the rows of a group that contains it are separate totals.

### 4.4 Tier 2 — Finite-Capacity Heuristic Scheduling (`CapacityMode::Finite`)

1. **Reserve time for work in progress and frozen operations.** Each resource holds one booking at a time for $t \ge 0$. Place `LockedState` operations first (§4.3 step 1). Each locked operation occupies its resource over its window `[max(scheduled_start_at, 0), scheduled_end_at)`, also between its bookings. Only `LockedOverlap` compares two locks by their bookings. Locked ops are never unscheduled. Milestone 4 also updates `last_setup_family` on primary resources.

2. **Unscheduled Propagation:** The reasons and their order are those of §4.3 step 2. When `MaterialConstraintMode::On`, mark any unlocked `UnknownBlocked` op `Unscheduled(MaterialUnavailable)`. Whenever a direct predecessor is `Unscheduled`, mark unlocked successors `Unscheduled(PredecessorUnscheduled)`, which is the first reason in the order. This stops at a locked operation, and the successors of a lock stay schedulable.

3. **Infinite-Capacity Forward & Backward Baselines (for Root-Cause Attribution):** These are the values of Tier 1 for the same snapshot, also for a `Group` primary. A locked operation keeps its locked start and end, with the one exception of §4.3 step 2 for `unconstrained_finish_at`.

   * Forward unconstrained baseline (`unconstrained_finish_at`, no material constraint) and forward material-constrained baseline (`material_only_finish_at`).

   * Backward unconstrained baseline from `order.due_at` across both intra-order and inter-order edges using `invert_lag` (same formula as §4.3 step 3, clamping `None` to `SchedTime(0)`) to compute each operation's **`latest_finish_at`**.

4. **Forward Placement (`Direction::Forward`):**

   * **Ready list:** An op is ready when it has no lock, is not marked `Unscheduled`, and every direct predecessor has an end time. One list holds the ready ops of all orders. Pick one, place it, then add the successors that became ready. A ready op with zero setup and zero run is placed at once at `earliest_allowed_start(op)`, with no booking, before the next pick.

   * **Pick order by `PriorityPolicy` (the lowest key is first):**

     * `DueDate`: `order.due_at`.

     * `PriorityDueDate`: `order.priority`, then `order.due_at`.

     * `CriticalRatio`: `order.due_at` divided by the work left. The work left is the setup plus run seconds of this op and of all later ops of the same order. A `Group` primary uses its first member by `durable_key` for this sum. A locked later op counts with its remaining work, and a `FrozenSchedule` with the seconds of its bookings. The sum stops at `u64::MAX`. The ratio is computed once before the first pick. Two ratios are compared by exact `i128` cross-multiplication.

     * Equal keys of every policy are decided by `order.due_at`, then by `op_sort_key`.

     * `SetupAwareDueDate { lookahead_s }` arrives in Milestone 4.

   * **Placement on one resource:** Find the earliest `t >= earliest_allowed_start(op)` for which the forward placement of §4.2 from `t`, on the calendar of the resource, gives a window that ends by `horizon_end_at` and overlaps no existing booking of that resource. A free gap before an existing booking is usable. A phase pauses only at a calendar gap, never around another booking. A placed op holds its resource from its start to its end, also in open time between its setup and its run. A lock holds its window in the same way. Example: a machine is open in `[0, 20)`, and a `FrozenSchedule` has setup `[0, 2)` and run `[5, 8)`. A new operation of 3 seconds runs in `[8, 11)`, not in `[2, 5)`.

   * **`Group` primary:** Try each member whose calendar is not empty. Choose the earliest end, then the earliest start, then the smallest `durable_key`. The bookings name the member: `target = LoadTarget::Resource(member)`. `run_s` uses the efficiency of that member. If the group has no member, or every member calendar is empty, the reason is `NoQualifiedResource`. If no member fits, the reason is `NoFitInHorizon`.

   * **Milestone 5:** Starting at `earliest_allowed_start(op)`, intersect free intervals across primary + secondary requirements (`SetupOnly`, `RunOnly`, `SetupAndRun`, `setup_interruptible`, `run_interruptible`, calendar-gap-only splitting, `SameResource` vs. `AnyQualifiedPerSegment`, capability windows). If `apply_lag` exceeds `SiteDayTable` or no window fits before `horizon_end_at`, mark `Unscheduled(NoFitInHorizon | NoQualifiedResource)` and propagate `PredecessorUnscheduled` to unlocked successors.

   * **Per-Operation Lateness & Root-Cause Attribution:** Set `late_s = max(0, end_at - latest_finish_at)`. Emit `PastDueStart` when `lock.is_none()` and `prior_planned_start_at < 0`. For a locked op with `end_at > latest_finish_at`, emit `LockedLate` (§4.3 step 5). For any unlocked op with `end_at > latest_finish_at`:

     1. `unconstrained_finish_at > latest_finish_at` $\to$ `InsufficientLeadTime`.

     2. `material_only_finish_at > latest_finish_at` $\to$ `MaterialDelayed` (if caused by this op's own `external_material_ready_at`) else `PredecessorDelayed`.

     3. Finite `end_at > latest_finish_at` while `material_only_finish_at <= latest_finish_at` $\to$ `CapacityConstrained` (if this op waited on its own busy resources past its finite `ready_at`) else `PredecessorDelayed`. The finite `ready_at` is `earliest_allowed_start(op)` in the finite schedule. The op waited if its window differs from the window that it gets from `ready_at` with no booking on any candidate. Also emit `LateFinish` on the order's final operation, locked or not, whenever `end_at > due_at`.

   * Load rows and `CapacityOverload` use the sums of §4.3 step 5, by the target of each booking.

5. **Two-Pass Backward Finite Scheduling (`Direction::Backward`):**

   * **Pass 1 (Backward Sequence & Feasibility):** Walk reverse topological order placing each unlocked op backward from `min(due_at, min_{s in scheduled_direct_succs} invert_lag(s.start_at, edge.lag).unwrap_or(SchedTime(0)))` using setup upper bound `max(op.base_setup_s, max matrix entry where to_family == op.setup_family)`. Flip chains hitting `earliest_allowed_start` forward from `earliest_allowed_start`. Record per-resource sequences $(o_1, \dots, o_k)$ for every resource.

   * **Pass 2 (Exact Setup — Phase 2a Before Phase 2b):**

     * **Phase 2a — Late or flipped chains (`end_at > due_at`) FIRST:** Left-shift forward in topological order over the fixed Pass 1 sequence using exact changeover durations.

     * **Phase 2b — On-time chains (`end_at <= due_at`) SECOND:** Right-shift in reverse topological order as close as possible to `min(due_at, min_succ_target, next_on_resource_start)` while maintaining `start_at >= earliest_allowed_start`.

     * **Testable Optimality Claim:** No unlocked on-time operation can shift later without violating `due_at`, a precedence edge, the next operation on a shared resource, or resource availability (calendars, capability windows, group capacity); no unlocked late operation can shift earlier without violating `earliest_allowed_start`, a predecessor, the previous operation on a shared resource, or resource availability.

### 4.5 Independent Schedule Verifier (`verify_schedule`)

`verify_schedule(&SchedulingSnapshot, &SchedulingResult) -> Result<(), SchedError>` checks emitted bookings directly against raw snapshot intervals and raw `SetupMatrix` rows:

| Check | `CapacityMode::Infinite` (Tier 1) | `CapacityMode::Finite` (Tier 2) |
| ----- | ----- | ----- |
| **1a. Sweep-Line Concurrency** | Skipped (overload allowed; verify `ResourceLoadBucket` sums & `CapacityOverload` iff `load_s > capacity_s`). | Required for every `Resource` at $t \ge 0$: wherever two bookings of two operations overlap on one resource, assert that both are locked and that each has `LockedOverlap` for that resource. No booking of another operation lies inside `[scheduled_start_at, scheduled_end_at)` of a scheduled unlocked operation on its resource. No booking of an unlocked operation lies inside `[max(scheduled_start_at, 0), scheduled_end_at)` of a locked operation on its resource. Each case is `is_concurrency_violation`. |
| **1b. Calendar & No-Idle** | Unlocked `Specific` segments inside resource calendar, unlocked `Group` operations whole on one qualified member, future `[max(start_at, 0), end_at)` of interruptible `InProgress` locks inside calendar; every calendar-open second in `[phase_start_at, phase_end_at)` is covered by the operation's own bookings (zero unforced idle time, calendar-gap-only splitting); single contiguous segment for non-interruptible phases; run starts at the earliest feasible instant after setup (§4.2). A scheduled group operation passes if one member satisfies three conditions together. Every booking lies in that member's calendar. The placement checks of §4.2 hold on that calendar. `run_s` equals the formula with that member's efficiency. Exempts `FrozenSchedule`, `< 0` prefixes, and non-interruptible `InProgress` wall-clock remainders. | Same as Infinite, but all Tier 2 bookings are `LoadTarget::Resource`. Every booking of a group operation names one resource, and that resource is a member of the group. The three conditions hold for that member. |
| **2. Capability & Assignment Policy** | Unlocked `Specific` / `Group` segments covered by active `ResourceCapabilityWindow`s (`SameResource` uses one `resource_id`). Locked ops violating a capability window must emit `LockedCapabilityViolation`. | Same as Infinite. |
| **3. Unified Precedence** | Unlocked successors satisfy `succ.start_at >= apply_lag(pred.end_at, edge.lag)` and have no `Unscheduled` direct predecessor (else `Unscheduled(PredecessorUnscheduled)`). Unlocked scheduled operations satisfy `start_at >= max(0, order.earliest_start_at)`. Violated locks emit `LockedPrecedenceViolation`. | Same as Infinite. |
| **4. Material Constraint** | Required when `MaterialConstraintMode::On`: unlocked ops satisfy `start_at >= external_material_ready_at` and unlocked `UnknownBlocked` ops are `Unscheduled(MaterialUnavailable)`, or `Unscheduled(PredecessorUnscheduled)` if a direct predecessor is `Unscheduled`. With `Off`, no op is `Unscheduled(MaterialUnavailable)`. Violated locks emit `LockedMaterialViolation`. | Same as Infinite. |
| **5. Setup & Duration** | Unlocked ops: `setup_s == op.base_setup_s` (no matrix lookup); `run_s` equals single-round ceiling formula. An unscheduled operation reports both values too (§3.2 gives the efficiency of an unscheduled group operation). (`FrozenSchedule` & `InProgress` exempt from `base_setup_s` check.) | Before Milestone 4, same as Infinite. From Milestone 4, unlocked ops & `InProgress(setup_complete = false)`: matrix-exact `setup_s` on primary resources; `run_s` equals single-round ceiling formula. (`FrozenSchedule` & `InProgress(setup_complete = true)` exempt while still updating trailing `setup_family`.) |
| **6. Locked Operations** | Every locked op is `status == Locked`; `FrozenSchedule` matches exact `(start_at, end_at, bookings)`; `InProgress` matches `(actual_started_at, assignments)`, `setup_s == 0` if `setup_complete`, and future duration matches the §3.2 remaining-work formula using `elapsed_setup_s` / `elapsed_run_s`. Each difference is `is_lock_violation`. A lock that does not finish inside the horizon is `is_invalid_snapshot`. | Same as Infinite. |
| **7. Lateness Reports** | `LateFinish`: exactly one for the final operation of an order (highest `line_number`) when it has an end time (status `Scheduled` or `Locked`) and `scheduled_end_at > order.due_at`, none otherwise. `PastDueStart`: exactly one for each operation without a lock whose `prior_planned_start_at < 0`, scheduled or not, none otherwise. For a scheduled operation, `late_s > 0`, a `status_reason` of `InsufficientLeadTime`, `MaterialDelayed` or `PredecessorDelayed`, and exactly one exception of that type occur together or not at all. A scheduled operation has no other `status_reason`. For a locked operation, `late_s > 0`, the `status_reason` `LockedLate` and exactly one `LockedLate` occur together or not at all. A locked operation has no other `status_reason`. If a scheduled or locked operation ends after `order.due_at`, its `late_s` is at least `scheduled_end_at - order.due_at`, because `latest_finish_at` is never later than `order.due_at`. The verifier does not recompute `latest_finish_at`, the `late_s` value, or which root cause applies. | Same as Infinite, and `CapacityConstrained` is also a valid root cause of an unlocked operation (§4.4 step 4). In Infinite mode it is `is_invalid_result`. |

Rules for these checks:

* **Segmentation:** Every split of a phase into bookings with the same union is accepted, except for a `FrozenSchedule`, whose bookings match exactly. Two bookings of one operation and phase must not overlap.

* **Unscheduled operations:** `NoQualifiedResource` is valid only when the group has no member or every member calendar is empty. Each unscheduled operation has exactly one exception of the type of its `status_reason`. The verifier does not search for a placement, so it does not test that a `NoFitInHorizon` report is correct or that a start is the earliest possible.

* **Locked exceptions:** The verifier derives `LockedOverlap`, `LockedPrecedenceViolation` and `LockedMaterialViolation` from the snapshot and the reported rows. Each one that is missing, surplus or wrong is `is_missing_exception`. In Finite mode, two locks that overlap without both `LockedOverlap` exceptions are `is_concurrency_violation`.

* **Selection order.** The verifier does not check which operation was selected first or whether an operation waited.

* **Load rows:** A `ResourceLoadBucket` row exists only for a `(target, bucket)` pair with `load_s > 0`. Only the part of a booking at or after `0` counts. A booking that crosses a bucket edge counts in each bucket only for the seconds inside that bucket. Seconds outside every bucket count nowhere. Buckets can overlap, and each bucket counts on its own.

* **Overloads:** Each row with `load_s > capacity_s` has exactly one `CapacityOverload`. Other rows have none.

* **Exceptions:** An exception matches by its type and by the fields of the table in §3.3. The verifier does not test `reason`.

## 5. `wamn_sched` PostgreSQL Schema (Milestone 3 — Headless Persistence)

> **Base Schema Note:** Targets `wamn_schema_v0_101.md` + `0002_wamn_mrp.sql`. On `mrp-poc`, Milestone 3 adds a stand-in migration for `employee`, `equipment`, `production_assignment*`, and `production_execution*`. Closed engine enums use `text CHECK`; immutable `sched_run` outputs use restrictive FKs, a `BEFORE UPDATE` transition trigger on `sched_run`, and statement-level write-once guards. For `InProgress` locks, Milestone 3 will source `setup_complete` and the setup/run elapsed split from a `production_execution_event` (`setup_completed` event type, defaulting to `setup_complete = false` if absent). The extractor rounds `run_rate` down to 6 decimal places (§3.2).

`sched_run.priority_policy` and `--priority-policy` use `due_date`, `priority_due_date`, `critical_ratio` and `setup_aware_due_date`. The command defaults to `due_date`. Only `setup_aware_due_date` accepts and requires `--lookahead-s`.

```sql
CREATE TABLE sched_site_policy (
    site_location_id      uuid PRIMARY KEY,
    receiving_cutoff_time time NOT NULL DEFAULT '00:00:00',
    frozen_time_fence_s   integer NOT NULL DEFAULT 0 CHECK (frozen_time_fence_s >= 0),
    FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id)
);

-- Shift calendars: wall-clock (end_time, 7h/9h on DST) OR fixed elapsed (duration_s, 8h/8h)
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
    duration_s        integer CHECK (duration_s BETWEEN 1 AND 86400),
    CHECK ((end_time IS NULL) <> (duration_s IS NULL))
);

CREATE TABLE shift_calendar_exception (
    id                uuid PRIMARY KEY,
    shift_calendar_id uuid NOT NULL REFERENCES shift_calendar(id),
    start_at          timestamptz NOT NULL,
    end_at            timestamptz NOT NULL,
    available         boolean NOT NULL, -- Downtime overrides overtime. Both override shifts.
    reason            text,
    CHECK (end_at > start_at)
);

CREATE TABLE sched_resource (
    id                uuid PRIMARY KEY,
    site_location_id  uuid NOT NULL,
    resource_type     text NOT NULL CHECK (resource_type IN ('work_center', 'equipment', 'operator', 'tooling', 'other')),
    work_center_id    uuid REFERENCES work_center(id),
    equipment_id      uuid REFERENCES equipment(id),
    employee_id       uuid REFERENCES employee(id),
    code              text NOT NULL,
    name              text NOT NULL,
    shift_calendar_id uuid NOT NULL REFERENCES shift_calendar(id),
    efficiency_factor numeric(7, 4) NOT NULL DEFAULT 1.0000 CHECK (efficiency_factor > 0),
    active            boolean NOT NULL DEFAULT true,
    FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id),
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
    site_location_id uuid NOT NULL,
    work_center_id   uuid REFERENCES work_center(id),
    code             text NOT NULL,
    name             text NOT NULL,
    FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id),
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
    id            uuid PRIMARY KEY,
    resource_id   uuid NOT NULL REFERENCES sched_resource(id),
    capability_id uuid NOT NULL REFERENCES sched_capability(id),
    effective_at  timestamptz,
    expiration_at timestamptz,
    CHECK (expiration_at IS NULL OR effective_at IS NULL OR expiration_at > effective_at)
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
    from_type            text NOT NULL CHECK (from_type IN ('family', 'no_prior_setup', 'any')),
    from_setup_family_id uuid REFERENCES sched_setup_family(id),
    to_setup_family_id   uuid NOT NULL REFERENCES sched_setup_family(id),
    setup_s              integer NOT NULL CHECK (setup_s >= 0),
    CHECK ((resource_id IS NULL) <> (group_id IS NULL)),
    CHECK ((from_type = 'family') = (from_setup_family_id IS NOT NULL)),
    UNIQUE NULLS NOT DISTINCT (resource_id, group_id, from_type, from_setup_family_id, to_setup_family_id)
);

-- Operation scheduling extension tables (v0.101 untouched)
CREATE TABLE sched_bom_operation_policy (
    bom_operation_id    uuid PRIMARY KEY REFERENCES bom_operation(id),
    setup_family_id     uuid REFERENCES sched_setup_family(id),
    fixed_run_s         integer CHECK (fixed_run_s IS NULL OR fixed_run_s >= 0),
    setup_interruptible boolean NOT NULL DEFAULT false,
    run_interruptible   boolean NOT NULL DEFAULT true,
    queue_s             integer NOT NULL DEFAULT 0 CHECK (queue_s >= 0),
    move_s              integer NOT NULL DEFAULT 0 CHECK (move_s >= 0),
    wait_s              integer NOT NULL DEFAULT 0 CHECK (wait_s >= 0)
);

CREATE TABLE sched_bom_operation_resource_req (
    id                uuid PRIMARY KEY,
    bom_operation_id  uuid NOT NULL REFERENCES bom_operation(id),
    line_number       integer NOT NULL,
    resource_id       uuid REFERENCES sched_resource(id),
    group_id          uuid REFERENCES sched_resource_group(id),
    quantity          integer NOT NULL DEFAULT 1 CHECK (quantity >= 1),
    phase             text NOT NULL DEFAULT 'setup_and_run' CHECK (phase IN ('setup_only', 'run_only', 'setup_and_run')),
    assignment_policy text NOT NULL DEFAULT 'same_resource' CHECK (assignment_policy IN ('same_resource', 'any_qualified_per_segment')),
    is_primary        boolean NOT NULL DEFAULT false,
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
    fixed_run_s             integer CHECK (fixed_run_s IS NULL OR fixed_run_s >= 0),
    setup_interruptible     boolean NOT NULL DEFAULT false,
    run_interruptible       boolean NOT NULL DEFAULT true,
    queue_s                 integer NOT NULL DEFAULT 0 CHECK (queue_s >= 0),
    move_s                  integer NOT NULL DEFAULT 0 CHECK (move_s >= 0),
    wait_s                  integer NOT NULL DEFAULT 0 CHECK (wait_s >= 0),
    locked                  boolean NOT NULL DEFAULT false
);

CREATE TABLE sched_work_order_operation_resource_req (
    id                      uuid PRIMARY KEY,
    work_order_operation_id uuid NOT NULL REFERENCES work_order_operation(id),
    line_number             integer NOT NULL,
    resource_id             uuid REFERENCES sched_resource(id),
    group_id                uuid REFERENCES sched_resource_group(id),
    quantity                integer NOT NULL DEFAULT 1 CHECK (quantity >= 1),
    phase                   text NOT NULL DEFAULT 'setup_and_run' CHECK (phase IN ('setup_only', 'run_only', 'setup_and_run')),
    assignment_policy       text NOT NULL DEFAULT 'same_resource' CHECK (assignment_policy IN ('same_resource', 'any_qualified_per_segment')),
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
    id                        uuid PRIMARY KEY,
    mrp_run_id                uuid REFERENCES mrp_run(id),
    admission_seq             bigint NOT NULL DEFAULT 0,
    simulation                boolean NOT NULL DEFAULT false,
    status                    text NOT NULL CHECK (
                                  status IN ('running', 'failed')
                                  OR (simulation AND status = 'completed')
                                  OR (NOT simulation AND status IN ('published', 'applied', 'stale', 'superseded'))
                              ),
    engine_version            text NOT NULL,
    planning_timezone         text NOT NULL,
    capacity_mode             text NOT NULL CHECK (capacity_mode IN ('infinite', 'finite')),
    direction                 text NOT NULL CHECK (direction IN ('forward', 'backward')),
    material_mode             text NOT NULL CHECK (material_mode IN ('off', 'on')),
    priority_policy           text NOT NULL,
    lookahead_s               integer CHECK (lookahead_s IS NULL OR lookahead_s >= 0),
    fail_fast                 boolean NOT NULL DEFAULT false,
    respect_frozen_time_fence boolean NOT NULL DEFAULT true,
    snapshot_at               timestamptz NOT NULL,
    horizon_end_at            timestamptz NOT NULL,
    snapshot_uri              text,
    started_at                timestamptz NOT NULL DEFAULT now(),
    completed_at              timestamptz,
    error_message             text,
    CHECK (horizon_end_at > snapshot_at),
    CHECK (capacity_mode <> 'infinite' OR simulation)
);

CREATE TABLE sched_planning_control (
    singleton_key           boolean PRIMARY KEY DEFAULT true CHECK (singleton_key),
    authoritative_run_id    uuid,
    applied_run_id          uuid,
    next_admission_seq      bigint NOT NULL DEFAULT 0,
    published_admission_seq bigint NOT NULL DEFAULT 0,
    CONSTRAINT sched_control_auth_run_fk    FOREIGN KEY (authoritative_run_id) REFERENCES sched_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    CONSTRAINT sched_control_applied_run_fk FOREIGN KEY (applied_run_id)       REFERENCES sched_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE
);
```

### Orders and results

The results transaction writes one `sched_order` row for each snapshot order, including orders without operations, and each ejected order. The row stores the source key and the values from extraction. The `qty` column holds `SchedOrder.quantity`. Only work orders have captured inputs. The stand-in leaves `captured_updated_at` null. The same insert and row guards protect orders and the other results once the run finishes.

For a work order, the extractor takes `due_at` from `required_completion_at` and leaves `earliest_start_at` null. A null `required_completion_at` gives `due_at = horizon_end_at`. If the extractor cannot decode `required_completion_at`, it reports an order failure and uses the same fallback for the ejected order. It ignores `planned_end_at` because `apply_schedule` writes that value.

For firm planned orders and planned orders, the extractor sets `earliest_start_at` to local midnight on `release_date` and `due_at` to local midnight on `receipt_date`. Both use the planning time zone. If the release precedes `snapshot_at`, the row keeps that release time. The engine starts the order no earlier than `snapshot_at`.

Each operation points to an order of the same run and keeps its source line number. Work orders use `work_order_operation_id`. Both types of planned order use `bom_operation_id`. An exception about an operation points to its schedule in the same run. A capacity overload has no operation. Only `wamn-sched` writes `invalid_data`. The engine enum `ExceptionType` excludes it.

Persistence rejects a work order without its captured input or an input without its work order. It rejects any engine result that contains an operation outside the snapshot or a message that names an order without an operation. If a source row disappears before the transaction writes the results, the foreign key fails and the transaction rolls back.

```sql
CREATE TABLE sched_order (
    id                      uuid PRIMARY KEY,
    sched_run_id            uuid NOT NULL REFERENCES sched_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    work_order_id           uuid REFERENCES work_order(id),
    firm_planned_order_id   uuid REFERENCES mrp_firm_planned_order(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    planned_order_id        uuid REFERENCES mrp_planned_order(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    durable_key             text NOT NULL,
    item_id                 uuid NOT NULL REFERENCES item(id),
    site_location_id        uuid NOT NULL,
    qty                     numeric(18, 6) NOT NULL CHECK (qty >= 0),
    priority                integer NOT NULL,
    due_at                  timestamptz NOT NULL,
    earliest_start_at       timestamptz,
    captured_updated_at     timestamptz, -- nullable on 0001 stand-in
    captured_status_id      integer,
    captured_quantity       numeric(18, 6),
    captured_built_quantity numeric(18, 6),
    captured_ops_hash       text,
    captured_exec_count     integer,
    FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id),
    CONSTRAINT sched_order_source CHECK (
        num_nonnulls(work_order_id, firm_planned_order_id, planned_order_id) = 1
    ),
    CONSTRAINT sched_order_capture CHECK (
        (work_order_id IS NOT NULL AND captured_status_id IS NOT NULL
            AND captured_quantity IS NOT NULL AND captured_built_quantity IS NOT NULL
            AND captured_ops_hash IS NOT NULL AND captured_exec_count IS NOT NULL)
        OR (work_order_id IS NULL AND captured_updated_at IS NULL AND captured_status_id IS NULL
            AND captured_quantity IS NULL AND captured_built_quantity IS NULL
            AND captured_ops_hash IS NULL AND captured_exec_count IS NULL)
    ),
    UNIQUE (sched_run_id, id),
    UNIQUE (sched_run_id, work_order_id),
    UNIQUE (sched_run_id, firm_planned_order_id),
    UNIQUE (sched_run_id, planned_order_id)
);

CREATE TABLE sched_operation_schedule (
    id                      uuid PRIMARY KEY,
    sched_run_id            uuid NOT NULL REFERENCES sched_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    sched_order_id          uuid NOT NULL,
    line_number             integer NOT NULL,
    work_order_operation_id uuid REFERENCES work_order_operation(id),
    bom_operation_id        uuid REFERENCES bom_operation(id),
    scheduled_start_at      timestamptz,
    scheduled_end_at        timestamptz,
    setup_s                 integer NOT NULL DEFAULT 0 CHECK (setup_s >= 0),
    run_s                   integer NOT NULL DEFAULT 0 CHECK (run_s >= 0),
    late_s                  bigint NOT NULL DEFAULT 0 CHECK (late_s >= 0),
    status                  text NOT NULL CHECK (status IN ('scheduled', 'locked', 'unscheduled')),
    status_reason           text,
    UNIQUE (sched_run_id, id),
    UNIQUE (sched_order_id, line_number),
    CONSTRAINT sched_operation_schedule_source CHECK (
        (work_order_operation_id IS NULL) <> (bom_operation_id IS NULL)
    ),
    FOREIGN KEY (sched_run_id, sched_order_id) REFERENCES sched_order(sched_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE
);

CREATE TABLE sched_resource_booking (
    id                    uuid PRIMARY KEY,
    sched_run_id          uuid NOT NULL REFERENCES sched_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    operation_schedule_id uuid NOT NULL,
    req_line_number       integer NOT NULL,
    resource_id           uuid REFERENCES sched_resource(id),
    group_id              uuid REFERENCES sched_resource_group(id),
    phase                 text NOT NULL CHECK (phase IN ('setup', 'run')),
    quantity              integer NOT NULL DEFAULT 1 CHECK (quantity >= 1),
    segment_start_at      timestamptz NOT NULL,
    segment_end_at        timestamptz NOT NULL,
    CHECK ((resource_id IS NULL) <> (group_id IS NULL)),
    CHECK (segment_end_at > segment_start_at),
    FOREIGN KEY (sched_run_id, operation_schedule_id) REFERENCES sched_operation_schedule(sched_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE
);
CREATE INDEX sched_resource_booking_run_idx ON sched_resource_booking (sched_run_id);

CREATE TABLE sched_capacity_load (
    id              uuid PRIMARY KEY,
    sched_run_id    uuid NOT NULL REFERENCES sched_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    resource_id     uuid REFERENCES sched_resource(id),
    group_id        uuid REFERENCES sched_resource_group(id),
    bucket_start_at timestamptz NOT NULL,
    bucket_end_at   timestamptz NOT NULL,
    capacity_s      bigint NOT NULL CHECK (capacity_s >= 0),
    load_s          bigint NOT NULL CHECK (load_s >= 0),
    CHECK ((resource_id IS NULL) <> (group_id IS NULL)),
    CHECK (bucket_end_at > bucket_start_at)
);
CREATE INDEX sched_capacity_load_run_idx ON sched_capacity_load (sched_run_id);

CREATE TABLE sched_capacity_load_capability (
    capacity_load_id uuid NOT NULL REFERENCES sched_capacity_load(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    capability_id    uuid NOT NULL REFERENCES sched_capability(id),
    PRIMARY KEY (capacity_load_id, capability_id)
);

CREATE TABLE sched_exception_message (
    id                    uuid PRIMARY KEY,
    sched_run_id          uuid NOT NULL REFERENCES sched_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    operation_schedule_id uuid,
    resource_id           uuid REFERENCES sched_resource(id),
    group_id              uuid REFERENCES sched_resource_group(id),
    exception_type        text NOT NULL CHECK (exception_type IN (
                              'past_due_start', 'insufficient_lead_time', 'material_delayed',
                              'material_unavailable', 'predecessor_delayed', 'predecessor_unscheduled',
                              'capacity_constrained', 'locked_overlap', 'locked_precedence_violation',
                              'locked_material_violation', 'locked_capability_violation', 'locked_late',
                              'no_qualified_resource', 'no_fit_in_horizon', 'capacity_overload',
                              'late_finish', 'invalid_data'
                          )),
    reason                text NOT NULL,
    occur_at              timestamptz,
    CHECK (resource_id IS NULL OR group_id IS NULL),
    FOREIGN KEY (sched_run_id, operation_schedule_id) REFERENCES sched_operation_schedule(sched_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE
);
CREATE INDEX sched_exception_message_run_idx ON sched_exception_message (sched_run_id, operation_schedule_id);

CREATE TABLE sched_assignment_record (
    sched_run_id                       uuid NOT NULL REFERENCES sched_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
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
| Pre-expanded UTC intervals, single-round durations, unified precedence DAG (`WallSeconds` + `WorkingDays` forward & inverse), `PastDueStart`, `PredecessorUnscheduled`, `setup_interruptible` (`true`/`false`), `run_interruptible` (`true`/`false`), `MaterialConstraintMode::{Off, On}` | Infinite | **Milestone 1** |
| `CapacityMode::Infinite` (Forward & Two-Pass Backward CRP, `latest_finish_at`, `late_s`, `Specific` & `Group` load buckets with empty capabilities, `verify_schedule` Infinite checks) | Infinite | **Milestone 1** |
| `CapacityMode::Finite` (Forward, 1 primary requirement/op: `Specific`, or `Group` with `required_capabilities.is_empty()`, calendar-gap-only splitting, `DueDate` / `PriorityDueDate` / `CriticalRatio`, `LockedState` in both Infinite & Finite, `MaterialConstraintMode::{Off, On}` in Finite, baseline root-cause attribution, `verify_schedule` Finite checks) | Infinite & Finite | **Milestone 2** |
| PostgreSQL persistence, PG `AT TIME ZONE` shift/DST extractor, `apply_schedule`, `assign_schedule` | Infinite & Finite | **Milestone 3** |
| `SetupMatrix` (`SetupFrom::{Family, NoPriorSetup, Any}`), `initial_setup_families`, `SetupAwareDueDate` | Finite | **Milestone 4** |
| Secondary requirements (`reqs.len() > 1`, `SetupOnly` / `RunOnly` / `SetupAndRun`), `Capability` + `ResourceCapabilityWindow`s (`!required_capabilities.is_empty()`), `AnyQualifiedPerSegment` | Infinite & Finite | **Milestone 5** |
| `Direction::Backward` under `CapacityMode::Finite` (Pass 1 upper-bound + forward flip, Pass 2a left-shift of late operations $\to$ Pass 2b on-time right-shift) | Finite | **Milestone 6** |

### Mandatory Regression & Property Suite

* **Property Test (`proptest`):** Every `schedule(&snapshot)` returning `Ok(result)` across randomized orders, intervals, capabilities, locks, and setup matrices passes `verify_schedule(&snapshot, &result)`.

* **Negative Verifier Tests:** Feed `verify_schedule` corrupted results (sweep-line concurrency breach, segment outside the shift calendar, group bookings that fit no single member, unforced idle time in an interruptible phase, expired cert, broken `WallSeconds`/`WorkingDays` lag, wrong changeover duration, moved lock, scheduled unlocked `UnknownBlocked` op or unscheduled predecessor's successor, violated lock missing its exception) and assert exact `SchedError` rejections.

* **Core Functional Scenarios:**

   1. Unsupported-feature rejection per milestone (`SchedError::is_unsupported_feature`).

   2. Tier 1 infinite CRP (Forward & Two-Pass Backward with `WorkingDays` inverse lag, `capacity_overload`, `late_s`, `LateFinish`, `Specific` projection, `Group` placement whole on one member of several resources) vs. Tier 2 finite forward (zero overlap, calendar-gap-only splitting).

   3. Wall-clock overnight shift (`22:00–06:00` $\to$ 7h spring-forward / 9h fall-back) vs. fixed elapsed (`22:00` + `480m` $\to$ 8h/8h), plus `downtime > overtime > base shift` exception precedence.

   4. Locked operations keep their schedule. `InProgress` (with extractor-supplied `elapsed_setup_s` / `elapsed_run_s`) / `FrozenSchedule` with a past-due predecessor (`LockedPrecedenceViolation`), `UnknownBlocked` material (`LockedMaterialViolation`), lapsed cert (`LockedCapabilityViolation`), overlapping locks (`LockedOverlap`), non-interruptible `InProgress` crossing a shift end (wall-clock remainder), and successors after a lock staying schedulable.

   5. Frozen time fence: an unstarted operation with a past-due start (`prior_planned_start_at < 0`) stays unlocked (`PastDueStart`); op matching `applied_run_id`'s `sched_operation_schedule` dates inside `[snapshot_at, snapshot_at + frozen_time_fence_s)` auto-freezes with exact `LockedBooking`s; skipped drifted WOs and MRP day-level conversion dates never auto-freeze; explicit `FrozenSchedule` ending $\le$ `snapshot_at` or disagreeing with `bookings` rejected.

   6. Setup lookup precedence: `Dark -> Dark` returns `0` (not `NoPriorSetup`); `Light -> Dark` uses exact matrix $\to$ `Any` $\to$ `base`; `None -> Dark` uses `NoPriorSetup` $\to$ `Any` $\to$ `base`.

   7. `WorkingDays` forward & inverse lag across weekends/holidays (including Saturday overtime + `days = 1` $\to$ Monday, matching `mrp-core`) vs. `WallSeconds(u64)` passive wait/move/queue lag, and per-operation `NoFitInHorizon` on horizon overflow.

   8. Per-operation baseline root-cause attribution: `PastDueStart` vs. `InsufficientLeadTime` vs. `MaterialDelayed` vs. mid-route `CapacityConstrained` (via backward `latest_finish_at`) vs. `PredecessorDelayed` vs. `PredecessorUnscheduled`.

   9. Dual resource + expiring cert (`AnyQualifiedPerSegment` handoff vs. `SameResource` wait vs. `NoQualifiedResource`) and `SetupOnly` lights-out run.

  10. Anonymous group of several resources (parallel jobs fit on different members, sweep-line check passes, no sequence edges between jobs on different members).

  11. Two-pass backward: Phase 2a moves late operations earlier before Phase 2b moves on-time operations later, so on-time operations never block late chains (satisfying the testable optimality claim including resource availability).

  12. Material constraint `Off` vs. `On`, `UnknownBlocked` (`MaterialUnavailable`) + `PredecessorUnscheduled`, and non-double-counted MRP inter-order precedence.

  13. Closed-loop DB test (`wamn-mrp run` $\to$ `wamn-sched run` $\to$ `apply_schedule` $\to$ `assign_schedule` $\to$ `wamn-mrp run`), including drift skip-and-report vs. `strict: true` rejection and `applied_run_id` preservation on mere `publish`.

  14. Input-shuffle & UUID-replacement determinism across orders, resources, groups, capabilities, and matrix rows verifying exact canonical sort orders.

  15. Read back orders, operations, bookings, loads and messages for all three order sources. Compare the stored rows with the snapshot and `SchedulingResult`. Include an order with no operations. Check that the database rejects missing parents, links to another run, duplicate sources and lines, invalid captured inputs and changes to finished runs. Reject a message that names an order without an operation.

  16. Run a valid work order alongside one with a missing run rate, a second fault and a running operation. With `fail_fast = false`, check that the run publishes the valid schedule. For the ejected order, check the unscheduled rows, both `invalid_data` faults, the running resource notice and the absence of bookings and load. Peg a third order to the ejected order with material constraints on. Check that the waiting operation reports `material_unavailable` and the stored reason names the ejected supply order. Repeat with `fail_fast = true` and check that the run fails without result rows.

## 7. `sched-core` Crate Layout & Error Contract

```
crates/sched-core/
├── Cargo.toml            # Dependencies: rust_decimal, serde, thiserror (zero chrono / chrono-tz)
└── src/
    ├── lib.rs            # schedule(&SchedulingSnapshot), verify_schedule(&snap, &res)
    ├── ids.rs            # ExtKey, SchedTime(i64), OrderRef, OpKey, ResourceType, SetupFrom, RequirementPhase, BookingPhase, AssignmentPolicy, LoadTarget
    ├── snapshot.rs       # SchedulingSnapshot, ScheduleConfig, PreExpandedCalendar, SiteDayTable, LoadBucketDef, Capability, Resource, ResourceGroup, SchedOrder, LockedState, LockedBooking
    ├── result.rs         # SchedulingResult, ScheduledOperation, ResourceBooking, ResourceLoadBucket, SchedExceptionMessage
    ├── error.rs          # Opaque SchedError struct with Backtrace + is_*() predicates (mirrors PlanError)
    ├── validate.rs       # Master-data validation, mandatory is_primary, DAG cycle check, milestone support checks
    ├── intervals.rs      # Sorted half-open [start_at, end_at) interval union, intersection, and working-duration projection
    ├── duration.rs       # Single-round ceiling run_s, InProgress remaining work, SetupFrom matrix lookup
    ├── locked.rs         # Rows, bookings, horizon check and exceptions of locked operations (both modes)
    ├── crp.rs            # Tier 1 infinite-capacity forward & two-pass backward projection & ResourceLoadBucket aggregation
    ├── finite.rs         # Tier 2 finite forward scheduler (M2: 1 primary requirement/op, groups; M4: setup; M5: secondary requirements, capabilities)
    ├── backward.rs       # Tier 2 finite two-pass backward scheduler (M6: Pass 1 + Phase 2a left-shift + Phase 2b right-shift)
    ├── verify.rs         # Independent schedule verifier (Checks 1a/1b–7 across Infinite & Finite modes)
    └── tests/            # Synthetic fixture builder, negative verifier tests, proptest, and milestone regression suite
```

### `SchedError` Predicates (`error.rs`, opaque struct with `Backtrace`)

* **Validation & Input:** `is_unsupported_feature`, `is_precedence_cycle`, `is_invalid_snapshot`, `is_duplicate_key`, `is_missing_reference`, `is_invalid_duration`.
* **Verification (`verify_schedule`):** `is_concurrency_violation`, `is_calendar_violation`, `is_idle_time_violation`, `is_capability_violation`, `is_precedence_violation`, `is_material_violation`, `is_setup_violation`, `is_lock_violation`, `is_load_bucket_mismatch`, `is_missing_exception`, `is_invalid_result`.

  * `is_concurrency_violation`: in Finite mode, two operations that hold one resource at the same time, except two locks with their `LockedOverlap` exceptions. Also two overlapping bookings of one unlocked operation.

  * `is_lock_violation`: a locked operation whose status, start, end, setup seconds, run seconds or bookings differ from its lock.

  * `is_invalid_result`: a malformed result or a wrong status. Examples are a missing or surplus operation row, a wrong start or end, a wrong booking line or quantity, a wrong `status_reason`, and a `late_s` value that disagrees with it. `is_invalid_snapshot` reports only a fault of the snapshot.

  * `is_calendar_violation`: also group bookings that fit no single member.

  * `is_capability_violation`: also a wrong booking target.

  * `is_setup_violation`: also a wrong setup or run duration, a wrong phase order, and, in Infinite mode, overlapping bookings of one operation and phase.

  * `is_load_bucket_mismatch`: a missing, surplus or wrong load row.

  * `is_missing_exception`: a missing, surplus, duplicate or wrongly attributed exception.

  * `is_duplicate_key` and `is_missing_reference`: also a duplicate operation row and a booking of an unknown operation in a result.