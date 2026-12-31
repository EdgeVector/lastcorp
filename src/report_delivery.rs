//! Disconnected filing state transitions. No external filing is performed here.
//!
//! An uncertain create must be reconciled by an authorized operator; neither
//! an empty search nor a timeout proves that no issue was created.

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FilingState {
    NotStarted,
    InFlight,
    Unknown,
    Filed { destination: String, issue: String },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FilingEvent {
    /// Admission must already be serialized with current reporting authority.
    Begin,
    /// The external destination confirmed the created issue identity.
    Confirmed { destination: String, issue: String },
    /// Includes timeout, lost response, crash recovery, or ambiguous failure.
    OutcomeUnknown,
    /// An authorized reconciliation confirmed the external issue identity.
    Reconciled { destination: String, issue: String },
}

/// Invalid transitions leave the state unchanged and return false. In
/// particular, Unknown cannot begin again automatically.
pub fn apply(state: &mut FilingState, event: FilingEvent) -> bool {
    let next = match (&*state, event) {
        (FilingState::NotStarted, FilingEvent::Begin) => FilingState::InFlight,
        (FilingState::InFlight, FilingEvent::OutcomeUnknown) => FilingState::Unknown,
        (FilingState::InFlight, FilingEvent::Confirmed { destination, issue })
        | (FilingState::Unknown, FilingEvent::Reconciled { destination, issue })
            if !destination.is_empty() && !issue.is_empty() =>
        {
            FilingState::Filed { destination, issue }
        }
        _ => return false,
    };
    *state = next;
    true
}
