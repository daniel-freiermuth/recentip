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
//! | Discovery | `Find`, `StopFind` | Client service discovery |
//! | Offering | `Offer`, `Bind`, `StartAnnouncing`, `StopAnnouncing` | Server lifecycle |
//! | RPC | `Call`, `FireAndForget` | Client method invocation |
//! | Pub/Sub | `Subscribe`, `Notify` | Event subscription |
//!
//! Unsubscribes are not commands: a dropped `Subscription` sends one
//! [`UnsubscribeEventgroup`] per eventgroup through a separate unbounded channel.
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
//!     notify: mpsc::Sender<ServiceAvailability>,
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
        notify: mpsc::Sender<ServiceAvailability>,
    },
    /// Stop finding a service
    StopFind {
        service_id: ServiceId,
        instance_id: InstanceId,
        major_version: MajorVersion,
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
    /// Stop offering a service
    StopOffer {
        service_id: ServiceId,
        instance_id: InstanceId,
        major_version: u8,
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

/// Unsubscribe one eventgroup of a dropped `Subscription`.
///
/// Sent through an unbounded channel instead of the bounded [`Command`] channel:
/// `Subscription::drop` is synchronous and cannot wait for capacity, so a full
/// command channel would lose the unsubscribe and the eventgroup would keep being
/// renewed on every offer. The queue stays bounded by the subscriptions the
/// runtime has accepted. The event loop applies all queued unsubscribes before
/// each [`Command`], keeping them ordered before commands sent after the drop.
#[derive(Clone, Copy)]
pub struct UnsubscribeEventgroup {
    pub service_id: ServiceId,
    pub instance_id: InstanceId,
    pub major_version: u8,
    pub eventgroup_id: u16,
    pub subscription_id: u64,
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

/// Service availability notification (internal, for find operations)
#[derive(Debug, Clone)]
pub enum ServiceAvailability {
    Available {
        key: ServiceKey,
        offered_endpoints: OfferedEndpoints,
        sd_endpoint: SocketAddrV4,
    },
}

/// Service request (for offerings)
pub enum ServiceRequest {
    MethodCall {
        method_id: u16,
        payload: Bytes,
        client: SocketAddrV4,
        transport: crate::config::Transport,
        response: oneshot::Sender<Result<Bytes>>,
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
