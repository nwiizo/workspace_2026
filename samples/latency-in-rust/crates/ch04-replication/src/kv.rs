//! A primary that pushes writes to replicas over loopback TCP (section 4.8),
//! acknowledging the client after zero, a majority, or all replica
//! acknowledgements (sections 4.5 and 4.7).
//!
//! Each replica emulates its distance with a round-trip time: a write becomes
//! visible at the replica half a round trip after the primary sent it, and the
//! acknowledgement reaches the primary after the full round trip. Writes are
//! applied in order, so a stalled replica delays every write queued behind it.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use latency_measure::sleep_until;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use crate::quorum::majority_acks;

/// How many replica acknowledgements the primary waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ack {
    /// Asynchronous replication: acknowledge immediately.
    None,
    /// Majority quorum of primary plus replicas.
    Majority,
    /// Synchronous replication to every replica.
    All,
}

/// Distance and occasional stalls of one replica.
#[derive(Debug, Clone, Copy)]
pub struct ReplicaProfile {
    pub rtt: Duration,
    /// Probability that applying a write stalls, and for how long.
    pub stall: (f64, Duration),
}

type Store = Arc<Mutex<HashMap<u64, u64>>>;

/// A running replica: its address and the data it has applied.
pub struct Replica {
    pub addr: SocketAddr,
    store: Store,
}

impl Replica {
    /// Value the replica currently holds for `key`.
    pub fn read(&self, key: u64) -> Option<u64> {
        lock(&self.store).get(&key).copied()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    // A panic elsewhere cannot leave a half-written map entry, so the data stays usable.
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

const MESSAGE: usize = 32;

/// Starts a replica. `base` is the clock both sides measure send times from.
pub fn spawn_replica(profile: ReplicaProfile, base: Instant, seed: u64) -> io::Result<Replica> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let store: Store = Arc::default();
    let replica_store = Arc::clone(&store);
    thread::spawn(move || -> io::Result<()> {
        let (mut stream, _) = listener.accept()?;
        stream.set_nodelay(true)?;
        let mut rng = StdRng::seed_from_u64(seed);
        let mut message = [0u8; MESSAGE];
        let mut ready_at = base;
        loop {
            if stream.read_exact(&mut message).is_err() {
                return Ok(());
            }
            let field = |i: usize| {
                let mut bytes = [0u8; 8];
                bytes.copy_from_slice(&message[i * 8..i * 8 + 8]);
                u64::from_le_bytes(bytes)
            };
            let (seq, key, value, sent) = (field(0), field(1), field(2), field(3));
            let mut visible = base + Duration::from_nanos(sent) + profile.rtt / 2;
            if rng.random::<f64>() < profile.stall.0 {
                visible += profile.stall.1;
            }
            // In-order apply: a write cannot become visible before the previous one.
            ready_at = ready_at.max(visible);
            sleep_until(ready_at);
            lock(&replica_store).insert(key, value);
            sleep_until(ready_at + profile.rtt / 2);
            stream.write_all(&seq.to_le_bytes())?;
        }
    });
    Ok(Replica { addr, store })
}

type AckCounts = Arc<(Mutex<HashMap<u64, usize>>, Condvar)>;

/// The primary: holds the data, replicates every write, counts acknowledgements.
pub struct Primary {
    links: Vec<Mutex<TcpStream>>,
    acks: AckCounts,
    base: Instant,
    next_seq: AtomicU64,
}

impl Primary {
    pub fn connect(replicas: &[&Replica], base: Instant) -> io::Result<Self> {
        let acks: AckCounts = Arc::default();
        let mut links = Vec::with_capacity(replicas.len());
        for replica in replicas {
            let stream = TcpStream::connect(replica.addr)?;
            stream.set_nodelay(true)?;
            let mut reader = stream.try_clone()?;
            let acks = Arc::clone(&acks);
            thread::spawn(move || {
                let mut seq = [0u8; 8];
                while reader.read_exact(&mut seq).is_ok() {
                    let (counts, arrived) = &*acks;
                    *lock(counts).entry(u64::from_le_bytes(seq)).or_insert(0) += 1;
                    arrived.notify_all();
                }
            });
            links.push(Mutex::new(stream));
        }
        Ok(Self {
            links,
            acks,
            base,
            next_seq: AtomicU64::new(1),
        })
    }

    /// Writes `key = value`, returning once `ack` replica acknowledgements arrived.
    pub fn put(&self, key: u64, value: u64, ack: Ack) -> io::Result<()> {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let sent = u64::try_from(self.base.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let mut message = [0u8; MESSAGE];
        for (i, field) in [seq, key, value, sent].into_iter().enumerate() {
            message[i * 8..i * 8 + 8].copy_from_slice(&field.to_le_bytes());
        }
        for link in &self.links {
            lock(link).write_all(&message)?;
        }
        let needed = match ack {
            Ack::None => 0,
            Ack::Majority => majority_acks(self.links.len() + 1),
            Ack::All => self.links.len(),
        };
        let (counts, arrived) = &*self.acks;
        let mut counts = lock(counts);
        while counts.get(&seq).copied().unwrap_or(0) < needed {
            counts = arrived
                .wait(counts)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(ms: u64) -> ReplicaProfile {
        ReplicaProfile {
            rtt: Duration::from_millis(ms),
            stall: (0.0, Duration::ZERO),
        }
    }

    #[test]
    fn write_latency_follows_the_acknowledgement_policy() {
        let base = Instant::now();
        let replicas: Vec<Replica> = [2, 10, 30, 60]
            .into_iter()
            .enumerate()
            .map(|(i, ms)| spawn_replica(profile(ms), base, i as u64).expect("replica starts"))
            .collect();
        let refs: Vec<&Replica> = replicas.iter().collect();
        let primary = Primary::connect(&refs, base).expect("primary connects");
        let time = |key, ack| {
            let started = Instant::now();
            primary.put(key, key, ack).expect("put succeeds");
            started.elapsed()
        };
        assert!(time(1, Ack::None) < Duration::from_millis(2));
        // Five nodes: the primary plus the two fastest replicas (2 ms, 10 ms).
        let majority = time(2, Ack::Majority);
        assert!(majority >= Duration::from_millis(10) && majority < Duration::from_millis(25));
        assert!(time(3, Ack::All) >= Duration::from_millis(60));
    }

    #[test]
    fn asynchronous_writes_are_not_yet_visible_at_replicas() {
        let base = Instant::now();
        let replica = spawn_replica(profile(20), base, 0).expect("replica starts");
        let primary = Primary::connect(&[&replica], base).expect("primary connects");
        primary.put(7, 42, Ack::None).expect("put succeeds");
        assert_eq!(replica.read(7), None);
        primary.put(8, 43, Ack::All).expect("put succeeds");
        assert_eq!(replica.read(7), Some(42));
        assert_eq!(replica.read(8), Some(43));
    }
}
