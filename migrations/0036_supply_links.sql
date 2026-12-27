ALTER TABLE system_setting ADD COLUMN supply_links text NOT NULL DEFAULT 'shared'
    CHECK (supply_links IN ('shared', 'fixed'));
ALTER TABLE sched_run ADD COLUMN supply_links text NOT NULL DEFAULT 'fixed'
    CHECK (supply_links IN ('shared', 'fixed'));
ALTER TABLE sched_run ALTER COLUMN supply_links SET DEFAULT 'shared';
