ALTER TABLE system_setting ADD COLUMN sales_date text NOT NULL DEFAULT 'promised'
    CHECK (sales_date IN ('promised', 'requested'));

ALTER TABLE mrp_run ADD COLUMN sales_date text NOT NULL DEFAULT 'promised'
    CHECK (sales_date IN ('promised', 'requested'));

CREATE FUNCTION sales_line_date(preference text, promised timestamptz, requested timestamptz)
RETURNS timestamptz LANGUAGE sql IMMUTABLE PARALLEL SAFE AS $$
    SELECT CASE WHEN preference = 'requested' THEN coalesce(requested, promised)
                ELSE coalesce(promised, requested) END
$$;
