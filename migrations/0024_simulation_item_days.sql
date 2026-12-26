-- Stock of every item at every site on every counted day of a simulation. It replaces
-- sim_item_stock for new runs. That table keeps the weekly rows of old runs, and nobody
-- writes to it any more.
--
-- One row has all counted days, because most items have the same stock on most days. The
-- arrays then need little space. One row for each day needs thirty times as much.
CREATE TABLE sim_item_daily (
    sim_run_id       uuid NOT NULL REFERENCES sim_run(id) ON DELETE CASCADE,
    policy_number    integer NOT NULL CHECK (policy_number >= 1),
    condition_number integer NOT NULL CHECK (condition_number >= 1),
    item_id          uuid NOT NULL REFERENCES item(id),
    site_location_id uuid NOT NULL,
    -- The first counted day. The other days follow without a gap.
    first_day        date NOT NULL,
    -- Length of each local day, as in sim_daily.
    seconds          integer[] NOT NULL,
    -- Of one unit, not rounded, so its product with the units agrees with the stock value.
    standard_cost    numeric NOT NULL,
    -- Usable units in all demand pools, each multiplied by its seconds in stock. The trials of
    -- the first day come first, then those of the second day. The average of some days is the
    -- sum of their values divided by their seconds.
    unit_seconds     numeric[] NOT NULL,
    -- Seconds in which no unit was usable, in the same order.
    empty_seconds    integer[] NOT NULL,
    PRIMARY KEY (sim_run_id, policy_number, condition_number, item_id, site_location_id),
    FOREIGN KEY (site_location_id, site_location_id) REFERENCES location(id, site_location_id),
    CONSTRAINT sim_item_daily_values_ck CHECK (
        cardinality(seconds) >= 1
        AND cardinality(unit_seconds) >= 1
        AND cardinality(unit_seconds) % nullif(cardinality(seconds), 0) = 0
        AND cardinality(empty_seconds) = cardinality(unit_seconds)
    )
);

CREATE TRIGGER sim_item_daily_write_guard
    BEFORE UPDATE OR DELETE ON sim_item_daily
    FOR EACH ROW EXECUTE FUNCTION guard_sim_output();
CREATE TRIGGER sim_item_daily_insert_guard
    AFTER INSERT ON sim_item_daily REFERENCING NEW TABLE AS inserted
    FOR EACH STATEMENT EXECUTE FUNCTION guard_sim_output();
