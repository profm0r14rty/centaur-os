//! State machine for a pending ring operation.
//!
//! The kernel keeps one of these per admitted operation. Every transition is a
//! compare-and-swap on a single byte, so two contexts (a canceller and a
//! completer, or a waker and a timeout) can race without ever producing two
//! completions. The rules are pure data here so they can be exhaustively tested
//! on the host and model-checked with loom.

/// Lifecycle of a kernel-owned operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum OpState {
    /// Admitted and not yet started; the submitter still owns the transition.
    Pending = 0,
    /// Registered on a wait list or a deadline, waiting for an event.
    Waiting = 1,
    /// Owned by a worker or by an inline completion path.
    Running = 2,
    /// Finished with a result that is in the completion stash.
    Completed = 3,
    /// Cancelled before it started; a completion is in the stash.
    Cancelled = 4,
    /// The slot is free for reuse.
    Freed = 5,
}

impl OpState {
    /// Decode the atomic representation. Anything outside the enum is treated as
    /// [`OpState::Freed`], which no transition ever accepts.
    pub const fn from_raw(raw: u8) -> Self {
        match raw {
            0 => Self::Pending,
            1 => Self::Waiting,
            2 => Self::Running,
            3 => Self::Completed,
            4 => Self::Cancelled,
            _ => Self::Freed,
        }
    }

    /// The atomic representation.
    pub const fn raw(self) -> u8 {
        self as u8
    }

    /// Whether the operation still owns memory that must be released.
    pub const fn is_live(self) -> bool {
        matches!(self, Self::Pending | Self::Waiting | Self::Running)
    }

    /// Whether a completion has already been posted.
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Cancelled)
    }
}

/// What a caller is allowed to do next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transition {
    /// The caller won the race and must perform `next`.
    Allowed(OpState),
    /// The caller lost the race; another context owns the operation.
    Denied,
}

/// Start or resume an operation: `Pending | Waiting -> Running`.
pub const fn begin(state: OpState) -> Transition {
    match state {
        OpState::Pending | OpState::Waiting => Transition::Allowed(OpState::Running),
        _ => Transition::Denied,
    }
}

/// Park an operation after an attempt that would block:
/// `Pending | Running -> Waiting`.
///
/// A freshly admitted operation is `Pending` when its first attempt blocks, so
/// the transition accepts both states.
pub const fn park(state: OpState) -> Transition {
    match state {
        OpState::Pending | OpState::Running => Transition::Allowed(OpState::Waiting),
        _ => Transition::Denied,
    }
}

/// Complete an operation with a result: `Running -> Completed`.
pub const fn complete(state: OpState) -> Transition {
    match state {
        OpState::Running => Transition::Allowed(OpState::Completed),
        _ => Transition::Denied,
    }
}

/// Cancel an operation that has not started: `Pending | Waiting -> Cancelled`.
///
/// A `Running` operation cannot be cancelled: its buffer may be under a worker's
/// copy, so the canceller is told to give up (`-EALREADY`) instead of freeing
/// memory the worker still uses.
pub const fn cancel(state: OpState) -> Transition {
    match state {
        OpState::Pending | OpState::Waiting => Transition::Allowed(OpState::Cancelled),
        _ => Transition::Denied,
    }
}

/// Release a finished operation: `Completed | Cancelled -> Freed`.
pub const fn release(state: OpState) -> Transition {
    match state {
        OpState::Completed | OpState::Cancelled => Transition::Allowed(OpState::Freed),
        _ => Transition::Denied,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [OpState; 6] = [
        OpState::Pending,
        OpState::Waiting,
        OpState::Running,
        OpState::Completed,
        OpState::Cancelled,
        OpState::Freed,
    ];

    #[test]
    fn begin_and_park_round_trip() {
        assert_eq!(
            begin(OpState::Pending),
            Transition::Allowed(OpState::Running)
        );
        assert_eq!(
            begin(OpState::Waiting),
            Transition::Allowed(OpState::Running)
        );
        assert_eq!(
            park(OpState::Running),
            Transition::Allowed(OpState::Waiting)
        );
        assert_eq!(begin(OpState::Running), Transition::Denied);
        assert_eq!(
            park(OpState::Pending),
            Transition::Allowed(OpState::Waiting)
        );
        assert_eq!(park(OpState::Waiting), Transition::Denied);
    }

    #[test]
    fn exactly_one_completion_path() {
        // A completion is only reachable from Running.
        for state in ALL {
            let expected = if state == OpState::Running {
                Transition::Allowed(OpState::Completed)
            } else {
                Transition::Denied
            };
            assert_eq!(complete(state), expected, "complete from {state:?}");
        }
        // A cancellation is only reachable before an operation starts.
        for state in ALL {
            let expected = match state {
                OpState::Pending | OpState::Waiting => Transition::Allowed(OpState::Cancelled),
                _ => Transition::Denied,
            };
            assert_eq!(cancel(state), expected, "cancel from {state:?}");
        }
    }

    #[test]
    fn terminal_states_never_transition() {
        for state in [OpState::Completed, OpState::Cancelled, OpState::Freed] {
            assert_eq!(begin(state), Transition::Denied);
            assert_eq!(park(state), Transition::Denied);
            assert_eq!(complete(state), Transition::Denied);
            assert_eq!(cancel(state), Transition::Denied);
        }
        assert_eq!(
            release(OpState::Completed),
            Transition::Allowed(OpState::Freed)
        );
        assert_eq!(
            release(OpState::Cancelled),
            Transition::Allowed(OpState::Freed)
        );
        for state in [
            OpState::Pending,
            OpState::Waiting,
            OpState::Running,
            OpState::Freed,
        ] {
            assert_eq!(release(state), Transition::Denied);
        }
    }

    #[test]
    fn raw_round_trips_and_unknown_values_are_dead() {
        for state in ALL {
            assert_eq!(OpState::from_raw(state.raw()), state);
        }
        for raw in 6u8..=255 {
            assert_eq!(OpState::from_raw(raw), OpState::Freed);
            assert!(release(OpState::from_raw(raw)) == Transition::Denied);
        }
    }

    #[test]
    fn live_and_terminal_are_disjoint() {
        for state in ALL {
            assert!(!(state.is_live() && state.is_terminal()), "{state:?}");
        }
        assert!(OpState::Pending.is_live());
        assert!(OpState::Waiting.is_live());
        assert!(OpState::Running.is_live());
        assert!(OpState::Completed.is_terminal());
        assert!(OpState::Cancelled.is_terminal());
    }
}
