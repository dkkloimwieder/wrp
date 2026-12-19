# WAMN adaptation notes

Material requirements planning (MRP) determines what to buy, make or move and when.
The [MRP document](plan/wamn_mrp_v2_3.md) defines the planning module. The [base catalog](plan/wamn_schema_v0_101.md) defines the operational records.
The [decisions and defaults](../README.md#decisions-and-defaults) describe how the engine handles gaps in these documents.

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

## Replace the posting commands

[ops.rs](../crates/wamn-mrp/src/ops.rs) supplies two stand-ins for base catalog commands. Neither writes the inventory transaction history in `inv_trx`.

`receive_po_line` posts a purchase receipt and moves eligible reservations to stock before releasing any free balance. Inspection stock keeps its reservations.

`post_build` records actual input consumption and good output independently. It moves output reservations to the new stock and rejects reservations above remaining input demand.

Use WAMN posting transactions for inventory history, business line links, reversals and transfer receipts.
Make sure that allocations match item, site and pool and fit both remaining supply and remaining demand.

## Keep the module boundaries

1. Snapshot. A snapshot captures planning inputs at one instant. Pass only a reference to `PlanningSnapshot` into `mrp-core`.
2. Extraction. Adapt [extract.rs](../crates/wamn-mrp/src/extract.rs) and its [queries](../crates/wamn-mrp/src/extract/) to the catalog in one `REPEATABLE READ READ ONLY` transaction. Preserve release identity and convert quantities to base units before aggregation.
3. Persistence and publication. Map [persist.rs](../crates/wamn-mrp/src/persist.rs) to the module tables. Keep output immutable. Keep the counter comparisons and publication in one transaction in [control.rs](../crates/wamn-mrp/src/control.rs).
4. Acceptance. A commitment records a proposal that a planner accepts. Keep the unique `origin_proposal_id` claim and frozen component and dispatch inputs in [accept.rs](../crates/wamn-mrp/src/accept.rs). A retry returns the prior commitment even after a newer publication.
5. Conversion. Route [convert.rs](../crates/wamn-mrp/src/convert.rs) through WAMN order creation in the same transaction as the commitment transition. Reject cancelled commitments and return the original order on retry.

## Coordinate planning and posting

The session advisory lock admits one authoritative run at a time. Reserve its key and keep the session through publication.
Lock `mrp_planning_control` first for authoritative admission, publication, acceptance and conversion. For conversion, lock the commitment next.
Operational postings read the timezone without locking planning control. Use a fixed order for locks on orders, releases, allocations and inventory.

Preserve the frozen manufacturing revision and input quantities. Require active site approval and enforce work center site membership.
For transfers between subsidiaries, conversion creates one transfer order. The commitment retains the intercompany flag.
Both the stand-in and the catalog identify the two sites on `transfer_order` without a separate intercompany flag.

## Open questions for the WAMN module

- Timezone. Which timezone belongs in `mrp_planning_control.planning_timezone`? A change affects later reads and conversions. Does historical replay require a copy on each run?
- Locks. Which WAMN commands share the advisory lock key or lock the same operational rows? Which lock order prevents conflicts?
- Arrival estimates. A revised ETA is an updated physical arrival estimate. The stand-in lacks this column. Which WAMN source can supply a credible `revised_eta` before the planner adds receiving time?
- Business keys. A durable key preserves business identity across database copies. Which commitment number can replace the database identifier when it changes? Which item, site, order, line and release numbers stay stable?
- Quantities. Which unit stores inventory balances? What precision preserves exact base quantities after conversion?
- Schedules. How will WAMN attribute receipts and fulfillment to releases? Will it accept quantities above the order total and treat the remaining balance as zero?
- Intercompany transfers. Will WAMN use one transfer order with a transfer price or a paired purchase order and sales order?
- Manufacturing. Which operation receives components without a matching source line? Will converted orders retain the original availability date when receiving policy changes?
