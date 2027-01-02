# Production Scheduling Engine (`sched-core`) — Specification & Implementation Plan

**Status:** Draft v0.8 — Locked for Milestone 1 implementation. Aligned with WAMN Operational Base Schema v0.101 and MRP Engine Specification v2.3.

**Scope:** Headless pure native Rust scheduling engine (`sched-core`) supporting **Tier 1 (Infinite-Capacity CRP)** and **Tier 2 (Finite-Capacity Heuristic Scheduling)**, forward and backward directions, generalized multi-resource constraints (work centers, equipment, tooling, certified operators), sequence-dependent setup/changeover matrices, toggleable material constraints (with or without MRP), an independent schedule feasibility verifier, and `wamn_sched` PostgreSQL persistence. UI and WAMN Wasm/workflow integration are out of scope for this headless phase.

## 1. Core Architectural Contract (3-Stage Decoupled Pipeline)

The scheduling module takes two inputs. The first gives the available time of each resource. The second lists the operations that need scheduling.
The module has one output. It returns a schedule for the operations it receives.
The module does not update orders. It does not create assignments.

The module has no concept of a locked, frozen or running operation.
The caller never passes such an operation to the scheduler.
The scheduler gets no expected end and no remaining time for it.
Whoever supplies the available time must subtract the time that operation occupies.
Today the shift calendars and their exceptions define the available time.

The extractor skips an operation with an open execution just like a finished operation.
An open execution has started but has no end. The skipped operation gets no `sched_operation_schedule` row or message, even on an ejected order.
The extractor passes the other operations of the same work order without any constraint from the skipped operation.
If no operations remain, the extractor skips the work order. It gets no `sched_order` row.

Like `mrp-core`, the scheduling engine is a **100% pure, stateless, deterministic, timezone-free native Rust crate (`sched-core`)** with zero PostgreSQL, `chrono`, `chrono-tz`, network, clock, or async dependencies (`rust_decimal`, `serde`, `thiserror` only):

```
[1. EXTRACT — PG / TZ EXPANSION]      [2. SCHEDULE — PURE RUST]           [3. PERSIST]
wamn-sched (PostgreSQL)               sched-core (zero DB / zero TZ)      wamn-sched (PostgreSQL)
REPEATABLE READ READ ONLY tx     ──►  schedule(&SchedulingSnapshot)  ──►  READ COMMITTED tx
Expand local shifts/DST/cutoffs       -> Result<SchedulingResult,         Write immutable sched_* rows
into UTC [start_at, end_at) intervals      SchedError>
(Work orders, optional MRP run)       verify_schedule(&snap, &res)

```

### Strict Separation from `mrp-core`

* **No BOM Netting Inside `sched-core`:** MRP sizes lots and records their links. The finite scheduler checks the shared balance at each start.

* **No Cross-Engine Control Lock:** `wamn-sched` coordinates its own authoritative runs via `sched_planning_control`. It never locks `mrp_planning_control` (full cross-command lock alignment across all WAMN writers remains a platform integration prerequisite matching `docs/wamn-adaptation.md`).

* **Planning time zone.** MRP and scheduling share `system_setting.timezone`. The scheduler records the zone each run used in `sched_run.planning_timezone`.
* **Sales dates.** Fixed links measure lateness against the need dates stored by MRP. Shared scheduling reads live sales lines and releases with the `sales_date` choice of the published MRP run. An edit can change the date. Firm lines always use the promise. An undated sale uses the day of the schedule snapshot. A change to the system setting alone has no effect.

* **Order sources.** A run can schedule work orders without an MRP run. With an MRP run, the extractor also reads two types of advisory orders for work. It takes firm planned orders from all runs and unclaimed planned orders from the selected run.
  With an MRP run, it also reads the transfers that await dispatch (§2, point 11).

* **MRP run status.** An authoritative scheduling run checks that the selected MRP run has status `published` at admission. It repeats the check at the start of the `REPEATABLE READ READ ONLY` extraction transaction, before reading any advisory orders. The check takes no extra lock. If the MRP run is no longer published, the scheduling run fails. The error names the selected MRP run. The previous schedule stays authoritative.

  A simulation accepts `published`, `completed`, `superseded` or `stale` at admission. Simulations and standalone extractions skip the second check.

* **Deterministic Business-Result Equivalence:** Given equivalent normalized inputs (regardless of input row ordering or database UUIDs), `sched-core` produces identical start/end timestamps, resource assignments, changeover durations, load profiles, and exceptions in defined UUID-independent canonical sort orders.

### What a Scheduling Run Promises

1. **Feasibility (Tier 2 / Finite):** Every scheduled operation satisfies all precedence edges, shift calendars (including planned overtime exceptions), resource capacities, capability/certification validity windows, and (when enabled) material constraints—verified independently by `verify_schedule`.

2. **Load Visibility (Tier 1 / Infinite CRP):** Projects required setup and run hours onto resource and group shift calendars without shifting for contention, reporting load and capacity for each target and bucket with positive load, from which utilization can be calculated, and non-capacity lateness/root causes.

3. **Explainability:** `sched-core` explains every late, conflicted or unscheduled operation in the snapshot. It uses these exception codes (`past_due_start`, `insufficient_lead_time`, `material_delayed`, `material_unavailable`, `predecessor_delayed`, `predecessor_unscheduled`, `capacity_constrained`, `no_qualified_resource`, `no_fit_in_horizon`, `capacity_overload`, `late_finish`). The same codes explain late, delayed and unscheduled transfers. Only `wamn-sched` reports `invalid_data` for ejected orders and transfers (section 2, point 10) and `expired_lot` for scheduled operations (section 2, point 4).

## 2. Locked Policy Decisions

1. **Both Tier 1 & Tier 2 in One Engine (`CapacityMode::Infinite | Finite`):** Share the exact same snapshot validation, pre-expanded UTC intervals, duration math, precedence graph, and output types; only the placement pass differs. Infinite runs (`CapacityMode::Infinite`) are strictly advisory (`simulation = true`) and cannot be published as authoritative.

2. **Operation Metadata via `wamn_sched` Extension Tables:** Scheduling-only operation attributes (`setup_family_id`, `fixed_run_s`, `setup_interruptible`, `run_interruptible`, `queue_s`, `move_s`, `wait_s`) and multi-resource requirements live in `wamn_sched`-owned extension tables (`sched_bom_operation_*`, `sched_work_order_operation_*`), leaving `wamn_schema_v0_101` untouched.

   * **Whole-Row Policy Fallback:** A `sched_work_order_operation_policy` row replaces `sched_bom_operation_policy` whole (no column-by-column merging); if absent, fall back to `sched_bom_operation_policy` (via `bom_operation_id`), then defaults (`setup_interruptible = false`, `run_interruptible = true`, `queue_s = move_s = wait_s = 0`).

   * **Whole-Set Requirement Fallback:** If any row exists in `sched_work_order_operation_resource_req` for an operation, that set replaces the entire BOM requirement set; otherwise fall back to `sched_bom_operation_resource_req` (if present); otherwise synthesize one 1-unit requirement with `SetupAndRun`, `SameResource`, `is_primary = true`. Its selector is the `Group` of the work center (no required capabilities) when the work center has a group (`sched_resource_group.work_center_id`), else `Specific(resource_for(op.work_center_id))`.

3. Removed.

