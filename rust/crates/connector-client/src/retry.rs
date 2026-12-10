//! How a failed read is tried again, for every read of a connector.

use std::hash::{BuildHasher as _, RandomState};
use std::time::Duration;

use crate::settings::RetrySettings;

/// What a call that did not succeed means for the next one.
pub(crate) enum Failure<K> {
    /// The connector asks for this wait first. It is no attempt.
    Busy(Duration),
    /// Worth another attempt, and what to report if there is none left.
    Again(K),
    Final(K),
}

/// One read, tried until it is answered, refused or out of attempts. The caller bounds the
/// whole of it with a time limit.
pub(crate) async fn retrying<T, K, F>(retry: RetrySettings, mut call: impl FnMut() -> F) -> Result<T, K>
where
    F: Future<Output = Result<T, Failure<K>>>,
{
    let mut attempts = 0_u32;
    loop {
        match call().await {
            Ok(value) => return Ok(value),
            Err(Failure::Busy(wait)) => tokio::time::sleep(wait).await,
            Err(Failure::Again(kind)) => {
                attempts = attempts.saturating_add(1);
                if attempts >= retry.max_attempts {
                    return Err(kind);
                }
                tokio::time::sleep(backoff(retry, attempts, random())).await;
            }
            Err(Failure::Final(kind)) => return Err(kind),
        }
    }
}

/// The wait after the `attempts`th failure: at random between the `min_backoff` doubled
/// `attempts - 1` times and twice that, so that streams do not return together. Both ends are
/// held within the two bounds.
fn backoff(retry: RetrySettings, attempts: u32, random: u64) -> Duration {
    let ceiling = retry
        .min_backoff
        .saturating_mul(2_u64.saturating_pow(attempts))
        .min(retry.max_backoff);
    let floor = (ceiling / 2).max(retry.min_backoff);
    let spread = ceiling.saturating_sub(floor).saturating_add(1);
    Duration::from_millis(floor.saturating_add(random.checked_rem(spread).unwrap_or(0)))
}

fn random() -> u64 {
    RandomState::new().hash_one(0_u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_and_is_jittered_within_its_bounds() {
        let retry = RetrySettings {
            max_attempts: 9,
            min_backoff: 1000,
            max_backoff: 30_000,
        };
        let millis = Duration::from_millis;
        for (attempts, floor, ceiling) in [
            (1, 1000, 2000),
            (2, 2000, 4000),
            (3, 4000, 8000),
            (9, 15_000, 30_000),
            (200, 15_000, 30_000),
        ] {
            assert_eq!(backoff(retry, attempts, 0), millis(floor));
            assert_eq!(backoff(retry, attempts, ceiling - floor), millis(ceiling));
        }
        // A bound below twice the minimum still never goes under it.
        let narrow = RetrySettings {
            max_backoff: 1500,
            ..retry
        };
        assert_eq!(backoff(narrow, 1, 0), millis(1000));
        assert_eq!(backoff(narrow, 9, 500), millis(1500));
    }
}
