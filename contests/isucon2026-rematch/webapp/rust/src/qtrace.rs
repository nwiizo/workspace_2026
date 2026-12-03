//! 投稿の後の友達フィードの取得を、利用者×投稿期間ごとに記録する計測（investigator の Q の計測）。
//! 欧米の 4 日目に Q が 7 割台に落ちる理由を、「窓の中で feed を取らなかった（時間）」と
//! 「取ったが中身が違う（反映）」に分けるために使う。
//! feature `measure` かつ `ISUREAL_QTRACE=1` のときだけ記録する。応答・認可・DB の動作は変えない。
//! 同じ地域で次の期間が始まったら、終わった期間を 1 行 `qtrace ...` で info に出す。
//! v2：投稿した利用者ごとに、期間中の要求の列（期間の開始からの ms・action・status、友達フィードは件数）を
//! `qtrace_user ...` で 1 行ずつ出す（europe・america は全員、asia は 1/8）。Q にならない利用者の振る舞いを見る。
use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

static ENABLED: LazyLock<bool> = LazyLock::new(|| {
    cfg!(feature = "measure") && std::env::var("ISUREAL_QTRACE").as_deref() == Ok("1")
});

#[derive(Default)]
struct UserTrace {
    posted: Option<Instant>,
    first_feed_ms: Option<u64>,
    feeds: u32,
    min_items: Option<usize>,
    max_fresh: usize,
    saw_own: bool,
}

#[derive(Default)]
struct WindowTrace {
    region: String,
    opened: Option<Instant>,
    users: HashMap<String, UserTrace>,
}

struct Event {
    at: Instant,
    action: &'static str,
    status: u16,
    items: Option<(usize, usize)>,
}

const MAX_EVENTS: usize = 64;

#[derive(Default)]
struct Traces {
    windows: HashMap<String, WindowTrace>,
    events: HashMap<String, VecDeque<Event>>,
    active: HashMap<String, String>,
    latest_post: HashMap<String, String>,
}

static TRACES: LazyLock<Mutex<Traces>> = LazyLock::new(Mutex::default);

pub fn enabled() -> bool {
    *ENABLED
}

fn push_event(traces: &mut Traces, user_id: &str, event: Event) {
    let events = traces.events.entry(user_id.to_owned()).or_default();
    if events.len() == MAX_EVENTS {
        events.pop_front();
    }
    events.push_back(event);
}

/// 認証済みの要求の応答の後（action_log のミドルウェア）
pub fn request(user_id: &str, action: &'static str, status: u16) {
    if !*ENABLED {
        return;
    }
    let mut traces = TRACES.lock().unwrap();
    push_event(&mut traces, user_id, Event { at: Instant::now(), action, status, items: None });
}

/// 期間の開始（持ち主の set_active_window）。同じ地域の前の期間を締めて 1 行出す
pub fn window_opened(window_id: &str, region: &str) {
    if !*ENABLED {
        return;
    }
    let finished = {
        let mut traces = TRACES.lock().unwrap();
        let previous = traces.active.insert(region.to_owned(), window_id.to_owned());
        traces.windows.entry(window_id.to_owned()).or_insert_with(|| WindowTrace {
            region: region.to_owned(),
            opened: Some(Instant::now()),
            users: HashMap::new(),
        });
        previous
            .filter(|id| id != window_id)
            .and_then(|id| traces.windows.remove(&id).map(|w| (id, w)))
    };
    if let Some((id, window)) = finished {
        crate::logger::info(&summary(&id, &window));
        let lines = {
            let mut traces = TRACES.lock().unwrap();
            let lines = user_lines(&id, &window, &traces.events);
            let horizon = Instant::now() - std::time::Duration::from_secs(60);
            traces.events.retain(|_, events| {
                events.retain(|e| e.at >= horizon);
                !events.is_empty()
            });
            lines
        };
        for line in lines {
            crate::logger::info(&line);
        }
    }
}