4. **Material Constraint Toggle (`MaterialConstraintMode::Off | On`):**

   * **`Off`.** Ignore external material readiness. All precedence edges still apply.

   * **`On`.** An operation must wait for `external_material_ready_at` and satisfy all precedence edges. An operation with `MaterialStatus::UnknownBlocked` stays unscheduled. The reason is `MaterialUnavailable` unless a direct predecessor is unscheduled. Then the reason is `PredecessorUnscheduled`. Successors also stay unscheduled with `PredecessorUnscheduled`.

   * **Early starts.** `ExtractOptions.max_days_early` is an `i32`. It applies to all planned orders and firm planned orders in the schedule.
     The default of `0` keeps the MRP release date. A positive value lets an order start that many calendar days early.
     A value of `-1` removes the release date limit. Work orders have no release date limit.
     The scheduler rejects values below `-1`. Any value other than zero requires `material_mode = 'on'`.

   * **Supply links.** With material checks on, a finite schedule uses `supply_links`.
     The default is `shared`. Only hard allocations bind a need to a supply.
     Remove the reserved units from both sides before sharing the rest.
     With `fixed`, every MRP link binds the need to its supply.
     Use `--supply-links` or the field `supply_links` of `POST /api/scheduling/run` to override the system setting.

     Share stock and receipts by item, site and demand pool. Safety stock can cover any need.
     Read usable stock, real orders and open inputs at the time of the schedule with the MRP rules.
     Take planned orders from the selected run. Count an order that became real only once.
     Include all sites and all open inputs of scheduled jobs, even beyond the MRP horizon.
     Leave out ejected work and its inputs. Ignore uncertain external receipts.
     Use expiring stock first and only through its last usable day. A reservation keeps its lot.
     Compare only resources that can start while the parts are usable.
     A scheduled job or transfer adds units at its end plus goods processing, even without an original receipt date.

     Take ready work in priority order. Start when parts are available and placed work keeps its units.
     A job short of parts waits without reserving stock. Placing a maker or transfer returns its waiting jobs to the queue.
     Verify shared balances and hard links without searching for an earlier start.
     Report `material_unavailable` with the item and missing units. A wait for shared material gives `material_delayed`.

     For sales, use the units left after scheduled work. A sale waits for all its units.
     Count production at its last finish and a transfer after goods processing.
     Count a line that uses both in both groups. The last supply explains the delay.
     When an external receipt comes last, it sets the time without a link to scheduled work.
     A sale with only external receipts has no scheduled source and stays outside the detailed table.

   * **Material scope.** `ExtractOptions.material_scope` applies to the whole run. The default is `operation`.
     Each operation waits for its predecessors and its own parts when material checks are on.
     With either supply mode, warn when a part names an unknown or inactive operation and goes to the first step. A finished operation needs no warning.
     With `order`, the first operation also waits for every later operation's parts.
     This rule applies before and after release to planned orders, firm planned orders and work orders.
     It works with any valid `max_days_early`. The value `order` requires `material_mode = 'on'`.

     For `order`, the extractor also applies each external readiness time and each supply edge to the first operation.
     It keeps the same lag and adds each edge only once. The latest external time wins.
     A missing input or an increase beyond the MRP quantity blocks the first operation.
     So does a quantity with no assigned supply, an unknown external arrival or an ejected supply.
     Keep these constraints on the consuming operation too. Check lot expiry and issue input warnings only at the consumer.
     For `material_unavailable`, the stored message on the first operation names each unavailable part or ejected order once.
     If a supplying operation stays unscheduled, the first operation reports `predecessor_unscheduled`.
     Later steps report the same reason when their predecessor cannot run.

     A work order keeps `operation` once any step has started or finished. Check the full route, including steps outside the snapshot.
     The operation status codes `started`, `in_progress` and `closed` show progress. The `open` flag only controls whether the scheduler can plan a step.
     Count any positive built or completed quantity and any operation execution that started or ended by `snapshot_at`.
     Also count a positive `consumed_quantity` on any input line, even if the line has no remaining demand.
     Lost units at any operation also show progress.
     A planned date, a cancellation or a bypass alone does not show progress.

   * **Command line and API.** Use `wamn-sched run --mrp-run ID --material on --max-days-early 2` to allow up to two days.
     Use `--max-days-early -1` to remove the limit. Choose `--material-scope operation` or `--material-scope order`.
     For `POST /api/scheduling/run`, send the integer in `max_days_early` and the scope in `material_scope`.
     Admission and direct extraction enforce both rules. The API checks the options before it selects an MRP run.
     It returns HTTP 422 with the field and reason for an invalid value or combination.

   * **No MRP run.** With `material_mode = 'on'` and no `mrp_run_id`, the extractor adds one warning to `Extracted.warnings`.
     The warning explains that the run skips the material check because it has no MRP run.
     This applies to authoritative runs and simulations. The warning does not change the schedule.
     With `material_mode = 'off'` or an MRP run, the extractor omits this warning.

   * **Work order inputs.** MRP and scheduling use the same calculation for the remaining quantity on an open input line with an item. Lines without an item, such as labor, require no material. MRP checks the ratio on every open input line. Scheduling checks it only on operations the extractor keeps (§2, point 10).

     MRP, posting and scheduling use `mrp_core::open_job`. A finished operation uses its actual loss. For an open operation take the larger of the planned and posted losses, up to the posted loss plus the units still unprocessed. Each next operation uses the balance for work and parts.
     MRP counts at most the ordered units and at most the forecast good units, less receipts. Round whole output down. Extra good units become free stock at receipt.
     Only real losses can cut claims and orders above the job. Their limit is the smaller of the order and the starts left after real losses, less receipts. A lower forecast affects the next plan only.
     Divide the need at this operation by the component yield fraction, subtract consumption and convert to base units. Round once, half up to six places or up to whole units. Stop at zero.
     Migration 0047 stores each active route in `mrp_run_operation` and its lines in `mrp_run_component` once per revision and run. A firm order keeps `mrp_firm_operation` and its own `mrp_firm_planned_order_line` rows. Keep the operation order, both yields, the switch and the exact line ratio through conversion. Use these copies even after a BOM edit.


     A positive balance after rounding keeps the input open. If the balance rounds to zero but the gross quantity rounds to a positive value in base units, the input is used up. For outstanding inputs it retains for planning, MRP rejects an incompatible unit or a positive gross quantity that rounds to zero in base units. It skips these checks for inputs beyond the calculation horizon that it does not retain. Scheduling keeps inputs with either fault for the material check.

   * **Changes since MRP with fixed links.** Match the work order input to its requirement in the selected MRP run. Use the parent requirement for a phantom. For a converted order, use the matching firm line or planned leaf. A different item or demand pool counts as a missing input. If the remaining base quantity exceeds `required_qty`, set `UnknownBlocked`. Warn once per input. Name the input, operation, both quantities and MRP run. Say that MRP must run again. An equal or smaller balance uses the existing coverage checks. Check for growth even when the phantom has no material leaves.

   * **Unassigned quantity with fixed links.** With an MRP run, check each material requirement separately. Count only leaves with at least one peg or a positive `uncovered_qty`. A phantom parent gets its coverage from its children and adds no separate coverage check. An empty phantom expansion adds no coverage constraint. If an open material input has no matching requirement at all, the extractor warns and sets `UnknownBlocked`.

     Compute `unassigned = required_qty - sum(pegged_qty)` for each such leaf. Include uncertain pegs. With no pegs, the sum is zero. A positive unassigned quantity sets `UnknownBlocked`. MRP includes uncertain pegs in `uncovered_qty`, so that total alone cannot tell whether any units are unassigned.

   * **Binding supply in the snapshot.** Resolve firming and conversion before checking each peg. If the supply order is in the snapshot, add a precedence edge from its last operation to the consuming operation. If the supply is a transfer in the snapshot, the edge starts at the transfer. The edge alone determines readiness for those units, even for an uncertain peg. Several pegs between the same two nodes give one edge. The same rules apply when a transfer consumes the goods.

   * **Ejected supply of a binding link.** The extractor checks for an ejected supply order before it checks the peg for uncertainty. For an ejected supply, it sets `MaterialStatus::UnknownBlocked` on the waiting operation. It adds no precedence edge or `ReadyAt` date for that peg. With material constraints on, this blocks the operation. When the engine reports `material_unavailable`, `wamn-sched` appends one sentence to the stored reason. It names each ejected supply order or transfer once, in durable key order.

   * **External supply of a binding link.** An uncertain peg to a purchase receipt, goods in transit or any other supply outside the snapshot sets `UnknownBlocked`. A cancelled firm planned order also sets `UnknownBlocked`. So does a peg to a work order that is not open any more, if the order built fewer units than the MRP run pegged to it. With material checks on, the operation then waits with the message `material_unavailable` until MRP runs again. The built units also contain units from before the MRP run, so a partly built order can still give the date of the peg. For each certain external peg with an `effective_avail_date`, use `sched_site_policy.receiving_cutoff_time` on that date in the planning time zone. The cutoff defaults to midnight. The latest of these times gives `external_material_ready_at`. Only certain, usable stock on hand can supply an operation without an `effective_avail_date`.
     Dated stock must wait for the receiving cutoff on that date.
     For any other external supply without a date, the extractor sets `UnknownBlocked` even if `supply_uncertain` is false.
     With material checks on, the operation stays unscheduled. This rule also applies when `max_days_early` is zero.

   * **Lot expiry after placement for binding links.** With material checks on and an MRP run, check each scheduled operation against the lots pegged to its inputs. For a planned order, use the operation on the root BOM line and the pegs on the material leaves. Use `mrp_supply.lot_id` for free stock and follow `mrp_supply.inventory_id` to `inventory.lot_id` for reserved stock. Compare the start date and the date of `lot.expiration_at` in the `planning_timezone` of the run. If the start falls on or after the expiration date, write one `expired_lot` message per operation and lot. Set both `sched_order_id` and `operation_schedule_id`. Set `occur_at` to the scheduled start. Name the lot, item number and last usable day, the day before expiration. Null and positive infinity mean no expiry. Negative infinity means the lot has expired and has no last usable day. Keep placement, bookings and status unchanged.

5. **Past-due starts.** An unstarted operation with `prior_planned_start_at < 0` emits `PastDueStart` even if it cannot be scheduled. If scheduled, it starts at or after `0`.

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

    The extractor checks these tables for order failures. It checks units before it skips work order operations with zero remaining quantity.

    | Order or route tables | Order failures |
    | --- | --- |
    | `work_order`, `work_order_operation` | The order or operation unit falls outside the quantity family of the item. The extractor cannot decode `work_order.required_completion_at` or `work_order_operation.planned_start_at`. |
    | `work_order_operation_line` | An open input line has a positive `quantity_per_unit` and no `expected_quantity`. A positive ratio requires an absolute quantity even on a line without an item. MRP fails the run and names the line. Before checking ratios, scheduling skips operations with an open execution and operations with valid units and no remaining quantity. For a fault on an operation it keeps, scheduling ejects the order by default, even without an MRP run. The `invalid_data` message on the operation names the line, gives the ratio and identifies the missing quantity. |
    | `production_execution_operation` | `uom_id` falls outside the quantity family of the item. The extractor reports the fault on the operation and uses zero remaining quantity, as for an invalid operation unit. A null execution unit inherits the operation unit. |
    | `mrp_firm_planned_order`, `mrp_planned_order` | `release_date`, `receipt_date`, `quantity` or `start_qty` is not finite. The stored row then uses no earliest start, the horizon end or quantity 0. A bad `quantity` hides a bad `start_qty`. Each advisory order inherits faults in its BOM route. If its BOM revision has no active operation, the extractor reports a fault on the order and names the BOM. |
    | `bom_operation`, `work_order_operation` | Setup time is negative, nonfinite or above the cap after the extractor rounds it up to whole seconds. Without `fixed_run_s`, the run rate is missing, invalid or nonpositive after truncation to six decimal places. The run time exceeds the cap or the engine cannot represent it for at least one candidate. |
    | `sched_bom_operation_policy`, `sched_work_order_operation_policy` | `fixed_run_s`, `queue_s`, `move_s` or `wait_s` is negative. |
    | `sched_bom_operation_resource_req`, `sched_work_order_operation_resource_req` | The selected set of requirements has no primary line or more than one. A quantity falls outside the `u32` range, or a line specifies an unknown phase or assignment policy. |
    | `sched_bom_operation_req_capability`, `sched_work_order_operation_req_capability` | A requirement filters by capability but selects a specific resource. |
    | `transfer_order`, `transfer_order_line` | A date cannot be decoded, or `delivery_at` precedes `dispatch_at`. A date is missing and there is no single active transfer source. The unit falls outside the quantity family of the item. The base quantity is 10^12 or more. |
    | `mrp_firm_planned_order`, `mrp_planned_order` of type transfer | `release_date`, `receipt_date` or `quantity` is not finite. |
    | `mrp_pegging` | A transfer waits for its own goods (point 11, cycles). |

    The extractor ejects a transfer with a fault in the same way as an order. The run stores one `sched_transfer` row with `status = 'unscheduled'` and `status_reason = 'invalid_data'`. Each fault gives one `invalid_data` message that names the transfer and sets only `sched_transfer_id`. A missing planned dispatch stays null, a missing due time becomes the horizon end and an invalid quantity becomes 0. With `fail_fast = true`, the first fault stops the run. A site of a transfer without an active calendar is a configuration failure.

    The columns `sched_operation_schedule.setup_s` and `run_s` each have a cap of 2,147,483,647 seconds. For a `Specific` primary, the extractor checks the selected resource. For a `Group` primary, it checks every active member. It calls `sched_core::run_s` with each candidate's efficiency. If the group has no active members, it uses efficiency 1.

    The database checks `unit_of_measure.conversion_rate` and `production_execution_operation.completed_quantity`. Errors in these values count as configuration failures. If the extractor cannot decode the remaining quantity, the run fails. A work center without a resource or group fails the run when the extractor needs the fallback in point 2.

    `Extracted.ejected_orders` holds ejected orders outside the snapshot. None of their operations, precedence edges or material inputs reach `sched-core`. `Extracted.ejected_transfers` holds ejected transfers. `Extracted.ejected_supplies` maps each waiting operation or transfer to the durable keys of its ejected supplies.

    `persist()` writes the ejected orders and engine results in one transaction. In each table, the ejected rows follow the engine results in order of `durable_key` then `line_number`. `PersistSummary` includes these rows in its counts.

    * One `sched_order` row keeps the usual order values. An advisory order with no active BOM operation gets this row and its `invalid_data` messages, but no operation row.
    * Each operation that otherwise qualifies for the snapshot gets a `sched_operation_schedule` row with `status = 'unscheduled'` and `status_reason = 'invalid_data'`. Both `scheduled_start_at` and `scheduled_end_at` are null. `setup_s`, `run_s` and `late_s` are zero. The order contributes no booking or load rows.
    * Each independent fault gets a `sched_exception_message` row with `exception_type = 'invalid_data'` and null `occur_at`. For a bad input value, the reason names the table, column, original value and rule. For a fault on a requirement line, it includes the line number. If the number of primary lines differs from one, the reason names the requirement table and gives the count.

    An operation message sets both `sched_order_id` and `operation_schedule_id`. An order message sets only `sched_order_id`. Each header fault gets one message on the order, even when the order has operations. A capacity overload sets neither ID. It names a resource or group. A transfer message sets only `sched_transfer_id`.

