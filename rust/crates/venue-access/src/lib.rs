#![doc = include_str!("../README.md")]

use std::{fmt, str::FromStr};

/// Whether a connection may change anything at the venue.
///
/// This describes access, not runtime safety gates. Read-write access still requires
/// reconciliation, kill-switch and halt checks. There is no write-only mode.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Access {
    /// Reads only: do not construct place, modify or cancel routes or handles.
    #[default]
    ReadOnly,
    /// Reads and writes: construct write operations after checking venue agreement.
    ReadWrite,
}

impl Access {
    /// Refuse startup unless this configured mode equals the venue-reported mode.
    ///
    /// Call before constructing operations or serving requests. The adapter must obtain
    /// `reported` from the venue; an unavailable or unknown report is a startup error,
    /// not a reason to substitute the configured mode or the default.
    pub fn check_reported(self, reported: Self) -> Result<(), AccessMismatch> {
        if self == reported {
            Ok(())
        } else {
            Err(AccessMismatch {
                configured: self,
                reported,
            })
        }
    }
}

impl FromStr for Access {
    type Err = InvalidAccess;

    /// Accept exactly `read_only` or `read_write`; no trimming or case folding.
    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "read_only" => Ok(Self::ReadOnly),
            "read_write" => Ok(Self::ReadWrite),
            _ => Err(InvalidAccess),
        }
    }
}

impl fmt::Display for Access {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ReadOnly => "read_only",
            Self::ReadWrite => "read_write",
        })
    }
}

/// A configuration value other than the two supported access modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidAccess;

impl fmt::Display for InvalidAccess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid access mode: expected read_only or read_write")
    }
}

impl std::error::Error for InvalidAccess {}

/// Configured and venue-reported access disagree; startup must stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccessMismatch {
    pub configured: Access,
    pub reported: Access,
}

impl fmt::Display for AccessMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "access mode mismatch: configured {}, venue reported {}",
            self.configured, self.reported
        )
    }
}

impl std::error::Error for AccessMismatch {}
