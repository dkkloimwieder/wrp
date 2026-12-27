# Materials Requirements Planning (MRP) Engine — Specification & Implementation Plan

**Status:** Draft v2.3 — Ready for `mrp-core` implementation; resolves all v2.2 review blockers
(component need dates, batch completion formula, uncertain-peg reconciliation, work-order
extraction, simplified idempotent firming), drops mandatory in-process serialization, and scaffolds
the initial pure native Rust `mrp-core` crate design. Aligned to WAMN Operational Base Schema
v0.101.

**Scope:** Phase 1–2 functional contract, 3-stage decoupled architecture (`wamn_mrp` extraction/persistence + pure `mrp-core`), `wamn_mrp` PostgreSQL schema, scheduling/netting/propagation algorithms, mandatory regression suite, and `mrp-core` Rust crate scaffold.

---

## 1. Core Architectural Contract (3-Stage Decoupled Pipeline)

The MRP engine is a **100% pure, stateless, sequential native Rust crate (`mrp-core`)** with zero PostgreSQL, network, or Wasm runtime dependencies (`plan(&PlanningSnapshot) -> Result<PlanningResult, PlanError>`). It can be adapted to a Wasm component later if benchmarks justify it, without changing its domain contract.

```text
[1. EXTRACT]                         [2. PLAN — PURE RUST]                [3. PERSIST & COORDINATE]
wamn_mrp (PostgreSQL)                mrp-core (zero DB / zero I/O)        wamn_mrp (PostgreSQL)
REPEATABLE READ READ ONLY tx    ──►  plan(&PlanningSnapshot)         ──►  READ COMMITTED tx
Build in-memory PlanningSnapshot     -> Result<PlanningResult,            Assign DB UUIDs, write
(Serialize optionally for dev           PlanError>                        immutable mrp_* rows under
 replay / incident debugging)        (Run-local IDs; deterministic)       mrp_run_id; update control
```

### Snapshot & Determinism Guarantees
* **Zero DB Coupling & Zero Mandatory In-Process Serialization:** In a single process, `wamn_mrp` passes `&PlanningSnapshot` directly to `mrp-core` in memory. `PlanningSnapshot` derives `serde::{Serialize, Deserialize}` so developers and operators can optionally serialize/retain snapshots for synthetic test fixtures, benchmarking, method comparison, and incident replay.
* **Deterministic Business-Result Equivalence.** For the same normalized inputs, `mrp-core` produces
  identical quantities, dates, pegs, planned orders and exceptions in any input row order.
  The engine uses sequential IDs within each run. When it writes the plan, `wamn_mrp` assigns
  increasing UUIDs to planned orders in `PlannedOrderId` order.
  The keys in section 4.3 break ties between requirements and between receipts.
  UUIDv7 puts existing orders in creation order. New lots follow in planning sequence.
  Firming and conversion each assign new IDs, so ties follow the creation time of the new orders.
  If lots are firmed or converted out of planning sequence, ties can change once at firming and again at conversion.

### What an Authoritative Run Promises

Capacity planning limits the hours that new production lots can use at each work center each day.
It defaults to off. With capacity off, MRP assumes infinite capacity and produces the same plan as before.
It skips capacity data and checks. Older snapshots without `capacity` also use this rule.
With capacity on, MRP works in two steps. Step 1 finds the lots, their groups and their sources without the hours of other work.
Step 2 reserves the hours of existing orders and then gives hours to the new lots by date, the latest need first.
An earlier release moves component needs earlier. It never changes a quantity or a source. The scheduler assigns specific resources and times.

1. **Need:** How much is needed, by whom, in which `demand_pool`, and on which date?
2. **Coverage:** How much is covered on time vs. late by hard allocations, existing supply, firm
   planned orders, or new planned orders—and how much remains uncovered (unassigned or assigned to
   uncertain supply)?
3. **Risk Propagation:** Which shortages or late components put a parent assembly or customer order at risk, and what is its **projected full coverage date** under current supply assignments?
4. **Regeneration continuity.** Firm the order, freeze its lines and convert it.
   After partial progress, the next run counts the remaining output and inputs.
   Section 4.3 describes when a change in receipt eligibility can trigger another order.
5. **Daily load.** With capacity on, which lots miss their dates because other work uses the available hours?

---

## 2. Locked Policy Decisions

1. **Firming & Conversion (`mrp_firm_planned_order` + `mrp_firm_planned_order_line`)**. A planner
   can firm any `mrp_planned_order` without first firming its parent or rechecking live demand.
   Firming keeps the planning and operational records separate. Under the control lock, the engine
   claims `origin_planned_order_id` once and copies the run's derived `mrp_requirement` rows into
   frozen lines. It copies only the leaves of a phantom and never expands the live BOM again.
   A planned order or firm planned order fixes the item and site of its source.
   The source can still change its vendor, dates, priority, lot limits and active status.
   Conversion locks the `mrp_planning_control` row first, then the firm planned order.
   It creates the operational PO, WO or TO once and changes the status from `firmed` to `converted`.
2. **Stock Ownership & Hard Allocation (`demand_pool` + `allocation_line`):** Every individual `inventory` row, `inv_trx_line` (`src_demand_pool_id?` / `dst_demand_pool_id?`), and order line carries `demand_pool_id` (single seeded `'common'` pool in POC). Active, unexpired `allocation_line` rows are pre-matched before soft netting. Posting must preserve active reservations.
3. **Scrap Convention (Allowance):** $\text{gross} = \text{net} \times (1 + \text{scrap\_allowance\_rate})$, where `scrap_allowance_rate >= 0`.
4. **Safety Stock (Phase 2).** Compare the free balance in the `'common'` pool with `safety_stock_qty`.
   Do not apply the floor to project pools or order a separate refill alongside ROP.
   If free stock falls below the floor on day $t$, use that day to check for a refill.
   Count receipts through the attainable refill date before choosing a source for the
   remaining shortfall (section 4.3).
   Both `soft` (the default) and `hard` protect the safety stock quantity from excess and
   `reschedule_out` advice. Only `hard` reports a separate shortage on day $t$.
   The planner keeps customer and work order coverage intact.
5. **Extended Calculation Horizon (Working-Calendar Aware):** Extend `calc_horizon_date` beyond
   `display_horizon_date` by the maximum cumulative working-day lead time using actual site/vendor
   calendars. Use `lead_time_days` for this calculation even when a make source has a routing estimate.
   Start with the display horizon. Include every active source that touches the interval from
   `snapshot_date` through the current horizon, regardless of priority. Carry two dates through
   the graph, starting at the display boundary and the next day. Visit children before parents.
   * Calculate both bounds for each source using only its own dependencies. A purchase starts
     at the two display dates. A transfer starts at the bounds of its origin site, or at the
     display dates for an external origin. A make source starts at the latest bounds of its
     BOM components. A phantom passes component bounds through without a production lead.
   * Apply each route's lead time, calendars, processing and release fence. Take the latest
     result for each bound across the node's sources. For L4L and POQ under MRP, extend both bounds
     by `W - 1` calendar days. Use the longest of one day, `combine_days` and the applicable POQ period.
     Add `order_early_days` of the item to the goods processing of its purchase sources.
   * At each node that needs a route, merge overlapping or consecutive active source periods.
     Include future sources beyond the current horizon when you find gaps between periods.
     For a gap, schedule each source in the current interval forward from `display_horizon_date`.
     Use each source's calendar and `lead_time_days`. Exclude the fence, component delays and goods processing.
     The latest receipt date sets the limit for the start of a gap.
     For a phantom, count only make sources and use the display date itself as the limit.
     If the gap starts on or before this limit, extend the first bound through the next source's effective date.
     Section 4.3 determines the source and schedule for demand in the gap.
   * Take the latest of each bound across all nodes. Include the first delivery bound and
     all dates before the second. If the horizon reaches another source's start date, add it
     and repeat from the same display dates. Stop when no new source enters the interval.

   Extraction adds two types of run warnings without extending the horizon.

   * Check each node in scope that needs a route. For a phantom, check only make sources.
     If the last active source ends before `calc_horizon_date`, report the item, site and end date.
   * At nodes that replenish stock, check positive demand beyond `calc_horizon_date`.
     Use each active make source with a routing estimate.
     Check sales lines, sales releases and forecast buckets, including those that only affect forecast matching.
     Also check work order inputs with a known open quantity, transfer dispatch requirements and firm planned order lines.
     Skip any demand whose `enables_supply` identifies an order in `snapshot.retained_orders`.
     Estimate the required release for the units to start with each source's yield, calendar and goods processing days.
     If the earliest release falls on or before `display_horizon_date`, issue one warning for that demand.
     Name the demand type and ID, item, site and estimated release date.

   Retain distant open receipts for inspection, reservations, retained inputs, shortages and stock replenishment.
   With capacity on, keep committed orders beyond the calculation horizon with their open inputs under section 4.2.
   Section 4.3 sets the receipt cutoffs for groups, separate needs and safety stock.
   Suppress excess advice for unused balances beyond `calc_horizon_date`. For eligible receipts through
   `display_horizon_date`, the planner can recommend `cancel` or `decrease_qty` in place of
   `excess_within_horizon` (section 4.4). It changes no purchase, work or transfer order.

---

## 3. `wamn_mrp` Schema (PostgreSQL — Phase 1 & Phase 2 Only)

### 3.1 Calendars, Policies & Sources

Migration 0001 supplies the core shift calendars, `work_center_shift_calendar` and `system_setting`.
The single row in `system_setting` sets the time zone for all sites. It defaults to `UTC`.
Migration 0006 adds the capacity switch and load limit, the percentage of open time that MRP can book.
Migration 0007 adds a buffer in site working days and an optional limit on planned orders plus requirements.
`ExtractOptions.plan_capacity` overrides the system switch for one run. With `None`, read the system switch.
When the run uses capacity, a work center with `plan_capacity = false` has unlimited hours for competing lots.
A null work center limit uses the system percentage.
Migration 0012 adds `combine_days` to `system_setting` and `mrp_run`. The number replaces the grouping of made items for a whole run (section 4.2).
`ExtractOptions.combine_days` overrides this setting for one run with `Days(n)` or `Item`. With `None`, read the system setting.
Migration 0013 adds the inputs and the result of the standard cost (section 4.6). MRP does not read them.
Migration 0020 adds `whole_units` to `unit_of_measure_type` for items that nobody can split (section 4.1).
Migration 0021 adds `scrapped_quantity` to `work_order` and `work_order_operation` (section 4.2).

```sql
ALTER TABLE system_setting
    ADD COLUMN plan_capacity boolean NOT NULL DEFAULT false,
    ADD COLUMN capacity_limit_pct numeric NOT NULL DEFAULT 90
        CHECK (capacity_limit_pct BETWEEN 1 AND 100);

ALTER TABLE work_center
    ADD COLUMN plan_capacity boolean NOT NULL DEFAULT true,
    ADD COLUMN capacity_limit_pct numeric CHECK (capacity_limit_pct BETWEEN 1 AND 100);

ALTER TABLE system_setting
    ADD COLUMN capacity_buffer_days integer NOT NULL DEFAULT 0
        CHECK (capacity_buffer_days >= 0),
    ADD COLUMN max_plan_rows bigint CHECK (max_plan_rows >= 1);

ALTER TABLE system_setting
    ADD COLUMN combine_days integer CHECK (combine_days >= 0);  -- NULL = policy of each item

CREATE TABLE calendar (
    id                uuid PRIMARY KEY,
    code              text NOT NULL UNIQUE,
    name              text NOT NULL,
    -- Bitmask of standard working days: bit 0 = Mon .. bit 6 = Sun; must have >= 1 working day.
    workday_mask      smallint NOT NULL DEFAULT 31 CHECK (workday_mask BETWEEN 1 AND 127),
    timezone          text NOT NULL DEFAULT 'UTC',
    active            boolean NOT NULL DEFAULT true
);

CREATE TABLE calendar_exception (
    calendar_id       uuid NOT NULL REFERENCES calendar(id),
    exception_date    date NOT NULL,
    working_day       boolean NOT NULL,
    reason            text,
    PRIMARY KEY (calendar_id, exception_date)
);

CREATE TABLE location_calendar (
    site_location_id  uuid PRIMARY KEY,
    calendar_id       uuid NOT NULL REFERENCES calendar(id),
    CONSTRAINT location_calendar_site_fk
        FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id)
);

CREATE TABLE vendor_calendar (
    vendor_id         uuid PRIMARY KEY REFERENCES vendor(id),
    calendar_id       uuid NOT NULL REFERENCES calendar(id)
);

CREATE TABLE item_planning_policy (
    item_id                      uuid NOT NULL REFERENCES item(id),
    site_location_id             uuid NOT NULL,
    planning_method              text NOT NULL CHECK (planning_method IN ('none', 'mrp', 'rop')),
    phantom                      boolean NOT NULL DEFAULT false,
    pool_isolated                boolean NOT NULL DEFAULT false,
    requires_engineering_def     boolean NOT NULL DEFAULT false,
    gr_processing_days           integer NOT NULL DEFAULT 0 CHECK (gr_processing_days >= 0),

    -- Lot sizing (quantities in item's UOM family base unit)
    lot_sizing_rule              text NOT NULL DEFAULT 'l4l' CHECK (lot_sizing_rule IN ('l4l', 'foq', 'poq', 'min_max')),
    fixed_order_qty              numeric(18, 6) CHECK (fixed_order_qty IS NULL OR fixed_order_qty > 0),
    period_order_days            integer CHECK (period_order_days IS NULL OR period_order_days > 0),
    combine_days                 integer NOT NULL DEFAULT 1 CHECK (combine_days >= 0),

    -- Phase 2: Safety stock, ROP & stability
    safety_stock_qty             numeric(18, 6) NOT NULL DEFAULT 0 CHECK (safety_stock_qty >= 0),
    safety_stock_policy          text NOT NULL DEFAULT 'soft' CHECK (safety_stock_policy IN ('soft', 'hard')),
    reorder_point_qty            numeric(18, 6) CHECK (reorder_point_qty IS NULL OR reorder_point_qty >= 0),
    max_stock_qty                numeric(18, 6),
    planning_time_fence_days     integer NOT NULL DEFAULT 0 CHECK (planning_time_fence_days >= 0),
    reschedule_in_dampener_days  integer NOT NULL DEFAULT 0 CHECK (reschedule_in_dampener_days >= 0),
    -- For a POQ item with a maximum lot, set reschedule_out_dampener_days to period_order_days - 1.
    -- Otherwise split lots from one period get reschedule_out advice after conversion.
    -- For combine_days above 1, set reschedule_out_dampener_days to combine_days - 1.
    reschedule_out_dampener_days integer NOT NULL DEFAULT 0 CHECK (reschedule_out_dampener_days >= 0),
    forecast_consume_back_days   integer NOT NULL DEFAULT 7 CHECK (forecast_consume_back_days >= 0),
    forecast_consume_fwd_days    integer NOT NULL DEFAULT 7 CHECK (forecast_consume_fwd_days >= 0),

    PRIMARY KEY (item_id, site_location_id),
    CHECK (lot_sizing_rule <> 'foq' OR fixed_order_qty IS NOT NULL),
    CHECK (lot_sizing_rule <> 'poq' OR period_order_days IS NOT NULL),
    CHECK (lot_sizing_rule <> 'min_max' OR max_stock_qty IS NOT NULL),
    CHECK (planning_method <> 'mrp' OR lot_sizing_rule IN ('l4l', 'foq', 'poq')),
    CHECK (planning_method <> 'rop' OR (reorder_point_qty IS NOT NULL AND lot_sizing_rule IN ('foq', 'min_max'))),
    CHECK (max_stock_qty IS NULL OR reorder_point_qty IS NULL OR max_stock_qty > reorder_point_qty),
    CHECK (NOT pool_isolated OR planning_method IN ('none', 'mrp')),
    CONSTRAINT item_planning_policy_site_fk
        FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id)
);

CREATE TABLE item_source (
    id                   uuid PRIMARY KEY,
    item_id              uuid NOT NULL REFERENCES item(id),
    site_location_id     uuid NOT NULL,
    source_type          text NOT NULL CHECK (source_type IN ('buy', 'make', 'transfer')),
    priority             integer NOT NULL DEFAULT 1 CHECK (priority >= 1),

    vendor_id            uuid REFERENCES vendor(id),
    bom_id               uuid REFERENCES bom(id),
    bom_revision_id      uuid REFERENCES bom_revision(id),
    src_site_location_id uuid,

    effective_at         timestamptz,
    expiration_at        timestamptz,

    lead_time_days       integer NOT NULL DEFAULT 0 CHECK (lead_time_days >= 0),
    -- Good units per 100 units started. Only a make source can lose units.
    yield_pct            numeric NOT NULL DEFAULT 100 CHECK (yield_pct > 0 AND yield_pct <= 100 AND scale(yield_pct) <= 6),
    -- The lot limits count units started.
    min_order_qty        numeric(18, 6) NOT NULL DEFAULT 0 CHECK (min_order_qty >= 0),
    max_order_qty        numeric(18, 6) CHECK (max_order_qty IS NULL OR (max_order_qty > 0 AND max_order_qty >= min_order_qty)),
    order_multiple       numeric(18, 6) CHECK (order_multiple IS NULL OR order_multiple > 0),
    active               boolean NOT NULL DEFAULT true,

    UNIQUE (id, item_id, site_location_id),
    CHECK (source_type = 'make' OR yield_pct = 100),
    CHECK (expiration_at IS NULL OR effective_at IS NULL OR expiration_at >= effective_at),
    CHECK (source_type <> 'buy'      OR (vendor_id IS NOT NULL AND src_site_location_id IS NULL AND bom_id IS NULL AND bom_revision_id IS NULL)),
    CHECK (source_type <> 'transfer' OR (src_site_location_id IS NOT NULL AND src_site_location_id <> site_location_id AND vendor_id IS NULL AND bom_id IS NULL AND bom_revision_id IS NULL)),
    CHECK (source_type <> 'make'     OR (bom_id IS NOT NULL AND vendor_id IS NULL AND src_site_location_id IS NULL)),
    CONSTRAINT item_source_site_fk
        FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id),
    -- Only a transfer source needs an origin site.
    CONSTRAINT item_source_src_site_fk
        FOREIGN KEY (src_site_location_id, src_site_location_id) REFERENCES location(id, site_location_id)
);
CREATE INDEX item_source_lookup_idx ON item_source (item_id, site_location_id) WHERE active;

-- Migration 0013. All amounts use one currency.
ALTER TABLE item
    ADD COLUMN unit_cost numeric CHECK (unit_cost >= 0 AND unit_cost < 1000000000000);

-- Cost of one hour of station time.
ALTER TABLE work_center
    ADD COLUMN labor_rate numeric CHECK (labor_rate >= 0 AND labor_rate < 1000000000000),
    ADD COLUMN overhead_rate numeric CHECK (overhead_rate >= 0 AND overhead_rate < 1000000000000);

-- Units started in a normal lot. Only the standard cost uses it, to spread the setup.
ALTER TABLE item_source
    ADD COLUMN standard_lot_qty numeric(18, 6)
        CHECK (standard_lot_qty > 0 AND standard_lot_qty < 'Infinity'),
    ADD CONSTRAINT item_source_standard_lot_type_check
        CHECK (standard_lot_qty IS NULL OR source_type = 'make');

-- Only the standard cost calculation writes these rows. All values are for one base unit.
CREATE TABLE item_standard_cost (
    item_id          uuid NOT NULL,
    site_location_id uuid NOT NULL,
    item_source_id   uuid NOT NULL,
    cost_date        date NOT NULL,
    material_cost    numeric(24, 6) NOT NULL CHECK (material_cost >= 0),
    labor_cost       numeric(24, 6) NOT NULL CHECK (labor_cost >= 0),
    overhead_cost    numeric(24, 6) NOT NULL CHECK (overhead_cost >= 0),
    total_cost       numeric(25, 6) NOT NULL
        GENERATED ALWAYS AS (material_cost + labor_cost + overhead_cost) STORED,
    calculated_at    timestamptz NOT NULL,
    PRIMARY KEY (item_id, site_location_id),
    -- Calculated data must not block the deletion of an unused source.
    FOREIGN KEY (item_source_id, item_id, site_location_id)
        REFERENCES item_source(id, item_id, site_location_id) ON DELETE CASCADE
);
CREATE INDEX item_standard_cost_source_idx ON item_standard_cost (item_source_id);

CREATE TABLE demand_forecast (
    id                uuid PRIMARY KEY,
    item_id           uuid NOT NULL REFERENCES item(id),
    site_location_id  uuid NOT NULL,
    demand_pool_id    uuid NOT NULL REFERENCES demand_pool(id),
    bucket_date       date NOT NULL,
    quantity          numeric(18, 6) NOT NULL CHECK (quantity >= 0),
    uom_id            uuid NOT NULL REFERENCES unit_of_measure(id),
    scenario          text NOT NULL DEFAULT 'baseline',
    UNIQUE (item_id, site_location_id, demand_pool_id, bucket_date, scenario),
    CONSTRAINT demand_forecast_site_fk
        FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id)
);
```

### 3.2 Publication Control & Durable Firm Planned Orders

```sql
-- Singleton row (seeded on install) coordinating authoritative run admission, publication, and firming.
CREATE TABLE mrp_planning_control (
    singleton_key           boolean PRIMARY KEY DEFAULT true CHECK (singleton_key),
    authoritative_run_id    uuid,
    next_admission_seq      bigint NOT NULL DEFAULT 0,
    published_admission_seq bigint NOT NULL DEFAULT 0,
    last_firming_seq        bigint NOT NULL DEFAULT 0
);

-- A firm planned order survives deletion of the original run.
CREATE TABLE mrp_firm_planned_order (
    id                      uuid PRIMARY KEY,
    origin_run_id           uuid NOT NULL,
    origin_planned_order_id uuid NOT NULL UNIQUE, -- one claim per planned order
    item_id                 uuid NOT NULL REFERENCES item(id),
    site_location_id        uuid NOT NULL,
    demand_pool_id          uuid NOT NULL REFERENCES demand_pool(id),
    item_source_id          uuid NOT NULL,
    order_type              text NOT NULL CHECK (order_type IN ('purchase', 'work', 'transfer')),
    intercompany            boolean NOT NULL DEFAULT false,
    vendor_id               uuid REFERENCES vendor(id),
    src_site_location_id    uuid,
    bom_id                  uuid REFERENCES bom(id),
    bom_revision_id         uuid REFERENCES bom_revision(id),
    quantity                numeric(18, 6) NOT NULL CHECK (quantity > 0), -- good units in the UOM family base unit
    start_qty               numeric(18, 6) NOT NULL, -- units started
    CHECK (start_qty >= quantity AND (order_type = 'work' OR start_qty = quantity)),
    release_date            date NOT NULL,
    receipt_date            date NOT NULL,
    available_date          date NOT NULL,
    status                  text NOT NULL DEFAULT 'firmed'
                             CHECK (status IN ('firmed', 'converted', 'cancelled')),
    converted_purchase_order_id uuid REFERENCES purchase_order(id),
    converted_work_order_id     uuid REFERENCES work_order(id),
    converted_transfer_order_id uuid REFERENCES transfer_order(id),
    CHECK (available_date >= receipt_date AND receipt_date >= release_date),
    CONSTRAINT mrp_firm_planned_order_conversion_check CHECK (
        (converted_purchase_order_id IS NOT NULL) = (status = 'converted' AND order_type = 'purchase') AND
        (converted_work_order_id IS NOT NULL)     = (status = 'converted' AND order_type = 'work') AND
        (converted_transfer_order_id IS NOT NULL) = (status = 'converted' AND order_type = 'transfer')
    ),
    CONSTRAINT mrp_firm_planned_order_site_fk
        FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id),
    CONSTRAINT mrp_firm_planned_order_src_site_fk
        FOREIGN KEY (src_site_location_id, src_site_location_id) REFERENCES location(id, site_location_id),
    CONSTRAINT mrp_firm_planned_order_source_fk
        FOREIGN KEY (item_source_id, item_id, site_location_id) REFERENCES item_source(id, item_id, site_location_id),
    -- Later changes to the source cannot change the frozen route.
    -- A work order already has a selected BOM revision.
    CONSTRAINT mrp_firm_planned_order_type_fields_check CHECK (
        (order_type = 'purchase' AND vendor_id IS NOT NULL
            AND bom_id IS NULL AND bom_revision_id IS NULL
            AND src_site_location_id IS NULL AND NOT intercompany)
        OR
        (order_type = 'work' AND bom_id IS NOT NULL AND bom_revision_id IS NOT NULL
            AND vendor_id IS NULL AND src_site_location_id IS NULL AND NOT intercompany)
        OR
        (order_type = 'transfer' AND src_site_location_id IS NOT NULL
            AND src_site_location_id <> site_location_id
            AND vendor_id IS NULL AND bom_id IS NULL AND bom_revision_id IS NULL)
    )
);
CREATE INDEX mrp_firm_planned_order_active_idx
    ON mrp_firm_planned_order (item_id, site_location_id, demand_pool_id)
    WHERE status = 'firmed';

-- Firming freezes the dependent requirements from mrp_requirement.
CREATE TABLE mrp_firm_planned_order_line (
    id                    uuid PRIMARY KEY,
    firm_planned_order_id uuid NOT NULL REFERENCES mrp_firm_planned_order(id) ON DELETE CASCADE,
    line_number           integer NOT NULL,
    line_type             text NOT NULL CHECK (line_type IN ('component', 'transfer_dispatch')),
    item_id               uuid NOT NULL REFERENCES item(id),
    site_location_id      uuid NOT NULL,
    demand_pool_id        uuid NOT NULL REFERENCES demand_pool(id),
    bom_operation_line_id uuid,
    quantity              numeric(18, 6) NOT NULL CHECK (quantity > 0), -- UOM family base unit
    need_date             date NOT NULL,
    UNIQUE (firm_planned_order_id, line_number),
    CONSTRAINT mrp_firm_planned_order_line_site_fk
        FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id)
);
CREATE INDEX mrp_firm_planned_order_line_node_idx
    ON mrp_firm_planned_order_line (item_id, site_location_id, demand_pool_id, need_date);

CREATE TABLE mrp_firm_planned_order_load (
    firm_planned_order_id uuid NOT NULL REFERENCES mrp_firm_planned_order(id) ON DELETE CASCADE,
    bom_operation_id      uuid NOT NULL REFERENCES bom_operation(id),
    work_center_id        uuid NOT NULL REFERENCES work_center(id),
    load_date             date NOT NULL,
    load_s                bigint NOT NULL CHECK (load_s > 0),
    PRIMARY KEY (firm_planned_order_id, bom_operation_id, load_date)
);
```

### 3.3 Immutable Run & Output Ledger (`audit_log.retention = "none"`, write-once after publication)

A requirement, a peg and a message can all refer to the same supply.
`mrp_supply` gives them one key in the run and links the supply to its source.
It distinguishes the two legs of a transfer line. Free stock uses the item, site and demand pool.
For each expiring lot, `mrp_supply_identity` also includes `lot_id`. This lets the same pool
hold one aggregate row and a separate row for each expiring lot. Only reserved stock uses `inventory_id`.

