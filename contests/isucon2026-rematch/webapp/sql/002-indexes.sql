-- 性能用のインデックス。init.sh から毎回適用する（既存なら何もしない）。
CREATE INDEX IF NOT EXISTS realmojis_image_id ON realmojis (image_id);
CREATE INDEX IF NOT EXISTS realmojis_reactor_id ON realmojis (reactor_id);
CREATE INDEX IF NOT EXISTS posts_image_id ON posts (image_id);
-- C02（E87）の posts_author_posted_active は外す（E869）：Memories・export は history pack で答えるようになり、E864 の走行で
-- idx_scan 0。投稿 1 件ごとに更新され（E865 の WAL で索引の葉への追加が件数の 44%）、428MB を共有バッファと取り合っていた。
-- 作者で引く SQL は posts_author_window (author_id, posting_window_id) で引けて、並べ替えが加わるだけ（1 人 多くて 130 件ほど）。
-- 撤回はこの DROP を消し、元の CREATE INDEX IF NOT EXISTS posts_author_posted_active ON posts (author_id, posted_at DESC, id DESC)
-- WHERE deleted_at IS NULL; を戻して deploy sql（作り直しに数十秒、走行と重ねない）
DROP INDEX IF EXISTS posts_author_posted_active;
CREATE INDEX IF NOT EXISTS friendships_user_high_id ON friendships (user_high_id);
CREATE INDEX IF NOT EXISTS friend_requests_requester_id ON friend_requests (requester_id, status);
CREATE INDEX IF NOT EXISTS friend_requests_recipient_id ON friend_requests (recipient_id, status);
CREATE INDEX IF NOT EXISTS login_sessions_token_hash ON login_sessions (token_hash);
CREATE INDEX IF NOT EXISTS login_sessions_user_id ON login_sessions (user_id);
-- R07：users_username は users_username_key（UNIQUE、同じ列）と重複し走行中 idx_scan 0。posts_author_id は posts_author_window の先頭列と重複
DROP INDEX IF EXISTS users_username;
DROP INDEX IF EXISTS posts_author_id;
CREATE INDEX IF NOT EXISTS users_region ON users (region, status);
CREATE INDEX IF NOT EXISTS follows_followee_id ON follows (followee_id);
CREATE INDEX IF NOT EXISTS block_relations_blocked_id ON block_relations (blocked_id);
CREATE INDEX IF NOT EXISTS comments_author_id ON comments (author_id);

-- Memories（asia2、E96 でメモリ化を撤回）の RealMoji・コメント一覧は投稿 ID の IN 一覧で引き、時間の大半が行本体（heap）の
-- 読みだった（architect-cc 18：作者の50投稿で realmojis heap read 50・comments 79、#51042 pgss 5,145回×8.78ms・2.91ms、
-- asia2 の待ち1位 DataFileRead）。SELECT する列を全て INCLUDE した部分索引で index-only scan にし、heap を読まない。
-- replaced_at・deleted_at は部分索引の条件で NULL だが、SELECT 句に出るので INCLUDE に入れないと index-only にならない。
-- 初期データは走行中ほぼ更新されず visibility map が立つ。応答・SQL の意味は変えない。初回だけ作成し、以後の初期化では skip。
-- コメントは本文（最大1000文字＝最大約4KB）を含めると B-tree の行の上限（約2.7KB）を超え得て、長いコメントの INSERT が
-- 失敗するので対象にしない。RealMoji の列は全て短い固定長。
CREATE INDEX IF NOT EXISTS realmojis_post_current_cover ON realmojis (post_id)
  INCLUDE (id, reactor_id, image_id, reaction_type, created_at, replaced_at, deleted_at)
  WHERE replaced_at IS NULL AND deleted_at IS NULL;

-- C02（architect-cc、#50964）：Memoriesはauthor_id＋投稿期間の日付で引くが、posts_author_idとposts_posting_window_idの単独索引しか無く、
-- 利用者の全投稿を読んでから期間で絞っていた（pgss 6,228回×13.66ms、asia2 perfにbitmap AND）。期間の行は小さいので、
-- 期間ごとに(author_id, posting_window_id)で引けるようにする（日付単位と過去月の検索用。E87の新しい順の索引は当月の先頭を速くする。EXPLAINで両方の使われ方を確認し、使われない方を外す）。応答・SQLの意味は変えない。初回だけ作成し、以後の初期化ではskip。
CREATE INDEX IF NOT EXISTS posts_author_window ON posts (author_id, posting_window_id);

-- 通知の一意性は (posting_window_id, user_id) の順で持つ（E21）。同じ投稿期間の行がインデックス上で1か所にまとまり、
-- 投稿期間の開始で地域の全利用者分（asia は約4,900行）を INSERT しても、ばらばらのページを読まずに済む。
CREATE UNIQUE INDEX IF NOT EXISTS notifications_window_user ON notifications (posting_window_id, user_id);
ALTER TABLE notifications DROP CONSTRAINT IF EXISTS notifications_user_id_posting_window_id_key;

-- R06（research-perf）：通知の2索引のprewarmは外した（notifications_pkeyは走行中idx_scan 0、E18で外れ判定、初期化約3.5秒と共有バッファ約768MBを空ける）。関数・対象が無い環境でも初期化は失敗させない。
DO $$
BEGIN
  PERFORM pg_prewarm('users_pkey');
EXCEPTION WHEN OTHERS THEN
  NULL;
END $$;

-- register は表ロックの代わりにこの一意インデックスでユーザー名の重複を防ぐ（E19）
CREATE UNIQUE INDEX IF NOT EXISTS users_username_key ON users (username);

-- 画像本体は JPEG で圧縮できないので、TOAST の圧縮（pglz）を試さない（E27）。保存内容・耐久性は変わらない
ALTER TABLE image_objects ALTER COLUMN data SET STORAGE EXTERNAL;

-- 走行中の画像は当月のパーティション（image_objects_202611）に集中して入り、表と TOAST の拡張ロック（Lock:extend）で直列化する。
-- 当月分を id のハッシュで8分割し、拡張ロックを分散する（B7）。初期データは 2026-10-28 までなので当月分は初期化で空になる。
-- 既に分割済みなら何もしない。分割は isureal（アプリと同じ所有者）で実行すること。
DO $$
DECLARE
  i int;
