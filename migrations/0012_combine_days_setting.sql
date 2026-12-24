-- NULL means that each item uses its own policy. Older runs planned that way.
ALTER TABLE system_setting ADD COLUMN combine_days integer CHECK (combine_days >= 0);
ALTER TABLE mrp_run ADD COLUMN combine_days integer CHECK (combine_days >= 0);
