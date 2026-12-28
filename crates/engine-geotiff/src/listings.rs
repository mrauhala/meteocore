//! What an engine remembers of its queries' on-demand STAC listings (#1418).
//!
//! The catalog keeps no record of what was listed, so a window whose listing
//! left nothing in it was listed again, from the first page, by every EDR
//! request that named it. [`WindowListings`] keeps three things per window:
//!
//! - the listing running now, which other queries over the window wait for;
//! - the progress of one its request's deadline stopped, which the next
//!   query goes on from, so a long window is read over several requests and
//!   none holds an EDR query slot past its deadline;
//! - that a page or time cap cut it (#1400), which refuses the window, and
//!   any window holding it, until [`REMEMBER`] has passed.

use std::collections::HashSet;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use ds_core::error::DataServerError;

use crate::stac::ListingProgress;

/// A query's `datetime`, ends included; `None` for a query without one.
pub(crate) type Window = Option<(DateTime<Utc>, DateTime<Utc>)>;

/// How long a cut is remembered, and a stopped listing's progress kept
/// after its last request. One listing then finds out whether the window
/// still does not fit.
const REMEMBER: Duration = Duration::from_secs(300);

/// Most stopped listings whose progress is kept. The oldest goes first.
const MAX_PAUSED: usize = 8;

/// Most STAC items the kept progress holds together, a few hundred bytes
/// each: what one listing may read at `STAC_MAX_PAGES` full pages. The
/// newest stopped listing is kept whatever it holds, or it would never end.
const MAX_PAUSED_ITEMS: usize = 100_000;

/// Most cuts remembered. The oldest goes first.
const MAX_CUTS: usize = 64;

/// Whether every listing of `window` lists at least what one of `cut` does:
/// the same window or one that holds it, so a cap that cut one cuts the
/// other too.
fn holds(window: Window, cut: Window) -> bool {
    match (window, cut) {
        (Some((start, end)), Some((cut_start, cut_end))) => start <= cut_start && cut_end <= end,
        (None, None) => true,
        _ => false,
    }
}

/// A listing its request's deadline stopped.
struct Paused {
    window: Window,
    progress: ListingProgress,
    at: Instant,
}

#[derive(Default)]
struct State {
    running: HashSet<Window>,
    /// Oldest first.
    paused: Vec<Paused>,
    /// Oldest first.
    cuts: Vec<(Window, Instant)>,
}

pub(crate) struct WindowListings {
    state: Mutex<State>,
    finished: Condvar,
    remember: Duration,
}

/// What [`WindowListings::claim`] found.
pub(crate) enum Claimed<'a> {
    /// The caller lists the window, going on from the claim's progress.
    List(ListingClaim<'a>),
    /// A cap cut the window's listing a short while ago: do not list it.
    Cut,
}

impl WindowListings {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::default(),
            finished: Condvar::new(),
            remember: REMEMBER,
        }
    }

    /// Replace [`REMEMBER`], so a test need not wait for it.
    #[cfg(test)]
    pub(crate) fn set_remember(&mut self, remember: Duration) {
        self.remember = remember;
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Take the listing of `window`, waiting for one another query is
    /// running. The wait ends at `until`, the request's deadline, with
    /// `DeadlineExceeded` and no claim. The caller checks after this whether
    /// the window still needs a listing: the one it waited for may have
    /// installed it.
    pub(crate) fn claim(
        &self,
        window: Window,
        until: Option<Instant>,
    ) -> Result<Claimed<'_>, DataServerError> {
        if let Some(claimed) = self.try_claim(&mut self.lock(), window) {
            return Ok(claimed);
        }
        // The listing waited for runs on this runtime, so its workers must
        // not all be parked here (root Critical Rule 7, #1200).
        tokio::task::block_in_place(|| {
            let mut state = self.lock();
            loop {
                if let Some(claimed) = self.try_claim(&mut state, window) {
                    return Ok(claimed);
                }
                state = match until {
                    None => self.finished.wait(state).unwrap_or_else(|e| e.into_inner()),
                    Some(until) => {
                        let left = until.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            return Err(DataServerError::DeadlineExceeded);
                        }
                        let waited = self.finished.wait_timeout(state, left);
                        waited.unwrap_or_else(|e| e.into_inner()).0
                    }
                };
            }
        })
    }

    /// `None` while another query lists `window`.
    fn try_claim(&self, state: &mut State, window: Window) -> Option<Claimed<'_>> {
        self.drop_expired_in(state);
        if state.cuts.iter().any(|(cut, _)| holds(window, *cut)) {
            return Some(Claimed::Cut);
        }
        if !state.running.insert(window) {
            return None;
        }
        let paused = state.paused.iter().position(|p| p.window == window);
        Some(Claimed::List(ListingClaim {
            listings: self,
            window,
            progress: paused.map(|i| state.paused.remove(i).progress),
        }))
    }

    fn drop_expired_in(&self, state: &mut State) {
        state.paused.retain(|p| p.at.elapsed() < self.remember);
        state.cuts.retain(|(_, at)| at.elapsed() < self.remember);
    }

    /// Free what is past [`REMEMBER`], from each poll: an engine no query
    /// reaches again would otherwise hold a stopped listing's items for good.
    pub(crate) fn drop_expired(&self) {
        self.drop_expired_in(&mut self.lock());
    }
}

