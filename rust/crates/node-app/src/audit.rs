//! Use the monitor's own bounded queue. Its failure reading must survive a
//! recovery between polls, even when the runner cannot take another input.
pub(crate) use projections_postgres::AuditMonitor;
