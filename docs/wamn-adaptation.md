# WAMN adaptation notes

Material requirements planning (MRP) determines what to buy, make or move and on which dates.
The [MRP document](plan/wamn_mrp_v2_3.md) defines the planning module. The [base catalog](plan/wamn_schema_v0_101.md) defines the operational records.
The [decisions and defaults](../README.md#decisions-and-defaults) describe how the engine handles gaps in these documents.
The first external review keeps PostgreSQL 19 because WAMN main targets PostgreSQL 19.

## Replace the operational tables

WAMN replaces the stand-ins in [migration 0001](../migrations/0001_wamn_base_standin.sql) and [migration 0003](../migrations/0003_sched_base_standin.sql), including their local lookups, seed rows, sequences and triggers.
Keep the MRP tables from [migration 0002](../migrations/0002_wamn_mrp.sql) and the scheduling tables from [migration 0004](../migrations/0004_wamn_sched.sql).

- Master data includes `subsidiary`, `location`, `demand_pool`, `item`, `unit_of_measure_type`, `unit_of_measure`, `vendor`, `customer`, `work_center` and `operation_requirement`.
- Trade schedules include `purchase_order`, `purchase_order_line`, `purchase_order_line_release`, `sales_order`, `sales_order_line` and `sales_order_line_release`.
- Movement and stock include `transfer_order`, `transfer_order_line`, `receipt`, `receipt_line`, `inventory`, `allocation` and `allocation_line`.
- Manufacturing definitions include `bom`, `bom_item`, `bom_site`, `bom_revision`, `bom_operation` and `bom_operation_line`.
- Production plans include `work_order`, `work_order_operation` and `work_order_operation_line`.

The stand-ins omit common audit fields, memos, external identities, row versions, item revisions and fulfillment records.
They omit commercial snapshots, payment and delivery terms, address references, contact fields and links to buyers and salespeople.
Purchase and sales lines retain unit prices in `unit_price`. Allocation headers and lines retain `created_at` timestamps to order competing reservations.

Allocation indexes select nonnull references. Inventory identifiers exclude spaces, and a trigger supplies the common pool for individual stock.
Use the WAMN inventory numbering service in place of `inventory_id_seq`.
Resolve lookup identifiers by code. Give each status family one meaning for open, closed and cancelled states.
The stand-ins add `open` to purchase and sales release statuses and to work operation and operation line statuses.
Releases also use `closed`. A cancelled release has neither flag.

Keep the planning constraints from migration 0002. Planning records require actual sites, including both ends of transfers.
Planned orders and firm planned orders must match their order type using their own frozen fields.
Later source edits cannot change those fields.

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
4. Firming. When a planner firms a planned order, the engine freezes its quantity, dates and inputs.
   Keep the unique `origin_planned_order_id` claim and frozen component and dispatch inputs in
   [firm.rs](../crates/wamn-mrp/src/firm.rs). A retry returns the same firm planned order even after
   a newer publication.
5. Conversion. Route [convert.rs](../crates/wamn-mrp/src/convert.rs) through WAMN order creation in
   the transaction that changes the status of the firm planned order. Reject cancelled firm planned
   orders and return the original order on retry.

Under default 37, firming uses the published snapshot without revalidating live demand. The next run
reflects operational changes.
If the snapshot metadata update fails before commit, remove only the new file.
If the commit outcome remains uncertain, keep the file because the run can already reference it.

## Direct snapshots

If you build a `PlanningSnapshot` directly, supply complete period order quantity (POQ) windows and full forecast history.
The planner cannot recover rows that the caller omits.

- POQ. A window of W days covers demand and receipts through the first need date plus `W - 1` calendar days.
- Calculation bounds. Start at the display horizon and the following day. Carry both dates through each route and add `W - 1` calendar days at each POQ level.
- Forecast history. A bucket holds a forecast for one date. Include all earlier common pool buckets and eligible sales, including fulfilled sales. Competing sales can link multiple windows.
- Forecast matching. Default 40 anchors the window on the sale date `s`. Match buckets in `[s - back, s + fwd]` backward from `s` first, then forward.
- Future dates. Include buckets and sales through `calc_horizon_date + forecast_consume_back_days`. Later sales can consume earlier buckets and prefer nearer ones.
- Demand. Default 41 keeps positive residual forecasts on their original dates from
  `snapshot_date - forecast_consume_back_days` through `calc_horizon_date`. Older and later buckets
  only affect matching. Zero buckets, project forecasts and fulfilled sales add no demand.
- Reservations. Database extraction withholds stock for sales beyond the cutoff. If a direct caller supplies an explicit hard allocation for a later sale, the planner retains that requirement and its assignment.
- Future orders. From current demand, follow matched hard allocations through work orders and transfers awaiting dispatch. Include outstanding inputs and reservations at every level. Goods in transit need no further origin stock.
- Future supply. Follow hard allocations from demand inside the horizon through work order inputs
  and transfer dispatches. Include the inputs of planned orders pegged to these needs. For each
  retained need, use eligible receipts after the cutoff before free stock or other ordinary supply.
  Only dependable free purchase receipts, firm planned purchase orders and goods in transit
  available by the need date qualify. Keep these receipts out of ordinary matching, safety stock and
  reorder calculations.

## Preserve output and quantities

Keep each demand key linked to the row that extraction reads.
A planned work order and a planned transfer share `demand_planned_order_id`.
Read the order type from the planned order in the same run.
Use `mrp_supply` for the supply that a requirement enables, a peg assigns or a message names.
Keep transfer legs separate even when they share a line.
Only free stock uses the item, site and demand pool as its key.
If a source row disappears between extraction and persistence, the foreign key rejects the write and the run fails.

Conversion records the header in `converted_purchase_order_id`, `converted_work_order_id` or `converted_transfer_order_id`.
Keep that header while the firm planned order refers to it.
The origin IDs must survive removal of the original run.

The first review rejected the UUID ordering concern. [Cargo.lock](../Cargo.lock) pins `uuid` to `1.29.3`.
Within one process, `Uuid::now_v7()` guarantees creation order through a shared 42-bit monotonic counter.
Keep this behavior without extra sequence columns, a custom generator or a separate ordering abstraction.

Conservation means assignments cannot exceed supply or demand. Keep the internal assertions and return errors for arithmetic failures.
The engine needs no additional error hierarchy for invariant failures.

Preserve intermediate precision. Round each final component requirement half-up once to six decimal places.
For work orders, apply the scrap allowance once in the line unit. Subtract actual consumption before conversion to base units.
If the initial positive requirement rounds to zero in base units, reject it.
If the gross input rounds to a positive quantity and the balance rounds to zero, the job has no remaining demand for that input.
Material issues can precede production. Never rebuild existing work order inputs from the BOM or infer consumption from remaining output.
If unfinished output needs more material, record the extra requirement on the work order.

A peg assigns a quantity of supply to demand. PostgreSQL rounds excess fractional digits on assignment to `numeric(18, 6)`.
If a peg quantity cannot fit exactly, persistence rejects the result before writing. It never rounds peg quantities silently.

## Coordinate planning and posting

The session advisory lock admits one authoritative run at a time. Reserve its key and keep the session through publication.
Lock `mrp_planning_control` first for authoritative admission, publication, firming and conversion.
For conversion, lock the firm planned order next.
Operational postings read the timezone without locking planning control. Use a fixed order for locks on orders, releases, allocations and inventory.

The database stores one planning timezone in `mrp_planning_control.planning_timezone`, initially `UTC`.
During an authoritative run, `set-timezone` fails because it requests the same advisory lock in shared mode.
Simulations can run concurrently. After publication, conversion uses the current timezone to map frozen dates to local midnight.

Preserve the frozen manufacturing revision and input quantities. Require active site approval and enforce work center site membership.
If a frozen input lacks a matching source line, assign it to the first active operation. Keep its frozen line number.
The firm planned order line retains the original BOM reference. The work order input has no BOM
reference in this case.
When conversion creates the order, report each fallback with its frozen line ID, line number and
operation number.
Retries return the order without repeating the notices.

If both built quantity and material consumption are zero, manual and converted jobs keep their full known production interval.
After recorded progress, count working days from the later of planned start and Day 0 to planned end.
Preserve unknown durations. Firm planned work orders and operational work orders retain known
production time even without material inputs.
Firm planned orders keep their frozen receiving time. Operational orders store the physical receipt
date.
At order creation, apply the current receiving time on the destination calendar to that receipt date.
If availability changes, report the frozen date and the new date. Retries return the order without recalculating availability.
After conversion, the next run uses current receiving time and shows the effect on projected coverage.

For transfers between subsidiaries, the proof of concept creates one transfer order. The firm
planned order retains the intercompany flag.
Both the stand-in and the catalog identify the two sites on `transfer_order` without a separate intercompany flag.

## Apply and assign a schedule

Publication updates `authoritative_run_id` and leaves `applied_run_id` alone.
Only [apply_schedule](../crates/wamn-sched/src/apply.rs) replaces the applied run.
It checks the work order status, ordered and built quantities, operation inputs and execution count.
The stand-in lacks a row version. Planned dates do not count as input changes.
Use `required_completion_at` for the due date. If it is missing, use the horizon end.
Ignore `planned_end_at` because apply writes it.

Both commands lock `sched_planning_control` first. Lock rows in ascending UUID order within each table.

- Apply locks the published and previously applied `sched_run` rows, then `work_order`, then `work_order_operation`, including closed operations.
- Assign locks the selected `work_order` rows, then candidate `work_order_operation` rows.
  Finally, it locks existing `production_assignment` rows for those orders in the applied run.
- Before a run saves its results, it locks the referenced `work_order` rows, then the `work_order_operation` rows, `FOR KEY SHARE`.

The stand-in has no status column on `production_assignment`, so assignments from an earlier applied run stay in place.
`sched_assignment_record` prevents duplicates only within one run.
When you call [assign_schedule](../crates/wamn-sched/src/assign.rs), it reads the employee and equipment from `sched_resource`.
Each resource must keep its identity after a run.
The assignment stores the operation start and end. Read `sched_resource_booking` for individual shift segments.

Apply leaves planned dates unchanged on ejected work orders and their operations.
The schedule does not hold the resource of a running operation on an ejected order.
Check the extra `invalid_data` message for the resource ID when the extractor can identify it.

## Run cleanup and retention

The next authoritative admission or successful timezone change marks abandoned authoritative runs `failed`.
Simulations do not hold the authoritative lock. WAMN must identify and clean up abandoned simulations as part of the execution lifecycle.

A terminal run has finished execution. The proof of concept cannot prune a terminal run with output rows.
The insert guards in migration 0002 lock each run once per output insert statement in ascending ID order.
Row guards protect updates and deletes.
All output foreign keys that include the run ID use `NOT DEFERRABLE` and `RESTRICT`.
If an insert names a missing run, PostgreSQL reports `23503`.
If the run exists and its status differs from `running`, the insert guard reports `MR001`.
Keep output immutable without a blanket `DELETE` exception.

A future retention feature must meet four conditions.

1. Purge one whole run and its output in a single controlled, atomic transaction.
2. Exclude any run in the `running` state and the current authoritative run.
3. Preserve firm planned orders, their frozen lines and their original planned order identifiers.
4. After actual deletion, test that firming retries return the original firm planned order without
   creating a duplicate.

The [current retry test](../crates/wamn-mrp/tests/firm.rs) starts with a firm planned order whose
source records do not exist. It does not perform a purge.

## Open questions for the WAMN module

- Timezone. Which timezone belongs in `mrp_planning_control.planning_timezone`? A change affects later reads and conversions. Does historical replay require a copy on each run?
- Locks. Which WAMN commands share the advisory lock key or lock the same operational rows? Which lock order prevents conflicts?
- Arrival estimates. A revised ETA is an updated physical arrival estimate. The stand-in lacks this column. Which WAMN source can supply a credible `revised_eta` before the planner adds receiving time?
- Business keys. A durable key preserves business identity across database copies. Firm planned
  orders without a business number use the UUID as the final tie-breaker. Which item, site, order,
  line and release numbers stay stable across copies?
- Quantities. Which unit stores inventory balances? What precision preserves exact base quantities after conversion?
