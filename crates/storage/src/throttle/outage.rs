//! A host or bucket that cannot be reached (#1560): beside the back-off in
//! one [`HostThrottle`], for a store with a fallback source to read
//! (`fallback.rs`). A store without one goes on as before: nothing here
//! holds or fails a request.
//!
//! [`super::Throttled`] reports every attempt, object_store's retries
//! included: one without an answer (refused, reset, no DNS, timed out) or
//! answered with a 5xx that is no throttling is a failure, any other answer
//! ends the run. After [`OUTAGE_TRIGGER`] failures in a row the host is
//! down for [`COOL_DOWN`]. Then one read at a time is let through as a
//! [`Trial`]: an answer ends the outage, a failure, or
//! [`TRIAL_PATIENCE`] without an answer, starts another cool-down.

use std::time::Duration;

use tokio::time::Instant;

use super::HostThrottle;

/// Failures in a row that make a host down. One read's first attempts are
/// enough, so it can still move to a fallback within a request's deadline.
pub(crate) const OUTAGE_TRIGGER: u32 = 3;

/// How long a host that is down gets no read before a trial.
pub(crate) const COOL_DOWN: Duration = Duration::from_secs(30);

/// How long a trial waits for the host's first answer: the read it is has a
/// request's deadline to meet on the fallback.
pub(crate) const TRIAL_PATIENCE: Duration = Duration::from_millis(1500);

/// Why a source is better left alone for now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Trouble {
    /// It throttles: it asked for fewer requests.
    Throttled,
    /// It gives no usable answer.
    Unreachable,
}

impl Trouble {
    /// As `/metrics` names it.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Trouble::Throttled => "throttled",
            Trouble::Unreachable => "unreachable",
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct Outage {
    /// Failures since the last usable answer.
    failures: u32,
    /// Usable answers so far.
    answers: u64,
    down: Option<Down>,
    /// Trials so far, the last one's number.
    trials: u64,
}

#[derive(Debug)]
struct Down {
    /// When the cool-down ends.
    until: Instant,
    /// The trial under way.
    trial: Option<u64>,
}

impl HostThrottle {
    /// An attempt had no usable answer.
    pub(crate) fn failed(&self) {
        let now = Instant::now();
        let mut state = self.state();
        let until = now + state.timing.cool_down;
        let outage = &mut state.outage;
        outage.failures = outage.failures.saturating_add(1);
        match &mut outage.down {
            // A late failure of a read sent before the outage changes nothing.
            Some(down) if now < down.until => return,
            None if outage.failures < OUTAGE_TRIGGER => return,
            down => *down = Some(Down { until, trial: None }),
        }
        drop(state);
        self.troubles.notify_waiters();
    }

    /// The host answered, if only to refuse: it is not down.
    pub(crate) fn answered(&self) {
        let outage = &mut self.state().outage;
        outage.failures = 0;
        outage.answers += 1;
        outage.down = None;
    }

    /// The usable answers so far: compare two readings.
    pub(crate) fn usable_answers(&self) -> u64 {
        self.state().outage.answers
    }

    /// Why the host is better left alone now. One that is down stays so
    /// after its cool-down, until a [`Trial`] shows otherwise.
    pub(crate) fn trouble(&self) -> Option<Trouble> {
        if self.state().outage.down.is_some() {
            return Some(Trouble::Unreachable);
        }
        self.backing_off().then_some(Trouble::Throttled)
    }

    /// Whether the host's cool-down lasts.
    pub(crate) fn cooling_down(&self) -> bool {
        let state = self.state();
        let down = state.outage.down.as_ref();
        down.is_some_and(|down| Instant::now() < down.until)
    }

    /// Wait until the host is in trouble, and say which.
    pub(crate) async fn trouble_begins(&self) -> Trouble {
        loop {
            let told = self.troubles.notified();
            tokio::pin!(told);
            told.as_mut().enable();
            if let Some(trouble) = self.trouble() {
                return trouble;
            }
            told.await;
        }
    }

    /// Leave to try a host that is down: once its cool-down is over, and to
    /// one read at a time.
    pub(crate) fn trial(&self) -> Option<Trial<'_>> {
        let mut state = self.state();
        let outage = &mut state.outage;
        let down = outage.down.as_mut()?;
        if down.trial.is_some() || Instant::now() < down.until {
            return None;
        }
        outage.trials += 1;
        down.trial = Some(outage.trials);
        Some(Trial(self, outage.trials))
    }
}

/// The one read trying a host that was down. Dropped without a verdict, it
/// leaves the trial to the next read.
pub(crate) struct Trial<'a>(&'a HostThrottle, u64);

impl Trial<'_> {
    /// Wait until the trial has failed; for ever if the host answers.
    pub(crate) async fn fails(&self) {
        let failed = async {
            loop {
                let told = self.0.troubles.notified();
                tokio::pin!(told);
                told.as_mut().enable();
                if !self.under_way() && self.0.cooling_down() {
                    return;
                }
                told.await;
            }
        };
        if tokio::time::timeout(TRIAL_PATIENCE, failed).await.is_err() {
            if !self.under_way() {
                // It answered: the read may take its time.
                return std::future::pending().await;
            }
            self.0.failed();
        }
    }

    fn under_way(&self) -> bool {
        let state = self.0.state();
        let down = state.outage.down.as_ref();
        down.is_some_and(|down| down.trial == Some(self.1))
    }
}

impl Drop for Trial<'_> {
    fn drop(&mut self) {
        if let Some(down) = &mut self.0.state().outage.down {
            if down.trial == Some(self.1) {
                down.trial = None;
            }
        }
    }
}
