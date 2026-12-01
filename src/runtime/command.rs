//! # Commands (Internal)
//!
//! This module defines the [`Command`] enum used for communication between
//! user-facing handles and the runtime's event loop. It is `pub(crate)` —
//! internal to the library.
//!
//! ## Design Pattern
//!
//! Handles don't perform I/O directly. Instead, they send [`Command`] messages
//! through an MPSC channel to the runtime, which processes them atomically:
//!
//! ```text
//! ┌─────────────────┐      Command channel      ┌─────────────────┐
//! │ OfferedService  │ ──────────────────────▶ │     SomeIp      │
//! │ServiceOffering  │  cmd_tx.send(Command)  │    Event Loop   │
//! └─────────────────┘                        └─────────────────┘
//! ```
//!
//! ## Command Categories
//!
//! | Category | Commands | Description |
//! |----------|----------|-------------|
//! | Discovery | `Find` | Client service discovery |
//! | Offering | `Offer`, `RegisterEvent` | Server lifecycle |
//! | RPC | `Call`, `FireAndForget` | Client method invocation |
//! | Pub/Sub | `Subscribe`, `Notify` | Event subscription |
//!
//! ## Teardown Commands
//!
//! Handle `Drop` impls cannot await, so they cannot wait for capacity on the
//! bounded command channel (which `notify()` and RPC calls may keep full).
//! [`TeardownCommand`]s (`StopOffer`, `Unsubscribe`) therefore
//! travel on a separate unbounded channel. Its size is bounded in practice by
//! the number of live handles, since each handle emits its teardown once.
//!
//! Ordering matches a single FIFO channel: every teardown carries the number
//! of commands enqueued before it ([`SequencedTeardown::after_commands`]). The
//! event loop applies it only after receiving that many commands, and before
//! the next one. So `notify().await; drop(offering)` sends the event before
//! the StopOffer, and drop-then-re-offer never lets the old StopOffer remove
//! the new offer. A delayed teardown waits only for commands that are already
//! in the bounded queue, so it is never lost.
//!
//! ## Response Pattern
//!
//! Commands that need a response include a `oneshot::Sender<Result<T>>`:
//!
//! ```rust,ignore
//! // (Internal API - not accessible from user code)
//! Command::Call {
//!     service_id,
//!     instance_id,
//!     method_id,
//!     payload,
//!     response: oneshot::Sender<Result<Response>>,
//!     target_endpoint,
//! }
//! ```
//!
//! The runtime sends the result through this channel when done.
//!
//! ## Notification Pattern
//!
//! Long-running operations use `mpsc::Sender` for ongoing notifications:
//!
//! ```rust,ignore
//! // (Internal API - not accessible from user code)
//! Command::Find {
//!     service_id,
//!     instance_id,
//!     notify: mpsc::Sender<ServiceFound>,
//! }
//! ```

use std::net::SocketAddrV4;

use bytes::Bytes;
use tokio::sync::{mpsc, oneshot};

use crate::error::Result;
use crate::runtime::state::ServiceKey;
use crate::{EventId, InstanceId, MajorVersion, MethodId, OfferedEndpoints, ServiceId};

