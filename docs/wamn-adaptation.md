# WAMN adaptation notes

Material requirements planning (MRP) determines what to buy, make or move and on which dates.
The [MRP document](plan/wamn_mrp_v2_3.md) defines the planning module. The [base catalog](plan/wamn_schema_v0_101.md) defines the operational records.
The [decisions and defaults](../README.md#decisions-and-defaults) describe how the engine handles gaps in these documents.
The first external review keeps PostgreSQL 19 because WAMN main targets PostgreSQL 19.

## Replace the operational tables

WAMN replaces [migration 0001](../migrations/0001_wamn_base_standin.sql), including its local type and status lookups, seed rows, sequences and triggers. The module keeps the planning tables from migration 0002 and adapts the later migrations.

- Master data includes `subsidiary`, `location`, `demand_pool`, `item`, `unit_of_measure_type`, `unit_of_measure`, `vendor`, `customer`, `work_center` and `operation_requirement`.
- Trade schedules include `purchase_order`, `purchase_order_line`, `purchase_order_line_release`, `sales_order`, `sales_order_line` and `sales_order_line_release`.
- Movement and stock include `transfer_order`, `transfer_order_line`, `receipt`, `receipt_line`, `inventory`, `allocation` and `allocation_line`.
- Manufacturing definitions include `bom`, `bom_item`, `bom_site`, `bom_revision`, `bom_operation` and `bom_operation_line`.
- Production plans include `work_order`, `work_order_operation` and `work_order_operation_line`.

The stand-ins omit common audit fields, memos, external identities, row versions, item revisions and fulfillment records.
They omit commercial snapshots, payment and delivery terms, address references, contact fields and links to buyers and salespeople.
Purchase and sales lines retain unit prices in `unit_price`. Allocation headers and lines retain `created_at` timestamps to order competing reservations.

Use the WAMN inventory numbering service in place of `inventory_id_seq`.
Resolve lookup identifiers by code. Give each status family one meaning for open, closed and cancelled states.
The stand-ins add `open` to purchase and sales release statuses and to work operation and operation line statuses.
Releases also use `closed`. A cancelled release has neither flag.

Keep the planning constraints from migrations 0005 and 0006. Planning records require actual sites, including both ends of transfers.
Proposals and commitments must match their order type using their own frozen fields. Later source edits cannot change those fields.

## Replace the posting commands

[ops.rs](../crates/wamn-mrp/src/ops.rs) supplies two stand-ins for base catalog commands. Neither writes the inventory transaction history in `inv_trx`.

`receive_po_line` posts a purchase receipt and moves eligible reservations to stock before releasing any free balance. Inspection stock keeps its reservations.
If a named receipt leaves another release short of its active reservations, the whole receipt rolls back.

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
Even when the total fits, an intermediate reservation sum or balance can exceed this limit.
The order of withdrawals can then affect whether a posting succeeds. Extraction can also reject a reservation sum after a successful posting.

## Keep the module boundaries

In production, only [`wamn_mrp::run()`](../crates/wamn-mrp/src/run.rs) writes and publishes a plan.
The `test-util` feature exposes the individual stages and their handles for tests and benchmarks.
Production callers can still read results with `persist::load_run`.

1. Snapshot. A snapshot captures planning inputs at one instant. Pass only a reference to `PlanningSnapshot` into `mrp-core`.
2. Extraction. Adapt [extract.rs](../crates/wamn-mrp/src/extract.rs) and its [queries](../crates/wamn-mrp/src/extract/) to the catalog in one `REPEATABLE READ READ ONLY` transaction. Preserve release identity and convert quantities to base units before aggregation.
3. Persistence and publication. Map [persist.rs](../crates/wamn-mrp/src/persist.rs) to the module tables. Keep output immutable. Keep the counter comparisons and publication in one transaction in [control.rs](../crates/wamn-mrp/src/control.rs).
4. Acceptance. A commitment records a proposal that a planner accepts. Keep the unique `origin_proposal_id` claim and frozen component and dispatch inputs in [accept.rs](../crates/wamn-mrp/src/accept.rs). A retry returns the prior commitment even after a newer publication.
5. Conversion. Route [convert.rs](../crates/wamn-mrp/src/convert.rs) through WAMN order creation in the same transaction as the commitment transition. Reject cancelled commitments and return the original order on retry.

Under default 37, acceptance uses the published snapshot without revalidating live demand. The next run reflects operational changes.

## Direct snapshots

If you build a `PlanningSnapshot` directly, supply complete period order quantity (POQ) windows and full forecast history.
The planner cannot recover rows that the caller omits.

- POQ. A window of W days covers demand and receipts through the first need date plus `W - 1` calendar days.
- Calculation bounds. Start at the display horizon and the following day. Carry both dates through each route and add `W - 1` calendar days at each POQ level.
- Forecast history. A bucket holds a forecast for one date. Include all earlier common pool buckets and eligible sales, including fulfilled sales. Competing sales can link multiple windows.
- Forecast matching. Default 40 anchors the window on the sale date `s`. Match buckets in `[s - back, s + fwd]` backward from `s` first, then forward.
- Future dates. Include buckets and sales through `calc_horizon_date + forecast_consume_back_days`. Later sales can consume earlier buckets and prefer nearer ones.
- Demand. Default 41 keeps positive residual forecasts on their original dates from `as_of_date - forecast_consume_back_days` through `calc_horizon_date`. Older and later buckets only affect matching. Zero buckets, project forecasts and fulfilled sales add no demand.
- Reservations. Database extraction withholds stock for sales beyond the cutoff. If a direct caller supplies an explicit hard allocation for a later sale, the planner retains that requirement and its assignment.
- Future orders. From current demand, follow matched hard allocations through work orders and transfers awaiting dispatch. Include outstanding inputs and reservations at every level. Goods in transit need no further origin stock.

## Preserve output and quantities

The first review rejected the UUID ordering concern. [Cargo.lock](../Cargo.lock) pins `uuid` to `1.29.3`.
Within one process, `Uuid::now_v7()` guarantees creation order through a shared 42-bit monotonic counter.
Keep this behavior without extra sequence columns, a custom generator or a separate ordering abstraction.

Conservation means assignments cannot exceed supply or demand. Keep the internal assertions and return errors for arithmetic failures.
The engine needs no additional error hierarchy for invariant failures.

Preserve intermediate precision. Round each final component requirement half-up once to six decimal places.
For work orders, apply the scrap allowance once and subtract actual consumption before conversion to base units.
If the gross input rounds to a positive quantity and the balance rounds to zero, the job has no remaining demand for that input.
If unfinished output needs more material, record the extra requirement on the work order.

A peg assigns a quantity of supply to demand. PostgreSQL rounds excess fractional digits on assignment to `numeric(18, 6)`.
If a peg quantity cannot fit exactly, persistence rejects the result before writing. It never rounds peg quantities silently.

## Coordinate planning and posting

The session advisory lock admits one authoritative run at a time. Reserve its key and keep the session through publication.
Lock `mrp_planning_control` first for authoritative admission, publication, acceptance and conversion. For conversion, lock the commitment next.
Operational postings read the timezone without locking planning control. Use a fixed order for locks on orders, releases, allocations and inventory.

The database stores one planning timezone in `mrp_planning_control.planning_timezone`, initially `UTC`.
During an authoritative run, `set-timezone` fails because it requests the same advisory lock in shared mode.
Simulations can run concurrently. After publication, conversion uses the current timezone to map frozen dates to local midnight.

Preserve the frozen manufacturing revision and input quantities. Require active site approval and enforce work center site membership.
If a frozen input has no matching source line, assign it to the first active operation and keep its frozen line number.
The commitment line retains the original BOM reference. The work order input has no BOM reference in this case.
When conversion creates the order, report each fallback with its commitment line ID, line number and operation number.
Retries return the order without repeating the notices.

If both built quantity and material consumption are zero, manual and converted jobs keep their full known production interval.
Firm commitments keep their frozen receiving time. Operational orders store the physical receipt date.
At order creation, apply the current receiving time on the destination calendar to that receipt date.
If availability changes, report the frozen date and the new date. Retries return the order without recalculating availability.
After conversion, the next run uses current receiving time and shows the effect on projected coverage.

For transfers between subsidiaries, conversion creates one transfer order. The commitment retains the intercompany flag.
Both the stand-in and the catalog identify the two sites on `transfer_order` without a separate intercompany flag.

## Run cleanup and retention

The next authoritative admission or successful timezone change marks abandoned authoritative runs `failed`.
Simulations do not hold the authoritative lock. WAMN must identify and clean up abandoned simulations as part of the execution lifecycle.

A terminal run has finished execution. The proof of concept cannot prune a terminal run with output rows.
Migration 0007 locks each distinct run once per output insert statement. Row guards still protect updates and deletes.
[Migration 0008](../migrations/0008_immediate_output_foreign_keys.sql) restores immediate checks for all six output foreign keys that include the run ID.
If an insert names a missing run, PostgreSQL reports `23503`.
If the run exists and its status differs from `running`, the insert guard reports `MR001`.
Keep output immutable without a blanket `DELETE` exception.

A future retention feature must meet four conditions.

1. Purge one whole run and its output in a single controlled, atomic transaction.
2. Exclude any run in the `running` state and the current authoritative run.
3. Preserve commitments, their frozen lines and their original proposal identifiers.
4. After actual deletion, test that acceptance retries return the original commitment without creating a duplicate.

The [current retry test](../crates/wamn-mrp/tests/accept.rs) starts with a commitment whose source records do not exist. It does not perform a purge.

## Open questions for the WAMN module

- Timezone. Which timezone belongs in `mrp_planning_control.planning_timezone`? A change affects later reads and conversions. Does historical replay require a copy on each run?
- Locks. Which WAMN commands share the advisory lock key or lock the same operational rows? Which lock order prevents conflicts?
- Arrival estimates. A revised ETA is an updated physical arrival estimate. The stand-in lacks this column. Which WAMN source can supply a credible `revised_eta` before the planner adds receiving time?
- Business keys. A durable key preserves business identity across database copies. If database identifiers change, which commitment number stays stable? Which item, site, order, line and release numbers stay stable?
- Quantities. Which unit stores inventory balances? What precision preserves exact base quantities after conversion?
- Schedules. How will WAMN attribute receipts and fulfillment to releases? Will it accept quantities above the order total and treat the remaining balance as zero?
- Intercompany transfers. Will WAMN use one transfer order with a transfer price or a paired purchase order and sales order?
