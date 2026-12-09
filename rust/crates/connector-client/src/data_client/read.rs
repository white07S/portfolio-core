//! The reads of one bar: the checks of the contract and its hours and the bar itself, with the
//! retry rules.

use std::hash::{BuildHasher as _, RandomState};
use std::time::Duration;

use connector_wire::data::{
    ApiError, BarsOf, ContractDetails, ContractQuery, DailyBar, DailyBars, DailyBarsRequest, HoursOf,
    Session, TradingHours, TradingHoursRequest,
};
use instruments::InstrumentSpec;
use jiff::civil::Date;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use reqwest::{Client, Url};
use rust_decimal::Decimal;
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::DataFaultKind;
use crate::http::{LinkError, bounded_body, route};
use crate::settings::{DataStreamSettings, RetrySettings};

/// The longest answer that is read: one contract's details or hours, or one day's bar.
const MAX_ANSWER: usize = 64 * 1024;

/// What the connector is asked about a stream, and what it must answer.
pub(super) struct Expected {
    conid: i32,
    exchange: String,
    of: BarsOf,
    symbol: String,
    spec: InstrumentSpec,
}

impl Expected {
    pub(super) fn new(setting: &DataStreamSettings, spec: InstrumentSpec) -> Self {
        Self {
            conid: setting.conid,
            exchange: setting.exchange.clone(),
            of: setting.bars_of.into(),
            symbol: setting.symbol.clone(),
            spec,
        }
    }

    /// The broker's contract is only compared with the instrument, never applied to it. Every
    /// price of the instrument's grid must be one the broker accepts.
    fn matches(&self, details: &ContractDetails) -> bool {
        let on_broker_grid = details.min_tick > Decimal::ZERO
            && self
                .spec
                .tick()
                .checked_rem(details.min_tick)
                .is_some_and(|rest| rest.is_zero());
        details.conid == self.conid
            && details.symbol == self.symbol
            && details.currency == self.spec.settlement().code()
            && on_broker_grid
    }
}

/// Whether the broker's hours contradict a bar of `date`: the date is listed, and only as
/// closed. The list need not reach back to the date, so an absent one says nothing.
fn closed_on(sessions: &[Session], date: Date) -> bool {
    let closed = sessions
        .iter()
        .any(|session| matches!(session, Session::Closed { date: day } if *day == date));
    let open = sessions
        .iter()
        .any(|session| matches!(session, Session::Open { date: day, .. } if *day == date));
    closed && !open
}

/// What a call that did not succeed means for the next one.
enum Failure {
    /// The connector asks for this wait first. It is no attempt.
    Busy(Duration),
    /// Worth another attempt, and what to report if there is none left.
    Again(DataFaultKind),
    Final(DataFaultKind),
}

#[derive(Debug)]
pub(super) struct Link {
    http: Client,
    contract_details: Url,
    trading_hours: Url,
    daily_bars: Url,
    authorization: HeaderValue,
    retry: RetrySettings,
}

impl Link {
    pub(super) fn new(
        http: Client,
        endpoint: &Url,
        authorization: HeaderValue,
        retry: RetrySettings,
    ) -> Result<Self, LinkError> {
        Ok(Self {
            http,
            contract_details: route(endpoint, "contract-details")?,
            trading_hours: route(endpoint, "trading-hours")?,
            daily_bars: route(endpoint, "daily-bars")?,
            authorization,
            retry,
        })
    }

