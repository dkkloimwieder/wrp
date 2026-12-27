# WAMN adaptation notes

Material requirements planning (MRP) determines what to buy, make or move and on which dates.
The [MRP document](plan/wamn_mrp_v2_3.md) defines the planning module. The [base catalog](plan/wamn_schema_v0_101.md) defines the operational records.
The [decisions and defaults](../README.md#decisions-and-defaults) describe how the engine handles gaps in these documents.
The first external review keeps PostgreSQL 19 because WAMN main targets PostgreSQL 19.

## Replace the operational tables

WAMN replaces the stand-ins in [migration 0001](../migrations/0001_wamn_base_standin.sql) and [migration 0003](../migrations/0003_sched_base_standin.sql), including their local lookups, seed rows, sequences and triggers.
Keep the MRP tables from [migration 0002](../migrations/0002_wamn_mrp.sql) and the scheduling tables from [migration 0004](../migrations/0004_wamn_sched.sql).
Keep the `sched_run.max_days_early` column and both constraints from [migration 0008](../migrations/0008_max_days_early.sql).
Keep `sched_run.material_scope` and both checks from [migration 0009](../migrations/0009_material_scope.sql).
The default is `operation`. The value `order` requires `material_mode = 'on'`.
Keep `sched_transfer`, its triggers and `sched_exception_message.sched_transfer_id` from [migration 0010](../migrations/0010_sched_transfer.sql).
Keep the six tables of the explanation, their triggers and the new columns of `sched_run` from [migration 0019](../migrations/0019_sched_explanation.sql).
Keep `sched_run.saved_stopped` and its check from [migration 0022](../migrations/0022_saved_stopped.sql).
Keep the columns and checks from [migration 0011](../migrations/0011_planned_yield.sql). See [planned yield](#planned-yield).
Keep the column and the function from [migration 0020](../migrations/0020_whole_units.sql). See [whole units](#whole-units).
Keep the columns, the checks and the function from [migration 0021](../migrations/0021_scrap.sql). See [scrap](#scrap).

The Planning API in `wamn-planning-api` is a stand-in.
In WAMN, generated operations replace the read calls and the import.
Keep the table and column names.

- Master data includes `subsidiary`, `location`, `demand_pool`, `item`, `unit_of_measure_type`, `unit_of_measure`, `vendor`, `customer`, `work_center` and `operation_requirement`.
- Migration 0001 supplies `shift_calendar`, `shift_calendar_window`, `shift_calendar_exception`, `work_center_shift_calendar` and the single row in `system_setting`.
- Trade schedules include `purchase_order`, `purchase_order_line`, `purchase_order_line_release`, `sales_order`, `sales_order_line` and `sales_order_line_release`.
- Movement and stock include `transfer_order`, `transfer_order_line`, `receipt`, `receipt_line`, `lot`, `lot_status`, `inventory`, `allocation` and `allocation_line`.
- Manufacturing definitions include `bom`, `bom_item`, `bom_site`, `bom_revision`, `bom_operation` and `bom_operation_line`.
- Production plans include `work_order`, `work_order_operation` and `work_order_operation_line`.

The stand-ins omit common audit fields, memos, external identities, row versions, item revisions and fulfillment records.
They omit commercial snapshots, payment and delivery terms, address references, contact fields and links to buyers and salespeople.
Purchase and sales lines retain unit prices in `unit_price`. Allocation headers and lines retain `created_at` timestamps to order competing reservations.

Allocation indexes select nonnull references. Inventory identifiers exclude spaces, and a trigger supplies the common pool for individual stock.
Use the WAMN inventory numbering service in place of `inventory_id_seq`.
The stand-in uses `lot_id_seq` to generate lot numbers such as `LOT1`.
MRP reads `lot` and `lot_status` through `inventory.lot_id`. With material checks on, the scheduler checks the expiry of lots pegged to scheduled operations.
Resolve lookup identifiers by code. Give each status family one meaning for open, closed and cancelled states.
The stand-ins add `open` to purchase and sales release statuses and to work operation and operation line statuses.
Releases also use `closed`. A cancelled release has neither flag.

Keep rows without lots when joining inventory to lots. For rows with a lot, require `lot_status.active`.
Convert `lot.expiration_at` to a date in `system_setting.timezone` and subtract one calendar day.
This last usable day must fall on or after `snapshot_date`. Null and `+infinity` mean no expiry.
Treat `-infinity` as expired. For held, closed or expired lots, keep only reserved units in `blocked_inventory`.
For eligible stock, keep reservations in `hard_inventory` by inventory ID. Do not check expiry against the reserved need date.

Keep the planning constraints from migration 0002. Planning records require actual sites, including both ends of transfers.
Planned orders and firm planned orders must match their order type using their own frozen fields.
Later source edits cannot change those fields.
Keep the unique key `(id, item_id, site_location_id)` on `item_source`.
In `mrp_planned_order` and `mrp_firm_planned_order`, reference this key with `(item_source_id, item_id, site_location_id)`.
An order prevents a change to the item or site of its source.

Keep `item_source.priority` as `integer NOT NULL DEFAULT 1 CHECK (priority >= 1)`.
Use 1 for existing rows. Lower numbers mean higher preference. Convert `effective_at`
and `expiration_at` to dates in the planning time zone. Both days count. Allow gaps,
overlapping dates and equal priorities. No constraint across rows is needed.

Attach each work center to one or more shift calendars. Work centers can share a calendar.
MRP combines weekly windows across active calendars and counts overlaps once.
It ignores shift exceptions and daylight saving changes for this estimate.
The scheduler still uses each resource's own `sched_resource.shift_calendar_id` and its exceptions.

Keep the unique key `(id, site_location_id)` on both `sched_resource_group` and `sched_resource`.
Each `sched_resource_group_member` row must include the common `site_location_id` of the group and resource.
Use `(group_id, site_location_id)` to reference the group and `(resource_id, site_location_id)` to reference the resource.
Keep `(group_id, resource_id)` as the primary key.

For a make source, supply `bom_operation.setup_time` in seconds and `run_rate` in base units per hour.
An empty setup time means zero. With capacity off, each work center on a fully rated route needs positive weekly working time.
MRP estimates lead time for each lot from its quantity. With no active operations or any missing rate, it uses `lead_time_days`.

### Planned yield

The base catalog has no planned yield. Add these columns to the WAMN mapping.

| Column | Type | Meaning |
| --- | --- | --- |
| `item_source.yield_pct` | `numeric NOT NULL DEFAULT 100` | Good units per 100 units started. Above 0 and at most 100, with up to six decimal places. Only a make source can differ from 100. |
| `work_order.start_qty` | `numeric(18, 6) NOT NULL` | Units started in the unit of the order. `quantity` holds the good units. |
| `mrp_planned_order.start_qty`, `mrp_firm_planned_order.start_qty` | `numeric(18, 6) NOT NULL` | Units started in base units. Equal to `quantity` for purchases and transfers. |

For existing rows, copy `quantity` to `start_qty`.
The migration rewrites `mrp_planned_order` once. It turns off the write guard of finished runs for this update only.
Give `start_qty` no default in the database. A default hides the missing scrap of a new work order.

Post accepted units to `work_order.built_quantity` and processed units, including scrap, to `production_execution_operation.completed_quantity`.
An operation with an empty `quantity` processes the `start_qty` of its order, without the units that earlier operations lost.
MRP and the scheduler convert built units to processed units before they compare the two.

The import accepts older documents without `start_qty`. A new work order then starts `quantity` units.
For an existing order with equal quantities, `start_qty` follows a new `quantity`. Otherwise it stays, because the lot has its own yield.

### Whole units

`unit_of_measure_type.whole_units` is new, with the default `false`. The base catalog has no such column.
With `true`, each stored quantity of an item of this type is a whole number in the base unit. The application checks this, not the database.

- The SQL function `open_need(quantity, whole_units)` rounds an open need. With the flag it rounds up to a whole number, and else half-up to six places.
- `crates/wamn-mrp/src/whole_units.rs` lists all checked columns and the rows that a plan or an action still reads. Add each new column with a quantity of an item.
- Postings and firming lock the rows of `unit_of_measure_type` and then the rows of `item`, in share mode and in the order of their IDs. A change of the type waits for them.
- A change of `unit_of_measure.conversion_rate` does not wait for a posting. If it makes a fraction, the next MRP run refuses it.

### Scrap

`work_order.scrapped_quantity` and `work_order_operation.scrapped_quantity` are new. The base catalog has no such columns. Both have the unit of the work order, and the order has the sum of its operations.

`post_scrap` in `wamn_mrp::ops` posts lost units. No HTTP action calls it. One transaction does these steps.

1. Refuse more units than are in process.
2. Add the units to the operation and to the order. If the order quantity is above the units that are left, reduce it to them.
3. Post the used parts that the caller names.
4. Free the reservations above the new needs. Reservations on coming orders become free before those on stock, and the newest first. For the output, the last need loses its units first.
5. Close an order without units in process.

- A closed order takes no build. If no unit is left, `post_scrap` is the last chance to post used parts. Parts that nobody posts stay in stock.
- The operation of each used part must be open. Post the parts of an operation before it closes.
- A loss must be exact with six decimal places in the unit of the work order. Used parts must be exact in the units of the input line, the stock and each partly used reservation. One piece of a carton of 12 is refused, and three pieces are accepted.
- If the rest of a reservation in pallets or cartons is not exact, the reservation keeps only whole ones. The next reservations keep the rest.
  After the loss of one unit, a single pallet of 96 pieces is free, because nothing changes the unit of a reservation.
- The SQL function `open_part_need` gives the open need of a job line. MRP, the postings and the scheduler use it.
  Its last argument has the units that earlier operations lost. Give this sum as a plain column from a `LATERAL` part with `OFFSET 0`. Otherwise PostgreSQL calls the function for each line, which takes many times as long.
- Conversion stores the need of one started unit in `work_order_operation_line.quantity_per_unit`. Without this ratio, the need after a loss comes from the rounded need of the conversion.
  It can then be one part too high for each line, but never too low. This concerns orders converted before migration 0021, ratios such as 1 / 3 and parts below a phantom.
- The import refuses a work order whose `scrapped_quantity` is not the sum of its operations.
- A build or a loss locks its rows `FOR NO KEY UPDATE`. So it does not wait for a run that stores its plan. A receipt still locks its purchase line and the releases `FOR UPDATE`.

## Adapt work center capacity

Keep [migration 0006](../migrations/0006_plan_capacity.sql) when replacing the stand-ins.
The base catalog at version 0.101 defines work centers and operation rates.
The stand-in adds the shift calendars, their work center links and the single settings row.
The catalog lacks both capacity columns on `work_center`. Add them to the WAMN mapping and preserve the import defaults.

| Table | `plan_capacity` (boolean) | `capacity_limit_pct` (numeric) |
| --- | --- | --- |
| `system_setting` | Defaults to false. A run can override it. | Defaults to 90. |
| `work_center` | Defaults to true. False removes the shared limit when the run plans capacity. | Null uses the system limit. |
| `mrp_run` | Records the effective switch. Older runs default to false. | No column. |

Require a nonnull switch on each table and a nonnull system limit. Accept limits from 1 through 100 inclusive.

Keep both columns from [migration 0007](../migrations/0007_capacity_buffer.sql) on the single row in `system_setting`.

| Column | PostgreSQL type and default | Use in MRP |
| --- | --- | --- |
| `capacity_buffer_days` | `integer NOT NULL DEFAULT 0` | Accept zero or more site working days. With capacity on, copy the value to `CapacityInput.capacity_buffer_days` for new make lots that cover sales or forecasts. |
| `max_plan_rows` | `bigint`, default `NULL` | Accept a positive limit on planned orders plus requirements. Null means no limit. Copy the value to `PlanningSnapshot.max_plan_rows` on every run. |

Keep `combine_days` from [migration 0012](../migrations/0012_combine_days_setting.sql) on `system_setting` and `mrp_run`.
Both columns are nullable integers with a minimum of zero. The base catalog has neither column.
Null means that each item uses its own planning policy. A number replaces the lot sizing of items with only make sources during extraction.
Read `item_source.active` for this check and ignore the dates of the sources.
`mrp_run` records the number that the run used. Older runs keep null.

With capacity off, keep the weekly lead time estimate and skip the following capacity reads and checks.

With capacity on, MRP reads three scheduling tables from migration 0004 in its extraction transaction.
Use `sched_resource_group.work_center_id` to find the group and `sched_resource_group_member` to find its members.
Count active `sched_resource` rows only. An empty group provides no time.
Without a group, look for a direct `sched_resource.work_center_id` link.
Only if both links are absent, use the center's own calendars as one station.
Read `shift_calendar`, `shift_calendar_window` and `shift_calendar_exception` for actual daily hours.
If a resource supplies time but the work center lacks regular shifts, use the resource hours for placement.
Use `lead_time_days` for the whole revision when estimating its lead time.
Use the planning time zone and include only time from the snapshot onward.
Apply dated exceptions through the last forward search day, 1,830 calendar days after `calc_horizon_date`.
For later dates, use only the weekly pattern, even for existing orders.
MRP reads no scheduler bookings. It counts shared resources at each center and warns once.

In a subsidiary simulation, start with work centers at sites that match `location.subsidiary_id`.
Select routes by the site of the BOM revision. For fully rated replenishment routes, add every work center, including those of another subsidiary.
Read each center's calendars and limits. If a center is missing, fail extraction and name both the operation and the center.
Include orders from other subsidiaries when any outstanding operation uses a selected center.
Reserve their hours without adding their receipts to local supply.
If MRP must reconstruct an order, include all its outstanding operations and their calendars.
Keep stored hours of included orders at both selected centers and extra centers used for reconstruction.
The extra calendars do not expand the order selection.

For all open work orders, include `start_qty` and `work_order_operation` targets, units, setup and rates.
Read `production_execution_operation` for progress even when the work order already has planned dates.
Join `production_execution_operation.production_execution_id` to `production_execution.id`.
Count an operation as running when its execution step starts by the snapshot and neither row has an `ended_at` value.
Convert quantities to base units before comparing completed units with built output.
Reject incompatible units even when no quantity remains.
Keep `bom_operation_id` and the work center link through conversion so MRP can match the original bookings.
Compare the full duration of each outstanding operation with its own stored seconds, even if several operations share a center.
Check stored dates in `work_order_operation.line_number` order, including closed operations. Ignore the current BOM sequence.
Consecutive operations can share a day.
If one operation's last booked day follows the next operation's first booked day, reconstruct the whole order.
The catalog permits manual operations without BOM links. Reconstruct hours when operations no longer match.

Keep three load tables. Each `load_date` uses the planning time zone. Store durations as whole seconds in `bigint` columns.

* `mrp_planned_order_load` records `load_s` by planned order, BOM operation and date. Keep `work_center_id` and the foreign key to the order within its run.
  Before writing, check `release_date <= load_date < receipt_date` and require positive seconds.
  Check each operation's work center and total seconds against the route, even when the daily totals agree.
* `mrp_firm_planned_order_load` copies those bookings under the firm planned order ID in the firming transaction. An order from a late lot has no rows there. Keep them through conversion independently of run retention.
* `mrp_capacity_load` records only days with load by run and finite work center. `capacity_s` applies the percentage. `existing_s` counts earlier commitments and `load_s` includes new lots.
  A late lot reserves no hours, so neither table has rows for it. Its receipt date is only an expected finish.
  Keep `0 <= existing_s <= load_s <= greatest(existing_s, capacity_s)`.

Keep the output guards on both run tables. Allow `capacity_delay` in `mrp_action_message` and link it to the lot's `mrp_supply` row.

## Adapt the standard cost

Keep the columns and the table of [migration 0013](../migrations/0013_cost.sql). The base catalog at version 0.101 has no costs or rates.
Section 4.6 of the [MRP document](plan/wamn_mrp_v2_3.md) defines the calculation.

| Column | PostgreSQL type | Use |
| --- | --- | --- |
| `item.unit_cost` | `numeric`, default null | Purchase cost of one base unit. Purchase order prices stay separate. |
| `work_center.labor_rate`, `work_center.overhead_rate` | `numeric`, default null | Cost of one hour of station time for setup and run time. These columns are the only place for rates. |
| `item_source.standard_lot_qty` | `numeric(18, 6)`, default null | Units started in a normal lot, for make sources only. |
| `item_source.unit_cost` | `numeric`, default null | Price of this vendor for one base unit, for buy sources only. It wins over `item.unit_cost`. See [migration 0030](../migrations/0030_vendors.sql). |

A null value means that nobody entered the cost. Do not replace it with zero.
All amounts use one currency. Before you use the costs with several subsidiaries, decide how to handle their currencies.

`item_standard_cost` contains calculated data. Only `wamn_mrp::calculate_standard_costs` writes it.
Its foreign key deletes the row together with an unused source. Exclude the table from the generated write operations.
`total_cost` is a generated column. `cost_date` is the date that selected the sources and BOM revisions.
Before it reads, the calculation locks `item_source` in `EXCLUSIVE` mode and then this table in `SHARE ROW EXCLUSIVE` mode.
A second calculation waits. Changes of item sources and the storage of rows that reference one also wait, for example MRP results. Reads continue.
A transaction that needs both tables must lock `item_source` first. Otherwise a deletion of a source can end in a deadlock.
The calculation reads costs, rates, setup times and run rates with 15 decimals. A setup time or run rate of 1000000000000 or more is an error.

## Adapt the simulation

Keep these tables. Only `wamn-sim` writes them. Exclude them from the generated write operations.

| Migration | Tables and columns |
| --- | --- |
| [0014](../migrations/0014_simulation.sql) | `sim_run`, `sim_result`, `sim_item_cost` |
| [0015](../migrations/0015_simulation_warnings.sql) | `sim_run.warnings` |
| [0016](../migrations/0016_simulation_cancel.sql) | `sim_run.cancel_requested_at` and the status `canceled` |
| [0017](../migrations/0017_simulation_charts.sql) | `sim_daily`, `sim_site_daily`, `sim_line_result`, `sim_item_stock`, `condition_number` and `condition_name` in `sim_result` and `sim_item_cost`, `sim_result.extra_days` |
| [0018](../migrations/0018_simulation_cases.sql) | `sim_case` and its triggers, `sim_run.calculation_started_at`, `sim_run.seconds_per_replan`, `sim_run.open_replans`, `sim_run.start_data` |
| [0021](../migrations/0021_scrap.sql) | `sim_result.scrapped_value`, `sim_result.reduced_orders`. Both are null for an older run. |
| [0024](../migrations/0024_simulation_days.sql) | `sim_item_daily` and `sim_center_daily` with their triggers. New runs write nothing to `sim_item_stock`. That table only keeps the weekly rows of older runs. |
| [0030](../migrations/0030_vendors.sql) | `sim_vendor_result` with its triggers. The same migration adds `on_time_pct` and three columns with days late to `item_source`, and the table `vendor_performance`. Only the simulation reads them. |
| [0031](../migrations/0031_simulation_late_days.sql) | `sim_late_reason` and `sim_late_line` with their triggers. Both have no rows for an older run. |
| [0032](../migrations/0032_simulation_item_check.sql) | `system_setting.holding_cost_pct`, `sim_item_check` and `sim_center_week` with their triggers |
| [0033](../migrations/0033_simulation_held_hours.sql) | `held_seconds`, `gap_seconds` and `late_days_behind` in `sim_center_week`. All three are null for an older run. |

Also keep the triggers of migration 0017. They refuse each change of a finished run and of its results. Only the delete of the run removes them.
The [simulation document](plan/wamn_sim_v0_1.md) defines the loop and the results.

- One database session owns a run from its start to its end. It holds the advisory lock `WAMN-SIM`, the 64-bit number of these eight ASCII bytes. Reserve this key.
- This lock does not stop MRP, scheduling or postings. The simulation reads its data once, in one read-only transaction.
- The calculation needs one process for the whole run, with several threads and minutes or hours of time. It cannot continue after a stop.
- Call `wamn_sim::fail_lost_runs` when a service starts. It marks runs without a lock as failed, or as canceled after a request to cancel them.
- Stop and delete runs only with `wamn_sim::cancel_run` and `wamn_sim::delete_runs`. They lock the row of the run, so a cancel and the end of a run never contradict each other. The third way is a [clear](#run-cleanup-and-retention). It locks the complete table `sim_run` and then deletes all simulations.
- `sim_item_cost`, `sim_line_result`, `sim_item_daily` and `sim_item_stock` refer to `item` and `location`. PostgreSQL refuses the delete of an item with simulation results. Every item with a source has a row in `sim_item_daily` for each run, also without sales and stock. Delete the run first, which also deletes its results. `sim_site_daily` refers only to `location`.
- `sim_line_result` has the IDs of the sales line, the order and the customer without a foreign key. A planner can delete them after the run. It also has the numbers of the order and of the line. [Migration 0026](../migrations/0026_simulation_live_order_numbers.sql) fills them for older runs.
- `sim_run.settings` contains the complete settings. `sim_late_reason` also refers to `vendor`. `sim_result.work_centers`, `sim_center_daily`, `sim_late_reason` and `sim_late_line` have the ID of each work center without a foreign key.
- All values use one currency.

## Replace the posting commands

[ops.rs](../crates/wamn-mrp/src/ops.rs) supplies two stand-ins for base catalog commands. Neither writes the inventory transaction history in `inv_trx`.

`receive_po_line` posts a purchase receipt and moves eligible reservations to stock before releasing any free balance. Inspection stock keeps its reservations.
If a receipt strands a hard reservation on another release, the whole receipt rolls back.
Apply named receipts first. Apply unnamed quantities to closed release balances before open releases, in schedule order within each group.
For undated demand, use the local posting date as Day 0 during reservation rollover.

The stand-in allows over-receipt and over-fulfillment but has no fulfillment command. Extraction floors the remaining line quantity at zero.
Attribute cumulative fulfillment once to closed releases, then open releases, then the line remainder. Use schedule order within each group.
At adoption, the WAMN fulfillment command must preserve or retire hard reservations in the same transaction.

`post_build` records actual input consumption and good output independently. It moves output reservations to the new stock and rejects reservations above remaining input demand.
Check each withdrawal, including reserved stock. Stock without a lot needs no lot check.
For stock with a lot, require `lot_status.active`. A lot can have no expiry date.
If `lot.expiration_at` has a value, convert it and `completed_at` to local dates in `system_setting.timezone`.
The build must finish before the expiry date. A failed lot check returns the insufficient stock error and the build posts nothing.

Use WAMN posting transactions for inventory history, business line links, reversals and transfer receipts.
Make sure that allocations match item, site and pool and fit both remaining supply and remaining demand.
Extraction and posting use `exact_base_quantity` for allocations. An incompatible unit or inexact product produces an error with the allocation number and ID.
For a partial reservation transfer, both the transferred quantity and the remainder must convert exactly.
The posting commands sum converted quantities with PostgreSQL `numeric` so allocation ID order cannot affect reservation totals.

The quantity and the conversion rate together determine the precision needed for a posting.
For example, `999999999999.999999 * 0.99999999999 = 999999999989.99999900000000001`.
The rate has only eleven decimal places, but the product needs 29 digits.
Without the decimal point, those digits form a number too large for the 96-bit integer that `rust_decimal` uses.
The stand-in rejects the posting before it can move stock or reservations.
An intermediate reservation sum or balance can exceed this limit despite a representable total.
The order of withdrawals can then affect whether a posting succeeds. Extraction can also reject a reservation sum after a successful posting.

## Keep the module boundaries

In production, only [`wamn_mrp::run()`](../crates/wamn-mrp/src/run.rs) writes and publishes a plan.
The `test-util` feature exposes the individual stages and their handles for tests and benchmarks.
Production callers can still read results with `persist::load_run`.

1. Snapshot. A snapshot captures planning inputs at one instant. Pass only a reference to `PlanningSnapshot` into `mrp-core`.
2. Extraction. Adapt [extract.rs](../crates/wamn-mrp/src/extract.rs) and its [queries](../crates/wamn-mrp/src/extract/) to the catalog in one `REPEATABLE READ READ ONLY` transaction. Preserve release identity and convert quantities to base units before aggregation.
3. Persistence and publication. Map [persist.rs](../crates/wamn-mrp/src/persist.rs) to the module tables. Keep output immutable. Keep the counter comparisons and publication in one transaction in [control.rs](../crates/wamn-mrp/src/control.rs).
4. Firming. Keep each order's `item_source_id`, route, quantity, dates and inputs.
   Keep the unique `origin_planned_order_id` claim and frozen component and dispatch inputs in
   [firm.rs](../crates/wamn-mrp/src/firm.rs). A retry returns the same firm planned order even after
   a newer publication.
   [undo.rs](../crates/wamn-mrp/src/undo.rs) cancels firm planned orders and keeps their rows. If the claim is cancelled
   and its run is still authoritative, firming sets the same row back to firmed and increments the counter.
   Check whole units before this change, because a cancelled order does not count when an item gets whole units.
5. Conversion. Route [convert.rs](../crates/wamn-mrp/src/convert.rs) through WAMN order creation in
   the transaction that changes the status of the firm planned order. Use its frozen route.
   Reject cancelled firm planned orders and return the original order on retry.

Under default 37, firming uses the published snapshot without revalidating live demand. The next run
reflects operational changes.
If the snapshot metadata update fails before commit, remove only the new file.
If the commit outcome remains uncertain, keep the file because the run can already reference it.

## Direct snapshots

If you build a `PlanningSnapshot` directly, supply complete group and period order quantity (POQ) windows and full forecast history.
The planner cannot recover rows that the caller omits.

- Capacity. Omit `PlanningSnapshot.capacity` for the original plan.
  Otherwise supply each center's weekly hours and dated exceptions, routes with rates, stored hours and remaining operations for orders without usable bookings.
  Include dated exceptions from the snapshot through the [last forward search day](plan/wamn_mrp_v2_3.md#daily-placement-of-make-lots).
  Follow the [existing order rules](plan/wamn_mrp_v2_3.md#hours-of-existing-orders) for subsidiary scope and reuse of bookings.
- Dated sources. Include all active sources, even outside the calculation interval.
  Each in-scope node that needs a route must have an active source valid for at least a day
  from `snapshot_date` through `calc_horizon_date`. Otherwise the run fails with
  `MissingRoute` on Day 0. Only make sources satisfy a phantom's route requirement.
  At each in-scope node that needs a route, include all active sources that touch the
  interval, including backups. Supply each transfer origin and each make source's
  BOM revision and components. The graph combines their links even when the sources
  never share a day. The planner skips the revision check for nonphantom nodes with method `none`.
- Yield. Copy `item_source.yield_pct` to `ItemSource.yield_pct`. Serde reads a missing value as 100 and omits 100 on write.
  For an existing order with a yield loss, set `SupplyOccurrence.start_qty` to the units started for the whole order in base units.
  All other supply quantities are good units.
- Priority. Copy `item_source.priority` to `ItemSource.priority` as a `u32`.
  Validation rejects zero. Serde reads a missing value as 1 and omits 1 on write.
- Dates. Use the shortage need date, the first need date for a group or POQ, Day 0 for a reorder
  and the refill day for safety stock. Limit the lookup to the calculation interval.
  Keep the original scheduling date unless the lookup falls in a gap. In a gap, use
  the latest earlier day in the interval with a valid source, or the first later day
  if none came earlier. Schedule for that day with the usual calendars and fence.
- New orders. For the quantity still to cover, size each candidate's lots with its own
  minimum, maximum and multiple. With capacity on, place fully rated make lots with the shift hours alone. Hours of other work never change the source.
  Schedule other lots with their own lead times and calendars.
  Use the latest available date of each source's lots. Keep the chosen source
  for every split, even if a fence moves release past expiry.
- Reorder point. An ROP lot has no need date. Apply the gap rule to Day 0 and skip
  the on-time check. Choose the lowest priority number, then the earliest available
  date, then the lowest source ID.
- Shortages and safety stock refills. With capacity on, a make source must supply every lot after processing by the original need or refill day. Count no hours of other work.
  For other sources and runs, check that every required release falls on or after `snapshot_date + planning_time_fence_days`.
  For a refill, all lots must also be available by the original refill day, including Day 0.
  Among sources on time, prefer the lowest priority number, then the earliest available date. If all are late, compare
  dates first, then priority. The lower source ID breaks a tie. Use this rule for
  both immediate and later refills.
- Phantoms. Apply the date and gap rules to make sources alone. Choose by lowest priority
  number, then lowest source ID. Expand that BOM on the original need date.
- Late receipts. Only `planning_method = 'mrp'` uses the fastest source to set a cutoff.
  Methods `none` and `rop` have no attainable-day cutoff.
  For a separate need or refill, use the gap after supply through its own day.
  For L4L and POQ with `combine_days` above zero, the first shortage starts a group.
  Count overdue dates as Day 0 for grouping. Combine needs for the same item, site and pool
  within that many calendar days while they share a valid source and fit the split limit.
  Add the open quantities of all members after supply through
  the first day only. Later receipts cannot reduce this quantity, even if on time for another member.
  For each valid source, size legal lots with its own minimum, multiple and maximum.
  With capacity on, size all lots for the open quantity together. Exclude later POQ needs.
  With capacity off, L4L and POQ use one lot for the smaller of the open quantity and the effective maximum.
  Without a maximum, use the open quantity.
  For FOQ, repeat the full legal split of the fixed quantity until the lots cover the open quantity.
  With capacity on, place fully rated make lots with the shift hours alone. Count no hours of other work.
  Schedule other lots with their own lead times and calendars. Apply the fence and goods processing in both cases.
  Take the latest available date per source. The earliest of these dates sets the cutoff once per group, separate need or refill.
  Keep it fixed as late receipts reduce the gap.
- Group receipts. Keep the latest group cutoff so far for each item, site and pool.
  Raise this running cutoff to the availability date of any later lot ordered for the group.
  Each member can take supply through its own day and late receipts through the running cutoff.
  Size new lots for the remaining gap. Use the group's own cutoff for POQ and source selection.
  For safety stock, count on-time supply before testing the remaining gap. Count each free receipt once through the later of the attainable refill date and the running cutoff.
  With capacity on, apply this rule to eligible receipts beyond the calculation horizon too.
  With capacity off, limit those receipts to the running cutoff.
  The future supply rules below specify which receipts qualify.
- First dates. `SupplyOccurrence.wanted_date` keeps a late order for its first need. No column stores it.
  Read `requested_at` of the purchase line and `required_completion_at` of the work order.
  For a firm planned order and its converted order, also read the first need from the pegs of the run that planned it. Keep that run as long as the order is open. If you delete it, first copy both dates to `first_need_date` and `refill_date` of the firm order, as a clear does.
  Without a first date, an order counts from its expected date, and MRP can order again for an earlier need.
  For a refill of the safety stock, also read `suggested_date` of its `capacity_delay` message into `SupplyOccurrence.refill_date`. Without it, MRP orders a late refill again on each day.
- Overdue receipts. Every open order past its receipt date counts on Day 0. MRP waits for an order that never comes, so somebody must cancel it.
- Firm planned orders. Copy `mrp_firm_planned_order.item_source_id` to `SupplyOccurrence.item_source_id`.
  Include the source for the same item and site even after expiry or deactivation.
  For an inactive source, set `active = false` and omit its vendor calendar. Use the frozen dates and lines.
  The stored ID alone gives no coverage for new orders.
- Opening stock. Sum free units by item, site and pool. Use `OpeningStock.free_qty` for stock
  without a lot or with no expiry. Put each expiring lot in `OpeningStock.expiring` by lot ID.
  Give it a positive `free_qty` in base units and the same `last_usable_date` across all pools and sites.
  Version 2 snapshots can omit the map when empty. Receipts and planned orders never expire.
- POQ. A group, separate need or refill triggers a window of `W` calendar days.
  For a group, start the window on the first need date and look ahead after the last member.
  Apply the gap rule to each later need. Stop each candidate's window before the first
  need that excludes it. Size and schedule each candidate and choose a source.
  Use the latest available date of the chosen splits.
  If that date falls on or before a later need's date, keep the need without checking its cutoff.
  Otherwise, check the cutoff for any quantity still open after free supply through the need date.
  Stop before the first need that fails this check. Keep earlier needs
  on the same date. Size and schedule the shorter window with the same source.
  Check the latest available date against every cutoff in the shorter window, including the trigger's cutoff.
  If the lots miss any cutoff, size once for the trigger alone on the same source.
  Keep the floor for a shortage. A refill already accounts for the floor.
  Check the final lots even if the window stays the same.
  If availability falls after both the trigger day and its cutoff, compare all valid sources again.
  Size and schedule only the remaining shortage or refill gap. Exclude later needs and add no floor.
  See rows 137 through 140, 146, 147, 153 and 154 in
  [the regression suite](plan/wamn_mrp_v2_3.md#5-phased-delivery-sequence--mandatory-regression-suite).
  Refill sizing counts stock on the check day and misses any loss from expiry later in the window.
- Receipts. Set `SupplyOccurrence.received_qty` in base units. Count each purchase receipt once.
  Give each release its named receipts and its share of unnamed receipts. Leave the rest on the line.
  Use built output for work orders and the quantity already dispatched for transfers awaiting dispatch.
  Use zero for transfers in transit and firm planned orders.
- Receipt advice. Copy `purchase_order.vendor_id` to `SupplyOccurrence.vendor_id` for lines
  and releases. Copy `work_order.bom_id` to `SupplyOccurrence.bom_id`. For transfers awaiting
  dispatch, supply `src_site_location_id`. Match active sources by item, site, route type
  and vendor, BOM or origin on the physical receipt date. Use `revised_eta_date` first,
  then `fixed_receipt_date`, without a horizon cutoff. Exactly one match supplies the
  minimum and multiple. For purchases, use the matched source's vendor calendar.
  Do not use priority to break ties or look up a different day to fill a gap.
  With no unique match, apply no minimum or multiple and use the site calendar.
- Withheld units. Set `SupplyOccurrence.withheld_qty` to the base units reserved for demand
  beyond the calculation horizon that you omit from the snapshot. Exclude these units from
  `remaining_qty`. Both `received_qty` and `withheld_qty` default to zero and must be nonnegative.
- Work in progress. Set `SupplyOccurrence.started` to true only for a work order with built output
  or consumed input. The planner rejects `started = true` on any other receipt type.
  The default is false.
- Make sources. Set both `ItemSource` fields `lead_time_fixed_days` and `lead_time_per_unit_days` or leave both empty. Only make sources accept these estimates. See [section 4.1](plan/wamn_mrp_v2_3.md#41-scheduling-calendars--precision-contract).
- Calculation bounds. Use `lead_time_days` even for a make source with an estimate. Start at the display horizon and the following day. Carry both dates through each route.
  At each MRP level with L4L or POQ, extend both bounds by `W - 1` calendar days.
  Use the longest of one day, `combine_days` and the applicable POQ period for `W`.
  Apply `system_setting.combine_days` or the run option to the policies first.
  Use only the dependencies of each source. Purchases and transfers from outside the scope
  start at the display dates. Other transfers use their origin's bounds.
  Production starts at the latest bounds of its own components.
  Use only active sources that touch the current calculation interval, regardless of priority.
  Take the latest of each bound across those sources at the node.
  Include future source periods beyond the current horizon when you identify gaps.
  To set the gap limit, schedule only the sources that touch the current interval.
  Start at the display date and use each source's calendar and `lead_time_days`.
  The latest receipt date sets the limit.
  Exclude the fence, processing and component delays from this limit.
  For phantoms, use only make sources and the display date itself.
  If a gap starts by this limit, extend the first bound through the next source's effective date.
  Repeat when the longer horizon reaches another active source's start date.
  Section 2.5 of the MRP document gives the warnings for source expiry and estimated releases.
- Forecast history. A bucket holds a forecast for one date. Include all earlier common pool buckets and eligible sales, including fulfilled sales. Competing sales can link multiple windows.
  For undated sales lines, use `snapshot_date` for open units.
  Count fulfilled units on that date only if the header and line are open and no release exists.
- Forecast matching. Default 40 anchors the window on the sale date `s`. Match buckets in `[s - back, s + fwd]` backward from `s` first, then forward.
- Future dates. Include buckets and sales through `calc_horizon_date + forecast_consume_back_days`. Later sales can consume earlier buckets and prefer nearer ones.
- Demand. Default 41 keeps positive residual forecasts on their original dates from
  `snapshot_date - forecast_consume_back_days` through `calc_horizon_date`. Older and later buckets
  only affect matching. Zero buckets, project forecasts and fulfilled sales add no demand.
- Reservations. Database extraction withholds stock for sales beyond the cutoff. If a direct caller supplies an explicit hard allocation for a later sale, the planner retains that requirement and its assignment.
- Future orders. From current demand, follow matched hard allocations through work orders and transfers awaiting dispatch. Include outstanding inputs and reservations at every level. Goods in transit need no further origin stock.
- Future supply. Follow hard allocations from demand inside the horizon through work order inputs
  and transfer dispatches. With capacity on, also follow open work orders and transfers awaiting dispatch beyond the calculation horizon.
  Include firm planned production and transfer orders. For transfers, require both sites in scope and keep the origin dispatch requirement.
  Keep all open inputs, reservations and supplying orders at each level even when a later sale reserves the whole output.
  Include the inputs of planned orders that supply these needs. For each
  retained need, use eligible receipts after the cutoff before free stock or other ordinary supply.
  Use only dependable free receipts available by the need date.
  Purchase receipts, firm planned purchase orders and goods in transit qualify.
  For production receipts and transfers awaiting dispatch, verify that the snapshot includes all open inputs.
  Include firm planned production and transfer orders in this check.
  For each verified receipt, call `SupplyOccurrence::dependent_order()`.
  If it returns `Some(order)`, insert `order` into `snapshot.retained_orders`.
  The planner requires this entry even for an order with no open inputs.
  Include verified distant receipts even at nodes without retained needs. After the ordinary queue,
  groups can use their remaining free units through the running cutoff. Apply the safety stock rule above to refills.
  With capacity on, separate MRP needs can use the remaining units through their individual cutoffs.
  Count all on-time supply before setting each cutoff. With capacity off, separate needs skip these remaining units.
  With capacity on, the reorder position includes all dependable unreserved receipts beyond the horizon.

## Preserve output and quantities

Keep each demand key linked to the row that extraction reads.
A planned work order and a planned transfer share `demand_planned_order_id`.
Read the order type from the planned order in the same run.
Use `mrp_supply` for the supply that a requirement enables, a peg assigns or a message names.
Keep transfer legs separate even when they share a line.
Free stock uses `supply_type = 'inventory'` with the item, site and demand pool.
Include `lot_id` in `mrp_supply_identity` so each expiring lot has its own row alongside the aggregate.
Keep the foreign key to `lot(id)`. Allow `lot_id` only on inventory supply with no `inventory_id`.
If a source row disappears between extraction and persistence, the foreign key rejects the write and the run fails.

Link the lot's soft pegs and `expiring_stock` message to the same supply row.
The message gives the last usable day in `scheduled_date` and the unused units in `scheduled_qty`.
Both suggested fields stay empty. `load_run` rejects a lot target if its item, site or pool differs from the message.

Keep `cancel` and `decrease_qty` as advice. Neither changes an order.
Both give the whole outstanding balance in `scheduled_qty` and leave `suggested_date` empty.
Read `suggested_qty` as the new balance. Both balances include withheld units.
A cancellation suggests zero and requires zero withheld units.
A receipt can have a separate date message and a `decrease_qty` message.

Conversion records the header in `converted_purchase_order_id`, `converted_work_order_id` or `converted_transfer_order_id`.
Keep that header while the firm planned order refers to it.
The origin IDs must survive removal of the original run.

The first review rejected the UUID ordering concern. [Cargo.lock](../Cargo.lock) pins `uuid` to `1.29.3`.
Within one process, `Uuid::now_v7()` guarantees creation order through a shared 42-bit monotonic counter.
Keep this behavior without extra sequence columns, a custom generator or a separate ordering abstraction.

Conservation means assignments cannot exceed supply or demand. The planner returns a `PlanError`
if an internal check fails. Use `PlanError::is_internal_invariant()` to identify these failures.

Preserve intermediate precision. Round each final component requirement half-up once to six decimal places. For an item with whole units, round it up once to a whole number.
For work orders, apply the scrap allowance once in the line unit. Subtract actual consumption before conversion to base units.
If the initial positive requirement rounds to zero in base units, reject it. A simulation goes on with 0.000001 instead, because scrap can leave very small orders.
If the gross input rounds to a positive quantity and the balance rounds to zero, the job has no remaining demand for that input.
Material issues can precede production. Never rebuild existing work order inputs from the BOM or infer consumption from remaining output.
If unfinished output needs more material, record the extra requirement on the work order.

A peg assigns a quantity of supply to demand. PostgreSQL rounds excess fractional digits on assignment to `numeric(18, 6)`.
If a peg quantity cannot fit exactly, persistence rejects the result before writing. It never rounds peg quantities silently.

## Coordinate planning and posting

Each read of start data by MRP, the scheduler and the simulation begins with `LOCK TABLE mrp_run IN ACCESS SHARE MODE`. Reads and runs do not wait for each other because of it. A deletion with TRUNCATE takes the exclusive lock on `mrp_run` first, because TRUNCATE is not safe for a transaction with an older state.
The session advisory lock admits one authoritative run at a time. Reserve its key and keep the session through publication.
Lock `mrp_planning_control` first for authoritative admission, publication, firming, unfirming and conversion.
For conversion and unfirming, lock the firm planned orders next.
The save of an MRP run or a schedule holds `FOR KEY SHARE` on the firm orders that it names. `FOR UPDATE` conflicts with this lock and waits for the complete save.
For this reason, unfirming uses `FOR NO KEY UPDATE`.
Operational postings read the timezone without locking planning control. Use a fixed order for locks on orders, releases, allocations and inventory.

MRP runs `ANALYZE` on five result tables after each successful run and two more with capacity on.
The database role that runs MRP must own each table or have the `MAINTAIN` privilege on it.
Always include `mrp_planned_order`, `mrp_supply`, `mrp_requirement`, `mrp_pegging` and `mrp_action_message`.
With capacity on, include `mrp_planned_order_load` and `mrp_capacity_load`.
If the role lacks both ownership and the privilege, PostgreSQL skips that table and issues a warning.

MRP and scheduling read `system_setting.timezone`, initially `UTC`. Each `sched_run` records the zone it used in `planning_timezone`.
`wamn-mrp set-timezone` checks the name against `pg_timezone_names` and writes `system_setting.timezone`.
During an authoritative run, `set-timezone` fails because it requests the same advisory lock in shared mode.
Simulations can run concurrently. After publication, conversion uses the current timezone to map frozen dates to local midnight.

Preserve the frozen manufacturing revision and input quantities. Require active site approval and enforce work center site membership.
If a frozen input lacks a matching source line, assign it to the first active operation. Keep its frozen line number.
The firm planned order line retains the original BOM reference. The work order input has no BOM
reference in this case.
When conversion creates the order, report each fallback with its frozen line ID, line number and
operation number.
Retries return the order without repeating the notices.

With both planned dates, manual and converted jobs keep their full interval until the first build or material issue.
After recorded progress, count working days from the later of planned start and Day 0 to planned end.
If either planned date is missing, MRP estimates the remaining duration from open operations.
Convert the remaining output to each operation's unit. If the unit is empty, use the work order unit.
With no open operations or any missing rate, the duration stays unknown.
With capacity on, leave the duration estimate unknown if any open operation's work center lacks regular shifts.
Still validate operation rates, setup times and units. Keep the original start and receipt dates.
Firm planned work orders and operational work orders retain known
production time even without material inputs.
Firm planned orders keep their frozen receiving time. Operational orders store the physical receipt
date.
At order creation, apply the current receiving time on the destination calendar to that receipt date.
If availability changes, report the frozen date and the new date. Retries return the order without recalculating availability.
After conversion, the next run uses current receiving time and shows the effect on projected coverage.

For transfers between subsidiaries, the proof of concept creates one transfer order. The firm
planned order retains the intercompany flag.
Both the stand-in and the catalog identify the two sites on `transfer_order` without a separate intercompany flag.

## Schedule publication

Publication updates `sched_planning_control.authoritative_run_id`.
For a planned order, use the date of its first need, less goods processing, but not after the receipt date. Without a need, use the receipt date. Conversion stores the same date in `required_completion_at`. Do not read `past_due`.
For a work order, use `required_completion_at` for the due date. If it is missing, use the horizon end.
Ignore `planned_end_at`, which is a result of planning and not a requirement.
Read `sched_resource_booking` for individual shift segments.

In `sched_exception_message`, use `sched_order_id` to find all messages for an order in a run.
Operation messages also set `operation_schedule_id`. Order messages, including header faults, leave it null.
A capacity overload leaves both IDs null and names a resource or group.
A message about a transfer sets only `sched_transfer_id`.

Read `sched_transfer` for the dispatch and arrival of planned transfers, firm planned transfers and transfer order lines.
The scheduler reads `transfer_order.dispatch_at` and `delivery_at` and the open balance `quantity - fulfilled_quantity` of each line.
It does not write them. WAMN decides how a planner applies the scheduled dispatch to a transfer order.
If `fulfilled_quantity` grows after the MRP run, the scheduler treats these units as goods in transit that arrive at `delivery_at`.
If one of the two dates is missing, the scheduler uses `item_source.lead_time_days` of the only active transfer source for the route, as MRP does.
A converted transfer uses line 1 of its transfer order, because conversion creates one line.

A finite run also stores its explanation in `sched_start_reason`, `sched_gap`, `sched_center_day`, `sched_sale`, `sched_holder` and `sched_holder_sale`.
Read `sched_run.explained` first. If it is false, these tables have no rows for the run.
If `sched_run.saved_stopped` is true, some large parts and orders have no saved values, because the calculation reached its limit.
`sched_sale` refers to `sales_order_line`, `sales_order` and `customer`. PostgreSQL refuses their delete while a schedule refers to them, as it does for `mrp_requirement`.
All these tables start their primary key with `sched_run_id`. Without late sales, a schedule with 100,000 operations adds about 160,000 rows (35 MB).
`sched_holder_sale` adds up to 200 rows for each late sale or sale without a date. In a measurement with 4,895 late sales, it had 345,000 rows (67 MB).

By default, the extractor ejects an advisory order if its BOM revision has no active operation.
It keeps the order and one `invalid_data` message per fault, with no operation row.
An execution unit outside the item's quantity family also causes an order failure.
Each set of requirement lines the extractor selects must have exactly one primary line.
The extractor rounds setup time up to whole seconds and checks run time on every candidate resource.
The limit for each of `setup_s` and `run_s` is 2,147,483,647 seconds.
See [§2, point 10 of the scheduling document](plan/wamn_sched_v0_8.md#2-locked-policy-decisions) for all order failures.

## Run cleanup and retention

The next authoritative admission or successful timezone change marks abandoned authoritative runs `failed`.
Simulations do not hold the authoritative lock. WAMN must identify and clean up abandoned simulations as part of the execution lifecycle.

A terminal run has finished execution. The proof of concept cannot prune a terminal run with output rows.
The insert guards in migrations 0002 and 0006 lock each run once per output insert statement in ascending ID order.
Row guards protect updates and deletes.
All output foreign keys that include the run ID use `NOT DEFERRABLE` and `RESTRICT`.
If an insert names a missing run, PostgreSQL reports `23503`.
If the run exists and its status differs from `running`, the insert guard reports `MR001`.
Keep output immutable without a blanket `DELETE` exception.

The service has one way to delete runs: `POST /api/clear` in [clear.rs](../crates/wamn-planning-api/src/clear.rs). It empties all result tables with TRUNCATE in one transaction, also for the published run, and deletes the data of the user with them. The guards are row triggers, so they do not see it.
This is only for a sandbox in which a user tries a factory. Never offer it for the production data of a customer.

- The database user of the service needs the right to TRUNCATE each table in [tables.rs](../crates/wamn-planning-api/src/clear/tables.rs).
- Give each new table with orders, stock, items or results a place in this file. A test fails for a table without a place.
- The numbers of the admissions go on after a clear. The rows of `mrp_planning_control` and `sched_planning_control` stay.

A future retention feature must meet four conditions.

1. Purge one whole run and its output in a single controlled, atomic transaction.
2. Exclude any run in the `running` state and the current authoritative run.
3. Preserve firm planned orders, their frozen lines, their daily bookings and their original planned order identifiers.
4. After actual deletion, test that firming retries return the original firm planned order without
   creating a duplicate. This applies to firmed and converted orders. A cancelled order becomes firm
   again only while its run is the published one, so its retry fails after the deletion.

The [current retry test](../crates/wamn-mrp/tests/firm.rs) starts with a firm planned order whose
source records do not exist. It does not perform a purge.

## Open questions for the WAMN module

- Timezone. Which timezone belongs in `system_setting.timezone`? A change affects later reads and conversions. Does historical replay require a copy on each MRP run?
- Locks. Which WAMN commands share the advisory lock key or lock the same operational rows? Which lock order prevents conflicts?
- Arrival estimates. A revised ETA is an updated physical arrival estimate. The stand-in lacks this column. Which WAMN source can supply a credible `revised_eta` before the planner adds receiving time?
- Business keys. A durable key preserves business identity across database copies. In MRP, firm planned
  orders without a business number use their UUID as the final tie-breaker. For advisory orders,
  scheduling breaks ties after `split_index` by the origin run's admission sequence, the origin run ID
  and the original planned order ID. Which item, site, order, line and release numbers stay stable across copies?
- Quantities. Which unit stores inventory balances? What precision preserves exact base quantities after conversion?
