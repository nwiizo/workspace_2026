//! Private response metadata for relationship writes. Request headers cannot opt out.
use axum::response::Response;

#[derive(Clone, Copy, Debug)]
pub(crate) struct RelationshipAck(u8);

impl RelationshipAck {
    pub(crate) const UNCHANGED: Self = Self(0);
    pub(crate) const ALL: Self = Self(7);
    pub(crate) const ASIA: Self = Self(1);

    pub(crate) fn include(&mut self, region: Option<&str>) {
        self.0 |= match region {
            Some("asia") => 1,
            Some("europe") => 2,
            Some("america") => 4,
            _ => 7,
        };
    }

    pub(crate) fn all(self) -> bool {
        self.0 == Self::ALL.0
    }

    pub(super) fn changed(self) -> bool {
        self.0 != 0
    }

    pub(crate) fn needs(self, region: Option<&str>) -> bool {
        match region {
            Some("europe") => self.0 & 2 != 0,
            Some("america") => self.0 & 4 != 0,
            // Asia and unclassified replicas can serve other regions as well.
            _ => true,
        }
    }
}

pub(crate) fn response(mut response: Response, ack: Option<RelationshipAck>) -> Response {
    if let Some(ack) = ack {
        response.extensions_mut().insert(ack);
    }
    response
}

#[cfg(test)]
mod tests;