A requirement names exactly one demand source. The order type distinguishes planned work from a planned transfer.
A message names at most one requirement or supply. If both keys are null, the message concerns the whole item, site and pool.

```sql
CREATE TABLE mrp_run (
    id                    uuid PRIMARY KEY,
    subsidiary_id         uuid REFERENCES subsidiary(id), -- NULL = consolidated scope
    admission_seq         bigint NOT NULL,                -- monotonically assigned at admission (0 for simulations)
    base_firming_seq      bigint NOT NULL,                -- captured in snapshot tx
    status                text NOT NULL,
    engine_version        text NOT NULL,
    snapshot_at           timestamptz NOT NULL,           -- single instant mapped to planning dates
    snapshot_uri          text,                           -- optional retained PlanningSnapshot artifact URI
    display_horizon_days  integer NOT NULL DEFAULT 180 CHECK (display_horizon_days > 0),
    calc_horizon_date     date NOT NULL,
    forecast_scenario     text NOT NULL DEFAULT 'baseline',
    simulation            boolean NOT NULL DEFAULT false,
    plan_capacity         boolean NOT NULL DEFAULT false,  -- effective run setting
    combine_days          integer CHECK (combine_days >= 0), -- effective run setting, NULL = policy of each item
    started_at            timestamptz NOT NULL DEFAULT now(),
    completed_at          timestamptz,
    error_message         text,
    -- A successful simulation ends with its own status.
    CONSTRAINT mrp_run_status_check CHECK (
        status IN ('running', 'failed')
        OR (simulation AND status = 'completed')
        OR (NOT simulation AND status IN ('published', 'stale', 'superseded'))
    ),
    CHECK (subsidiary_id IS NULL OR simulation)
);

CREATE TABLE mrp_planned_order (
    id                       uuid PRIMARY KEY,
    mrp_run_id               uuid NOT NULL REFERENCES mrp_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    item_id                  uuid NOT NULL REFERENCES item(id),
    site_location_id         uuid NOT NULL,
    demand_pool_id           uuid NOT NULL REFERENCES demand_pool(id),
    item_source_id           uuid NOT NULL,
    order_type               text NOT NULL CHECK (order_type IN ('purchase', 'work', 'transfer')),
    intercompany             boolean NOT NULL DEFAULT false,
    vendor_id                uuid REFERENCES vendor(id),
    src_site_location_id     uuid,
    bom_id                   uuid REFERENCES bom(id),
    bom_revision_id          uuid REFERENCES bom_revision(id),
    split_index              integer NOT NULL DEFAULT 1 CHECK (split_index >= 1),
    quantity                 numeric(18, 6) NOT NULL CHECK (quantity > 0), -- good units
    start_qty                numeric(18, 6) NOT NULL, -- units started
    CHECK (start_qty >= quantity AND (order_type = 'work' OR start_qty = quantity)),
    required_release_date    date NOT NULL, -- backward-scheduled ideal release (may be < Day 0)
    release_date             date NOT NULL, -- attainable forward-scheduled release (>= Day 0)
    receipt_date             date NOT NULL,
    available_date           date NOT NULL,
    projected_available_date date,          -- settled by actual-dependency delay walk (NULL = Unknown)
    past_due                 boolean NOT NULL DEFAULT false,
    trigger_type             text NOT NULL CHECK (trigger_type IN ('mrp_shortage', 'safety_stock_refill', 'rop_trigger')),
    UNIQUE (mrp_run_id, id),
    CHECK (available_date >= receipt_date AND receipt_date >= release_date),
    CONSTRAINT mrp_planned_order_site_fk
        FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id),
    CONSTRAINT mrp_planned_order_src_site_fk
        FOREIGN KEY (src_site_location_id, src_site_location_id) REFERENCES location(id, site_location_id),
    CONSTRAINT mrp_planned_order_source_fk
        FOREIGN KEY (item_source_id, item_id, site_location_id) REFERENCES item_source(id, item_id, site_location_id),
    -- Later changes to the source cannot change the frozen route.
    -- A work order already has a selected BOM revision.
    CONSTRAINT mrp_planned_order_type_fields_check CHECK (
        (order_type = 'purchase' AND vendor_id IS NOT NULL
            AND bom_id IS NULL AND bom_revision_id IS NULL
            AND src_site_location_id IS NULL AND NOT intercompany)
        OR
        (order_type = 'work' AND bom_id IS NOT NULL AND bom_revision_id IS NOT NULL
            AND vendor_id IS NULL AND src_site_location_id IS NULL AND NOT intercompany)
        OR
        (order_type = 'transfer' AND src_site_location_id IS NOT NULL
            AND src_site_location_id <> site_location_id
            AND vendor_id IS NULL AND bom_id IS NULL AND bom_revision_id IS NULL)
    )
);
CREATE INDEX mrp_po_run_item_idx ON mrp_planned_order (mrp_run_id, item_id, site_location_id, demand_pool_id, available_date);

CREATE TABLE mrp_supply (
    id                             uuid PRIMARY KEY,
    mrp_run_id                     uuid NOT NULL REFERENCES mrp_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    supply_type                    text NOT NULL,
    inventory_id                   text REFERENCES inventory(id),
    lot_id                         text REFERENCES lot(id),
    purchase_order_line_id         uuid REFERENCES purchase_order_line(id),
    purchase_order_line_release_id uuid REFERENCES purchase_order_line_release(id),
    work_order_id                  uuid REFERENCES work_order(id),
    transfer_order_line_id         uuid REFERENCES transfer_order_line(id),
    firm_planned_order_id          uuid REFERENCES mrp_firm_planned_order(id),
    planned_order_id               uuid,
    item_id                        uuid REFERENCES item(id),
    site_location_id               uuid,
    demand_pool_id                 uuid REFERENCES demand_pool(id),
    UNIQUE (mrp_run_id, id),
    CONSTRAINT mrp_supply_identity UNIQUE NULLS NOT DISTINCT (
        mrp_run_id, supply_type, inventory_id, purchase_order_line_id, purchase_order_line_release_id,
        work_order_id, transfer_order_line_id, firm_planned_order_id, planned_order_id,
        item_id, site_location_id, demand_pool_id, lot_id
    ),
    FOREIGN KEY (mrp_run_id, planned_order_id) REFERENCES mrp_planned_order (mrp_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    CONSTRAINT mrp_supply_site_fk
        FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id),
    CONSTRAINT mrp_supply_source_check CHECK (
        -- Free stock is identified by item, site, pool and optional lot.
        (lot_id IS NULL OR (supply_type = 'inventory' AND inventory_id IS NULL)) AND
        num_nonnulls(item_id, site_location_id, demand_pool_id) IN (0, 3) AND
        num_nonnulls(inventory_id, purchase_order_line_id, purchase_order_line_release_id,
                     work_order_id, transfer_order_line_id, firm_planned_order_id,
                     planned_order_id, item_id) = 1 AND (
            (supply_type = 'inventory'                   AND (inventory_id IS NOT NULL OR item_id IS NOT NULL)) OR
            (supply_type = 'purchase_order_line'         AND purchase_order_line_id IS NOT NULL) OR
            (supply_type = 'purchase_order_line_release' AND purchase_order_line_release_id IS NOT NULL) OR
            (supply_type = 'work_order'                  AND work_order_id IS NOT NULL) OR
            (supply_type = 'transfer_in_transit'         AND transfer_order_line_id IS NOT NULL) OR
            (supply_type = 'transfer_awaiting_dispatch'  AND transfer_order_line_id IS NOT NULL) OR
            (supply_type = 'firm_planned_order'          AND firm_planned_order_id IS NOT NULL) OR
            (supply_type = 'planned_order'               AND planned_order_id IS NOT NULL)
        )
    )
);

CREATE TABLE mrp_requirement (
    id                      uuid PRIMARY KEY,
    mrp_run_id              uuid NOT NULL REFERENCES mrp_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    item_id                 uuid NOT NULL REFERENCES item(id),
    site_location_id        uuid NOT NULL,
    demand_pool_id          uuid NOT NULL REFERENCES demand_pool(id),
    demand_sales_order_line_id          uuid REFERENCES sales_order_line(id),
    demand_sales_order_line_release_id  uuid REFERENCES sales_order_line_release(id),
    demand_forecast_id                  uuid REFERENCES demand_forecast(id),
    demand_work_order_operation_line_id uuid REFERENCES work_order_operation_line(id),
    demand_transfer_order_line_id       uuid REFERENCES transfer_order_line(id),
    demand_firm_planned_order_line_id   uuid REFERENCES mrp_firm_planned_order_line(id),
    demand_planned_order_id             uuid,
    bom_operation_line_id   uuid,
    enables_supply_id       uuid,
    parent_requirement_id   uuid,
    need_date               date NOT NULL,
    required_qty            numeric(18, 6) NOT NULL CHECK (required_qty > 0),
    covered_on_time_qty     numeric(18, 6) NOT NULL DEFAULT 0 CHECK (covered_on_time_qty >= 0),
    covered_late_qty        numeric(18, 6) NOT NULL DEFAULT 0 CHECK (covered_late_qty >= 0),
    uncovered_qty           numeric(18, 6) NOT NULL DEFAULT 0 CHECK (uncovered_qty >= 0),
    projected_coverage_date date, -- NULL when uncovered_qty > 0
    at_risk                 boolean NOT NULL DEFAULT false,
    UNIQUE (mrp_run_id, id),
    FOREIGN KEY (mrp_run_id, parent_requirement_id) REFERENCES mrp_requirement (mrp_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    CHECK (covered_on_time_qty + covered_late_qty + uncovered_qty = required_qty),
    CONSTRAINT mrp_requirement_demand_check CHECK (
        num_nonnulls(demand_sales_order_line_id, demand_sales_order_line_release_id,
                     demand_forecast_id, demand_work_order_operation_line_id, demand_transfer_order_line_id,
                     demand_firm_planned_order_line_id, demand_planned_order_id) = 1
    ),
    FOREIGN KEY (mrp_run_id, demand_planned_order_id) REFERENCES mrp_planned_order (mrp_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    FOREIGN KEY (mrp_run_id, enables_supply_id) REFERENCES mrp_supply (mrp_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    CONSTRAINT mrp_requirement_site_fk
        FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id)
);
CREATE INDEX mrp_req_run_node_idx ON mrp_requirement (mrp_run_id, item_id, site_location_id, demand_pool_id, need_date);
CREATE INDEX mrp_req_enables_idx ON mrp_requirement (mrp_run_id, enables_supply_id)
    WHERE enables_supply_id IS NOT NULL;

CREATE TABLE mrp_pegging (
    id                    uuid PRIMARY KEY,
    mrp_run_id            uuid NOT NULL REFERENCES mrp_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    requirement_id        uuid NOT NULL,
    pegging_type          text NOT NULL CHECK (pegging_type IN ('hard', 'soft')),
    allocation_line_id    uuid REFERENCES allocation_line(id),
    supply_id             uuid NOT NULL,
    effective_avail_date  date,            -- settled effective availability date (NULL = immediately usable on-hand OR uncertain)
    supply_uncertain      boolean NOT NULL DEFAULT false,
    pegged_qty            numeric(18, 6) NOT NULL CHECK (pegged_qty > 0),
    late                  boolean NOT NULL DEFAULT false,
    FOREIGN KEY (mrp_run_id, requirement_id) REFERENCES mrp_requirement (mrp_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    FOREIGN KEY (mrp_run_id, supply_id) REFERENCES mrp_supply (mrp_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    CHECK ((pegging_type = 'hard') = (allocation_line_id IS NOT NULL))
);
CREATE INDEX mrp_pegging_req_idx ON mrp_pegging (mrp_run_id, requirement_id);
CREATE INDEX mrp_pegging_supply_idx ON mrp_pegging (mrp_run_id, supply_id);

CREATE TABLE mrp_action_message (
    id                uuid PRIMARY KEY,
    mrp_run_id        uuid NOT NULL REFERENCES mrp_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    item_id           uuid NOT NULL REFERENCES item(id),
    site_location_id  uuid NOT NULL,
    demand_pool_id    uuid NOT NULL REFERENCES demand_pool(id),
    requirement_id    uuid,
    supply_id         uuid,
    action_type       text NOT NULL CHECK (action_type IN (
                          'shortage', 'late_component', 'past_due_release', 'engineering_hold',
                          'blocked_allocation', 'dependency_cycle',
                          'reschedule_in', 'reschedule_out',
                          'excess_within_horizon', 'cancel', 'decrease_qty',
                          'review_displaced_receipt', 'expiring_stock', 'capacity_delay'
                      )),
    scheduled_date    date,
    suggested_date    date,
    scheduled_qty     numeric(18, 6),
    suggested_qty     numeric(18, 6),
    reason            text NOT NULL,
    FOREIGN KEY (mrp_run_id, requirement_id) REFERENCES mrp_requirement (mrp_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    FOREIGN KEY (mrp_run_id, supply_id) REFERENCES mrp_supply (mrp_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    CHECK (num_nonnulls(requirement_id, supply_id) <= 1),
    CONSTRAINT mrp_action_message_site_fk
        FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id)
);
CREATE INDEX mrp_action_run_idx
    ON mrp_action_message (mrp_run_id, action_type, item_id, site_location_id);

CREATE TABLE mrp_planned_order_load (
    mrp_run_id       uuid NOT NULL REFERENCES mrp_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    planned_order_id uuid NOT NULL,
    bom_operation_id uuid NOT NULL REFERENCES bom_operation(id),
    work_center_id   uuid NOT NULL REFERENCES work_center(id),
    load_date        date NOT NULL,
    load_s           bigint NOT NULL CHECK (load_s > 0),
    PRIMARY KEY (planned_order_id, bom_operation_id, load_date),
    FOREIGN KEY (mrp_run_id, planned_order_id) REFERENCES mrp_planned_order(mrp_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE
);
CREATE INDEX mrp_planned_order_load_run_idx ON mrp_planned_order_load (mrp_run_id, planned_order_id);

CREATE TABLE mrp_capacity_load (
    mrp_run_id     uuid NOT NULL REFERENCES mrp_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    work_center_id uuid NOT NULL REFERENCES work_center(id),
    load_date      date NOT NULL,
    capacity_s     bigint NOT NULL CHECK (capacity_s >= 0),
    existing_s     bigint NOT NULL CHECK (existing_s >= 0),
    load_s         bigint NOT NULL CHECK (load_s > 0),
    PRIMARY KEY (mrp_run_id, work_center_id, load_date),
    CHECK (load_s BETWEEN existing_s AND greatest(existing_s, capacity_s))
);
```

---

## 4. Functional Semantics & Engine Pipeline

### 4.1 Scheduling, Calendars & Precision Contract

Use lead times for purchases, transfers and make lots without capacity bookings.
For make lots with bookings, use the daily placement rules below.

* **Planning time zone.** MRP and scheduling read `system_setting.timezone`. Convert
  `mrp_run.snapshot_at` to the local date in that zone to get Day 0 (`snapshot_date`).
  `wamn-mrp set-timezone` checks the name against `pg_timezone_names` before writing it.
* **Calendar Precedence & Bounded Search:**
  * `buy`: Vendor calendar (if assigned, else destination site calendar) for procurement `lead_time_days`; destination site calendar for `gr_processing_days`.
  * `make` uses the producing site calendar for lead time estimates, release, receipt and goods processing (`gr_processing_days`).
  * `transfer`: Source site calendar for `dispatch_date`; elapsed/transit days for `lead_time_days`; destination site calendar for `receipt_date` and `gr_processing_days`. For zero-day transfers (`lead_time_days = 0`), search forward for a common working day within a bounded window (e.g., 366 days) and return `PlanError::SchedulingConflict` if sites have disjoint working weeks.
* **Make lead time.** At each extraction, use the active `bom_operation` rows of the selected
  BOM revision. Calculate two `Option<Decimal>` fields on `ItemSource` in the snapshot only.
  Keep at least nine decimal places.

  ```text
  day_s = weekly seconds of work at the operation's work center / working days per site week
  lead_time_fixed_days = sum(setup_time / day_s)
  lead_time_per_unit_days = sum((3600 / run_rate) / day_s)
  lead days for q base units = ceil(round_half_up(lead_time_fixed_days + lead_time_per_unit_days * q, 9))
  ```

  * Count the working days in the producing site's `workday_mask`. For each work center, combine
    the weekly windows of all active calendars linked through `work_center_shift_calendar`.
    Count overlaps once, including across the week boundary. A window runs for `duration_s` seconds
    or until `end_time`. An end at or before the start falls on the next day.
    Ignore exceptions and daylight saving changes when counting weekly seconds.
  * Use seconds for `setup_time` and zero for a missing value. The `run_rate` gives base units
    of the item per hour. Round the total for the whole lot half-up to nine decimal places
    in days, then round up to a whole working day.
  * Before applying the fallback, check every active operation of the selected revision.
    Reject any supplied rate that is zero, negative or nonfinite and any negative or nonfinite
    setup time, even when another rate is missing.
  * If the revision has no active operation or any active operation lacks a rate, leave both
    fields empty and use `lead_time_days`. Buy and transfer sources always use `lead_time_days`.
    Reject a snapshot with only one field, a negative value or an estimate on a buy or transfer source.
  * With capacity off, reject a rated route if a center lacks an active shift calendar or has zero weekly seconds.
    With capacity on, a resource can still supply hours there. Keep the rates for daily placement.
    Use `lead_time_days` for the whole revision whenever a calculation needs the lead time estimate in this case.
    For invalid operation or work center data, fail the run and name the operation and work center.
    If the lead in days does not fit in `u32`, fail planning and name the source.
* **Backward Scheduling, Forward Recovery & Child Need Dates:**
  * Work backward from the date set in section 4.3 through `gr_processing_days` to `receipt_date`.
    Subtract the lot's lead time to get `required_release_date`. Section 4.3 explains when
    a reorder or refill uses the earliest feasible release from Day 0.
  * Define `next_working_day(d)` as **inclusive** when `d` is open.
  * If `required_release_date < snapshot_date`, flag `past_due = true` and emit `past_due_release`.
    Keep the required date. Schedule forward from the later of that date and
    `snapshot_date + planning_time_fence_days`. Apply the release calendar.
    Use the lot's own lead time to compute `receipt_date` and `available_date`.
  * **Early purchases:** `ItemPlanningPolicy.order_early_days` moves the final release of a purchase. Work backward from the same date through
    `gr_processing_days + order_early_days` site working days, but not before Day 0 and the fence. Then schedule forward as usual.
    * `required_release_date`, `past_due`, the lots, the pegs and the choice of the source stay those without these days. So a purchase never arrives later than without them.
    * A refill of the safety stock comes early too. Reorder point lots, transfers and work orders ignore the field.
    * The default is 0, and extraction always sets 0. Only the factory simulation uses other values. No table has a column for it.
  * **Child requirement need dates:** Always **`release_date`** (the attainable production start or transfer dispatch day)—*never* the finished-item `available_date`. Existing work-order inputs use their scheduled operation need date for both netting and delay propagation; downstream consumers use post-processing availability.
* **First date of an order:** `SupplyOccurrence.wanted_date` is the receipt date that the order needs for its first need. It is empty if the order is not late against it.
  * Netting counts the order from the earlier of `wanted_date` plus goods processing and the expected date. So a late order still covers its first need, and MRP plans no second order for that need.
  * All pegs, messages and stock projections use the expected date. The need is late until then.
  * A need does not wait for a late order if a free receipt comes sooner. MRP then changes the pegs and no quantity.
  * Extraction reads the first date without a new column:

  | Order | First date |
  | :--- | :--- |
  | Purchase line | `requested_at` of the line. A scheduled release has no first date. |
  | Work order | `required_completion_at` |
  | Firm planned order and its converted order | Also the first need of the lot in the pegs of the run that planned it. The earlier date counts. Without that run, use only the dates of the order. |

* **Refill date of an order:** A late refill of the safety stock can have no need. `SupplyOccurrence.refill_date` is the day on which it could be usable without the hours of other work.
  Extraction reads it from `suggested_date` of the `capacity_delay` message of the run that planned the order. The check of the safety stock counts the order from this day, so MRP plans no second refill.
  Needs still count the order from its first date or its expected date.

* **Overdue orders:** The receipt date is the revised ETA, or the fixed date without one. If it is before Day 0, count the open order as a receipt on Day 0.
  This holds for work orders, purchases, transfers and firm planned orders. Add goods processing to get the usable date.
  Netting counts the order from its old date, so it stays with its need, and MRP plans no second order.
  * MRP waits for an order that never comes. Somebody must cancel it.
  * For a work order, delay propagation adds the remaining run days and sets the projected date.
  * Keep the stored date. Do not use the end from a schedule.
  * Always emit `late_component`. The reason states that the receipt is overdue and gives the expected date. If an input has no reliable date, the reason leaves out the date and names this input problem.
  * Units that cover safety stock or a reorder level are no excess. This also applies if an input has no reliable date, because MRP counts on the order and plans no refill. Receipts with a date cover the level first. For units above that level that no need uses, emit `excess_within_horizon` with the old date. Do not recommend `cancel` or `decrease_qty`.
  * A receipt without any date is marked `supply_uncertain = true` (`effective_avail_date = NULL` / `Unknown`). It never enters the dated queue.
  * A rework job can use its own item. Keep hard reservations. When assigning free supply in a pool, skip the job’s own output and the output of any job that already depends on it, directly or through other rework jobs. Try the next supply and plan any shortage. Later exchanges keep these input pegs.
* **Positive-Feasibility Lot Sizing & Precision:**
  * Validate every active `item_source` before netting. When `order_multiple` ($\mu$) is set, compute positive lower bound $L_+ = \max(\mu, \lceil \text{min}/\mu \rceil \mu)$ and upper bound $U = \lfloor \text{max}/\mu \rfloor \mu$ (when `max` is set); reject $U = 0$ or $L_+ > U$.
  * Four `(max, multiple)` branches: (1) neither: 1 order of $\max(S, \text{min})$; (2) multiple only: 1 order of $\max(L_+, \lceil S / \mu \rceil \mu)$; (3) max only: $k = \max(1, \lceil S / \text{max} \rceil)$, $T = \max(k \cdot \text{min}, S)$; (4) both: $k = \max(1, \lceil S / U \rceil)$, $T = \max(k L_+, \lceil S / \mu \rceil \mu)$, starting each at $L_+$ and distributing $T - k L_+$ up to $U$.
  * In both capped branches, start each lot at its legal minimum. Distribute the remaining quantity to earlier lots first, up to each lot's legal maximum.
  * A split can contain at most 10,000 lots including all FOQ repetitions. Exceeding this limit returns an explicit planning error.
  * For a nonstock parent without a stock UOM, use the family base unit as its production unit with `parent_stock_rate = 1`.
  * Multiply before dividing in checked `Decimal` arithmetic (`(parent_qty * qty_per_unit * comp_rate) / parent_stock_rate * (1 + scrap_allowance_rate)`), rounding half-up to 6 decimal places once at the final requirement; reject ambiguous rounding and initially positive requirements that round to `0`. Exhaustion of a previously representable gross requirement at six-place base-unit precision leaves zero remaining demand.

#### Planned yield

`item_source.yield_pct` is the share of good units that a make source delivers.
MRP plans the loss at the end of the last operation, so all operations and all inputs process the units started.
Demand, supply, pegs, coverage and `built_quantity` stay in good units.
`quantity` holds the good units of an order and `start_qty` holds its units started.
The two are equal for purchases and transfers and for a yield of 100.

* Convert a need once for each candidate source: $S = \lceil \text{need} \cdot 100 / \text{yield} \rceil$ at six decimal places.
  Then split $S$ with the lot rules above. The minimum, maximum, multiple, fixed quantity and lot count limit apply to units started.
* The good units of a lot are $\lceil \text{start} \cdot \text{yield} / 100 \rceil$ at six decimal places. All lots together always cover the need.
  If a need without a multiple becomes several lots, reduce the last lots by the added rounding.
  All lots together then give the good units of one lot that starts $S$ units. Keep the minimum. Do not reduce fixed batches.
* A fixed order quantity is a number of units started. A reorder point adds one such batch. Do not divide the batch by the yield.
  The maximum stock of `min_max` is in good units, so convert the gap.
* Use units started for component needs, lead time by quantity, hours and the operation quantity of a work order.
* Firming and conversion keep both quantities. A later edit of the source yield does not change an existing order.
* A phantom item with an active make source below 100 is an error, because MRP makes no order for it.

For example, a need of 100 at a yield of 95 with a multiple of 1 starts 106 units and supplies 100.7. An item with whole units supplies 100.

#### Whole units

The column `whole_units` of a unit type says that its items have whole units. Each quantity of the item in the base unit is then a whole number. The default is false.
For all other items, each rule and each result of this document stays the same.

* **Units started and good units.** Round the units started of an order up and its good units down: $\text{good} = \lfloor \text{start} \cdot \text{yield} / 100 \rfloor$.
  Start the smallest whole number whose good units cover the need. The lot limits still count units started.
* **Several lots with a yield below 100.** Split the good units and not the units started, because each lot rounds down.
  Use the lowest number of lots. Give each lot the good units of its legal minimum. Then fill the first lots first, up to the good units of the maximum.
* **Fixed quantity.** Repeat the batch until its good units cover the shortage.
* **Part need.** Round the need of each order line up once, after the allowance. Two orders of 3 units with 0.5 brackets each need 2 and 2 brackets.
  The unit type of the part decides and not the one of the parent. 4.08 motors become 5, and 4.08 kg of grease stay 4.08 kg.
* **Phantoms.** The row of a phantom shows its own need rounded up. Its parts use the exact need along the path, so each part rounds once.
* **Advice.** To reduce an order, round its units started up and its good units down.
* **Errors.** Refuse a stored quantity with a fraction. Name the field, the value, the record and the item.
  If the largest order of a source gives no good unit, the source is infeasible. Each order of a fixed quantity also needs a good unit. This rule applies to the sources that a plan can use.
* A stored `quantity_per_unit` and an `expected_quantity` can stay fractions. Only the need of an order is whole.

| Need | Yield | Maximum | Units started | Good units |
| --- | --- | --- | --- | --- |
| 100 | 95 | none | 106 | 100 |
| 100 | 95 | 50 | 50, 50 and 7 | 47, 47 and 6 |
| 1 | 99 | none | 2 | 1 |
| 3 | 99 | 1 | error | 0 |

#### Daily placement of make lots

A route lists the active operations of the selected bill of materials (BOM) revision in line order.
Use this rule with capacity on and a rate for every active operation.
Keep the lead time rule above for a route without active operations or with a missing rate. Book no hours for that route.

A **station** represents one resource. A **station day** equals the longest open time of any one station at the center that day.
The **bucket** sets the daily limit at one center. Multiply the sum of open seconds by `capacity_limit_pct / 100`.
Round the bucket down once to whole seconds. For example, two stations open for 16 hours each provide 28.8 hours at 90%.
For each operation, compute `setup_time + start_qty * 3600 / run_rate`. Round up once to whole seconds.
Use checked arithmetic without floating point.

