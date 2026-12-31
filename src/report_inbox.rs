//! Disconnected decision logic for a private reporting inbox.
//!
//! This module provides no transport, authorization, persistence, or receipt
//! authentication. A future adapter must serialize current authorization and
//! uniqueness with its atomic inbox-and-receipt commit. In particular, a write
//! acknowledgement alone does not establish survival of power loss.

/// The authenticated principal and the client-persisted operation identity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReportKey {
    pub sender: String,
    pub report_id: String,
}

/// An opaque digest of the exact versioned payload bytes. Its algorithm and
/// encoding must be agreed with the client before this module is connected.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PayloadDigest(pub Vec<u8>);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoredReceipt {
    pub key: ReportKey,
    pub digest: PayloadDigest,
    pub receipt_id: String,
}

/// An observation made at the authoritative serialization boundary.
/// `Absent` permits a conditional create only; it is not a negative receipt
/// lookup and does not establish that a prior in-flight request cannot commit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Observation {
    Existing(StoredReceipt),
    Absent,
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Admission {
    /// Attempt an atomic conditional create of both inbox item and receipt.
    AttemptCreate,
    /// Return this original receipt only after authenticating the response.
    Existing(StoredReceipt),
    Conflict,
    Unknown,
}

/// Decide how to handle a request after current reporting authorization has
/// been checked inside the same serialization boundary as the eventual write.
/// A failed conditional create or uncertain commit requires a fresh observation;
/// neither is permission to invent a receipt or to report absence.
pub fn decide_admission(key: &ReportKey, digest: &PayloadDigest, seen: Observation) -> Admission {
    match seen {
        Observation::Existing(receipt) if receipt.key != *key => Admission::Unknown,
        Observation::Existing(receipt) if receipt.digest == *digest => Admission::Existing(receipt),
        Observation::Existing(_) => Admission::Conflict,
        Observation::Absent => Admission::AttemptCreate,
        Observation::Unknown => Admission::Unknown,
    }
}
