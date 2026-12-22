-- Calendar days of needs that MRP combines into one order. Zero keeps needs separate.
ALTER TABLE item_planning_policy
    ADD COLUMN combine_days integer NOT NULL DEFAULT 1 CHECK (combine_days >= 0);
