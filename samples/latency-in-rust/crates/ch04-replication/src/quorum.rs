//! Write latency of a primary that waits for `acks` of its replicas.
//!
//! The primary counts itself, so a majority of `n` nodes needs `n / 2`
//! replica acknowledgements. The write finishes when the `acks`-th fastest
//! replica answers.

use std::time::Duration;

/// Replica acknowledgements a primary needs for a majority of `nodes`.
pub fn majority_acks(nodes: usize) -> usize {
    nodes / 2
}

/// Node failures a majority quorum of `nodes` tolerates.
pub fn tolerated_failures(nodes: usize) -> usize {
    nodes.saturating_sub(1) / 2
}

/// Time until `acks` of the replicas with these round trips have answered.
pub fn wait_for(replica_rtts: &[Duration], acks: usize) -> Option<Duration> {
    if acks == 0 {
        return Some(Duration::ZERO);
    }
    let mut sorted = replica_rtts.to_vec();
    sorted.sort_unstable();
    sorted.get(acks - 1).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(values: &[u64]) -> Vec<Duration> {
        values.iter().copied().map(Duration::from_millis).collect()
    }

    #[test]
    fn two_f_plus_one() {
        assert_eq!([3, 4, 5, 7].map(tolerated_failures), [1, 1, 2, 3]);
        assert_eq!([3, 4, 5].map(majority_acks), [1, 2, 2]);
    }

    #[test]
    fn quorum_waits_for_the_kth_fastest_replica() {
        let rtts = ms(&[80, 1, 20, 3]);
        assert_eq!(wait_for(&rtts, 0), Some(Duration::ZERO));
        assert_eq!(
            wait_for(&rtts, majority_acks(5)),
            Some(Duration::from_millis(3))
        );
        assert_eq!(wait_for(&rtts, 4), Some(Duration::from_millis(80)));
    }

    #[test]
    fn a_fourth_node_adds_latency_but_no_fault_tolerance() {
        // Three nodes: wait for the faster of two replicas. Four nodes: the second of three.
        let three = wait_for(&ms(&[1, 20]), majority_acks(3));
        let four = wait_for(&ms(&[1, 20, 40]), majority_acks(4));
        assert_eq!(three, Some(Duration::from_millis(1)));
        assert_eq!(four, Some(Duration::from_millis(20)));
        assert_eq!(tolerated_failures(3), tolerated_failures(4));
    }
}