BEGIN
  IF (SELECT relkind FROM pg_class WHERE relname = 'image_objects_202611') = 'r' THEN
    ALTER TABLE image_objects DETACH PARTITION image_objects_202611;
    ALTER TABLE image_objects_202611 RENAME TO image_objects_202611_old;
    CREATE TABLE image_objects_202611 PARTITION OF image_objects
      FOR VALUES FROM ('2026-11-01 00:00:00+00') TO ('2026-12-01 00:00:00+00') PARTITION BY HASH (id);
    FOR i IN 0..7 LOOP
      EXECUTE format('CREATE TABLE image_objects_202611_h%s PARTITION OF image_objects_202611 FOR VALUES WITH (MODULUS 8, REMAINDER %s)', i, i);
    END LOOP;
    INSERT INTO image_objects SELECT * FROM image_objects_202611_old;
    DROP TABLE image_objects_202611_old;
  END IF;
END $$;
ALTER TABLE image_objects ALTER COLUMN data SET STORAGE EXTERNAL;

-- S03-cc（architect-cc）：友達申請の作成・承認・却下・取り消しを1回の呼び出し（自動コミット）にする関数。
-- ロックの種類・順序（組の勧告ロック→2人の行 FOR SHARE、ID の昇順）と判定の順序はアプリの従来の処理と同じ。
-- 作成（friend_request_api.rs:38-94 と同じ順の判定）。code：ok / not_found / conflict
CREATE OR REPLACE FUNCTION isureal_create_friend_request(
  p_actor text, p_recipient text, p_request_id text, p_friendship_id text)
RETURNS TABLE(o_code text, o_id varchar, o_requester_id varchar, o_recipient_id varchar,
              o_status text, o_created_at timestamptz, o_updated_at timestamptz)
LANGUAGE plpgsql AS $$
DECLARE
  v_low text := least(p_actor, p_recipient);
  v_high text := greatest(p_actor, p_recipient);
  v_locked int;
  r friend_requests%ROWTYPE;
BEGIN
  PERFORM pg_advisory_xact_lock(hashtext(v_low), hashtext(v_high));
  -- 2 人の行を 1 文で id の昇順に FOR SHARE（ロックの順は従来の low→high と同じ）
  PERFORM 1 FROM users u WHERE u.id = ANY(ARRAY[v_low, v_high]) AND u.status = 'active' ORDER BY u.id FOR SHARE;
  GET DIAGNOSTICS v_locked = ROW_COUNT;
  IF v_locked < (CASE WHEN v_low = v_high THEN 1 ELSE 2 END) THEN RETURN QUERY SELECT 'not_found'::text, NULL::varchar, NULL::varchar, NULL::varchar, NULL::text, NULL::timestamptz, NULL::timestamptz; RETURN; END IF;
  IF EXISTS(SELECT 1 FROM block_relations b WHERE (b.blocker_id = p_actor AND b.blocked_id = p_recipient) OR (b.blocker_id = p_recipient AND b.blocked_id = p_actor))
     OR EXISTS(SELECT 1 FROM friendships f WHERE (f.user_low_id = p_actor AND f.user_high_id = p_recipient) OR (f.user_low_id = p_recipient AND f.user_high_id = p_actor)) THEN
    RETURN QUERY SELECT 'conflict'::text, NULL::varchar, NULL::varchar, NULL::varchar, NULL::text, NULL::timestamptz, NULL::timestamptz; RETURN;
  END IF;
  SELECT * INTO r FROM friend_requests fr WHERE fr.status = 'pending' AND
    ((fr.requester_id = p_actor AND fr.recipient_id = p_recipient) OR (fr.requester_id = p_recipient AND fr.recipient_id = p_actor));
  IF FOUND THEN
    IF r.requester_id = p_actor THEN
      RETURN QUERY SELECT 'conflict'::text, NULL::varchar, NULL::varchar, NULL::varchar, NULL::text, NULL::timestamptz, NULL::timestamptz; RETURN;
    END IF;
    UPDATE friend_requests fr SET status = 'accepted', updated_at = clock_timestamp() WHERE fr.id = r.id RETURNING fr.* INTO r;
    INSERT INTO friendships (id, user_low_id, user_high_id, source_request_id)
      VALUES (p_friendship_id, least(r.requester_id, r.recipient_id), greatest(r.requester_id, r.recipient_id), r.id);
  ELSE
    INSERT INTO friend_requests (id, requester_id, recipient_id, status, created_at, updated_at)
      VALUES (p_request_id, p_actor, p_recipient, 'pending', clock_timestamp(), clock_timestamp()) RETURNING * INTO r;
  END IF;
  RETURN QUERY SELECT 'ok'::text, r.id, r.requester_id, r.recipient_id, r.status, r.created_at, r.updated_at;
END $$;

-- 承認・拒否・取り消し（friend_request_api.rs:141-181 と同じ順の判定）。code：ok / not_found / forbidden / conflict
CREATE OR REPLACE FUNCTION isureal_transition_friend_request(
  p_actor text, p_request_id text, p_status text, p_friendship_id text)
RETURNS TABLE(o_code text, o_id varchar, o_requester_id varchar, o_recipient_id varchar,
              o_status text, o_created_at timestamptz, o_updated_at timestamptz)
LANGUAGE plpgsql AS $$
DECLARE
  r friend_requests%ROWTYPE;
  v_locked int;
  v_low text;
  v_high text;
