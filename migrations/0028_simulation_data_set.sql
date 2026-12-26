-- Uploaded orders and stock for simulations. They are never live rows. No call changes a stored
-- set, so two simulations with one set have the same rows.
CREATE TABLE sim_data_set (
    id         uuid PRIMARY KEY,
    name       text NOT NULL UNIQUE CHECK (char_length(name) BETWEEN 1 AND 200),
    -- The rows by table, in the form of POST /api/import, as the user sent them.
    document   jsonb NOT NULL CHECK (jsonb_typeof(document) = 'object'),
    -- The numbers of the list, calculated at the upload.
    summary    jsonb NOT NULL CHECK (jsonb_typeof(summary) = 'object'),
    bytes      integer NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now()
);
