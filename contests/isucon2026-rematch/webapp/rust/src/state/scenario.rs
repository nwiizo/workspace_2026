// ccarch-N6 の差分テスト：同じシナリオを持ち主なし（SCENARIO_OWNER=0）とあり（=1）で別々に実行し、
// 正規化した応答の記録（SCENARIO_OUT）を diff で比べる。プロセス共通の持ち主を使うので単独で実行する：
//   SCENARIO_DATABASE_URL=… SCENARIO_OWNER=0 SCENARIO_OUT=/tmp/a.txt cargo test --lib scenario_transcript -- --ignored
//   SCENARIO_DATABASE_URL=… SCENARIO_OWNER=1 SCENARIO_OUT=/tmp/b.txt cargo test --lib scenario_transcript -- --ignored
//   diff /tmp/a.txt /tmp/b.txt
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use regex::Regex;
use sha2::{Digest, Sha256};
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;

use crate::api_error::Error;
use crate::config::Config;

static UUID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}").unwrap()
});
static TIME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:\d{2})").unwrap()
});
static QUERY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"exp=\d+&sig=[A-Za-z0-9_-]+").unwrap());

struct Transcript {
    ids: HashMap<String, usize>,
    lines: Vec<String>,
}

impl Transcript {
    fn normalize(&mut self, text: &str) -> String {
        let text = QUERY.replace_all(text, "exp=E&sig=S").into_owned();
        let text = TIME.replace_all(&text, "T").into_owned();
        let mut out = String::new();
        let mut last = 0;
        for found in UUID.find_iter(&text) {
            out.push_str(&text[last..found.start()]);
            let next = self.ids.len();
            let n = *self.ids.entry(found.as_str().to_owned()).or_insert(next);
            out.push_str(&format!("U{n}"));
            last = found.end();
        }
        out.push_str(&text[last..]);
        out
    }
}

struct Client {
    routers: HashMap<&'static str, Router>,
    transcript: Mutex<Transcript>,
}

impl Client {
    async fn send(
        &self,
        label: &str,
        region: &str,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<(String, Vec<u8>)>,
    ) -> (u16, serde_json::Value, Vec<u8>) {
        let mut request = Request::builder().method(method).uri(path);
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let body = match body {
            Some((content_type, bytes)) => {
                request = request.header("content-type", content_type);
                Body::from(bytes)
            }
            None => Body::empty(),
        };
        let response = self.routers[region]
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status().as_u16();
        let accel = response
            .headers()
            .get("x-accel-redirect")
            .map(|v| v.to_str().unwrap().to_owned());
        let bytes = http_body_util::BodyExt::collect(response.into_body())
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        let json = serde_json::from_slice::<serde_json::Value>(&bytes).unwrap_or_default();
        let shown = match (&accel, json.is_null()) {
            (Some(uri), _) => format!("accel {uri}"),
            (None, false) => {
                let mut value = json.clone();
                if let Some(secret) = value.get_mut("secretKey") {
                    *secret = serde_json::json!("SECRET");
                }
                if let Some(token) = value.get_mut("token") {
                    *token = serde_json::json!("TOKEN");
                }
                value.to_string()
            }
            (None, true) => format!("{} bytes", bytes.len()),
        };
        let mut transcript = self.transcript.lock().unwrap();
        let line = transcript.normalize(&format!(
            "{label} {region} {method} {path} -> {status} {shown}"
        ));
        transcript.lines.push(line);
        (status, json, bytes)
    }

    async fn json(
        &self,
        label: &str,
        region: &str,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<serde_json::Value>,
    ) -> (u16, serde_json::Value) {
        let body = body.map(|b| ("application/json".to_owned(), b.to_string().into_bytes()));
        let (status, json, _) = self.send(label, region, method, path, token, body).await;
        (status, json)
    }

    async fn multipart(
        &self,
        label: &str,
        region: &str,
        path: &str,
        token: &str,
        fields: &[(&str, &str)],
    ) -> (u16, serde_json::Value) {
        let boundary = "scenario-boundary";
        let mut body = Vec::new();
        for (name, value) in fields {
            body.extend(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes());
        }
        body.extend(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"a.jpg\"\r\nContent-Type: image/jpeg\r\n\r\n").as_bytes());
        body.extend(include_bytes!("tiny.jpg"));
        body.extend(format!("\r\n--{boundary}--\r\n").as_bytes());
        let content_type = format!("multipart/form-data; boundary={boundary}");
        let (status, json, _) = self
            .send(
                label,
                region,
                "POST",
                path,
                Some(token),
                Some((content_type, body)),
            )
            .await;
        (status, json)
    }
}