BEGIN
  SELECT * INTO r FROM friend_requests fr WHERE fr.id = p_request_id;      -- :141（ロックの前の読み）
  IF NOT FOUND THEN RETURN QUERY SELECT 'not_found'::text, NULL::varchar, NULL::varchar, NULL::varchar, NULL::text, NULL::timestamptz, NULL::timestamptz; RETURN; END IF;
  IF (p_status = 'cancelled' AND p_actor <> r.requester_id) OR (p_status <> 'cancelled' AND p_actor <> r.recipient_id) THEN   -- :150-157
    RETURN QUERY SELECT 'forbidden'::text, NULL::varchar, NULL::varchar, NULL::varchar, NULL::text, NULL::timestamptz, NULL::timestamptz; RETURN;
  END IF;
  -- :158 begin_relationship_tx（自分宛ての 400 は requester≠recipient なので起きない）
  v_low := least(r.requester_id, r.recipient_id);
  v_high := greatest(r.requester_id, r.recipient_id);
  PERFORM pg_advisory_xact_lock(hashtext(v_low), hashtext(v_high));
  PERFORM 1 FROM users u WHERE u.id = ANY(ARRAY[v_low, v_high]) AND u.status = 'active' ORDER BY u.id FOR SHARE;
  GET DIAGNOSTICS v_locked = ROW_COUNT;
  IF v_locked < (CASE WHEN v_low = v_high THEN 1 ELSE 2 END) THEN RETURN QUERY SELECT 'not_found'::text, NULL::varchar, NULL::varchar, NULL::varchar, NULL::text, NULL::timestamptz, NULL::timestamptz; RETURN; END IF;
  SELECT * INTO r FROM friend_requests fr WHERE fr.id = p_request_id;      -- :159（ロックの下の読み直し）
  IF r.status <> 'pending' THEN                                             -- :160-165
    RETURN QUERY SELECT 'forbidden'::text, NULL::varchar, NULL::varchar, NULL::varchar, NULL::text, NULL::timestamptz, NULL::timestamptz; RETURN;
  END IF;
  IF p_status = 'accepted' THEN                                             -- :166-172
    IF EXISTS(SELECT 1 FROM block_relations b WHERE (b.blocker_id = r.requester_id AND b.blocked_id = r.recipient_id) OR (b.blocker_id = r.recipient_id AND b.blocked_id = r.requester_id)) THEN
      RETURN QUERY SELECT 'conflict'::text, NULL::varchar, NULL::varchar, NULL::varchar, NULL::text, NULL::timestamptz, NULL::timestamptz; RETURN;
    END IF;
    INSERT INTO friendships (id, user_low_id, user_high_id, source_request_id)
      VALUES (p_friendship_id, least(r.requester_id, r.recipient_id), greatest(r.requester_id, r.recipient_id), r.id);
  END IF;
  UPDATE friend_requests fr SET status = p_status, updated_at = clock_timestamp() WHERE fr.id = r.id RETURNING fr.* INTO r;  -- :174-180
  RETURN QUERY SELECT 'ok'::text, r.id, r.requester_id, r.recipient_id, r.status, r.created_at, r.updated_at;
END $$;

-- ログインのセッション作成（S04-cc。session.rs の create_login_session_tx と同じ3文を同じ順で、1往復の自動コミット）。code：ok / not_found
CREATE OR REPLACE FUNCTION isureal_create_login_session(
  p_user_id text, p_session_id text, p_token_hash text)
RETURNS TABLE(o_code text, o_user_id varchar, o_token_hash text, o_created_at timestamptz)
LANGUAGE plpgsql AS $$
DECLARE
  v_found text;
BEGIN
  SELECT u.id INTO v_found FROM users u WHERE u.id = p_user_id AND u.status = 'active' FOR NO KEY UPDATE;
  IF NOT FOUND THEN
    RETURN QUERY SELECT 'not_found'::text, NULL::varchar, NULL::text, NULL::timestamptz; RETURN;
  END IF;
  UPDATE login_sessions s SET active = false, invalidated_at = clock_timestamp(), reason = 'replaced'
    WHERE s.user_id = p_user_id AND s.active = true;
  RETURN QUERY
    INSERT INTO login_sessions AS s (id, user_id, token_hash) VALUES (p_session_id, p_user_id, p_token_hash)
    RETURNING 'ok'::text, s.user_id, s.token_hash, s.created_at;
END $$;

-- impl02 post-tx：状態の持ち主の投稿の書き込みを1往復の自動コミットにする。insert_post_ordered_by_owner の
-- 「利用者行の FOR NO KEY UPDATE → その日付の件数 → INSERT posts → COMMIT」と同じ順・同じ条件。
-- PL/pgSQL の文は文ごとに新しいスナップショットを取るので、件数は行ロックの後にコミット済みの投稿を数える。
-- 呼び出し側は地域の門（読み）の下で呼ぶので、期間の開始のコミットと重ならない（期間 ID・日付は門の下で決めたもの）。
-- o_code：ok / slot（投稿済み・削除2回）/ region（地域が変わった、返した地域でやり直す）/
-- busy（利用者行が他の書き込みでロック中。門の下でロックを待つと、開始（地域ロック→門の書き）と退会（行ロック→地域ロック）
-- との循環になるため待たない。呼び出し側が門を放してから待つ）。利用者が無い・退会済みは0行。
CREATE OR REPLACE FUNCTION isureal_insert_post_owner(
  p_user_id text, p_region text, p_window_id text, p_local_date date,
  p_post_id text, p_image_id text, p_caption text, p_visibility text,
  p_location_kind text, p_latitude numeric, p_longitude numeric, p_locality text,
  p_posted_at timestamptz)
RETURNS TABLE(o_code text, o_active bigint, o_deleted bigint,
  id varchar, username varchar, secret_key_hash text, display_name text, bio text,
  profile_image_id varchar, region text, account_type text, status text)
LANGUAGE plpgsql AS $$
#variable_conflict use_column
DECLARE
  u users%ROWTYPE;
  v_active bigint;
  v_deleted bigint;
  v_code text;
BEGIN
  SELECT * INTO u FROM users WHERE users.id = p_user_id FOR NO KEY UPDATE SKIP LOCKED;
  IF NOT FOUND THEN
    RETURN QUERY SELECT 'busy'::text, NULL::bigint, NULL::bigint, w.id, w.username, w.secret_key_hash, w.display_name,
      w.bio, w.profile_image_id, w.region, w.account_type, w.status
      FROM users w WHERE w.id = p_user_id AND w.status = 'active';
    RETURN;
  END IF;
  IF u.status <> 'active' THEN
    RETURN;
  END IF;
  IF u.region <> p_region THEN
    v_code := 'region';
  ELSE
    SELECT count(*) FILTER (WHERE p.deleted_at IS NULL), count(*) FILTER (WHERE p.deleted_at IS NOT NULL)
      INTO v_active, v_deleted
      FROM posts p JOIN posting_windows pw ON pw.id = p.posting_window_id
      WHERE p.author_id = p_user_id AND pw.local_date = p_local_date;
    IF v_active <> 0 OR v_deleted >= 2 THEN
      v_code := 'slot';
    ELSE
      INSERT INTO posts (id, author_id, posting_window_id, image_id, caption, visibility,
                         location_kind, latitude, longitude, locality, posted_at)
      VALUES (p_post_id, p_user_id, p_window_id, p_image_id, p_caption, p_visibility,
              p_location_kind, p_latitude, p_longitude, p_locality, p_posted_at);
      v_code := 'ok';
    END IF;
  END IF;
  RETURN QUERY SELECT v_code, v_active, v_deleted, u.id, u.username, u.secret_key_hash, u.display_name,
    u.bio, u.profile_image_id, u.region, u.account_type, u.status;
