//! Publisher identities, signed endpoint scopes and their bindings to controls.
use std::collections::BTreeSet;

use controls_engine::{ApprovalPolicySettings, PolicySetting, Principals, Role, ScopeKind};
use ids::PrincipalTag;
use risk_engine::RiskScope;
use signed_http::{BrokerSettings, Principal, ScopeSettings};

use crate::config::{ConfigError, ConfigError::Invalid, Result, Sources, check_file};
use crate::queries::loopback;

pub(crate) fn broker(urls: &[String], authenticated: bool, key: &'static str) -> Result<()> {
    facts_nats::requires_tls(urls).map_err(|_| Invalid(key))?;
    for text in urls {
        let url = url::Url::parse(text).map_err(|_| Invalid(key))?;
        if url.query().is_some()
            || url.fragment().is_some()
            || !matches!(url.path(), "" | "/")
            || (!authenticated && !loopback(&url))
        {
            return Err(Invalid(key));
        }
    }
    Ok(())
}

fn publisher(
    facts: &facts_nats::Settings,
    name: &str,
    subject: &str,
    settings: &BrokerSettings,
    key: &'static str,
) -> Result<()> {
    signed_http::check_publisher(name, subject).map_err(|_| Invalid(key))?;
    if !facts
        .publishers
        .iter()
        .any(|p| p.name == name && p.subject == subject)
    {
        return Err(Invalid(key));
    }
    broker(&settings.urls, true, key)?;
    let path = settings.secret_file.as_deref().ok_or(Invalid(key))?;
    check_file(path, key)
}

fn principal(
    name: &str,
    file: &str,
    tag: u16,
    scopes: &[ScopeSettings],
    key: &'static str,
) -> Result<Principal> {
    if !signed_http::credential_name_ok(name) || scopes.is_empty() {
        return Err(Invalid(key));
    }
    Ok(Principal {
        name: name.into(),
        key: signed_http::read_key(file).map_err(|_| Invalid(key))?,
        tag,
        scopes: scopes
            .iter()
            .map(|s| s.checked().ok_or(Invalid(key)))
            .collect::<Result<_>>()?,
    })
}

fn authority(
    list: &[Principal],
    rights: &Principals,
    roles: &[Role],
    required: &[Role],
    key: &'static str,
) -> Result<()> {
    signed_http::check_principals(list).map_err(|_| Invalid(key))?;
    for p in list {
        for &scope in &p.scopes {
            if !roles
                .iter()
                .any(|&role| rights.allows(PrincipalTag(p.tag), role, scope))
            {
                return Err(Invalid(key));
            }
        }
    }
    for &role in required {
        if !list.iter().any(|p| {
            p.scopes.contains(&RiskScope::Node) && rights.allows(PrincipalTag(p.tag), role, RiskScope::Node)
        }) {
            return Err(Invalid(key));
        }
    }
    Ok(())
}

/// The tags of the connector, the approval endpoint and the operator endpoint. The publisher
/// that neither signed endpoint names carries venue events.
pub(crate) fn publishers(
    facts: &facts_nats::Settings,
    a: &approval_http::Settings,
    o: &operator_http::Settings,
) -> Result<[u16; 3]> {
    let tag = |name: &str| {
        facts
            .publishers
            .iter()
            .find(|p| p.name == name)
            .map(|p| p.source_tag)
            .ok_or(Invalid("facts.publishers"))
    };
    let mut other = facts
        .publishers
        .iter()
        .filter(|p| p.name != a.publisher && p.name != o.publisher);
    let connector = other.next().ok_or(Invalid("facts.publishers"))?;
    if other.next().is_some() {
        return Err(Invalid("facts.publishers"));
    }
    Ok([connector.source_tag, tag(&a.publisher)?, tag(&o.publisher)?])
}

