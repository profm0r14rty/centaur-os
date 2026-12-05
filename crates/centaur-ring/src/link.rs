//! Linked submission chains.
//!
//! A chain is a run of SQEs whose predecessors carry `RING_SQE_F_LINK`. Members
//! start one at a time: the successor is admitted only after the current member
//! completes with a non-negative result. A failure (including a deadline expiry)
//! stops the chain and completes every remaining member with `-ECANCELED`
//! without executing it.
//!
//! The bookkeeping lives here so the gating rules can be tested on the host
//! without a scheduler, a timer, or a ring.

/// What the caller must do after a chain step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Start the next member now.
    StartNext,
    /// The chain is finished; nothing remains.
    Finish,
    /// Fail the chain: post this many `-ECANCELED` completions for members that
    /// never started.
    FailRest(u32),
}

/// Bookkeeping for one linked chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chain {
    remaining: u32,
    failed: bool,
    deadline: u64,
    started: bool,
}

impl Chain {
    /// Create a chain of `members` operations (at least one).
    pub const fn new(members: u32) -> Self {
        Self {
            remaining: if members == 0 { 1 } else { members },
            failed: false,
            deadline: 0,
            started: false,
        }
    }

    /// Members whose completion has not been posted yet.
    pub const fn remaining(&self) -> u32 {
        self.remaining
    }

    /// Whether the chain has been failed.
    pub const fn failed(&self) -> bool {
        self.failed
    }

    /// Absolute deadline in ticks, or zero when unarmed.
    pub const fn deadline(&self) -> u64 {
        self.deadline
    }

    /// Mark that the first member has been admitted.
    pub fn start(&mut self) {
        self.started = true;
    }

    /// Arm or clear the deadline. Returns the value now in force.
    pub fn arm(&mut self, absolute_tick: u64) -> u64 {
        self.deadline = absolute_tick;
        self.deadline
    }

    /// Whether an armed deadline has passed.
    pub const fn expired(&self, now: u64) -> bool {
        self.deadline != 0 && now >= self.deadline
    }

    /// Record a successful member completion.
    ///
    /// A member that was never started cannot succeed, so an unstarted chain
    /// reports `Finish` only after `start`.
    pub fn member_succeeded(&mut self) -> Step {
        if self.failed {
            return Step::Finish;
        }
        if !self.started {
            self.started = true;
        }
        self.remaining = self.remaining.saturating_sub(1);
        if self.remaining == 0 {
            self.deadline = 0;
            Step::Finish
        } else {
            Step::StartNext
        }
    }

    /// Fail the chain. Returns how many members still need `-ECANCELED`.
    ///
    /// Failing twice reports zero the second time; the kernel uses that to
    /// guarantee one completion per member.
    pub fn fail(&mut self) -> u32 {
        if self.failed {
            return 0;
        }
        self.failed = true;
        self.deadline = 0;
        let rest = self.remaining.saturating_sub(1);
        self.remaining = 0;
        rest
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_success_chain_starts_every_member_in_order() {
        let mut chain = Chain::new(3);
        assert_eq!(chain.remaining(), 3);
        chain.start();
        assert_eq!(chain.member_succeeded(), Step::StartNext);
        assert_eq!(chain.member_succeeded(), Step::StartNext);
        assert_eq!(chain.member_succeeded(), Step::Finish);
        assert_eq!(chain.remaining(), 0);
        assert!(!chain.failed());
    }

    #[test]
    fn a_single_member_chain_finishes_immediately() {
        let mut chain = Chain::new(1);
        assert_eq!(chain.member_succeeded(), Step::Finish);
        assert_eq!(chain.remaining(), 0);
    }

    #[test]
    fn a_zero_member_chain_is_treated_as_one() {
        let mut chain = Chain::new(0);
        assert_eq!(chain.remaining(), 1);
        assert_eq!(chain.member_succeeded(), Step::Finish);
    }

    #[test]
    fn failure_stops_the_chain_and_counts_the_rest() {
        let mut chain = Chain::new(4);
        chain.start();
        assert_eq!(chain.member_succeeded(), Step::StartNext);
        // Members 3 and 4 have not started; one member is running.
        assert_eq!(chain.fail(), 2);
        assert!(chain.failed());
        assert_eq!(chain.remaining(), 0);
        // A second failure must not produce more completions.
        assert_eq!(chain.fail(), 0);
        // A late success from the cancelled member is harmless.
        assert_eq!(chain.member_succeeded(), Step::Finish);
    }

    #[test]
    fn deadline_expiry_is_absolute_and_clears_on_finish() {
        let mut chain = Chain::new(2);
        chain.start();
        assert_eq!(chain.arm(100), 100);
        assert!(!chain.expired(99));
        assert!(chain.expired(100));
        assert!(chain.expired(101));
        assert_eq!(chain.member_succeeded(), Step::StartNext);
        assert_eq!(chain.member_succeeded(), Step::Finish);
        assert_eq!(chain.deadline(), 0);
        assert!(!chain.expired(200));
    }

    #[test]
    fn an_unarmed_chain_never_expires() {
        let chain = Chain::new(2);
        assert!(!chain.expired(0));
        assert!(!chain.expired(u64::MAX));
    }

    #[test]
    fn clearing_a_deadline_disarms_it() {
        let mut chain = Chain::new(2);
        chain.arm(50);
        assert_eq!(chain.arm(0), 0);
        assert!(!chain.expired(60));
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(crate::test_config::proptest_cases(256)))]
        #[test]
        fn every_member_is_accounted_for(members in 1u32..=64, fail_after in 0u32..=80) {
            let mut chain = Chain::new(members);
            chain.start();
            let mut completed = 0u32;
            loop {
                if completed == fail_after && completed < members {
                    // The member that is running is cancelled with the rest.
                    let rest = chain.fail();
                    assert_eq!(completed + rest + 1, members);
                    assert_eq!(chain.remaining(), 0);
                    break;
                }
                match chain.member_succeeded() {
                    Step::StartNext => completed += 1,
                    Step::Finish => {
                        completed += 1;
                        assert_eq!(completed, members);
                        assert_eq!(chain.remaining(), 0);
                        break;
                    }
                    Step::FailRest(_) => panic!("a healthy chain never fails"),
                }
            }
        }
    }
}
