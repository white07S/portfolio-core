//! Apply the node schema without loading runtime settings.

use std::process::ExitCode;
use std::time::Duration;

use node_app::{Roles, migrate};
use sqlx::{Connection, PgConnection};
use zeroize::Zeroizing;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("node-migrate: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args = std::env::args_os()
        .skip(1)
        .map(|arg| arg.into_string().map_err(|_| "arguments must be UTF-8"))
        .collect::<Result<Vec<_>, _>>()?;
    let [owner_env, writer, current, audit, rest @ ..] = args.as_slice() else {
        return Err("usage: node-migrate <owner URL env name> <writer> <current> <audit> [relay]".into());
    };
    let relay = match rest {
        [] => None,
        [role] => Some(role.as_str()),
        _ => return Err("expected at most one relay role".into()),
    };
    let roles = Roles {
        writer,
        current,
        audit,
        relay,
    };
    let url = Zeroizing::new(std::env::var(owner_env).map_err(|_| "missing owner connection reference")?);
    // URL parsing and connection errors can quote credentials.
    let mut owner = tokio::time::timeout(Duration::from_secs(30), PgConnection::connect(url.trim()))
        .await
        .map_err(|_| "owner connection timed out")?
        .map_err(|_| "cannot connect as owner")?;
    migrate(&mut owner, &roles).await?;
    Ok(())
}