11. **Transfers.** With an MRP run, the extractor adds each transfer that awaits dispatch to the snapshot. Without an MRP run, it adds none.

    * **Sources.** The extractor reads the unclaimed planned transfers of the selected run, all firm planned transfers and all open transfer order lines with a balance to dispatch. It resolves firming and conversion as for production orders. A converted transfer uses line 1 of its transfer order. The quantity is `round((quantity - fulfilled_quantity) × conversion_rate, 6)` in base units for a transfer order line. A zero balance gives no transfer.

    * **Goods in transit** stay external supply with their receipt date. A line with a partial dispatch gives both. The units on their way keep their date, and the rest is a transfer.

      The MRP run can be older than a dispatch. The units that left since then cover the earliest needs of the line, in order of `need_date`. Such a need gets the `delivery_at` date with goods processing at the destination, as in a new MRP run. A need that is only partly on its way waits for the rest. The number of these units is the dispatch quantity of the MRP run minus the open balance, and at most the fulfilled quantity. If `delivery_at` is missing or lies before the MRP run, all needs wait for the rest.

    * **Dates of a planned or firm planned transfer.** The planned dispatch is local midnight on `release_date`. The due time is local midnight on `receipt_date`, also for a transfer that comes too late for its need. The days between both dates are the transit days. Production that finishes during the planned dispatch day can therefore make the transfer late.

    * **Dates of a transfer order line.** The planned dispatch is `dispatch_at` and the due time is `delivery_at`. The transit days are the days between both local dates. If one of the two dates is missing, use `lead_time_days` of the active transfer source for the item and both sites, as MRP does. Exactly one source must be valid on the snapshot date of the MRP run. Without `dispatch_at`, the transfer can leave at the run start. Without `delivery_at`, the due time is the end of the horizon, as for a work order. The extractor never assumes zero transit days.

    * **Supplies.** A dispatch draws from the shared pool at the origin. For fixed links the extractor follows every peg of the dispatch requirement. Production and transfers in the snapshot give an edge. Stock gives no limit. Dated stock, purchases, goods in transit and other external supply give their date with goods processing at the origin. An unassigned quantity, a supply without a date and a balance above the MRP quantity block the transfer. If the dispatch requirement is missing from the MRP run, the extractor blocks the transfer and adds a warning that names it.

    * **Cycles.** MRP accepts supplies that depend on each other and reports a `dependency_cycle`. For example, two open transfer orders can supply each other. The engine rejects a cycle. So the extractor ejects each transfer that waits for its own goods. The cycle can include other transfers and production. The `invalid_data` message names the shortest cycle. Work that waits for such a transfer follows the rules for an ejected supply. This also applies with `material_mode = 'off'`. With `fail_fast = true`, the run fails. A cycle of production orders alone is still an engine error.

    * **Scoped MRP runs.** In an MRP run for one subsidiary, a transfer from a site of another subsidiary is external supply with its date. The snapshot does not contain it.

    * **Settings.** `max_days_early` has no effect on transfers. With `material_mode = 'off'`, edges, transit days and calendars still apply and external dates do not. With `material_scope = 'order'`, an edge from a transfer also applies to the first operation.

    * **Edges.** The lag of an edge is the goods processing at the site where the goods arrive, with the receiving calendar of that site. A firm planned transfer keeps the working days between its `receipt_date` and `available_date`. Transit days are never part of a lag.

    * **Lot expiry.** The check in point 4 covers operations only. The scheduler does not check the lots of a dispatch.

    * **No other effect.** The scheduler does not change transfer orders. It does not plan trucks or loading capacity.

## 3. Core Domain Model, Time Representation & Locked Rust Types

### 3.1 Exact Integer-Second Time Model & Pre-Expanded UTC Inputs

* **`SchedTime(i64)`:** Exact integer seconds offset from `snapshot_at` (`SchedTime(0) == snapshot_at`).

* **Timezone-Free `sched-core` (DST Handled in `wamn-sched` / PostgreSQL):**

  * `shift_calendar_window` supports both factory conventions via mutually exclusive columns:

    * **Wall-clock (default, 7h/9h on DST nights):** `start_time` + `end_time` (where `end_time <= start_time` means `end_time` falls on `local_date + 1 day`).

    * **Fixed elapsed duration (8h/8h on DST nights):** `start_time` + `duration_s` (1 to 86400 seconds).

  * `wamn-sched` reads each resource's own calendar from `sched_resource.shift_calendar_id`.
    It expands windows and exceptions in `system_setting.timezone` with PostgreSQL `AT TIME ZONE`.
    Downtime overrides overtime. Both override the base shift.
    The extractor sorts and merges the UTC intervals `[start_at, end_at)` within the horizon.
    It builds `SiteDayTable` entries and UTC `LoadBucketDef` intervals for each local day.
    It clips each daily bucket to the horizon.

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
  \max\!\Big(0,\; \text{order.earliest\_start\_at},\; m,\; \max_{p \in \text{preds}(op)} \text{apply\_lag}(p.\text{end\_at},\; \text{edge.lag})\Big)
  $$

  If `material_mode == MaterialConstraintMode::On` and `op.material_status` is `MaterialStatus::ReadyAt(t)`, use $m = t$. Otherwise, omit $m$. With material constraints on, `UnknownBlocked` blocks the operation (§2, point 4).

### 3.2 Durations & `SetupFrom` Lookup

* `base_setup_s` defaults to `0`.

* Operation run duration is `RunDuration::FixedSeconds(u64)` or `RunDuration::RatePerHour(Decimal)` (`> 0` whenever `remaining_qty > 0`).

* Single-round checked ceiling run duration using the `efficiency_factor` of the operation's mandatory primary resource. For a `Group` primary, this is the member that holds the operation (§4.3 step 2, §4.4 step 4). The baseline uses the `efficiency_factor` of each candidate member (§4.3 step 3). For an unscheduled group operation, it is the first member by `durable_key`, or efficiency `1` when the group has no member:
  

  $$
  \text{run\_s} = \left\lceil \frac{\text{remaining\_qty} \times 3600}{\text{run\_rate\_per\_hour} \times \text{efficiency\_factor}} \right\rceil
  $$

