//! Wall-clock times on the daemon wire.
//!
//! Every wall-clock stamp in zaz is an [`EpochMillis`]. The type has one saturating constructor
//! from a [`SystemTime`] and one age computation that clamps at zero, so no caller has to decide
//! what a clock that reads before the Unix epoch, or one stepped backwards, means.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// A point in time, in milliseconds since the Unix epoch.
///
/// The wire form is a plain integer. A time before the epoch saturates to zero, so a constructor
/// never fails and a reply never carries a value that cannot be formatted.
///
/// The type is not a duration. `duration_ms` and an age are plain `u64` values, and this type
/// keeps a point in time from being mixed up with either.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct EpochMillis(u64);

impl EpochMillis {
    /// A time from a raw epoch-millisecond count, as the wire carries it.
    pub const fn from_millis(millis: u64) -> Self {
        Self(millis)
    }

    /// The epoch-millisecond count.
    pub const fn as_millis(self) -> u64 {
        self.0
    }

    /// A time from a `SystemTime`. A time before the epoch becomes zero, and a time too far
    /// ahead for 64 bits becomes the maximum.
    pub fn from_system_time(time: SystemTime) -> Self {
        let millis = time
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0);

        Self(millis)
    }

    /// The current time on the realtime clock.
    pub fn now() -> Self {
        Self::from_system_time(SystemTime::now())
    }

    /// How many milliseconds before `now` this time is, clamped at zero.
    ///
    /// A realtime clock stepped backwards leaves a time later than `now`. Its age is zero, not an
    /// underflow.
    pub const fn age_ms_at(self, now: EpochMillis) -> u64 {
        now.0.saturating_sub(self.0)
    }
}

impl fmt::Display for EpochMillis {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// A source of wall-clock time.
///
/// The engine reads one so a test can fix or step the time. A task's finish is stamped on a
/// tokio worker, so the source is shared and thread-safe.
pub trait WallClock: Send + Sync + fmt::Debug {
    /// The current wall-clock time.
    fn now(&self) -> EpochMillis;
}

/// The realtime clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl WallClock for SystemClock {
    fn now(&self) -> EpochMillis {
        EpochMillis::now()
    }
}

/// A clock handle that can cross to a worker.
pub type SharedClock = Arc<dyn WallClock>;

/// The realtime clock as a shared handle.
pub fn system_clock() -> SharedClock {
    Arc::new(SystemClock)
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A clock a test sets by hand.
    #[derive(Debug, Default)]
    pub(crate) struct ManualClock(AtomicU64);

    impl ManualClock {
        pub(crate) fn at(millis: u64) -> Arc<Self> {
            Arc::new(Self(AtomicU64::new(millis)))
        }

        pub(crate) fn set(&self, millis: u64) {
            self.0.store(millis, Ordering::SeqCst);
        }
    }

    impl WallClock for ManualClock {
        fn now(&self) -> EpochMillis {
            EpochMillis::from_millis(self.0.load(Ordering::SeqCst))
        }
    }

    /// A clock that advances by a fixed step on every read, so each stamp in a sequence of
    /// runs is predictable.
    #[derive(Debug)]
    pub(crate) struct SteppingClock {
        next: AtomicU64,
        step: u64,
    }

    impl SteppingClock {
        pub(crate) fn new(first: u64, step: u64) -> Arc<Self> {
            Arc::new(Self {
                next: AtomicU64::new(first),
                step,
            })
        }
    }

    impl WallClock for SteppingClock {
        fn now(&self) -> EpochMillis {
            EpochMillis::from_millis(self.next.fetch_add(self.step, Ordering::SeqCst))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_time_before_the_epoch_saturates_to_zero() {
        let before = UNIX_EPOCH - Duration::from_secs(86_400);

        assert_eq!(EpochMillis::from_system_time(before).as_millis(), 0);
    }

    #[test]
    fn a_time_after_the_epoch_counts_milliseconds() {
        let after = UNIX_EPOCH + Duration::from_millis(1_700_000_000_123);

        assert_eq!(
            EpochMillis::from_system_time(after).as_millis(),
            1_700_000_000_123
        );
    }

    #[test]
    fn a_time_too_far_ahead_for_64_bits_saturates() {
        let far = UNIX_EPOCH + Duration::from_secs(u64::MAX / 2);

        assert_eq!(EpochMillis::from_system_time(far).as_millis(), u64::MAX);
    }

    /// A wall clock stepped backwards leaves the last change in the future. The age must read
    /// as zero, not panic in a debug build or wrap to a huge number in a release one.
    #[test]
    fn age_of_a_time_later_than_now_is_zero() {
        let now = EpochMillis::from_millis(1_000);

        assert_eq!(EpochMillis::from_millis(1_500).age_ms_at(now), 0);
        assert_eq!(EpochMillis::from_millis(400).age_ms_at(now), 600);
    }

    #[test]
    fn the_wire_form_is_a_plain_integer() {
        let json = serde_json::to_string(&EpochMillis::from_millis(42)).unwrap();

        assert_eq!(json, "42");
        assert_eq!(
            serde_json::from_str::<EpochMillis>("42").unwrap(),
            EpochMillis::from_millis(42)
        );
    }
}