With capacity on, `system_setting.capacity_buffer_days` sets the preferred number of extra site working days between work and receipt.
Zero means no buffer. Apply the buffer only to new make lots that directly cover a sales or forecast shortage.
Each lot qualifies by its own needs and tries its own buffer.
If a sale orders a phantom, its components inherit the sale. Their make lots qualify because the phantom has no lot of its own.
An ordinary subassembly need follows the parent release date and gets no buffer of its own.
Existing orders, purchases, transfers, reorder point lots and safety stock refills get no buffer.
Step 1 uses no buffer.

Step 1 places each lot alone in an **empty shop**. This is the shop with its shift hours and without any other work.
Step 2 places the final lots with the hours of other work. See "Hours by date" in section 4.3 for their order.

1. Set the first allowed release to Day 0 plus `planning_time_fence_days` in calendar days.
   Start the search interval on the first site working day on or after this boundary.
2. For demand or a safety stock refill, find the last site working day on or before the target date.
   Subtract goods processing in site working days to get the receipt deadline.
   For an eligible lot, start with a buffer of `capacity_buffer_days`. For other lots, use zero. For a buffer of N days, move the search deadline back N site working days from the receipt deadline.
   Start on the last open day before the search deadline and work backward from the last operation to the first.
   Each operation must finish before the next starts. Two operations can share a day.
3. Take the least of the remaining operation seconds, free bucket seconds and the time left in the lot's station day.
   Each booking uses a fraction of a day. Divide its seconds by the center's station day in seconds (`station_s`). Sum these fractions across operations and centers.
   Keep the sum at most one, rounding remaining time down if necessary.
   An unlimited center ignores the bucket but still uses station time and follows operation order.

   Run each operation on consecutive open days of its center. A finite center is open when both station and bucket seconds are positive.
   Skip closed days without breaking the operation. At a finite center, the lot's full share equals the smaller of one station day and the bucket before other load.
   Only the first and last days of the operation can use less.

   Working backward, take the free hours on the last day, including any time left on a day shared with the next operation.
   Each earlier open day must provide the full share or all remaining seconds, whichever is less.
   If other load prevents this, discard only this operation's bookings and restart with the free hours on that day.
   If none remain, move to the next day with free time in the search direction. Keep the hours of all other operations.
   Apply the same rule to orders without usable stored hours.
4. If the lot does not fit, reduce its buffer by one site working day and try again. Stop reducing it at zero.
   If a gap in source dates moves the target later, accept a trial with a buffer only if the lot finishes goods processing by the original need date.
   A lot without a buffer can keep a later target, because its source starts later.
   Lots in the same split can use different buffers. MRP does not repeat the split without a buffer.

   If the search without a buffer fails, the lot is late. Use the rule for late lots below.
   A reorder point lot always starts with a forward search from the first allowed site working day in route order.
   It takes the first day's free hours and restarts on any later open day that cannot provide the required time.
   Stop 1,830 calendar days after `calc_horizon_date`. If work remains, fail the run and name the work center.
5. Release on the first booked date or the preceding site working day if the site closes that day.
   Overtime counts on closed site days only if the release respects the fence.
   Count one site working day plus the accepted buffer after the last booking to get the receipt date.
   Then add goods processing to get the available date.
   Set `required_release_date` to the release for a successful backward search.
   For a late lot, use the release of the empty shop. If even the empty shop cannot meet the need, use the required date from the lead time rule without capacity.
   Only a required release before Day 0 sets `past_due`. Set each component's need date to `release_date`.

**Late lots reserve no hours.** A late lot does not fit between the first allowed day and its need.
The order of late lots is the task of the finite schedule. If MRP reserved hours for them, each new run could move other lots.

- Set `release_date` to the release of the empty shop, but not before the first allowed day. The parts are then due on the same day in each run.
- Write no rows to `mrp_planned_order_load` or `mrp_capacity_load`.
- After all lots have their hours, place each late lot forward from its release. Count existing orders, all lots with hours and the other late lots of the same group.
  This gives `receipt_date` and `available_date`. It is only an expected finish.
- Emit `capacity_delay` if other work is the reason. Emit `past_due_release` if the required release is before Day 0.
- The finite schedule decides which late lot gets a station first. It uses the date of the first need. See "Orders and results" in the scheduling document.

`mrp_capacity_load` therefore shows the hours of existing orders and of the lots that are in time.
Limit: later lots do not see the hours that late lots will need. If a station has much late work, new lots on the next days look possible until their release.

Example. A pump needs a motor. Each takes one full day on the same machine. The sale needs the pump on Friday, and on Thursday morning nothing is made.
Both lots are late and take no hours. The motor is released on Thursday. The pump comes one day late, and no other lot moves.

**Limits of daily placement.** Two operations of a lot can be days apart if a work center is full. Setup can span closed hours.
The scheduler pauses a job during closed hours but never interrupts it for another job.
MRP checks neither station assignment nor sequence within a day.
It ignores efficiency factors, capabilities and resource requirements of individual operations.
Sales and forecasts beyond the calculation horizon reserve no hours of their own.
Existing orders still take hours, and their open inputs can require new lots.
A lot for demand inside the horizon can finish beyond it.

The buffer never makes its own lot late, because the lot tries each smaller buffer.
Known limit: the buffer of one lot can take hours that another lot needs, also in the same split. The other lot is then late and gets `capacity_delay`.

### 4.2 Normative Snapshot Extraction (`wamn_mrp` $\to$ `PlanningSnapshot`)
Executed in one `REPEATABLE READ READ ONLY` transaction, normalizing **all** quantities (inventory, releases, WO lines, allocations, forecasts) to each item's UOM family base unit before aggregation:
1. **Control Counter:** Read `mrp_planning_control.last_firming_seq` into `base_firming_seq`.
   Read `system_setting.max_plan_rows` for every run. With capacity on, also copy `capacity_buffer_days` into `CapacityInput`.
   If an older snapshot omits these fields, use no row limit and zero buffer days.
   **Combined days.** Read `system_setting.combine_days`, unless the run overrides it. With a number `n`, change the policies
   in the snapshot before you calculate the horizon. Never change the stored policies.
   * A policy qualifies with `planning_method = 'mrp'` and the rule `l4l` or `poq`. Exclude phantoms and items that wait for engineering.
   * The item and site need at least one source with `active = true`, and all of these must be make sources.
     Ignore the dates of the sources. An expired purchase source that is still active prevents the change on every planning day.
     Ignore inactive sources that extraction loads for firm planned orders.
   * Plan a qualifying policy as `l4l` with `combine_days = n` and no `period_order_days`. Leave all other fields unchanged.
   * Store `n` in `mrp_run.combine_days`, also for a failed run that read the setting. Store null for the item settings.
   * Checks of catalog edits use the system setting, because the grouping changes the horizon.
2. **Opening stock and blocked inventory.** Select individual `inventory` rows with `composite = false`
   and `quantity > 0`. Use `LEFT JOIN lot ON lot.id = inventory.lot_id` and
   `LEFT JOIN lot_status ON lot_status.id = lot.status_id`.
   * A row needs `inventory_status.active` and `location_type.nettable` to count as nettable.
     If the row has a lot, also require `lot_status.active` and a lot that has not expired.
     Lots on hold and closed lots fail the status check.
   * Convert a finite `lot.expiration_at` to a date in `system_setting.timezone`. Subtract one calendar day
     to get `last_usable_date`. The lot has expired on the planning day if `last_usable_date < snapshot_date`.
     A null value or `+infinity` means the lot never expires. Treat `-infinity` as expired.
   * Keep reservations by `allocation_line.supply_inventory_id`. For a non-nettable row, keep only
     the reserved units in `blocked_inventory`. This undated supply blocks substitution and duplicate
     buying. Report `blocked_allocation` and count the units as uncovered for dated coverage.
     For a nettable row, put reserved units in `hard_inventory` by inventory ID.
     Do not check lot expiry against the reserved demand date.
   * Group free units by `(item_id, site_location_id, demand_pool_id)`. Add stock without a lot
     and stock in lots that never expire to `OpeningStock.free_qty`. For each lot with a finite
     expiry, sum its free units across rows in the group. Store the sum and last usable day in
     `OpeningStock.expiring` under the lot ID. Omit lots with no free units.
3. **Open Work Orders (Output & Remaining Inputs):** Extract each open `work_order`'s remaining good output `GREATEST(0, wo.quantity - wo.built_quantity)`, fixed dates, and remaining duration (if known). Extract every open `work_order_operation_line` input, including manually added ETO lines, linked directly to `EnabledSupply::WorkOrder(wo.id)`. Never re-explode a BOM for an existing work order.
   * Read the start from `planned_start_at`. Use `planned_end_at` for the receipt date or
     `required_completion_at` if the end is missing. A duration estimate supplies neither date.
   * Set `received_qty` to `work_order.built_quantity` in base units. Set `started` to true
     if the order has built any output or any input line has `consumed_quantity > 0`.
     Otherwise set it to false.
   * If both planned dates exist, keep them. For manual and converted orders with no built
     quantity and no material consumption, keep the full planned interval. After progress,
     count working days from the later of planned start and Day 0 to planned end.
   * If the planned end is before Day 0 and the order has progress, the planned interval says nothing about the rest of the work.
     Use the estimate from the rates below for the open operations. If a rate, a unit or regular shifts are missing, keep the full planned interval and do not fail the run.
     If the order has operations but none is open, the remaining duration is 0 days. If it has no operation at all, keep the full planned interval.
   * If either planned date is missing, use only open `work_order_operation` rows.
     Convert the order's remaining output to units to process: `remaining * start_qty / quantity`, rounded up at six decimal places.
     If `start_qty` equals `quantity`, use the remaining output itself. Then convert it to each operation's unit. An empty operation unit
     means the work order unit. Use that quantity as `q` and the rate in that unit per hour.
     Check all supplied rates and setup times on every open operation under section 4.1.
     With no open operation or any missing rate, leave the duration unknown.
     With capacity on, leave the duration estimate unknown if any open operation's work center lacks regular shifts.
     Still validate operation rates, setup times and units.
     For a duration estimate, check the work centers and units. Use `day_s` and setup seconds from section 4.1.
     Sum all operations, round the total days half-up to nine decimal places, then round up once to whole days.
     `remaining_run_days = ceil(round_half_up(sum((setup_time + q * 3600 / run_rate) / day_s), 9))`.
   * In the line unit, compute `remaining = max(0, expected * (1 + scrap) - consumed)`. Apply `scrap_allowance_rate` once to `expected_quantity` before subtracting actual `consumed_quantity`. Convert the balance to base units, then round half-up once to 6 decimal places. For an item with whole units, round up to a whole number instead. With 4 expected, an allowance of 2 percent and 2 consumed, 3 are open.
   * Lost units reduce the supply and the needs of a work order. `start_qty` never changes. The supply is `quantity - built_quantity`.
     After each loss, `quantity` is the smaller of `quantity` and `start_qty - scrapped_quantity`. So the planned loss is used first. With 100 units started and 95 good ones planned, 3 lost units keep 95 and 8 lost units give 92.
     The next run plans only the missing units.
   * Units that an earlier operation lost need no parts at this operation. The units of an input line are `start_qty` minus the units lost at operations with a lower line number.
     If `quantity_per_unit` still gives the expected quantity of all started units, the need is `quantity_per_unit * units - consumed`. Otherwise it is `expected * (1 + scrap) * units / start_qty - consumed`.
     Round it once as above. It is never below zero.
     Example: 100 units start, and 8 are lost at operation 10. Operation 20 needs 2 motors for each unit with an allowance of 2 percent. The need is 187.68, so 188 motors.
   * Material can be issued in advance. Once all gross input is issued, remaining input is zero even with unfinished output. If the original gross requirement rounds to a positive base quantity and the remaining balance rounds to zero, treat the input as exhausted. Never infer consumption from remaining output. Record additional requirements explicitly.
   * Reject incompatible units on every retained outstanding input, including required future dependency chains. Identify the work order, operation and input line.
4. **Orders, Releases, Transfers & Firm Planned Orders:**
   * Reconcile PO/SO releases across the full schedule (closed, cancelled, open, and residual) so $\sum \text{open\_releases} + \text{residual} = \text{line\_open\_qty}$.
   * For a quantity-bearing purchase or sales line, `line_open_qty = max(0, ordered_quantity - cumulative_received_or_fulfilled_quantity)`.
   * Apply named receipts to their releases first. Attribute unnamed receipts to remaining closed-release balances before open releases, in `(scheduled_at, release_number, id)` order within each group. If a posting strands another release's reservation, reject the entire posting.
   * Count each purchase receipt once in base units. For each open release, sum the posted
     `receipt_line.received_quantity` values that name it. Add its share of the unnamed receipts
     to get `received_qty`. For the residual line, set `received_qty` to the part of
     `purchase_order_line.received_quantity` left after all release assignments.
   * Attribute cumulative sales fulfillment once to closed releases first, then open releases, in schedule order within each group, then to the line remainder.
   * For forecast consumption, use the release date for each release.
     For the line remainder, use `promised_at`, then `requested_at` if the promise date is missing.
     If both dates are missing, use `snapshot_date` for the open quantity.
     Use that date for fulfilled units only if the header and line are open and the line has no releases.
     A release of any status prevents this fallback for fulfilled units.
     Closed undated lines without releases consume no forecast.
   * Split open transfers into `transfer_in_transit` (`fulfilled_quantity - received_quantity`, no origin dependency) and `transfer_awaiting_dispatch` (`quantity - fulfilled_quantity`, linked to the origin dispatch requirement at `src_site` via `EnabledSupply::TransferAwaitingDispatch(tol.id)`).
   * For the leg awaiting dispatch, set `received_qty` to `transfer_order_line.fulfilled_quantity`
     in base units. This counts all units the origin has dispatched.
   * For these purchases, work orders and transfers awaiting dispatch,
     `received_qty + remaining_qty + withheld_qty` gives the total for that line, release or order.
     Set `received_qty` to zero for transfers in transit and firm planned orders.
     Set `started` to false for all receipts except work orders.
   * Load each `mrp_firm_planned_order` with `status = 'firmed'` as fixed supply and its frozen
     lines as demands with `EnabledSupply::FirmPlannedOrder(firm_planned_order.id)`.
     Keep its stored `item_source_id`, dates and lines even if the source expires or becomes
     inactive. Keep an inactive source in the snapshot only for the firm order, without a
     vendor calendar. It contributes no new orders, graph links, lead time or transfer
     duration. A make source that expired before Day 0 needs no current BOM or shift calendar
     to supply the frozen order.
   * Load active, unexpired `allocation_line`s (active header + active line, `quantity > consumed_quantity`, `expires_at IS NULL OR expires_at > snapshot_at`). Apply explicit `*_release_id` allocations to their named releases first, then distribute parent-line (`*_release_id IS NULL`) allocations deterministically FIFO across remaining unreserved release quantities `(scheduled_at, release_number, id)`. For `transfer_order_line` allocations, apply **transit-first** splitting (`transfer_in_transit` before `transfer_awaiting_dispatch`).
   * **Committed orders beyond the calculation horizon.** With capacity on, keep open work orders, transfers awaiting dispatch and firm planned production and transfer orders.
     Apply this rule when the order has open output, a fixed receipt date on or after Day 0 and availability after `calc_horizon_date`.
     For transfers, both sites must fall within the run and the snapshot must include the origin dispatch requirement.
     Follow the same chain as for a hard allocation, even when a later sale reserves the entire output.
     Keep every open input, its reservations and the orders that supply it at each level, even after the horizon.
     Never count the output without its open inputs. Retaining an order does not extend the receipt cutoffs in section 4.3.
   * For each receipt, sum the base units allocated to demand beyond the calculation horizon
     that extraction leaves out of the snapshot. Subtract this sum from `remaining_qty` and
     record it in `withheld_qty`. Use zero when no units are withheld. Reservations for retained
     demand stay in the hard allocations.
5. **Dated sources and route validation.** Read `item_source.priority` into `ItemSource.priority`.
   Lower numbers mean higher preference. Use the default of 1 for existing rows.
   Several active sources for the same item and site can share a day and a priority.
   Gaps are valid. The database checks each row separately. Neither a gap nor a tie
   generates an action message.
   * Count both the effective date and the expiration date. A missing date leaves that end open.
     Keep all active sources in the snapshot, including those outside the calculation interval.
   * Each in-scope MRP, reorder point or phantom node needs an active source valid for at least
     one day from `snapshot_date` through `calc_horizon_date`. Only make sources count for a
     phantom. Skip engineering holds and nonphantom nodes with method `none`.
   * If no such source exists, fail with `MissingRoute`. Report the item, site and Day 0.
     List the active source IDs valid on Day 0, if any. Otherwise give the ID of the source
     that last expired before Day 0 and the ID of the next to start, where available.
   * Check every active source that touches the interval. Require a policy at each in-scope
     transfer origin and component node. For each make source, check the BOM for the item and
     site, its revision and its components. Extraction still requires one eligible revision
     for the full calculation interval for each such BOM. A missing revision gives
     `MissingRoute` with the item, site, first day of that source in the interval and source ID.

6. **Capacity input.** With capacity on, build `PlanningSnapshot.capacity` in the same transaction.
   * Read progress for all open work orders, including orders with both planned dates.
     Use `work_order_operation` targets and sum `production_execution_operation.completed_quantity` per operation after unit conversion.
     Reject incompatible order, operation or execution units even when the remaining quantity is zero.
   * Use active resources from the work center's `sched_resource_group` through `sched_resource_group_member`.
     Without a group, use the center's own active `sched_resource`. Only when neither link exists, use one station with the work center calendars.
     An empty group supplies zero hours. Check finite centers on fully rated replenishment routes and on existing orders that require reconstruction.
     If any such center has zero bucket seconds throughout the regular week, fail the run and name the center.
   * Use the scheduler's shift rules. Merge overlaps per station. Overtime overrides shifts and downtime overrides both.
     Count overnight hours on the local dates they occupy. Account for daylight saving changes and exclude time before `snapshot_at`.
     Keep dated exceptions through the last forward search day, 1,830 calendar days after `calc_horizon_date`.
     After that day, use only the regular weekly pattern, even for existing work and stored bookings.
   * Add at most one warning to `RunOutcome.warnings` with counts of routes and orders without hours.
     Missing operations, rates or a receipt date can prevent a booking.
     Warn once about resources that belong to several centers. Each center counts all their hours.

#### Hours of existing orders

Before placing new lots, reserve hours for firm planned production orders and open work orders.
Keep their dates and coverage unchanged. Existing work can exceed a bucket. A full or overbooked day offers no time to new lots.

In a simulation for one subsidiary, start with the work centers at its sites.
The site of the BOM revision determines which routes belong to the run.
For each fully rated replenishment route, include every active operation, even when another subsidiary owns its work center.
Load each such center with its calendars and capacity limits. If a center is missing, fail extraction and name the operation and center.
Reserve hours for orders from any subsidiary with an outstanding operation at any of these centers.
This rule does not add receipts from other subsidiaries to local supply.
For an order without operations, use the order's subsidiary to decide whether to warn.
When reconstructing an order, place all outstanding operations in sequence, including those at centers outside the scope.
Keep the calendars and stored hours of included orders at every selected center and every extra center needed for reconstruction.
The extra centers do not bring in unrelated orders.

1. Use stored hours for a firm planned order. After conversion, require exactly one firm order linked to the open work order.
   Match the item, site, BOM revision, both quantities and planned start and end dates.
   Match each work order operation, including closed operations, to its bookings by BOM operation ID and work center.
   Check the target quantity against the units started. Check the planned dates. Ignore the current BOM sequence.
   Check the stored days in work order line number order. Each operation's last booked day must fall on or before the next operation's first booked day.
   For each outstanding operation, compare its full duration before progress with its stored total in seconds.
   If any check fails, reconstruct the whole order. Otherwise reuse the stored hours and adjust for progress.
   A late lot has no booked days, so firming stores none. Reconstruct such an order.
2. For each open operation, convert progress to base units. Use the order's `start_qty` if the operation has no target.
   A completed quantity counts processed units, including scrap. Built output counts good units.
   Convert built output with `built_quantity * start_qty / quantity`, truncated at six decimal places. If `quantity` is 0, keep built output unchanged.
   For an order with lost units, use `start_qty - scrapped_quantity` in place of `start_qty` and add the units lost at this operation or later.
   Also take the units lost at earlier operations from the target. Example: 100 units start, 8 are lost at operation 10 and 46 of 92 are built. Both operations have 46 units left.
   The stored days of a converted order stay valid after a loss. A loss at any operation means that the order has started.
   Subtract the larger of converted built output and total completed quantity from the target. Treat a negative remainder as zero.
   Count a running operation once. Include setup only when the operation has no progress and does not run.
   For a started order, fill each operation's stored days from last to first with its remaining seconds.
   Drop unused hours. If any operation lacks enough stored time, reconstruct the whole order.
3. Move stored seconds before Day 0 to Day 0. Reserve all usable stored hours before reconstructing other orders.
4. For orders without usable bookings, skip orders without operations, a receipt date or rates and include them in the warning.
   Treat closed operations as complete. For a firm order without bookings, use the active operations of its own BOM revision.
   Take the latest receipt first. For equal dates, process firm planned orders before work orders.
   Within each type, use ascending order UUID.
   For a future receipt, work backward from that date using section 4.1 with Day 0 as the lower bound.
   If the work does not fit, repeat backward without bucket limits. Carry all time before Day 0 onto Day 0.
   For receipt on or before Day 0, place remaining work forward from Day 0.
   An order from a late lot has a receipt date after its expected finish. Place it backward from that date like all other orders.

### 4.3 Per-Node Netting, Iterative Late-Supply Reconciliation & Explosion (`mrp-core`)

**Optional row limit.** With capacity on or off, `max_plan_rows` limits the sum of planned orders and requirements per run.
The default is null, which means no limit. A plan that exactly meets the limit can proceed.
Count each input requirement once after horizon filtering and forecast consumption.
Count a phantom parent and each child separately. Before BOM explosion, reserve a row for each component requirement.
Before creating a transfer dispatch requirement, reserve its row.
After source selection, reserve one row per lot in the complete split before creating any of its orders.
Discarded trials and retries use no rows. Supplies, pegs, messages and load rows do not count.

If a reservation exceeds the remaining rows, stop planning immediately.
If a split exceeds both the remaining rows and the 10,000-lot limit, report the row limit.
Mark the run as `failed` and keep the published plan. The API returns HTTP 422.
The API and command report the limit and suggest a shorter horizon, less demand or a larger maximum order quantity.

**Planning order.**
Build one sourcing graph from all active sources that touch the calculation interval at nodes
that need a route. Each make source links to its BOM components. Each transfer links to its
origin for the same item. Only transfers across the selected `subsidiary_id` boundary end at
external leaves. A consolidated simulation uses the same graph as an authoritative run.
Reject a cycle even if the sources in it never share a day.
Process parents before children in Kahn's topological order. Keep pools separate at each node.
A node represents one item at one site. It becomes ready when all possible parents finish.
Take the smallest ready item and site key, with capacity on or off. Finish the entire node before choosing another.
This order never depends on hours.

**Plan dates with capacity on.** Step 1 nets each node with the dates of the empty shop.

* A make lot with a rated route takes its release from the empty shop and not from its lead time. Purchases, transfers and routes without rates use the lead time.
* Each lot of a split gets the date of the first need that it covers. This is its **plan date**. Its release in the empty shop is the need date of its parts.
  To find it, MRP assigns the supplies of a pool to the needs a second time. The order of the supplies is first day of the group, last usable day, number in the group, and existing orders before new lots.
  An existing order without a history takes the earlier of its own date and the first need that it covered.
* Without a history, open orders with equal needs serve the lots with the first hours, by receipt date.
  Planned lots with one need day and one priority have equal needs in step 1. Step 2 places the lot with the lowest number last.
  So the new lots go to the lowest numbers, and the open order with the first receipt goes to the highest number. This changes no quantity. Stock stays with its need.
* All lots of one item, site, pool and trigger with the same first need day are one **group**, also with `combine_days = 0`. A new lot takes the lowest free number of its group.
* If the lots of a POQ period also restore the safety stock, they all keep the first day of the period.
* Needs with equal date, priority and rank sort by their parent: item, site, pool, trigger, plan date and number in the group. The BOM line comes last.
* A lot covers its needs from its plan date on, also if it arrives later. If a refill, a reorder lot or a late order takes a need from a receipt that comes sooner, give the need the receipt that comes sooner. This changes only pegs.
* If an earlier and a later need both wait, the earlier need gets the receipt that comes first. This also holds with capacity off and for orders with a first date.

**Hours by date.** After all nodes are netted, step 2 gives hours to the lots. `capacity/by_date.rs` does this.

1. Reserve the hours of existing orders under section 4.2.
2. A lot is ready when all planned parents of its parts have their dates. Its need is the earliest need that it covers, at the release of its parent.
3. Take the ready lot with the latest need. For equal needs, take the smaller item, site and lot number. Place it by section 4.1 and give its release to its parts.
4. A refill belongs to the needs of its day. A reorder lot has no need, so it takes Day 0 and comes last.
5. At the end, find the expected finish of the late lots.

The latest need comes first, so a lot takes only hours that the lots after it left free. A release of the first lots then moves no later lot.
Step 2 changes only dates. A full center makes a lot late. It never changes a quantity, a source or a peg.
An open part that now comes too late stays with its parent. The parent gets `late_component`.

**Needs that hours moved.** An open order without a history keeps the day to which hours moved it. The need date of its parts is then earlier than in the plan that ordered them.
This is not a real earlier need, so MRP keeps the open orders for these parts. It advises to expedite them and plans no second order.
With capacity on, `net/moved.rs` finds the **plan day** of these parts again in each run. The plan day is the latest start of the parent without the hours of other work.

1. Take the first need of each open work order, firm planned order and transfer awaiting dispatch.
   With a safety stock, the order is needed at the latest when the supplies before it no longer cover the needs and the safety stock. Stock that expires covers nothing after its last usable day.
   An order without a need and a reorder have no plan day.
2. The plan day is the latest release for this need in the empty shop, but not before the start of the order.
   A transfer and an order without rates use the lead time. They have a plan day only if they come before their need.
3. Before the netting of the part, find which open orders serve which needs. The open orders must serve as many units as if each of these needs still had its plan day.
   If the vendor delayed an order, its first date counts. This also holds for the need that gives its order away.
   * Stock that expires in the plan first serves the first needs by their real dates.
   * A need takes units that come by its plan day. A need without a plan day takes units that come by its real date.
     If it still misses units, it takes a later receipt only if the receipt comes before a new lot.
   * A need with a plan day gets at least as many units as with its real date.
   * If all sources of the item are purchases, a need without a plan day can give its units away. This holds only if a new lot can serve it in time.
   * The need with the first real date goes first. So the new lots are for the last needs.
   * The safety stock is a need too. A receipt counts for it if the receipt does not come later than a refill of today.