END $$;

-- 延長戦 F2：RealMoji の投稿を関数 1 往復に（realmoji_api.rs の replace_real_moji_handler と同じ順・同じロック）。
-- 従来は BEGIN→利用者 2 人の行ロック→閲覧可否→UPDATE replaced_at→INSERT RETURNING→COMMIT の約 8 往復で、その間ずっと
-- 2 人の行ロックと接続を持っていた。ロックは begin_interaction_tx と同じ（id の昇順。actor は FOR NO KEY UPDATE、相手は FOR SHARE）、
-- 閲覧可否は post_permissions の SQL と同じ判定。code：ok / not_found（利用者が無効）/ forbidden（投稿が無い・自分の投稿・閲覧不可）
CREATE OR REPLACE FUNCTION isureal_replace_realmoji(
  p_actor text, p_post_id text, p_realmoji_id text, p_image_id text, p_reaction_type text)
RETURNS TABLE(o_code text, o_id varchar, o_post_id varchar, o_reactor_id varchar, o_image_id varchar,
              o_reaction_type text, o_created_at timestamptz, o_replaced_at timestamptz, o_deleted_at timestamptz)
LANGUAGE plpgsql AS $$
DECLARE
  v_author text;
  v_found text;
  v_id text;
  v_can_view boolean;
  r realmojis%ROWTYPE;
BEGIN
  SELECT p.author_id INTO v_author FROM posts p WHERE p.id = p_post_id AND p.deleted_at IS NULL;
  IF NOT FOUND OR v_author = p_actor OR v_author IS NULL THEN
    RETURN QUERY SELECT 'forbidden'::text, NULL::varchar, NULL::varchar, NULL::varchar, NULL::varchar, NULL::text, NULL::timestamptz, NULL::timestamptz, NULL::timestamptz; RETURN;
  END IF;
  -- begin_interaction_tx：id の昇順に、actor は FOR NO KEY UPDATE、相手は FOR SHARE
  FOREACH v_id IN ARRAY ARRAY[least(p_actor, v_author), greatest(p_actor, v_author)] LOOP
    IF v_id = p_actor THEN
      SELECT u.id INTO v_found FROM users u WHERE u.id = v_id AND u.status = 'active' FOR NO KEY UPDATE;
    ELSE
      SELECT u.id INTO v_found FROM users u WHERE u.id = v_id AND u.status = 'active' FOR SHARE;
    END IF;
    IF NOT FOUND THEN
      RETURN QUERY SELECT 'not_found'::text, NULL::varchar, NULL::varchar, NULL::varchar, NULL::varchar, NULL::text, NULL::timestamptz, NULL::timestamptz, NULL::timestamptz; RETURN;
    END IF;
  END LOOP;
  -- post_permissions と同じ判定（own_post は上で除いた）を 1 文で。投稿・期間・作者が無ければ行が無く forbidden
  SELECT w.ended_at IS NULL
    AND EXISTS (
      SELECT 1 FROM posts mine
      JOIN posting_windows posted ON posted.id = mine.posting_window_id
      JOIN users viewer ON viewer.id = p_actor
      JOIN posting_windows current ON current.region = viewer.region AND current.ended_at IS NULL
                                  AND current.local_date = posted.local_date
      WHERE mine.author_id = p_actor AND mine.deleted_at IS NULL)
    AND NOT EXISTS (
      SELECT 1 FROM block_relations b
      WHERE (b.blocker_id = p_actor AND b.blocked_id = v_author) OR (b.blocker_id = v_author AND b.blocked_id = p_actor))
    AND CASE p.visibility
      WHEN 'public' THEN true
      WHEN 'friends' THEN EXISTS (
        SELECT 1 FROM friendships f WHERE f.user_low_id = least(p_actor, v_author) AND f.user_high_id = greatest(p_actor, v_author))
      WHEN 'friends_of_friends' THEN EXISTS (
        SELECT 1 FROM friendships f WHERE f.user_low_id = least(p_actor, v_author) AND f.user_high_id = greatest(p_actor, v_author))
        OR EXISTS (
          -- 友達の友達：actor の友達 f と作者の間の辺を主キーで引く（OR の結合をやめ、両向きを UNION ALL）
          SELECT 1 FROM (
            SELECT user_high_id AS id FROM friendships WHERE user_low_id = p_actor
            UNION ALL
            SELECT user_low_id AS id FROM friendships WHERE user_high_id = p_actor) fr
          JOIN friendships edge ON edge.user_low_id = least(fr.id, v_author) AND edge.user_high_id = greatest(fr.id, v_author))
      ELSE false END
    INTO v_can_view
    FROM posts p JOIN posting_windows w ON w.id = p.posting_window_id
    JOIN users author ON author.id = p.author_id AND author.status = 'active'
    WHERE p.id = p_post_id AND p.deleted_at IS NULL;
  IF NOT FOUND OR NOT COALESCE(v_can_view, false) THEN
    RETURN QUERY SELECT 'forbidden'::text, NULL::varchar, NULL::varchar, NULL::varchar, NULL::varchar, NULL::text, NULL::timestamptz, NULL::timestamptz, NULL::timestamptz; RETURN;
  END IF;
  UPDATE realmojis rm SET replaced_at = clock_timestamp()
    WHERE rm.post_id = p_post_id AND rm.reactor_id = p_actor AND rm.replaced_at IS NULL AND rm.deleted_at IS NULL;
  INSERT INTO realmojis (id, post_id, reactor_id, image_id, reaction_type, created_at)
    VALUES (p_realmoji_id, p_post_id, p_actor, p_image_id, p_reaction_type, clock_timestamp()) RETURNING * INTO r;
  RETURN QUERY SELECT 'ok'::text, r.id, r.post_id, r.reactor_id, r.image_id, r.reaction_type, r.created_at, r.replaced_at, r.deleted_at;
