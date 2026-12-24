CREATE TABLE sched_transfer (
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
    arrival_at                      timestamptz,
    available_at                    timestamptz,
    late_s                          bigint NOT NULL DEFAULT 0 CHECK (late_s >= 0),
    status                          text NOT NULL CHECK (status IN ('scheduled', 'unscheduled')),
    status_reason                   text,
    supplying_operation_schedule_id uuid,
    receiving_operation_schedule_id uuid,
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

COMMENT ON TABLE sched_transfer IS
    'Dispatch and arrival of one transfer in a scheduling run. The columns supplying_operation_schedule_id and receiving_operation_schedule_id are only links for display. The dates come from all supplies, not only from the linked operation.';
COMMENT ON COLUMN sched_transfer.available_at IS
    'Arrival plus goods processing at the destination. Null for a scheduled transfer only if the destination has no later working day.';

CREATE TRIGGER sched_transfer_write_guard
    BEFORE UPDATE OR DELETE ON sched_transfer
    FOR EACH ROW EXECUTE FUNCTION guard_sched_output();
CREATE TRIGGER sched_transfer_insert_guard
    AFTER INSERT ON sched_transfer REFERENCING NEW TABLE AS inserted
    FOR EACH STATEMENT EXECUTE FUNCTION guard_sched_output();

ALTER TABLE sched_exception_message
    ADD COLUMN sched_transfer_id uuid,
    ADD FOREIGN KEY (sched_run_id, sched_transfer_id) REFERENCES sched_transfer(sched_run_id, id)
        ON DELETE RESTRICT ON UPDATE RESTRICT NOT DEFERRABLE,
    ADD CONSTRAINT sched_exception_message_transfer CHECK (
        sched_transfer_id IS NULL
        OR num_nonnulls(sched_order_id, operation_schedule_id, resource_id, group_id) = 0
    );
CREATE INDEX sched_exception_message_transfer_idx
    ON sched_exception_message (sched_run_id, sched_transfer_id) WHERE sched_transfer_id IS NOT NULL;
