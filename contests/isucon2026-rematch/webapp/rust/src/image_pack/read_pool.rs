//! pread の領域を応答の最後の Bytes が捨てられた後で再利用する。
//! 保持する空き領域だけを制限し、送信中の領域を上書きしない。画像IDや認可結果は保存しない。
use std::fs::File;
use std::sync::{Arc, LazyLock, Mutex};

use bytes::Bytes;

const MIN_CAPACITY: usize = 4096;
const CLASSES: usize = 12;
const MAX_CAPACITY: usize = 512 * 1024;

fn from_env(name: &str, max_read: usize) -> Option<Arc<ReadPool>> {
    let mib = std::env::var(name).ok()?.parse::<usize>().ok()?.min(64);
    (mib > 0).then(|| Arc::new(ReadPool::new(mib * 1024 * 1024, max_read)))
}

pub(super) fn configured() -> Option<&'static Arc<ReadPool>> {
    static POOL: LazyLock<Option<Arc<ReadPool>>> = LazyLock::new(|| {
        // 既定は従来の読み出し。空き領域は最大64MiB、超える設定値も64に丸める。
        from_env("ISUREAL_IMAGE_PACK_POOL_MB", MAX_CAPACITY)
    });
    POOL.as_ref()
}

/// Export's coalesced reads have a separate idle budget and cannot evict GET buffers.
pub(super) fn configured_export() -> Option<&'static Arc<ReadPool>> {
    static POOL: LazyLock<Option<Arc<ReadPool>>> = LazyLock::new(|| {
        from_env(
            "ISUREAL_IMAGE_PACK_EXPORT_POOL_MB",
            super::COALESCE_MAX as usize,
        )
    });
    POOL.as_ref()
}

#[derive(Default)]
struct Idle {
    buffers: [Vec<Vec<u8>>; CLASSES],
    bytes: usize,
}

pub(super) struct ReadPool {
    limit: usize,
    max_read: usize,
    idle: Mutex<Idle>,
}

impl ReadPool {
    fn new(limit: usize, max_read: usize) -> Self {
        Self {
            limit,
            max_read,
            idle: Mutex::new(Idle::default()),
        }
    }

    pub(super) fn read(
        self: &Arc<Self>,
        file: &File,
        len: usize,
        offset: u64,
    ) -> std::io::Result<Bytes> {
        if len == 0 || len > self.max_read || len.next_power_of_two().max(MIN_CAPACITY) > self.limit
        {
            return super::read_exact_uninit(file, len, offset).map(Bytes::from);
        }
        let capacity = len.next_power_of_two().max(MIN_CAPACITY);
        let class = (capacity / MIN_CAPACITY).trailing_zeros() as usize;
        let cached = {
            let mut idle = self.idle.lock().unwrap();
            let data = idle.buffers[class].pop();
            if let Some(data) = &data {
                idle.bytes -= data.capacity();
            }
            data
        };
        let mut owner = ReadBuffer {
            data: cached.unwrap_or_else(|| Vec::with_capacity(capacity)),
            pool: Arc::clone(self),
            class,
        };
        // 失敗時も owner が領域を返す。全体が読めるまで長さは0なので、前の画像は応答に出ない。
        super::read_exact_into(file, &mut owner.data, len, offset)?;
        Ok(Bytes::from_owner(owner))
    }
}

struct ReadBuffer {
    data: Vec<u8>,
    pool: Arc<ReadPool>,
    class: usize,
}

impl AsRef<[u8]> for ReadBuffer {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

impl Drop for ReadBuffer {
    fn drop(&mut self) {
        // Bytes の clone/slice を含む最後の参照が消えた時だけ呼ばれる。
        if let Ok(mut idle) = self.pool.idle.lock()
            && self.data.capacity() <= self.pool.limit - idle.bytes
        {
            self.data.clear();
            idle.bytes += self.data.capacity();
            idle.buffers[self.class].push(std::mem::take(&mut self.data));
        }
    }
}

#[cfg(test)]
mod tests;