/// 投稿の作成後（持ち主）
pub fn post_created(user_id: &str, window_id: &str) {
    if !*ENABLED {
        return;
    }
    let mut traces = TRACES.lock().unwrap();
    let Some(window) = traces.windows.get_mut(window_id) else {
        return;
    };
    window.users.entry(user_id.to_owned()).or_default().posted = Some(Instant::now());
    traces.latest_post.insert(user_id.to_owned(), window_id.to_owned());
}

/// 友達フィードの応答の直前。`fresh` は有効な期間（どの地域でも）の投稿の数、`own` は自分の投稿を含むか
pub fn friends_feed(user_id: &str, items: usize, post_window_ids: &[&str], authors_own: bool) {
    if !*ENABLED {
        return;
    }
    let mut traces = TRACES.lock().unwrap();
    let fresh = post_window_ids
        .iter()
        .filter(|id| traces.active.values().any(|active| active == *id))
        .count();
    push_event(
        &mut traces,
        user_id,
        Event { at: Instant::now(), action: "ff", status: 0, items: Some((items, fresh)) },
    );
    let Some(window_id) = traces.latest_post.get(user_id).cloned() else {
        return;
    };
    let Some(user) = traces
        .windows
        .get_mut(&window_id)
        .and_then(|w| w.users.get_mut(user_id))
    else {
        return;
    };
    let Some(posted) = user.posted else {
        return;
    };
    user.feeds += 1;
    user.first_feed_ms
        .get_or_insert_with(|| u64::try_from(posted.elapsed().as_millis()).unwrap_or(u64::MAX));
    user.min_items = Some(user.min_items.map_or(items, |m| m.min(items)));
    user.max_fresh = user.max_fresh.max(fresh);
    user.saw_own |= authors_own;
}

fn summary(id: &str, window: &WindowTrace) -> String {
    let posted = window.users.values().filter(|u| u.posted.is_some()).count();
    let mut firsts: Vec<u64> = window.users.values().filter_map(|u| u.first_feed_ms).collect();
    firsts.sort_unstable();
    let fed = firsts.len();
    let pct = |p: usize| firsts.get(firsts.len().saturating_sub(1) * p / 100).copied().unwrap_or(0);
    let empty = window.users.values().filter(|u| u.min_items == Some(0)).count();
    let no_fresh = window.users.values().filter(|u| u.feeds > 0 && u.max_fresh == 0).count();
    let own = window.users.values().filter(|u| u.saw_own).count();
    let feeds: u32 = window.users.values().map(|u| u.feeds).sum();
    let open_ms = window.opened.map_or(0, |o| o.elapsed().as_millis());
    format!(
        "qtrace region={} window={id} open_ms={open_ms} posted={posted} fed={fed} no_feed={} \
         first_feed_ms_p50={} p90={} max={} feeds={feeds} empty_feed={empty} no_fresh={no_fresh} saw_own={own}",
        window.region,
        posted - fed.min(posted),
        pct(50),
        pct(90),
        firsts.last().copied().unwrap_or(0),
    )
}

fn sampled(region: &str, user_id: &str) -> bool {
    region != "asia" || user_id.bytes().fold(0u8, |a, b| a.wrapping_add(b)) % 8 == 0
}

fn user_lines(
    id: &str,
    window: &WindowTrace,
    events: &HashMap<String, VecDeque<Event>>,
) -> Vec<String> {
    let Some(opened) = window.opened else {
        return Vec::new();
    };
    let ms = |at: Instant| at.saturating_duration_since(opened).as_millis();
    let mut lines = Vec::new();
    for (user_id, user) in &window.users {
        let Some(posted) = user.posted else { continue };
        if !sampled(&window.region, user_id) {
            continue;
        }
        let ev: Vec<String> = events
            .get(user_id)
            .into_iter()
            .flatten()
            .filter(|e| e.at >= opened)
            .map(|e| match e.items {
                Some((items, fresh)) => format!("{}:ff:{items}/{fresh}", ms(e.at)),
                None => format!("{}:{}:{}", ms(e.at), e.action, e.status),
            })
            .collect();
        lines.push(format!(
            "qtrace_user region={} window={id} user={user_id} post_ms={} ev={}",
            window.region,
            ms(posted),
            ev.join(","),
        ));
    }
    lines
}

#[cfg(test)]
mod tests;
