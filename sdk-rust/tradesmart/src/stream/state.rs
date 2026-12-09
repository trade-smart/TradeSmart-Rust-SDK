//! The stream state machine (contract §9.6): `DISCONNECTED → CONNECTING → AUTHENTICATING → CONNECTED`; on loss
//! `CONNECTED → RECONNECTING → CONNECTED`; any state but `CLOSED` → `CLOSED` (terminal). A state never changes to
//! itself, so each transition is reported once.

use std::sync::atomic::{AtomicU8, Ordering};

use crate::models::StreamState;

/// Whether §9.6 allows `from → to`.
pub(crate) fn transition_allowed(from: StreamState, to: StreamState) -> bool {
    use StreamState::{Authenticating, Closed, Connected, Connecting, Disconnected, Reconnecting};
    if from == Closed || from == to {
        return false;
    }
    match to {
        Closed => true,
        Connecting => from == Disconnected,
        Authenticating => from == Connecting,
        Connected => matches!(from, Authenticating | Reconnecting),
        Reconnecting => from == Connected,
        Disconnected => false,
    }
}

/// The current state of one stream, readable from any thread without a lock. The engine changes it only under its
/// own lock (so a change and its report stay in order with the messages); [`StateCell::transition`] refuses a
/// transition §9.6 does not allow.
#[derive(Debug)]
pub(crate) struct StateCell(AtomicU8);

impl StateCell {
    /// A cell in `DISCONNECTED`.
    pub(crate) fn new() -> Self {
        Self(AtomicU8::new(code(StreamState::Disconnected)))
    }

    /// The current state.
    pub(crate) fn get(&self) -> StreamState {
        state_of(self.0.load(Ordering::Acquire))
    }

    /// Moves to `next` when §9.6 allows it; reports whether the state changed.
    pub(crate) fn transition(&self, next: StreamState) -> bool {
        if !transition_allowed(self.get(), next) {
            return false;
        }
        self.0.store(code(next), Ordering::Release);
        true
    }
}

const ALL: [StreamState; 6] = [
    StreamState::Disconnected,
    StreamState::Connecting,
    StreamState::Authenticating,
    StreamState::Connected,
    StreamState::Reconnecting,
    StreamState::Closed,
];

fn code(state: StreamState) -> u8 {
    match state {
        StreamState::Disconnected => 0,
        StreamState::Connecting => 1,
        StreamState::Authenticating => 2,
        StreamState::Connected => 3,
        StreamState::Reconnecting => 4,
        StreamState::Closed => 5,
    }
}

fn state_of(code: u8) -> StreamState {
    ALL.get(usize::from(code))
        .copied()
        .unwrap_or(StreamState::Closed)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::*;
    use StreamState::*;

    /// Every allowed transition of §9.6; every other pair is forbidden.
    const ALLOWED: [(StreamState, StreamState); 10] = [
        (Disconnected, Connecting),
        (Connecting, Authenticating),
        (Authenticating, Connected),
        (Connected, Reconnecting),
        (Reconnecting, Connected),
        (Disconnected, Closed),
        (Connecting, Closed),
        (Authenticating, Closed),
        (Connected, Closed),
        (Reconnecting, Closed),
    ];

    #[test]
    fn every_pair_is_allowed_exactly_as_the_contract_says() {
        for from in ALL {
            for to in ALL {
                assert_eq!(
                    transition_allowed(from, to),
                    ALLOWED.contains(&(from, to)),
                    "{from:?} -> {to:?}"
                );
            }
        }
    }

    #[test]
    fn closed_is_terminal_and_a_state_never_changes_to_itself() {
        for to in ALL {
            assert!(!transition_allowed(Closed, to), "{to:?}");
            assert!(!transition_allowed(to, to), "{to:?}");
        }
    }

    #[test]
    fn the_cell_follows_a_whole_life_and_refuses_forbidden_steps() {
        let cell = StateCell::new();
        assert_eq!(cell.get(), Disconnected);
        assert!(!cell.transition(Connected));
        assert!(!cell.transition(Reconnecting));
        for next in [
            Connecting,
            Authenticating,
            Connected,
            Reconnecting,
            Connected,
        ] {
            assert!(cell.transition(next), "{next:?}");
            assert_eq!(cell.get(), next);
        }
        assert!(!cell.transition(Connected));
        assert!(!cell.transition(Authenticating));
        assert!(cell.transition(Closed));
        for next in ALL {
            assert!(!cell.transition(next), "{next:?}");
        }
        assert_eq!(cell.get(), Closed);
    }

    #[test]
    fn codes_round_trip() {
        for state in ALL {
            assert_eq!(state_of(code(state)), state);
        }
    }
}
