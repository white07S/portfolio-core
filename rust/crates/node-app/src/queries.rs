//! The settings shared by the connector links, and the full profile's venue queries: their
//! validation, and the client that asks them and gives the answers back to the node.
use std::collections::BTreeSet;
use std::sync::Arc;
use std::task::{Context, Poll};

use clock::Clock;
use instruments::InstrumentSet;
use money::Currency;
use node::{Input, Query, SourceTag};
use node_runtime::{Arrivals, External, VenueQueries};
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::config::{ConfigError::Invalid, Orders, Result, check_file};
use connector_client::{
    AccessSetting, DataClientSettings, OrdersClientSettings, QueryClient, QueryConnectError, QueryFaultKind,
    RetrySettings,
};

/// Why a venue query gave no fact: a [`QueryFaultKind`] without anything it carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryFaultCode {
    NotSeen,
    Unavailable,
    Refused,
    BadAnswer,
    LeftOut,
    UnknownCashCurrency,
    Failed,
}

impl From<QueryFaultKind> for QueryFaultCode {
    fn from(kind: QueryFaultKind) -> Self {
        match kind {
            QueryFaultKind::NotSeen => Self::NotSeen,
            QueryFaultKind::Unavailable => Self::Unavailable,
            QueryFaultKind::Refused => Self::Refused,
            QueryFaultKind::BadAnswer => Self::BadAnswer,
            QueryFaultKind::LeftOut => Self::LeftOut,
            QueryFaultKind::UnknownCashCurrency(_) => Self::UnknownCashCurrency,
            QueryFaultKind::Failed => Self::Failed,
        }
    }
}

/// What the query client is started from, out of a validated full profile.
pub(crate) struct Bindings<'a> {
    pub(crate) client: &'a OrdersClientSettings,
    pub(crate) instruments: InstrumentSet,
    /// The currencies of the books' opening cash.
    pub(crate) cash: Vec<Currency>,
    pub(crate) source: SourceTag,
}

/// The venue's read-only questions, as one of the node's local sources. Committed turns say
/// what to ask, and each part of an answer is a venue input. A question that fails gives none.
pub(crate) struct Queries {
    port: Box<dyn VenueQueries + Send>,
    source: SourceTag,
}

impl Queries {
    pub(crate) fn new(port: impl VenueQueries + Send + 'static, source: SourceTag) -> Self {
        Self {
            port: Box::new(port),
            source,
        }
    }

    /// Start the connector's client on the node's clock. `drains` takes the tasks that show its
    /// load and faults in `status`, also while the node waits. They end with the client.
    pub(crate) fn start(
        bindings: Bindings<'_>,
        clock: Arc<dyn Clock + Send + Sync>,
        status: &watch::Sender<crate::Status>,
        drains: &mut JoinSet<()>,
    ) -> std::result::Result<Self, QueryConnectError> {
        let (client, mut faults) = QueryClient::start(
            bindings.client,
            Arc::new(bindings.instruments),
            &bindings.cash,
            clock,
        )?;
        let mut load = client.load();
        let shown = status.clone();
        drains.spawn(async move {
            while load.changed().await.is_ok() {
                let now = *load.borrow_and_update();
                shown.send_if_modified(|s| s.queried(now));
            }
        });
        let shown = status.clone();
        drains.spawn(async move {
            while let Some(fault) = faults.recv().await {
                shown.send_modify(|s| s.last_query_fault = Some(fault.kind.into()));
            }
        });
        Ok(Self::new(client, bindings.source))
    }

    /// Take one question of a committed turn. It does not block.
    pub(crate) fn ask(&mut self, query: Query) {
        self.port.ask(query);
    }
}

impl Arrivals for Queries {
    fn poll_input(&mut self, context: &mut Context<'_>) -> Poll<External> {
        match self.port.poll_answer(context) {
            // A venue fact is always an external input.
            Poll::Ready(part) => {
                External::new(self.source, None, Input::Venue(part.fact)).map_or(Poll::Pending, Poll::Ready)
            }
            Poll::Pending => Poll::Pending,
        }
    }

    // A question that is lost ends in a fault. There is no stream to have a gap in.
    fn poll_gap(&mut self, _: &mut Context<'_>) -> Poll<SourceTag> {
        Poll::Pending
    }
}

pub(crate) fn loopback(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(name)) => {
            name.eq_ignore_ascii_case("localhost")
                || name.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
        }
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

pub(crate) fn endpoint(text: &str, key: &'static str) -> Result<()> {
    let url = url::Url::parse(text).map_err(|_| Invalid(key))?;
    if !(url.scheme() == "https" || url.scheme() == "http" && loopback(&url))
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(Invalid(key));
    }
    Ok(())
}

pub(crate) fn retry(r: RetrySettings, key: &'static str) -> Result<()> {
    if r.max_attempts == 0 || r.min_backoff == 0 || r.min_backoff > r.max_backoff {
        return Err(Invalid(key));
    }
    Ok(())
}

pub(crate) fn validate(
    client: &OrdersClientSettings,
    mode: Orders,
    execution: &execution_engine::Settings,
    books: &[portfolio_engine::BookSettings],
    registrations: &[strategy_engine::RegistrationSettings],
    data: &DataClientSettings,
    policies: &risk_engine::Policies,
) -> Result<()> {
    if (mode == Orders::Send) != (client.access == AccessSetting::ReadWrite) {
        return Err(Invalid("node.orders/orders_client.access"));
    }
    endpoint(&client.endpoint, "orders_client.endpoint")?;
    if let Some(query) = &client.query_endpoint {
        endpoint(query, "orders_client.query_endpoint")?;
    }
    retry(client.query_retry, "orders_client.query_retry")?;
    if client.send_timeout == 0 || client.query_timeout == 0 {
        return Err(Invalid("orders_client.send_timeout/query_timeout"));
    }
    let [venue] = execution.venues.as_slice() else {
        return Err(Invalid("execution.venues"));
    };
    let guarantees = execution_engine::VenueGuarantees::from(venue.behaviour);
    if guarantees.absence_is_final != client.behaviour.absence_is_final
        || guarantees.idempotent_resend
            != (client.behaviour.duplicate_send == connector_client::DuplicateSendSetting::Idempotent)
    {
        return Err(Invalid("orders_client.behaviour"));
    }
    let mut instruments = BTreeSet::new();
    let mut contracts = BTreeSet::new();
    for contract in &client.contracts {
        if !contracts.insert(contract.conid)
            || !instruments.insert(contract.instrument)
            || !data
                .streams
                .iter()
                .any(|s| s.instrument == contract.instrument && s.conid == contract.conid)
        {
            return Err(Invalid("orders_client.contracts"));
        }
    }
    for registration in registrations {
        for account in &registration.accounts {
            if !books
                .iter()
                .any(|b| b.venue.as_str() == account.venue && b.account.as_str() == account.account)
            {
                return Err(Invalid("strategy.registrations.accounts"));
            }
            let scope = orders::Scope::new(&account.venue, &account.account)
                .map_err(|_| Invalid("strategy.registrations.accounts"))?;
            for id in &registration.instruments {
                let instrument =
                    ids::InstrumentId::new(id).map_err(|_| Invalid("strategy.registrations.instruments"))?;
                if !instruments.contains(&instrument) {
                    return Err(Invalid("orders_client.contracts"));
                }
                if !policies.has_baseline(scope, &instrument) {
                    return Err(Invalid("risk.policies"));
                }
            }
        }
    }
    check_file(&client.auth.token_file, "orders_client.auth.token_file")
}
