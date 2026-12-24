ALTER TABLE sched_run
    ADD COLUMN max_days_early integer NOT NULL DEFAULT 0
        CHECK (max_days_early >= -1),
    ADD CHECK (max_days_early = 0 OR material_mode = 'on');
