use super::*;
use crate::replica::relationship_ack::RelationshipAck;

// A friendship affects visibility at distance two, and recommendation connection
// scores at distance three. The changed edge is one step of that three-step walk,
// so readers can be at most two friendships away from either endpoint.
pub(super) fn scope(inner: &Inner, a: &str, b: &str) -> RelationshipAck {
    let mut ack = RelationshipAck::ASIA;
    // Bound work under Inner's write lock; high-degree graphs use the original
    // all-replica barrier instead of delaying every reader while being scanned.
    let mut remaining = 4096usize;
    let mut include = |ack: &mut RelationshipAck, id: &str| {
        if remaining == 0 {
            *ack = RelationshipAck::ALL;
            return;
        }
        remaining -= 1;
        ack.include(inner.users.get(id).map(|user| user.region.as_str()));
    };
    for endpoint in [a, b] {
        include(&mut ack, endpoint);
        if ack.all() {
            return ack;
        }
        for friend in inner.friends.get(endpoint).into_iter().flat_map(|ids| ids.iter()) {
            include(&mut ack, friend);
            if ack.all() {
                return ack;
            }
            for other in inner.friends.get(friend).into_iter().flat_map(|ids| ids.iter()) {
                include(&mut ack, other);
                if ack.all() {
                    return ack;
                }
            }
        }
    }
    ack
}

#[cfg(test)]
mod tests;