/// Commands sent from handles to the runtime task
pub enum Command {
    /// Find a service
    Find {
        service_id: ServiceId,
        instance_id: InstanceId,
        major_version: MajorVersion,
        notify: mpsc::Sender<ServiceFound>,
    },
    /// Offer a service
    Offer {
        service_id: ServiceId,
        instance_id: InstanceId,
        major_version: u8,
        minor_version: u32,
        /// Transport endpoints to offer on (TCP port, UDP port)
        offer_config: crate::config::OfferConfig,
        response: oneshot::Sender<Result<mpsc::Receiver<ServiceRequest>>>,
    },
    /// Call a method
    Call {
        service_id: ServiceId,
        /// Interface version for the header (the service's major version)
        interface_version: u8,
        method_id: MethodId,
        payload: Bytes,
        response: oneshot::Sender<Result<crate::Response>>,
        /// Target endpoint (resolved by proxy during discovery)
        target_endpoint: SocketAddrV4,
        /// Transport to use
        target_transport: crate::config::Transport,
    },
    /// Fire-and-forget call (no response expected)
    FireAndForget {
        service_id: ServiceId,
        /// Interface version for the header (the service's major version)
        interface_version: u8,
        method_id: MethodId,
        payload: Bytes,
        /// Target endpoint (resolved by proxy during discovery)
        target_endpoint: SocketAddrV4,
        /// Transport to use
        target_transport: crate::config::Transport,
    },
    /// Subscribe to multiple eventgroups (share same endpoint)
    Subscribe {
        service_id: ServiceId,
        instance_id: InstanceId,
        major_version: u8,
        eventgroup_ids: vec1::Vec1<u16>,
        events: mpsc::Sender<crate::Event>,
        /// Returns `subscription_id` on success for tracking unsubscribe
        response: oneshot::Sender<Result<u64>>,
        transport: crate::config::Transport,
        remote_endpoint: std::net::SocketAddrV4,
        sd_endpoint: SocketAddrV4,
        /// Client-side port to use for this subscription attempt.
        /// For UDP: if the port is already owned by this service, returns `AddrInUse`
        /// and `SubscriptionBuilder` retries with the next policy entry.
        /// For TCP: ignored (port selection happens during connection).
        local_port: crate::config::PortSpec,
    },
    /// Register an event ID for a service (validates uniqueness)
    RegisterEvent {
        service_id: ServiceId,
        instance_id: InstanceId,
        major_version: u8,
        event_id: u16,
        response: oneshot::Sender<Result<()>>,
    },
    /// Send a notification event (server-side)
    Notify {
        service_id: ServiceId,
        instance_id: InstanceId,
        major_version: u8,
        /// Target eventgroups (the event may belong to multiple)
        eventgroup_ids: Vec<u16>,
        event_id: EventId,
        payload: Bytes,
    },
    /// Shutdown the runtime
    Shutdown,
    /// Monitor all Service Discovery events
    MonitorSd { events: mpsc::Sender<SdEvent> },
}

/// Lifecycle teardown sent from handle `Drop` impls to the runtime task.
///
/// Delivered on an unbounded channel so that dropping a handle never loses
/// its teardown while the runtime is alive (see module docs).
#[derive(Debug, Clone, Copy)]
pub enum TeardownCommand {
    /// Stop offering a service
    StopOffer {
        service_id: ServiceId,
        instance_id: InstanceId,
        major_version: u8,
    },
    /// Unsubscribe from an eventgroup
    Unsubscribe {
        service_id: ServiceId,
        instance_id: InstanceId,
        major_version: u8,
        eventgroup_id: u16,
        subscription_id: u64,
    },
}

/// A [`TeardownCommand`] stamped with its position in the command stream.
#[derive(Debug)]
pub struct SequencedTeardown {
    /// Number of [`Command`]s enqueued before this teardown was issued. The
    /// runtime applies the teardown once it has received that many commands.
    pub after_commands: u64,
    pub command: TeardownCommand,
}

/// Service Discovery event notification
#[derive(Debug, Clone)]
pub enum SdEvent {
    /// A service has been announced (`OfferService` entry)
    ServiceAvailable {
        service_id: u16,
        instance_id: u16,
        major_version: u8,
        minor_version: u32,
        udp_endpoint: Option<SocketAddrV4>,
        tcp_endpoint: Option<SocketAddrV4>,
        ttl: u32,
    },
    /// A service has been explicitly stopped (`StopOfferService` entry)
    ServiceUnavailable { service_id: u16, instance_id: u16 },
    /// A service's TTL has expired (no longer sending offers)
    ServiceExpired { service_id: u16, instance_id: u16 },
}

/// Service found notification (internal, for find operations).
/// "Not found" is signalled by the notify channel closing.
#[derive(Debug, Clone)]
pub struct ServiceFound {
    pub key: ServiceKey,
    pub offered_endpoints: OfferedEndpoints,
    pub sd_endpoint: SocketAddrV4,
}

/// Application reply to a server-side method call.
///
/// Kept separate from [`crate::error::Error`]: a refusal is a domain outcome
/// carrying the wire return code, not an infrastructure failure.
#[derive(Debug)]
pub enum ServerReply {
    /// Successful response payload (return code `E_OK`).
    Ok(Bytes),
    /// Application refused the call with the given return code.
    Refused(crate::ApplicationError),
}

/// Service request (for offerings)
pub enum ServiceRequest {
    MethodCall {
        method_id: u16,
        payload: Bytes,
        client: SocketAddrV4,
        transport: crate::config::Transport,
        response: oneshot::Sender<ServerReply>,
    },
    FireForget {
        method_id: u16,
        payload: Bytes,
        client: SocketAddrV4,
        transport: crate::config::Transport,
    },
    Subscribe {
        eventgroup_id: u16,
        client: SocketAddrV4,
        transport: crate::config::Transport,
    },
    Unsubscribe {
        eventgroup_id: u16,
        client: SocketAddrV4,
        transport: crate::config::Transport,
    },
}
