use std::time::Duration;

/// Nanoseconds since the Unix epoch (UTC), spanning approximately 1677 to 2262.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(i64);

impl Timestamp {
    #[must_use]
    pub const fn from_unix_nanos(ns: i64) -> Self {
        Self(ns)
    }

    #[must_use]
    pub const fn unix_nanos(self) -> i64 {
        self.0
    }

    /// Convert milliseconds to nanoseconds, saturating at the representable endpoints.
    #[must_use]
    pub const fn from_unix_millis(ms: i64) -> Self {
        Self(ms.saturating_mul(1_000_000))
    }

    /// Whole milliseconds, rounded down even before the Unix epoch.
    /// A wire deadline is therefore never later than this timestamp.
    #[must_use]
    pub const fn unix_millis(self) -> i64 {
        self.0.div_euclid(1_000_000)
    }

    /// `self + d`, saturating at the latest representable timestamp.
    #[must_use]
    pub fn plus(self, d: Duration) -> Self {
        // Widen before adding: a duration larger than i64::MAX nanoseconds can still fit
        // when added to a timestamp before the epoch.
        let ns = i128::try_from(d.as_nanos()).unwrap_or(i128::MAX);
        let sum = i128::from(self.0).saturating_add(ns);
        Self(i64::try_from(sum).unwrap_or(i64::MAX))
    }

    /// Time from `earlier` to `self`; zero if `earlier` is later.
    #[must_use]
    pub fn since(self, earlier: Timestamp) -> Duration {
        let ns = i128::from(self.0).saturating_sub(i128::from(earlier.0));
        Duration::from_nanos(u64::try_from(ns).unwrap_or(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn milliseconds_round_down_and_saturate() {
        for (ns, ms) in [
            (0, 0),
            (999_999, 0),
            (1_000_000, 1),
            (1_999_999, 1),
            (-1, -1),
            (-1_000_000, -1),
            (-1_000_001, -2),
            (i64::MIN, -9_223_372_036_855),
            (i64::MAX, 9_223_372_036_854),
        ] {
            let t = Timestamp::from_unix_nanos(ns);
            assert_eq!(t.unix_nanos(), ns);
            assert_eq!(t.unix_millis(), ms);
        }
        for (ms, ns) in [
            (0, 0),
            (-1, -1_000_000),
            (1, 1_000_000),
            (-9_223_372_036_854, -9_223_372_036_854_000_000),
            (9_223_372_036_854, 9_223_372_036_854_000_000),
            (-9_223_372_036_855, i64::MIN),
            (9_223_372_036_855, i64::MAX),
            (i64::MIN, i64::MIN),
            (i64::MAX, i64::MAX),
        ] {
            assert_eq!(Timestamp::from_unix_millis(ms).unix_nanos(), ns);
        }
    }

    #[test]
    fn arithmetic_preserves_nanoseconds_and_saturates_instead_of_wrapping() {
        let t = Timestamp::from_unix_millis(1_000);
        assert_eq!(t.plus(Duration::from_secs(2)).unix_millis(), 3_000);
        assert_eq!(t.plus(Duration::from_nanos(1)).since(t), Duration::from_nanos(1));
        assert_eq!(t.since(Timestamp::from_unix_millis(5_000)), Duration::ZERO);
        assert_eq!(
            Timestamp::from_unix_millis(5_000).since(t),
            Duration::from_secs(4)
        );
        let min = Timestamp::from_unix_nanos(i64::MIN);
        let max = Timestamp::from_unix_nanos(i64::MAX);
        assert_eq!(min.plus(Duration::from_nanos(u64::MAX)), max);
        assert_eq!(max.since(min), Duration::from_nanos(u64::MAX));
        assert_eq!(min.since(max), Duration::ZERO);
        assert_eq!(min.plus(Duration::from_nanos(1_u64 << 63)).unix_nanos(), 0);
        assert_eq!(max.plus(Duration::from_nanos(1)), max);
        assert_eq!(min.plus(Duration::MAX), max);
    }
}