/// The running listing of one window. Dropping it, on success, error or
/// panic, lets the next query list the window.
pub(crate) struct ListingClaim<'a> {
    listings: &'a WindowListings,
    window: Window,
    progress: Option<ListingProgress>,
}

impl ListingClaim<'_> {
    /// Where an earlier request's listing of the window stopped.
    pub(crate) fn take_progress(&mut self) -> Option<ListingProgress> {
        self.progress.take()
    }

    /// The request's deadline stopped the listing: keep its progress for the
    /// next query over the window.
    pub(crate) fn pause(self, progress: ListingProgress) {
        let mut state = self.listings.lock();
        state.paused.push(Paused {
            window: self.window,
            progress,
            at: Instant::now(),
        });
        let held = |state: &State| -> usize {
            state.paused.iter().map(|p| p.progress.items().len()).sum()
        };
        while state.paused.len() > MAX_PAUSED
            || (state.paused.len() > 1 && held(&state) > MAX_PAUSED_ITEMS)
        {
            state.paused.remove(0);
        }
    }

    /// A page or time cap cut the listing: remember it.
    pub(crate) fn cut(self) {
        let mut state = self.listings.lock();
        state.cuts.push((self.window, Instant::now()));
        if state.cuts.len() > MAX_CUTS {
            state.cuts.remove(0);
        }
    }
}

impl Drop for ListingClaim<'_> {
    fn drop(&mut self) {
        self.listings.lock().running.remove(&self.window);
        self.listings.finished.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(hour: u32) -> DateTime<Utc> {
        format!("2026-04-06T{hour:02}:00:00Z").parse().unwrap()
    }

    fn window(from: u32, to: u32) -> Window {
        Some((at(from), at(to)))
    }

    fn listed(listings: &WindowListings, window: Window) -> ListingClaim<'_> {
        match listings.claim(window, None).unwrap() {
            Claimed::List(claim) => claim,
            Claimed::Cut => panic!("{window:?} is refused"),
        }
    }

    fn refused(listings: &WindowListings, window: Window) -> bool {
        matches!(listings.claim(window, None).unwrap(), Claimed::Cut)
    }

    fn progress(items: usize) -> ListingProgress {
        ListingProgress::for_test(items)
    }

    /// A cut refuses the window and those holding it, whose listings have
    /// its pages and more, and no other: a narrower or a shifted one may fit.
    #[test]
    fn a_cut_refuses_the_window_and_those_holding_it() {
        let listings = WindowListings::new();
        listed(&listings, window(6, 12)).cut();
        assert!(refused(&listings, window(6, 12)));
        assert!(refused(&listings, window(5, 12)));
        assert!(refused(&listings, window(6, 13)));
        for other in [window(7, 12), window(6, 11), window(7, 13), None] {
            assert!(!refused(&listings, other), "{other:?}");
        }
        listed(&listings, None).cut();
        assert!(refused(&listings, None));
        assert!(!refused(&listings, window(7, 12)));
    }

    #[test]
    fn a_cut_and_progress_are_forgotten_in_time() {
        let mut listings = WindowListings::new();
        listed(&listings, window(6, 12)).cut();
        listed(&listings, window(1, 2)).pause(progress(3));
        listings.set_remember(Duration::ZERO);
        listings.drop_expired();
        assert!(listings.lock().paused.is_empty());
        assert!(listings.lock().cuts.is_empty());
        assert!(!refused(&listings, window(6, 12)));
    }

    #[test]
    fn progress_goes_to_the_next_listing_of_its_window_only() {
        let listings = WindowListings::new();
        listed(&listings, window(6, 12)).pause(progress(3));
        assert!(listed(&listings, window(6, 11)).take_progress().is_none());
        let taken = listed(&listings, window(6, 12)).take_progress();
        assert_eq!(taken.map(|p| p.items().len()), Some(3));
        assert!(listed(&listings, window(6, 12)).take_progress().is_none());
    }

    /// What is kept is bounded in windows and in items, the oldest going
    /// first, and the newest stays whatever it holds.
    #[test]
    fn kept_progress_and_cuts_are_bounded() {
        let listings = WindowListings::new();
        for hour in 0..=MAX_PAUSED as u32 {
            listed(&listings, window(hour, hour)).pause(progress(1));
        }
        assert_eq!(listings.lock().paused.len(), MAX_PAUSED);
        assert!(listed(&listings, window(0, 0)).take_progress().is_none());

        listed(&listings, window(20, 20)).pause(progress(MAX_PAUSED_ITEMS + 1));
        assert_eq!(listings.lock().paused.len(), 1);
        assert_eq!(listings.lock().paused[0].window, window(20, 20));

        for minute in 0..=MAX_CUTS as i64 {
            let time = at(0) + chrono::Duration::minutes(minute);
            listed(&listings, Some((time, time))).cut();
        }
        assert_eq!(listings.lock().cuts.len(), MAX_CUTS);
    }
}