4. Compare with the real dates. The rule has a use if a need with a plan day or the safety stock gains units. It also has a use if fewer units are missing in total. Otherwise the plan stays as it is without this rule.
   The production time of a made lot depends on its units. If the first comparison of a made item shows no use, compare again with the groups and the missing units of the netting.
   If the rule has a use, take the needs that have a plan day out of the netting, together with their units.
   If one of them or the safety stock still misses units, take the units of all other needs out too. A new lot can then not take their place.
5. After the netting, exchange the units of each need that waits for its order. The need takes units that come sooner:
   * free units, also those of the safety stock and of a new lot
   * units of a later need, if the open order still comes in time for the later need.

   A new lot of a made item counts only if it comes by the real date. The order that becomes free can serve the next need that waits.

The netting has only real dates. The open order gets `reschedule_in` to the real date.
MRP still plans a new lot for a real earlier need, for missing units and if the open order comes after the plan day. The new lot has the source of the real date.
Orders for the safety stock follow the same rule. If a purchased item is on time for a need without this rule, it stays on time for this need. There are two exceptions. A need can wait until its plan day, and another need of the same day or of an earlier day can get the units.

Known limits:

* **Made items and transfers.** If an item has another source than a purchase, no need gives its order away. A new lot can wait for its own parts, and MRP plans these parts later.
  Example: a pump job needs 8 frames on D4. An open job makes 8 frames for D9, and a sale needs 8 frames on D20. The sale keeps the open job, and MRP plans new frames for the pump job.
* **Late parts of the kept order.** An open job counts from its planned receipt date, also if its own parts are late. The need then waits longer than its plan day. A planned lot has the same limit.
  The units that stay for a later need can then belong to a job that ends too late.
  In 300,000 random plants with a made item, 337,417 of its sales were on time without the rule. With the rule, 38 of them were late, and 387 other sales became on time.
* **Jobs over several days.** The plan day uses the rates and the empty shop, but the hours of a real job can cover more days. If nobody follows the message, the job can end after its need.
  In random plants in which only hours moved the jobs, 185,057 sales have a date. Without the rule, 153,695 are on time. With the rule, 583 of these are late in the projection.
* **Lot limits.** A minimum or a multiple can make a new lot larger than the missing units. MRP can then order more units than without the rule.
  This occurred in 747 of 74,822 random plants with a minimum or a multiple.
* **Stock that expires.** It serves the first needs, although a job among them could wait for an open order. MRP then orders more units than for the plan days.
  This occurred in 1,182 of 49,759 random plants with such stock.
* **Several vendors and hours.** A later need can give its purchase away and then get a new lot from another vendor. MRP checks that this lot comes in time, but it does not know the maximum of the source and the hours of new lots at this point.
  If these hours then need the parts earlier, the new lot can be late.
* **A job for two needs.** The first need of a job sets the plan day of all its parts. If hours change the order of two jobs, more parts are necessary early. MRP orders the parts that no open order brings by this day.
  In 40,000 random plants with a made part and one to three jobs, 3,017 plants ordered parts again. In each of them, the hours changed the order of the jobs.
* **Safety stock.** If a need takes the safety stock, the order that fills it again gets no message, also if it comes much later.
* **Delayed purchases.** A delayed order counts from its first date. So a sale can get the delayed order of a job that has more time, and the sale is then late.
* **Refill beside a group.** With a safety stock and `combine_days` above 1, a need that moved can change its group. MRP can then plan a refill that is not necessary on the plan days.
* **Smaller groups.** A need that leaves the netting makes its group smaller, so a new lot for the rest can come sooner. MRP can then plan this lot, although the complete group waits for an open order.
* **Goods in transit.** They count like a work order in process. This is a decision of the owner. MRP keeps them for their need, although nobody can expedite them.
* **Changes by a person.** The snapshot does not say who moved a date. If a person starts a job earlier or moves its sale to a later day, the same rule holds.

**History (simulation only).** After a release, an order has other dates and its goods can come early. A new plan can then form other groups.
The simulation keeps a few values of the plan that made each order and returns them in `PlanningSnapshot.history`. MRP then sees the same plan again.
MRP writes one `LotOrigin` for each planned lot: plan date, plan release, group, number, priority, rank and planned available date.

* An order with a history covers needs from its plan date on. Units that are in stock before this date still count from the plan date.
* Units that no need uses from the plan date on are free. Early goods count at once. An open order that comes earlier than planned counts from its expected date. A refill keeps its units.
* Parts that a job took before its plan release still count as needs on that day.
* The output has the real dates and the real stock. No history row reaches the output.
* If all work is as planned, early or late, no lot that is not released changes. Tests compare each day of many random plants.

A snapshot from the database has no history. It uses the dates of the orders.
Known limit: with capacity off, the lots of a split share one date and equal needs do not sort by their parent. So a release can change other lots, also with a history.
In 300 random plants, this changed 1,587 of 600,539 lots.

**Day for source selection.** Start with the date that triggered the order.

| Lot | Day for source selection |
| :--- | :--- |
| Shortage | The shortage need date |
| Period order quantity (POQ) | The first need date |
| Reorder point (ROP) | `snapshot_date` |
| Safety stock refill | The day of the refill check |

In `sourcing.rs`, `sources_for` limits the lookup to `[snapshot_date, calc_horizon_date]`.
Look up past needs on Day 0 and retained needs beyond the horizon on its last day.
If any active sources are valid that day, keep the original date for scheduling.
In a gap, find the latest earlier day in the interval with a valid source. If there is
none, take the first later day with a valid source. Schedule for that day. The usual
calendars and fence still apply. The order can arrive early or late. Always measure
lateness against the original need date.

**Source for a new order.** Choose a source for the quantity still to cover.
Only the POQ rule in step 4 can require a second choice.
For each source valid on the chosen day, size the lots with its own minimum, maximum and multiple.
For POQ, use the period and the source lists to size each candidate before checking
receipt cutoffs. Schedule each lot for its quantity under section 4.1.
The latest `available_date` among the lots sets the source's available date.

With capacity on, size and place each make lot in the empty shop. The hours of other work never change the source.
A full center therefore makes the item late. It does not send the order to another source.
A make source qualifies as on time only if all lots finish goods processing in the empty shop by the original need or refill day.

For purchases, transfers and make sources with capacity off, check every lot's `required_release_date` before applying the fence.
Each must fall on or after `snapshot_date + planning_time_fence_days`.
For a refill, the latest available date must also fall on or before the original refill day.
Use `choose` to compare sources.

| Candidates to compare | First | Then | Last |
| :--- | :--- | :--- | :--- |
| All sources for an ROP lot | Lowest priority number | Earliest available date | Lowest source ID |
| Only the sources on time, if any | Lowest priority number | Earliest available date | Lowest source ID |
| All sources if none is on time | Earliest available date | Lowest priority number | Lowest source ID |

Use the chosen source and its schedules for all lots, including every split at
`max_order_qty`. Store its ID in `item_source_id`. The source sets the order type,
vendor or origin, intercompany flag and BOM. Keep it even if the fence moves release past expiry.

For make lots with a rated route and capacity on, use the empty shop for reorders and refills.
For other reorders and refills, first schedule forward from Day 0 without the fence. If the
target day is on or before that availability date, use the resulting release date.
Otherwise schedule backward from the target day. A closed release
calendar or a gap at the start can move the unfenced release to a later day.

An ROP lot has no need date. Apply the date and gap rules to `snapshot_date`.
Compare all sources for that day by priority, then available date, then source ID.
Skip the on-time check. The fence still applies to release.

The same refill rules apply on `snapshot_date` and on later days.
For example, a release on Day 0 with availability on D2 misses a Day 0 refill even without a fence.

1. **Phantom expansion.** For each need, apply the same date and gap rules to make sources
   only. Choose the lowest priority number, then the lowest source ID. Ignore timing.
   Expand its BOM at `need_date`. Keep `parent_requirement_id` and `enables_supply`.
   Keep the intermediate requirement without separate supply assignments. Derive its coverage
   and risk from its children and freeze only its leaf requirements when firming.
2. **Pre-Match Hard Allocations:** Deduct `open_qty` from both supply and demand; emit
   `mrp_pegging(pegging_type = 'hard')`. Never substitute a late or inspection-blocked hard
   allocation without explicit release.
3. **Engineering-Hold Gate:** If `requires_engineering_def = true`, after matching valid committed supply and hard allocations, place only remaining unassigned demand on `engineering_hold` (`projected_coverage_date = NULL`, `at_risk = true`) without resolving a generic BOM. Uncertain hard assignments remain uncovered without a duplicate engineering hold.
4. **Iterative Chronological Netting & Late-Supply Reconciliation:**
   Keep free stock, eligible receipts and surplus from earlier planned orders in one ordered queue.
   Keep the source and stable key of each entry. Receipts and planned orders never expire.
   Planned order surplus remains reusable on its attainable date beyond the ordinary calculation cutoff.
   Hard allocations from demand inside the horizon retain work order inputs and transfer dispatches.
   With capacity on, also retain the inputs and dispatches of committed orders under section 4.2.
   Include their planned descendants. For each retained need, first assign
   dependable unreserved receipts beyond the calculation horizon that become available by its need date. Then draw from
   the ordinary queue, including free stock. Eligible receipts include purchase receipts, firm
   planned purchase orders and goods in transit.
   For work orders and transfers awaiting dispatch, verify that the snapshot includes all outstanding inputs.
   Apply the same check to firm planned orders for production or transfer.
   Insert each verified supplying order into `snapshot.retained_orders`, even if it has no outstanding inputs.
   The planner excludes these receipts beyond the calculation horizon if the set lacks the supplying order.
   Work order input lines, firm planned order lines and dispatch requirements at
   the origin site become retained needs. Apply the same rule to those needs at each level.
   With capacity off, also verify distant jobs and transfers for groups when the snapshot already includes all open inputs.
   After the ordinary queue, groups can use remaining eligible receipts beyond the horizon through the running cutoff.
   With capacity on, separate MRP needs can use them through their own attainable dates.
   With capacity off, separate needs skip these remaining receipts. Safety stock uses the refill rule below.
   With capacity on, the reorder position counts distant receipts separately.

   Sort open requirements by need date, priority, rank and `durable_key`, all in ascending order.
   At equal dates and priorities, regular demand precedes pure safety stock refills.
   In the ordinary queue, keep one free stock line per expiring lot in each item, site and pool.
   Use the lot with the earliest last usable day first. Break ties by ascending lot ID.
   Next use the aggregate free stock, then receipts by availability date.
   On the same day, existing receipts precede planned orders. Use `durable_key` to break ties.

   | Requirement or receipt | `durable_key` |
   |---|---|
   | Work order input | `order:<work_order.id>/<operation line_number>/<line_number>` |
   | Work order receipt | `order:<work_order.id>` |
   | Transfer line demand and both receipt legs | `order:<transfer_order.id>/<line_number>` |
   | Firm planned order line | `order:<firm_planned_order.id>/<line_number>` |
   | Firm planned order receipt | `order:<firm_planned_order.id>` |
   | Purchase line receipt | `order:<purchase_order.id>/<line_number>` |
   | Purchase release receipt | `order:<purchase_order.id>/<line_number>/<release_number>` |
   | Planned lot receipt and planned transfer dispatch | `order:planned:<PlannedOrderId>` |
   | Planned component | `order:planned:<PlannedOrderId>` followed by the component path |

   Write UUIDs in lowercase with hyphens. Pad line and release numbers with leading zeros to
   10 digits and `PlannedOrderId` to 20 digits. Use the lot sequence for shortages, reorder
   points and safety stock refills alike. For each nonempty BOM line key along the component
   path, append a null byte, `component:` and the line key.
   The text `planned` sorts after every UUID. Sales and forecasts keep their
   `sale:` and `forecast:` keys. For equal need dates, priorities and ranks, the `order:`
   prefix puts order requirements after forecasts and before sales. This holds through firming and conversion.
   A component of a pure safety stock refill ranks after regular demand while the lot is planned.
   Once the planner firms the lot, the component ranks as regular demand.

   * In `consume`, use a lot line only for a soft peg with `need_date <= last_usable_date`.
     When the need date passes the last usable day, drop the line from the queue.
     Keep its unused balance for reporting.
   * Consume free stock and on-time receipts (`supply.day <= need_date` and `!supply_uncertain`) in stable order until `remaining == 0`.
   * **Separate needs.** FOQ always keeps needs separate. L4L and POQ keep them separate when `combine_days = 0`.
     After hard reservations and the retained input rules, use the ordinary queue first.
     With capacity on, also count eligible receipts beyond the calculation horizon that arrive by the need date.
     This includes supply for a component that a new parent needs after the horizon. Apply this on-time pass to groups too.
     Set the cutoff once from the quantity still open after all on-time supply.
     Take late receipts through that date from the ordinary queue first.
     With capacity on, then take eligible receipts beyond the horizon through the same date.
     Count each unit once. Keep the cutoff fixed as late receipts reduce the shortage.
   * **Combine needs.** For MRP with `l4l` or `poq`, `combine_days` defaults to 1.
     Zero keeps the separate needs and cutoffs below. Read a snapshot without the field as zero.
     Leave FOQ, reorder points, engineering holds and pure safety stock refills unchanged.
     Apply hard reservations and the retained input rules first.
     * Work in netting order within one item, site and pool. For grouping and the first supply pass,
       use the snapshot date as the earliest day for available supply and the window start.
       If the first need is overdue, combine only needs with its original date.
       Stop POQ lookahead at the same boundary. Keep the original dates for scheduling and late reports.
       The first need still open after supply through its day starts a group on day `t`.
       Include following needs before `t + combine_days`. Skip needs already covered.
     * Start with the sources from `sources_for` for the first need. Keep only sources valid for every
       member after the gap rule. Stop before a need that leaves no common source or would require
       more than 10,000 lots on any remaining candidate. Include the floor in this check for POQ.
       Choose among the common sources for the final quantity with the usual ranking. This keeps
       the group fixed even if a larger lot makes a backup source faster.
     * Add the open quantities after supply through `t` only. Set one receipt cutoff for this total
       using the common sources and the first need's schedule. Supply after `t` cannot reduce this total,
       even when it arrives on time for a later member. A window longer than one day can accept a
       receipt later than a single need would.
     * Keep a running cutoff for this item, site and pool. Raise it to each group's cutoff and to
       the latest availability of any new lot for the group. Each member takes free supply in date
       order through the later of its own need date and the running cutoff. Use the ordinary queue
       first, then qualifying receipts beyond the horizon. Only receipt matching and floor checks
       use the running cutoff.
     * Size the remaining shortage once for the group. Apply minimum, multiple and maximum under
       section 4.1. Schedule each split separately. Assign the lots to members in availability order.
       Preserve each need's priority and rank. For POQ the group is the trigger. Start the lookahead
       after its last member. Use the group's own cutoff for the trigger and the usual individual
       cutoffs for later needs. Stop before exceeding the split limit. A fallback to the trigger
       alone keeps the entire group.
     * **Check joined lots.** After shared hours and propagation, check original needs.
       Count each sale, forecast and input of a real or firm order once. Use the date of its last unit.
       From each late or undated need, follow all actual pegs through orders and phantom components.
       Mark the item, site and pool of each new lot on these paths that serves different dates or parents.
       Only mark policies that combine needs. With no marked pool, keep the plan.
       Otherwise plan once more from the same snapshot. In marked pools only, keep different need
       dates and different parents apart. Stop POQ at these boundaries too. Reuse legal surplus.
       Keep existing orders, reservations and lot rules. Place all hours again and propagate again.
       Prefer fewer original needs without a coverage date. Then prefer fewer total calendar days late.
       Count no early days and give each need the same weight. Keep the first plan on a tie
       or if the second exceeds a lot or row limit. Never combine results from the two plans.
   * **Receipt cutoff.** Methods `none` and `rop` have no cutoff for late receipts.
     For MRP, set `attainable_day` once per group, separate need or refill after counting supply through its first day.
     Use the open quantity or the remaining gap below the floor. Exclude later needs.
     Apply `sources_for` and the gap rule for the need date or refill day.
     Size legal lots separately for each valid source under section 4.1.
     * With capacity on, split the entire open quantity for `l4l` and `poq`. Schedule each split alone in the empty shop.
       Exclude later POQ demand. Keep the group and running cutoff rules above.
     * With capacity off, `l4l` and `poq` use the smaller of the open quantity and the source's effective maximum.
       With no maximum, take the open quantity. Size one lot with the source's minimum and multiple.
       One lot of 10 can take longer than two lots of 6.
     * For `foq`, split the fixed quantity and repeat the complete split until the lots cover the open quantity.
     * With capacity on, place fully rated make lots in the empty shop. The cutoff counts no hours of other work.
       Schedule other lots with their own lead times and calendars. Apply the fence and goods processing in both cases.
       Take the latest available date for each source. The earliest of these dates sets the cutoff, regardless of priority.
       Keep it fixed as late receipts reduce the need or refill gap. Hard reservations keep their assignments.
   * While `remaining > 0`:
     * Peek at the earliest remaining dated future supply `s` (`s.day > need_date` and `!supply_uncertain`).
     * Use the running cutoff for group members and `attainable_day` for separate needs.
       A refill accepts ordinary receipts through the later of these two dates.
       With capacity on, apply the same limit to eligible receipts beyond the calculation horizon.
       If the receipt falls on or before that cutoff, match `take = min(remaining, s.qty)` as late coverage,
       decrement both and repeat.
     * If no receipt qualifies, stop taking existing receipts.
   * For `planning_method = 'mrp'`, split the target into legal lots. Phase 1 uses `l4l` for the
     remaining shortage. Phase 2 also supports `foq` and `poq`. For `foq`, repeat the complete
     legal split of the fixed quantity until the actual total covers the shortage. For `poq`,
     use the peak cumulative deficit over the needs and receipts in the window
     $\max_{k \in [t, e)} \max(0, \text{Floor}_k + \sum_{j=t}^k D_j - \text{Open}_t - \sum_{j=t}^k R_j)$.
     The period ends at $e = t + W$. For each candidate, take needs in netting order.
     Call `sources_for` on each following need date. Stop before the first need whose
     list excludes the candidate. Size and schedule each candidate over its window.
     Choose the source for the first need or refill that triggers the window.

     For a POQ shortage, a later sale or forecast also qualifies the split for a buffer if it raises the peak deficit.
     A need that existing receipts cover in full adds no buffer.
     If the window gets shorter, determine eligibility again even if rounding keeps the same lot sizes.
     If only the trigger remains, use only its eligibility. Keep individual cutoffs for later needs.

     Check the window again for the chosen source only. Use the latest available date
     of its splits from the choice. Skip the cutoff check if the lots are available by the later need's date.
     Otherwise, count existing free supply
     through the need date in netting order. For any quantity still open,
     call `attainable_day` as in `consume`. Keep the need if the lot arrives on the
     cutoff day or earlier. Stop before the first need whose cutoff the lot misses.
     Keep the needs that already joined, including earlier needs on the same date.

     Apply the following checks to both shortages and safety stock refills.
     The trigger day is the original need date or refill day.
     The trigger target is the shortage or refill gap after eligible receipts.
     Reuse the trigger's receipt cutoff. If no cutoff exists, calculate it for the trigger target alone.

     1. If a cutoff shortens the window, size and schedule the shorter window on the same source.
        Compare the latest available date with every cutoff in the shorter window, including the trigger's cutoff.
        Check even when rounding leaves the lots unchanged.
        If the date exceeds any cutoff, size and schedule once more on the same source for the trigger alone.
        Keep the floor for a shortage. A refill target already accounts for the floor.
     2. Check the final lots even if the window stays the same.
        Compare their latest available date with the trigger's cutoff and the trigger day.
        Keep the current choice unless the latest available date falls after both dates.
        If it falls after both dates, size and schedule every valid source for the trigger target alone.
        Omit later needs and do not add the floor. Choose again from these lots with the same ranking.
        Stop after this choice.

     Net later needs in the usual order.
     Count each receipt once. POQ refill sizing counts stock usable on the check day.
     It misses the loss of unused stock when a lot expires later in the window. This is a known limit.
   * For example, A takes 15 days and stays valid throughout. B starts on D10 and takes one day.
     Demand is 2 units on D8 and 3 on D12. The five-day POQ window starts on D8.
     B can deliver on D12, so the cutoff for the second need is D12. A arrives on D15.
     Stop before D12. Order 2 from A for D15 and 3 from B for D12, for a total of 5.
   * The known limits below hold for a snapshot without a history.
   * **Known limit with combination off.** A lot for a later need can arrive before the lot for an earlier need.
     A make source can finish a small lot before a larger lot. A faster buy source can become valid between the two needs.
     After conversion, the next run can assign the faster receipt to the earlier need and order again for the later need.
     In the example above, the D8 need takes 2 units from B's D12 receipt.
     Only 1 unit remains for D12. A's D15 receipt misses the D12 cutoff, so the planner orders 2 more units from B for D12.
     With combination on, the running cutoff in the POQ example stays at D15. The second need can take the remaining
     units on D15. Reversing the receipt order alone no longer creates a demand shortage.
     With capacity off, a separate need can still miss a converted receipt beyond the calculation horizon.
     For example, make 2 for D0 at one unit per day with a D1 horizon. The D2 receipt stays outside the ordinary queue.
     With capacity on, the separate need can take that receipt if its own cutoff reaches D2.
     A receipt after that cutoff still cannot cover the need.
   * **Known limit with a shorter make cutoff.** A converted lot available by the first day can
     reduce the open quantity that sets the cutoff. This can happen with any `combine_days`.
     Make one unit per day. Demand is 2 on D1 and a PO supplies 1 on D2. The D2 cutoff admits
     the PO. Make 1 for D1. After conversion only 1 remains open through D1. Its cutoff is D1,
     so the planner orders 1 again. The same happens for two D1 needs of 1 with combination on.
     With several groups, an earlier receipt can also move the start of the next group.
     A running cutoff cannot restore a later date that no group reaches on the new run.
   * **Known limits with safety stock.** Make one unit per day with a floor of 2, a sale of 1
     on D1 and a PO of 1 on D2. Two converted D1 refills leave a gap of 1 after the sale,
     so the new refill cutoff is D1 and the planner orders 1 again.
     * With a floor of 1, D1 sales of 2 and 1 and the same PO, three converted D1 units
       cover both sales. No group remains to extend the refill cutoff to D2.
     * With a two-day window, a floor of 3 and sales of 1 on D2 and D3, conversion brings
       2 units on D2 and 3 on D3. The D2 sale leaves 1 and a new refill of 2 misses the D3 supply.
     * Separate minimums can increase the repeat. With a minimum and floor of 2, demand of 5
       on D2 and no PO, conversion leaves 4 due on D2 and 3 on D3. The planner orders
       2 for demand and 2 for the floor, although only 3 became ineligible.
     * More than one floor check can repeat. With a floor of 2, demand of 5 on D2 and 7
       on D4, the new D2 cutoff misses 3 units on D3. The planner adds 1 for demand
       and 2 at each of the D2 and D4 floor checks.
     * With a three-day window, buy in one day for sales of 1 on D0 and D2, a D2 PO of 1
       and a floor of 1. After conversion both sales take D1 supply before the D0 floor check,
       which orders 1 again even though the group cutoff stays at D1.
   * **Component lot limit.** Combining parent orders can push one component need above
     10,000 lots and stop planning with a lot limit error naming that component.
     Set a maximum on the parent source or use `combine_days = 0` on the parent.
   * **Source dates and vendor calendars.** A preferred source can deliver after the cutoff
     set by a backup when their valid dates and working days differ. After conversion the next run
     can reject the preferred receipt and order again.
   * Schedule each new make lot with its own quantity, including ROP and safety stock lots.
     Lots for one need can have different release and availability dates.
     Assign the new lots through the latest new availability date until they cover the full shortage.
     Keep the earlier cutoff for existing receipts. Return each lot's surplus to the ordered supply
     queue on that lot's availability date.
   * **Phase 2 Safety Stock, Forecast Consumption & ROP (`'common'` pool only):**
     * *Forecast consumption:* Both open and fulfilled units of eligible sales consume forecast.
       Section 4.2 gives the dates for undated lines.
       Keep eligible sales through the consumption window even after early shipment.
       For each sale on date `s`, match forecast buckets within `[s - back, s + fwd]`.
       Search backward from `s` first, then forward. Retain sufficient prior history
       and include sales and buckets through `calc_horizon_date + forecast_consume_back_days` for
       stable matching. Only positive residual common-pool buckets from
       `snapshot_date - forecast_consume_back_days` through `calc_horizon_date` enter planning. Keep
       their original need dates and ordinary late reporting. Matching-only history, zero residuals
       and fulfilled sales create no requirements.
     * **Reorder position.** Check once after hard matches and before soft assignment.
       Add dependable unreserved receipts to free stock. Subtract open demand due through Day 0.
       Exclude uncertain and undated receipts. With capacity off, count receipts only through `calc_horizon_date`.
       With capacity on, include later dependable receipts even if the snapshot omits their inputs for ordinary netting.
       This prevents a second reorder when capacity pushes the first receipt past the horizon.
       At or below the reorder point, split one fixed quantity (`foq`) or the gap to `max_stock_qty` (`min_max`).
       Skip a separate safety stock refill.
       Count every lot line in free opening stock. Each lot is usable on `snapshot_date`.
     * **Safety stock.** Check the free `'common'` balance. Skip separate refills for ROP.
       Check on `snapshot_date` and on each later need date after serving demand for the day.
       Also check the day after a lot's last usable day if the lot still has free units
       and the check falls on or before `calc_horizon_date`. In `refill`, skip any lot
       whose last usable day falls before the day under review.
       With capacity on, count all eligible supply through the check day, including receipts beyond the calculation horizon.
       A lot that waits for hours counts from its day, also if it is firm. A firm or converted refill counts from its refill date (section 4.1). So a late refill plans no second refill.
       Find the attainable date for a new refill of the remaining gap before counting any late receipts.
       Count dependable free receipts and pending refills once through the later of that date and the running cutoff.
       With capacity on, use this same limit for receipts beyond the horizon, even without a shortage group.
       With capacity off, count existing receipts beyond the horizon only through the running cutoff.
       Check these receipts separately even if a pending refill arrives later.
       Include the receipts that count toward the floor in the recovery projection. Keep the group cutoff unchanged.
       Choose a source for any gap that remains after receipts through the cutoff.
       Method `none` is exempt from floor reports.
5. **Explosion:**
   * Use each order's own source. A make lot uses its source's BOM and a transfer lot uses
     its source's origin. Other sources in the graph add no demand for this lot.
   * Before explosion, each split lot serving regular demand inherits the priority and rank of its first actual regular peg. Pure reserve lots rank last at equal date and priority.
   * **`make` planned orders:** Explode child requirements from the final units started at
     **`release_date`** with `EnabledSupply::PlannedOrder(planned_order.id)` (dropping
     `demand_pool_id` to `'common'` when `child.pool_isolated = false`).
   * **`transfer` planned orders:** Emit one origin dispatch requirement (`planned_transfer_order`)
     at `src_site_location_id` on **`release_date`**, preserving `demand_pool_id` and setting
     `EnabledSupply::PlannedOrder(planned_order.id)`.

