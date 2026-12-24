-- Facts about the start data that do not prevent the run, as a list of texts.
-- NULL until the run has read its start data without a problem.
ALTER TABLE sim_run
    ADD COLUMN warnings jsonb CHECK (jsonb_typeof(warnings) = 'array');