    /// The bar of `date`, from a contract that still matches the instrument and whose hours do not
    /// say it was closed. The caller bounds the whole of it with its deadline.
    pub(super) async fn daily_bar(&self, stream: &Expected, date: Date) -> Result<DailyBar, DataFaultKind> {
        let query = ContractQuery::Conid {
            conid: stream.conid,
            exchange: stream.exchange.clone(),
        };
        self.read(
            &self.contract_details,
            &query,
            |details: Vec<ContractDetails>| match details.as_slice() {
                [one] if stream.matches(one) => Ok(()),
                _ => Err(Failure::Final(DataFaultKind::ContractMismatch)),
            },
        )
        .await?;
        let request = TradingHoursRequest {
            conid: stream.conid,
            exchange: stream.exchange.clone(),
            // The bars are of regular trading hours.
            of: HoursOf::Liquid,
        };
        self.read(&self.trading_hours, &request, |hours: TradingHours| {
            if hours.conid != stream.conid {
                Err(Failure::Final(DataFaultKind::BadAnswer))
            } else if closed_on(&hours.sessions, date) {
                Err(Failure::Final(DataFaultKind::HoursMismatch))
            } else {
                Ok(())
            }
        })
        .await?;
        let request = DailyBarsRequest {
            conid: stream.conid,
            exchange: stream.exchange.clone(),
            of: stream.of,
            from: date,
            to: date,
        };
        self.read(&self.daily_bars, &request, |answer: DailyBars| {
            let wrong = Failure::Final(DataFaultKind::BadAnswer);
            if answer.conid != stream.conid {
                return Err(wrong);
            }
            match <[DailyBar; 1]>::try_from(answer.bars) {
                Ok([bar]) if bar.date == date => Ok(bar),
                // The day's bar may not be there yet.
                Err(bars) if bars.is_empty() => Err(Failure::Again(DataFaultKind::NoBar)),
                Ok(_) | Err(_) => Err(wrong),
            }
        })
        .await
    }

    /// One read, tried until it is answered, refused or out of attempts.
    async fn read<Q: Serialize, A: DeserializeOwned, T>(
        &self,
        url: &Url,
        request: &Q,
        accept: impl Fn(A) -> Result<T, Failure>,
    ) -> Result<T, DataFaultKind> {
        let mut attempts = 0_u32;
        loop {
            match self.call(url, request).await.and_then(&accept) {
                Ok(value) => return Ok(value),
                Err(Failure::Busy(wait)) => tokio::time::sleep(wait).await,
                Err(Failure::Again(kind)) => {
                    attempts = attempts.saturating_add(1);
                    if attempts >= self.retry.max_attempts {
                        return Err(kind);
                    }
                    tokio::time::sleep(backoff(self.retry, attempts, random())).await;
                }
                Err(Failure::Final(kind)) => return Err(kind),
            }
        }
    }

    async fn call<Q: Serialize, A: DeserializeOwned>(&self, url: &Url, request: &Q) -> Result<A, Failure> {
        let bad = Failure::Final(DataFaultKind::BadAnswer);
        let body = serde_json::to_vec(request).map_err(|_| Failure::Final(DataFaultKind::Refused))?;
        let lost = |_| Failure::Again(DataFaultKind::Unavailable);
        let response = self
            .http
            .post(url.clone())
            .header(AUTHORIZATION, self.authorization.clone())
            .header(CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
            .map_err(lost)?;
        let status = response.status().as_u16();
        // A body that is cut off or too long reads as none.
        let body = bounded_body(response, MAX_ANSWER).await;
        if status == 200 {
            return body
                .and_then(|body| serde_json::from_slice(&body).ok())
                .ok_or(bad);
        }
        let error = body.and_then(|body| serde_json::from_slice::<ApiError>(&body).ok());
        Err(match error {
            Some(ApiError::Busy { retry_after_ms }) if status == 429 => Failure::Busy(Duration::from_millis(
                // Never sooner than asked, and never at once.
                retry_after_ms.max(self.retry.min_backoff),
            )),
            Some(ApiError::GatewayDown {} | ApiError::TimedOut {}) => {
                Failure::Again(DataFaultKind::Unavailable)
            }
            _ if matches!(status, 500 | 503 | 504) => Failure::Again(DataFaultKind::Unavailable),
            _ => Failure::Final(DataFaultKind::Refused),
        })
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