### 4.4 Actual-Dependency Delay Propagation & Uncertain-Peg Reconciliation (`mrp-core`)
1. **Memoized DFS Over Actual Edges:** For every supply occurrence (`work_order`,
   `transfer_awaiting_dispatch`, `firm_planned_order`, `planned_order`), compute
   `projected_available_date` by traversing its actual enabling `mrp_requirement` rows and their
   `mrp_pegging`s—completely independent of the current sourcing DAG.
   For an existing work order, input lateness is `max(0, projected coverage date - scheduled operation need date)` on the producing site's working calendar. An input available on or before its need date adds no delay. Treat opening stock as available on Day 0 for operation delay and leave its peg undated. Take the later of attainable completion and original scheduled completion shifted by the largest working-day input delay. Apply receiving time once. For all dependent supply, retain the original and any later revised availability floors. Respect the attainable start, remaining duration and fixed receipt floor. Unknown input coverage gives unknown completion. With unknown remaining duration, a demonstrated input delay also makes completion unknown. If the remaining duration is unknown but all inputs are on time or no inputs are required, preserve the dependable scheduled floor.
   For new planned orders, keep the planned dates if all inputs arrive by release.
   If inputs arrive late, calculate availability from the latest input date with the ordinary lead time and goods processing.
   Project the later of that date and the planned available date. Unknown coverage stays unknown.
   Do not book hours again or repeat the planning pass.
   For firm planned orders and transfers awaiting dispatch, use the latest input date in the following formula.
   $$\text{projected\_available} = \max\!\Big(\text{fixed\_receipt\_floor},\; \text{add\_gr\_days}\!\big(\text{add\_run\_days}(\max(\text{attainable\_start},\; \max_{i} \text{input}_i.\text{projected\_coverage}),\; \text{remaining\_run\_days}),\; \text{gr\_days}\big)\Big)$$
   For each planned order, look up its source by `item_source_id` even if the delay crosses a
   changeover. When a component delays a make order, use the lead time for that order's quantity.
   Use each step's calendar and frozen/extracted timing for historic jobs and firm planned orders.
   Even without material inputs, work orders and firm planned work orders must allow the known
   remaining production interval from the attainable start. Purchases, on-hand stock, and
   `transfer_in_transit` anchor directly.
2. **Cycle Detection & Strict `Unknown` Propagation:** Maintain an active `visiting` stack; on a cycle in actual assignments, break it, return `Unknown` (`NULL`), and emit `dependency_cycle`. If *any* unit of a requirement is uncovered (`uncovered_qty > 0`), its `projected_coverage_date` is `NULL` (`Unknown`), never `max(known_dates)`.
3. **Final Reconciliation Pass (Post-Propagation):** Classify every peg into three mutually exclusive buckets:
   * `known_on_time`: `!supply_uncertain` and (on-hand `effective_avail_date IS NULL` OR `effective_avail_date <= need_date`).
   * `known_late`: `!supply_uncertain` and `effective_avail_date > need_date`.
   * `uncertain`: `supply_uncertain = true` (downstream unknown/cycle, hard-allocated inspection stock, or a hard-allocated receipt without any date).
   Enforce:
   * `covered_on_time_qty == sum(known_on_time pegs)`
   * `covered_late_qty == sum(known_late pegs)`
   * `uncovered_qty == required_qty - covered_on_time_qty - covered_late_qty == unassigned_qty + sum(uncertain pegs)`
   * `sum(all pegs for requirement) <= required_qty`, and `sum(all pegs for supply) <= supply.available_qty`.
   * Treat a lot line as immediately available and leave its peg undated.
     Check its pegs against the sum of its free units for that item, site, pool and lot ID.
   * Emit `capacity_delay` after step 2 when a make lot misses its target and arrives later than it would without other load.
     Use the need or refill day as the target. Exclude reorder point lots.
     Compare the same lot, source, calendar, fence and limit without competing bookings.
     Link the lot's supply. Put its availability in `scheduled_date` and its availability alone in `suggested_date`.
     Set `scheduled_qty` to the lot quantity and leave `suggested_qty` null.
     In `reason`, name each work center with too few hours once, in route order.
     Include a center when competing bookings force an operation to restart, even if the center still has some free hours.
   * Emit `late_component` for dependent supply projected late or unknown. A `dependency_cycle` message can replace the duplicate component warning for the same supply.
   * If the pool generates planned orders or has unassigned demand, flag unused uncertain supply for
     `review_displaced_receipt`. Otherwise apply the ordinary excess rules for both safety stock
     policies.
   * For late or uncertain soft pegs on delayed or unknown supply, flag strictly earlier dependable
     alternatives for `review_displaced_receipt`. Apply this rule before firming, after firming and
     after conversion. Equal dates do not displace supply. Never substitute a hard allocation.
     Preserve independently valid `reschedule_in` advice.
     A lot with `capacity_delay` counts as delayed. A receipt that is on time beside it gets `review_displaced_receipt` and no `cancel`.
4. Protect free stock in the common pool.
   * Skip phantoms and method `none`. Both `soft` and `hard` protect `safety_stock_qty`.
     For method `rop`, protect the larger of `safety_stock_qty` and the reorder level,
     even when safety stock is zero. For `min_max`, the level is `max_stock_qty`.
     For `foq`, it is `reorder_point_qty + fixed_order_qty`.
   * For both lot and aggregate stock, count soft-pegged units as free from `snapshot_date`
     until the need date. Add unused lot units to free stock on `snapshot_date`.
     Remove them on the day after the last usable day, before any refill that day.
   * The protected quantity of a fixed batch is the reorder point plus the good units of one batch.
     Use the yield of the active source with the lowest priority number on Day 0. If several share that number, use the largest result.
   * The margin is the day's closing free stock minus the protected quantity.
     Keep earlier receipts to protect that quantity. Count only the surplus that remains
     after later needs and proposed date changes as excess. When the reorder level exceeds
     safety stock, name the reorder level in the reason for the quantity advice.
   * A pure safety stock refill needs no customer peg. Only `hard` reports a safety stock shortage.
     Use `safety_stock_qty` alone to measure the shortfall and determine the recovery date.
     Report a shortage from expiry even if a refill restores the floor that day.
     In that case set both `scheduled_date` and `suggested_date` to that day.
5. Match each existing receipt once for both date and quantity advice.
   * Use the physical receipt date before processing. Take `revised_eta_date` if present,
     otherwise `fixed_receipt_date`. An unknown date gives no match. Do not clamp the date
     or restrict the search to the calculation interval.
   * Find active sources for the same item and site on that date. For a purchase line or
     release, require `buy` and the same vendor. For a transfer awaiting dispatch, require
     `transfer` and the same origin site. For a work order, require `make` and the same BOM.
   * Use the source only if exactly one remains after these checks. Use its minimum and
     multiple for quantity advice and its vendor calendar for purchase date advice.
     Extraction keeps `SupplyOccurrence.vendor_calendar_id` and the planner validates it.
     The calendar for advice comes from the matched source.
     With zero or several matches, apply no minimum or multiple and use the site calendar.
     Source priority and the gap rule do not apply to receipt advice.
     The netting date still controls eligibility, fences and the scheduled date for quantity advice
     on dependable supply.
6. Recommend receipt dates.
   * For `reschedule_in` and `reschedule_out`, include reserved needs in the earliest assigned date
     and report eligible outstanding quantity excluding supply withheld for out-of-horizon
     reservations. Dates suggested by `reschedule_in` cannot precede Day 0. Without a working
     receipt date on or after Day 0, omit the recommendation. For purchases and work orders,
     `reschedule_in` advice asks planners to shorten supply time. Lead time and remaining production
     duration do not limit these requests. For a transfer awaiting dispatch, the route calendars
     must allow dispatch, transit and receiving to finish by the need date. Otherwise the planner
     omits `reschedule_in` advice.
   * A firm planned order gets `reschedule_in` only if MRP keeps it for a need that hours moved (section 4.3).
     MRP plans no other order for this need. All other firm planned orders get no date message.
     The message is advice. MRP does not change the frozen order.
   * In two cases, MRP keeps an open order for such a need and gives no message about the order.
     The goods are in transit, or the change is inside `reschedule_in_dampener_days`.
     Then `late_component` on the job is the only sign.
   * For a purchase line or release, calculate the suggested receipt date as for a planned purchase
     with the same need date and receiving time. Assume zero lead time. Choose a day when both
     the vendor and the receiving site work. If the matched source lacks a vendor calendar, use the site
     calendar alone. Omit the message if the suggested date equals the scheduled date.
   * Omit `reschedule_out` if the move would take free stock below the protected quantity.
     Check each move together with all earlier suggestions. Count only free units from original
     availability through the day before the new availability date. For a receipt beyond the
     calculation horizon, protect the unused units counted toward the floor. Preserve actual assignments
     and netting dates.
7. Recommend receipt quantities.
   * Give `review_displaced_receipt` priority. For each remaining balance with positive excess,
     use its scheduled date for quantity advice. This is the netting date for dependable supply
     and the fixed receipt date for uncertain supply. Skip dates after `calc_horizon_date`,
     even for a partly used receipt. A late peg can still lead to `reschedule_in`.
   * A purchase line, purchase release, work order or transfer awaiting dispatch qualifies for
     `cancel` or `decrease_qty` only if `started` is false and the balance is certain.
     The scheduled date must exist and fall on or before `display_horizon_date`.
     A positive fence requires a date on or after `snapshot_date + planning_time_fence_days`
     in calendar days. A zero fence blocks nothing.
   * If the receipt fails any of these checks, report `excess_within_horizon` with the excess in `scheduled_qty`.
     This includes firm planned orders, transfers in transit and started work orders.
   * For an eligible receipt, set `whole = remaining_qty + withheld_qty` and
     `needed = remaining_qty - excess + withheld_qty`.
     1. If `needed = 0`, recommend `cancel` with `scheduled_qty = remaining_qty` and
        `suggested_qty = 0`. A receipt with withheld units can never qualify for cancellation.
     2. Otherwise set `total = received_qty + needed`. Apply the limits from step 5.
        Raise `total` to at least `min_order_qty`. If the source sets `order_multiple`,
        round the total up to a multiple of that value.
        If the order has more units started than good units, convert `total` with the yield of the order itself first.
        Apply the limits to units started, then convert back to good units.
     3. Set `suggested_qty = total - received_qty`. If `suggested_qty >= whole`,
        issue no message for this balance. Otherwise recommend `decrease_qty` with
        `scheduled_qty = whole`. Both quantities include the withheld units.
   * For an item without whole units, good units round up, so a lot can exceed its need by one millionth. For an order with a yield loss,
     convert the good units still needed to units started and back. If the result reaches the whole order, issue no quantity message.
     Example with whole units: an order has 106 units started and 100 good ones, and 90 are needed. The advice is 90 good units from 96 started ones.
   * Only `cancel` and `decrease_qty` use the whole outstanding receipt. Leave
     `suggested_date` empty. A receipt can have one date message (`reschedule_in` or
     `reschedule_out`) and one `decrease_qty`. Date dampeners do not limit decreases.
     Keep quantity advice in the same place as the excess message it replaces.
8. Report expiring stock.
   * After netting, emit one `expiring_stock` message per lot line with unused quantity above zero
     and `last_usable_date < display_horizon_date`. Include phantom pools.
     Put these messages after the pool's receipt advice and displaced receipt reviews, in ascending lot ID order.
   * Target the lot in the message's item, site and pool. Set `scheduled_date` to the last usable day
     and `scheduled_qty` to the unused quantity. Leave `suggested_date` and `suggested_qty` empty.
     Name the lot, unused quantity and last usable day in the reason.
   * Never target a lot line with `excess_within_horizon`, `cancel` or `decrease_qty`.

### 4.5 Persistence, Serialized Publication & Idempotent Firming (`wamn_mrp`)
* **Batch writes.** The compact result borrows source and component keys from the snapshot.
  Release the snapshot after you write the result.
  Validate the full result before the first output insert.
  In one transaction, build and write up to 10,000 rows per statement.
  Write planned orders, planned order loads, capacity loads, supplies, requirements, pegs and messages in that order.
  Write parent requirements before their children. Release each result vector after its last batch.
  If any batch fails, roll back all output for the run.
* **Output references.** Collect distinct supplies from pegs, enabled supplies and message targets in a stable order.
  Use the run ID in each link between output tables.
  `PersistSummary.supplies` counts the supply rows. `load_run` uses their keys to restore the references in `PlanningResult`.
  If a source row disappears after extraction, the foreign key rejects the write. Roll back the output and fail the run.
  The output guards also protect `mrp_planned_order_load` and `mrp_capacity_load`.
  Reload both tables by run ID. Store whole seconds as `bigint`.
  Keep one row per planned lot, operation and day, including operations at unlimited centers.
  Before writing, require positive seconds and `release_date <= load_date < receipt_date` for every booking.
  Check each operation and work center against the route. The seconds for each operation must total its required seconds after rounding.
  Reject missing operations or incorrect seconds even when the daily totals agree.
  A late lot has no rows. Its receipt date is only an expected finish.
  For daily totals, include only finite centers on days with load.
  `capacity_s` holds the bucket after the limit. `existing_s` counts prior commitments. `load_s` adds new bookings to those commitments.
  With capacity off, write no load rows and emit no `capacity_delay` messages.
  Before the write, reject a hard stock peg without an inventory row and planned demand that disagrees with the order type.
  For both aggregate and lot stock, reject a peg if its item, site or pool differs from the requirement.
  Store a lot line as `supply_type = 'inventory'` with `lot_id` and no `inventory_id`.
  Link its pegs and expiry message to the same supply row. `load_run` rejects a lot target
  if its item, site or pool differs from the message.
  Only work orders, transfers awaiting dispatch, firm planned orders and planned orders can depend on a requirement.
  `EnabledSupply` limits the writer to these types. `load_run` rejects any other type in this link.
* **Serialized Authoritative Runs (Phase 1):** Only one authoritative run executes at a time (`mrp_planning_control`), while `simulation = true` runs execute concurrently. Each authoritative run receives a monotonically increasing `admission_seq` (`next_admission_seq += 1`) at admission.
* **Atomic Publication:** Lock `mrp_planning_control FOR UPDATE`. Publish iff
  `run.admission_seq > control.published_admission_seq` AND
  `run.base_firming_seq = control.last_firming_seq`; update `authoritative_run_id`,
  `published_admission_seq`, new run `status = 'published'`, and prior authoritative run
  `status = 'superseded'` in one transaction; otherwise mark `run.status = 'stale'`.
* **Limits of large runs.** If a planner firms an order after the snapshot and before publication, the authoritative run becomes `stale`.
  MRP does not publish it. If the run takes hours, a new plan can take hours more.
  The row limit applies to each run separately. If two large runs overlap, the service needs memory for both.
* **Table statistics.** Commit the final run status and release the planning lock before updating statistics.
  Run `ANALYZE` after each `published` or `stale` run and each `completed` simulation.
  Include `mrp_planned_order`, `mrp_supply`, `mrp_requirement`, `mrp_pegging` and `mrp_action_message`.
  With capacity on, add `mrp_planned_order_load` and `mrp_capacity_load`.
  Each run adds a new run ID that the old statistics do not cover.
  If `ANALYZE` fails, keep the run status and add one warning to `RunOutcome.warnings`.
  Skip this step if the run fails.
* **Idempotent Firming of Planned Orders (`mrp_planned_order` $\to$ `mrp_firm_planned_order`):**
  1. Acquire `mrp_planning_control FOR UPDATE`.
  2. Look up `mrp_firm_planned_order` by `origin_planned_order_id = planned_order_id` under the lock.
     Return a `firmed` or `converted` claim immediately. This also works for concurrent retries and after the run was superseded or removed.
     For a `cancelled` claim, continue with step 3.
  3. Verify `planned_order.mrp_run_id = control.authoritative_run_id`.
     For a cancelled claim, perform step 4 first. Set the same row back to `firmed` and increment `last_firming_seq`.
     Keep its ID, lines and daily operation rows. Insert no second claim.
     For a new claim, insert `mrp_firm_planned_order` and frozen `mrp_firm_planned_order_line` rows from the run's
     derived `mrp_requirement` rows (phantom leaves only). Increment `last_firming_seq`.
     In the same transaction, copy the order's daily operation rows to `mrp_firm_planned_order_load`. A late lot has no rows to copy.
     These rows survive conversion and do not depend on the original run.
     Copy the planned order's `item_source_id` and route fields. Conversion uses the frozen
     route even after a change of source.
  4. Lock the unit types of the item and of the frozen parts in share mode, in the order of their IDs. Then lock the rows of these items.
     If one of them has whole units and its quantity in the plan is a fraction, firming fails and writes nothing. The planner runs MRP again.
* **Unfirming of Firm Planned Orders**
  1. In one transaction, lock `mrp_planning_control` with `FOR UPDATE`.
     Lock the target firm orders in ascending ID order with `FOR NO KEY UPDATE`.
     This allows a run to save its results while it holds `FOR KEY SHARE` on these orders.
  2. Set each `firmed` order to `cancelled`. Leave cancelled orders unchanged.
     Refuse converted and unknown orders. A refusal does not stop the other orders.
  3. If any order changed, increment `last_firming_seq` once. An authoritative run with an older snapshot ends as `stale`.
  4. Delete no rows. Stored runs still refer to the orders. Keep the frozen lines and hours.
     Clearing a purchase, work or transfer order is a separate action. It also deletes the firm claim that produced it.
* **Guarded Conversion of Firm Planned Orders (`mrp_firm_planned_order` $\to$ Operational PO/WO/TO):**
  1. Lock the `mrp_planning_control` row first, then the target `mrp_firm_planned_order` row.
     Use `SELECT ... FOR UPDATE` for both locks.
  2. If `status = 'converted'`, return the stored order header ID. If `status = 'cancelled'`, reject conversion.
  3. Create the purchase, work or transfer order. For a work order, create the operation lines from the frozen lines.
     The purchase line gets the due date in `requested_at` and the receipt date in `promised_at`. The due date is the last receipt date in time for the first need, but not after the receipt date.
     Set `status = 'converted'` and store the header ID in `converted_purchase_order_id`, `converted_work_order_id`
     or `converted_transfer_order_id` to match the order type. Increment `last_firming_seq`.
     In `wamn_mrp`, `FirmPlannedOrder` exposes these three fields as `Option<Uuid>`. Only the matching field has a value after conversion.
     * Assign unmatched frozen inputs, including phantom leaves, to the first active operation.
       Retain traceability to the frozen firm planned order line and disclose the fallback
       assignment. At adoption, WAMN must enforce work-center site membership.
     * Store the need of one started unit with its allowance in `quantity_per_unit` of the input line, because the frozen quantity is rounded already.
       Leave the field empty for a part below a phantom and for a ratio that needs more than six decimal places. Also leave it empty after a change of the BOM line that no longer gives the frozen quantity.
     * Preserve frozen receiving time where available. If operational processing changes availability at conversion, report the frozen and new availability dates to the planner.

### 4.6 Standard Cost (`cost-core`)

The standard cost is the expected cost of one good base unit of an item at a site.
`cost-core` calculates it from a `PlanningSnapshot` and a `CostInput` without a database.
`wamn-mrp` reads both in one repeatable read transaction and replaces all rows of `item_standard_cost` in the same transaction.
MRP does not read the costs, and a run does not change them.

* **Sources.** Calculate every active source that touches the cost interval. The command uses one day, the cost date.
  The default is today in the planning time zone.
  The standard cost comes from the source with the lowest priority number and then the smallest ID among the sources valid on the first day.
  Do not compare lead times, because they depend on demand.
  Select the BOM revision by the rule of section 4.2 for the cost interval.
* **Values.** Each cost has three values: material, labor and overhead. For a make source, let $Y$ be `yield_pct / 100`,
  $L$ be `standard_lot_qty` and $q$ the component quantity in base units for one started unit with the scrap allowance.
  Use the unit conversion of section 4.1, without its final rounding.
  * Buy: material = `item.unit_cost`, labor = 0 and overhead = 0.
  * Transfer: the three values of the item at the sending site. No freight.
  * Make: hours for one unit $h = \text{setup hours} / L + 1 / \text{run\_rate}$ for each operation.
    * material = $\sum (q \times \text{component material}) / Y$
    * labor = $(\sum (q \times \text{component labor}) + \sum (h \times \text{labor rate})) / Y$
    * overhead = $(\sum (q \times \text{component overhead}) + \sum (h \times \text{overhead rate})) / Y$
  * A phantom adds only its parts, from its make source. Its operations add no hours. Multiply quantities along the path and divide once for each part.
* **Precision.** Use exact decimals. Round half-up to six places only for storage.
* **Problems.** Report all problems in one answer and store nothing. Never use zero for a missing value.
  * `missing_unit_cost` names a purchased item and the assemblies that use it.
  * `missing_rate` names a work center without both rates and one operation that uses it.
  * `missing_standard_lot` names an item and a source with setup time but no `standard_lot_qty`.
  * `missing_run_rate` and `invalid_setup_time` name an operation. Check the stored operations, because the lead time estimate skips routes without a rate.
    Both values must be below 1000000000000. Read them with 15 decimals. A run rate that rounds to zero is missing.
  * `missing_source` names a component or a transferred item without a source at its site.
  * `missing_revision` names a make source without exactly one active revision, and `missing_operation` one without an active operation.
  * `invalid_component` names a BOM line without a positive quantity or with a unit of another family.
  * `invalid_source` names a source with an unusable value, and `cost_out_of_range` one whose cost does not fit.
  * `cycle` names the items that need each other.
* **Rows.** Store one row for each item and site with a source on the cost date. A calculation removes the rows of all other items.
  A change of a price, rate or BOM leaves the stored costs unchanged until the next calculation.
* **Interface.** `wamn-mrp standard-cost [--date]`, `POST /api/cost/standard/run` and `PUT /api/setting/work-center-rate`.
  Import and catalog edits accept the inputs. No import can write `item_standard_cost`.

---

## 5. Phased Delivery Sequence & Mandatory Regression Suite

1. **Phase 1 — Core Material Planning (Correctness Gate):** Pure `mrp-core` crate (`l4l` +
   positive-feasibility lot splitting, calendars, `buy`/`make`/`transfer` with two-leg
   discrimination, existing WOs/TOs, `demand_pool`, `allocation_line` pre-matching,
   source priority, use of free stock in order of earliest expiry,
   `mrp_firm_planned_order` + frozen lines, actual-dependency delay propagation, uncertain-peg
   reconciliation) + `wamn_mrp` extraction/persistence/firming.
2. **Phase 2 (Repetitive Manufacturing)** adds forecast consumption and `soft` or `hard` safety stock on free `'common'` stock.
   Check `rop` before soft assignment with `foq` or `min_max`. Split fixed quantities for `foq` and peak deficits for `poq`.
   Phase 2 also adds advice on receipt dates and quantities and optional daily capacity planning.
3. **Phase 3 (Separate Future Initiatives)** includes DDMRP, allocation by source quota and revision-sensitive inventory.
   The separate scheduler handles finite scheduling of individual resources.

Rows 190 through 227 cover capacity and schedule summaries. Unless a row says otherwise, use one station with a 100% limit.
Open from 06:00 to 22:00 Monday through Friday. Take the snapshot before the shift.
Rows 212 and 213 measure how late sales lines are. Count only production and transfers that MRP assigns directly to the sales requirement.
Goods in transit and a transfer without a row in the schedule count like a purchase.
Component requirements under a phantom inherit the sales reference but do not count.
Evaluate a line only if the schedule covers all its direct production and all its other direct transfers.
For each line or release, the need date ends at midnight on the next calendar day in the schedule's planning time zone.
If midnight occurs twice, use the first one. Goods that are ready exactly at that midnight count as on time.
Production is ready at its last finish. A transfer is ready after goods processing at its destination.
If the last goods are ready later, the line is late. Count the seconds from that midnight to this time.
Count each evaluated line once and use its largest delay across releases.
For orders, compare the last finish with the due time. For transfers, compare the arrival with the due time.
Round each positive delay up to whole 24-hour days before you average the late cases.
Both rows have no transfer. Test 14 of transfers in the scheduling document has the cases with transfers.
`GET /api/scheduling/summary?run=ID` returns HTTP 409 with code `conflict` for a running or failed run.
The message names the status. Without a run ID, the API uses the published schedule or returns HTTP 409 if none exists.

For rows 220 through 224, start on Monday. The display horizon ends on Tuesday and the calculation horizon ends on Wednesday.
The station stays closed through Wednesday. Each unit takes one hour.
In rows 220 through 222 and 224, firm all orders and plan again. Then convert them and plan once more.

Rows 228 through 243 cover the buffer, separate needs, large runs and the demo catalog.
For rows 228 through 236, start on Monday with capacity on and a one-day buffer unless the row says otherwise.
Use one station for 16 hours a day from Monday through Friday at a 100% limit. Each unit takes one hour.
For rows 237 through 239, use the calendar and horizons of row 220.
Late lots book no hours, so firming stores no days for them. After firming, section 4.2 places their work.

For the random conversion test, use the same 1,000 cases with capacity off and with capacity on at buffer settings 0 and 1.
Convert all planned orders and plan again. Count cases in which MRP orders again.
With capacity off, allow one such case in 500. With capacity on, the units ordered again must stay below 0.6 percent of the units of the first plan.
Without a safety stock, they must stay below 0.1 percent.
The rest has two known reasons. The check of the safety stock can plan a refill beside a late order. And a small open rest can come sooner than the complete quantity, so MRP does not wait for the late order.

