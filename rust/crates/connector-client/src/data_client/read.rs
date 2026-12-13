//! The reads of daily bars: the checks of the contract and its hours and the bars of one or more
//! dates, with the retry rules.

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
use crate::retry::{Failure, retrying};
use crate::settings::{DataStreamSettings, RetrySettings};

/// The longest answer that is read: one contract's details or hours, or the bars of a bounded range.
const MAX_ANSWER: usize = 64 * 1024;

/// The most expected bars one request asks for, which keeps its answer within [`MAX_ANSWER`].
const BARS_PER_REQUEST: usize = 100;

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

    /// The bars of `dates`, oldest first and in that order, from a contract that still matches
    /// the instrument and whose hours do not say any of them was closed. The dates are asked for
    /// in disjoint ranges of at most [`BARS_PER_REQUEST`] of them, oldest first; any range that
    /// fails is the failure of the whole read. The caller bounds all of it with its deadline.
    ///
    /// `dates` must be ascending; none is a [`DataFaultKind::BadRecord`].
    pub(super) async fn daily_bars(
        &self,
        stream: &Expected,
        dates: &[Date],
    ) -> Result<Vec<DailyBar>, DataFaultKind> {
        if dates.is_empty() {
            return Err(DataFaultKind::BadRecord);
        }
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
            } else if dates.iter().any(|date| closed_on(&hours.sessions, *date)) {
                Err(Failure::Final(DataFaultKind::HoursMismatch))
            } else {
                Ok(())
            }
        })
        .await?;
        let mut bars = Vec::with_capacity(dates.len());
        for range in dates.chunks(BARS_PER_REQUEST) {
            bars.extend(self.range_of_bars(stream, range).await?);
        }
        Ok(bars)
    }

    /// The bars of `dates`, in one request for the range they span. A date the answer lacks is a
    /// fault, and so is a bar the answer holds out of the range, twice or out of order; a bar of
    /// a date in the range that is not asked for is left out.
    async fn range_of_bars(&self, stream: &Expected, dates: &[Date]) -> Result<Vec<DailyBar>, DataFaultKind> {
        let (Some(&from), Some(&to)) = (dates.first(), dates.last()) else {
            return Err(DataFaultKind::BadRecord);
        };
        let request = DailyBarsRequest {
            conid: stream.conid,
            exchange: stream.exchange.clone(),
            of: stream.of,
            from,
            to,
        };
        self.read(&self.daily_bars, &request, |answer: DailyBars| {
            let wrong = Failure::Final(DataFaultKind::BadAnswer);
            if answer.conid != stream.conid {
                return Err(wrong);
            }
            let ordered = answer.bars.windows(2).all(|pair| match pair {
                [earlier, later] => earlier.date < later.date,
                _ => true,
            });
            if !ordered || answer.bars.iter().any(|bar| bar.date < from || bar.date > to) {
                return Err(wrong);
            }
            let mut held = answer.bars;
            let mut found = Vec::with_capacity(dates.len());
            for date in dates {
                match held.iter().position(|bar| bar.date == *date) {
                    Some(at) => found.push(held.swap_remove(at)),
                    // The day's bar may not be there yet.
                    None => return Err(Failure::Again(DataFaultKind::NoBar)),
                }
            }
            Ok(found)
        })
        .await
    }

    /// One read, tried until it is answered, refused or out of attempts.
    async fn read<Q: Serialize, A: DeserializeOwned, T>(
        &self,
        url: &Url,
        request: &Q,
        accept: impl Fn(A) -> Result<T, Failure<DataFaultKind>>,
    ) -> Result<T, DataFaultKind> {
        retrying(self.retry, || {
            let call = self.call(url, request);
            let accept = &accept;
            async move { call.await.and_then(accept) }
        })
        .await
    }

    async fn call<Q: Serialize, A: DeserializeOwned>(
        &self,
        url: &Url,
        request: &Q,
    ) -> Result<A, Failure<DataFaultKind>> {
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