END $$;

-- 延長戦 F3：コメントの作成と、コメント・RealMoji の削除を関数 1 往復に（comment_api.rs・realmoji_api.rs と同じ順・同じロック）。
-- 作成：id の昇順に actor FOR NO KEY UPDATE・投稿者 FOR SHARE（自分の投稿なら actor だけ）→ post_permissions と同じ can_comment → INSERT RETURNING。
-- code：ok / not_found（利用者の行が無い）/ forbidden（投稿が無い・コメント不可）
CREATE OR REPLACE FUNCTION isureal_create_comment(p_actor text, p_post_id text, p_comment_id text, p_body text)
RETURNS TABLE(o_code text, o_id varchar, o_post_id varchar, o_author_id varchar, o_body text, o_created_at timestamptz, o_deleted_at timestamptz)
LANGUAGE plpgsql AS $$
DECLARE
  v_author text;
  v_own boolean;
  v_found text;
  v_id text;
  v_can_comment boolean;
  c comments%ROWTYPE;
BEGIN
  SELECT p.author_id INTO v_author FROM posts p WHERE p.id = p_post_id AND p.deleted_at IS NULL;
  IF NOT FOUND OR v_author IS NULL THEN
    RETURN QUERY SELECT 'forbidden'::text, NULL::varchar, NULL::varchar, NULL::varchar, NULL::text, NULL::timestamptz, NULL::timestamptz; RETURN;
  END IF;
  v_own := (v_author = p_actor);
  FOREACH v_id IN ARRAY (CASE WHEN v_own THEN ARRAY[p_actor] ELSE ARRAY[least(p_actor, v_author), greatest(p_actor, v_author)] END) LOOP
    IF v_id = p_actor THEN
      SELECT u.id INTO v_found FROM users u WHERE u.id = v_id FOR NO KEY UPDATE;
    ELSE
      SELECT u.id INTO v_found FROM users u WHERE u.id = v_id FOR SHARE;
    END IF;
    IF NOT FOUND THEN
      RETURN QUERY SELECT 'not_found'::text, NULL::varchar, NULL::varchar, NULL::varchar, NULL::text, NULL::timestamptz, NULL::timestamptz; RETURN;
    END IF;
  END LOOP;
  -- can_view と can_comment を 1 文で。閲覧できて、かつ（自分の投稿は本日投稿済み／他人の投稿は公開か直接の友達）のときだけコメントできる。
  -- 友達の友達（閲覧だけを許す）は、コメントには直接の友達か公開が要るので結果に影響せず、引かない
  SELECT w.ended_at IS NULL
    AND EXISTS (
      SELECT 1 FROM posts mine
      JOIN posting_windows posted ON posted.id = mine.posting_window_id
      JOIN users viewer ON viewer.id = p_actor
      JOIN posting_windows current ON current.region = viewer.region AND current.ended_at IS NULL
                                  AND current.local_date = posted.local_date
      WHERE mine.author_id = p_actor AND mine.deleted_at IS NULL)
    AND (v_own OR (
      NOT EXISTS (
        SELECT 1 FROM block_relations b
        WHERE (b.blocker_id = p_actor AND b.blocked_id = v_author) OR (b.blocker_id = v_author AND b.blocked_id = p_actor))
      AND (p.visibility = 'public' OR (p.visibility IN ('friends', 'friends_of_friends') AND EXISTS (
        SELECT 1 FROM friendships f WHERE f.user_low_id = least(p_actor, v_author) AND f.user_high_id = greatest(p_actor, v_author))))))
    INTO v_can_comment
    FROM posts p JOIN posting_windows w ON w.id = p.posting_window_id
    JOIN users author ON author.id = p.author_id AND author.status = 'active'
    JOIN users viewer ON viewer.id = p_actor AND viewer.status = 'active'
    WHERE p.id = p_post_id AND p.deleted_at IS NULL;
  IF NOT FOUND OR NOT COALESCE(v_can_comment, false) THEN
    RETURN QUERY SELECT 'forbidden'::text, NULL::varchar, NULL::varchar, NULL::varchar, NULL::text, NULL::timestamptz, NULL::timestamptz; RETURN;
  END IF;
  INSERT INTO comments (id, post_id, author_id, body, created_at)
    VALUES (p_comment_id, p_post_id, p_actor, p_body, clock_timestamp()) RETURNING * INTO c;
  RETURN QUERY SELECT 'ok'::text, c.id, c.post_id, c.author_id, c.body, c.created_at, c.deleted_at;
END $$;

-- 削除：actor の行を FOR NO KEY UPDATE → 対象の行を FOR UPDATE → 本人（コメントの作者・反応した人）か投稿者だけ → deleted_at。
-- code：ok / not_found / forbidden。o_post_id は呼び出し側の refresh_engagement 用
CREATE OR REPLACE FUNCTION isureal_delete_comment(p_actor text, p_comment_id text)
RETURNS TABLE(o_code text, o_post_id varchar)
LANGUAGE plpgsql AS $$
DECLARE
  v_found text;
  v_author text;
  v_post_author text;
  v_post_id text;
BEGIN
  SELECT u.id INTO v_found FROM users u WHERE u.id = p_actor FOR NO KEY UPDATE;
  IF NOT FOUND THEN RETURN QUERY SELECT 'not_found'::text, NULL::varchar; RETURN; END IF;
  SELECT c.author_id, p.author_id, c.post_id INTO v_author, v_post_author, v_post_id
    FROM comments c JOIN posts p ON p.id = c.post_id WHERE c.id = p_comment_id AND c.deleted_at IS NULL FOR UPDATE OF c;
  IF NOT FOUND THEN RETURN QUERY SELECT 'not_found'::text, NULL::varchar; RETURN; END IF;
  IF p_actor <> v_author AND p_actor <> v_post_author THEN RETURN QUERY SELECT 'forbidden'::text, NULL::varchar; RETURN; END IF;
  UPDATE comments c SET deleted_at = clock_timestamp() WHERE c.id = p_comment_id;
  RETURN QUERY SELECT 'ok'::text, v_post_id::varchar;