| Regression Scenario | Required Result |
| :--- | :--- |
| 10 needed Day 2, existing PO 10 Day 4, earliest new PO Day 5 | 10 late, **0 new purchase**, projected coverage Day 4. |
| 10 needed Day 2, existing PO 4 Day 4 + PO 6 Day 30, new buy Day 5 | Use 4 from the Day 4 PO. Buy 6 for full coverage on Day 5. Recommend `cancel` for all 6 on the Day 30 PO. |
| Needs 4 (Day 1) and 6 (Day 2), `min = 10`, earliest arrival Day 5 | One order of 10, two late pegs, zero duplicate explosion (surplus reused). |
| 10 needed Day 2, existing PO 10 Day 30, earliest new PO Day 2 | Plan 10 on Day 2. Recommend `cancel` for all 10 on the Day 30 PO. |
| Shortage 12 with `min = 6, max = 10, mult = 2`; then `min = 0, max = 1, mult = 2` | Splits `6 + 6`; impossible `max = 1, mult = 2` rejected before netting. |
| Day 0 open; 5-day WO requested Day 2; component arrives Day 3 | `required_release = Day -3`, `release = Day 0`, component need `Day 0`, nominal avail `Day 5`, projected completion `Day 8` (restores Day 5 when delay removed). |
| 10 needed: 4 on-hand + 6 pegged to WO that turns uncertain during propagation | `covered_on_time = 4`, `covered_late = 0`, `uncovered = 6`, total pegs = 10 (`6` marked `supply_uncertain = true`), `projected_coverage_date = NULL`. |
| 10 needed: 4 on-hand + 6 unreserved overdue PO (no ETA) vs. 6 hard-locked inspection stock | The overdue PO counts on Day 0 and covers the need (buys nothing, `late_component`); hard-locked inspection blocks substitution (6 uncertain + `blocked_allocation`). |
| Firm 10 assemblies (2 motors each) $\to$ convert to WO $\to$ build 3 & consume 6 motors $\to$ rerun twice | Exactly **7** remaining WO receipts and **14** remaining motor requirements; original 20 absent; conversion retry returns same WO ID. |
| Historical A $\to$ B $\to$ C jobs while current A and B are purchased | Delay reaches both jobs and customers for every node ordering; cycle returns `Unknown` + `dependency_cycle`. |
| Two SOs (4 & 6) share one delayed WO batch of 10; third SO uses unrelated stock | Only the two batch SOs inherit `at_risk = true` and `projected_coverage_date`; zero duplicated component demand. |
| Transfer split. 35 in transit on Day 3 and 40 awaiting dispatch. | The origin shortage delays only the 40 to Day 9. The customer who needs only the 35 stays on time. With a reservation of 50, assign 35 in transit and 15 at risk. Recommend `decrease_qty` from 40 to 15 for the leg awaiting dispatch. |
| Reserve 30 of 100 PO $\to$ receive 40 (and mixed UOM: 1 case of 12 vs. 8 pcs lock) | 30 reserved on hand, 10 free, 60 inbound unreserved (retired inbound lock); mixed UOM moves 8, leaves 4 free. |
| Explicit release lock + generic parent-line lock competing for two releases | Explicit lock wins its release; generic lock uses residual FIFO regardless of load order. |
| ETO job (`requires_engineering_def = true`) with 6 covered by committed job, 4 missing | 6 covered, 4 placed on `engineering_hold` (`Unknown`), no generic BOM explosion. |
| Shuffled input rows + different persistence IDs (ties, split lot, phantom, 2 customers) | Identical normalized business quantities, dates, pegs, and exceptions. |
| Two simultaneous `firm_planned_order` calls on the same `planned_order_id`; concurrent admissions | Both calls return the same `mrp_firm_planned_order` row; ordered `admission_seq` prevents stale supersession. |
| 18. FOQ. Fixed lot 10. Demand 13 on D3 and 7 on D4. | Order two lots of 10 on D3. Use 13 on D3 and the remaining 7 on D4. No third order. |
| 19. POQ. Three-day window starting D1. Demand 8 on D1, 6 on D2 and 4 on D4. Receipt 10 on D3. | Order 14 on D1 to cover the peak cumulative deficit. Use 4 from the D3 receipt on D4. Recommend `decrease_qty` to 4 and `reschedule_out` to D4. |
| 20. Forecast consumption. Forecast 5 on D2, 4 on D4 and 6 on D6. Sale 10 on D5. Look back 3 days and forward 1 day. | Consume 4 from D4, 5 from D2 and 1 from D6. Forecast 5 remains on D6. |
| 21. Historical consumption and pool isolation. Fulfilled common sale 4 on D-1. Common forecast 10 and project demand 3 on D1. Look forward 2 days. | Common forecast 6 remains on D1. The fulfilled sale creates no demand. Project demand stays separate at 3. |
| 22. ROP with FOQ. Free stock 8, open supply 4 and demand 2 due on D0. Reorder point 10 and fixed lot 6. | Inventory position (IP) 10 triggers one lot of 6. The reorder level of 16 protects all 4 open units. Report no excess. With free stock 9, IP 11 triggers no order. Firming the lot and rerunning creates no duplicate. |
| 23. ROP with min/max. Receipt 10 on D3. Demand 3 on D0 and 25 on D1. IP 7, reorder point 10, maximum 25 and safety stock 9. Lead time 4 days. | Order 18 for D4 with no separate safety stock refill. The D0 demand stays late until D3. The D1 demand gets 7 on D3 and 18 on D4. |
| 24. Soft safety stock. Free stock 10, customer demand 8 on D0, safety stock 5 and lead time 2 days. | Cover all 8 on D0 without a shortage. Refill 3 on D2. A pending refill prevents a duplicate. |
| 25. Hard safety stock. Free stock 10, customer demand 8 on D0, safety stock 5 and lead time 2 days. | Cover all 8 on D0 first. Report a separate floor shortfall of 3 on D0 and recovery on D2. Refill 3 once. No extra customer demand. |
| 26. Reschedule in. Demand 10 on D3. Existing PO 10 available D6. Earliest replacement D8. | With a 2-day in-dampener, recommend `reschedule_in` to D3. A 3-day dampener suppresses it. Both runs keep the PO peg for 10 and show 3 days of lateness. |
| 27. Reschedule out. PO 10 arrives D2. Peg 4 to D6 and 6 to D9. Repeat with 1 day of receiving time. | With a 3-day out-dampener, recommend `reschedule_out` once to D6. A 4-day dampener suppresses it. With receiving time, recommend D5 at 2 days and suppress the message at 3 days. |
| 28. Time fence. Demand 1 on D3. Make lead time 2 days, one component per unit and a 3-day fence. | Required release D1. Release and component need D3. Availability D5, 2 days late. A zero fence and a 1-day fence both allow D1 release and D3 availability. With a 3-day fence and D3 closed, release on D4 for D6. |
| 29. Time fence with existing supply. Demand 1 on D3. Make lead time 2 days and a 3-day fence. Existing PO 1 available D4. | Use the PO on D4, 1 day late. No replacement make order or component demand. On regeneration, a firm order released D1 for D2 stays unchanged inside the fence. |
| 30. ROP 5, fixed lot 10, PO 10 on D3 and no demand. `fixed_lot_below_the_reorder_level_is_kept` | Keep all 10. Create no order and issue no message. |
| 31. ROP 5, fixed lot 10, PO 30 on D3 and no demand. Fence 4 days. `fixed_lot_protects_the_reorder_point_plus_one_lot` | Protect 15. Report `excess_within_horizon` for 15. |
| 32. ROP 5, maximum 20, PO 30 on D3 and no demand. Fence 4 days. `min_max_protects_the_stock_maximum` | Protect 20. Report `excess_within_horizon` for 10. |
| 33. Reorder level 15, hard safety stock 6, no opening stock and PO 10 on D3. `hard_shortage_recovers_below_the_reorder_level` | Report a shortage of 6 on D0 and recovery on D3. |
| 34. Reorder level 15, PO 20 on D3 and sale 20 on D20. `later_sale_keeps_its_receipt_early_to_protect_the_reorder_level` | Assign all 20 to the sale. Keep the receipt on D3 to protect the reorder level. No `reschedule_out`. |
| 35. No ROP. Soft safety stock 5 and PO 5 on D2. Repeat with a sale of 5 on D4. `purchase_restoring_the_soft_floor_is_not_excess` and `purchase_holding_the_soft_floor_until_a_sale_stays_on_time` | Keep the existing safety stock rule. The PO restores the reserve in both cases. Report no excess and no `reschedule_out`. |
| 36. Negative `received_qty` or a purchase with `started = true`. `received_quantity_cannot_be_negative` and `purchase_cannot_be_started` | Reject each snapshot. |
| 37. Unassigned PO 10 on D3 within the display horizon. Fence 2 days. `unassigned_purchase_outside_the_fence_gets_one_cancel` | Issue one `cancel` with `scheduled_qty = 10` and `suggested_qty = 0`. |
| 38. PO 10 on D1, soft safety stock 6 and no demand. `decrease_preserves_soft_safety_stock` | Recommend `decrease_qty` to 6. |
| 39. PO 10 on D3 and sale 4 on D20. `decrease_precedes_the_move_to_the_sale_date` | Issue two messages for the PO. Recommend `decrease_qty` to 4, then `reschedule_out` to D20. |
| 40. PO 100 with a hard allocation of 30 and no other need. `decrease_keeps_the_hard_allocation` | Recommend `decrease_qty` to 30. |
| 41. PO with 40 received, 60 remaining and 12 needed. Minimum 50 and multiple 25. `decrease_rounds_the_total_before_deducting_received_units` | Round 52 up to 75. Deduct 40 and recommend `decrease_qty` to 35. |
| 42. Repeat row 41 with minimum 100. `minimum_that_keeps_the_full_balance_suppresses_advice` | Keep all 60. Issue no `cancel`, `decrease_qty` or `excess_within_horizon`. |
| 43. Unassigned PO on D5, then on D10. Fence 10 days. `cancel_starts_on_the_fence_boundary` | Report `excess_within_horizon` on D5 and recommend `cancel` on D10. |
| 44. Display horizon D3. Unassigned PO on D4 within the calculation horizon, then on D3. `after_the_display_horizon_only_excess_is_reported` | Report `excess_within_horizon` on D4 and recommend `cancel` on D3. |
| 45. Five unassigned receipts on D3. `only_the_unstarted_job_and_purchase_release_can_be_cancelled` | Report `excess_within_horizon` for the transfer in transit, firm planned order and started work order. Recommend `cancel` for the unstarted work order and purchase release. |
| 46. Unassigned PO with unknown availability, then availability on D3. `uncertain_purchase_keeps_excess_until_availability_is_known` | While uncertain, report only `excess_within_horizon`. Once the date is known, recommend `cancel`. |
| 47. Check each receipt in the tests in `reorder.rs` and `advice.rs` with the shared helper `plan_with_receipt_checks`. | In these cases, `cancel` stands alone. No receipt gets both `decrease_qty` and `excess_within_horizon`. Every decrease has `0 < suggested_qty < scheduled_qty`. |
| 48. Extract partial receipts and work in progress. `purchase_receipts_count_once_in_base_units`, `partial_transfer_receipts_missing_dates_and_dispatch_horizon` and `either_built_output_or_consumed_input_counts_as_progress` | Count each received unit once across the purchase line and releases. Set `received_qty` to built output for work orders and dispatched units for the leg awaiting dispatch. Built output or consumed input sets `started`. |
| 49. Run and show two POs of 10 and 8 on D2 with a sale of 4 on D6. `run_stores_cancel_and_decrease_qty_and_show_keeps_reschedule_out_first` | Store `cancel` for the 8 and `decrease_qty` from 10 to 4. The `show` command prints `reschedule_out`, `cancel`, then `decrease_qty`. |
| 50. PO with 4 remaining, 6 withheld and no current demand. `row_50_decrease_keeps_withheld_units_without_current_demand` | Recommend only `decrease_qty` from 10 to 6. |
| 51. PO with 14 remaining, 6 withheld and a sale of 4. `row_51_decrease_keeps_withheld_units_and_current_demand` | Recommend `decrease_qty` from 20 to 10. |
| 52. Repeat row 50 with a minimum of 10. `row_52_minimum_keeps_the_whole_purchase_with_withheld_units` | Issue no quantity or excess message. |
| 53. PO with 40 received, 50 remaining, 10 withheld and a sale of 2. Minimum 50 and multiple 25. `row_53_decrease_counts_withheld_units_before_rounding` | Round 52 up to 75. Recommend `decrease_qty` from 60 to 35. |
| 54. Repeat row 50 inside the fence. `row_54_excess_inside_the_fence_excludes_withheld_units` | Report `excess_within_horizon` for 4. |
| 55. Negative `withheld_qty`. `row_55_withheld_quantity_cannot_be_negative` | Reject the snapshot. |
| 56. Allocate 6 of a PO of 10 to a sale beyond the calculation horizon. `future_sale_withholds_inbound_and_blocked_quantities` | Extract `remaining_qty = 4` and `withheld_qty = 6`. |
| 57. Run with the purchase and reservation from row 56 and no other demand. `row_57_run_stores_decrease_for_a_future_sale` | Store one `decrease_qty` from 10 to 6 and no `cancel`. |
| 58. One lot on hold and one closed lot. Reserve 3 of 10 in each. `held_and_closed_lots_keep_only_blocked_reservations` | Exclude both lots from opening stock. Keep only the 3 reserved units per lot in `blocked_inventory`. |
| 59. Lots expire at midnight and noon on D0. `expired_lot_keeps_only_blocked_reservations` | Exclude both lots for all of D0. Keep only their reservations in `blocked_inventory`. |
| 60. Active lots with `-infinity` and `+infinity` expiry and a lot on hold with `+infinity`. `infinite_lot_expirations_preserve_free_and_blocked_stock` | Block reservations on the expired and held lots. Add 10 units from the active lot that never expires to `free_qty`. |
| 61. Lots expire at 03:00 and 12:00 UTC on D10. Take the snapshot on D8 in `America/New_York`. `lot_expiration_uses_the_planning_timezone` | Keep both lots. Their last usable days are D8 and D9. |
| 62. One case of 12 and 3 pieces in a lot that expires on D5. Another lot has 7 pieces and no expiry. `lot_rows_sum_in_base_units_and_undated_stock_stays_in_free_qty` | Store one `expiring` entry for 15 through D4 and `free_qty = 7`. |
| 63. Reserve 4 of 10 in an expiring lot, then reserve the rest. `expiring_lot_keeps_reserved_units_in_hard_inventory` | Keep 4 in `hard_inventory` and 6 in `expiring`. Then keep all 10 in `hard_inventory` and omit the lot from `expiring`. |
| 64. Lot with zero or negative free units. `expiring_stock_requires_positive_free_qty` | Reject the snapshot. |
| 65. Lot with a last usable day before D0. `expiring_stock_must_be_usable_on_the_snapshot_date` | Reject the snapshot. |
| 66. One lot in two pools. `expiring_stock_requires_one_last_usable_date_across_pools` | Accept matching last usable days. Reject different days in either input order. |
| 67. Hard allocation against a free lot line. `a_free_lot_cannot_back_a_hard_allocation` | Reject the allocation source. |
| 68. Sale of 7 on D3. Lots of 2 and 3 plus 10 in aggregate stock. `soft_pegs_use_expiry_then_lot_id_then_aggregate` | Use the earliest expiry first and break ties by lot ID. Take 2, 3 and 2 in three undated soft pegs. |
| 69. Lot of 10 usable through D5. Sale of 10 on D7, then repeat on D5. `sale_after_last_usable_day_needs_a_planned_order` | Plan 10 for D7. On D5 the lot covers all 10. |
| 70. Lot of 10 usable through D5. Sales of 4 on D3 and D7. `only_the_early_sale_uses_the_lot` | Take 4 from the lot on D3 and plan 4 for D7. Report `expiring_stock` for 6 with `scheduled_date` D5. |
| 71. Hard floor 10, lot of 10 usable through D5 and no demand. `expiry_triggers_a_hard_shortage_and_refill_without_demand` | Report a shortage of 10 on D6. Refill and report recovery on D6 with one day of lead time or D8 with eight days. |
| 72. Floor 3, lot of 3 usable through D5 and a fully reserved sale on D6. `refill_excludes_expired_stock_even_when_a_sale_is_fully_reserved` | Refill 3 on D6. |
| 73. Sale uses all 10 lot units on D0. Hard floor 10. POs of 9 on D1 and 1 on D10. `fully_consumed_lot_does_not_reopen_the_refill_cutoff` | Skip the extra D1 check. Plan no order and report recovery on D10. |
| 74. Hard floor 10, lot of 10 usable through D5, PO 16 on D3 and sale of 4 on D7. `expiry_protects_the_receipt_even_after_the_lot_leaves_the_queue` | Recommend `decrease_qty` to 14. Then report `expiring_stock` for the lot with last usable day D5. |
| 75. ROP 5, maximum 10 and 6 lot units usable through D0. `reorder_counts_lot_stock_on_the_snapshot_date` | Count all 6 on D0. Create no order. |
| 76. Display horizon D6. Lots of 2 and 3 usable through D5 and D6. `expiry_on_the_display_horizon_is_reported_but_one_day_later_is_silent` | Report `expiring_stock` only for the 2 units usable through D5. |
| 77. Phantom with 7 unused lot units, a sale and a PO. `phantom_reports_unused_lot_without_shortage_or_receipt_advice` | Report only `expiring_stock` for 7 on D5. |
| 78. Stock 3 and sale of 7 on D3. Omit `expiring` from the snapshot. `missing_expiring_field_plans_like_an_empty_map` | Get the same plan as with an empty map. Use 3 from stock, buy 4 for D3 and issue no messages. |
| 79. Read and write a version 2 snapshot with two expiring lots. `snapshot_file_preserves_expiring_stock` | Preserve the full JSON document, including both lot IDs, dates and quantities. |
| 80. Run with 10 in LOT-A through D5, 4 in aggregate stock and sales of 4 on D3 and D7. `run_and_show_link_the_lot_peg_and_expiring_stock` | Link the D3 soft peg and `expiring_stock` for 6 to one supply row. Show `inventory LOT-A` for D3 and `inventory` for D7. |
| 81. Set `lot_id` on a planned supply. `lot_id_rejected_on_planned_supply` | Reject the row under `mrp_supply_source_check`. |
| 82. Set both `lot_id` and `inventory_id` on inventory supply. `lot_id_rejected_with_inventory_id` | Reject the row under `mrp_supply_source_check`. |
| 83. Write a hard peg on a free lot line. `lot_inventory_rejects_a_hard_peg` | Reject the result and write no output. |
| 84. Write a lot peg for a requirement in another pool. `lot_inventory_must_match_the_requirement_node` | Reject the result and write no output. |
| 85. Change the pool of a stored expiry message. `load_run_rejects_a_lot_message_from_another_pool` | Reject the result when `load_run` reads the message. |
| 86. A ends on D9 and B starts on D11. `gap_uses_the_last_earlier_source` | Use A for D10 demand in either input order. |
| 87. A ends and B starts on D10. Both are on time with equal priority and availability. `overlap_uses_the_lower_source_id_on_the_only_shared_day` | Use the lower source ID for D10 demand in either input order. |
| 88. A starts on D1 and B on D2. `gap_at_the_start_uses_the_first_later_source` | Use A for D0 demand. |
| 89. A make source starts on D10 without a revision. `successor_make_without_a_revision_names_its_first_day_and_source` | Report a missing route on D10 with the make source ID. |
| 90. A transfer replaces a purchase on D10. `successor_transfer_requires_a_policy_at_its_origin` | Report the missing policy at the origin. |
| 91. A receives from B through D9 and B receives from A from D10. `opposite_transfers_on_disjoint_days_still_form_a_cycle` | Reject the cycle. |
| 92. A phantom's make source ends on D9 and a buy source starts on D10. `phantom_can_use_a_make_route_that_ends_before_a_buy_route` | Accept the D10 phantom need without a missing-route error. |
| 93. A sale falls two days before D0. `past_due_sale_uses_the_source_effective_on_snapshot_day` | Use the D0 source and keep the original need date. |
| 94. A retained job needs an input on D3 with a D1 cutoff. `retained_input_uses_the_source_expiring_on_the_horizon` | Use the source valid through D1 and supply the input on D3. |
| 95. A D8 need uses a source that ends on D9. `fenced_release_keeps_the_source_valid_on_the_need_date` | Release on D11 with the D8 source. |
| 96. Need 2 on D8 and 9 on D12. B replaces A on D10. `shortages_use_the_lead_and_lot_limits_of_each_vendor` | Release 2 from A on D7 and two lots of 6 from B on D8. Reversing the sources leaves the plan unchanged. |
| 97. A new purchase for D12 takes 15 days. `late_receipt_beats_the_purchase_attainable_with_the_new_lead` | Use the D14 receipt and place no new order. |
| 98. Transfer 3 for D8 and make 5 for D12. `transfer_then_make_creates_separate_dispatch_and_component_needs` | Require 3 at the origin on D7 and 10 components at the plant on D8. |
| 99. Five-day POQ. Demand is 2 on D12 and 3 on D15. The source changes on D14 and the multiple rises from 4 to 10. `poq_uses_each_sources_multiple_and_reuses_surplus` | Release 4 on D10 for D12. Use the 2 surplus units on D15 and order 10 from the second source for the remaining unit. |
| 100. Five-day POQ. Demand is 2 on D8 and 3 on D12. The lead drops from 15 days to one on D10. `poq_lot_ends_at_a_changeover_to_a_shorter_lead` | Order 2 from the first source for D15 and 3 from the second for D12. |
| 101. Compare ROP and a refill after D12 demand. `reorder_uses_snapshot_day_and_safety_stock_uses_refill_day` | ROP uses the D0 source for D13 availability. The refill uses the D12 source for D12 availability. |
| 102. Components for two orders arrive on D15. `late_component_delays_work_by_the_selected_production_lead` | Project availability on D16 and D19 using the respective leads of one and four days. |
| 103. A phantom changes BOM on D10. `phantom_explodes_the_bom_on_each_need_date` | Order 2 gears for D9 and 3 bolts for D10. |
| 104. Vendor B supplies 12 on D8 or D10 but becomes valid on D10. `purchase_advice_matches_the_vendor_on_the_receipt_day` | On D8 use site days and suggest 3 for D13. On D10 use B's limits and calendar and suggest 8 for D11. |
| 105. A purchase arrives on D9 with one day of processing. `receipt_limits_and_calendar_follow_physical_arrival_before_processing` | Use the D9 minimum and calendar for both fixed and revised arrivals. Suggest 7 and D11. Use D10 for the quantity message. |
| 106. Two buy sources overlap at a node with method `none`. `unplanned_node_uses_only_the_matching_vendor_for_purchase_limits` | Suggest 7 when only one vendor matches. Suggest 3 when both match. |
| 107. A reserved D12 purchase falls beyond the D9 horizon. `reserved_purchase_after_the_horizon_uses_its_own_vendor_calendar` | Use the D12 source's calendar and suggest D4. |
| 108. A firm make source expired before D0. `expired_make_source_keeps_the_firm_dates_and_frozen_component` | Keep the source ID through serialization. Cover the sale on D6 and require the frozen 5 components on D4. |
| 109. Validate a firm receipt's stored ID. `stored_receipt_source_must_exist_at_the_same_item_and_site` | Accept an inactive expired source. Reject a missing source or a different item or site. |
| 110. Extract two dated vendors and publish, firm and convert both purchases. `dated_purchases_keep_each_source_through_firming_and_conversion` | Store each source ID on the planned and firm orders. Keep each vendor on conversion and extraction. |
| 111. The display ends on D7. A three-day lead reaches a six-day source on D10. `longer_source_starting_at_the_first_horizon_extends_it` | Extend the cutoff to D13 and release on D7 for D13 demand. |
| 112. A 10-day purchase route ends on D7. Production takes one day plus 10 days for a component. `purchase_lead_does_not_follow_a_later_make_sources_components` | Extend D7 to D18. Apply the component lead only to the make source. |
| 113. A firm purchase of 10 keeps an inactive 300-day source. `inactive_source_stays_with_its_firm_order_only` | Extend D180 to D182 with the current source. Buy only the remaining 2 from it. |
| 114. A transfer lacks a delivery date. `inactive_firm_transfer_source_never_supplies_a_fallback_duration` | Leave the duration unknown with only an inactive source. Use three days once an active source supplies that lead. |
| 115. A firm make source expired before D0. `expired_firm_make_needs_no_current_shift_calendar` | Load no live BOM for it. Keep D4 release, D8 receipt, D9 availability and the frozen input of 5 on D4. |
| 116. Five-day POQ. Demand is 2 on D8 and 3 on D12. The lead rises from one day to 15 on D10. `row_116_poq_lot_ends_at_a_changeover_to_a_longer_lead` | Order 2 from the first source for D8. Release 3 from the second on D0 for D15. Peg all D12 demand to the second lot. |
| 117. Five-day POQ. Demand is 2 on D2 and 3 on D4. The source changes on D10. `row_117_poq_keeps_one_lot_when_the_source_changes_after_the_period` | Order one lot of 5 from the first source for D2. |
| 118. Five-day POQ. Demand is 2 on D8, 1 on D9 and 3 on D12. B replaces A on D10. Both leads are one day. `row_118_poq_combines_needs_until_the_source_changes` | Order one lot of 3 from A for D8 to cover D8 and D9, and one lot of 3 from B for D12. |
| 119. A has priority 1 and takes 10 days. B has priority 2 and takes 2 days. `preferred_purchase_for_day_fifteen_and_backup_for_day_five` | Use A for D15 and B for D5. Reversing the sources leaves the plan unchanged. |
| 120. Demand on D1. A takes 10 days and B takes 5. `earliest_availability_wins_when_both_are_late` | Both are late. Use B for D5 availability despite its lower preference. |
| 121. Both sources have priority 1 and are on time for D10. `equal_priority_prefers_earlier_availability_then_lower_id` | Choose D7 availability over D10. With equal dates, choose the lower source ID. |
| 122. A seven-day fence applies to D10 demand. A needs release on D3 and B on D8. `release_before_the_fence_loses_to_an_on_time_backup` | Release from B on D8 even though A has priority 1. |
| 123. Making a pump takes one day per unit. Stock covers 4 of 7 on D5. Another 7 are due on D6. `production_lead_uses_the_uncovered_quantity_and_the_selected_bom` | Make 3 for D5 and require 6 gears. The gears arrive on D8 and delay completion to D11. Buy the 7 for D6. |
| 124. Demand 10 with a maximum of 4 per order. `all_three_splits_use_one_source_even_when_only_the_smallest_fits` | Make all three lots of 4, 4 and 2 for D4. For D3, buy all three even though the smallest could be made on time. |
| 125. A ends on D9 and B starts on D12. Repeat with the first source starting on D5. `gap_schedules_for_the_last_earlier_day` and `initial_gap_schedules_for_the_first_later_day` | For D10 demand, order from A for D9. In the initial gap, supply D2 demand on D5 and mark the peg late. |
| 126. Only an inactive source touches the calculation interval. `required_route_needs_an_active_source_touching_the_interval` | Report a missing route. Accept the source when active on the last day alone. |
| 127. Seven-day POQ from D8. A has priority 1 through D12. B has priority 2 throughout. `period_keeps_later_needs_while_the_chosen_source_is_valid` | Combine D8 and D11 in a lot of 5 from A. Stop before D13 and use B for that need. If only B is on time for D8, keep D11 in B's lot. |
| 128. A receipt on D20 can cover 3 due on D10. `fastest_source_sets_the_cutoff_for_a_late_receipt` | Order 3 from B if it can deliver on D10. With only A available on D25, use the D20 receipt. |
| 129. Compare a D0 reorder with a refill after D12 demand. `reorder_selects_on_snapshot_day` and `refill_selects_on_the_day_stock_falls_below_the_floor` | Reorder 5 from the preferred source that ends on D0. Refill 4 from the preferred source that starts on D12. |
| 130. Two make sources supply a phantom. `phantom_explodes_the_preferred_make_bom_then_breaks_ties_by_id` | Use the priority 1 BOM for 3 bolts. With equal priorities, use the lower source ID for 2 gears. |
| 131. Insert a source, try priority 0 and extract priority 7. `source_priority_defaults_to_one_and_rejects_zero` and `extraction_reads_source_priority` | Default to 1, reject 0 in the database and read 7 into the snapshot. |
| 132. Two vendors can supply the same item on both dates. `each_purchase_keeps_its_selected_vendor` | Publish the backup source ID for D5 and the preferred ID for D15. Keep each ID on firming and each vendor on conversion. |
| 133. Plan, firm, convert and plan again for three families. `plan_firm_convert_and_replan_three_families` | Pass checks a through f and extract six make sources with lead time estimates. |
| 134. ROP with a seven-day fence. A has priority 1 and takes 10 days. B has priority 2 and takes 2 days. `row_134_fenced_reorder_uses_the_preferred_source` | Release one lot from A on D7 for D17 availability. |
| 135. Repeat row 134 with both priorities set to 1. Then set both lead times to 2 days. `row_135_fenced_reorder_breaks_ties_by_availability_then_id` | Choose B for D9 availability. With equal dates, choose the lower source ID even with the sources in reverse order. |
| 136. Safety stock is below the floor on D0. Use the sources and fence from row 134. `row_136_immediate_refill_uses_the_fastest_source_when_both_are_late` | Neither source is on time. Release one refill from B on D7 for D9 availability. |
| 137. Five-day POQ. Demand is 2 on D8 and 3 on D12. A takes 15 days and stays valid. B takes one day from D10. `row_137_poq_stops_when_a_faster_source_can_cover_the_later_need` | Stop before D12. Order 2 from A for D15 and 3 from B for D12. Order 5 in total. |
| 138. Add 1 on D9 to row 137. Set the lead for A to 8, 12 and 13 days in turn. `row_138_poq_keeps_later_needs_through_the_cutoff` | Order one lot of 6 from A on time for D8. Keep all 6 if A arrives on the D12 cutoff. If A arrives on D13, keep only the 3 units for D8 and D9 in that lot. |
| 139. Five-day POQ refill. Stock is 1 and the floor is 3. Demand is 5 on D4. A takes 5 days. B starts on D3 and takes one day per unit. `row_139_poq_refill_checks_only_the_quantity_left_after_stock` | Stock leaves 4 units open. B can make 4 by D4. Order only the 2 missing units from A for the D5 refill. |
| 140. Five-day POQ on a daily calendar. One make source takes one day per unit with no fixed lead. The minimum is 6 and the maximum is 10. Demand is 10 on D8 and 2 on D9. `row_140_poq_keeps_both_splits_on_time_for_the_first_need` | Split 12 into two lots of 6. Both are available on D8. Keep both needs in the window. |
| 141. Make 10 units per day with a minimum of 100. Compare two sales of 1 on D1 with one sale of 2. `row_141_two_sales_share_one_late_minimum_lot` and `row_141_one_sale_of_two_units_needs_one_minimum_lot` | Make one lot of 100 for D10 in each case. Peg each sale to that lot. |
| 142. Use the make source from row 141. A firm planned work order supplies 100 on D10. A sale needs 1 on D1. `row_142_firm_order_covers_a_sale_on_the_minimum_lot_cutoff` | Use 1 from the firm order on the D10 cutoff. Plan no new lot. |
| 143. Make 10 units per day with a maximum of 10. Demand is 100 on D1. A PO supplies 100 on D10. `row_143_capped_make_lots_arrive_before_the_late_purchase` | The cutoff is D1. Release ten lots of 10 on D0 for D1. Recommend `cancel` from 100 to 0 on the PO. |
| 144. FOQ 100, minimum 60, maximum 100. Make 10 per day. Demand is 120 on D1. A PO supplies 120 on D10. `row_144_purchase_on_the_fixed_lot_cutoff_covers_the_whole_sale` | Two fixed lots of 100 set the D10 cutoff. Use all 120 from the PO. Plan no new lot. |
| 145. Demand is 10 on D1. The minimum make lot of 100 takes six days. The fence ends on D2. Processing takes one day. A PO supplies 10 on D5, D9 or D10. `row_145_purchase_covers_the_shortage_through_the_fenced_minimum_lot_cutoff` | The cutoff is D9. Use the D5 or D9 PO without a new lot. For the D10 PO, make 100 instead. Required release is D-6. Release on D2 for receipt on D8 and availability on D9. All 10 units have late coverage in each case. |
| 146. Five-day POQ with `combine_days = 0`. A makes one per day with lots of 6 to 10. B buys in one day from D3. Demand is 4 on D1, 6 on D2 and 2 on D3. `row_146_shortened_poq_window_falls_back_when_the_resized_lot_misses_a_cutoff` | Removing D3 gives one lot of 10 that misses the D6 cutoff for D2. Fall back to D1 alone. Make two lots of 6 for D6 and buy 2 for D3. |
| 147. Repeat row 146 with maximum 9 and multiple 3. Demand is 1 on D1, 7 on D2 and 2 or 1 on D3. `row_147_shortened_poq_window_checks_the_first_need_after_merging_splits` and `row_147_shortened_poq_window_checks_the_first_need_with_unchanged_lots` | Check the first cutoff whether the lots merge or stay the same. A lot of 9 misses D6. Make two lots of 6 for D6 and buy the D3 quantity for D3. |
| 148. Floor 3, no stock and no fence. A has priority 1 and takes 25 days. B has priority 2 and takes two days. `row_148_immediate_refill_uses_the_fastest_source_without_a_fence` | Neither source meets the D0 refill day. Order 3 from B for D2. |
| 149. Add a PO for 3 on D25 to row 148. Repeat the run on D0 with the planned refill as a PO. `row_149_immediate_refill_makes_the_later_purchase_redundant_on_both_runs` | Order 3 from B for D2 only on the first run. Recommend `cancel` on the D25 PO in both runs. |
| 150. Add a second two-day source to row 148. Compare priorities 3 and 2. Then give both priority 2 and reverse the sources. `row_150_immediate_refill_breaks_availability_ties_by_priority_then_id` | Choose priority 2 for the refill. With equal priorities, choose the lower source ID. |
| 151. Floor 11, no stock and a PO for 1 on D1. A makes one per day with lots of 6 to 10. B takes eight days. `row_151_refill_cutoff_allows_one_maximum_lot_after_a_partial_receipt` | One lot of 10 from A gives D10. B sets the D8 cutoff. Order 10 from B for D8. With that PO, the next D0 run gives no new order or advice. |
| 152. Use the sources and floor from row 148. Stock is 3. A sale needs 2 on D5. `row_152_later_refill_uses_the_source_that_can_restore_stock_on_the_sale_day` | Refill 2 from B for D5. With that PO, the next D0 run gives no new order or advice. |
| 153. Six-day POQ. Floor 8, no stock and a sale of 2 on D2. Production takes half a day per unit with a minimum of 6. `row_153_poq_purchases_cover_the_floor_and_sale_on_the_next_run` | Replace the planned lots with POs for the same quantities and availability dates. The next D0 run plans no new order. |
| 154. Five-day POQ. Make one unit per day or buy in three days. Demand is 2 on D1 and 4 on D4. `row_154_poq_compares_sources_again_when_the_window_misses_the_first_cutoff` | Buying 6 gives D3, after D1 and its D2 cutoff. Compare both sources for 2 alone. Make 2 for D2. |
| 155. Vary one to three buy sources, lot limits, stock floor, fence, sales and POs. Use L4L, POQ or FOQ. `row_155_planned_purchases_prevent_new_orders_on_the_next_run` | Replace every planned order with a PO for the same quantity and availability date. The next run on the same snapshot date plans no new order. |
| 156. Display ends on D5. A one-day buy source ends on D3. The next starts on D20. A sale needs 1 on D8. `row_156_gap_keeps_the_sale_that_needs_an_early_purchase` | Extend the horizon to D20. Release on D2 from the first source for D3. Issue no warning. |
| 157. Remove the next source from row 156. `row_157_last_source_ending_early_warns_without_extending_the_horizon` | Keep the D6 horizon. Plan no order for D8. Issue one warning with the item, site and D3 end date. |
| 158. Display ends on D10. The make source has `lead_time_days = 1` and makes eight per day. Sales need 40 and 8 on D12. `row_158_dropped_sale_warns_when_estimated_make_release_is_inside_display` | Keep the D11 horizon. Exclude both sales. Warn only for the sale of 40. Name the line, item, site and D7 release. |
| 159. Display ends on D5. One buy source takes one day and ends on D6. Sales need 2 on D6 and 3 on D7. `row_159_one_source_through_the_calculation_end_preserves_the_plan` | Keep the D6 horizon. Release 2 on D5 and peg both units to the D6 sale. Exclude D7. Issue no warning. |
| 160. Use the source and display dates from row 158. Set `forecast_consume_back_days = 0`. Forecast 16 on D12. A work order needs 24 on D13. `row_160_dropped_forecast_and_work_input_warn_on_the_display_boundary` | Leave `snapshot.demands` empty. Neither demand enters planning. Issue one warning for each demand with estimated release on D10. |
| 161. Use row 158 with a D12 sale of 40 and a D10 forecast of 1. Repeat with only a D12 forecast of 40 within the lookback. `row_161_forecast_matching_keeps_the_future_sale_release_warning` and `row_161_unconsumed_future_forecast_warns_inside_the_lookback` | Keep the rows for forecast matching. Create no requirements. Warn once for the D12 sale or forecast with estimated release on D7. |
| 162. Display ends on D5. The fence ends on D10. Both buy sources take one day. The next starts on D20. A sale needs 1 on D15. `row_162_fence_does_not_extend_the_gap_threshold`, `row_162_gap_starting_at_the_lead_time_threshold_extends_the_horizon` and `row_162_gap_starting_one_day_after_the_threshold_keeps_the_fenced_horizon` | A gap from D6 meets the limit. Extend to D20 and keep the sale. For a gap from D7 or D9, keep the D11 horizon and exclude the sale. Issue no warning. |
| 163. A phantom has a make source through D3 and a buy source throughout. Display ends on D10. A sale needs 40 on D12. `row_163_phantom_coverage_ends_with_its_last_make_source` | Warn only about the last make source. Name the item, site and D3 end date. |
| 164. A D5 sale reserves a work order with two D12 inputs. Only the first input in UUID order has a make estimate. `row_164_retained_input_order_is_independent_of_make_estimates` | Keep both inputs after the sale in UUID order. |
| 165. Continuous source coverage. Display ends on D7. The fence ends on D21. The first common transfer day is D378. `row_165_continuous_coverage_only_schedules_the_fenced_transfer` | Calculate the transfer from the fence. Extend to D378 without a warning. |
| 166. A phantom has make sources through D3 and from D20. Their BOMs need 2 and 3 parts respectively. Display ends on D5. A sale needs 1 on D8. `row_166_phantom_gap_extends_to_the_next_make_and_uses_the_earlier_bom` | Extend to D20. Use the earlier BOM and order 2 parts. Issue no warning. |
| 167. Display ends on D10. A phantom forecast uses an incompatible unit on D30. Move the forecast to D17. `row_167_phantom_forecast_outside_the_consumption_window_skips_unit_validation` | Skip the D30 forecast without a warning. Reject the unit on D17 inside the consumption window. |
| 168. An open undated common pool line has 10 units, 4 fulfilled and no releases. Forecast 10 on D0 with a zero-day window. Repeat with the line due on D0. `row_168_undated_open_sale_consumes_forecast_like_a_sale_due_today` | In both cases, consume all 10 forecast units. Create one sales requirement for 6 and no forecast requirement. |
| 169. Add a closed release for 2 on D-1 to the undated line in row 168. `row_169_undated_sale_with_a_closed_release_consumes_only_open_units_today` | Only the 6 open units consume forecast on D0. Plan 6 sales units and 4 forecast units. |
| 170. Close the undated line in row 168 without a release. `row_170_undated_closed_sale_leaves_the_snapshot_forecast_intact` | Keep the full forecast of 10. Create no sales requirement. |
| 171. Sales of 100 on D-3, D-2 and D-1. Make ten per day. Test L4L and seven-day POQ. | Make three lots of 100 on D10, also with combination off. |
| 172. Put all three sales on D-1. Repeat with maximum 120, then add minimum 90 or multiple 50. | Make 120, 120 and 60. Use 60 on D6 first. The minimum gives 120, 90 and 90. The multiple gives three lots of 100. Conversion covers every sale. |
| 173. Make one per day. Two sales of 1 on D0 and one on D1. | With combination off, make three lots. A one-day window gives two lots and a two-day window gives one. After conversion order nothing. |
| 174. Make one per day. Need 1 on D0 and 1 on D1. A PO supplies 1 on D2. | With a two-day window, make 1 on D1. Keep the D2 cutoff after conversion. |
| 175. Two sales of 2 on consecutive days. | L4L orders 2 twice with one day and 4 once with two days. |
| 176. Repeat same-day sales across pools and sites. Replace the source on the second day. | Keep the pools, sites and source periods separate. |
| 177. Two sales of 2 on D0. Make one per day or buy in three days. | Choose the backup purchase for 4 on D3. |
| 178. Maximum 1. Needs of 5,000, 5,000 and 1. | Start another split after 10,000 lots. |
| 179. Two sales of 2 on D0 and a floor of 3. | Order 7 in total with L4L or POQ. |
| 180. Shuffle three same-day sales and two receipts. | Keep the entire result identical. |
| 181. Publish two sales lines for 2 and 3 on the same day. | The database default gives one purchase of 5. Zero gives two purchases. Reject negative values. |
| 182. Change the window from zero to one day for FOQ and both reorder rules. | Keep the entire result identical. |
| 183. Convert lots for random sales, receipts, lot limits, horizons and floors. Use buy and make sources, L4L and POQ, and windows from zero to three days. | Count repeat orders. A shorter cutoff explains at most the newly ineligible quantity with lot rounding. Compare one day with zero. |
| 184. Make one unit per day for two D0 sales of 6. The calculation horizon ends on D11. | Use eligible D12 receipts after the ordinary queue, including the firm and converted job. Allow date advice but no excess or cancellation advice. |
| 185. Two D0 sales of 1, POQ 7, maximum 2, floor 1. Make one unit per day. | Count surplus through the running cutoff and order 3 in total. |
| 186. Each of two pumps needs 6,000 gears. The gear maximum is 1. | Combining the pumps exceeds the split limit. Name the gear in the error. |
| 187. A D0 refill of 2 arrives on D6. Demand of 3 on D1 takes 3 of 5 units on a D3 PO beyond the D2 horizon. | The last 2 units protect the floor. Keep only the D6 refill. |
| 188. A D4 PO has 2 free units and 1 reserved for D6. A job for 2 projects to D4 or D5. The floor is 2. | If the job arrives on D4, move the PO to D6 and keep the job. If it arrives on D5, leave the PO on D4. |
| 189. POQ 7 and floor 3. A D4 PO beyond the horizon has 1 unit left after D0 demand. Another unit is due on D3. | Keep the D3 refill cutoff and order 3 once for D3. |
| 190. Run all fixtures and random cases with capacity off. Read older snapshots without capacity. | Match the entire original result. Produce no load rows or capacity messages. |
| 191. Use many free stations with equal hours every site working day. For Tuesday receipt, try two eight-hour operations. Move half a second from one to the other. | Keep the same dates as with capacity off unless rounding each operation up to a whole second requires another working day. The extra second moves release from Monday to Friday. |
| 192. Two stations at 90%. Existing work uses 20 hours on Friday. A lot takes 20 hours and must arrive on Monday. | The bucket holds 28.8 hours. Book 8.8 hours on Friday and 11.2 on Thursday. Require components on Thursday. |
| 193. Weld for 20 hours then paint for 6. Receive on Monday. Repeat with paint full on Friday. | Weld 10 hours each on Thursday and Friday. Paint 6 on Friday. With paint full, move both operations one working day earlier. |
| 194. Two free stations and a lot of 32 hours. Repeat with two different shifts of 8 hours each. | Use two days for 32 hours. With the shorter shifts, one lot gets at most 8 hours per day. |
| 195. One lot takes 16 hours at a 90% limit. | Use two days. Book at most 14.4 hours each day. |
| 196. Allow 8 hours of Saturday overtime at a closed site. Receive a lot of 20 hours on Monday. | Book 12 hours on Friday and 8 on Saturday. Release on Friday. Without overtime, release on Thursday. |
| 197. Repeat row 196 from Thursday with a fence ending on Saturday. | Skip Saturday because release on Friday violates the fence. Start on Monday. |
| 198. Take the snapshot at 08:00 on a weekday. | Count 14 station hours today. At 90%, allow 12.6 hours. |
| 199. Start Monday. Five lots of 16 hours each must arrive by Wednesday. | Supply on Tuesday, Wednesday, Thursday, Friday and Monday. The first two lots book their days. The other three are late, book nothing and release on Tuesday. Emit three `capacity_delay` messages and no past due release. |
| 200. Start Monday at 90%. Demand needs three units on Thursday (D3). Each lot makes one unit in 20 hours. | Receive on Wednesday, Thursday and the next Monday (calendar days 2, 3 and 7). The third lot is late and books nothing. |
| 201. Generate random items and operations that share work centers. | New load stays within free seconds and uses zero on overbooked days. Keep operation order and use at most one station day per lot per day. For each operation, check every open day between its first and last against the full share for that day. |
| 202. Repeat row 201 with capacity off and on. Convert all lots and plan again. Repeat with half the lots. | Report repeat cases and quantities. After full conversion, allow at most one extra case per 1,000 with capacity on. Explain each extra case. |
| 203. A full make source ranks first. A vendor can deliver on time. | Keep the make source. The lot is late with `capacity_delay`. Without a full center, the plan has the same source. |
| 204. A needs a refill today. B has a sale tomorrow. One day remains free. | Give B the day, because its need is later. The refill is late and gets the next free day. Swap keys and shuffle inputs with the same result. |
| 205. Include an unlimited work center. | Ignore competing load there. Keep processing time, station hours and operation order. |
| 206. Capacity pushes a reorder past the calculation horizon. | Convert and plan again. Count the distant receipt and place no new order. |
| 207. Downtime extends beyond the forward search limit. | Fail the run and name the work center. |
| 208. Combine overnight shifts, a holiday, downtime during overtime, inactive resources and different calendars. Test absent, empty and overlapping groups. | Split at midnight. Apply exceptions by precedence and count only active stations. Use the fallback only for missing links. Reject an empty group on a finite route. Count shared time in each center and warn once. |
| 209. Set a system limit and a work center override. Override the capacity switch for one run. | Use the center limit where present and the system limit elsewhere. Record the effective switch in `mrp_run`. |
| 210. Firm and convert a lot. Test line renumbering, operation order, stored days, quantity and planned dates. Separately complete 8 of 10 units at one unit per hour. | Keep bookings after renumbering or reordering the live BOM alone. Reconstruct if stored days contradict the work order sequence, or if operation seconds, quantity or dates change. For partial progress, keep two hours on the last stored days. |
| 211. Persist and reload a plan with existing and new load. | Match the pure result to the second for each operation and each center by day. |
| 212. On Thursday, plan three items with one job of 16 hours each for sales next Tuesday. Schedule both plans with finite capacity. | With MRP capacity off, release all jobs on Monday. Only the Wednesday finish at 22:00 misses the end of Tuesday. Count one line as one day late. With capacity on, release on Thursday, Friday and Monday. Evaluate the same three lines and count none late. |
| 213. Summarize five orders. One lacks a full schedule. Include two releases on one line, a split line and a purchase. | Two orders each finish one day late after rounding. Of four lines, three use production and one lacks a full schedule. Evaluate two lines. The first release misses the end of its need date by one second. The split line misses its own by 24 hours and one second. Round the delays up to 1 and 2 days. The average is 1.5 days and the maximum is 2 days. |
| 214. Thursday is full. A 20-hour operation is due for receipt on Monday. | Book 4 hours on Tuesday and 16 on Wednesday. Leave Friday free. |
| 215. Two stations have 12 hours free in total on Thursday. A 40-hour operation is due for receipt on Monday. | Book 12 hours on Tuesday, 16 on Wednesday and 12 on Thursday. |
| 216. A 20-hour operation is due for receipt on Tuesday. | Book 4 hours on Friday and 16 on Monday across the closed weekend. |
| 217. Weld for 20 hours then paint for 6. Welding is full on Thursday. Receipt is due Monday. | Weld 4 hours on Tuesday and 16 on Wednesday. Keep 6 hours of painting on Friday. |
| 218. Start Monday with 4 hours free. Tuesday is full. A 20-hour operation is due for receipt on Wednesday. | The lot is late and books nothing. Its expected finish uses 16 hours on Wednesday and 4 on Thursday. Leave Monday's 4 hours free and report a capacity delay. |
| 219. Repeat row 214 for an existing order without stored hours. | Reserve 4 hours on Tuesday and 16 on Wednesday. Keep the existing receipt date. |
| 220. A Tuesday sale needs 16 units. Each unit uses one purchased component. Stock holds 16 components. | Expect 16 on Friday, after the work of Thursday. The lot is late and books nothing. Both later runs keep all component needs. Plan no new orders. |
| 221. Repeat row 220 without component stock. The vendor can deliver on the order date. | Buy 16 components once for Thursday. Keep Friday availability. Neither later run orders components or assemblies again. |
| 222. Replace the sale and components in row 220 with safety stock of 16. | Expect 16 on Friday. Plan no further refill after firming or conversion. |
| 223. Repeat row 220 with an existing work order for 16 units of the same item due a year later. | Retain the work order. Its receipt misses the cutoff. Expect 16 new units on Friday. |
| 224. Repeat rows 220 through 222 with capacity off. | Release on Monday for Tuesday availability. Buy components on Monday only in row 221. Record no hours and plan no repeat orders. |
| 225. For Monday receipt, work 16 hours at another subsidiary and then 16 locally. Compare a full run with a subsidiary simulation. | Both runs book Thursday at the other center and Friday locally. If the other subsidiary fills Thursday, the simulation moves only the first operation to Wednesday. Release on the first booking day. |
| 226. Request a schedule summary by ID for each status, `running` and `failed`. | Return HTTP 409 and code `conflict` for each request. Include the run status in the message. |
| 227. Put planned hours on the receipt date. Also try omitting an operation or reducing its seconds. Keep daily totals consistent. | Reject each result before writing it. |
| 228. A sale needs 20 units next Monday. Compare buffers of zero and one day. | With zero, book 4 hours on Thursday and 16 on Friday. With one, release on Wednesday and book 4 hours that day and 16 on Thursday. Keep Monday receipt in both cases. |
| 229. Repeat row 228 with a one-day buffer and a full Thursday. | Book 4 hours on Tuesday and 16 on Wednesday. Receive on Friday. |
| 230. A sale needs 20 units this Wednesday. | Reduce the buffer to zero. Book 4 hours on Monday and 16 on Tuesday. Receive on Wednesday without a message. |
| 231. A sale needs 20 units this Tuesday. | The lot is late and books nothing. Expect it on Wednesday, after 16 hours on Monday and 4 on Tuesday. Match the plan with zero buffer days. |
| 232. A sale needs 16 units next Monday. The finished item and its subassembly each take 16 hours at different centers. | Make the finished item on Thursday. The subassembly is due on Thursday. Make it on Wednesday without a second buffer. |
| 233. Stock covers a sale of 16 units next Monday. Refill safety stock to 16. | Book 16 hours on Friday for Monday receipt. Match the plan with zero buffer days. |
| 234. Firm the order from row 228 with a one-day buffer and plan again. Convert it and plan once more. | Both runs keep the same hours and Monday receipt. Neither run creates a new order or a reschedule message. |
| 235. Repeat row 228 with capacity off. | Return the same full planning result for both buffer settings. |
| 236. Replace the sale in row 228 with a forecast of 20 units. Use a one-day buffer. | Release on Wednesday. Book 4 hours on Wednesday and 16 on Thursday. Receive on Monday. |
| 237. Repeat rows 220 and 221 with FOQ of 16. Repeat both with L4L and `combine_days = 0`. | Count the Friday receipt beyond the Wednesday horizon. After firming and after conversion, order no more assemblies or components. |
| 238. Repeat row 223 with FOQ of 16. | The receipt a year later misses the cutoff. Expect 16 new units on Friday. |
| 239. Repeat rows 237 and 238 with capacity off. | Make 16 units on Monday for Tuesday receipt. Buy components on Monday only if stock is missing. Ignore the receipt a year later. Record no hours and plan no repeat orders. |
| 240. Set `max_plan_rows` to the sum of planned orders and requirements. Then reduce it by one. Try both capacity settings. | Publish at the exact limit. For one row too many, return HTTP 422, mark the run as `failed` and keep the published plan. |
| 241. Publish with a limit of 15 rows. Then set the maximum transfer quantity to 0.5 for a need of 10 units. | Stop before creating the 20 orders in this split. Return HTTP 422 and keep the published plan. |
| 242. Write the same result in batches of one row and in normal batches of up to 10,000 rows. Reload both runs. | Both runs reproduce the original result and all links between rows. |
| 243. Get the demo catalog without `max_order_factor` and with factors 1, 10, 0 and 1,001. Import again with 10. | Factor 1 matches the default response byte for byte. Factor 10 multiplies every maximum order quantity by ten and changes nothing else. Return HTTP 422 for 0 and 1,001. |
| 253. An L4L item with only a make source needs 2 on D1 and 3 on D5. Set the days for the run to 1 and to 7. | With 1, make 2 for D1 and 3 for D5. With 7, make 5 for D1. A maximum of 2 splits the combined lot into 2, 2 and 1. Store the days on the run and keep the stored policy. |
| 254. Repeat row 253 with POQ and a period of 7 days. | Without the setting, make 5 for D1. With 1, make 2 for D1 and 3 for D5. |
| 255. Repeat row 254 for a purchased item, a transferred item and an item with a make and a purchase source. | Keep the snapshot and all orders. |
| 256. Set the system to 7 days. Then override one run with `item`. | The first run combines 7 days. The second run matches the snapshot and the plan of the item settings. |
| 257. Leave the setting empty. | Keep all stored policies in the snapshot. Match the snapshot file and the plan from before the setting. |
| 258. A work order for 5 units had to end on D-4 and needs two more days. A sale needed 5 units on D-3. Plan on five days in a row. | Each plan pegs the sale to the work order and orders nothing. The projected date is two days after each plan. `late_component` says that the receipt is overdue. |
| 259. Repeat row 258 with a sale of 8 units. | Each plan makes one new lot of 3 units. |
| 260. Repeat row 258 without a sale. | Emit `excess_within_horizon` with the date D-4. Do not recommend `cancel`. |
| 261. A sale needs 5 units on D9. A purchase, a transfer or a firm planned order of 5 units had to arrive on D-1. | Order nothing. The receipt counts today, and `late_component` states that it is overdue. |
| 262. Repeat row 258 with six daily runs on the database. The work order had to end on D2 and never starts. | No run writes a planned order. From D3 on, each run writes the message about the overdue receipt. |
| 263. A purchase for D2 covers a sale on D9. Run on D2 and on D3. | Neither run orders anything. From D3 on, the run writes the message about the overdue receipt. |
| 264. A pump needs a motor. Both take a full day on one station. The pump was due yesterday. | Both lots release today and book no hours. A lot in time for tomorrow still gets the hours of today. |
| 265. A lot misses its need because the station is full. Its required release is still ahead. | It keeps the release of the empty shop and books nothing. Its receipt date is the expected finish. |
| 266. Repeat row 264 while an existing order takes all hours of today. | Both lots release today and book nothing. Their expected receipts come one day later. |
| 267. A work order for 10 units of one day each had to end on D-1. It started on D-3 and nothing is finished. A pump needs one unit on D1. Repeat with one finished unit, no rates and a planned interval of ten days. | The units come ten days after each run. The pump waits for them, and MRP orders no second lot. |
| 268. Three late lots of 8 hours share a station with 8 hours. Firm them, then convert them. A new item is due on D2. | Existing work takes 8 hours on each of three days. The new lot gets the fourth day. |
| 269. The site works from Monday to Friday. A sale is due on Thursday D3. Schedule on seven working days from D3 on, then firm and convert. | The due time of the lot is D3 in each run. `required_completion_at` is D3. |
| 270. An overdue work order covers only safety stock, only a reorder level, or both a sale and safety stock. Then add four units. | Order nothing and report no excess. With four more units, report an excess of 4. |
| 271. Two lots of one group need three days and one day. The small lot fits on D0. Another item takes D1. | The small lot keeps D0. The large lot is late and books nothing. Its expected work follows on the next free days, D2 to D4, and it arrives on D5. |
| 272. An overdue work order lacks an input without any supply. | `late_component` states that the receipt is overdue and that an input prevents a reliable date. It gives no date. |
| 273. Safety stock 5. An overdue work order for 5 units lacks an input without any supply. Repeat with 9 units, with two orders for 3 and 4 units, and with 5 units and a purchase of 5 on D2. | Order nothing. Report an excess of 0, 4, 2 and 5 units. |
| 274. A work order for 10 units had to end on D-1. Nine units are built and its only operation is closed. A sale needs one unit on D0. Then delete the operation. | The unit comes on the day of each run. Without any operation, it comes after the full planned interval. |
| 275. Follow random plants day by day with a history. All work is as planned, early or late. | No lot that is not released changes its date, quantity or source. With `combine_days = 0`, only free early units change a later lot. |
| 276. Two lots need the same station. One need is on D5 and one on D9. | The lot for D9 gets its hours first. The lot for D5 then takes the free hours before its need. |
| 277. A purchase of 10 for a sale on D5 has a promise for D20. A second purchase of 10 comes on D8. Repeat with and without a sale on D8. | Order nothing. With the sale on D8, it takes the second purchase. Without it, the sale on D5 takes the purchase of D8, and the late one gets `cancel`. |
| 278. A sale needs 10 units on D0. A purchase of 10 was due on D-1 and needs two days of processing. A new purchase takes 20 days. The item also needs a refill, a reorder lot or units for a later sale. | The purchase covers the sale on D2. The new lot covers the rest. |
| 279. Safety stock is 10 and stock is 10. Five-day POQ with lots of at most 10 covers a sale of 25 on D10. | Three lots of 10, 10 and 5 arrive on D10. Report no shortage of the safety stock. |
| 280. A lot of 20 units covers sales on D5 and D9 and waits for hours. A purchase of 10 comes on D8. | Emit `capacity_delay` for the lot and `review_displaced_receipt` for the purchase. Emit no `cancel`. |
| 281. A sale is due on D14. The only source starts on D17. Repeat with a one-day buffer. | Work on D16 and receive on D17 in both plans. |
| 282. Stock is 48. Needs are 56 today and 13 on D6. Two orders for D6 with 10 and 7 units come today. | Order the 4 missing units and not 8. |
| 283. An order for D18 has 5 units without a need. It comes on D15, and a sale of 10 needs units on D17. Repeat with D15 as its planned date. | Order 5 units. If D15 is the planned date, order 10, because the release changed nothing. |
| 284. Compare random items with capacity on and no limit of hours with capacity off. Make some orders late. Each group has one lot. | No item has more late units. No item with a safety stock misses more units. |
| 285. Lot 2 of a group is released before lot 1. | Lot 1 keeps its number and does not change. |
| 286. A purchase covers a five-day period, and its lead time grows beyond the period. Release the purchase and plan again. | Count the real units of the period first. Order nothing for them again. |
| 287. An item waits for engineering. Its job took parts early. | Report one `engineering_hold` for the real need and none for the early parts. |
| 288. Capacity off. Needs of 16, 16 and 8 are due on D0. A purchase of 20 comes on D3. A converted purchase of 20 comes on D7, and its first need is D0. | The first need gets the units of D3, as before the conversion. Order nothing. |
| 289. No history. Three pump lots of one sale fill one day each, so their motors are due on D7, D8 and D9. A person orders the motors for D7. | The order serves the need of D7. The two other motor lots keep D8 and D9. |
| 290. The sales of another item take the station for three days, so a refill of today comes on D4. Firm it, plan again, convert it and plan again. | Order no second refill. Each sale keeps its own lot. |
| 291. Follow random plants without a history. All work is as planned. | The units ordered differ by less than 0.2 percent from the plants with a history. |
| 292. A bolt has a lead time of 4 days, one day of processing and 5 early days. A sale is due on D30, a Wednesday. Repeat with needs that leave less time. `row_292_a_purchase_arrives_five_working_days_before_its_need` | The bolt is usable on D23, the Wednesday before. With less time the days shrink, and no need is later than with 0 early days. |
| 293. 4 pumps need 1 motor and 1 kg of grease each, with an allowance of 2 percent. Motors have whole units. `the_need_of_a_whole_part_rounds_up_after_the_allowance` | Order 5 motors and 4.08 kg of grease. |
| 294. An order of 3 pumps needs 0.5 brackets each. Repeat with 6 pumps and a maximum of 3, and with two lines. `each_order_and_each_line_rounds_once` | Need 2 brackets. Then need 2 and 2 for the two orders, and 2 and 2 for the two lines. |
| 295. 4 pumps need 1.02 kits each, and a phantom kit needs 2 bolts. `a_part_below_a_phantom_rounds_once` | The row of the kit has 5. Need 9 bolts and not 10. |
| 296. 100 pumps with whole units and a yield of 95. `a_yield_starts_the_smallest_whole_number` | Start 106 and supply 100. Need 106 motors. |
| 297. FOQ 10 with a yield of 95 and a need of 19. Repeat with FOQ 1. `a_fixed_batch_counts_its_whole_good_units` | Three lots of 10 with 9 good units each. FOQ 1 gives no good unit and is an error. |
| 298. An open job has 106 units started and 100 good ones. Only 90 are needed. `advice_for_an_open_job_gives_whole_good_units` | Recommend `decrease_qty` to 90. |
| 299. Put a fraction into each stored quantity of an item with whole units. `each_stored_fraction_of_a_whole_item_is_an_error` | Refuse the snapshot. The error names the field, the value, the record and the item. |
| 300. A job makes 8 pumps on D4 for a sale on D10. Each pump needs a motor, and motors take one day to buy. Hours moved the job, and a PO brings 8 motors on D9. Repeat on D1, D3, D5 and D6. `a_need_that_hours_moved_keeps_the_open_order` and `the_next_plans_keep_the_order_too` | Plan no new lot. Recommend one `reschedule_in` from D9 to D4, or to the day of the plan. The job gets `late_component` for D10. |
| 301. In row 300, the sale moves to D5. `a_real_earlier_sale_gives_a_new_lot` | Order 8 motors for D4. Recommend `cancel` for the PO. |
| 302. In row 300, the PO has 5 motors. `only_the_missing_units_give_a_new_lot` | Order 3 motors for D4. Recommend `reschedule_in` for the 5 units. |
| 303. In row 300, the PO comes on D10. `an_order_that_is_too_late_without_hours_gives_a_new_lot` | Order 8 motors for D4. Recommend `cancel` for the PO. |
| 304. Add a sale of 8 motors on D20 to row 300. Motors take 6 days to buy. `the_job_keeps_its_order_and_a_later_sale_gets_the_new_lot` | The job keeps the PO with one `reschedule_in`. Order 8 motors for D20. The sale is on time. |
| 305. A pump job for a sale on D10 needs 8 frames on D4. An open job makes 8 frames for D9, and a sale needs 8 frames on D20. `a_made_part_stays_with_a_later_sale` | The sale keeps the open job. Make 8 new frames for D4. |
| 306. A firm planned purchase replaces the PO of row 300. `a_firm_purchase_that_the_rule_keeps_gets_the_message` | Plan no new lot. Recommend one `reschedule_in` for the firm order. |
| 307. A pump job on D14 is for a sale on D20. Its motors come on D14 by an open transfer, or from an open job without rates. This order needs its own part on D12, and the PO for the part comes on D15. `hours_of_a_job_reach_the_parts_of_the_order_below_it` | Plan no new lot on both levels. |
| 308. In row 300, 5 motors come on D4 and 3 on D9. A sale needs 5 motors on D6. `units_that_are_there_stay_with_the_job` | The 5 units stay with the job. Order 5 motors for D6. Recommend `reschedule_in` for the 3 units only. |
| 309. The pumps have a safety stock of 8 and 8 in stock. Sales are on D6 and D40, and the PO comes on D38. Repeat with a reorder point. `a_real_shortage_of_the_safety_stock_does_not_wait_for_a_distant_order` and `a_real_reorder_does_not_wait_for_a_distant_order` | Order 8 motors for D4. |
| 310. The 8 pumps in stock of row 309 expire after D4, and only the sale of D40 is left. `stock_that_expires_does_not_cover_the_safety_stock` | Order 8 motors for D4. |
| 311. The motors of row 300 have a safety stock of 8 and 8 in stock. `a_safety_stock_that_covers_the_job_gives_no_second_order` | The job uses the stock. Plan no new lot, and give no message for the PO. |
| 312. The 8 motors in stock of row 311 expire after D6, and a sale needs 8 motors on D20. `a_job_uses_a_safety_stock_that_expires` | The job uses the stock. Order only 8 new motors. |
| 313. A job for a sale on D30 needs 17 frames on D1. Open jobs make 16 for D3 and 1 for D7. `a_job_keeps_all_its_open_orders` | Plan no new frames. Recommend `reschedule_in` for both jobs. |
| 314. No PO exists in row 300. One vendor needs 8 days and the second one 3. `units_without_an_open_order_keep_the_source_of_their_real_day` | Order 8 motors for D4 from the second vendor. |
| 315. In row 300, 3 motors must come by D3 for a sale, and the smallest lot is 11. Also a PO with 5 motors and a smallest lot of 10. `free_units_of_a_new_lot_serve_the_job` | Order one lot. Its free units serve the job on time. Recommend `cancel` for the PO. |
| 316. The motors have a safety stock of 8 and 8 in stock. A sale needs 8 motors on D20 or on D6. `a_later_sale_takes_the_order_and_the_job_takes_the_stock` | The sale of D20 takes the PO, and the job uses the stock. Order 8 motors for D20. For the sale of D6, order 8 motors for D4. The job uses them. |
| 317. The pumps are below their safety stock on Day 0, or an early sale takes them. `a_new_refill_of_the_pumps_does_not_make_the_job_urgent` | The new pumps cover this shortage. Order motors only for the new pumps. The job keeps its PO with one `reschedule_in`. |
| 318. The motors have a safety stock of 8 and none in stock. POs bring 8 on D1 and 8 on D9, and motors take 4 days to buy. Repeat with D2. `a_purchase_for_the_safety_stock_covers_the_job` | Plan no new lot, and give no message for the POs. |
| 319. Hours moved two jobs by one day. They need 8 motors on D8 and on D9, and POs come on D9 and D10. Repeat if only the second job moved. `two_jobs_that_hours_moved_keep_their_orders` | Plan no new lot. Recommend `reschedule_in` for both POs. |
| 320. In row 300, a second PO brings 8 motors on D4, and a sale needs 8 motors on D5. `a_job_gives_its_units_to_a_sale_and_keeps_a_later_order` | The sale gets the PO of D4, and the job keeps the PO of D9. Plan no new lot. |
| 321. The motors have a safety stock of 8 and 8 in stock. Two jobs need 8 motors on D4 and on D5, and POs come on D7 and D8. `an_order_that_becomes_free_serves_the_next_job` | The first job uses the stock, and the second one uses the PO of D7. Plan no new lot. |
| 322. Plan random plants with and without the rule, and with each moved need on its plan day. `nobody_else_waits_and_no_real_shortage_waits` | Without lot limits and without stock that expires, MRP orders no more units than for the plan days. It cancels no order that the plan of these days uses. |
| 323. The simulation planned the PO of row 300 for D12, and it comes on D9. `a_job_keeps_an_order_that_comes_earlier_than_planned` | As in row 300. |
| 324. In row 300, 8 motors are in stock. Sales need 8 motors on D6 and on D20. `a_job_keeps_its_stock_if_no_need_gains_units` | The job uses the stock. Order 8 motors for D6. Recommend `reschedule_out` for the PO. |
| 325. In row 300, the PO has 5 motors. A firm purchase of 8 on D5 is late for a sale on D3, and motors take 6 days to buy. `a_firm_purchase_for_a_sale_that_did_not_move_has_no_message` | Give no message for the firm purchase. |
| 326. Hours moved a job for 80 pumps from D12 to D2. 40 frames are in stock, and an open job makes 40 for D9. Repeat with 16 pumps. `stock_for_a_part_of_the_job_gives_no_second_order` | Plan no new frames. Recommend `reschedule_in` for the frame job. |
| 327. Two sales need 8 frames each on D0, and an open job makes 16 for D2. Hours moved a pump job from D21 to D20, and its frames come on D21. `needs_of_one_day_leave_the_job_its_order` | Plan no new frames and cancel no job. |
| 328. Two jobs each use 5 X on D0 and make 5 X on D2. A sale needs 10 X on D3. No stock. Buying takes 10 days. Repeat with three jobs and a sale of 15. Then give A 5 X from stock and let B need 5 X on D3 without a sale. | Without stock, buy 5 X to start the chain and the balance for the sale. Report no dependency cycle. With stock, B uses A’s output. Buy nothing. |
| 329. Needs of 2 and 3 on D-2, 4 on D-1 and 1 on D0. Try L4L and seven-day POQ. | Make 5, 4 and 1 separately. |
| 330. Make 11 for D2 and 4 for D6 in one day. Combine seven days. Stock covers 11. Buy parts in five days, then repeat without a source of new parts. | Make 11 for D2. The last 4 arrive on D6 or have no known date. Keep unrelated joins. |
| 331. Two jobs need a common part on the same day. Stock for its inputs covers only the first job. | Separate the parts by parent when this saves late days. |
| 332. Buy in four days for D1 and D2. Combine two days. | Both plans have five late days. Keep the single purchase. |
| 333. Apply the joined lot check to the first plan of row 173. | The two-day window gives two lots in the final plan. Separating D1 reduces the total from eight late days to four. Conversion covers all sales. |
| 334. Unfirm all orders and plan again. `after_all_orders_are_unfirmed_the_first_plan_comes_back` | The first plan returns. |
| 335. Unfirm an order and firm it again. `a_new_firming_uses_the_same_row_lines_and_hours` | Keep the same ID, lines and hours. |
| 336. Unfirm a batch that includes a converted order. `refused_orders_do_not_stop_the_others` | Refuse the converted order and unfirm the firmed orders. |
| 337. Unfirm after extraction. `unfirming_after_the_extraction_makes_the_run_stale` | The authoritative run ends as `stale`. |