fn image_path(url: &serde_json::Value) -> String {
    let url = url.as_str().unwrap();
    url.find("/api/images/")
        .map(|i| url[i..].to_owned())
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "differential scenario; set SCENARIO_DATABASE_URL, SCENARIO_OWNER and SCENARIO_OUT and run alone"]
async fn scenario_transcript() -> Result<(), Error> {
    let url = std::env::var("SCENARIO_DATABASE_URL").map_err(anyhow::Error::from)?;
    let owner = std::env::var("SCENARIO_OWNER").unwrap_or_default() == "1";
    let out = std::env::var("SCENARIO_OUT").map_err(anyhow::Error::from)?;
    let name = format!("scenario_{}", uuid::Uuid::new_v4().simple());
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&admin)
        .await?;
    admin.close().await;
    let base = url.rsplit_once('/').unwrap().0.to_owned();
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&format!("{base}/{name}"))
        .await?;
    sqlx::raw_sql(concat!(
        include_str!("../../../sql/001-schema.sql"),
        include_str!("../../../sql/003-image-directory.sql")
    ))
    .execute(&pool)
    .await?;
    sqlx::raw_sql(include_str!("../../../sql/002-indexes.sql"))
        .execute(&pool)
        .await?;
    sqlx::raw_sql(include_str!("../../../sql/002-indexes.sql"))
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO administrators (id, username, password_hash) VALUES ('admin', 'admin', $1)",
    )
    .bind(hex::encode(Sha256::digest(b"admin-password")))
    .execute(&pool)
    .await?;
    if owner {
        crate::state::tests::enable_owner_like_production();
    }
    let rest = url.trim_start_matches("postgres://");
    let (credentials, address) = rest.split_once('@').unwrap();
    let (user, password) = credentials.split_once(':').unwrap();
    let (host, port) = address.split('/').next().unwrap().split_once(':').unwrap();
    let mut routers = HashMap::new();
    for region in ["asia", "europe", "america"] {
        let config = Config {
            region: region.to_owned(),
            db_host: host.to_owned(),
            db_port: port.to_owned(),
            db_user: user.to_owned(),
            db_password: password.to_owned(),
            db_name: name.clone(),
            log_level: "error".to_owned(),
        };
        routers.insert(region, crate::new_server(config).await);
    }
    assert_eq!(crate::state::owner().is_some(), owner);
    let c = Client {
        routers,
        transcript: Mutex::new(Transcript {
            ids: HashMap::new(),
            lines: Vec::new(),
        }),
    };
    let none: Option<&str> = None;

    // 管理者が期間を開始する
    let (_, admin_login) = c
        .json(
            "admin-login",
            "asia",
            "POST",
            "/api/admin/auth/login",
            none,
            Some(serde_json::json!({"username": "admin", "password": "admin-password"})),
        )
        .await;
    let admin_token = admin_login["token"].as_str().unwrap().to_owned();
    let open = |region: &'static str, date: &'static str| {
        let c = &c;
        let admin_token = admin_token.clone();
        async move {
            c.json(
                "open",
                "asia",
                "POST",
                "/api/admin/posting-window",
                Some(&admin_token),
                Some(serde_json::json!({"region": region, "localDate": date, "onTimeSeconds": 60})),
            )
            .await;
            // 開始時刻は DB の時計、canPost と投稿の判定はアプリの時計。検証環境では DB が数十〜百ms 進むことがあり、
            // 持ち主ありの速い経路だけ canPost=false になる。ずれを越えるまで置いて、両方の記録を比べられるようにする
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        }
    };
    open("asia", "2026-11-08").await;
    open("europe", "2026-11-08").await;
    open("asia", "2026-11-08").await; // 409

    // 登録とログイン
    let mut tokens: HashMap<&str, String> = HashMap::new();
    let mut ids: HashMap<&str, String> = HashMap::new();
    for (who, region) in [
        ("alice", "asia"),
        ("bob", "asia"),
        ("carol", "europe"),
        ("dave", "asia"),
    ] {
        let (_, registered) = c
            .json(
                "register",
                region,
                "POST",
                "/api/auth/register",
                none,
                Some(serde_json::json!({"username": who, "displayName": who, "region": region})),
            )
            .await;
        ids.insert(who, registered["user"]["id"].as_str().unwrap().to_owned());
        let (_, login) = c
            .json(
                "login",
                region,
                "POST",
                "/api/auth/login",
                none,
                Some(serde_json::json!({"username": who, "secretKey": registered["secretKey"]})),
            )
            .await;
        tokens.insert(who, login["token"].as_str().unwrap().to_owned());
    }
    c.json(
        "login-wrong",
        "asia",
        "POST",
        "/api/auth/login",
        none,
        Some(serde_json::json!({"username": "alice", "secretKey": "nope"})),
    )
    .await;
    c.json(
        "register-dup",
        "asia",
        "POST",
        "/api/auth/register",
        none,
        Some(serde_json::json!({"username": "alice", "displayName": "x", "region": "asia"})),
    )
    .await;
    let region_of = |who: &str| if who == "carol" { "europe" } else { "asia" };
    let t = |who: &str| tokens[who].clone();

    for who in ["alice", "bob", "carol", "dave"] {
        c.json("me", region_of(who), "GET", "/api/me", Some(&t(who)), None)
            .await;
        c.json(
            "current",
            region_of(who),
            "GET",
            "/api/posting-window/current",
            Some(&t(who)),
            None,
        )
        .await;
        c.json(
            "feed-before-post",
            region_of(who),
            "GET",
            "/api/feeds/friends",
            Some(&t(who)),
            None,
        )
        .await;
    }
    c.json(
        "region-mismatch",
        "europe",
        "GET",
        "/api/me",
        Some(&t("alice")),
        None,
    )
    .await;

    // 投稿
    let mut posts: std::collections::BTreeMap<&str, serde_json::Value> =
        std::collections::BTreeMap::new();
    for (who, visibility) in [
        ("alice", "friends"),
        ("bob", "public"),
        ("carol", "friends_of_friends"),
        ("dave", "friends_of_friends"),
    ] {
        let (_, created) = c
            .multipart(
                "post",
                region_of(who),
                "/api/posts",
                &t(who),
                &[
                    ("visibility", visibility),
                    ("location_kind", "none"),
                    ("caption", who),
                ],
            )
            .await;
        posts.insert(who, created);
        c.json(
            "current-after-post",
            region_of(who),
            "GET",
            "/api/posting-window/current",
            Some(&t(who)),
            None,
        )
        .await;
        c.json(
            "my-current",
            region_of(who),
            "GET",
            "/api/posts/me/current",
            Some(&t(who)),
            None,
        )
        .await;
    }
    c.multipart(
        "post-again",
        "asia",
        "/api/posts",
        &t("alice"),
        &[("visibility", "public"), ("location_kind", "none")],
    )
    .await;

    // 関係：alice-bob、bob-carol、carol-dave（dave は bob の友達の友達ではない）
    let befriend = |a: &'static str, b: &'static str| {
        let c = &c;
        let (ta, tb, ib) = (t(a), t(b), ids[b].clone());
        async move {
            let (_, requested) = c
                .json(
                    "friend-request",
                    region_of(a),
                    "POST",
                    "/api/friend-requests",
                    Some(&ta),
                    Some(serde_json::json!({"recipientId": ib})),
                )
                .await;
            let relation = requested["relationId"]
                .as_str()
                .unwrap_or("none")
                .to_owned();
            c.json(
                "friend-accept",
                region_of(b),
                "POST",
                &format!("/api/friend-requests/{relation}/accept"),
                Some(&tb),
                None,
            )
            .await;
        }
    };
    befriend("alice", "bob").await;
    befriend("bob", "carol").await;
    befriend("carol", "dave").await;

    let everyone = ["alice", "bob", "carol", "dave"];
    let browse = |label: &'static str| {
        let c = &c;
        let posts = posts.clone();
        let tokens = tokens.clone();
        async move {
            for who in everyone {
                let tk = tokens[who].clone();
                for feed in ["friends", "public", "friends-of-friends", "following"] {
                    c.json(
                        label,
                        region_of(who),
                        "GET",
                        &format!("/api/feeds/{feed}"),
                        Some(&tk),
                        None,
                    )
                    .await;
                }
                for (author, post) in &posts {
                    let Some(id) = post["id"].as_str() else {
                        continue;
                    };
                    c.json(
                        label,
                        region_of(who),
                        "GET",
                        &format!("/api/posts/{id}"),
                        Some(&tk),
                        None,
                    )
                    .await;
                    c.json(
                        label,
                        region_of(who),
                        "GET",
                        &format!("/api/posts/{id}/comments"),
                        Some(&tk),
                        None,
                    )
                    .await;
                    c.json(
                        label,
                        region_of(who),
                        "GET",
                        &format!("/api/posts/{id}/realmojis"),
                        Some(&tk),
                        None,
                    )
                    .await;
                    let _ = author;
                }
                c.json(
                    label,
                    region_of(who),
                    "GET",
                    "/api/relationships/friends",
                    Some(&tk),
                    None,
                )
                .await;
            }
            for post in posts.values() {
                if post["imageUrl"].is_string() {
                    c.json(
                        label,
                        "asia",
                        "GET",
                        &image_path(&post["imageUrl"]),
                        None,
                        None,
                    )
                    .await;
                }
            }
        }
    };
    browse("browse-1").await;

    // コメントと RealMoji（可否はメモリと SQL のどちらでも同じ結果になるはず）
    for (who, target) in [
        ("alice", "bob"),
        ("bob", "alice"),
        ("dave", "bob"),
        ("carol", "alice"),
        ("dave", "carol"),
    ] {
        let id = posts[target]["id"].as_str().unwrap().to_owned();
        c.json(
            "comment",
            region_of(who),
            "POST",
            &format!("/api/posts/{id}/comments"),
            Some(&t(who)),
            Some(serde_json::json!({"body": format!("{who} on {target}")})),
        )
        .await;
        c.multipart(
            "realmoji",
            region_of(who),
            &format!("/api/posts/{id}/realmojis"),
            &t(who),
            &[("reactionType", "smile")],
        )
        .await;
    }
    browse("browse-2").await;

    // ブロックと解除、友達の解除
    c.json(
        "block",
        "europe",
        "PUT",
        &format!("/api/blocks/{}", ids["bob"]),
        Some(&t("carol")),
        None,
    )
    .await;
    browse("browse-blocked").await;
    c.json(
        "unblock",
        "europe",
        "DELETE",
        &format!("/api/blocks/{}", ids["bob"]),
        Some(&t("carol")),
        None,
    )
    .await;
    befriend("bob", "carol").await;
    c.json(
        "unfriend",
        "asia",
        "DELETE",
        &format!("/api/friendships/{}", ids["alice"]),
        Some(&t("bob")),
        None,
    )
    .await;
    browse("browse-unfriended").await;
    befriend("alice", "bob").await;

    // 投稿の更新と削除
    let bob_post = posts["bob"]["id"].as_str().unwrap().to_owned();
    c.json(
        "update-post",
        "asia",
        "PATCH",
        &format!("/api/posts/{bob_post}"),
        Some(&t("bob")),
        Some(serde_json::json!({"caption": "edited", "visibility": "friends"})),
    )
    .await;
    browse("browse-edited").await;
    c.json(
        "delete-post",
        "asia",
        "DELETE",
        &format!("/api/posts/{bob_post}"),
        Some(&t("bob")),
        None,
    )
    .await;
    c.json(
        "current-after-delete",
        "asia",
        "GET",
        "/api/posting-window/current",
        Some(&t("bob")),
        None,
    )
    .await;
    browse("browse-deleted").await;
    c.multipart(
        "repost",
        "asia",
        "/api/posts",
        &t("bob"),
        &[("visibility", "public"), ("location_kind", "none")],
    )
    .await;

    // 地域の移動（europe → asia）と戻り
    c.json(
        "move",
        "europe",
        "PATCH",
        "/api/me",
        Some(&t("carol")),
        Some(serde_json::json!({"region": "asia"})),
    )
    .await;
    c.json(
        "moved-old-region",
        "europe",
        "GET",
        "/api/me",
        Some(&t("carol")),
        None,
    )
    .await;
    c.json(
        "moved-new-region",
        "asia",
        "GET",
        "/api/posting-window/current",
        Some(&t("carol")),
        None,
    )
    .await;
    c.json(
        "moved-feed",
        "asia",
        "GET",
        "/api/feeds/friends",
        Some(&t("carol")),
        None,
    )
    .await;
    c.json(
        "move-back",
        "asia",
        "PATCH",
        "/api/me",
        Some(&t("carol")),
        Some(serde_json::json!({"region": "europe"})),
    )
    .await;

    // 次の日の期間
    open("asia", "2026-11-09").await;
    browse("browse-next-day").await;
    for who in everyone {
        c.json(
            "current-next-day",
            region_of(who),
            "GET",
            "/api/posting-window/current",
            Some(&t(who)),
            None,
        )
        .await;
    }

    // 退会とログアウト
    c.json(
        "delete-account",
        "asia",
        "POST",
        "/api/me/account-deletion",
        Some(&t("dave")),
        None,
    )
    .await;
    c.json(
        "deleted-me",
        "asia",
        "GET",
        "/api/me",
        Some(&t("dave")),
        None,
    )
    .await;
    c.json(
        "deleted-login",
        "asia",
        "POST",
        "/api/auth/login",
        none,
        Some(serde_json::json!({"username": "dave", "secretKey": "x"})),
    )
    .await;
    browse("browse-after-deletion").await;
    c.json(
        "logout",
        "asia",
        "POST",
        "/api/auth/logout",
        Some(&t("alice")),
        None,
    )
    .await;
    c.json(
        "after-logout",
        "asia",
        "GET",
        "/api/me",
        Some(&t("alice")),
        None,
    )
    .await;

    let transcript = c.transcript.lock().unwrap();
    std::fs::write(&out, transcript.lines.join("\n") + "\n").map_err(anyhow::Error::from)?;
    eprintln!("{} lines -> {out}", transcript.lines.len());
    Ok(())
}
