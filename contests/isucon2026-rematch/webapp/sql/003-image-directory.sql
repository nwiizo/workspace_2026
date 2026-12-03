-- H02: metadata only. Image bodies and their existing partitions stay authoritative.
-- Apply as the app's DB owner before deploying a reader that uses this table.
BEGIN;

CREATE TABLE IF NOT EXISTS image_directory (
  id varchar(36) NOT NULL,
  created_at timestamptz NOT NULL,
  owner_user_id varchar(36) NOT NULL,
  media_type text NOT NULL,
  PRIMARY KEY(id,created_at)
);
CREATE INDEX IF NOT EXISTS image_directory_created_at ON image_directory(created_at);

CREATE OR REPLACE FUNCTION sync_image_directory() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
  IF TG_OP='DELETE' THEN
    DELETE FROM image_directory WHERE id=OLD.id AND created_at=OLD.created_at;
    RETURN OLD;
  END IF;
  IF TG_OP='UPDATE' AND (OLD.id,OLD.created_at) IS DISTINCT FROM (NEW.id,NEW.created_at) THEN
    DELETE FROM image_directory WHERE id=OLD.id AND created_at=OLD.created_at;
  END IF;
  INSERT INTO image_directory(id,created_at,owner_user_id,media_type)
  VALUES(NEW.id,NEW.created_at,NEW.owner_user_id,NEW.media_type)
  ON CONFLICT(id,created_at) DO UPDATE
    SET owner_user_id=EXCLUDED.owner_user_id,media_type=EXCLUDED.media_type;
  RETURN NEW;
END $$;

CREATE OR REPLACE FUNCTION refresh_image_directory() RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
  TRUNCATE image_directory;
  INSERT INTO image_directory(id,created_at,owner_user_id,media_type)
  SELECT id,created_at,owner_user_id,media_type FROM image_objects;
END $$;

DO $$ BEGIN
  IF NOT EXISTS(SELECT 1 FROM pg_trigger WHERE tgrelid='image_objects'::regclass
    AND tgname='image_directory_sync' AND NOT tgisinternal) THEN
    CREATE TRIGGER image_directory_sync
      AFTER INSERT OR DELETE OR UPDATE OF id,created_at,owner_user_id,media_type
      ON image_objects FOR EACH ROW EXECUTE FUNCTION sync_image_directory();
    PERFORM refresh_image_directory();
  END IF;
END $$;

-- Parent row triggers cover all existing/future leaves. First backfill and the
-- trigger installation commit together, so a partial directory is never enabled.
COMMIT;
ANALYZE image_directory;
