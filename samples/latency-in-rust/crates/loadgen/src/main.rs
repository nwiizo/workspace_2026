//! Open-loop load for the bookstore: customers browsing, buying, and checking
//! their orders.
//!
//! A pacing thread draws arrivals with exponential gaps (Poisson) and hands
//! each to a Tokio runtime. Each arrival is one customer action, chosen by
//! `--mix`: the front page, a product page, a purchase (add to cart, then
//! check out), or the order history. Books follow a Zipf popularity, and
//! `--sale-share` of product views and purchases go to the sale book.
//! Latency runs from the intended send time; a purchase's checkout is timed
//! from when it is sent, `--think-ms` after the cart answered (default 0: a
//! customer who checks out at once). Right after a checkout the customer reads their
//! order history (`own`), and the run counts how often the new order is missing
//! from it (`stale`): reading your own writes, which a read replica can break
//! (Latency 4.4.4). The first `--warmup-s` seconds are not recorded.
//!
//! Before each attempt the store is reset. An attempt whose sends fell behind
//! schedule by more than `--max-lag-ms` is discarded and retried, up to
//! `--attempts` times, because a stalled generator measures itself.
//!
//! ```sh
//! cargo run --release -p loadgen -- --url http://127.0.0.1:8080 --rate 100 --duration-s 15
//! ```

use std::error::Error;
use std::fmt::Write as _;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use ch05_partitioning::zipf::Zipf;
use latency_measure::{Summary, flag, format_duration, sleep_until, write_latency_csv};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use serde_json::{Value, json};

const BOOKS: usize = 20_000;
const SALE_BOOK: usize = 4_242;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Front,
    Book,
    Buy,
    History,
}

/// Recorded operations; a purchase records up to three.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Front,
    Book,
    Cart,
    Checkout,
    History,
    /// The order history read right after a successful checkout.
    Own,
}