pub(crate) fn validate(
    facts: &facts_nats::Settings,
    a: &approval_http::Settings,
    o: &operator_http::Settings,
    controls: &controls_engine::Config,
    policy: &[ApprovalPolicySettings],
    sources: &mut Sources,
) -> Result<u16> {
    facts
        .validate()
        .map_err(|e| ConfigError::Document(e.to_string()))?;
    broker(&facts.urls, facts.secret_file.is_some(), "facts.urls/secret_file")?;
    if let Some(path) = &facts.secret_file {
        check_file(path, "facts.secret_file")?;
    }
    sources.bind(facts.unknown_source_tag, "facts.unknown_source_tag")?;
    for p in &facts.publishers {
        sources.bind(p.source_tag, "facts.publishers.source_tag")?;
    }
    let approval = signed_http::check_listen(&a.listen).map_err(|_| Invalid("approval.listen"))?;
    let operator = signed_http::check_listen(&o.listen).map_err(|_| Invalid("operator.listen"))?;
    if approval == operator {
        return Err(Invalid("approval.listen/operator.listen"));
    }
    signed_http::period(a.max_age).map_err(|_| Invalid("approval.max_age"))?;
    signed_http::period(a.validity).map_err(|_| Invalid("approval.validity"))?;
    signed_http::period(o.max_age).map_err(|_| Invalid("operator.max_age"))?;
    if a.publish_timeout == 0 || o.publish_timeout == 0 {
        return Err(Invalid("approval.publish_timeout/operator.publish_timeout"));
    }
    publisher(
        facts,
        &a.publisher,
        &a.subject,
        &a.broker,
        "approval.publisher/subject/broker.secret_file/urls",
    )?;
    publisher(
        facts,
        &o.publisher,
        &o.subject,
        &o.broker,
        "operator.publisher/subject/broker.secret_file/urls",
    )?;
    if a.publisher == o.publisher
        || a.broker.secret_file == o.broker.secret_file
        || (a.broker.user.is_some() && a.broker.user == o.broker.user)
    {
        return Err(Invalid("approval.broker/operator.broker"));
    }
    // With a publisher's account, the consumer could publish as that endpoint.
    for endpoint in [&a.broker, &o.broker] {
        if facts.secret_file == endpoint.secret_file || (facts.user.is_some() && facts.user == endpoint.user)
        {
            return Err(Invalid("facts.secret_file/user"));
        }
    }
    let [connector, ..] = publishers(facts, a, o)?;
    let akey = "approval.principals.key_file/principal_tag/scopes";
    let okey = "operator.principals.key_file/principal_tag/scopes";
    let approvers = a
        .principals
        .iter()
        .map(|p| principal(&p.name, &p.key_file, p.principal_tag, &p.scopes, akey))
        .collect::<Result<Vec<_>>>()?;
    let operators = o
        .principals
        .iter()
        .map(|p| principal(&p.name, &p.key_file, p.principal_tag, &p.scopes, okey))
        .collect::<Result<Vec<_>>>()?;
    let mut tags = BTreeSet::new();
    let mut keys = BTreeSet::new();
    for p in approvers.iter().chain(&operators) {
        if !tags.insert(p.tag) || !keys.insert(&p.key) {
            return Err(Invalid("approval.principals/operator.principals"));
        }
    }
    // Uncovered orders default to per-order approval. An explicit node rule
    // covers every order. A narrower activation rule still needs an activator.
    let orders = !policy.iter().any(|r| matches!(r.scope.scope, ScopeKind::Node))
        || policy
            .iter()
            .any(|r| matches!(r.policy, PolicySetting::EachOrder));
    let activation = policy
        .iter()
        .any(|r| matches!(r.policy, PolicySetting::EachActivation));
    let mut required = Vec::new();
    if orders {
        required.push(Role::ApproveOrder);
    }
    if activation {
        required.push(Role::Activate);
    }
    authority(
        &approvers,
        controls.principals(),
        &[Role::ApproveOrder, Role::Activate],
        &required,
        akey,
    )?;
    let operator_roles = [Role::ReleaseHold, Role::HaltCancel];
    authority(
        &operators,
        controls.principals(),
        &operator_roles,
        &operator_roles,
        okey,
    )?;
    Ok(connector)
}