END $$;

CREATE OR REPLACE FUNCTION isureal_delete_realmoji(p_actor text, p_realmoji_id text)
RETURNS TABLE(o_code text, o_post_id varchar)
LANGUAGE plpgsql AS $$
DECLARE
  v_found text;
  v_reactor text;
  v_post_author text;
  v_post_id text;
BEGIN
  SELECT u.id INTO v_found FROM users u WHERE u.id = p_actor FOR NO KEY UPDATE;
  IF NOT FOUND THEN RETURN QUERY SELECT 'not_found'::text, NULL::varchar; RETURN; END IF;
  SELECT r.reactor_id, p.author_id, r.post_id INTO v_reactor, v_post_author, v_post_id
    FROM realmojis r JOIN posts p ON p.id = r.post_id WHERE r.id = p_realmoji_id AND r.deleted_at IS NULL FOR UPDATE OF r;
  IF NOT FOUND THEN RETURN QUERY SELECT 'not_found'::text, NULL::varchar; RETURN; END IF;
  IF p_actor <> v_reactor AND p_actor <> v_post_author THEN RETURN QUERY SELECT 'forbidden'::text, NULL::varchar; RETURN; END IF;
  UPDATE realmojis r SET deleted_at = clock_timestamp() WHERE r.id = p_realmoji_id;
  RETURN QUERY SELECT 'ok'::text, v_post_id::varchar;
END $$;

-- 延長戦 F5（Y1 の残り）：プロフィール画像の設定・削除を関数 1 往復に（profile_image_api.rs と同じ順・同じロック）。
-- 設定：利用者の行を FOR NO KEY UPDATE → profile_image_id を置き換え → 古い本体の行を消す。code：ok / not_found。o_old_id は古い画像 ID（無ければ NULL）
CREATE OR REPLACE FUNCTION isureal_set_profile_image(p_user text, p_image_id text)
RETURNS TABLE(o_code text, o_old_id varchar)
LANGUAGE plpgsql AS $$
DECLARE
  v_old text;
  v_found text;
BEGIN
  SELECT u.id, u.profile_image_id INTO v_found, v_old FROM users u WHERE u.id = p_user FOR NO KEY UPDATE;
  IF NOT FOUND THEN RETURN QUERY SELECT 'not_found'::text, NULL::varchar; RETURN; END IF;
  UPDATE users u SET profile_image_id = p_image_id, updated_at = clock_timestamp() WHERE u.id = p_user;
  IF v_old IS NOT NULL THEN
    DELETE FROM image_objects i WHERE i.id = v_old;
  END IF;
  RETURN QUERY SELECT 'ok'::text, v_old::varchar;
END $$;

-- 削除：利用者の行を FOR NO KEY UPDATE → 無ければ not_found（画像が無いときも従来どおり not_found）→ NULL にして本体の行を消す
CREATE OR REPLACE FUNCTION isureal_delete_profile_image(p_user text)
RETURNS TABLE(o_code text, o_old_id varchar)
LANGUAGE plpgsql AS $$
DECLARE
  v_old text;
  v_found text;
BEGIN
  SELECT u.id, u.profile_image_id INTO v_found, v_old FROM users u WHERE u.id = p_user FOR NO KEY UPDATE;
  IF NOT FOUND OR v_old IS NULL THEN RETURN QUERY SELECT 'not_found'::text, NULL::varchar; RETURN; END IF;
  UPDATE users u SET profile_image_id = NULL, updated_at = clock_timestamp() WHERE u.id = p_user;
  DELETE FROM image_objects i WHERE i.id = v_old;
  RETURN QUERY SELECT 'ok'::text, v_old::varchar;
END $$;

-- 延長戦 F6：フォロー・解除を関数 1 往復に（relationship_api.rs の follow_handler／unfollow_handler と同じ順・同じロック）。
-- begin_relationship_tx：組の勧告ロック → 2 人の行を id 昇順に FOR SHARE（active でなければ not_found）。
-- フォロー：相手が certified_public でない／ブロック／フォロー済み → conflict。解除：行が無ければ conflict。code：ok / not_found / conflict
CREATE OR REPLACE FUNCTION isureal_follow(p_actor text, p_target text, p_follow_id text)
RETURNS TABLE(o_code text)
LANGUAGE plpgsql AS $$
DECLARE
  v_low text := least(p_actor, p_target);
  v_high text := greatest(p_actor, p_target);
  v_found text;
  v_type text;
BEGIN
  PERFORM pg_advisory_xact_lock(hashtext(v_low), hashtext(v_high));
  SELECT u.id INTO v_found FROM users u WHERE u.id = v_low AND u.status = 'active' FOR SHARE;
  IF NOT FOUND THEN RETURN QUERY SELECT 'not_found'::text; RETURN; END IF;
  SELECT u.id INTO v_found FROM users u WHERE u.id = v_high AND u.status = 'active' FOR SHARE;
  IF NOT FOUND THEN RETURN QUERY SELECT 'not_found'::text; RETURN; END IF;
  SELECT u.account_type INTO v_type FROM users u WHERE u.id = p_target;
  IF NOT FOUND THEN RETURN QUERY SELECT 'not_found'::text; RETURN; END IF;
  IF v_type <> 'certified_public' THEN RETURN QUERY SELECT 'conflict'::text; RETURN; END IF;
  IF EXISTS(SELECT 1 FROM block_relations b WHERE (b.blocker_id = p_actor AND b.blocked_id = p_target) OR (b.blocker_id = p_target AND b.blocked_id = p_actor)) THEN
    RETURN QUERY SELECT 'conflict'::text; RETURN;
  END IF;
  IF EXISTS(SELECT 1 FROM follows f WHERE f.follower_id = p_actor AND f.followee_id = p_target) THEN
    RETURN QUERY SELECT 'conflict'::text; RETURN;
  END IF;
  INSERT INTO follows (id, follower_id, followee_id) VALUES (p_follow_id, p_actor, p_target);
  RETURN QUERY SELECT 'ok'::text;
END $$;

