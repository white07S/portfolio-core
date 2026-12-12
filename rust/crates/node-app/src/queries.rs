//! Settings shared by the connector links and the full profile's query bindings.
use std::collections::BTreeSet;

use crate::config::{ConfigError::Invalid, Orders, Result, check_file};
use connector_client::{AccessSetting, DataClientSettings, OrdersClientSettings, RetrySettings};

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
