//! Batch only cache misses. Cache hits and the signature/expiry rules stay in
//! image_signature. The AVX2 kernel handles independent HMAC chains, not rounds
//! of one chain in parallel.

#[cfg(target_arch = "x86_64")]
mod avx2;

use std::sync::{LazyLock, mpsc};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

#[derive(Clone)]
struct Input {
    key: Vec<u8>,
    image_id: String,
    exp: i64,
}

fn compute(inputs: &[Input]) -> Vec<[u8; 32]> {
    let mut signatures = Vec::with_capacity(inputs.len());
    for chunk in inputs.chunks(8) {
        #[cfg(target_arch = "x86_64")]
        if chunk.len() >= 2
            && chunk.iter().all(|input| input.key.len() == 32)
            && std::is_x86_feature_detected!("avx2")
        {
            // SAFETY: AVX2 checked above; the kernel checks lane/key lengths.
            signatures.extend_from_slice(&unsafe { avx2::compute(chunk) }[..chunk.len()]);
            continue;
        }
        signatures.extend(chunk.iter().map(|input| {
            crate::image_signature::compute_image_signature(&input.key, &input.image_id, input.exp)
        }));
    }
    signatures
}

struct Request {
    input: Input,
    response: oneshot::Sender<[u8; 32]>,
}

struct Batcher {
    queue: mpsc::SyncSender<Request>,
}

impl Batcher {
    fn start(wait: Duration) -> std::io::Result<Self> {
        let (queue, receiver) = mpsc::sync_channel::<Request>(64);
        std::thread::Builder::new()
            .name("isureal-sign-batch".into())
            .spawn(move || {
                while let Ok(first) = receiver.recv() {
                    if first.response.is_closed() {
                        continue;
                    }
                    let deadline = Instant::now() + wait;
                    let mut requests = vec![first];
                    while requests.len() < 8 {
                        let next = if wait.is_zero() {
                            receiver.try_recv().ok()
                        } else {
                            receiver
                                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                                .ok()
                        };
                        let Some(next) = next else { break };
                        if !next.response.is_closed() {
                            requests.push(next);
                        }
                        if !wait.is_zero() && Instant::now() >= deadline {
                            break;
                        }
                    }
                    requests.retain(|request| !request.response.is_closed());
                    if requests.is_empty() {
                        continue;
                    }
                    let inputs: Vec<_> = requests
                        .iter()
                        .map(|request| request.input.clone())
                        .collect();
                    let started = Instant::now();
                    let signatures = compute(&inputs);
                    if inputs.len() == 1 {
                        crate::phase::SIGN_BATCH_SINGLE.since(started);
                    } else {
                        crate::phase::SIGN_BATCH_MULTI.since(started);
                    }
                    for (request, signature) in requests.into_iter().zip(signatures) {
                        crate::phase::SIGN_BATCH_ITEM.record(Duration::ZERO);
                        let _ = request.response.send(signature);
                    }
                }
            })?;
        Ok(Self { queue })
    }

    async fn signature(&self, input: Input, timeout: Duration) -> Option<[u8; 32]> {
        let (response, result) = oneshot::channel();
        self.queue.try_send(Request { input, response }).ok()?;
        tokio::time::timeout(timeout, result).await.ok()?.ok()
    }
}

static BATCHER: LazyLock<Option<Batcher>> = LazyLock::new(|| {
    if std::env::var("ISUREAL_SIGN_BATCH").as_deref() != Ok("1") {
        return None;
    }
    let available = {
        #[cfg(target_arch = "x86_64")]
        {
            // Measured on c7i: SHA-NI scalar wins for batches of 2–4. The
            // intended c5 hosts have AVX2 but no SHA-NI.
            std::is_x86_feature_detected!("avx2") && !std::is_x86_feature_detected!("sha")
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            false
        }
    };
    if available {
        let wait = std::env::var("ISUREAL_SIGN_BATCH_WAIT_US")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0)
            .min(1_000);
        return Batcher::start(Duration::from_micros(wait)).ok();
    }
    None
});

/// Failure/queue saturation/cancellation return to the existing bounded scalar
/// path. This function never decides whether a signature is authorized.
pub(crate) async fn try_signature(key: &[u8], image_id: &str, exp: i64) -> Option<[u8; 32]> {
    let batcher = BATCHER.as_ref()?;
    let started = Instant::now();
    let result = batcher
        .signature(
            Input {
                key: key.to_vec(),
                image_id: image_id.to_owned(),
                exp,
            },
            Duration::from_millis(10),
        )
        .await;
    crate::phase::SIGN_BATCH_WAIT.since(started);
    if result.is_none() {
        crate::phase::SIGN_BATCH_FALLBACK.record(Duration::ZERO);
    }
    result
}

#[cfg(test)]
mod tests;