CREATE OR REPLACE FUNCTION isureal_unfollow(p_actor text, p_target text)
RETURNS TABLE(o_code text)
LANGUAGE plpgsql AS $$
DECLARE
  v_low text := least(p_actor, p_target);
  v_high text := greatest(p_actor, p_target);
  v_found text;
  v_rows integer;
BEGIN
  PERFORM pg_advisory_xact_lock(hashtext(v_low), hashtext(v_high));
  SELECT u.id INTO v_found FROM users u WHERE u.id = v_low AND u.status = 'active' FOR SHARE;
  IF NOT FOUND THEN RETURN QUERY SELECT 'not_found'::text; RETURN; END IF;
  SELECT u.id INTO v_found FROM users u WHERE u.id = v_high AND u.status = 'active' FOR SHARE;
  IF NOT FOUND THEN RETURN QUERY SELECT 'not_found'::text; RETURN; END IF;
  DELETE FROM follows f WHERE f.follower_id = p_actor AND f.followee_id = p_target;
  GET DIAGNOSTICS v_rows = ROW_COUNT;
  IF v_rows = 0 THEN RETURN QUERY SELECT 'conflict'::text; RETURN; END IF;
  RETURN QUERY SELECT 'ok'::text;
END $$;

-- 延長戦 E285（asia2 の users の膨張）：users は 5,758 行なのに heap 59MB・索引 21MB になっていた（10.8KB/行。走行ごとの
-- UPDATE の死に行が、X2 で上げた autovacuum のしきい値（10 万行）に届かず残る）。E284 の VACUUM FULL で 1.5MB に戻した。
-- 小さい表なので表ごとにしきい値を下げ、autovacuum に数十 ms で片づけさせる（走行中に走っても害は無い）。冪等
ALTER TABLE users SET (autovacuum_vacuum_scale_factor = 0.02, autovacuum_vacuum_threshold = 100,
                       autovacuum_analyze_scale_factor = 0.05, autovacuum_analyze_threshold = 100);

-- 延長戦 E864：関数の中の文は plan_cache_mode=auto だと接続ごとに最初の5回を都度計画する（接続約110本×5回）。
-- 計画の作成だけで1走行10秒超（RealMoji の閲覧可否 1回6.2ms など）なので、重い関数は汎用の計画に固定する。
-- 上の CREATE OR REPLACE が毎回 SET を消すので、この ALTER は末尾に置く。撤回はこの節を消して 002 を再適用（冪等）
ALTER FUNCTION isureal_replace_realmoji(text, text, text, text, text) SET plan_cache_mode = force_generic_plan;
ALTER FUNCTION isureal_create_comment(text, text, text, text) SET plan_cache_mode = force_generic_plan;
ALTER FUNCTION isureal_insert_post_owner(text, text, text, date, text, text, text, text, text, numeric, numeric, text, timestamptz) SET plan_cache_mode = force_generic_plan;
ALTER FUNCTION isureal_create_friend_request(text, text, text, text) SET plan_cache_mode = force_generic_plan;
ALTER FUNCTION isureal_transition_friend_request(text, text, text, text) SET plan_cache_mode = force_generic_plan;
ALTER FUNCTION isureal_follow(text, text, text) SET plan_cache_mode = force_generic_plan;

-- E872（main、PG18 の NOT ENFORCED）：外部キーの確認を止める。pg_stat_statements では全外部キーの確認が 1 行に束ねられ
-- 1 走行 約 6.4 万回（実行 4〜5 秒、大半は users）、確認のたびに参照先の行へ FOR KEY SHARE を掛け、WAL の Heap/LOCK
-- （E869 の区間で 5.3 万件）と利用者の行のページの取り合いの元になる。整合の根拠：外部キーはすべて ON DELETE RESTRICT で
-- 連鎖削除は無い。走行中に親（users・posts・posting_windows）は物理的に消えない（退会・削除は status・deleted_at）。
-- 子を入れる関数・Rust の経路は親の存在と有効を自分で確かめてから入れる（begin_relationship_tx・各 PL/pgSQL 関数）。
-- 初期化（reset.sql）は子→親の順に明示的に消す。アプリは外部キー違反（23503）に頼っていない（grep で 0 件）。
-- 強制中の制約だけを対象にするので、初期化のたびに流しても 2 回目からは何もしない。administrator_sessions は対象外。
-- 撤回：下の DO の NOT ENFORCED を ENFORCED に、条件の conenforced を NOT conenforced にして deploy sql（既存の行を検査するので
-- 走行と重ねない）。
DO $$
DECLARE r record;
BEGIN
  FOR r IN
    SELECT conrelid::regclass AS tbl, conname
    FROM pg_constraint
    WHERE contype = 'f' AND conenforced AND coninhcount = 0
      AND conrelid::regclass::text IN ('friendships', 'follows', 'block_relations', 'posts', 'friend_requests',
                                       'realmojis', 'comments', 'notifications', 'image_objects', 'login_sessions')
  LOOP
    EXECUTE format('ALTER TABLE %s ALTER CONSTRAINT %I NOT ENFORCED', r.tbl, r.conname);
  END LOOP;
END $$;

-- W4（main 依頼）：接続ごとの関数の初回（PL/pgSQL の読み込みと文の計画）は友達申請 3.5ms・RealMoji 7.9ms・コメント 4.2ms で、
-- 温まった後は 0.2〜0.4ms。アプリが初期化の後に全プールの接続で 1 回ずつ呼び、山の前に払わせる（ISUREAL_PG_WARMUP=1）。
-- 仮の地域・利用者・投稿で各関数の全経路を通し、最後に例外で全て取り消す（計画のキャッシュは接続に残り、書き込みは残らない）。
-- ID・地域はすべて呼び出しごとの乱数なので、同時に何本で呼んでも一意制約や行ロックで待ち合わない。戻り値：'ok'、または失敗した段階
CREATE OR REPLACE FUNCTION isureal_warmup() RETURNS text
LANGUAGE plpgsql AS $$
DECLARE
  v_region text := 'warmup-' || gen_random_uuid()::text;
  v_a text := gen_random_uuid()::text;
  v_b text := gen_random_uuid()::text;
  v_c text := gen_random_uuid()::text;
  v_window text := gen_random_uuid()::text;
  v_post_a text := gen_random_uuid()::text;
  v_post_b text := gen_random_uuid()::text;
  v_img1 text := gen_random_uuid()::text;
  v_img2 text := gen_random_uuid()::text;
  v_realmoji text := gen_random_uuid()::text;
  v_comment text := gen_random_uuid()::text;
  v_request text := gen_random_uuid()::text;
  v_today date := (now() AT TIME ZONE 'UTC')::date;
  v_code text;
  v_request_id text;
