-- Initial/history bodies stay in bytea. Only opt-in new writes use durable blobs.
ALTER TABLE image_objects ADD COLUMN IF NOT EXISTS blob_external boolean NOT NULL DEFAULT false;
