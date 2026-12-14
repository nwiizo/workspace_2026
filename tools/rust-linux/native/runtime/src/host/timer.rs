use super::{BADF, FAULT, INVAL};
use crate::tasks::Task;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

impl Task {
    pub(crate) fn monotonic_ns(&self) -> u64 {
        self.clock(1).unwrap_or(0)
    }
    pub(super) fn clock(&self, id: i32) -> Option<u64> {
        let duration = match id {
            0 => SystemTime::now().duration_since(UNIX_EPOCH).ok()?,
            1..=3 => self.started.elapsed().saturating_add(Duration::from_nanos(
                self.bus
                    .clock_base
                    .load(std::sync::atomic::Ordering::Acquire),
            )),
            _ => return None,
        };
        u64::try_from(duration.as_nanos()).ok()
    }

    // Interactive input arrives over vsock. Return to the kernel to service
    // pending IRQs even when a later timer is the only poll subscription.
    pub(super) fn poll(&mut self, input: i32, out: i32, count: i32, ready: i32) -> i32 {
        if !(1..=1024).contains(&count) {
            return INVAL;
        }
        let Some(subs) = self
            .state
            .memory
            .get(input as usize..)
            .and_then(|tail| tail.get(..count as usize * 48))
        else {
            return FAULT;
        };
        let mut first = None;
        for sub in subs.as_chunks::<48>().0 {
            let Ok(id) = sub[16..20].try_into() else {
                return FAULT;
            };
            let id = i32::from_le_bytes(id);
            let mut event = [0; 32];
            event[..8].copy_from_slice(&sub[..8]);
            event[10] = sub[8];
            let delay = match (sub[8], id) {
                (0, _) => {
                    let Ok(timeout) = sub[24..32].try_into() else {
                        return FAULT;
                    };
                    let timeout = u64::from_le_bytes(timeout);
                    if sub[40] & 1 == 0 {
                        timeout
                    } else {
                        let Some(now) = self.clock(id) else {
                            return INVAL;
                        };
                        timeout.saturating_sub(now)
                    }
                }
                (1, 0) => continue,
                (2, 1 | 2) => 0,
                _ => {
                    event[8] = BADF as u8;
                    0
                }
            };
            if first.is_none_or(|(best, _)| best > delay) {
                first = Some((delay, event));
            }
        }
        let (delay, event) = first.unwrap_or((u64::MAX, [0; 32]));
        const MAX_WAIT: u64 = 5_000_000;
        if self.bus.pending.load(std::sync::atomic::Ordering::Acquire) {
            return self.state.put(ready, &0u32.to_le_bytes());
        }
        std::thread::sleep(Duration::from_nanos(delay.min(MAX_WAIT)));
        self.check_deadline();
        if delay > MAX_WAIT {
            return self.state.put(ready, &0u32.to_le_bytes());
        }
        if self.state.put(out, &event) != 0 {
            return FAULT;
        }
        self.state.put(ready, &1u32.to_le_bytes())
    }
}