BEGIN
  BEGIN
    INSERT INTO users (id, username, secret_key_hash, display_name, region, account_type)
      VALUES (v_a, v_a, 'w', 'w', v_region, 'regular'),
             (v_b, v_b, 'w', 'w', v_region, 'regular'),
             (v_c, v_c, 'w', 'w', v_region, 'certified_public');
    INSERT INTO posting_windows (id, region, local_date, starts_at, on_time_deadline)
      VALUES (v_window, v_region, v_today, now(), now() + interval '10 minutes');
    INSERT INTO image_objects (id, owner_user_id, data, media_type) VALUES (v_img1, v_a, ''::bytea, 'image/jpeg'), (v_img2, v_a, ''::bytea, 'image/jpeg');

    SELECT o_code INTO v_code FROM isureal_create_login_session(v_a, gen_random_uuid()::text, 'w');
    IF v_code IS DISTINCT FROM 'ok' THEN RAISE EXCEPTION 'login_session:%', v_code; END IF;
    SELECT o_code INTO v_code FROM isureal_create_login_session(v_a, gen_random_uuid()::text, 'w');
    IF v_code IS DISTINCT FROM 'ok' THEN RAISE EXCEPTION 'login_session2:%', v_code; END IF;

    SELECT o_code, o_id INTO v_code, v_request_id FROM isureal_create_friend_request(v_a, v_b, v_request, gen_random_uuid()::text);
    IF v_code IS DISTINCT FROM 'ok' THEN RAISE EXCEPTION 'friend_request:%', v_code; END IF;
    SELECT o_code INTO v_code FROM isureal_transition_friend_request(v_b, v_request_id, 'accepted', gen_random_uuid()::text);
    IF v_code IS DISTINCT FROM 'ok' THEN RAISE EXCEPTION 'friend_transition:%', v_code; END IF;
    SELECT o_code INTO v_code FROM isureal_create_friend_request(v_c, v_a, gen_random_uuid()::text, gen_random_uuid()::text);
    IF v_code IS DISTINCT FROM 'ok' THEN RAISE EXCEPTION 'friend_request2:%', v_code; END IF;
    SELECT o_code INTO v_code FROM isureal_create_friend_request(v_a, v_c, gen_random_uuid()::text, gen_random_uuid()::text);
    IF v_code IS DISTINCT FROM 'ok' THEN RAISE EXCEPTION 'friend_request_accept:%', v_code; END IF;

    SELECT o_code INTO v_code FROM isureal_insert_post_owner(v_a, v_region, v_window, v_today, v_post_a, v_img1, 'w', 'public', 'none', NULL, NULL, NULL, now());
    IF v_code IS DISTINCT FROM 'ok' THEN RAISE EXCEPTION 'post_a:%', v_code; END IF;
    SELECT o_code INTO v_code FROM isureal_insert_post_owner(v_b, v_region, v_window, v_today, v_post_b, v_img2, 'w', 'friends_of_friends', 'none', NULL, NULL, NULL, now());
    IF v_code IS DISTINCT FROM 'ok' THEN RAISE EXCEPTION 'post_b:%', v_code; END IF;

    SELECT o_code INTO v_code FROM isureal_replace_realmoji(v_a, v_post_b, gen_random_uuid()::text, gen_random_uuid()::text, 'w');
    IF v_code IS DISTINCT FROM 'ok' THEN RAISE EXCEPTION 'realmoji:%', v_code; END IF;
    SELECT o_code INTO v_code FROM isureal_replace_realmoji(v_a, v_post_b, v_realmoji, gen_random_uuid()::text, 'w');
    IF v_code IS DISTINCT FROM 'ok' THEN RAISE EXCEPTION 'realmoji_replace:%', v_code; END IF;
    SELECT o_code INTO v_code FROM isureal_create_comment(v_a, v_post_b, v_comment, 'w');
    IF v_code IS DISTINCT FROM 'ok' THEN RAISE EXCEPTION 'comment:%', v_code; END IF;
    SELECT o_code INTO v_code FROM isureal_delete_comment(v_a, v_comment);
    IF v_code IS DISTINCT FROM 'ok' THEN RAISE EXCEPTION 'comment_delete:%', v_code; END IF;
    SELECT o_code INTO v_code FROM isureal_delete_realmoji(v_a, v_realmoji);
    IF v_code IS DISTINCT FROM 'ok' THEN RAISE EXCEPTION 'realmoji_delete:%', v_code; END IF;

    SELECT o_code INTO v_code FROM isureal_set_profile_image(v_a, v_img1);
    IF v_code IS DISTINCT FROM 'ok' THEN RAISE EXCEPTION 'profile_set:%', v_code; END IF;
    SELECT o_code INTO v_code FROM isureal_set_profile_image(v_a, v_img2);
    IF v_code IS DISTINCT FROM 'ok' THEN RAISE EXCEPTION 'profile_set2:%', v_code; END IF;
    SELECT o_code INTO v_code FROM isureal_delete_profile_image(v_a);
    IF v_code IS DISTINCT FROM 'ok' THEN RAISE EXCEPTION 'profile_delete:%', v_code; END IF;

    SELECT o_code INTO v_code FROM isureal_follow(v_b, v_c, gen_random_uuid()::text);
    IF v_code IS DISTINCT FROM 'ok' THEN RAISE EXCEPTION 'follow:%', v_code; END IF;
    SELECT o_code INTO v_code FROM isureal_unfollow(v_b, v_c);
    IF v_code IS DISTINCT FROM 'ok' THEN RAISE EXCEPTION 'unfollow:%', v_code; END IF;

    RAISE EXCEPTION USING ERRCODE = 'P0W01', MESSAGE = 'isureal_warmup rollback';
  EXCEPTION
    WHEN SQLSTATE 'P0W01' THEN
      RETURN 'ok';
    WHEN OTHERS THEN
      RETURN 'failed:' || SQLERRM;
  END;
END $$;
