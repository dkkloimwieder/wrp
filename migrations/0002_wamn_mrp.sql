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

-- Only a site has location.id = site_location_id. Repeat the site ID in
-- each location key to enforce this rule at both ends of a transfer.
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

    -- Phase 2: Safety stock, ROP & stability
    safety_stock_qty             numeric(18, 6) NOT NULL DEFAULT 0 CHECK (safety_stock_qty >= 0),
    safety_stock_policy          text NOT NULL DEFAULT 'soft' CHECK (safety_stock_policy IN ('soft', 'hard')),
    reorder_point_qty            numeric(18, 6) CHECK (reorder_point_qty IS NULL OR reorder_point_qty >= 0),
    max_stock_qty                numeric(18, 6),
    planning_time_fence_days     integer NOT NULL DEFAULT 0 CHECK (planning_time_fence_days >= 0),
    reschedule_in_dampener_days  integer NOT NULL DEFAULT 0 CHECK (reschedule_in_dampener_days >= 0),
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
    min_order_qty        numeric(18, 6) NOT NULL DEFAULT 0 CHECK (min_order_qty >= 0),
    max_order_qty        numeric(18, 6) CHECK (max_order_qty IS NULL OR (max_order_qty > 0 AND max_order_qty >= min_order_qty)),
    order_multiple       numeric(18, 6) CHECK (order_multiple IS NULL OR order_multiple > 0),
    active               boolean NOT NULL DEFAULT true,

    UNIQUE (id, item_id, site_location_id),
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
    quantity                numeric(18, 6) NOT NULL CHECK (quantity > 0), -- UOM family base unit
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

-- The output guards rely on finished runs never becoming writable again.
CREATE FUNCTION guard_mrp_run_update() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog AS $$
DECLARE
    superseded record;
BEGIN
    IF OLD.status = 'running' AND NEW.simulation = OLD.simulation THEN
        -- Extraction records snapshot metadata while the run is running.
        IF NEW.status = 'running' THEN
            RETURN NEW;
        END IF;
        -- Completion must retain the counters checked at publication.
        IF NEW.status IN ('published', 'completed', 'failed', 'stale')
           AND NEW.admission_seq = OLD.admission_seq
           AND NEW.base_firming_seq = OLD.base_firming_seq THEN
            RETURN NEW;
        END IF;
    ELSIF OLD.status = 'published' THEN
        -- Supersession changes only the status of the original ledger row.
        superseded := OLD;
        superseded.status := 'superseded';
        IF NEW IS NOT DISTINCT FROM superseded THEN
            RETURN NEW;
        END IF;
    END IF;

    RAISE EXCEPTION 'Invalid update to MRP run % (% to %)', OLD.id, OLD.status, NEW.status
        USING ERRCODE = 'MR002', CONSTRAINT = 'mrp_run_transition';
END;
$$;

CREATE TRIGGER mrp_run_update_guard
    BEFORE UPDATE ON mrp_run
    FOR EACH ROW WHEN (OLD.* IS DISTINCT FROM NEW.*)
    EXECUTE FUNCTION guard_mrp_run_update();

-- Check all output keys that include the run ID at the end of each
-- statement, even if the transaction defers other constraints. RESTRICT
-- prevents a writer from deleting a referenced run and reusing its ID.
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
    quantity                 numeric(18, 6) NOT NULL CHECK (quantity > 0),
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
                          'review_displaced_receipt', 'expiring_stock'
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

INSERT INTO mrp_planning_control DEFAULT VALUES;

-- Lock the run through the write so publication cannot race the status check.
-- A change of mrp_run_id must be permitted by both runs. Lock them in ID order.
CREATE FUNCTION guard_mrp_output() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    run_status text;
    runs_to_lock integer := 1;
BEGIN
    IF TG_OP = 'UPDATE' AND OLD.mrp_run_id IS DISTINCT FROM NEW.mrp_run_id THEN
        runs_to_lock := 2;
    END IF;

    FOR run_status IN
        SELECT status FROM mrp_run
        WHERE id IN (OLD.mrp_run_id, NEW.mrp_run_id)
        ORDER BY id FOR SHARE
    LOOP
        IF run_status <> 'running' THEN
            RAISE EXCEPTION 'Cannot % % for a % run', TG_OP, TG_TABLE_NAME, run_status
                USING ERRCODE = 'MR001', CONSTRAINT = 'mrp_output_run_running';
        END IF;
        runs_to_lock := runs_to_lock - 1;
    END LOOP;

    -- A data-modifying CTE may already have deleted a referenced run.
    IF runs_to_lock <> 0 THEN
        RAISE EXCEPTION 'Cannot % % for a missing run', TG_OP, TG_TABLE_NAME
            USING ERRCODE = 'MR001', CONSTRAINT = 'mrp_output_run_running';
    END IF;

    IF TG_OP = 'DELETE' THEN
        RETURN OLD;
    END IF;
    RETURN NEW;
