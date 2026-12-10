//! Checks the audit log of one stream: `audit-verify <stream id, 32 hex digits>`, with the
//! connection URL in `PROJECTIONS_DATABASE_URL`. Exits 0 when the chain is intact, 1 when a row
//! is bad and 2 when the log could not be checked. The URL is never printed.

use std::num::NonZeroU32;
use std::process::ExitCode;

use journal::StreamId;
use projections_postgres::{Verification, verify_audit_log};
use sqlx::{Connection, PgConnection};

const STATEMENT_TIMEOUT_MS: NonZeroU32 = NonZeroU32::MIN.saturating_add(59_999);

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match run().await {
        Ok(Verification::Intact { entries, head }) => {
            let head: String = head.iter().map(|byte| format!("{byte:02x}")).collect();
            println!("intact: {entries} rows, head {head}");
            ExitCode::SUCCESS
        }
        Ok(Verification::Broken { position, recorded }) => {
            println!("broken: the first bad row is position {position}");
            if !recorded {
                eprintln!("the break was not recorded: this role cannot write the audit head");
            }
            ExitCode::FAILURE
        }
        Err(error) => {
            eprintln!("audit-verify: {error}");
            ExitCode::from(2)
        }
    }
}

async fn run() -> Result<Verification, Box<dyn std::error::Error>> {
    let mut arguments = std::env::args().skip(1);
    let (Some(stream), None) = (arguments.next(), arguments.next()) else {
        return Err("usage: audit-verify <stream id, 32 hex digits>".into());
    };
    if stream.len() != 32 || !stream.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("the stream id must be 32 hex digits".into());
    }
    let stream = StreamId::new(u128::from_str_radix(&stream, 16)?.to_be_bytes());
    let url = std::env::var("PROJECTIONS_DATABASE_URL").map_err(|_| "PROJECTIONS_DATABASE_URL is not set")?;
    // The error of a URL that does not parse may quote it.
    let mut connection = PgConnection::connect(&url)
        .await
        .map_err(|_| "cannot connect to the database")?;
    Ok(verify_audit_log(&mut connection, stream, STATEMENT_TIMEOUT_MS).await?)
}
