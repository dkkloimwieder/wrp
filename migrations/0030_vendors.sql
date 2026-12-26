-- Prices and reliability of vendors, and their values in a simulation.

-- The price of this vendor for this item and site. NULL means item.unit_cost.
-- The four values of the reliability win over those of the vendor. A late order has a
-- triangular distribution of its calendar days late.
ALTER TABLE item_source
    ADD COLUMN unit_cost numeric CHECK (unit_cost >= 0 AND unit_cost < 1000000000000),
    ADD COLUMN on_time_pct numeric(9, 6),
    ADD COLUMN days_late_low numeric(10, 6),
    ADD COLUMN days_late_likely numeric(10, 6),
    ADD COLUMN days_late_high numeric(10, 6),
    ADD CONSTRAINT item_source_vendor_type_check CHECK (
        source_type = 'buy' OR num_nonnulls(unit_cost, on_time_pct, days_late_low,
                                            days_late_likely, days_late_high) = 0
    ),
    ADD CONSTRAINT item_source_reliability_complete_check CHECK (
        num_nulls(on_time_pct, days_late_low, days_late_likely, days_late_high) IN (0, 4)
    ),
    ADD CONSTRAINT item_source_on_time_pct_check CHECK (on_time_pct BETWEEN 0 AND 100),
    ADD CONSTRAINT item_source_days_late_check CHECK (
        0 <= days_late_low AND days_late_low <= days_late_likely
        AND days_late_likely <= days_late_high AND days_late_high <= 3650
    );

-- The same four values for all sources of a vendor without own values.
CREATE TABLE vendor_performance (
    vendor_id        uuid PRIMARY KEY REFERENCES vendor(id),
    on_time_pct      numeric(9, 6) NOT NULL,
    days_late_low    numeric(10, 6) NOT NULL,
    days_late_likely numeric(10, 6) NOT NULL,
    days_late_high   numeric(10, 6) NOT NULL,
    CONSTRAINT vendor_performance_on_time_pct_check CHECK (on_time_pct BETWEEN 0 AND 100),
    CONSTRAINT vendor_performance_days_late_check CHECK (
        0 <= days_late_low AND days_late_low <= days_late_likely
        AND days_late_likely <= days_late_high AND days_late_high <= 3650
    )
);

-- One row for each policy, condition and vendor with a source. Each array has one element for
-- each trial. A run from before this table has no rows.
CREATE TABLE sim_vendor_result (
    sim_run_id       uuid NOT NULL REFERENCES sim_run(id) ON DELETE CASCADE,
    policy_number    integer NOT NULL CHECK (policy_number >= 1),
    condition_number integer NOT NULL CHECK (condition_number >= 1),
    vendor_id        uuid NOT NULL REFERENCES vendor(id),
    -- Sold items that contain an item whose first purchase source is this vendor.
    sold_items       integer NOT NULL CHECK (sold_items >= 0),
    -- Purchases placed on a counted day.
    orders           integer[] NOT NULL,
    -- Purchases with a first receipt date on a counted day, also those that did not arrive.
    deliveries       integer[] NOT NULL,
    on_time          integer[] NOT NULL,
    -- Sum of the calendar days late. A missing delivery counts until the end of the counted days.
    late_days        integer[] NOT NULL,
    -- Units received on counted days at the price of their source.
    purchase_value   numeric(24, 6)[] NOT NULL,
    -- This value minus the same units at the lowest price of a valid purchase source.
    price_difference numeric(24, 6)[] NOT NULL,
    -- Average stock of the items from this vendor at estimated cost.
    stock_value      numeric(24, 6)[] NOT NULL,
    PRIMARY KEY (sim_run_id, policy_number, condition_number, vendor_id),
    CONSTRAINT sim_vendor_result_trials_ck CHECK (
        cardinality(orders) >= 1
        AND cardinality(deliveries) = cardinality(orders)
        AND cardinality(on_time) = cardinality(orders)
        AND cardinality(late_days) = cardinality(orders)
        AND cardinality(purchase_value) = cardinality(orders)
        AND cardinality(price_difference) = cardinality(orders)
        AND cardinality(stock_value) = cardinality(orders)
    )
);
CREATE TRIGGER sim_vendor_result_write_guard
    BEFORE UPDATE OR DELETE ON sim_vendor_result
    FOR EACH ROW EXECUTE FUNCTION guard_sim_output();
CREATE TRIGGER sim_vendor_result_insert_guard
    AFTER INSERT ON sim_vendor_result REFERENCING NEW TABLE AS inserted
    FOR EACH STATEMENT EXECUTE FUNCTION guard_sim_output();
