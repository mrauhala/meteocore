//! A forecast step: how long after its run's reference time a field is
//! valid, or the window of a statistic ends.

use std::fmt;

use chrono::{DateTime, Utc};

/// A forecast step in whole minutes. Most models step in hours, but some
/// output is sub-hourly (`30 min fcst`), and a step truncated to hours would
/// stand on another step's fields, the analysis' own for one under an hour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Step {
    minutes: u32,
}

impl Step {
    /// The analysis.
    pub const ZERO: Self = Self::minutes(0);

    /// The longest step the index parsers accept: 100 years. Seasonal
    /// forecasts reach about a year and decadal predictions ten; a longer
    /// one is a corrupt index, and one of centuries would stretch the
    /// collection's time axis for nothing.
    pub const MAX: Self = Self::hours(100 * 366 * 24);

    pub const fn minutes(minutes: u32) -> Self {
        Self { minutes }
    }

    /// `hours` as a step; past the largest a step holds, that one, which is
    /// over [`Self::MAX`].
    pub const fn hours(hours: u32) -> Self {
        Self::minutes(hours.saturating_mul(60))
    }

    pub const fn as_minutes(self) -> u32 {
        self.minutes
    }

    /// The whole hours of this step, `None` when it is between two.
    pub const fn whole_hours(self) -> Option<u32> {
        if self.minutes.is_multiple_of(60) {
            Some(self.minutes / 60)
        } else {
            None
        }
    }

    /// The length of a window from `start` to this step.
    pub const fn since(self, start: Self) -> Self {
        Self::minutes(self.minutes.saturating_sub(start.minutes))
    }

    /// When this step of the run of `reference_time` is valid. One past
    /// chrono's last date is valid at that date: adding it with `+` panics,
    /// and the scan would again at every restart of its poll loop.
    pub fn valid_time(self, reference_time: DateTime<Utc>) -> DateTime<Utc> {
        reference_time
            .checked_add_signed(chrono::Duration::minutes(i64::from(self.minutes)))
            .unwrap_or(DateTime::<Utc>::MAX_UTC)
    }

    /// The last step of the run of `reference_time` that can be valid at or
    /// before `time`; `None` before the run. Later steps are valid after it.
    pub fn at_or_before(reference_time: DateTime<Utc>, time: DateTime<Utc>) -> Option<Self> {
        (time >= reference_time).then(|| {
            let minutes = (time - reference_time).num_minutes();
            Self::minutes(u32::try_from(minutes).unwrap_or(u32::MAX))
        })
    }
}

/// `6 h`, or `90 min` between two hours.
impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.whole_hours() {
            Some(hours) => write!(f, "{hours} h"),
            None => write!(f, "{} min", self.minutes),
        }
    }
}