* **Digit Limits:** `RatePerHour` has at most 6 decimal places and `efficiency_factor` has at most 4. Trailing zeros do not count. The limit on the rate also applies when `remaining_qty` is 0. Validation rejects more digits with `SchedError::is_invalid_duration`. An `is_invalid_duration` from a run duration names the order and the operation by `durable_key`. One from an efficiency factor names the resource by `durable_key`.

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

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum TransferRef {
    PlannedOrder(ExtKey),
    FirmPlannedOrder(ExtKey),
    TransferOrderLine(ExtKey),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum NodeKey { // one end of a precedence edge
    Operation(OpKey),
    Transfer(TransferRef),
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
    PriorityDueDate, // Stored schedules only.
    CriticalRatio,
    LatestStart,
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
    pub weekly_open_s: u32, // open seconds of the normal week without exceptions, at most 604800, serde default 0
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalDay { // one date of the planning time zone, open or closed
    pub start_at: SchedTime,
    pub end_at: SchedTime,
    pub clock_change_at: Option<SchedTime>, // first instant with the new clock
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
    pub without_due_time: bool, // due_at is only the end of the horizon, serde default false
    pub operations: Vec<SchedOperation>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EdgeLag {
    WallSeconds(u64),
    WorkingDays { site_day_table_id: ExtKey, days: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrecedenceEdge {
    pub predecessor: NodeKey,
    pub successor: NodeKey,
    pub lag: EdgeLag,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedTransfer {
    pub transfer_ref: TransferRef,
    pub durable_key: String,
    pub item_id: ExtKey,
    pub quantity: Decimal, // > 0
    pub src_site_location_id: ExtKey, // also the id of a SiteDayTable
    pub dst_site_location_id: ExtKey, // also the id of a SiteDayTable
    pub planned_dispatch_at: Option<SchedTime>,
    pub transit_days: u32,
    pub due_at: SchedTime,
    pub material_status: MaterialStatus, // external supply only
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
    pub transfers: Vec<SchedTransfer>,
    pub local_days: Vec<LocalDay>, // empty without transfers
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum OperationScheduleStatus { Scheduled, Unscheduled }

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ExceptionType {
    PastDueStart,
    InsufficientLeadTime,
    MaterialDelayed,
    MaterialUnavailable,
    PredecessorDelayed,
    PredecessorUnscheduled,
    CapacityConstrained,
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
pub struct ScheduledTransfer {
    pub transfer_ref: TransferRef,
    pub dispatch_at: Option<SchedTime>,
    pub arrival_at: Option<SchedTime>, // before goods processing
    pub late_s: u64, // max(0, arrival_at - due_at)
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
    pub transfer_ref: Option<TransferRef>, // set only without order, operation and target
    pub target: Option<LoadTarget>,
    pub occur_at: Option<SchedTime>,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulingResult {
    pub operations: Vec<ScheduledOperation>,
    pub transfers: Vec<ScheduledTransfer>,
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

A message about a transfer sets `transfer_ref` and leaves `order_ref`, `op_key` and `target` empty. §4.6 lists its types and times.

### 3.4 UUID-Independent Canonical Result Sort Orders

The extractor builds durable keys for resources, resource groups and advisory orders one part at a time. In each part, replace `\` with `\\` first, then `/` with `\/`. Join the parts with `/`.

* A resource or group uses the site number and code. Site `A/B` with code `C` gives `A\/B/C`. Site `A` with code `B/C` gives `A/B\/C`.
* An advisory order uses the item number, site number, demand pool number, release date, receipt date and quantity. Write the quantity without trailing fractional zeros. Prefix the result with `firm_planned_order:` or `planned:`. The first occurrence has no suffix. Append `#2`, `#3` and so on to later occurrences.

* A planned or firm planned transfer uses the item number, origin site number, destination site number, demand pool number, release date, receipt date and quantity. The prefix is `planned_transfer:` or `firm_planned_transfer:`. Occurrences get the same suffix as for orders.
* A transfer order line gives `transfer:` and the line number text `transfer_order_line.number`.

To number occurrences in SQL, partition by the order type and the six separate columns before joining the text. Within each partition, sort by `split_index`, the origin run's `mrp_run.admission_seq`, `origin_run_id` and `origin_planned_order_id`, in that order. Missing values sort last.

An unclaimed order uses its own `mrp_planned_order.mrp_run_id` and `mrp_planned_order.id` as the two origin IDs. MRP assigns UUIDv7 values in planner order. Firming preserves that order in `mrp_firm_planned_order.origin_run_id` and `mrp_firm_planned_order.origin_planned_order_id`. Use these IDs to look up the original `split_index`. Keep the firm planned order even if the origin run is gone. The ID of the firm planned order never breaks a tie.

Define three deterministic sort projections strictly over `durable_key`s (never raw `ExtKey` UUIDs):

* `order_sort_key(order_ref)` = `order.durable_key`

* `op_sort_key(op_key)` = `(order.durable_key, op.line_number, op.durable_key)`

* `target_sort_key(target)`:

  * `LoadTarget::Resource(id)` $\to$ `(0u8, resource[id].durable_key, vec![])`

  * `LoadTarget::Group { group_id, required_capabilities }` $\to$ `(1u8, group[group_id].durable_key, sorted_cap_durable_keys)`

Canonical output ordering:

* **`operations`:** `op_sort_key(op.op_key)`

* **`transfers`:** `transfer.durable_key`

* **`bookings`:** `(op_sort_key(b.op_key), b.start_at, b.end_at, b.req_line_number, target_sort_key(b.target), b.phase)`

* **`load_buckets`:** `(target_sort_key(l.target), l.bucket_start_at, l.bucket_end_at)`

* **`exceptions`:** `(e.exception_type, e.op_key.map(op_sort_key), e.order_ref.map(order_sort_key), e.target.as_ref().map(target_sort_key), e.occur_at, e.reason)`. Within one type, messages about transfers come first, in order of `durable_key`.

## 4. Scheduling Algorithms & Independent Verifier (`sched-core`)

### 4.1 Validation & Precedence DAG

1. Validate pre-expanded intervals (sorted, non-overlapping, `end_at > start_at`, within `[0, horizon_end_at]`), `day_start_at <= cutoff_at <= day_end_at` for every `SiteWorkingDay`, unique `load_buckets` `(start_at, end_at)` and `bucket_id`, `efficiency_factor > 0`, the `RunDuration` rules in §3.2, **exactly one `is_primary = true` (`quantity == 1`) requirement per operation**, unique `req.line_number` per operation, keys unique per type, and milestone support checks (`SchedError::is_unsupported_feature`).

   * **Keys per type (`SchedError::is_duplicate_key`):** `order_ref` and `durable_key` are unique among orders. `op_id`, `durable_key` and `line_number` are unique inside their order. For resources, groups and capabilities, `id` and `durable_key` are unique inside their own collection. Two types can use the same key, and so can operations of two orders.

   * A `ResourceGroup` that lists one member twice is rejected (`SchedError::is_duplicate_key`).

   * Each member must belong to the site of its group. In both capacity modes, `validate.rs` rejects a member from another site (`SchedError::is_invalid_snapshot`).
     This configuration error always stops the run. The error names the group and resource for the first mismatch in durable key order.

   * **Checks in Finite mode:** `Direction::Backward`, `PriorityPolicy::SetupAwareDueDate` and a `setup_matrix` with rows are `SchedError::is_unsupported_feature`. Infinite mode ignores the policy and the matrix.

   * **Order of the checks:** capacity mode, horizon, keys, time ranges, resources and groups, `line_number` of operations, operations in canonical order, references of explicit edges, routing lag arithmetic, cycles. Inside one operation: run duration, requirement structure, milestone support, the selector reference. The first failed check decides the error.

   * `FixedSeconds(0)` is valid. A rate must be positive only when `remaining_qty > 0`. At zero quantity, a rate gives zero run seconds.

2. Compile intra-order `line_number` chains (`lag = WallSeconds(pred.wait_s + pred.move_s + succ.queue_s)`) + inter-order `PrecedenceEdge`s into one DAG; reject cycles via Kahn's algorithm with a readable path (`SchedError::is_precedence_cycle`).

   * Duplicate `PrecedenceEdge`s are kept, each with its lag. An explicit edge between two operations of one order adds a constraint to the routing chain. An edge from an operation to itself is a cycle.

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

1. Removed.

2. **Pass 1 (Forward topological pass — always executed):** Compute each operation's earliest feasible window `[ef_start_at, ef_end_at)` using `base_setup_s` (never setup matrices) and `earliest_allowed_start(op)`. When `MaterialConstraintMode::On`, also compute a parallel unconstrained forward finish `unconstrained_finish_at` (ignoring `external_material_ready_at` and `UnknownBlocked`) so step 5 can separate `InsufficientLeadTime` from `MaterialDelayed`. When `MaterialConstraintMode::Off`, `unconstrained_finish_at` equals `ef_end_at`.

   * Emit exactly one `PastDueStart` for each op with `prior_planned_start_at < 0`, scheduled or not.

   * If any direct predecessor is `Unscheduled`, mark the op `Unscheduled(PredecessorUnscheduled)`. Else if `MaterialConstraintMode::On` and `material_status == UnknownBlocked`, mark `Unscheduled(MaterialUnavailable)`. Else if the primary is a `Group` whose group has no member or whose member calendars are all empty, mark `Unscheduled(NoQualifiedResource)`. Else if `apply_lag` exceeds `SiteDayTable` or placement exceeds `horizon_end_at`, mark `Unscheduled(NoFitInHorizon)`. The first reason that applies in this order is the `status_reason`, and the operation gets exactly one exception of that type.

   * **`Specific(resource_id)` primary:** Project onto `resource_id`'s calendar using `resource.efficiency_factor`; emit `ResourceBooking` with `target = LoadTarget::Resource(resource_id)`.

   * **`Group { group_id, required_capabilities }` primary:** Place the operation whole, setup and run, on one qualified member. Emit `ResourceBooking` with `target = LoadTarget::Group { group_id, required_capabilities }`. The result does not name the member.

     * Place the operation on each member's own calendar, with the run seconds of that member's `efficiency_factor`. Choose the member with the earliest end, then the earliest start, then the smallest `durable_key`.

     * Step 4 uses the member that this pass chose. Step 3 uses every candidate member. The parallel pass without material constraints chooses its own member in the same way.

     * Use the order of the reasons above. If the group has no member, or every member calendar is empty, the reason is `NoQualifiedResource`. If members have open time but none can hold the operation, the reason is `NoFitInHorizon`.

3. **Backward Unconstrained Baseline (`latest_finish_at` & `latest_start_at`):** Walk reverse topological order across intra-order and inter-order edges. For each operation, compute `latest_finish_at = min(order.due_at, min_{s in scheduled_direct_succs} invert_lag(s.latest_start_at, edge.lag).unwrap_or(SchedTime(0)))` (always bounding by `order.due_at` even when scheduled successors exist), and place its duration backward from `latest_finish_at` on its primary calendar to obtain `latest_start_at` (clamped to `SchedTime(0)` if no backward placement fits at `>= 0`).

   * For a `Group` primary, every qualified member with a calendar that is not empty is a candidate. Place the operation backward from `latest_finish_at` on each candidate, with the calendar and the run seconds of that candidate. `latest_start_at` is the latest start over all candidates. If no candidate fits, `latest_start_at` is `SchedTime(0)`.

4. **Pass 2 (`Direction::Backward` only — reverse topological pass):** Walk scheduled operations in reverse topological order. Compute `target_end_at = min(latest_finish_at, horizon_end_at, min_{s in scheduled_direct_succs} invert_lag(s.start_at, edge.lag).unwrap_or(SchedTime(0)))`. The backward pass never unschedules an operation that the forward pass placed:

   * If `ef_end_at <= target_end_at`, place backward ending at `<= target_end_at` (§4.2). If the backward placement does not fit, starts before `ef_start_at`, or breaks the forward lag toward a scheduled direct successor, retain the Pass 1 forward window.

   * If `ef_end_at > target_end_at`, retain the Pass 1 forward window `[ef_start_at, ef_end_at)`. An operation that is already late in Pass 1 keeps its late window. The backward pass never creates or increases `late_s`.

5. **Lateness, Exceptions & Load Buckets:**

   * Set `late_s = max(0, end_at - latest_finish_at)`.

   * The final operation of an order is the one with the highest `line_number`. When it has an end time (status `Scheduled`) and `end_at > order.due_at`, emit exactly one `LateFinish` for it. For any scheduled op with `end_at > latest_finish_at`, emit: `InsufficientLeadTime` if `unconstrained_finish_at > latest_finish_at`, else `MaterialDelayed` if caused by this op's own `external_material_ready_at`, else `PredecessorDelayed`. If the parallel pass without material constraints cannot place the op, the `InsufficientLeadTime` test is false. The op's own `external_material_ready_at` is the cause if it is later than every other term of `earliest_allowed_start(op)`. Root causes use the forward-pass finish times of predecessors. `status`, `late_s` and `status_reason` of an operation are the same in `Forward` and `Backward`.

   * Aggregate booked seconds per `(LoadTarget, LoadBucketDef)` (a booking counts only from `0`, and capacity is the open seconds of the resource for `Resource` and the sum of the open seconds of the eligible members for `Group`), emitting `ResourceLoadBucket` rows and `CapacityOverload` exceptions (with `target = Some(bucket.target)`) wherever `load_s > capacity_s`. An overload is reported when the booked seconds of one target in one bucket exceed its capacity. Overlap inside a bucket is not reported. The rows of a resource and the rows of a group that contains it are separate totals.

### 4.4 Tier 2 — Finite-Capacity Heuristic Scheduling (`CapacityMode::Finite`)

1. Each resource holds one booking at a time for $t \ge 0$. Milestone 4 also updates `last_setup_family` on primary resources.

2. **Unscheduled Propagation:** The reasons and their order are those of §4.3 step 2. When `MaterialConstraintMode::On`, mark any `UnknownBlocked` op `Unscheduled(MaterialUnavailable)`. Whenever a direct predecessor is `Unscheduled`, mark successors `Unscheduled(PredecessorUnscheduled)`, which is the first reason in the order.

3. **Infinite-Capacity Forward & Backward Baselines (for Root-Cause Attribution):** These are the values of Tier 1 for the same snapshot, also for a `Group` primary.

   * Forward unconstrained baseline (`unconstrained_finish_at`, no material constraint) and forward material-constrained baseline (`material_only_finish_at`).

   * Backward unconstrained baseline from `order.due_at` across both intra-order and inter-order edges using `invert_lag` (same formula as §4.3 step 3, clamping `None` to `SchedTime(0)`) to compute each operation's **`latest_finish_at`**.

4. **Forward Placement (`Direction::Forward`):**

   * **Ready list:** An op is ready when it is not marked `Unscheduled`, and every direct predecessor has an end time. One list holds the ready ops of all orders. Pick one, place it, then add the successors that became ready.

   * **Pick order by `PriorityPolicy` (the lowest key is first):**

     * `DueDate`: `order.due_at`.

     * `PriorityDueDate` in old schedules used `order.priority`, then `order.due_at`.

     * `CriticalRatio`: `order.due_at` divided by the work left. The work left is the setup plus run seconds of this op and of all later ops of the same order. A `Group` primary uses its first member by `durable_key` for this sum. The sum stops at `u64::MAX`. The ratio is computed once before the first pick. Two ratios are compared by exact `i128` cross-multiplication.

     * `LatestStart`: `order.due_at` minus the elapsed time of this op and of all later ops of the same order.

       * The elapsed time of an op is `ceil((setup + run) * 604800 / weekly_open_s)` on the fastest station that its primary allows. It is rounded once for each op. A station with `weekly_open_s = 0`, or one that cannot hold the run, does not count. If no other station is left, use the setup plus run seconds without stretching. For a group, these are the seconds of its first member by `durable_key`. The sum stops at `u64::MAX`, and the subtraction uses `i128`.

       * Orders with `without_due_time` come after all orders with a due time. Between two of them, the one with more work left comes first. No other policy reads this field.

       * The start of the schedule is not in the difference between two of these values. So days that pass never change the order of two waiting ops. Only another quantity, due time, route, station or shift calendar does. Among late orders with the same due time, the one with more work left comes first. `CriticalRatio` does neither.

       * Wait, move and queue time are not in the value. A running operation is not in the snapshot. If a later op runs while an earlier op of its order still has work, the value of the earlier op leaves out this work. Its rank then changes when that execution starts or ends. `CriticalRatio` has the same limit.

     * Equal keys of every policy are decided by `order.due_at`, then by `op_sort_key`.

     * `SetupAwareDueDate { lookahead_s }` arrives in Milestone 4.

   * **Placement on one resource:** Find the earliest `t >= earliest_allowed_start(op)` for which the forward placement of §4.2 from `t`, on the calendar of the resource, gives a window that ends by `horizon_end_at` and overlaps no existing booking of that resource. A free gap before an existing booking is usable. A phase pauses only at a calendar gap, never around another booking. A placed op holds its resource from its start to its end, also in open time between its setup and its run.

   * **`Group` primary:** Try each member whose calendar is not empty. Choose the earliest end, then the earliest start, then the smallest `durable_key`. The bookings name the member: `target = LoadTarget::Resource(member)`. `run_s` uses the efficiency of that member. If the group has no member, or every member calendar is empty, the reason is `NoQualifiedResource`. If no member fits, the reason is `NoFitInHorizon`.

   * **Milestone 5:** Starting at `earliest_allowed_start(op)`, intersect free intervals across primary + secondary requirements (`SetupOnly`, `RunOnly`, `SetupAndRun`, `setup_interruptible`, `run_interruptible`, calendar-gap-only splitting, `SameResource` vs. `AnyQualifiedPerSegment`, capability windows). If `apply_lag` exceeds `SiteDayTable` or no window fits before `horizon_end_at`, mark `Unscheduled(NoFitInHorizon | NoQualifiedResource)` and propagate `PredecessorUnscheduled` to successors.

   * **Per-Operation Lateness & Root-Cause Attribution:** Set `late_s = max(0, end_at - latest_finish_at)`. Emit `PastDueStart` when `prior_planned_start_at < 0`. For any op with `end_at > latest_finish_at`:

     1. `unconstrained_finish_at > latest_finish_at` $\to$ `InsufficientLeadTime`.

     2. `material_only_finish_at > latest_finish_at` $\to$ `MaterialDelayed` (if caused by this op's own `external_material_ready_at`) else `PredecessorDelayed`.

     3. Finite `end_at > latest_finish_at` while `material_only_finish_at <= latest_finish_at` $\to$ `CapacityConstrained` (if this op waited on its own busy resources past its finite `ready_at`) else `PredecessorDelayed`. The finite `ready_at` is `earliest_allowed_start(op)` in the finite schedule. The op waited if its window differs from the window that it gets from `ready_at` with no booking on any candidate. Also emit `LateFinish` on the order's final operation, whenever `end_at > due_at`.

   * Load rows and `CapacityOverload` use the sums of §4.3 step 5, by the target of each booking.

5. **Two-Pass Backward Finite Scheduling (`Direction::Backward`):**

   * **Pass 1 (Backward Sequence & Feasibility):** Walk reverse topological order placing each op backward from `min(due_at, min_{s in scheduled_direct_succs} invert_lag(s.start_at, edge.lag).unwrap_or(SchedTime(0)))` using setup upper bound `max(op.base_setup_s, max matrix entry where to_family == op.setup_family)`. Flip chains hitting `earliest_allowed_start` forward from `earliest_allowed_start`. Record per-resource sequences $(o_1, \dots, o_k)$ for every resource.

   * **Pass 2 (Exact Setup — Phase 2a Before Phase 2b):**

     * **Phase 2a — Late or flipped chains (`end_at > due_at`) FIRST:** Left-shift forward in topological order over the fixed Pass 1 sequence using exact changeover durations.

     * **Phase 2b — On-time chains (`end_at <= due_at`) SECOND:** Right-shift in reverse topological order as close as possible to `min(due_at, min_succ_target, next_on_resource_start)` while maintaining `start_at >= earliest_allowed_start`.

     * **Testable Optimality Claim:** No on-time operation can shift later without violating `due_at`, a precedence edge, the next operation on a shared resource, or resource availability (calendars, capability windows, group capacity); no late operation can shift earlier without violating `earliest_allowed_start`, a predecessor, the previous operation on a shared resource, or resource availability.

### 4.5 Independent Schedule Verifier (`verify_schedule`)

`verify_schedule(&SchedulingSnapshot, &SchedulingResult) -> Result<(), SchedError>` checks emitted bookings directly against raw snapshot intervals and raw `SetupMatrix` rows:

| Check | `CapacityMode::Infinite` (Tier 1) | `CapacityMode::Finite` (Tier 2) |
| ----- | ----- | ----- |
| **1a. Sweep-Line Concurrency** | Skipped (overload allowed; verify `ResourceLoadBucket` sums & `CapacityOverload` iff `load_s > capacity_s`). | Required for every `Resource` at $t \ge 0$: two bookings of two operations never overlap on one resource. No booking of another operation lies inside `[scheduled_start_at, scheduled_end_at)` of a scheduled operation on its resource. Each case is `is_concurrency_violation`. |
| **1b. Calendar & No-Idle** | `Specific` segments inside resource calendar, `Group` operations whole on one qualified member; every calendar-open second in `[phase_start_at, phase_end_at)` is covered by the operation's own bookings (zero unforced idle time, calendar-gap-only splitting); single contiguous segment for non-interruptible phases; run starts at the earliest feasible instant after setup (§4.2). A scheduled group operation passes if one member satisfies three conditions together. Every booking lies in that member's calendar. The placement checks of §4.2 hold on that calendar. `run_s` equals the formula with that member's efficiency. | Same as Infinite, but all Tier 2 bookings are `LoadTarget::Resource`. Every booking of a group operation names one resource, and that resource is a member of the group. The three conditions hold for that member. |
| **2. Capability & Assignment Policy** | `Specific` / `Group` segments covered by active `ResourceCapabilityWindow`s (`SameResource` uses one `resource_id`). | Same as Infinite. |
| **3. Unified Precedence** | Successors satisfy `succ.start_at >= apply_lag(pred.end_at, edge.lag)` and have no `Unscheduled` direct predecessor (else `Unscheduled(PredecessorUnscheduled)`). Scheduled operations satisfy `start_at >= max(0, order.earliest_start_at)`. | Same as Infinite. |
| **4. Material Constraint** | Required when `MaterialConstraintMode::On`: ops satisfy `start_at >= external_material_ready_at` and `UnknownBlocked` ops are `Unscheduled(MaterialUnavailable)`, or `Unscheduled(PredecessorUnscheduled)` if a direct predecessor is `Unscheduled`. With `Off`, no op is `Unscheduled(MaterialUnavailable)`. | Same as Infinite. |
| **5. Setup & Duration** | Ops: `setup_s == op.base_setup_s` (no matrix lookup); `run_s` equals single-round ceiling formula. An unscheduled operation reports both values too (§3.2 gives the efficiency of an unscheduled group operation). | Before Milestone 4, same as Infinite. From Milestone 4, ops: matrix-exact `setup_s` on primary resources; `run_s` equals single-round ceiling formula. |
| **7. Lateness Reports** | `LateFinish`: exactly one for the final operation of an order (highest `line_number`) when it has an end time (status `Scheduled`) and `scheduled_end_at > order.due_at`, none otherwise. `PastDueStart`: exactly one for each operation whose `prior_planned_start_at < 0`, scheduled or not, none otherwise. For a scheduled operation, `late_s > 0`, a `status_reason` of `InsufficientLeadTime`, `MaterialDelayed` or `PredecessorDelayed`, and exactly one exception of that type occur together or not at all. A scheduled operation has no other `status_reason`. If a scheduled operation ends after `order.due_at`, its `late_s` is at least `scheduled_end_at - order.due_at`, because `latest_finish_at` is never later than `order.due_at`. The verifier does not recompute `latest_finish_at`, the `late_s` value, or which root cause applies. | Same as Infinite, and `CapacityConstrained` is also a valid root cause of an operation (§4.4 step 4). In Infinite mode it is `is_invalid_result`. |

Rules for these checks:

* **Segmentation:** Every split of a phase into bookings with the same union is accepted. Two bookings of one operation and phase must not overlap.

* **Unscheduled operations:** `NoQualifiedResource` is valid only when the group has no member or every member calendar is empty. Each unscheduled operation has exactly one exception of the type of its `status_reason`. The verifier does not search for a placement, so it does not test that a `NoFitInHorizon` report is correct or that a start is the earliest possible.

* **Selection order.** The verifier does not check which operation was selected first or whether an operation waited.

* **Load rows:** A `ResourceLoadBucket` row exists only for a `(target, bucket)` pair with `load_s > 0`. Only the part of a booking at or after `0` counts. A booking that crosses a bucket edge counts in each bucket only for the seconds inside that bucket. Seconds outside every bucket count nowhere. Buckets can overlap, and each bucket counts on its own.

* **Overloads:** Each row with `load_s > capacity_s` has exactly one `CapacityOverload`. Other rows have none.

* **Exceptions:** An exception matches by its type and by the fields of the table in §3.3. The verifier does not test `reason`.

### 4.6 Transfers

A transfer is a node of the precedence graph, like an operation. It uses no resource and makes no booking. The infinite mode, the baselines and the finite mode use the same rules.

* **Dispatch.** Take the latest of the run start, the planned dispatch, each supply with the lag of its edge and the date of external parts. If that instant falls on a closed day of the origin, dispatch at the start of the next working day of the origin.

* **Arrival.** Add the transit days to the dispatch. The arrival has the same local time, also across a clock change. If the arrival falls on a closed day of the destination, use the start of the next working day of the destination.

* **Zero transit days.** Dispatch and arrival are one instant, on the first day that is open at both sites. MRP uses the same rule.

* **Open days.** A site is open for the whole local day. Shifts and the receiving cutoff have no effect on dispatch and arrival. The cutoff still acts in the lag of an edge.

* **Receiving work** waits for the arrival plus goods processing at the destination.

* **Placement.** In finite mode, rank transfers with jobs. Transit is their work time. Latest start is the due time minus transit. Equal ranks and due times put real orders before firm planned orders, then planned orders, then sort by name.

* **Unscheduled transfers.** If a direct predecessor is unscheduled, the reason is `PredecessorUnscheduled`. If external parts have no known date, it is `MaterialUnavailable`. If the arrival is after the horizon, it is `NoFitInHorizon`. Work that waits for the transfer is then unscheduled too.

* **Late transfers.** If a transfer arrives after its due time, it is late.

| `ExceptionType` | When | `occur_at` |
| ----- | ----- | ----- |
| `LateFinish` | The transfer arrives after `due_at`. | arrival |
| `InsufficientLeadTime` | It is late even without material limits. | arrival |
| `MaterialDelayed` | The date of external parts gives a later dispatch. It is late or leaves after its plan. | arrival |
| `PredecessorDelayed` | A supply in the schedule holds the dispatch. It is late or leaves after its plan. | arrival |
| `PastDueStart` | The planned dispatch is before the local day of the run start. | planned dispatch |
| `PredecessorUnscheduled`, `MaterialUnavailable`, `NoFitInHorizon` | It is not scheduled. | none |

A wait for an open day alone is part of the plan. It gives no delay message.

`verify_schedule` calculates the only correct trip of each transfer from the snapshot and the finish of its supplies. It rejects every other dispatch or arrival. It accepts `NoFitInHorizon` only for a trip that does not fit. It does not check which delay reason is the right one, as for operations.

A snapshot without transfers gives the same result as before transfers existed.

## 5. `wamn_sched` PostgreSQL Schema (Milestone 3 — Headless Persistence)

> **Base Schema Note:** Targets `wamn_schema_v0_101.md` + `0002_wamn_mrp.sql`. On `mrp-poc`, Milestone 3 adds a stand-in migration for `employee`, `equipment`, `production_execution`, and `production_execution_operation`. Closed engine enums use `text CHECK`. Restrictive foreign keys and a `BEFORE UPDATE` transition trigger on `sched_run` protect the results. Output guards run once per insert statement and once per row on updates and deletes. The extractor rounds `run_rate` down to 6 decimal places (§3.2).

Stored schedules can still show `priority_due_date`. New schedules and `--priority-policy` accept `due_date`, `critical_ratio`, `latest_start` and `setup_aware_due_date`. The command and the API default to `due_date`. Only `setup_aware_due_date` accepts and requires `--lookahead-s`.

Migration 0001 creates the following four tables as core data.
Work centers can share calendars. A work center is open when any of its active calendars is open.

```sql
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

CREATE TABLE work_center_shift_calendar (
    work_center_id    uuid NOT NULL REFERENCES work_center(id),
    shift_calendar_id uuid NOT NULL REFERENCES shift_calendar(id),
    PRIMARY KEY (work_center_id, shift_calendar_id)
);
```

Migration 0004 creates the scheduling tables.
Migration 0008 adds `max_days_early` to `sched_run`. Migration 0009 adds `material_scope`.
Each migration gives earlier runs the default for its new column, `0` or `operation`.
At admission, `wamn-sched` stores both settings.
The database protects both values when the run finishes.

`GET /api/scheduling/summary` returns both settings from the selected schedule at the top level next to `plan_capacity`.
It includes both values even when the schedule has no linked MRP run.

Apply each migration once to existing databases.

```sql
ALTER TABLE sched_run
    ADD COLUMN max_days_early integer NOT NULL DEFAULT 0
        CHECK (max_days_early >= -1),
    ADD CHECK (max_days_early = 0 OR material_mode = 'on');

ALTER TABLE sched_run
    ADD COLUMN material_scope text NOT NULL DEFAULT 'operation'
        CHECK (material_scope IN ('operation', 'order')),
    ADD CHECK (material_scope = 'operation' OR material_mode = 'on');
```

The following definitions include both changes.

```sql
CREATE TABLE sched_site_policy (
    site_location_id      uuid PRIMARY KEY,
    receiving_cutoff_time time NOT NULL DEFAULT '00:00:00',
    FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id)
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
    UNIQUE (id, site_location_id),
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
    UNIQUE (id, site_location_id),
    UNIQUE (site_location_id, code)
);
CREATE UNIQUE INDEX sched_resource_group_wc_uq ON sched_resource_group (work_center_id) WHERE work_center_id IS NOT NULL;

CREATE TABLE sched_resource_group_member (
    group_id         uuid NOT NULL,
    resource_id      uuid NOT NULL,
    site_location_id uuid NOT NULL,
    FOREIGN KEY (group_id, site_location_id) REFERENCES sched_resource_group(id, site_location_id),
    FOREIGN KEY (resource_id, site_location_id) REFERENCES sched_resource(id, site_location_id),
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
    wait_s                  integer NOT NULL DEFAULT 0 CHECK (wait_s >= 0)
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
                                  OR (NOT simulation AND status IN ('published', 'stale', 'superseded'))
                              ),
    engine_version            text NOT NULL,
    planning_timezone         text NOT NULL,
    capacity_mode             text NOT NULL CHECK (capacity_mode IN ('infinite', 'finite')),
    direction                 text NOT NULL CHECK (direction IN ('forward', 'backward')),
    material_mode             text NOT NULL CHECK (material_mode IN ('off', 'on')),
    max_days_early            integer NOT NULL DEFAULT 0 CHECK (max_days_early >= -1),
    CHECK (max_days_early = 0 OR material_mode = 'on'),
    material_scope            text NOT NULL DEFAULT 'operation' CHECK (material_scope IN ('operation', 'order')),
    CHECK (material_scope = 'operation' OR material_mode = 'on'),
    priority_policy           text NOT NULL,
    lookahead_s               integer CHECK (lookahead_s IS NULL OR lookahead_s >= 0),
    fail_fast                 boolean NOT NULL DEFAULT false,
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
    next_admission_seq      bigint NOT NULL DEFAULT 0,
    published_admission_seq bigint NOT NULL DEFAULT 0,
    CONSTRAINT sched_control_auth_run_fk    FOREIGN KEY (authoritative_run_id) REFERENCES sched_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE
);
```

### Orders and results

The extractor expands shift calendars from `snapshot_at`.
It calculates `weekly_open_s` from the shift windows of one normal week on the wall clock, cut to whole seconds. Exceptions and clock changes do not count. MRP uses the same query for its hours in a week. Never calculate the value from the expanded intervals, because they change with the start of the schedule.

The results transaction writes one `sched_order` row for each snapshot order and each ejected order. The row stores the source key and the values from extraction. The `qty` column holds `SchedOrder.quantity`. The same insert and row guards protect orders and the other results once the run finishes.

An ejected advisory order without an active BOM operation gets an order row and one `invalid_data` message per fault. It gets no operation row. The extractor skips a work order with no operations left to schedule.

For a work order, the extractor takes `due_at` from `required_completion_at` and leaves `earliest_start_at` null. A null `required_completion_at` gives `due_at = horizon_end_at` and `without_due_time = true`. If the extractor cannot decode `required_completion_at`, it reports an order failure and uses the same fallback for the ejected order. It ignores `planned_end_at`, which is a result of planning and not a requirement.

For firm planned orders and planned orders, the due date is the earlier of these two dates:

* the `receipt_date` of the order
* the last receipt date that is in time for the first need of the order

The extractor sets `due_at` to local midnight on this date.
The first need is the earliest `need_date` of all requirements with a peg to the planned order, in the run that planned it.
For the last receipt date, take the last working day of the site on or before the need. Then go back the working days of goods processing between `receipt_date` and `available_date`.

An order that fits keeps its receipt date. If the later days are full, MRP plans an order earlier, and this order also keeps its receipt date.
A refill of the safety stock keeps its receipt date too, even if its units go to a far sale.
Only a late order gets the date of its need. Its receipt date is the late finish, and with this date newer work would go first.
Conversion writes the same date to `required_completion_at` of the work order.
If somebody changes the calendar after the MRP run, an order that was in time in its plan keeps its receipt date.
The rule needs no stored column. `schedule::due_date` in `mrp-core` holds it for the extractor, the conversion and the simulation. Reports of late orders compare with this due time.
The receipt date counts without a peg, if the origin run of a firm planned order no longer exists, and if the site has no usable calendar.
The first need of a part is the release of its parent. If the parent is late, this date is not before the day of the plan.

For example, three pumps take one day each on the same machine, and all of them are needed on Wednesday. The plan starts on Monday.
They arrive on Tuesday, Wednesday and Thursday. The first two pumps keep their receipt dates. The third pump is late, so its due time is Wednesday at 00:00.

For a nonnegative `max_days_early`, subtract that many calendar days from `release_date`.
Set `earliest_start_at` to local midnight on the resulting date. Both times use the planning time zone.
If the calculation puts the date outside the supported range, extraction fails.
With `-1`, the extractor leaves `earliest_start_at` null.
The `sched_order` row keeps the value the engine uses, even if it precedes `snapshot_at`.
The engine always respects `snapshot_at`, predecessors and the material and capacity rules for the run.

Publication firms planned work when the first operation has a slot in the firm window.
A missing part can block a later operation without blocking the first one under operation scope.
Until the job has an end, its supply keeps the MRP due date.

Each operation points to an order of the same run and keeps its source line number. Work orders use `work_order_operation_id`. Both types of planned order use `bom_operation_id`.

In `sched_exception_message`, an operation message sets both `sched_order_id` and `operation_schedule_id`. The operation must belong to that order in the same run. An order message sets only `sched_order_id`. This includes header faults even when the order has operations. A capacity overload sets neither ID and names a resource or group. Only `wamn-sched` writes `invalid_data`. The engine enum `ExceptionType` excludes it.

Persistence rejects any engine result that contains an operation outside the snapshot. If a source row disappears before the transaction writes the results, the foreign key fails and the transaction rolls back.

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
    FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id),
    CONSTRAINT sched_order_source CHECK (
        num_nonnulls(work_order_id, firm_planned_order_id, planned_order_id) = 1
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
    status                  text NOT NULL CHECK (status IN ('scheduled', 'unscheduled')),
    status_reason           text,
    UNIQUE (sched_run_id, id),
    UNIQUE (sched_run_id, sched_order_id, id),
    UNIQUE (sched_order_id, line_number),
    CONSTRAINT sched_operation_schedule_source CHECK (
        (work_order_operation_id IS NULL) <> (bom_operation_id IS NULL)
    ),
    FOREIGN KEY (sched_run_id, sched_order_id) REFERENCES sched_order(sched_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE
);

CREATE TABLE sched_transfer ( -- migration 0010
    id                              uuid PRIMARY KEY,
    sched_run_id                    uuid NOT NULL REFERENCES sched_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    planned_order_id                uuid REFERENCES mrp_planned_order(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    firm_planned_order_id           uuid REFERENCES mrp_firm_planned_order(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    transfer_order_line_id          uuid REFERENCES transfer_order_line(id),
    durable_key                     text NOT NULL,
    item_id                         uuid NOT NULL REFERENCES item(id),
    src_site_location_id            uuid NOT NULL,
    dst_site_location_id            uuid NOT NULL,
    qty                             numeric(18, 6) NOT NULL CHECK (qty >= 0),
    planned_dispatch_at             timestamptz,
    due_at                          timestamptz NOT NULL,
    dispatch_at                     timestamptz,
    arrival_at                      timestamptz, -- before goods processing
    available_at                    timestamptz, -- after goods processing at the destination
    late_s                          bigint NOT NULL DEFAULT 0 CHECK (late_s >= 0),
    status                          text NOT NULL CHECK (status IN ('scheduled', 'unscheduled')),
    status_reason                   text,
    supplying_operation_schedule_id uuid, -- link for display only
    receiving_operation_schedule_id uuid, -- link for display only
    FOREIGN KEY (src_site_location_id, src_site_location_id) REFERENCES location(id, site_location_id),
    FOREIGN KEY (dst_site_location_id, dst_site_location_id) REFERENCES location(id, site_location_id),
    FOREIGN KEY (sched_run_id, supplying_operation_schedule_id)
        REFERENCES sched_operation_schedule(sched_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    FOREIGN KEY (sched_run_id, receiving_operation_schedule_id)
        REFERENCES sched_operation_schedule(sched_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    CONSTRAINT sched_transfer_source CHECK (
        num_nonnulls(planned_order_id, firm_planned_order_id, transfer_order_line_id) = 1
    ),
    CONSTRAINT sched_transfer_distinct_sites CHECK (src_site_location_id <> dst_site_location_id),
    CONSTRAINT sched_transfer_times CHECK (
        CASE status
            WHEN 'scheduled' THEN num_nonnulls(dispatch_at, arrival_at) = 2 AND arrival_at >= dispatch_at
                AND (available_at IS NULL OR available_at >= arrival_at)
            ELSE num_nonnulls(dispatch_at, arrival_at, available_at, supplying_operation_schedule_id,
                              receiving_operation_schedule_id) = 0
                AND late_s = 0 AND status_reason IS NOT NULL
        END
    ),
    UNIQUE (sched_run_id, id),
    UNIQUE (sched_run_id, durable_key),
    UNIQUE (sched_run_id, planned_order_id),
    UNIQUE (sched_run_id, firm_planned_order_id),
    UNIQUE (sched_run_id, transfer_order_line_id)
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
    sched_order_id        uuid,
    operation_schedule_id uuid,
    resource_id           uuid REFERENCES sched_resource(id),
    group_id              uuid REFERENCES sched_resource_group(id),
    sched_transfer_id     uuid, -- migration 0010
    exception_type        text NOT NULL CHECK (exception_type IN (
                              'past_due_start', 'insufficient_lead_time', 'material_delayed',
                              'material_unavailable', 'predecessor_delayed', 'predecessor_unscheduled',
                              'capacity_constrained', 'no_qualified_resource', 'no_fit_in_horizon',
                              'capacity_overload', 'late_finish', 'invalid_data', 'expired_lot'
                          )),
    reason                text NOT NULL,
    occur_at              timestamptz,
    CHECK (resource_id IS NULL OR group_id IS NULL),
    CHECK (operation_schedule_id IS NULL OR sched_order_id IS NOT NULL),
    FOREIGN KEY (sched_run_id, sched_order_id) REFERENCES sched_order(sched_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    FOREIGN KEY (sched_run_id, sched_order_id, operation_schedule_id)
        REFERENCES sched_operation_schedule(sched_run_id, sched_order_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    FOREIGN KEY (sched_run_id, sched_transfer_id) REFERENCES sched_transfer(sched_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    CONSTRAINT sched_exception_message_transfer CHECK (
        sched_transfer_id IS NULL
        OR num_nonnulls(sched_order_id, operation_schedule_id, resource_id, group_id) = 0
    )
);
CREATE INDEX sched_exception_message_run_idx ON sched_exception_message (sched_run_id, operation_schedule_id);
CREATE INDEX sched_exception_message_transfer_idx
    ON sched_exception_message (sched_run_id, sched_transfer_id) WHERE sched_transfer_id IS NOT NULL;
```

`sched_transfer` has one row for each scheduled and each ejected transfer of the run. The triggers of the other result tables also protect this table.

* `available_at` is the arrival plus goods processing at the destination. The sales summary needs it (see the schedule summary below). The extractor reads the working days after the horizon for this column, so a trip near the horizon has a value too. For a scheduled transfer it is null only if the destination has no later working day.
* `supplying_operation_schedule_id` names the scheduled operation that supplies the transfer and finishes last. `receiving_operation_schedule_id` names the scheduled operation that uses the goods and starts first. If two operations have the same time, the smaller `durable_key` of the order wins. Both columns are links for display. They are null if there is no such operation, for example between two transfers. With `material_scope = 'order'`, the second link still names the operation that uses the goods.
* `PersistSummary` counts all rows in `transfers` and the rows with `late_s > 0` in `late_transfers`.

**Schedule summary.** `GET /api/scheduling/summary` reads the stored rows of one run.

* `transfers` has the fields `total`, `unscheduled`, `late`, `average_days_late` and `max_days_late`. If `late_s > 0`, a transfer is late. An ejected transfer counts as unscheduled. Without an MRP run, the total is zero.
* `sales_lines.made` counts the lines with direct production. `sales_lines.transferred` counts the lines with a direct transfer that has a row in `sched_transfer`. A line with both counts in both numbers and once in `total`.
* If every direct production order and every direct transfer with a row has a complete schedule, the line is evaluated. Otherwise, it is unscheduled. A production order without a row also makes its line unscheduled. A scheduled transfer without `available_at` also makes its line unscheduled.
* Production is ready at its last finish, without goods processing. A transfer is ready at `available_at`. The latest of them decides.
* If the goods are ready after the first local midnight that follows the need date, the line is late. Compare each release with its own need date and use the largest delay of the line. Equality is on time.
* Round each positive delay up to whole 24-hour days before you average the late cases.
* Purchases, goods in transit and the supply of components do not count. In an MRP run for one subsidiary, a transfer from a site of another subsidiary counts like a purchase.
* A transfer without a row in `sched_transfer` counts like a purchase, as in §2, point 11. It was fully dispatched, received, closed or cancelled between the MRP run and the scheduling run. Do not read its present balance, because a finished schedule must keep its summary.
* Match each supply to the identity that the schedule stored. A planned transfer can be firm or converted since the MRP run. A converted transfer uses line 1 of its transfer order with the same item and demand pool.

## 6. Six-Milestone Delivery Sequence, Support Matrix & Regression Suite

### Milestone Support Matrix (`validate.rs` rejects unbuilt features with `SchedError::is_unsupported_feature()`)

| Feature | Mode(s) | Activates In |
| ----- | ----- | ----- |
| Pre-expanded UTC intervals, single-round durations, unified precedence DAG (`WallSeconds` + `WorkingDays` forward & inverse), `PastDueStart`, `PredecessorUnscheduled`, `setup_interruptible` (`true`/`false`), `run_interruptible` (`true`/`false`), `MaterialConstraintMode::{Off, On}` | Infinite | **Milestone 1** |
| `CapacityMode::Infinite` (Forward & Two-Pass Backward CRP, `latest_finish_at`, `late_s`, `Specific` & `Group` load buckets with empty capabilities, `verify_schedule` Infinite checks) | Infinite | **Milestone 1** |
| `CapacityMode::Finite` (Forward, 1 primary requirement/op: `Specific`, or `Group` with `required_capabilities.is_empty()`, calendar-gap-only splitting, `DueDate` / `CriticalRatio` / `LatestStart`, `MaterialConstraintMode::{Off, On}` in Finite, baseline root-cause attribution, `verify_schedule` Finite checks) | Infinite & Finite | **Milestone 2** |
| PostgreSQL persistence, PG `AT TIME ZONE` shift/DST extractor | Infinite & Finite | **Milestone 3** |
| `SetupMatrix` (`SetupFrom::{Family, NoPriorSetup, Any}`), `initial_setup_families`, `SetupAwareDueDate` | Finite | **Milestone 4** |
| Secondary requirements (`reqs.len() > 1`, `SetupOnly` / `RunOnly` / `SetupAndRun`), `Capability` + `ResourceCapabilityWindow`s (`!required_capabilities.is_empty()`), `AnyQualifiedPerSegment` | Infinite & Finite | **Milestone 5** |
| `Direction::Backward` under `CapacityMode::Finite` (Pass 1 upper-bound + forward flip, Pass 2a left-shift of late operations $\to$ Pass 2b on-time right-shift) | Finite | **Milestone 6** |

### Mandatory Regression & Property Suite

* **Property Test (`proptest`):** Every `schedule(&snapshot)` returning `Ok(result)` across randomized orders, intervals, capabilities, and setup matrices passes `verify_schedule(&snapshot, &result)`.

* **Negative Verifier Tests:** Feed `verify_schedule` corrupted results (sweep-line concurrency breach, segment outside the shift calendar, group bookings that fit no single member, unforced idle time in an interruptible phase, expired cert, broken `WallSeconds`/`WorkingDays` lag, wrong changeover duration, scheduled `UnknownBlocked` op or unscheduled predecessor's successor) and assert exact `SchedError` rejections.

* **Core Functional Scenarios:**

   1. Unsupported-feature rejection per milestone (`SchedError::is_unsupported_feature`).

   2. Tier 1 infinite CRP (Forward & Two-Pass Backward with `WorkingDays` inverse lag, `capacity_overload`, `late_s`, `LateFinish`, `Specific` projection, `Group` placement whole on one member of several resources) vs. Tier 2 finite forward (zero overlap, calendar-gap-only splitting).

   3. Wall-clock overnight shift (`22:00–06:00` $\to$ 7h spring-forward / 9h fall-back) vs. fixed elapsed (`22:00` + `480m` $\to$ 8h/8h), plus `downtime > overtime > base shift` exception precedence.

   4. Removed.

   5. Removed.

   6. Setup lookup precedence: `Dark -> Dark` returns `0` (not `NoPriorSetup`); `Light -> Dark` uses exact matrix $\to$ `Any` $\to$ `base`; `None -> Dark` uses `NoPriorSetup` $\to$ `Any` $\to$ `base`.

   7. `WorkingDays` forward & inverse lag across weekends/holidays (including Saturday overtime + `days = 1` $\to$ Monday, matching `mrp-core`) vs. `WallSeconds(u64)` passive wait/move/queue lag, and per-operation `NoFitInHorizon` on horizon overflow.

   8. Per-operation baseline root-cause attribution: `PastDueStart` vs. `InsufficientLeadTime` vs. `MaterialDelayed` vs. mid-route `CapacityConstrained` (via backward `latest_finish_at`) vs. `PredecessorDelayed` vs. `PredecessorUnscheduled`.

   9. Dual resource + expiring cert (`AnyQualifiedPerSegment` handoff vs. `SameResource` wait vs. `NoQualifiedResource`) and `SetupOnly` lights-out run.

  10. Anonymous group of several resources (parallel jobs fit on different members, sweep-line check passes, no sequence edges between jobs on different members).

  11. Two-pass backward: Phase 2a moves late operations earlier before Phase 2b moves on-time operations later, so on-time operations never block late chains (satisfying the testable optimality claim including resource availability).

  12. Material constraint `Off` vs. `On`, `UnknownBlocked` (`MaterialUnavailable`) + `PredecessorUnscheduled`, and non-double-counted MRP inter-order precedence.

  13. Removed.

  14. Input-shuffle & UUID-replacement determinism across orders, resources, groups, capabilities, and matrix rows verifying exact canonical sort orders.

  15. Read back orders, operations, bookings, loads and messages for all three order sources. Compare the stored rows with the snapshot and `SchedulingResult`. Include an order with no operations. Check that the database rejects missing parents, links to another run, duplicate sources and lines and changes to finished runs. Accept a message that names only the order. Reject a message that names an operation without its order or with the wrong order.

  16. Run a valid work order alongside one with a missing run rate and a second fault. With `fail_fast = false`, check that the run publishes the valid schedule. For the ejected order, check the unscheduled rows, both `invalid_data` faults and the absence of bookings and load. Peg a third order to the ejected order with material constraints on. Check that the waiting operation reports `material_unavailable` and the stored reason names the ejected supply order. Repeat with `fail_fast = true` and check that the run fails without result rows.

  17. Run MRP for an assembly that needs two units. Put one in stock and make a hard reservation for the other against an overdue work order with no input constraints. Check that MRP reports no uncovered unit and that both units have pegs. With material checks on, the assembly starts when the supplying operation ends. Check separately that missing supply, an uncertain purchase receipt and an ejected supplier each block the assembly.

  18. Expand a phantom kit with all components in stock. Check that the assembly starts immediately. For an empty kit, check that the assembly requires no material. Neither case gives a missing input warning.

  19. A line for 8 units at component yield 80 needs 10. After consumption of 9, one unit still blocks work without supply. A labor line without an item needs no material.

  20. Give an input a positive `quantity_per_unit` and leave `expected_quantity` null. MRP fails. Scheduling without an MRP run ejects the order and records `invalid_data` on the operation. Both messages name the input line.

  21. Admit an authoritative schedule with MRP run A. Before extraction, publish run B and firm a planned order for work from B. Check that scheduling fails, the error names A and the previous schedule stays published. A simulation can still read A.

  22. Give two assemblies identical component orders due on the same day with `split_index = 1`. Use one machine. Check that each assembly and its component keep the same start and end times after firming both orders and again after swapping only the firm planned order IDs.

  23. Check that both resources in the example in §3.4 have distinct keys and can enter the same snapshot. Include group codes with a backslash. Put a slash in the item number of one advisory order and in the pool number of another so that joining the parts without escaping would give the same text. Each order starts its own sequence of occurrences.

  24. Two jobs wait for one station with 80 open hours in the week. One has 200 hours and is due on day 40, the other one has 20 hours and is due on day 30. Schedule them on each of 30 days. With `LatestStart` the long job goes first on every day. With `CriticalRatio` the order changes on day 29, and with `DueDate` the short job goes first on every day. Repeat it with exceptions of the calendar, with random plants, in the database on days 0 and 29, and in the simulation with repairs of the station. An order without a due time stays after a dated one on each day.

### Release dates and material scope

Check the release limit at `0`, a positive number and `-1`. Keep the due date in each case.
Check the due time of an order that fits, an early order on a full machine, a late order, a refill with a far sale, an order without a need and a firm order without its run. Firm and convert the late order. Its due time stays the same.
Check local midnight across a time change. Reject values below `-1` and nonzero limits with material checks off.
Check a receipt without a date even at the default limit.

Use two one-hour operations. Start the run on D0. Release the planned order on D3.
Stock the first part and set `max_days_early` to `-1` unless the test says otherwise.

1. Receive the second part on D2. With `operation`, start on D0 and D2. With `order`, start the job on D2.
2. Receive it on D5 and use a limit of `0`. With `operation`, start on D3 and D5. With `order`, start the job on D5.
3. Finish the supplying order on D1 at 10:00. With `order` and no processing delay, start the job at that time.
4. Eject the supplier, then try a supplier that cannot fit. Only the first step runs with `operation`. Neither runs with `order`. Check the supplier name after ejection and the predecessor reason after a failed placement.
5. Remove the arrival date. Check the same placements and the `material_unavailable` message. With `order`, check the part name and both references on the first step.
6. Stock both parts. Both scopes give the same schedule.
7. Repeat tests 1 and 2 after firming and after conversion. A work order can start on D0 with `operation` in both tests.
8. Finish the first step of a work order with two steps left. Both scopes give the same schedule. Repeat with a running or partly complete step.
   Check input consumption on a skipped step and a progress status without an execution. A ready step alone must still wait for all parts with `order`.
9. Turn material checks off. Reject `order` in the command, direct extraction, API and table. Check HTTP 422.
10. Check the run and summary for both scopes. Omit the option and check for `operation`.
11. Generate random receipts, stock and production links. With `operation`, compare the snapshot with one that applies each constraint only to its consumer.

### Transfers

Both sites are open every day. The dispatch is planned on D2 and transit takes 2 days, unless the test says otherwise.

1. Production finishes on D2 at 14:00. The transfer leaves at that time and arrives on D4 at 14:00. The receiving operation starts then.
2. Production finishes on D1. The transfer leaves on D2 at 00:00 and arrives on D4 at 00:00, also with `max_days_early = -1`.
3. Two orders supply one transfer. It waits for the later one.
4. Two transfers follow each other after late production. Both arrivals move.
5. The origin is closed on D2 and D3. The transfer leaves on D4. The destination is closed on the arrival day. The arrival moves to the next open day.
6. With zero transit days, dispatch and arrival are on the first day that is open at both sites.
7. Goods processing takes one day at both sites. Check the dispatch, the receiving operation and `available_at`, also after the horizon. A firm planned transfer keeps its processing interval.
8. Stock keeps the planned dates. A purchase for D3 moves the dispatch to D3. With material checks off, it does not.
9. The supplying order cannot fit or is ejected. The transfer and the receiving operation are unscheduled with the correct messages.
10. Repeat test 1 for a firm planned transfer, a converted transfer and a line with a partial dispatch. Only the rest waits. Use the MRP run from before and from after each change. If two jobs need one unit each and one unit has left, the first job starts on its planned date and the second waits for the rest. Repeat this for a planned transfer that becomes firm and converted before the dispatch.
11. With `material_scope = 'order'`, the first operation waits for the arrival of a part for the second one.
12. Eject a transfer for each fault in §2, point 10. Check the message on the transfer and on the waiting operation. With `fail_fast = true`, the run fails. Let two transfer orders supply each other, also with material checks off. Both are ejected and all other work keeps its times.
13. The verifier rejects a dispatch before the supply is finished, a transit time that is too short and an arrival on a closed day.
14. A transfer supplies a sales line on time, late and not at all. Check the line and the transfer in the summary. Goods processing at the destination makes one line late. Repeat it after firming and after conversion, with the MRP run from before and from after each change. Add direct production, two releases, the exact midnight and goods in transit. Dispatch a transfer in part, dispatch it fully and receive it after the MRP run, and schedule the same MRP run after each step.
15. Build random plants with three sites, closed days, a clock change, goods processing and firm and converted transfers. Recalculate every trip in SQL from the stored rows. Without transfers, the snapshot and result have none. Orders at another site keep their times when transfers are added.

Also resolve rows from memory without a database. Check the edges, material status, ejected supplies and warnings.

## 7. `sched-core` Crate Layout & Error Contract

```
crates/sched-core/
├── Cargo.toml            # Dependencies: rust_decimal, serde, thiserror (zero chrono / chrono-tz)
└── src/
    ├── lib.rs            # schedule(&SchedulingSnapshot), verify_schedule(&snap, &res)
    ├── ids.rs            # ExtKey, SchedTime(i64), OrderRef, OpKey, ResourceType, SetupFrom, RequirementPhase, BookingPhase, AssignmentPolicy, LoadTarget
    ├── snapshot.rs       # SchedulingSnapshot, ScheduleConfig, PreExpandedCalendar, SiteDayTable, LoadBucketDef, Capability, Resource, ResourceGroup, SchedOrder
    ├── result.rs         # SchedulingResult, ScheduledOperation, ResourceBooking, ResourceLoadBucket, SchedExceptionMessage
    ├── error.rs          # Opaque SchedError struct with Backtrace + is_*() predicates (mirrors PlanError)
    ├── validate.rs       # Master-data validation, mandatory is_primary, DAG cycle check, milestone support checks
    ├── intervals.rs      # Sorted half-open [start_at, end_at) interval union, intersection, and working-duration projection
    ├── duration.rs       # Single-round ceiling run_s, SetupFrom matrix lookup
    ├── crp.rs            # Tier 1 infinite-capacity forward & two-pass backward projection & ResourceLoadBucket aggregation
    ├── finite.rs         # Tier 2 finite forward scheduler (M2: 1 primary requirement/op, groups; M4: setup; M5: secondary requirements, capabilities)
    ├── backward.rs       # Tier 2 finite two-pass backward scheduler (M6: Pass 1 + Phase 2a left-shift + Phase 2b right-shift)
    ├── verify.rs         # Independent schedule verifier (Checks 1a/1b–7 across Infinite & Finite modes)
    └── tests/            # Synthetic fixture builder, negative verifier tests, proptest, and milestone regression suite
```

### `SchedError` Predicates (`error.rs`, opaque struct with `Backtrace`)

* **Validation & Input:** `is_unsupported_feature`, `is_precedence_cycle`, `is_invalid_snapshot`, `is_duplicate_key`, `is_missing_reference`, `is_invalid_duration`.
* **Verification (`verify_schedule`):** `is_concurrency_violation`, `is_calendar_violation`, `is_idle_time_violation`, `is_capability_violation`, `is_precedence_violation`, `is_material_violation`, `is_setup_violation`, `is_load_bucket_mismatch`, `is_missing_exception`, `is_invalid_result`.

  * `is_concurrency_violation`: in Finite mode, two operations that hold one resource at the same time. Also two overlapping bookings of one operation.

  * `is_invalid_result`: a malformed result or a wrong status. Examples are a missing or surplus operation row, a wrong start or end, a wrong booking line or quantity, a wrong `status_reason`, and a `late_s` value that disagrees with it. `is_invalid_snapshot` reports only a fault of the snapshot.

  * `is_calendar_violation`: also group bookings that fit no single member.

  * `is_capability_violation`: also a wrong booking target.

  * `is_setup_violation`: also a wrong setup or run duration, a wrong phase order, and, in Infinite mode, overlapping bookings of one operation and phase.

  * `is_load_bucket_mismatch`: a missing, surplus or wrong load row.

  * `is_missing_exception`: a missing, surplus, duplicate or wrongly attributed exception.

  * `is_duplicate_key` and `is_missing_reference`: also a duplicate operation row and a booking of an unknown operation in a result.
