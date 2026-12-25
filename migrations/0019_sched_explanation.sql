-- Explanation of a finite schedule: why work starts when it does, what stands still and
-- which late sales are behind each holder. All times in seconds end with _s.

-- The tables below have rows only if explained is true. The numbers count all holders with
-- a value above zero, because sched_holder keeps only the largest ones of each type.
ALTER TABLE sched_run
    ADD COLUMN explained boolean NOT NULL DEFAULT false,
    ADD COLUMN part_holders integer CHECK (part_holders >= 0),
    ADD COLUMN order_holders integer CHECK (order_holders >= 0),
    ADD COLUMN operation_holders integer CHECK (operation_holders >= 0),
    ADD COLUMN transfer_holders integer CHECK (transfer_holders >= 0),
    ADD COLUMN work_center_holders integer CHECK (work_center_holders >= 0),
    ADD CONSTRAINT sched_run_explained CHECK (
        explained OR num_nonnulls(part_holders, order_holders, operation_holders,
                                  transfer_holders, work_center_holders) = 0
    );

-- One row for each operation and transfer that the scheduler tried to place. Each row refers to
-- its operation or transfer in the same run, so a second key to sched_run only costs time.
CREATE TABLE sched_start_reason (
    sched_run_id          uuid NOT NULL,
    -- ID of the operation schedule or of the transfer.
    id                    uuid NOT NULL,
    operation_schedule_id uuid,
    sched_transfer_id     uuid,
    reason                text NOT NULL CHECK (reason IN (
                              'part', 'transfer', 'supplying_order', 'previous_operation', 'release_date',
                              'schedule_start', 'station', 'predecessor_unscheduled', 'material_unavailable',
                              'no_qualified_resource', 'no_fit_in_horizon'
                          )),
    holder_operation_id   uuid,
    holder_transfer_id    uuid,
    holder_item_id        uuid REFERENCES item(id),
    -- Only an order with invalid data. A scheduled order holds work with one operation.
    holder_order_id       uuid,
    ready_at              timestamptz,
    first_start_at        timestamptz,
    wait_s                bigint CHECK (wait_s >= 0),
    improved_start_at     timestamptz,
    gain_s                bigint CHECK (gain_s >= 0),
    holder_due_later      boolean,
    late_sale             boolean NOT NULL,
    PRIMARY KEY (sched_run_id, id),
    CONSTRAINT sched_start_reason_work CHECK (
        num_nonnulls(operation_schedule_id, sched_transfer_id) = 1
        AND id = coalesce(operation_schedule_id, sched_transfer_id)
    ),
    CONSTRAINT sched_start_reason_holder CHECK (
        num_nonnulls(holder_operation_id, holder_transfer_id, holder_item_id, holder_order_id) <= 1
    ),
    FOREIGN KEY (sched_run_id, operation_schedule_id) REFERENCES sched_operation_schedule(sched_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    FOREIGN KEY (sched_run_id, sched_transfer_id) REFERENCES sched_transfer(sched_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    FOREIGN KEY (sched_run_id, holder_operation_id) REFERENCES sched_operation_schedule(sched_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    FOREIGN KEY (sched_run_id, holder_transfer_id) REFERENCES sched_transfer(sched_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    FOREIGN KEY (sched_run_id, holder_order_id) REFERENCES sched_order(sched_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE
);

-- Open time in which a station has no operation. A gap can include closed nights.
CREATE TABLE sched_gap (
    sched_run_id      uuid NOT NULL REFERENCES sched_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    id                uuid NOT NULL,
    resource_id       uuid NOT NULL REFERENCES sched_resource(id),
    start_at          timestamptz NOT NULL,
    end_at            timestamptz NOT NULL,
    open_s            bigint NOT NULL CHECK (open_s > 0),
    reason            text NOT NULL CHECK (reason IN (
                          'part', 'transfer', 'supplying_order', 'previous_operation', 'release_date',
                          'does_not_fit', 'no_more_work'
                      )),
    next_operation_id uuid,
    -- Item of the order of this operation. The order has the key to the item.
    next_item_id      uuid,
    before_late_sale  boolean NOT NULL,
    PRIMARY KEY (sched_run_id, id),
    CHECK (end_at > start_at),
    CONSTRAINT sched_gap_next CHECK (
        num_nonnulls(next_operation_id, next_item_id) = CASE reason WHEN 'no_more_work' THEN 0 ELSE 2 END
    ),
    FOREIGN KEY (sched_run_id, next_operation_id) REFERENCES sched_operation_schedule(sched_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE
);

-- One row for each work center and local day of the horizon. A work center is a group, or a
-- station outside of all groups or with an operation that names it. A station can belong to
-- several work centers, so never add them.
CREATE TABLE sched_center_day (
    sched_run_id             uuid NOT NULL REFERENCES sched_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    id                       uuid NOT NULL,
    group_id                 uuid REFERENCES sched_resource_group(id),
    resource_id              uuid REFERENCES sched_resource(id),
    day                      date NOT NULL,
    open_s                   bigint NOT NULL CHECK (open_s >= 0),
    setup_s                  bigint NOT NULL CHECK (setup_s >= 0),
    run_s                    bigint NOT NULL CHECK (run_s >= 0),
    held_s                   bigint NOT NULL CHECK (held_s >= 0),
    wait_s                   bigint NOT NULL CHECK (wait_s >= 0),
    gap_part_s               bigint NOT NULL CHECK (gap_part_s >= 0),
    gap_transfer_s           bigint NOT NULL CHECK (gap_transfer_s >= 0),
    gap_supplying_order_s    bigint NOT NULL CHECK (gap_supplying_order_s >= 0),
    gap_previous_operation_s bigint NOT NULL CHECK (gap_previous_operation_s >= 0),
    gap_release_date_s       bigint NOT NULL CHECK (gap_release_date_s >= 0),
    gap_does_not_fit_s       bigint NOT NULL CHECK (gap_does_not_fit_s >= 0),
    gap_no_more_work_s       bigint NOT NULL CHECK (gap_no_more_work_s >= 0),
    late_sales               integer NOT NULL CHECK (late_sales >= 0),
    late_days                bigint NOT NULL CHECK (late_days >= 0),
    PRIMARY KEY (sched_run_id, id),
    UNIQUE NULLS NOT DISTINCT (sched_run_id, group_id, resource_id, day),
    CHECK ((resource_id IS NULL) <> (group_id IS NULL)),
    CONSTRAINT sched_center_day_open CHECK (
        open_s = setup_s + run_s + held_s + gap_part_s + gap_transfer_s + gap_supplying_order_s
            + gap_previous_operation_s + gap_release_date_s + gap_does_not_fit_s + gap_no_more_work_s
    )
);

-- One row for each sales line with production or a transfer as its direct supply.
CREATE TABLE sched_sale (
    sched_run_id        uuid NOT NULL REFERENCES sched_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    id                  uuid NOT NULL,
    sales_order_line_id uuid NOT NULL REFERENCES sales_order_line(id),
    sales_order_id      uuid NOT NULL REFERENCES sales_order(id),
    customer_id         uuid NOT NULL REFERENCES customer(id),
    item_id             uuid NOT NULL REFERENCES item(id),
    site_location_id    uuid NOT NULL,
    -- Need date of the supply that decides the end. The releases of a line have their own dates.
    need_date           date NOT NULL,
    status              text NOT NULL CHECK (status IN ('scheduled', 'unscheduled')),
    usable_at           timestamptz,
    late_s              bigint CHECK (late_s >= 0),
    late_days           integer CHECK (late_days >= 0),
    reason              text CHECK (reason IN (
                            'predecessor_unscheduled', 'material_unavailable', 'no_qualified_resource',
                            'no_fit_in_horizon', 'invalid_data', 'not_in_schedule'
                        )),
    last_operation_id   uuid,
    last_transfer_id    uuid,
    -- Only an order with invalid data.
    last_order_id       uuid,
    PRIMARY KEY (sched_run_id, id),
    UNIQUE (sched_run_id, sales_order_line_id),
    FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id),
    CONSTRAINT sched_sale_end CHECK (
        CASE status
            WHEN 'scheduled' THEN num_nonnulls(usable_at, late_s, late_days) = 3 AND reason IS NULL
                AND num_nonnulls(last_operation_id, last_transfer_id) = 1 AND last_order_id IS NULL
            ELSE num_nonnulls(usable_at, late_s, late_days) = 0 AND reason IS NOT NULL
                AND num_nonnulls(last_operation_id, last_transfer_id, last_order_id)
                    = CASE reason WHEN 'not_in_schedule' THEN 0 ELSE 1 END
        END
    ),
    FOREIGN KEY (sched_run_id, last_operation_id) REFERENCES sched_operation_schedule(sched_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    FOREIGN KEY (sched_run_id, last_transfer_id) REFERENCES sched_transfer(sched_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    FOREIGN KEY (sched_run_id, last_order_id) REFERENCES sched_order(sched_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE
);

-- What one part, order, operation, transfer or work center held. The values of two holders
-- overlap, so never add them. A saved value is null without a calculation, and never zero.
CREATE TABLE sched_holder (
    sched_run_id          uuid NOT NULL REFERENCES sched_run(id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    id                    uuid NOT NULL,
    holder_type           text NOT NULL CHECK (holder_type IN (
                              'part', 'order', 'operation', 'transfer', 'work_center'
                          )),
    -- A part is one item at one site.
    item_id               uuid REFERENCES item(id),
    site_location_id      uuid,
    sched_order_id        uuid,
    operation_schedule_id uuid,
    sched_transfer_id     uuid,
    -- The work center itself, or the one at which the operation runs.
    group_id              uuid REFERENCES sched_resource_group(id),
    resource_id           uuid REFERENCES sched_resource(id),
    late_sales            integer NOT NULL CHECK (late_sales >= 0),
    late_s                bigint NOT NULL CHECK (late_s >= 0),
    late_days             bigint NOT NULL CHECK (late_days >= 0),
    late_sales_own        integer CHECK (late_sales_own >= 0),
    late_sales_other      integer CHECK (late_sales_other >= 0),
    late_s_own            bigint CHECK (late_s_own >= 0),
    late_s_other          bigint CHECK (late_s_other >= 0),
    late_days_own         bigint CHECK (late_days_own >= 0),
    late_days_other       bigint CHECK (late_days_other >= 0),
    unscheduled_sales     integer CHECK (unscheduled_sales >= 0),
    gap_s                 bigint CHECK (gap_s >= 0),
    gap_path_s            bigint NOT NULL CHECK (gap_path_s >= 0),
    gap_late_s            bigint NOT NULL CHECK (gap_late_s >= 0),
    saved_s_own           bigint CHECK (saved_s_own >= 0),
    saved_s_other         bigint CHECK (saved_s_other >= 0),
    saved_days_own        bigint CHECK (saved_days_own >= 0),
    saved_days_other      bigint CHECK (saved_days_other >= 0),
    PRIMARY KEY (sched_run_id, id),
    CONSTRAINT sched_holder_subject CHECK (
        num_nonnulls(item_id, site_location_id) = CASE holder_type WHEN 'part' THEN 2 ELSE 0 END
        AND (sched_order_id IS NOT NULL) = (holder_type = 'order')
        AND (operation_schedule_id IS NOT NULL) = (holder_type = 'operation')
        AND (sched_transfer_id IS NOT NULL) = (holder_type = 'transfer')
        AND num_nonnulls(group_id, resource_id)
            = CASE WHEN holder_type IN ('operation', 'work_center') THEN 1 ELSE 0 END
        AND (gap_s IS NULL) = (holder_type = 'work_center')
    ),
    CONSTRAINT sched_holder_own CHECK (
        num_nonnulls(late_sales_own, late_sales_other, late_s_own, late_s_other,
                     late_days_own, late_days_other) IN (0, 6)
        AND late_sales = coalesce(late_sales_own + late_sales_other, late_sales)
        AND late_s = coalesce(late_s_own + late_s_other, late_s)
        AND late_days = coalesce(late_days_own + late_days_other, late_days)
    ),
    CONSTRAINT sched_holder_saved CHECK (
        num_nonnulls(saved_s_own, saved_s_other, saved_days_own, saved_days_other) IN (0, 4)
    ),
    FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id),
    FOREIGN KEY (sched_run_id, sched_order_id) REFERENCES sched_order(sched_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    FOREIGN KEY (sched_run_id, operation_schedule_id) REFERENCES sched_operation_schedule(sched_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    FOREIGN KEY (sched_run_id, sched_transfer_id) REFERENCES sched_transfer(sched_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE
);

-- The late sales and the sales without a date behind the largest parts and orders. The columns
-- customer_id and need_date repeat the sale, because a table read filters only its own columns.
-- The holder and the sale have the keys to the run and to the customer. A schedule with many late
-- sales has hundreds of thousands of rows here, so more keys only cost time.
CREATE TABLE sched_holder_sale (
    sched_run_id  uuid NOT NULL,
    holder_id     uuid NOT NULL,
    sched_sale_id uuid NOT NULL,
    -- Whether the holder is on the path before the first wait for a station.
    own           boolean NOT NULL,
    customer_id   uuid NOT NULL,
    need_date     date NOT NULL,
    -- Null for a sale without a date.
    late_s        bigint CHECK (late_s > 0),
    late_days     integer CHECK (late_days > 0),
    saved_s       bigint CHECK (saved_s >= 0),
    saved_days    integer CHECK (saved_days >= 0),
    PRIMARY KEY (sched_run_id, holder_id, sched_sale_id),
    CONSTRAINT sched_holder_sale_values CHECK (
        num_nonnulls(late_s, late_days) IN (0, 2)
        AND num_nonnulls(saved_s, saved_days) IN (0, 2)
        AND (late_s IS NOT NULL OR saved_s IS NULL)
    ),
    FOREIGN KEY (sched_run_id, holder_id) REFERENCES sched_holder(sched_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    FOREIGN KEY (sched_run_id, sched_sale_id) REFERENCES sched_sale(sched_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE
);

-- As for the other results, a finished run keeps its rows.
DO $$
DECLARE
    result_table text;
BEGIN
    FOREACH result_table IN ARRAY ARRAY[
        'sched_start_reason', 'sched_gap', 'sched_center_day', 'sched_sale', 'sched_holder',
        'sched_holder_sale'
    ] LOOP
        EXECUTE format(
            'CREATE TRIGGER %1$I BEFORE UPDATE OR DELETE ON %2$I
             FOR EACH ROW EXECUTE FUNCTION guard_sched_output()',
            result_table || '_write_guard', result_table
        );
        EXECUTE format(
            'CREATE TRIGGER %1$I AFTER INSERT ON %2$I REFERENCING NEW TABLE AS inserted
             FOR EACH STATEMENT EXECUTE FUNCTION guard_sched_output()',
            result_table || '_insert_guard', result_table
        );
    END LOOP;
END;
$$;