END;
$$;

-- Immediate foreign keys reject a missing run before this statement trigger fires.
CREATE FUNCTION guard_mrp_output_insert() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    run_id uuid;
    run_status text;
BEGIN
    -- Lock each run once in ID order. FOR SHARE blocks a concurrent status
    -- update until commit and sees the new status if the update won the race.
    FOR run_id IN SELECT DISTINCT mrp_run_id FROM inserted ORDER BY mrp_run_id
    LOOP
        SELECT status INTO run_status FROM mrp_run WHERE id = run_id FOR SHARE;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'Cannot % % for a missing run', TG_OP, TG_TABLE_NAME
                USING ERRCODE = 'MR001', CONSTRAINT = 'mrp_output_run_running';
        END IF;
        IF run_status <> 'running' THEN
            RAISE EXCEPTION 'Cannot % % for a % run', TG_OP, TG_TABLE_NAME, run_status
                USING ERRCODE = 'MR001', CONSTRAINT = 'mrp_output_run_running';
        END IF;
    END LOOP;
    RETURN NULL;
END;
$$;

-- Resolve mrp_run in the installation schema before any caller's temporary tables.
DO $$
BEGIN
    EXECUTE format(
        'ALTER FUNCTION %1$I.guard_mrp_output() SET search_path = pg_catalog, %1$I, pg_temp',
        current_schema()
    );
    EXECUTE format(
        'ALTER FUNCTION %1$I.guard_mrp_output_insert() SET search_path = pg_catalog, %1$I, pg_temp',
        current_schema()
    );
END;
$$;

CREATE TRIGGER mrp_planned_order_write_guard
    BEFORE UPDATE OR DELETE ON mrp_planned_order
    FOR EACH ROW EXECUTE FUNCTION guard_mrp_output();
CREATE TRIGGER mrp_planned_order_insert_guard
    AFTER INSERT ON mrp_planned_order REFERENCING NEW TABLE AS inserted
    FOR EACH STATEMENT EXECUTE FUNCTION guard_mrp_output_insert();

CREATE TRIGGER mrp_supply_write_guard
    BEFORE UPDATE OR DELETE ON mrp_supply
    FOR EACH ROW EXECUTE FUNCTION guard_mrp_output();
CREATE TRIGGER mrp_supply_insert_guard
    AFTER INSERT ON mrp_supply REFERENCING NEW TABLE AS inserted
    FOR EACH STATEMENT EXECUTE FUNCTION guard_mrp_output_insert();

CREATE TRIGGER mrp_requirement_write_guard
    BEFORE UPDATE OR DELETE ON mrp_requirement
    FOR EACH ROW EXECUTE FUNCTION guard_mrp_output();
CREATE TRIGGER mrp_requirement_insert_guard
    AFTER INSERT ON mrp_requirement REFERENCING NEW TABLE AS inserted
    FOR EACH STATEMENT EXECUTE FUNCTION guard_mrp_output_insert();

CREATE TRIGGER mrp_pegging_write_guard
    BEFORE UPDATE OR DELETE ON mrp_pegging
    FOR EACH ROW EXECUTE FUNCTION guard_mrp_output();
CREATE TRIGGER mrp_pegging_insert_guard
    AFTER INSERT ON mrp_pegging REFERENCING NEW TABLE AS inserted
    FOR EACH STATEMENT EXECUTE FUNCTION guard_mrp_output_insert();

CREATE TRIGGER mrp_action_message_write_guard
    BEFORE UPDATE OR DELETE ON mrp_action_message
    FOR EACH ROW EXECUTE FUNCTION guard_mrp_output();
CREATE TRIGGER mrp_action_message_insert_guard
    AFTER INSERT ON mrp_action_message REFERENCING NEW TABLE AS inserted
    FOR EACH STATEMENT EXECUTE FUNCTION guard_mrp_output_insert();
