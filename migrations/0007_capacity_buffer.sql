ALTER TABLE system_setting
    ADD COLUMN capacity_buffer_days integer NOT NULL DEFAULT 0
        CHECK (capacity_buffer_days >= 0),
    ADD COLUMN max_plan_rows bigint CHECK (max_plan_rows >= 1);