const OPS: [(Op, &str); 6] = [
    (Op::Front, "front"),
    (Op::Book, "book"),
    (Op::Cart, "cart"),
    (Op::Checkout, "checkout"),
    (Op::History, "history"),
    (Op::Own, "own"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    Ok,
    /// A product page served without recommendations.
    Degraded,
    /// Checkout refused because the book ran out.
    SoldOut,
    /// The order history right after a checkout did not show the new order.
    Stale,
    Error(String),
}

struct Sample {
    op: Op,
    latency: Duration,
    outcome: Outcome,
}

struct Settings {
    url: String,
    rate: f64,
    duration: Duration,
    warmup: Duration,
    mix: Vec<(Action, f64)>,
    customers: u64,
    sale_share: f64,
    /// Pause between "add to cart" answering and the checkout.
    think: Duration,
    zipf: Zipf,
}

fn parse_mix(text: &str) -> Result<Vec<(Action, f64)>, String> {
    let mut mix = Vec::new();
    for part in text.split(',') {
        let (name, weight) = part
            .split_once('=')
            .ok_or_else(|| format!("--mix entry {part:?} is not name=weight"))?;
        let action = match name.trim() {
            "front" => Action::Front,
            "book" => Action::Book,
            "buy" => Action::Buy,
            "history" => Action::History,
            other => return Err(format!("unknown action {other:?} in --mix")),
        };
        let weight: f64 = weight
            .trim()
            .parse()
            .map_err(|_| format!("weight {weight:?} in --mix is not a number"))?;
        mix.push((action, weight));
    }
    if mix.iter().map(|(_, w)| w).sum::<f64>() <= 0.0 {
        return Err("--mix weights must add up to more than zero".into());
    }
    Ok(mix)
}

fn pick(mix: &[(Action, f64)], rng: &mut StdRng) -> Action {
    let total: f64 = mix.iter().map(|(_, w)| w).sum();
    let mut u = rng.random::<f64>() * total;
    for &(action, weight) in mix {
        if u < weight {
            return action;
        }
        u -= weight;
    }
    mix[mix.len() - 1].0
}

async fn send(request: reqwest::RequestBuilder, op: Op) -> Outcome {
    send_and_read(request, op).await.0
}

/// Sends the request and classifies the answer, keeping the parsed body of a
/// successful one.
async fn send_and_read(request: reqwest::RequestBuilder, op: Op) -> (Outcome, Option<Value>) {
    let response = match request.send().await {
        Ok(response) => response,
        Err(error) => return (Outcome::Error(error.to_string()), None),
    };
    let status = response.status();
    let body = match response.bytes().await {
        Ok(body) => body,
        Err(error) => return (Outcome::Error(error.to_string()), None),
    };
    if op == Op::Checkout && status == reqwest::StatusCode::CONFLICT {
        return (Outcome::SoldOut, None);
    }
    if !status.is_success() {
        let error = format!("HTTP {status}: {}", String::from_utf8_lossy(&body));
        return (Outcome::Error(error), None);
    }
    let degraded = br#""recommendations_degraded":true"#;
    if op == Op::Book && body.windows(degraded.len()).any(|w| w == degraded) {
        return (Outcome::Degraded, None);
    }
    (Outcome::Ok, serde_json::from_slice(&body).ok())
}

/// Whether an order history (a JSON list of orders) shows `order_id`.
fn shows_order(history: &Value, order_id: &Value) -> bool {
    history
        .as_array()
        .is_some_and(|orders| orders.iter().any(|o| &o["order_id"] == order_id))
}

struct Attempt {
    samples: Vec<Sample>,
    lag_max: Duration,
    sent: u64,
}

fn run_attempt(
    settings: &Settings,
    runtime: &tokio::runtime::Runtime,
    client: &reqwest::Client,
    seed: u64,
) -> Attempt {
    let mut rng = StdRng::seed_from_u64(seed);
    let (sender, receiver) = mpsc::channel::<Sample>();
    let start = Instant::now() + Duration::from_millis(20);
    let recorded_from = start + settings.warmup;
    let end = recorded_from + settings.duration;
    let mut next = start;
    let mut lag_max = Duration::ZERO;
    let mut sent = 0u64;
    while next < end {
        sleep_until(next);
        let intended = next;
        let record = intended >= recorded_from;
        if record {
            lag_max = lag_max.max(intended.elapsed());
        }
        let action = pick(&settings.mix, &mut rng);
        let customer = rng.random_range(1..=settings.customers);
        let book = if rng.random::<f64>() < settings.sale_share {
            SALE_BOOK
        } else {
            settings.zipf.sample(&mut rng) + 1
        };
        let think = settings.think;
        let url = settings.url.clone();
        let client = client.clone();
        let sender = sender.clone();
        let report = move |op, latency, outcome| {
            if record {
                let _ = sender.send(Sample {
                    op,
                    latency,
                    outcome,
                });
            }
        };
        runtime.spawn(async move {
            match action {
                Action::Front => {
                    let outcome = send(client.get(format!("{url}/")), Op::Front).await;
                    report(Op::Front, intended.elapsed(), outcome);
                }
                Action::Book => {
                    let outcome = send(client.get(format!("{url}/books/{book}")), Op::Book).await;
                    report(Op::Book, intended.elapsed(), outcome);
                }
                Action::History => {
                    let request = client.get(format!("{url}/customers/{customer}/orders"));
                    let outcome = send(request, Op::History).await;
                    report(Op::History, intended.elapsed(), outcome);
                }
                Action::Buy => {
                    let cart = client
                        .post(format!("{url}/cart/{customer}/items"))
                        .json(&json!({ "book_id": book, "quantity": 1 }));
                    let outcome = send(cart, Op::Cart).await;
                    let added = outcome == Outcome::Ok;
                    report(Op::Cart, intended.elapsed(), outcome);
                    if !added {
                        return;
                    }
                    tokio::time::sleep(think).await;
                    let checkout_sent = Instant::now();
                    let request = client.post(format!("{url}/checkout/{customer}"));
                    let (outcome, confirmation) = send_and_read(request, Op::Checkout).await;
                    report(Op::Checkout, checkout_sent.elapsed(), outcome);
                    let Some(order_id) = confirmation.map(|c| c["order_ids"][0].clone()) else {
                        return;
                    };
                    let history_sent = Instant::now();
                    let request = client.get(format!("{url}/customers/{customer}/orders"));
                    let (outcome, history) = send_and_read(request, Op::Own).await;
                    let outcome = match history {
                        Some(history) if !shows_order(&history, &order_id) => Outcome::Stale,
                        _ => outcome,
                    };
                    report(Op::Own, history_sent.elapsed(), outcome);
                }
            }
        });
        sent += 1;
        next += Duration::from_secs_f64(-(1.0 - rng.random::<f64>()).ln() / settings.rate);
    }
    drop(sender);
    Attempt {
        samples: receiver.iter().collect(),
        lag_max,
        sent,
    }
}

async fn admin(request: reqwest::RequestBuilder) -> Result<Value, Box<dyn Error>> {
    Ok(request.send().await?.error_for_status()?.json().await?)
}

fn report_line(label: &str, name: &str, samples: &[&Sample], seconds: f64) -> Option<String> {
    let latencies: Vec<Duration> = samples.iter().map(|s| s.latency).collect();
    let summary = Summary::from_samples(&latencies)?;
    let count =
        |wanted: fn(&Outcome) -> bool| samples.iter().filter(|s| wanted(&s.outcome)).count();
    let mut line = format!(
        "{label:<24} {name:<8} n={:<5} ok/s={:<6.1} p50={} p90={} p99={} p99.9={} max={} errors={}",
        summary.count,
        count(|o| !matches!(o, Outcome::Error(_))) as f64 / seconds,
        format_duration(summary.p50),
        format_duration(summary.p90),
        format_duration(summary.p99),
        format_duration(summary.p999),
        format_duration(summary.max),
        count(|o| matches!(o, Outcome::Error(_))),
    );
    let degraded = count(|o| *o == Outcome::Degraded);
    let sold_out = count(|o| *o == Outcome::SoldOut);
    if degraded > 0 {
        let _ = write!(line, " degraded={degraded}");
    }
    if sold_out > 0 {
        let _ = write!(line, " sold_out={sold_out}");
    }
    let stale = count(|o| *o == Outcome::Stale);
    if stale > 0 {
        let _ = write!(line, " stale={stale}");
    }
    Some(line)
}

fn main() -> Result<(), Box<dyn Error>> {
    let settings = Settings {
        url: flag("url", String::from("http://127.0.0.1:8080"))?,
        rate: flag("rate", 100.0)?,
        duration: Duration::from_secs_f64(flag("duration-s", 15.0)?),
        warmup: Duration::from_secs_f64(flag("warmup-s", 2.0)?),
        mix: parse_mix(&flag(
            "mix",
            String::from("front=20,book=60,buy=10,history=10"),
        )?)?,
        customers: flag("customers", 10_000)?,
        sale_share: flag("sale-share", 0.2)?,
        think: Duration::from_secs_f64(flag::<f64>("think-ms", 0.0)? / 1_000.0),
        zipf: Zipf::new(BOOKS, flag("zipf-s", 1.0)?),
    };
    let seed: u64 = flag("seed", 1)?;
    let label: String = flag("label", String::from("run"))?;
    let out: String = flag("out", String::new())?;
    let max_lag = Duration::from_secs_f64(flag::<f64>("max-lag-ms", 1.0)? / 1_000.0);
    let attempts: u32 = flag("attempts", 3)?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let client = reqwest::Client::builder().no_proxy().build()?;
    let url = settings.url.clone();

    let mut chosen = None;
    for attempt in 1..=attempts.max(1) {
        runtime.block_on(admin(client.post(format!("{url}/admin/reset"))))?;
        let run = run_attempt(&settings, &runtime, &client, seed);
        let accepted = run.lag_max <= max_lag;
        eprintln!(
            "{label} attempt {attempt}: sent {} (including warm-up), lag_max {}{}",
            run.sent,
            format_duration(run.lag_max),
            if accepted { "" } else { " — discarded" }
        );
        let better = chosen
            .as_ref()
            .is_none_or(|(_, best): &(u32, Attempt)| run.lag_max < best.lag_max);
        if accepted || better {
            chosen = Some((attempt, run));
        }
        if accepted {
            break;
        }
    }
    let (attempt, run) = chosen.ok_or("no attempt ran")?;
    let stats = runtime.block_on(admin(client.get(format!("{url}/admin/stats"))))?;

    let seconds = settings.duration.as_secs_f64();
    println!(
        "{label:<24} rate={}/s attempt={attempt} lag_max={}{}",
        settings.rate,
        format_duration(run.lag_max),
        if run.lag_max > max_lag {
            " (over --max-lag-ms in every attempt)"
        } else {
            ""
        }
    );
    for (op, name) in OPS {
        let samples: Vec<&Sample> = run.samples.iter().filter(|s| s.op == op).collect();
        if let Some(line) = report_line(&label, name, &samples, seconds) {
            println!("{line}");
        }
        if !out.is_empty() && !samples.is_empty() {
            let latencies: Vec<Duration> = samples.iter().map(|s| s.latency).collect();
            write_latency_csv(
                std::path::Path::new(&format!("{out}-{name}.csv")),
                &latencies,
            )?;
        }
    }
    println!(
        "{label:<24} sale-book initial={} sold={} stock={} oversold={} stock_drift={} pending={}",
        stats["initial_stock"],
        stats["sold"],
        stats["stock"],
        stats["oversold"],
        stats["stock_drift"],
        stats["pending_orders"],
    );
    // What the storefront the customers reach saw; older builds lack the endpoint.
    if let Ok(local) = runtime.block_on(admin(client.get(format!("{url}/admin/local")))) {
        let views = &local["view_counting"];
        println!(
            "{label:<24} storefront cache_hits={} cache_misses={} view_counts={} view_count_mean={}ns view_count_max={}ns",
            local["cache_hits"],
            local["cache_misses"],
            views["counted"],
            views["mean_ns"],
            views["max_ns"],
        );
    }
    if let Some(Outcome::Error(first)) = run
        .samples
        .iter()
        .map(|s| &s.outcome)
        .find(|o| matches!(o, Outcome::Error(_)))
    {
        eprintln!("first error: {first}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_an_order_in_a_history() {
        let history = json!([{ "order_id": 7 }, { "order_id": 9 }]);
        assert!(shows_order(&history, &json!(9)));
        assert!(!shows_order(&history, &json!(8)));
        assert!(!shows_order(&json!({ "error": 1 }), &json!(9)));
    }
}
