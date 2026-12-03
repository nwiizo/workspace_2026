use super::*;

fn inputs(count: usize) -> Vec<Input> {
    (0..count)
        .map(|index| Input {
            key: (0..32).map(|byte| (index * 31 + byte * 7) as u8).collect(),
            image_id: match index % 4 {
                0 => format!("018eac65-30d6-731e-b5c7-{index:012x}"),
                1 => String::new(),
                2 => "日本語:long:".repeat(20),
                _ => "not-a-uuid".to_owned(),
            },
            exp: [0, i64::MIN, i64::MAX, 1_800_000_000][index % 4],
        })
        .collect()
}

fn reference(input: &Input) -> [u8; 32] {
    // The original implementation is the independent oracle (all 1000 HMACs).
    crate::image_signature::compute_image_signature(&input.key, &input.image_id, input.exp)
}

#[test]
fn batches_match_scalar_for_every_lane_and_partial_batch() {
    for count in 0..=17 {
        let batch = inputs(count);
        assert_eq!(
            compute(&batch),
            batch.iter().map(reference).collect::<Vec<_>>(),
            "count={count}"
        );
    }
    let mut batch = inputs(8);
    for (input, length) in batch.iter_mut().zip([0, 1, 16, 31, 32, 33, 64, 100]) {
        input.key.resize(length, 0xff);
    }
    assert_eq!(
        compute(&batch),
        batch.iter().map(reference).collect::<Vec<_>>()
    );
}

#[cfg(target_arch = "x86_64")]
#[test]
#[ignore = "explicit x86 AVX2 verification on hdymac; cannot silently skip the kernel"]
fn avx2_kernel_matches_all_lanes() {
    assert!(std::is_x86_feature_detected!("avx2"));
    let batch = inputs(8);
    // SAFETY: the processor feature is checked above, exactly eight lanes.
    let signatures = unsafe { super::avx2::compute(&batch) };
    assert_eq!(
        signatures.as_slice(),
        batch.iter().map(reference).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn queue_keeps_request_results_separate_and_survives_cancelled_receivers() {
    for wait in [Duration::ZERO, Duration::from_micros(200)] {
        let batcher = Batcher::start(wait).unwrap();
        let (cancelled, result) = oneshot::channel();
        drop(result);
        batcher
            .queue
            .try_send(Request {
                input: inputs(1).remove(0),
                response: cancelled,
            })
            .unwrap();
        let batch = inputs(20);
        let expected: Vec<_> = batch.iter().map(reference).map(Some).collect();
        let results = futures_util::future::join_all(
            batch
                .into_iter()
                .map(|input| batcher.signature(input, Duration::from_secs(5))),
        )
        .await;
        assert_eq!(results, expected);
    }
}

#[tokio::test]
async fn queue_full_closed_and_timeout_return_to_scalar_fallback() {
    // A deliberately stopped consumer makes each failure deterministic.
    let (queue, receiver) = mpsc::sync_channel(1);
    let batcher = Batcher { queue };
    let first = inputs(1).remove(0);
    assert!(
        batcher
            .signature(first.clone(), Duration::from_millis(1))
            .await
            .is_none()
    );
    assert!(
        batcher
            .signature(first.clone(), Duration::from_secs(1))
            .await
            .is_none()
    );
    assert!(receiver.recv().unwrap().response.is_closed());
    drop(receiver);
    assert!(
        batcher
            .signature(first, Duration::from_secs(1))
            .await
            .is_none()
    );
}

#[cfg(target_arch = "x86_64")]
#[test]
#[ignore = "short release-mode SHA timing probe; only outside competition benchmark"]
fn signature_batch_timing() {
    assert!(std::is_x86_feature_detected!("avx2"));
    for count in [1, 2, 3, 4, 8] {
        let batch = inputs(count);
        let started = Instant::now();
        for _ in 0..16 {
            for input in &batch {
                std::hint::black_box(reference(std::hint::black_box(input)));
            }
        }
        let scalar = started.elapsed();
        let started = Instant::now();
        for _ in 0..16 {
            std::hint::black_box(compute(std::hint::black_box(&batch)));
        }
        eprintln!(
            "signature_batch lanes={count} iterations=16 scalar_us={} batch_us={}",
            scalar.as_micros(),
            started.elapsed().as_micros()
        );
    }
}
