-- The reasons of the late days of a simulation. The booked days of a sales line are always its
-- late days, so the sums of a case are the late and open days in sim_line_result.
CREATE TABLE sim_late_reason (
    sim_run_id       uuid NOT NULL REFERENCES sim_run(id) ON DELETE CASCADE,
    policy_number    integer NOT NULL CHECK (policy_number >= 1),
    condition_number integer NOT NULL CHECK (condition_number >= 1),
    row_number       integer NOT NULL CHECK (row_number >= 1),
    reason           text NOT NULL CHECK (reason IN (
                         'late_delivery', 'late_transfer', 'station_wait', 'stop', 'slow_work',
                         'no_free_hours', 'started_too_late'
                     )),
    -- Item and site of a purchase, a transfer or a first order that started too late.
    item_id          uuid REFERENCES item(id),
    site_location_id uuid,
    vendor_id        uuid REFERENCES vendor(id),
    -- Site that sent a late transfer.
    origin_site_location_id uuid,
    -- There is no foreign key to the work center, as in sim_center_daily.
    work_center_id   uuid,
    -- Sums over all trials. A line counts again in each trial.
    late_days        numeric(24, 6) NOT NULL CHECK (late_days > 0),
    late_lines       integer NOT NULL CHECK (late_lines >= 1),
    trials           integer NOT NULL CHECK (trials >= 1),
    PRIMARY KEY (sim_run_id, policy_number, condition_number, row_number),
    FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id),
    FOREIGN KEY (origin_site_location_id, origin_site_location_id)
        REFERENCES location(id, site_location_id),
    CONSTRAINT sim_late_reason_trials_ck CHECK (late_lines >= trials),
    CONSTRAINT sim_late_reason_place_ck CHECK (
        (reason IN ('late_delivery', 'late_transfer', 'started_too_late'))
        = (item_id IS NOT NULL AND site_location_id IS NOT NULL)
        AND (reason = 'late_transfer') = (origin_site_location_id IS NOT NULL)
        AND (reason = 'late_delivery' OR vendor_id IS NULL)
    )
);

-- The worst trial of each late sales line, with the way from its first order to the sale.
CREATE TABLE sim_late_line (
    sim_run_id          uuid NOT NULL REFERENCES sim_run(id) ON DELETE CASCADE,
    policy_number       integer NOT NULL CHECK (policy_number >= 1),
    condition_number    integer NOT NULL CHECK (condition_number >= 1),
    -- As in sim_line_result, without a foreign key.
    sales_order_line_id uuid NOT NULL,
    trial               integer NOT NULL CHECK (trial >= 1),
    late_days           integer NOT NULL CHECK (late_days >= 1),
    -- Null for a line that was not shipped.
    shipped_at          timestamptz,
    -- One object for each step, the first order first.
    steps               jsonb NOT NULL CHECK (jsonb_typeof(steps) = 'array'),
    -- The late days that no step has.
    rest                jsonb NOT NULL CHECK (jsonb_typeof(rest) = 'array'),
    PRIMARY KEY (sim_run_id, policy_number, condition_number, sales_order_line_id)
);

CREATE TRIGGER sim_late_reason_write_guard
    BEFORE UPDATE OR DELETE ON sim_late_reason
    FOR EACH ROW EXECUTE FUNCTION guard_sim_output();
CREATE TRIGGER sim_late_reason_insert_guard
    AFTER INSERT ON sim_late_reason REFERENCING NEW TABLE AS inserted
    FOR EACH STATEMENT EXECUTE FUNCTION guard_sim_output();
CREATE TRIGGER sim_late_line_write_guard
    BEFORE UPDATE OR DELETE ON sim_late_line
    FOR EACH ROW EXECUTE FUNCTION guard_sim_output();
CREATE TRIGGER sim_late_line_insert_guard
    AFTER INSERT ON sim_late_line REFERENCING NEW TABLE AS inserted
    FOR EACH STATEMENT EXECUTE FUNCTION guard_sim_output();
