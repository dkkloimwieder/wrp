-- The part of the station stops in the open hours of the stations. An elapsed repair also has
-- nights and weekends. Null for a run from before this value, never 0.
ALTER TABLE sim_result
    ADD COLUMN stop_open_hours numeric(24, 6) CHECK (stop_open_hours >= 0);
