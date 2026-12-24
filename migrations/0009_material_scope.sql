ALTER TABLE sched_run
    ADD COLUMN material_scope text NOT NULL DEFAULT 'operation'
        CHECK (material_scope IN ('operation', 'order')),
    ADD CHECK (material_scope = 'operation' OR material_mode = 'on');
