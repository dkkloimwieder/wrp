-- True if each quantity in the base unit is a whole number for items of this type.
ALTER TABLE unit_of_measure_type ADD COLUMN whole_units boolean NOT NULL DEFAULT false;

-- Open need of a job in base units. MRP, the postings and the scheduler must round it in
-- the same way. An unknown item has no flag and keeps its decimals.
CREATE FUNCTION open_need(quantity numeric, whole_units boolean) RETURNS numeric
    LANGUAGE sql IMMUTABLE PARALLEL SAFE
    RETURN CASE WHEN whole_units THEN ceil(quantity) ELSE round(quantity, 6) END;
