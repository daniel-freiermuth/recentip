//! # Error Types
//!
//! This module defines all error types used throughout the library.
//!
//! ## Error Hierarchy
//!
//! The main [`Error`] enum covers all possible failure modes:
//!
//! | Variant | Cause | Recoverable? |
//! |---------|-------|--------------|
//! | [`Error::Io`] | Network I/O failure | Maybe (retry) |
//! | [`Error::Config`] | Invalid configuration | No (fix config) |
//! | [`Error::Protocol`] | Wire protocol violation | No (bug/incompatibility) |
//! | [`Error::RuntimeShutdown`] | `SomeIp` was dropped | No (restart app) |
//! | [`Error::AlreadyOffered`] | Duplicate offer attempt | Yes (use existing) |
//! | [`Error::SubscriptionRejected`] | Server rejected subscription | Maybe (check eventgroup) |
//! | [`Error::NotAvailable`] | Service discovery timed out | Yes (retry later) |
//!
//! ## Usage Pattern
//!
//! ```no_run
//! use recentip::prelude::*;
//! use recentip::handle::OfferedService;
//!
//! async fn call_with_error_handling(proxy: &OfferedService) -> Result<()> {
//!     let method = MethodId::new(0x0001).unwrap();
//!     let payload = b"request";
//!
//!     match proxy.call(method, payload).await {
//!         Ok(response) => { /* success */ }
//!         Err(Error::RuntimeShutdown) => {
//!             // Application is shutting down
//!             return Err(Error::RuntimeShutdown);
//!         }
//!         Err(e) => {
//!             // Log and propagate
//!             eprintln!("Call failed: {}", e);
//!             return Err(e);
//!         }
//!     }
//!     Ok(())
//! }
//! # fn main() {}
//! ```

use std::fmt;
use std::io;

use crate::ReturnCode;

/// Result type alias using the library's [`Error`] type.
pub type Result<T> = std::result::Result<T, Error>;

/// Top-level error type for all library operations.
///
/// This enum covers all possible failure modes. Use pattern matching
/// to handle specific error cases.
#[derive(Debug)]
pub enum Error {
    /// Network I/O error (socket operations, connection failures).
    ///
    /// Wraps a [`std::io::Error`]. May be transient (connection refused)
    /// or permanent (address already in use).
    Io(io::Error),

    /// Configuration error (invalid addresses, ports, etc.).
    ///
    /// Indicates a problem with the provided [`RuntimeConfig`](crate::RuntimeConfig).
    /// Fix the configuration and restart.
    Config(ConfigError),

    /// Protocol-level error (malformed messages, version mismatch).
    ///
    /// Indicates incompatibility with the remote peer or a bug.
    /// Check protocol versions and message formats.
    Protocol(ProtocolError),

    /// The runtime has shut down.
    ///
    /// Occurs when the [`SomeIp`](crate::SomeIp) is dropped while
    /// operations are pending. Application is terminating.
    RuntimeShutdown,

    /// Service/instance is already offered or bound.
    ///
    /// A service can only be offered once per instance ID. Use the
    /// existing `ServiceOffering` handle.
    AlreadyOffered,

    /// Subscription was rejected by the server.
    ///
    /// The server sent a `SubscribeEventgroupNack` (TTL=0) in response
    /// to our subscription request.
    SubscriptionRejected,

    /// Service discovery failed - the service could not be found.
    ///
    /// Returned by `OfferedService::available()` when the find request
    /// expires without locating the service.
    ///
    /// Causes:
    /// - No server is offering the requested service/instance
    /// - Network issues preventing SD messages from being received
    /// - Find request exhausted all repetitions (default: 3)
    ///
    /// This is recoverable - you can retry the discovery later.
    NotAvailable,

    /// Invalid service ID (0x0000 or 0xFFFF are reserved).
    ///
    /// Service IDs 0x0000 and 0xFFFF are reserved by the SOME/IP specification
    /// and cannot be used. Use a valid service ID in range 0x0001-0xFFFE.
    InvalidServiceId,

    /// The configured transport policy has no matching transport for this service.
    ///
    /// The service was discovered but its offered endpoints (UDP-only or TCP-only)
    /// are incompatible with the strict policy set via
    /// [`transport_policy`](crate::SomeIpBuilder::transport_policy). For example,
    /// a TCP-only policy fails when the server only offers UDP.
    ///
    /// To fix: use [`TransportPolicy::prefer_tcp`](crate::TransportPolicy::prefer_tcp)
    /// or [`TransportPolicy::prefer_udp`](crate::TransportPolicy::prefer_udp) which
    /// include a fallback, or ensure the server offers the required transport.
    TransportMismatch,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Config(e) => write!(f, "Configuration error: {}", e.message),
            Self::Protocol(e) => write!(f, "Protocol error: {}", e.message),
            Self::RuntimeShutdown => write!(f, "SomeIp has shut down"),
            Self::AlreadyOffered => write!(f, "Service/instance is already offered or bound"),
            Self::SubscriptionRejected => write!(f, "Subscription rejected by server"),
            Self::NotAvailable => write!(f, "Service could not be found"),
            Self::InvalidServiceId => {
                write!(f, "Invalid service ID (0x0000 and 0xFFFF are reserved)")
            }
            Self::TransportMismatch => write!(
                f,
                "Transport policy has no matching transport for the offered service endpoints"
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// Configuration error
#[derive(Debug)]
pub struct ConfigError {
    pub message: String,
}

impl ConfigError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// Protocol-level error
#[derive(Debug)]
pub struct ProtocolError {
    pub message: String,
    /// SOME/IP return code (for server error responses)
    pub return_code: Option<ReturnCode>,
}

impl ProtocolError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            return_code: None,
        }
    }

    /// Create a protocol error with a specific SOME/IP return code
    pub fn with_return_code(message: impl Into<String>, return_code: ReturnCode) -> Self {
        Self {
            message: message.into(),
            return_code: Some(return_code),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_variants() -> Vec<Error> {
        vec![
            Error::Io(io::Error::other("socket gone")),
            Error::Config(ConfigError::new("bad port")),
            Error::Protocol(ProtocolError::new("bad header")),
            Error::RuntimeShutdown,
            Error::AlreadyOffered,
            Error::SubscriptionRejected,
            Error::NotAvailable,
            Error::InvalidServiceId,
            Error::TransportMismatch,
        ]
    }

    #[test]
    fn display_distinguishes_every_variant() {
        let messages: Vec<String> = all_variants().iter().map(ToString::to_string).collect();
        for message in &messages {
            assert!(!message.is_empty(), "variant renders an empty message");
        }
        let unique: std::collections::HashSet<&String> = messages.iter().collect();
        assert_eq!(
            unique.len(),
            messages.len(),
            "duplicate messages: {messages:?}"
        );
    }

    #[test]
    fn display_includes_wrapped_details() {
        assert!(
            Error::Io(io::Error::other("socket gone"))
                .to_string()
                .contains("socket gone")
        );
        assert!(
            Error::Config(ConfigError::new("bad port"))
                .to_string()
                .contains("bad port")
        );
        assert!(
            Error::Protocol(ProtocolError::new("bad header"))
                .to_string()
                .contains("bad header")
        );
    }
}
