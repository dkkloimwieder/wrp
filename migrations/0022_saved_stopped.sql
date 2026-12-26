-- Whether the limit of new times stopped the calculation of saved values. Then some of the
-- largest parts and orders have none. Null without an explanation and for runs before this
-- migration.
ALTER TABLE sched_run
    ADD COLUMN saved_stopped boolean,
    ADD CONSTRAINT sched_run_saved_stopped CHECK (explained OR saved_stopped IS NULL);
