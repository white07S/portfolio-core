#![allow(clippy::unwrap_used, reason = "a failed unwrap fails the test")]
#![allow(clippy::panic, reason = "a test fails by panicking")]
//! The orders client against the fake connector. Everything here is made up.

use std::os::unix::fs::PermissionsExt as _;

use connector_client::fake::FakeConnector;
use connector_client::{
    AccessSetting, Auth, BehaviourSetting, ConnectError, DuplicateSendSetting, OrdersClient,
    OrdersClientSettings, RetrySettings,
};
use tempfile::TempDir;
use venue_access::Access;

const TOKEN: &str = "made-up-token";

struct Files {
    _dir: TempDir,
    token: String,
}

fn token_file(token: &str, mode: u32) -> Files {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("token");
    std::fs::write(&path, format!("{token}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    Files {
        token: path.to_str().unwrap().to_owned(),
        _dir: dir,
    }
}

fn settings(endpoint: &str, files: &Files) -> OrdersClientSettings {
    OrdersClientSettings {
        endpoint: endpoint.to_owned(),
        auth: Auth {
            token_file: files.token.clone(),
        },
        send_timeout: 2000,
        access: AccessSetting::ReadWrite,
        query_timeout: 2000,
        query_endpoint: None,
        query_retry: RetrySettings::default(),
        behaviour: BehaviourSetting {
            duplicate_send: DuplicateSendSetting::Idempotent,
            absence_is_final: false,
        },
    }
}

#[tokio::test]
async fn a_write_against_a_read_only_connector_is_refused_at_start() {
    let connector = FakeConnector::start(Access::ReadOnly, TOKEN).await.unwrap();
    let files = token_file(TOKEN, 0o600);
    let refused = OrdersClient::connect(&settings(connector.endpoint(), &files))
        .await
        .unwrap_err();
    assert!(matches!(refused, ConnectError::Access(_)), "{refused}");
    assert_eq!(connector.writes().await, 0);
}

#[tokio::test]
async fn start_is_refused_for_each_bad_setting() {
    let connector = FakeConnector::start(Access::ReadWrite, TOKEN).await.unwrap();
    let good = token_file(TOKEN, 0o600);
    let open = token_file(TOKEN, 0o644);
    let wrong = token_file("another-token", 0o600);
    let base = settings(connector.endpoint(), &good);
    let cases = [
        (
            settings("http://connector.example.com", &good),
            ConnectError::PlaintextNotLoopback,
        ),
        (settings("ftp://127.0.0.1", &good), ConnectError::BadEndpoint),
        (
            settings("https://user@example.com", &good),
            ConnectError::BadEndpoint,
        ),
        (settings(connector.endpoint(), &open), ConnectError::BadToken),
        (settings(connector.endpoint(), &wrong), ConnectError::Status(401)),
        (
            OrdersClientSettings {
                send_timeout: 0,
                ..base
            },
            ConnectError::ZeroTimeout,
        ),
    ];
    for (settings, expected) in cases {
        let error = OrdersClient::connect(&settings).await.unwrap_err();
        assert_eq!(error, expected, "{}", settings.endpoint);
    }
    OrdersClient::connect(&settings(connector.endpoint(), &good))
        .await
        .unwrap();
}