Two earlier tests also cover dated sources. `adjacent_dated_routes_are_accepted` accepts a
change from D90 to D91. `fenced_release_after_expiry_keeps_the_need_date_source` keeps the
source when the fence moves release beyond both expiry and the calculation horizon.
`source_valid_on_the_need_date_can_expire_before_fenced_release` releases on D8 after
the source expires on D7.

Validation also accepts a late start, early expiry and full or partial overlap.
`route_can_start_after_day_zero` and `route_can_expire_before_the_calculation_end`
cover the interval ends. `two_effective_routes_are_valid` and
`partial_alternative_can_overlap_either_boundary_or_the_interior` cover shared days.
`competing_make_route_still_requires_a_revision` reports a missing revision even with
another valid route.

`source_priority_defaults_to_one_in_older_snapshots` and `source_priority_must_be_positive`
check the snapshot default and reject zero. `period_choice_times_each_sources_lot_at_the_first_need`
checks the size of each candidate's POQ lot. `fastest_source_sets_the_refill_cutoff`
checks the cutoff with and without an initial gap.

The forecast consumption window is anchored on the sale date `s`. Search `[s - back, s + fwd]` backward first, as rows 20 and 21 show.

---

## 6. `mrp-core` Initial Rust Crate Design & Scaffold

A single pure library crate (`crates/mrp-core`) with zero database or async dependencies (`rust_decimal`, `chrono`, `serde`, `thiserror`).

### 6.1 Module Layout

```text
crates/mrp-core/
├── Cargo.toml
├── tests/                # Integration tests, including dated_sources.rs and source_priority.rs
└── src/
    ├── lib.rs            # Public API: plan(&PlanningSnapshot) -> Result<PlanningResult, PlanError>
    ├── ids.rs            # Strongly-typed opaque external keys & deterministic run-local IDs
    ├── snapshot.rs       # PlanningSnapshot, Policies, Sources, Supplies, Demands, HardAllocations
    ├── result.rs         # PlanningResult, PlannedOrder, Requirement, Pegging, ActionMessage
    ├── error.rs          # Structured PlanError (Cycle, InfeasibleLot, DisjointCalendar, MissingRoute, ...)
    ├── calendar.rs       # Workday bitmask + exceptions, inclusive next_working_day, backward/forward offsets
    ├── history.rs        # Values that the simulation keeps from one plan to the next
    ├── capacity.rs       # Daily station time, existing load and make lot placement
    ├── capacity/by_date.rs # Step 2: hours lot by lot, latest need first
    ├── lot_sizing.rs     # Positive-feasibility validation + 4-branch (min, max, multiple) splitter
    ├── sourcing.rs       # sources_for lists valid sources and choose ranks them
    ├── graph.rs          # Snapshot sourcing DAG builder + Kahn topological sort with cycle path reporting
    ├── net.rs            # Per-(item, site, pool) phantom expansion, hard pre-match, iterative netting & explosion
    ├── propagate.rs      # Memoized DFS over actual enables_supply/pegging edges + final reconciliation pass
    └── fixture.rs        # Synthetic snapshot builder
```

### 6.2 Core Types & Public Entrypoint

Snapshot format version 2 keeps `OpeningStock.expiring` optional. Serde reads a missing field
as an empty map and omits an empty map on write. Each lot needs a positive `free_qty` and
one `last_usable_date` on or after `snapshot_date` across all nodes. For a lot split across
opening rows at one node, sum the quantities in ascending order.

For `SupplyOccurrence`, Serde defaults missing `received_qty` and `withheld_qty` to zero and
`started` to false. The planner rejects negative values for either quantity and rejects
`started = true` on any supply other than a work order.
Serde reads a missing `vendor_id`, `bom_id` or `item_source_id` as `None` and omits it on write.
For purchase lines and releases, copy `purchase_order.vendor_id`. For work orders, copy
`work_order.bom_id`. Transfers already carry `src_site_location_id`. For firm planned orders,
copy `mrp_firm_planned_order.item_source_id`. If set, this ID must identify a source in
`PlanningSnapshot.sources` for the same item and site. These fields need no new database columns.

`ItemSource.priority` is a `u32`. Serde reads a missing priority as 1 and omits the field
when it equals 1. Validation rejects zero with `InvalidSnapshot` and names `priority`.

`sources_for(sources, day, snapshot)` returns the day from section 4.3 and the active
sources valid that day in source ID order. `choose(candidates, timing)` returns the
selected source with its lots, or `None` if no candidate qualifies. For an ROP lot,
`timing` returns `Some(Timing::Reorder(available_date))` without checking release
against the fence. For a shortage or refill, it returns `Some(Timing::OnTime(available_date))`
or `Some(Timing::Late(available_date))`. For a phantom it returns `None`.

The private error `MissingRoute(NodeKey, NaiveDate, Box<[ExtKey]>)` carries the node,
day and source IDs from section 4.2. Use `PlanError::is_missing_route()` to identify it.
`PlanError::node()` returns the item and site. The message includes the day and source IDs.
The planner no longer has a separate error or error check for overlapping sources.

If an internal check fails, the planner returns a `PlanError` through `error::internal_invariant`.
The error keeps the message and the values that failed the check. Call
`PlanError::is_internal_invariant()` to identify it. For example, this check catches pegs
that use more than the available supply.

```rust
use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// Stable external business key (e.g., UUID string or permanent text inventory.id).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ExtKey(pub String);

/// Deterministic run-local IDs generated sequentially by mrp-core (mapped to DB UUIDs on persist).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ReqId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PlannedOrderId(pub u64);

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct NodeKey {
    pub item_id: ExtKey,
    pub site_location_id: ExtKey,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PoolNodeKey {
    pub item_id: ExtKey,
    pub site_location_id: ExtKey,
    pub demand_pool_id: ExtKey,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SupplyType {
    Inventory,
    PurchaseOrderLine,
    PurchaseOrderLineRelease,
    WorkOrder,
    TransferInTransit,
    TransferAwaitingDispatch,
    FirmPlannedOrder,
    PlannedOrder,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpeningStock {
    pub node: PoolNodeKey,
    pub free_qty: Decimal,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub expiring: BTreeMap<ExtKey, ExpiringStock>,
    pub hard_inventory: BTreeMap<ExtKey, Decimal>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpiringStock {
    pub last_usable_date: NaiveDate,
    pub free_qty: Decimal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupplyOccurrence {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub durable_key: String,
    pub supply_type: SupplyType,
    pub id: ExtKey,
    pub node: PoolNodeKey,
    pub remaining_qty: Decimal,
    #[serde(default, skip_serializing_if = "Decimal::is_zero")]
    pub received_qty: Decimal,
    #[serde(default, skip_serializing_if = "Decimal::is_zero")]
    pub withheld_qty: Decimal,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub started: bool,
    pub fixed_receipt_date: Option<NaiveDate>,
    pub revised_eta_date: Option<NaiveDate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wanted_date: Option<NaiveDate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refill_date: Option<NaiveDate>,
    pub available_date: Option<NaiveDate>,
    pub start_date: Option<NaiveDate>,
    pub remaining_run_days: Option<u32>,
    pub gr_processing_days: u32,
    pub firm_planned_order_type: Option<OrderType>,
    pub src_site_location_id: Option<ExtKey>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_source_id: Option<ExtKey>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor_id: Option<ExtKey>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bom_id: Option<ExtKey>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor_calendar_id: Option<ExtKey>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SupplyRef {
    AggregatedInventory(PoolNodeKey),
    LotInventory { node: PoolNodeKey, lot_id: ExtKey },
    HardInventory { inventory_id: ExtKey },
    External { supply_type: SupplyType, id: ExtKey },
    Planned(PlannedOrderId),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "type", content = "id", rename_all = "snake_case")]
pub enum DemandRef {
    SalesOrderLine(ExtKey),
    SalesOrderLineRelease(ExtKey),
    Forecast(ExtKey),
    WorkOrderOperationLine(ExtKey),
    TransferOrderLine(ExtKey),
    FirmPlannedOrderLine(ExtKey),
    PlannedWorkOrder(PlannedOrderId),
    PlannedTransferOrder(PlannedOrderId),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "type", content = "id", rename_all = "snake_case")]
pub enum EnabledSupply {
    WorkOrder(ExtKey),
    TransferAwaitingDispatch(ExtKey),
    FirmPlannedOrder(ExtKey),
    PlannedOrder(PlannedOrderId),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "id", rename_all = "snake_case")]
pub enum ActionTarget {
    ItemSitePool,
    Requirement(ReqId),
    LotInventory(ExtKey),
    PurchaseOrderLine(ExtKey),
    PurchaseOrderLineRelease(ExtKey),
    WorkOrder(ExtKey),
    TransferInTransit(ExtKey),
    TransferAwaitingDispatch(ExtKey),
    FirmPlannedOrder(ExtKey),
    PlannedOrder(PlannedOrderId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionType {
    Shortage,
    LateComponent,
    PastDueRelease,
    EngineeringHold,
    BlockedAllocation,
    DependencyCycle,
    RescheduleIn,
    RescheduleOut,
    ExcessWithinHorizon,
    Cancel,
    DecreaseQty,
    ReviewDisplacedReceipt,
    ExpiringStock,
    CapacityDelay,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanningSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_plan_rows: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity: Option<CapacityInput>,
    pub snapshot_date: NaiveDate,
    pub display_horizon_date: NaiveDate,
    pub calc_horizon_date: NaiveDate,
    pub common_pool_id: ExtKey,
    pub scope_subsidiary_id: Option<ExtKey>,
    pub sites: Vec<SiteDef>,
    pub calendars: Vec<CalendarDef>,
    pub policies: Vec<ItemPlanningPolicy>,
    pub sources: Vec<ItemSource>,
    pub boms: Vec<BomRevisionDef>,
    pub opening_stock: Vec<OpeningStock>,
    pub blocked_inventory: Vec<BlockedInventory>,
    pub supplies: Vec<SupplyOccurrence>,
    pub demands: Vec<DemandOccurrence>,
    pub hard_allocations: Vec<HardAllocation>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub retained_orders: BTreeSet<EnabledSupply>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<PlanHistory>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanningResult {
    pub planned_orders: Vec<PlannedOrder>,
    pub requirements: Vec<Requirement>,
    pub peggings: Vec<Pegging>,
    pub actions: Vec<ActionMessage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub planned_order_loads: Vec<PlannedOrderLoad>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capacity_loads: Vec<CapacityLoad>,
}

/// Pure, deterministic planning entrypoint.
pub fn plan(snapshot: &PlanningSnapshot) -> Result<PlanningResult, PlanError> {
    // 1. Validate calendars, policies, lot feasibility and required routes in the interval.
    // 2. Build snapshot sourcing DAG and compute Kahn topological order (fail with cycle path).
    // 3. Normalize and group supplies, demands and hard allocations by PoolNodeKey.
    //    Use the tie keys in section 4.3.
    // 4. Visit the nodes in graph order across their pools, without the hours of other work.
    //      phantom expansion -> hard pre-match -> iterative netting -> engineering hold -> explosion.
    //    With capacity on, reserve existing hours and then place the lots by date, latest need first.
    // 5. Run propagate::propagate_and_reconcile over actual enables_supply/pegging edges.
    // 6. Return a PlanError if the pegs violate supply or demand totals.
    todo!()
}
```
