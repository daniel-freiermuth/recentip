//! # `SomeIp` State (Internal)
//!
//! This module contains the central state structure and supporting types
//! used by the runtime's event loop. It is `pub(crate)` — internal to the
//! library.
//!
//! ## Design Philosophy
//!
//! All mutable state lives in [`RuntimeState`]. The event loop owns this
//! structure exclusively, avoiding the need for locks or atomic operations.
//! Handler functions in other modules (client, server, sd) take `&mut RuntimeState`
//! and return [`Action`](crate::sd::Action) values for the event loop to execute.
//!
//! ## Key Data Structures
//!
//! | Type | Purpose |
//! |------|---------|
//! | [`RuntimeState`] | Top-level state container |
//! | [`ServiceKey`] | Identifies a service+instance+version tuple |
//! | [`OfferedService`] | State for a service we're offering |
//! | [`DiscoveredService`] | State for a service we've discovered |
//! | [`PendingCall`] | Tracks an outstanding RPC call |
//! | [`ClientSubscription`] | Client-side subscription to an eventgroup |
//! | [`ServerSubscriber`] | Server's view of a subscribed client |
//!
//! ## Session ID Management
//!
//! Per SOME/IP spec:
//! - Session IDs are 16-bit, wrapping from 0xFFFF → 0x0001 (never 0x0000)
//! - Separate counters for multicast SD and unicast SD
//! - "Reboot flag" set on first message after startup
//!
//! The `next_session_id()` and `next_unicast_session_id()` methods handle this.
//!
//! ## Contributor Notes
//!
//! When adding new features:
//! 1. Add state fields to [`RuntimeState`]
//! 2. Add key types if needed (like [`ServiceKey`], [`CallKey`])
//! 3. Update `new()` to initialize new fields
//! 4. Add accessor methods if handlers in other modules need them

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bytes::Bytes;
use dashmap::DashMap;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::time::Instant;

use super::command::ServiceRequest;
use super::sd::Action;
use crate::config::{MethodConfig, RuntimeConfig, Transport};
use crate::error::Result;
use crate::runtime::event_loop::cluster_sd_actions;
use crate::tcp::TcpSendMessage;
use crate::wire::SdMessage;
use crate::{InstanceId, OfferedEndpoints, PortSpec, ServiceId};

// ============================================================================
// SERVICE KEYS
// ============================================================================

/// Key for service identification
///
/// Per SOME/IP-SD spec, a service is uniquely identified by the tuple
/// `(service_id, instance_id, major_version)`. Different major versions
/// of the same service are considered different services.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ServiceKey {
    pub(crate) service_id: u16,
    pub(crate) instance_id: u16,
    pub(crate) major_version: u8,
}

impl ServiceKey {
    pub(crate) const fn new(
        service_id: ServiceId,
        instance_id: InstanceId,
        major_version: u8,
    ) -> Self {
        Self {
            service_id: service_id.value(),
            instance_id: instance_id.value(),
            major_version,
        }
    }

    /// Check if this key matches another key (supports wildcards on both sides)
    /// - `instance_id` 0xFFFF matches any instance
    /// - `major_version` 0xFF matches any version
    pub(crate) const fn matches(self, other: Self) -> bool {
        self.service_id == other.service_id
            && (self.instance_id == 0xFFFF
                || self.instance_id == other.instance_id
                || other.instance_id == 0xFFFF)
            && (self.major_version == 0xFF
                || self.major_version == other.major_version
                || other.major_version == 0xFF)
    }
}

/// Key for tracking server-side subscribers
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SubscriberKey {
    pub(crate) service_id: u16,
    pub(crate) instance_id: u16,
    pub(crate) major_version: u8,
    pub(crate) eventgroup_id: u16,
}

/// Server-side subscription with TTL expiration tracking
///
/// Per SOME/IP-SD spec (`feat_req_someipsd_445`), subscriptions have a TTL
/// and must be cleaned up when the TTL expires without renewal.
#[derive(Debug, Clone)]
pub struct ServerSubscription {
    /// Client's event endpoint (where to send events)
    pub(crate) endpoint: SocketAddrV4,
    /// Transport protocol for sending events to this subscriber
    pub(crate) transport: crate::config::Transport,
    /// When this subscription expires (based on client's TTL).
    /// `None` means infinite TTL (0xFFFFFF) - never expires per `feat_req_someipsd_431`.
    pub(crate) expires_at: Option<tokio::time::Instant>,
}

/// Key for pending calls
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CallKey {
    pub(crate) client_id: u16,
    pub(crate) session_id: u16,
}

// ============================================================================
// PEER SESSION TRACKING (Reboot Detection)
// ============================================================================

/// Tracks session state for a remote peer on a specific channel (multicast or unicast).
///
/// Per SOME/IP-SD spec (`feat_req_someipsd_765`), each peer has separate session counters
/// for multicast and unicast SD messages. Reboot detection must track these independently.
#[derive(Debug, Clone, Copy, Default)]
pub struct PeerChannelSession {
    /// Last observed session ID from this peer on this channel
    pub(crate) last_session_id: Option<u16>,
    /// Last observed reboot flag from this peer on this channel
    pub(crate) last_reboot_flag: bool,
}

impl PeerChannelSession {
    /// Check if the new message indicates a peer reboot.
    ///
    /// Per `feat_req_someipsd_764`, reboot is detected when:
    /// 1. Reboot flag transitions from 0 to 1 (explicit reboot), OR
    /// 2. Reboot flag is 1 AND session ID regresses (`session_id` < `last_session_id`)
    ///
    /// Returns true if reboot detected.
    pub(crate) fn check_and_update(&mut self, session_id: u16, reboot_flag: bool) -> bool {
        tracing::debug!(
            "check_and_update: incoming session_id={}, reboot_flag={}, stored last_session_id={:?}, last_reboot_flag={}",
            session_id,
            reboot_flag,
            self.last_session_id,
            self.last_reboot_flag
        );

        let reboot_detected = match (self.last_session_id, self.last_reboot_flag) {
            // First message from this peer on this channel - establish baseline
            (None, _) => {
                tracing::debug!("  => First contact - establishing baseline, no reboot");
                false
            }

            // Case 1: Reboot flag transition 0 → 1
            (Some(_), false) if reboot_flag => {
                tracing::warn!(
                    "  => REBOOT DETECTED: Case 1 - reboot flag transitioned false → true"
                );
                true
            }

            // Case 2: Reboot flag stays 1, and new session_id is not greater than old.
            // Per spec (feat_req_someipsd_764): old.reboot==1 AND new.reboot==1 AND
            // old.session_id >= new.session_id → Reboot detected.
            // Equal session_id covers retransmits-that-look-like-reboots and is accepted
            // per spec in preference to missing a real reboot.
            (Some(last_session), true) if reboot_flag && session_id <= last_session => {
                tracing::warn!(
                    "  => REBOOT DETECTED: Case 2 - session regression {} → {} with reboot flag still set",
                    last_session,
                    session_id
                );
                true
            }

            // Normal case: flag 1 → 0 is wraparound completion, not reboot
            // Normal case: session incrementing normally
            _ => {
                tracing::debug!("  => Normal case - no reboot");
                false
            }
        };

        // Update stored state
        self.last_session_id = Some(session_id);
        self.last_reboot_flag = reboot_flag;

        tracing::debug!(
            "  => Updated stored state: last_session_id={:?}, last_reboot_flag={}",
            self.last_session_id,
            self.last_reboot_flag
        );

        reboot_detected
    }
}

/// Tracks session state for both multicast and unicast channels from a peer.
///
/// Per `feat_req_someipsd_765`:
/// - Multicast channel: `FindService`, `OfferService`
/// - Unicast channel: `SubscribeEventgroup`, `SubscribeEventgroupAck`, `StopSubscribeEventgroup`
#[derive(Debug, Clone, Default)]
pub struct PeerSessionState {
    /// Session tracking for multicast SD messages
    pub(crate) multicast: PeerChannelSession,
    /// Session tracking for unicast SD messages
    pub(crate) unicast: PeerChannelSession,
}

impl PeerSessionState {
    /// Check for reboot on the specified channel and reset both channels if detected.
    ///
    /// Per `feat_req_someipsd_871`/`feat_req_someipsd_872`: A reboot affects the entire peer,
    /// not just one channel. If we detect reboot on multicast, the unicast channel is also
    /// rebooted, and vice versa.
    ///
    /// Returns true if reboot was detected.
    pub(crate) fn check_reboot_and_reset(
        &mut self,
        channel: SdChannel,
        session_id: u16,
        reboot_flag: bool,
    ) -> bool {
        let reboot_detected = match channel {
            SdChannel::Multicast => self.multicast.check_and_update(session_id, reboot_flag),
            SdChannel::Unicast => self.unicast.check_and_update(session_id, reboot_flag),
        };

        if reboot_detected {
            // Reset session tracking on BOTH channels
            // A peer reboot affects all communication channels
            self.multicast = PeerChannelSession::default();
            self.unicast = PeerChannelSession::default();
        }

        reboot_detected
    }
}

/// Identifies whether an SD message is on the multicast or unicast channel
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SdChannel {
    Multicast,
    Unicast,
}

// ============================================================================
// RPC MESSAGE TYPES
// ============================================================================

/// Message received from an RPC socket task
#[derive(Debug)]
pub struct RpcMessage {
    /// Local port the message arrived on. Used to route to the correct offered
    /// service: together with `service_id` from the parsed header this
    /// unambiguously identifies the right `OfferedService` even when multiple
    /// services share one UDP socket (different service_ids) or when multiple
    /// instances of the same service_id each occupy their own dedicated port.
    pub(crate) local_port: u16,
    pub(crate) data: Bytes,
    pub(crate) from: SocketAddrV4,
}

/// Message to send via an RPC socket task  
#[derive(Debug)]
pub struct RpcSendMessage {
    pub(crate) data: Bytes,
    pub(crate) to: SocketAddrV4,
}

/// Transport sender for offered services - either UDP or TCP
#[derive(Debug, Clone)]
pub enum RpcTransportSender {
    /// UDP socket sender
    Udp(mpsc::Sender<RpcSendMessage>),
    /// TCP server sender
    Tcp(mpsc::Sender<TcpSendMessage>),
}

impl RpcTransportSender {
    /// Send a message to the specified target
    pub(crate) async fn send(&self, data: Bytes, to: SocketAddrV4) -> Result<()> {
        use crate::error::Error;
        match self {
            Self::Udp(tx) => tx
                .send(RpcSendMessage { data, to })
                .await
                .map_err(|_| Error::RuntimeShutdown),
            Self::Tcp(tx) => tx
                .send(TcpSendMessage { data, to })
                .await
                .map_err(|_| Error::RuntimeShutdown),
        }
    }
}

// ============================================================================
// OFFERED SERVICES (SERVER-SIDE)
// ============================================================================

/// Tracked offered service (our offerings)
pub struct OfferedService {
    pub(crate) major_version: u8,
    pub(crate) minor_version: u32,
    pub(crate) requests_tx: mpsc::Sender<ServiceRequest>,
    pub(crate) last_offer: Instant,
    /// UDP endpoint for this service instance (if offering via UDP)
    pub(crate) udp_endpoint: Option<SocketAddrV4>,
    /// UDP transport sender (if offering via UDP)
    pub(crate) udp_transport: Option<RpcTransportSender>,
    /// TCP endpoint for this service instance (if offering via TCP)
    pub(crate) tcp_endpoint: Option<SocketAddrV4>,
    /// TCP transport sender (if offering via TCP)
    pub(crate) tcp_transport: Option<RpcTransportSender>,
    /// Channel to close TCP connections from a specific peer (feat_req_someipsd_872)
    pub(crate) tcp_close_peer_tx: Option<mpsc::Sender<(Ipv4Addr, Vec<u16>)>>,
    /// Configuration for which methods use EXCEPTION message type
    pub(crate) method_config: MethodConfig,
    /// Whether currently announcing via SD (false = bound but not announced)
    pub(crate) is_announcing: bool,
}

// ============================================================================
// DISCOVERED SERVICES (CLIENT-SIDE)
// ============================================================================

/// Discovered remote service
///
/// Note: `major_version` is part of `DiscoveredServiceKey`, not stored here.
#[derive(Debug, Clone)]
pub struct DiscoveredService {
    /// UDP endpoint for sending SOME/IP RPC messages (if using UDP transport)
    /// TCP endpoint for sending SOME/IP RPC messages (if using TCP transport)
    pub(crate) offered_endpoints: OfferedEndpoints,
    /// SD endpoint for sending SD messages (`SubscribeEventgroup`, etc.)
    pub(crate) sd_endpoint: SocketAddrV4,
    #[allow(dead_code)] // Fields used for version matching in future
    pub(crate) minor_version: u32,
    pub(crate) ttl_expires: Instant,
}

impl DiscoveredService {
    /// Check if the service offer is still alive (TTL not expired)
    pub(crate) fn is_alive(&self) -> bool {
        Instant::now() < self.ttl_expires
    }

    /// Whether a SOME/IP message from `from` was sent by this offer: one of its
    /// offered endpoints.
    pub(crate) fn sends_from(&self, from: SocketAddrV4) -> bool {
        match self.offered_endpoints {
            OfferedEndpoints::UdpOnly(udp) => udp == from,
            OfferedEndpoints::TcpOnly(tcp) => tcp == from,
            OfferedEndpoints::Both { udp, tcp } => udp == from || tcp == from,
        }
    }
}

// ============================================================================
// CLIENT-SIDE SUBSCRIPTIONS
// ============================================================================

/// Tracked find request
pub struct FindRequest {
    pub(crate) notify: mpsc::Sender<super::command::ServiceAvailability>,
    pub(crate) repetitions_left: u32,
    pub(crate) last_find: Instant,
}

/// Active subscription (client-side)
pub struct ClientSubscription {
    pub(crate) subscription_id: u64,
    pub(crate) eventgroup_id: u16,
    pub(crate) events_tx: mpsc::Sender<crate::Event>,
    /// Local endpoint for this subscription (events are received on this port)
    pub(crate) local_endpoint: SocketAddrV4,
    pub(crate) transport: crate::config::Transport,
    /// True if this subscription has a dedicated socket task (UDP subscriptions only)
    /// TCP subscriptions receive events via the shared TCP connection handler
    pub(crate) has_dedicated_socket: bool,
    /// The connection key used for TCP subscriptions (0 = shared connection, >0 = dedicated)
    /// Used for routing: events from `conn_key=0` only go to subscriptions with `conn_key=0`
    pub(crate) tcp_conn_key: u64,
    // pub(crate) sd_endpoint: SocketAddr,
}

/// Receiver task of a dedicated UDP subscription socket (client-side).
///
/// The task owns the socket, so its port stays bound until the task has ended.
pub struct DedicatedSubscriptionSocket {
    pub(crate) task: tokio::task::JoinHandle<()>,
    /// Event routes of the socket. Once every subscription on it is dropped,
    /// the task exits on its next poll.
    pub(crate) routes: UdpSubscriptionRoutes,
}

/// A subscription receiving its events on a dedicated UDP subscription socket.
struct UdpSubscriptionRoute {
    key: ServiceKey,
    /// Server endpoint the subscription was sent to; its events come from there.
    remote: SocketAddrV4,
    events_tx: mpsc::Sender<crate::Event>,
}

/// Where a notification received on a dedicated UDP subscription socket goes.
pub enum UdpRoute {
    /// Deliver it to the channel of the subscription of this service instance.
    Deliver(ServiceKey, mpsc::Sender<crate::Event>),
    /// No subscription on the socket belongs to the sending service instance.
    Unrouted,
    /// Every subscription on the socket was dropped; the socket is closed.
    Closed,
}

/// Shared state behind [`UdpSubscriptionRoutes`].
struct UdpSubscriptionRoutesInner {
    /// Routes of the socket; `None` once the socket is closed.
    routes: Mutex<Option<Vec<UdpSubscriptionRoute>>>,
    /// Wakes the receiver task when routes were removed or the socket was
    /// closed, so it stops waiting on the removed routes' channels.
    removed: Notify,
}

/// Event routes of one dedicated UDP subscription socket.
///
/// Subscriptions of other services, service instances or major versions may
/// share the socket (see [`RuntimeState::find_reusable_subscription_endpoint`]),
/// so its receiver task routes every notification to the subscription of the
/// service instance that sent it. Shared between the event loop, which adds
/// routes, and the receiver task, which routes and closes the socket once every
/// route is gone.
#[derive(Clone)]
pub struct UdpSubscriptionRoutes(Arc<UdpSubscriptionRoutesInner>);

impl UdpSubscriptionRoutes {
    /// Routes of a new socket opened for the subscription of `key` sent to `remote`.
    pub(crate) fn new(
        key: ServiceKey,
        remote: SocketAddrV4,
        events_tx: mpsc::Sender<crate::Event>,
    ) -> Self {
        Self(Arc::new(UdpSubscriptionRoutesInner {
            routes: Mutex::new(Some(vec![UdpSubscriptionRoute {
                key,
                remote,
                events_tx,
            }])),
            removed: Notify::new(),
        }))
    }

    /// Route the events of `key` sent from `remote` arriving on this socket to `events_tx`.
    ///
    /// Returns `false` if the socket is closed and cannot receive them.
    pub(crate) fn add(
        &self,
        key: ServiceKey,
        remote: SocketAddrV4,
        events_tx: mpsc::Sender<crate::Event>,
    ) -> bool {
        self.lock()
            .as_mut()
            .map(|routes| {
                routes.push(UdpSubscriptionRoute {
                    key,
                    remote,
                    events_tx,
                });
            })
            .is_some()
    }

    /// Route a notification of `service_id` with `interface_version` sent from `from`.
    ///
    /// Dropped subscriptions are pruned first; once none is left, the socket is
    /// closed. The notification goes to the subscription of `service_id` whose
    /// server sent it: the current discovered offer of the subscription's service
    /// instance, checked like on the shared client RPC endpoint (so it follows
    /// an offer refresh that moves the endpoint), or the server endpoint the
    /// subscription was sent to if that instance is not discovered. A server
    /// offers each instance and major version of a service from its own
    /// endpoint. Notifications from any other sender, e.g. an instance whose
    /// subscription already left the socket, are not delivered. Should several
    /// major versions be offered from one endpoint, the interface version picks
    /// the subscription.
    pub(crate) fn route(
        &self,
        service_id: u16,
        interface_version: u8,
        from: SocketAddrV4,
        discovered: &DashMap<ServiceKey, DiscoveredService>,
    ) -> UdpRoute {
        Self::route_in(
            &mut self.lock(),
            service_id,
            interface_version,
            from,
            discovered,
        )
    }

    /// [`Self::route`] on the locked routes; `None` once the socket is closed.
    fn route_in(
        slot: &mut Option<Vec<UdpSubscriptionRoute>>,
        service_id: u16,
        interface_version: u8,
        from: SocketAddrV4,
        discovered: &DashMap<ServiceKey, DiscoveredService>,
    ) -> UdpRoute {
        let Some(routes) = Self::prune_dropped(slot) else {
            return UdpRoute::Closed;
        };

        let sent_from = |route: &&UdpSubscriptionRoute| {
            route.key.service_id == service_id
                && discovered
                    .get(&route.key)
                    .map_or(route.remote == from, |offer| offer.sends_from(from))
        };
        let mut candidates = routes.iter().filter(sent_from);
        let target = match (candidates.next(), candidates.next()) {
            (only, None) => only,
            (_, Some(_)) => routes
                .iter()
                .filter(sent_from)
                .find(|route| route.key.major_version == interface_version),
        };
        target.map_or(UdpRoute::Unrouted, |route| {
            UdpRoute::Deliver(route.key, route.events_tx.clone())
        })
    }

    /// Drop the routes whose subscription was dropped; once none is left, close
    /// the socket. Returns the remaining routes, `None` once the socket is closed.
    fn prune_dropped(
        slot: &mut Option<Vec<UdpSubscriptionRoute>>,
    ) -> Option<&mut Vec<UdpSubscriptionRoute>> {
        if let Some(routes) = slot.as_mut() {
            routes.retain(|route| !route.events_tx.is_closed());
            if routes.is_empty() {
                *slot = None;
            }
        }
        slot.as_mut()
    }

    /// Channels of the subscriptions still on the socket, for the receiver task
    /// to wait on. Dropped subscriptions are pruned first; once none is left,
    /// the socket is closed and `None` is returned.
    pub(crate) fn open_channels(&self) -> Option<Vec<mpsc::Sender<crate::Event>>> {
        Self::prune_dropped(&mut self.lock())
            .map(|routes| routes.iter().map(|route| route.events_tx.clone()).collect())
    }

    /// Wait until routes are removed from the socket or the socket is closed.
    pub(crate) async fn removed(&self) {
        self.0.removed.notified().await;
    }

    /// Whether every subscription on the socket is gone (or the socket is closed),
    /// so its receiver task is about to exit.
    pub(crate) fn is_unused(&self) -> bool {
        self.lock()
            .as_ref()
            .is_none_or(|routes| routes.iter().all(|route| route.events_tx.is_closed()))
    }

    /// Close the socket: it takes no more routes.
    pub(crate) fn close(&self) {
        *self.lock() = None;
        self.0.removed.notify_one();
    }

    /// Keep only the routes for which `keep(key, events_tx)` holds.
    ///
    /// Removed routes no longer hold their subscription's channel open.
    fn retain(&self, mut keep: impl FnMut(&ServiceKey, &mpsc::Sender<crate::Event>) -> bool) {
        let removed = self.lock().as_mut().is_some_and(|routes| {
            let before = routes.len();
            routes.retain(|route| keep(&route.key, &route.events_tx));
            routes.len() < before
        });
        if removed {
            self.0.removed.notify_one();
        }
    }

    fn lock(&self) -> MutexGuard<'_, Option<Vec<UdpSubscriptionRoute>>> {
        // No route update can panic halfway, so a poisoned lock still holds consistent routes.
        self.0.routes.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Task of a server-side UDP RPC socket.
///
/// The task owns the socket, so its port stays bound until the task has ended. It ends
/// once every sender of its channel is gone: the `OfferedService`s using the socket and
/// the `ResponseContext`s of requests on it that still await a response.
pub struct ServerUdpRpcSocket {
    pub(crate) task: tokio::task::JoinHandle<()>,
    /// Local endpoint the socket is bound to.
    pub(crate) endpoint: SocketAddrV4,
    /// Weak handle to the task's send channel; does not keep the socket open.
    pub(crate) send_tx: mpsc::WeakSender<RpcSendMessage>,
}

/// Pending RPC call (client-side)
pub struct PendingCall {
    pub(crate) response: oneshot::Sender<Result<crate::Response>>,
}

/// Key for pending subscriptions
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PendingSubscriptionKey {
    pub(crate) service_id: u16,
    pub(crate) instance_id: u16,
    pub(crate) major_version: u8,
    pub(crate) eventgroup_id: u16,
}

/// Pending subscription waiting for ACK/NACK from server
pub struct PendingSubscription {
    pub(crate) subscription_id: u64,
    pub(crate) response: Option<oneshot::Sender<crate::error::Result<u64>>>,
}

/// Key for tracking multi-eventgroup subscriptions
/// A multi-eventgroup subscription uses the same `subscription_id` for all eventgroups
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MultiEventgroupSubscriptionKey {
    pub(crate) service_id: u16,
    pub(crate) instance_id: u16,
    pub(crate) major_version: u8,
    pub(crate) subscription_id: u64,
}

/// State for a multi-eventgroup subscription waiting for all ACKs
pub struct MultiEventgroupSubscription {
    /// All eventgroup IDs in this subscription
    pub(crate) eventgroup_ids: Vec<u16>,
    /// Eventgroups that have been `ACKed` (set)
    pub(crate) acked_eventgroups: HashSet<u16>,
    /// Response channel to send result when all `ACKed` or any `NACKed`
    pub(crate) response: Option<oneshot::Sender<crate::error::Result<u64>>>,
}

// ============================================================================
// SERVER-SIDE RESPONSE TRACKING
// ============================================================================

/// Pending server response (server-side) - holds context to send response back
#[derive(Debug, Clone)]
pub struct PendingServerResponse {
    pub(crate) service_id: u16,
    pub(crate) method_id: u16,
    pub(crate) client_id: u16,
    pub(crate) session_id: u16,
    pub(crate) interface_version: u8,
    pub(crate) client_addr: SocketAddrV4,
    /// Whether this method uses EXCEPTION (0x81) for errors instead of RESPONSE (0x80)
    pub(crate) uses_exception: bool,
    /// Transport to use for sending the response - captured when request received
    /// This allows responses to be sent even after the service offering is dropped
    pub(crate) rpc_transport: RpcTransportSender,
}

// ============================================================================
// RUNTIME STATE
// ============================================================================

/// `SomeIp` state managed by the runtime task
pub struct RuntimeState {
    /// SD endpoint (port 30490) - only for Service Discovery
    pub(crate) local_endpoint: SocketAddrV4,
    /// Client RPC endpoint (ephemeral port) - for sending client RPC requests
    /// Per `feat_req_someip_676`: Port 30490 is only for SD, not for RPC
    pub(crate) client_rpc_endpoint: SocketAddrV4,
    /// Sender for client RPC messages (sends to `client_rpc_socket` task)
    pub(crate) client_rpc_tx: mpsc::Sender<RpcSendMessage>,
    /// Services we're offering
    pub(crate) offered: HashMap<ServiceKey, OfferedService>,
    /// Registered event IDs per service (for uniqueness validation)
    pub(crate) registered_events: HashMap<ServiceKey, HashSet<u16>>,
    /// Services we're looking for
    pub(crate) find_requests: HashMap<ServiceKey, FindRequest>,
    /// Discovered remote services (shared with client handles for is_offer_alive())
    pub(crate) discovered: Arc<DashMap<ServiceKey, DiscoveredService>>,
    /// Active subscriptions (client-side)
    pub(crate) subscriptions: HashMap<ServiceKey, Vec<ClientSubscription>>,
    /// Server-side subscribers (clients subscribed to our offered services)
    /// Each subscription includes TTL expiration for cleanup per `feat_req_someipsd_445`
    pub(crate) server_subscribers: HashMap<SubscriberKey, Vec<ServerSubscription>>,
    /// Static event listeners (client-side, no SD)
    pub(crate) static_listeners: HashMap<SubscriberKey, mpsc::Sender<crate::Event>>,
    /// Pending RPC calls waiting for responses
    pub(crate) pending_calls: HashMap<CallKey, PendingCall>,
    /// Pending subscriptions waiting for ACK/NACK (single eventgroup subscriptions)
    pub(crate) pending_subscriptions: HashMap<PendingSubscriptionKey, Vec<PendingSubscription>>,
    /// Multi-eventgroup subscriptions waiting for ALL ACKs (or any NACK)
    /// "All or nothing" semantics: subscription only succeeds if ALL eventgroups ACK
    pub(crate) multi_eventgroup_subscriptions:
        HashMap<MultiEventgroupSubscriptionKey, MultiEventgroupSubscription>,
    /// Client ID for outgoing requests
    pub(crate) client_id: u16,
    /// SD session ID counter for multicast messages (per `feat_req_someipsd_41`)
    multicast_session_id: u16,
    /// SD session ID counter for unicast messages (per `feat_req_someipsd_41`)
    unicast_session_id: u16,
    /// Whether the multicast session ID has wrapped around at least once
    multicast_has_wrapped_once: bool,
    /// Whether the unicast session ID has wrapped around at least once
    unicast_has_wrapped_once: bool,
    /// Pending initial offers waiting to be clustered and sent (time-based batching)
    pub(crate) pending_initial_offers: Vec<ServiceKey>,
    /// Deadline for flushing pending initial offers (None if no pending offers)
    pub(crate) pending_offers_deadline: Option<Instant>,
    /// Last time the periodic cycle ran (for coordination with pending offer flush)
    pub(crate) last_periodic_cycle: Option<Instant>,
    /// Pending outward unicast SD actions waiting to be clustered and sent (time-based batching)
    /// This includes: initial subscribes, offer-triggered subscribes, find-triggered offers, subscribe ACKs/NACKs
    pending_unicast_sd: Vec<Action>,
    /// Deadline for flushing pending unicast SD actions (None if no pending actions)
    pending_unicast_sd_deadline: Option<Instant>,
    /// Configuration
    pub(crate) config: RuntimeConfig,
    /// Session tracking per peer for reboot detection (`feat_req_someipsd_764`, `feat_req_someipsd_765`)
    /// Tracks both multicast and unicast session counters independently per peer
    pub(crate) peer_sessions: HashMap<Ipv4Addr, PeerSessionState>,
    /// SD event monitors - channels to send all SD events to
    pub(crate) sd_monitors: Vec<mpsc::Sender<crate::SdEvent>>,
    /// Next subscription ID for client-side subscriptions (unique per handle)
    next_subscription_id: u64,
    /// Monotonically increasing port counter for server-side RPC sockets.
    /// Incremented by 1 each time a port is successfully bound (or skipped due
    /// to `AddrInUse`), so re-offering after a stop and externally-occupied
    /// ports never cause a collision with a still-running service.
    pub(crate) next_server_rpc_port: u16,
    /// Tracks which (`service_id`, `instance_id`) pairs are using each UDP subscription endpoint (port).
    /// Every key is a bound UDP socket the UDP subscribe path may share; TCP subscriptions
    /// must never register here, since their local port is not a UDP socket.
    /// This enables endpoint reuse across DIFFERENT services while maintaining isolation
    /// within the SAME service (events can be routed by `service_id` in header, but not by eventgroup).
    /// Key: port number, Value: set of (`service_id`, `instance_id`) using that port
    pub(crate) subscription_endpoint_usage: HashMap<u16, HashSet<(u16, u16)>>,
    /// Receiver task and event routes of every dedicated UDP subscription socket, keyed
    /// by its bound port. A subscription sharing an open socket is added to its routes,
    /// so the socket delivers that subscription's events to it.
    /// A task may still hold its socket after the runtime processed the `Unsubscribe` and
    /// removed the port from `subscription_endpoint_usage` (it has not been scheduled yet).
    /// Before binding a fixed port again, the subscribe path awaits such a task here
    /// instead of racing it.
    pub(crate) dedicated_subscription_sockets: HashMap<u16, DedicatedSubscriptionSocket>,
    /// Task of every server-side UDP RPC socket, keyed by its bound port. After its
    /// offering stopped, a socket stays open while a response on it is pending, and its
    /// task may still hold the port for a moment after the last sender is gone. Offering
    /// on that fixed port again takes over the open socket or awaits the task here.
    pub(crate) server_udp_rpc_sockets: HashMap<u16, ServerUdpRpcSocket>,
    payload_session_id: u16,
    /// TCP connection keys that are in-flight (allocated but not yet committed to `subscriptions`).
    ///
    /// When the event loop spawns a `handle_subscribe_tcp` task it pre-allocates the
    /// `conn_key` and inserts it here so that subsequent Subscribe commands for the
    /// *same* service issued before the first task finishes cannot pick the same slot.
    /// The task removes the key from this set inside its `apply_state` closure (on
    /// success) or in the `Failed` branch (on error).
    pub(crate) pending_tcp_conn_keys: HashMap<ServiceKey, HashSet<u64>>,
}

impl RuntimeState {
    pub(crate) fn new(
        local_endpoint: SocketAddrV4,
        client_rpc_endpoint: SocketAddrV4,
        client_rpc_tx: mpsc::Sender<RpcSendMessage>,
        config: RuntimeConfig,
    ) -> Self {
        // Use port as part of client_id to help with uniqueness
        let client_id = (local_endpoint.port() % 0xFFFE) + 1;
        Self {
            local_endpoint,
            client_rpc_endpoint,
            client_rpc_tx,
            offered: HashMap::new(),
            registered_events: HashMap::new(),
            find_requests: HashMap::new(),
            discovered: Arc::new(DashMap::new()),
            subscriptions: HashMap::new(),
            server_subscribers: HashMap::new(),
            static_listeners: HashMap::new(),
            pending_calls: HashMap::new(),
            pending_subscriptions: HashMap::new(),
            multi_eventgroup_subscriptions: HashMap::new(),
            client_id,
            multicast_session_id: 1,
            unicast_session_id: 1,
            multicast_has_wrapped_once: false,
            unicast_has_wrapped_once: false,
            payload_session_id: 1,
            pending_initial_offers: Vec::new(),
            pending_offers_deadline: None,
            last_periodic_cycle: None,
            pending_unicast_sd: Vec::new(),
            pending_unicast_sd_deadline: None,
            config,
            peer_sessions: HashMap::new(),
            sd_monitors: Vec::new(),
            next_subscription_id: 1,
            // Same wrap rule as the auto-port scan in server.rs: MAX → 1, skip 0.
            next_server_rpc_port: local_endpoint.port().checked_add(1).unwrap_or(1),
            subscription_endpoint_usage: HashMap::new(),
            dedicated_subscription_sockets: HashMap::new(),
            server_udp_rpc_sockets: HashMap::new(),
            pending_tcp_conn_keys: HashMap::new(),
        }
    }

    /// Queue an SD message for time-based clustering before sending.
    ///
    /// This batches outward unicast SD traffic (subscribes, ACKs, NACKs, find-triggered offers)
    /// to prevent session ID collisions when multiple messages need to be sent close together.
    pub(crate) fn queue_unicast_sd(&mut self, message: SdMessage, target: SocketAddrV4) {
        self.pending_unicast_sd
            .push(Action::SendSd { message, target });

        // Set deadline if not already set (50ms from now)
        if self.pending_unicast_sd_deadline.is_none() {
            // Experimentally determined interval to ensure sequential packet delivery
            // and prevent reordering in our test environment.
            // good: 100ms
            // bad: 93ms
            let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_millis(100);
            self.pending_unicast_sd_deadline = Some(deadline);
            tracing::debug!("Set unicast SD flush deadline to {:?}", deadline);
        }
    }

    /// Flush pending unicast SD actions (time-based clustering)
    /// Clusters all pending SD actions by target and sends them together
    /// This handles: initial subscribes, offer-triggered subscribes, find-triggered offers, subscribe ACKs/NACKs
    pub(crate) fn flush_pending_unicast_sd(&mut self) -> Vec<Action> {
        self.pending_unicast_sd_deadline = None;

        tracing::debug!(
            "Flushing {} pending unicast SD actions (clustering by target)",
            self.pending_unicast_sd.len()
        );

        // Cluster actions by target using existing cluster_sd_actions logic
        let actions = std::mem::take(&mut self.pending_unicast_sd);
        cluster_sd_actions(actions)
    }

    pub(crate) async fn await_pending_unicast_sd_flush_deadline(&self) {
        if let Some(deadline) = self.pending_unicast_sd_deadline {
            tokio::time::sleep_until(deadline).await;
        } else {
            std::future::pending::<()>().await;
        }
    }

    /// Allocate a unique subscription ID for client-side subscriptions
    pub(crate) const fn next_subscription_id(&mut self) -> u64 {
        let id = self.next_subscription_id;
        // The wrapping is a problem in it's own
        self.next_subscription_id = self.next_subscription_id.wrapping_add(1);
        id
    }

    /// Allocate and reserve the smallest unused TCP `conn_key` for `service_key`.
    ///
    /// Takes into account both already-committed keys (in `self.subscriptions`) and
    /// in-flight keys (in `self.pending_tcp_conn_keys`) so that concurrent Subscribe
    /// commands can never pick the same slot.
    pub(crate) fn allocate_tcp_conn_key(&mut self, service_key: ServiceKey) -> u64 {
        let committed: HashSet<u64> = self
            .subscriptions
            .get(&service_key)
            .map_or_else(HashSet::new, |subs| {
                subs.iter().map(|s| s.tcp_conn_key).collect()
            });
        let pending = self.pending_tcp_conn_keys.entry(service_key).or_default();

        // Start from 1, not 0. The value 0 is used as a sentinel in tcp_rpc_rx
        // (server-path messages pass subscription_id = 0). Starting from 1 ensures
        // no subscription ever gets conn_key == 0, preventing accidental delivery of
        // server-path notifications to the first TCP subscription.
        let mut slot = 1u64;
        while committed.contains(&slot) || pending.contains(&slot) {
            slot += 1;
        }
        pending.insert(slot);
        slot
    }

    /// Release a previously-allocated `conn_key` from the pending set.
    ///
    /// Called both on success (inside the task's `apply_state` closure, where
    /// the key is now recorded in `self.subscriptions`) and on failure (where
    /// it should simply be discarded).
    pub(crate) fn release_pending_tcp_conn_key(&mut self, service_key: ServiceKey, conn_key: u64) {
        if let Some(pending) = self.pending_tcp_conn_keys.get_mut(&service_key) {
            pending.remove(&conn_key);
        }
    }

    /// Get next session ID for multicast SD messages
    pub(crate) const fn next_multicast_session_id(&mut self) -> u16 {
        let id = self.multicast_session_id;
        self.multicast_session_id = self.multicast_session_id.wrapping_add(1);
        if self.multicast_session_id == 0 {
            self.multicast_session_id = 1;
            self.multicast_has_wrapped_once = true;
        }
        id
    }

    /// Get next session ID for unicast SD messages
    pub(crate) const fn next_unicast_session_id(&mut self) -> u16 {
        let id = self.unicast_session_id;
        self.unicast_session_id = self.unicast_session_id.wrapping_add(1);
        if self.unicast_session_id == 0 {
            self.unicast_session_id = 1;
            self.unicast_has_wrapped_once = true;
        }
        id
    }

    pub(crate) const fn next_payload_session_id(&mut self) -> u16 {
        let id = self.payload_session_id;
        self.payload_session_id = self.payload_session_id.wrapping_add(1);
        if self.payload_session_id == 0 {
            self.payload_session_id = 1;
        }
        id
    }

    /// Get the SD flags byte with reboot flag based on current state
    pub(crate) const fn sd_flags(&self, unicast: bool) -> u8 {
        let mut flags = 0u8;
        if unicast {
            flags |= SdMessage::FLAG_UNICAST;
            if !self.unicast_has_wrapped_once {
                flags |= SdMessage::FLAG_REBOOT;
            }
        } else if !self.multicast_has_wrapped_once {
            flags |= SdMessage::FLAG_REBOOT;
        }
        flags
    }

    /// Allocate the session ID for an outgoing SD message from the counter matching its
    /// unicast flag (`feat_req_someipsd_41`) and set the message's Reboot flag to match it.
    ///
    /// The Reboot flag belongs to the session ID it travels with (`feat_req_someipsd_765`),
    /// so it is decided here, at send time, not when the message was built: queued messages
    /// built before a wrap but sent after it must not carry Reboot=1 with session 1, 2, ...
    pub(crate) const fn next_sd_session_id(&mut self, message: &mut SdMessage) -> u16 {
        let unicast = (message.flags & SdMessage::FLAG_UNICAST) != 0;
        // Read before allocating: the message that draws 0xFFFF still belongs to the first cycle.
        if self.sd_flags(unicast) & SdMessage::FLAG_REBOOT != 0 {
            message.flags |= SdMessage::FLAG_REBOOT;
        } else {
            message.flags &= !SdMessage::FLAG_REBOOT;
        }
        if unicast {
            self.next_unicast_session_id()
        } else {
            self.next_multicast_session_id()
        }
    }

    /// Find an existing subscription endpoint that can be reused for a new subscription.
    ///
    /// Returns Some(port) if there's an endpoint that doesn't already have a subscription
    /// from the same (`service_id`, `instance_id`). This enables endpoint sharing across
    /// different services while maintaining isolation within the same service.
    ///
    /// This includes the `client_rpc_endpoint` if this service isn't currently using it,
    /// allowing port reuse after unsubscribe/resubscribe cycles.
    ///
    /// Returns None if no suitable endpoint exists (need to create a new one).
    pub(crate) fn find_reusable_subscription_endpoint(
        &self,
        service_id: u16,
        instance_id: u16,
    ) -> Option<u16> {
        // First, check if the client_rpc_endpoint is available for this service
        // (i.e., this service has no subscriptions currently using it)
        let rpc_port = self.client_rpc_endpoint.port();
        let service_uses_rpc_port = self
            .subscription_endpoint_usage
            .get(&rpc_port)
            .is_some_and(|services| services.contains(&(service_id, instance_id)));

        if !service_uses_rpc_port {
            // The shared RPC endpoint is available for this service - prefer it
            return Some(rpc_port);
        }

        // Otherwise, look for other dedicated endpoints not used by this service
        for (&port, services) in &self.subscription_endpoint_usage {
            if port == rpc_port {
                continue; // Already checked above
            }
            // Can reuse if this service isn't already using this port
            if !services.contains(&(service_id, instance_id)) {
                return Some(port);
            }
        }
        None
    }

    /// Check whether a socket is already bound to the port indicated by `local_port`.
    ///
    /// Returns `Some(port)` when an existing subscription socket already listens on
    /// the requested port, enabling it to be shared rather than spuriously
    /// re-binding.  Returns `None` for [`PortSpec::Any`] and for fixed/range ports
    /// that have not been bound yet.
    pub(crate) fn find_existing_port_for_spec(&self, local_port: PortSpec) -> Option<u16> {
        match local_port {
            PortSpec::Fixed(p) if self.subscription_endpoint_usage.contains_key(&p) => Some(p),
            /*
            PortSpec::Range(start, end) => {
                (start..=end).find(|p| self.subscription_endpoint_usage.contains_key(p))
            } */
            _ => None,
        }
    }

    /// Register that a (`service_id`, `instance_id`) is using a subscription endpoint (port).
    pub(crate) fn register_subscription_endpoint(
        &mut self,
        port: u16,
        service_id: u16,
        instance_id: u16,
    ) {
        self.subscription_endpoint_usage
            .entry(port)
            .or_default()
            .insert((service_id, instance_id));
    }

    /// Unregister a (`service_id`, `instance_id`) from a subscription endpoint.
    /// Called when a subscription is dropped.
    pub(crate) fn unregister_subscription_endpoint(
        &mut self,
        port: u16,
        service_id: u16,
        instance_id: u16,
    ) {
        if let Some(services) = self.subscription_endpoint_usage.get_mut(&port) {
            services.remove(&(service_id, instance_id));
            // Clean up empty entries to avoid memory leak
            if services.is_empty() {
                self.subscription_endpoint_usage.remove(&port);
            }
        }
    }

    /// Drop the dedicated UDP subscription socket routes of subscriptions that
    /// are no longer in [`Self::subscriptions`].
    ///
    /// Call after removing client subscriptions (service stopped offering,
    /// expired, peer rebooted, NACK): a route holds a clone of the
    /// subscription's channel, so the `Subscription` only ends (`next()`
    /// returns `None`) once its route is gone too. A socket left without
    /// routes closes.
    ///
    /// Unregistering a port does not touch its socket's routes: port usage does
    /// not tell major versions apart, so a live route may remain on an
    /// unregistered port.
    pub(crate) fn prune_udp_subscription_routes(&self) {
        let subscriptions = &self.subscriptions;
        for socket in self.dedicated_subscription_sockets.values() {
            socket.routes.retain(|key, events_tx| {
                subscriptions.get(key).is_some_and(|subs| {
                    subs.iter().any(|sub| sub.events_tx.same_channel(events_tx))
                })
            });
        }
    }

    /// Record client subscription state and track pending subscriptions.
    ///
    /// This is the shared core of every subscribe path (UDP inline, TCP concurrent):
    /// 1. Push [`ClientSubscription`] entries for each eventgroup
    /// 2. Multi-eventgroup all-or-nothing completion (response sent only once
    ///    every eventgroup is ACKed; any NACK fails the whole subscription)
    /// 3. Track [`PendingSubscription`] per eventgroup, collecting first-waiter IDs
    ///
    /// Returns eventgroup IDs that need a Subscribe SD message (first-waiter only —
    /// if another subscription for the same eventgroup is already pending, no
    /// duplicate SD message is needed).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_subscription_state(
        &mut self,
        key: ServiceKey,
        subscription_id: u64,
        eventgroup_ids: &[u16],
        events_tx: &mpsc::Sender<crate::Event>,
        response: oneshot::Sender<crate::error::Result<u64>>,
        endpoint: SocketAddrV4,
        has_dedicated_socket: bool,
        tcp_conn_key: u64,
        transport: Transport,
    ) -> Vec<u16> {
        // 1. Push ClientSubscription entries
        let subs = self.subscriptions.entry(key).or_default();
        for &eventgroup_id in eventgroup_ids {
            subs.push(ClientSubscription {
                subscription_id,
                eventgroup_id,
                events_tx: events_tx.clone(),
                local_endpoint: endpoint,
                has_dedicated_socket,
                tcp_conn_key,
                transport,
            });
        }

        // 2. Multi-eventgroup all-or-nothing tracking
        let is_multi_eventgroup = eventgroup_ids.len() > 1;
        let mut response_opt = Some(response);

        if is_multi_eventgroup {
            let multi_key = MultiEventgroupSubscriptionKey {
                service_id: key.service_id,
                instance_id: key.instance_id,
                major_version: key.major_version,
                subscription_id,
            };
            self.multi_eventgroup_subscriptions.insert(
                multi_key,
                MultiEventgroupSubscription {
                    eventgroup_ids: eventgroup_ids.to_vec(),
                    acked_eventgroups: HashSet::new(),
                    response: response_opt.take(),
                },
            );
        }

        // 3. Track pending subscriptions, collect first-waiter eventgroup IDs
        let mut eventgroups_to_subscribe = Vec::new();
        for &eventgroup_id in eventgroup_ids {
            let pending_key = PendingSubscriptionKey {
                service_id: key.service_id,
                instance_id: key.instance_id,
                major_version: key.major_version,
                eventgroup_id,
            };
            let pending_list = self.pending_subscriptions.entry(pending_key).or_default();
            let is_first_waiter = pending_list.is_empty();
            pending_list.push(PendingSubscription {
                subscription_id,
                response: if is_multi_eventgroup {
                    None
                } else {
                    response_opt.take()
                },
            });
            if is_first_waiter {
                eventgroups_to_subscribe.push(eventgroup_id);
            }
        }

        eventgroups_to_subscribe
    }
}

// ============================================================================
// UNIT TESTS
// ============================================================================

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::wire::SdEntry;
    use tokio::sync::mpsc;

    fn test_config() -> RuntimeConfig {
        RuntimeConfig {
            sd_multicast: crate::config::MulticastAddress::try_from(std::net::Ipv4Addr::new(
                239, 255, 0, 1,
            ))
            .expect("valid multicast"),
            sd_unicast: crate::config::UnicastAddress::try_from(std::net::Ipv4Addr::LOCALHOST)
                .expect("valid unicast"),
            sd_port: crate::config::DEFAULT_SD_PORT,
            single_socket: false,
            offer_ttl: crate::config::DEFAULT_OFFER_TTL,
            find_ttl: crate::config::DEFAULT_FIND_TTL,
            subscribe_ttl: crate::config::DEFAULT_SUBSCRIBE_TTL,
            cyclic_offer_delay: crate::config::DEFAULT_CYCLIC_OFFER_DELAY,
            transport_policy: crate::config::TransportPolicy::default(),
            magic_cookies: false,
            tcp_keepalive_client: None,
            tcp_keepalive_server: None,
        }
    }

    /// feat_req_someip_677: Session ID wraps from 0xFFFF to 0x0001
    /// feat_req_someip_649: Session ID starts at 0x0001
    ///
    /// Session ID 0x0000 is reserved for "session handling disabled" and must never be used.
    #[test_log::test]
    fn session_id_wraps_to_0001_not_0000() {
        let addr = "127.0.0.1:30490".parse().unwrap();
        let client_rpc_addr = "127.0.0.1:49152".parse().unwrap();
        let (client_rpc_tx, _) = mpsc::channel(1);
        let mut state = RuntimeState::new(addr, client_rpc_addr, client_rpc_tx, test_config());

        // First session should be 1
        assert_eq!(
            state.next_multicast_session_id(),
            1,
            "Session ID should start at 1"
        );

        // Iterate through all possible session IDs
        for expected in 2..=0xFFFFu16 {
            let id = state.next_multicast_session_id();
            assert_eq!(id, expected, "Session ID should be {}", expected);
            assert_ne!(id, 0, "Session ID should never be 0");
        }

        // After 0xFFFF, should wrap to 1 (not 0)
        let wrapped = state.next_multicast_session_id();
        assert_eq!(wrapped, 1, "Session ID should wrap to 1 after 0xFFFF");

        // Continue a few more to verify
        assert_eq!(state.next_multicast_session_id(), 2);
        assert_eq!(state.next_multicast_session_id(), 3);
    }

    /// feat_req_someipsd_41: Reboot flag is cleared after first wraparound
    #[test_log::test]
    fn reboot_flag_clears_after_wraparound() {
        let addr = "127.0.0.1:30490".parse().unwrap();
        let client_rpc_addr = "127.0.0.1:49152".parse().unwrap();
        let (client_rpc_tx, _) = mpsc::channel(1);
        let mut state = RuntimeState::new(addr, client_rpc_addr, client_rpc_tx, test_config());

        // Initially reboot flag should be set
        assert!(
            !state.multicast_has_wrapped_once,
            "multicast_has_wrapped_once should be false initially"
        );

        // Iterate through all session IDs until wraparound
        for _ in 1..=0xFFFFu16 {
            state.next_multicast_session_id();
        }

        // After wraparound, reboot flag should be cleared
        assert!(
            state.multicast_has_wrapped_once,
            "multicast_has_wrapped_once should be true after wraparound"
        );

        // Second wraparound should not change anything
        for _ in 1..=0xFFFFu16 {
            state.next_multicast_session_id();
        }
        assert!(
            state.multicast_has_wrapped_once,
            "multicast_has_wrapped_once should be true after second wraparound"
        );
    }

    /// feat_req_someipsd_765 / feat_req_someipsd_764: the Reboot flag must match the session
    /// ID the message is actually sent with.
    ///
    /// Unicast SD messages are built (flags included) when queued, but their session ID is
    /// allocated only when the clustered flush is sent. Two SubscribeAcks to different clients
    /// queued while the counter is at 0xFFFF are sent with sessions 0xFFFF and 1; the second
    /// one must not carry Reboot=1, or that client concludes we rebooted.
    #[test_log::test]
    fn queued_unicast_sd_reboot_flag_matches_session_assigned_at_send() {
        let addr = "127.0.0.1:30490".parse().unwrap();
        let client_rpc_addr = "127.0.0.1:49152".parse().unwrap();
        let (client_rpc_tx, _) = mpsc::channel(1);
        let mut state = RuntimeState::new(addr, client_rpc_addr, client_rpc_tx, test_config());
        state.unicast_session_id = 0xFFFF;

        let client_a: SocketAddrV4 = "127.0.0.2:30490".parse().unwrap();
        let client_b: SocketAddrV4 = "127.0.0.3:30490".parse().unwrap();
        // Each client's view of our unicast channel before the flush (shared counter,
        // so each saw only some of the pre-wrap session IDs, all with Reboot=1).
        let mut peer_views = HashMap::from([
            (client_a, channel_with_baseline(0xFFFD, true)),
            (client_b, channel_with_baseline(0xFFFE, true)),
        ]);

        for target in [client_a, client_b] {
            let mut ack = SdMessage::new(state.sd_flags(true));
            ack.add_entry(SdEntry::subscribe_eventgroup_ack(0x1234, 1, 1, 1, 3, 0));
            state.queue_unicast_sd(ack, target);
        }

        let actions = state.flush_pending_unicast_sd();
        assert_eq!(actions.len(), 2, "one SendSd per client");
        for action in actions {
            assert!(
                matches!(action, Action::SendSd { .. }),
                "only SendSd expected"
            );
            let Action::SendSd {
                mut message,
                target,
            } = action
            else {
                continue;
            };
            let session_id = state.next_sd_session_id(&mut message);
            let reboot_flag = (message.flags & SdMessage::FLAG_REBOOT) != 0;
            assert_eq!(
                reboot_flag,
                session_id == 0xFFFF,
                "session {session_id:#06X} sent with Reboot={reboot_flag}"
            );
            assert_eq!(
                message.flags & !SdMessage::FLAG_REBOOT,
                SdMessage::FLAG_UNICAST,
                "only the Reboot bit may change at send time"
            );
            let peer_view = peer_views.get_mut(&target).unwrap();
            assert!(
                !peer_view.check_and_update(session_id, reboot_flag),
                "{target} falsely detects a reboot at session {session_id:#06X}"
            );
        }
    }

    /// Session ID never returns 0
    #[test_log::test]
    fn session_id_never_zero() {
        let addr = "127.0.0.1:30490".parse().unwrap();
        let client_rpc_addr = "127.0.0.1:49152".parse().unwrap();
        let (client_rpc_tx, _) = mpsc::channel(1);
        let mut state = RuntimeState::new(addr, client_rpc_addr, client_rpc_tx, test_config());

        // Iterate through 2 full cycles + some extra
        for _ in 0..(0xFFFF * 2 + 1000) {
            let id = state.next_unicast_session_id();
            assert_ne!(id, 0, "Session ID must never be 0");
        }
    }

    /// The auto-port counter starts one above the SD port and must follow the
    /// same wrap rule as the auto-port scan in `server.rs`: u16::MAX → 1,
    /// never 0 (and never overflow).
    #[test_log::test]
    fn next_server_rpc_port_wraps_to_1_when_sd_port_is_max() {
        let addr = SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, u16::MAX);
        let client_rpc_addr = "127.0.0.1:49152".parse().unwrap();
        let (client_rpc_tx, _) = mpsc::channel(1);
        let state = RuntimeState::new(addr, client_rpc_addr, client_rpc_tx, test_config());

        assert_eq!(state.next_server_rpc_port, 1);
    }

    const SUB_KEY: ServiceKey = ServiceKey {
        service_id: 0x1234,
        instance_id: 0x0001,
        major_version: 1,
    };

    fn test_state() -> RuntimeState {
        let addr = "127.0.0.1:30490".parse().unwrap();
        let client_rpc_addr = "127.0.0.1:49152".parse().unwrap();
        let (client_rpc_tx, _) = mpsc::channel(1);
        RuntimeState::new(addr, client_rpc_addr, client_rpc_tx, test_config())
    }

    fn ack(eventgroup_id: u16) -> crate::wire::SdEntry {
        crate::wire::SdEntry::subscribe_eventgroup_ack(
            SUB_KEY.service_id,
            SUB_KEY.instance_id,
            SUB_KEY.major_version,
            eventgroup_id,
            3,
            0,
        )
    }

    fn record(state: &mut RuntimeState, eventgroup_ids: &[u16]) -> oneshot::Receiver<Result<u64>> {
        let (events_tx, _events_rx) = mpsc::channel(1);
        let (response_tx, response_rx) = oneshot::channel();
        state.record_subscription_state(
            SUB_KEY,
            7,
            eventgroup_ids,
            &events_tx,
            response_tx,
            "127.0.0.1:40000".parse().unwrap(),
            false,
            0,
            Transport::Udp,
        );
        response_rx
    }

    /// A single-eventgroup subscription is tracked as a plain pending
    /// subscription: the response rides on the `PendingSubscription` and no
    /// all-or-nothing entry is created.
    #[test_log::test]
    fn single_eventgroup_subscription_is_not_multi_tracked() {
        let mut state = test_state();
        let mut response_rx = record(&mut state, &[0x0010]);

        assert!(
            state.multi_eventgroup_subscriptions.is_empty(),
            "single-eventgroup subscription must not create multi-eventgroup tracking"
        );

        crate::runtime::sd::handle_subscribe_ack(&ack(0x0010), &mut state);
        assert_eq!(response_rx.try_recv().unwrap().unwrap(), 7);
    }

    /// Port of the UDP subscription recorded by [`record`].
    const SUB_PORT: u16 = 40000;

    fn unsubscribe(state: &mut RuntimeState, eventgroup_id: u16) {
        crate::runtime::client::handle_unsubscribe(
            ServiceId::new(SUB_KEY.service_id).unwrap(),
            InstanceId::new(SUB_KEY.instance_id).unwrap(),
            SUB_KEY.major_version,
            eventgroup_id,
            7,
            state,
        );
    }

    /// Dropping the last UDP subscription on a port must release the port from
    /// the endpoint registry; otherwise a later fixed-port UDP subscription
    /// would "reuse" a socket that no longer exists.
    #[test_log::test]
    fn unsubscribing_last_udp_user_releases_endpoint() {
        let mut state = test_state();
        let _response_rx = record(&mut state, &[0x0010]);
        state.register_subscription_endpoint(SUB_PORT, SUB_KEY.service_id, SUB_KEY.instance_id);

        unsubscribe(&mut state, 0x0010);

        assert_eq!(
            state.find_existing_port_for_spec(PortSpec::Fixed(SUB_PORT)),
            None,
            "port must be released once no subscription of the service uses it"
        );
    }

    /// Dropping one eventgroup of a multi-eventgroup UDP subscription must keep
    /// the port registered while the remaining eventgroup still listens on it.
    #[test_log::test]
    fn unsubscribing_one_eventgroup_keeps_shared_endpoint() {
        let mut state = test_state();
        let _response_rx = record(&mut state, &[0x0010, 0x0020]);
        state.register_subscription_endpoint(SUB_PORT, SUB_KEY.service_id, SUB_KEY.instance_id);

        unsubscribe(&mut state, 0x0010);

        assert!(
            state
                .subscription_endpoint_usage
                .get(&SUB_PORT)
                .is_some_and(|users| users.contains(&(SUB_KEY.service_id, SUB_KEY.instance_id))),
            "port must stay registered while eventgroup 0x0020 still uses it"
        );
    }

    // ------------------------------------------------------------------------
    // Reboot detection state machine (feat_req_someipsd_764 / _871 / _872)
    // ------------------------------------------------------------------------

    /// Builds a channel whose baseline is `(session_id, reboot_flag)`.
    fn channel_with_baseline(session_id: u16, reboot_flag: bool) -> PeerChannelSession {
        let mut channel = PeerChannelSession::default();
        assert!(
            !channel.check_and_update(session_id, reboot_flag),
            "first contact must only establish a baseline"
        );
        channel
    }

    /// First contact never reports a reboot, regardless of the flag, and is
    /// recorded as the baseline for subsequent comparisons.
    #[test_log::test]
    fn first_contact_establishes_baseline_without_reboot() {
        for reboot_flag in [false, true] {
            let mut channel = PeerChannelSession::default();
            assert!(!channel.check_and_update(0x0042, reboot_flag));
            assert_eq!(channel.last_session_id, Some(0x0042));
            assert_eq!(channel.last_reboot_flag, reboot_flag);
        }
    }

    /// Case 1: baseline with flag=0, then flag=1 → reboot, even when the
    /// session ID increases.
    #[test_log::test]
    fn reboot_flag_transition_false_to_true_detects_reboot() {
        let mut channel = channel_with_baseline(0x0100, false);
        assert!(!channel.check_and_update(0x0101, false));
        assert!(channel.check_and_update(0x0102, true));
    }

    /// Case 2 equality edge: flag stays 1 and the session ID repeats. The spec
    /// says `old.session_id >= new.session_id` → reboot, so equality counts.
    #[test_log::test]
    fn equal_session_id_with_reboot_flag_set_detects_reboot() {
        let mut channel = channel_with_baseline(0x0010, true);
        assert!(channel.check_and_update(0x0010, true));
    }

    /// Case 2: flag stays 1 and the session ID regresses → reboot.
    #[test_log::test]
    fn session_regression_with_reboot_flag_set_detects_reboot() {
        let mut channel = channel_with_baseline(0x0010, true);
        assert!(channel.check_and_update(0x000F, true));
    }

    /// Flag stays 1 and the session ID increments → normal operation.
    #[test_log::test]
    fn increasing_session_id_with_reboot_flag_set_is_not_reboot() {
        let mut channel = channel_with_baseline(0x0010, true);
        assert!(!channel.check_and_update(0x0011, true));
        assert!(!channel.check_and_update(0x0012, true));
    }

    /// First wraparound: the sender clears the reboot flag as it wraps
    /// 0xFFFF → 0x0001. Flag 1 → 0 is not a reboot.
    #[test_log::test]
    fn first_wraparound_clearing_reboot_flag_is_not_reboot() {
        let mut channel = channel_with_baseline(0xFFFF, true);
        assert!(!channel.check_and_update(0x0001, false));
    }

    /// Later wraparounds: flag stays 0 across 0xFFFF → 0x0001. A session
    /// regression without the reboot flag is not a reboot.
    #[test_log::test]
    fn wraparound_with_reboot_flag_clear_is_not_reboot() {
        let mut channel = channel_with_baseline(0xFFFF, false);
        assert!(!channel.check_and_update(0x0001, false));
        assert!(!channel.check_and_update(0x0002, false));
    }

    /// A reboot detected on either channel resets session tracking on BOTH
    /// channels, so the next message on each channel is a fresh baseline.
    #[test_log::test]
    fn reboot_on_one_channel_resets_both_channels() {
        for (detecting, other) in [
            (SdChannel::Multicast, SdChannel::Unicast),
            (SdChannel::Unicast, SdChannel::Multicast),
        ] {
            let mut peer = PeerSessionState::default();
            assert!(!peer.check_reboot_and_reset(SdChannel::Multicast, 0x0500, true));
            assert!(!peer.check_reboot_and_reset(SdChannel::Unicast, 0x0700, true));

            assert!(
                peer.check_reboot_and_reset(detecting, 0x0001, true),
                "regression on {detecting:?} must be detected"
            );
            assert_eq!(peer.multicast.last_session_id, None);
            assert_eq!(peer.unicast.last_session_id, None);
            assert!(!peer.multicast.last_reboot_flag);
            assert!(!peer.unicast.last_reboot_flag);

            // Without the reset this would regress 0x0700/0x0500 → 0x0002 with
            // the flag set and be reported as a second reboot.
            assert!(
                !peer.check_reboot_and_reset(other, 0x0002, true),
                "{other:?} must start from a fresh baseline after the reset"
            );
        }
    }

    /// Reboot detection on one channel does not consult the other channel's
    /// counters: independent sequences with no regression stay quiet.
    #[test_log::test]
    fn channels_track_session_ids_independently() {
        let mut peer = PeerSessionState::default();
        assert!(!peer.check_reboot_and_reset(SdChannel::Multicast, 0x0100, true));
        assert!(!peer.check_reboot_and_reset(SdChannel::Unicast, 0x0005, true));
        assert!(!peer.check_reboot_and_reset(SdChannel::Multicast, 0x0101, true));
        assert!(!peer.check_reboot_and_reset(SdChannel::Unicast, 0x0006, true));
        assert_eq!(peer.multicast.last_session_id, Some(0x0101));
        assert_eq!(peer.unicast.last_session_id, Some(0x0006));
    }

    fn discover_udp_service(state: &RuntimeState, server: SocketAddrV4) {
        state.discovered.insert(
            SUB_KEY,
            DiscoveredService {
                offered_endpoints: OfferedEndpoints::UdpOnly(server),
                sd_endpoint: server,
                minor_version: 0,
                ttl_expires: Instant::now() + std::time::Duration::from_secs(60),
            },
        );
    }

    fn notification_header(event_id: u16) -> crate::wire::Header {
        crate::wire::Header {
            service_id: SUB_KEY.service_id,
            method_id: event_id,
            length: 8,
            client_id: 0,
            session_id: 1,
            protocol_version: crate::wire::PROTOCOL_VERSION,
            interface_version: SUB_KEY.major_version,
            message_type: crate::wire::MessageType::Notification,
            return_code: crate::ReturnCode::Ok,
        }
    }

    fn drain(rx: &mut mpsc::Receiver<crate::Event>) -> usize {
        let mut count = 0;
        while rx.try_recv().is_ok() {
            count += 1;
        }
        count
    }

    /// A multi-eventgroup subscription on the shared client RPC endpoint
    /// (no dedicated socket, UDP events arrive with `subscription_id = 0`)
    /// is stored as one `ClientSubscription` per eventgroup. One notification
    /// on the wire must still reach the application exactly once.
    #[test_log::test]
    fn multi_eventgroup_udp_shared_endpoint_delivers_event_once() {
        let mut state = test_state();
        let server: SocketAddrV4 = "127.0.0.1:30509".parse().unwrap();
        discover_udp_service(&state, server);

        let (events_tx, mut events_rx) = mpsc::channel(16);
        let (response_tx, _response_rx) = oneshot::channel();
        state.record_subscription_state(
            SUB_KEY,
            7,
            &[0x0001, 0x0002],
            &events_tx,
            response_tx,
            state.client_rpc_endpoint,
            false,
            0,
            Transport::Udp,
        );

        crate::runtime::client::handle_incoming_notification(
            &notification_header(0x8001),
            bytes::Bytes::from_static(b"payload"),
            server,
            &state,
            0,
            Transport::Udp,
        );

        assert_eq!(
            drain(&mut events_rx),
            1,
            "event must be delivered exactly once"
        );
    }

    /// TCP multi-eventgroup subscriptions share one `tcp_conn_key`; one
    /// notification on that connection must be delivered exactly once.
    #[test_log::test]
    fn multi_eventgroup_tcp_connection_delivers_event_once() {
        let mut state = test_state();
        let server: SocketAddrV4 = "127.0.0.1:30509".parse().unwrap();
        state.discovered.insert(
            SUB_KEY,
            DiscoveredService {
                offered_endpoints: OfferedEndpoints::TcpOnly(server),
                sd_endpoint: server,
                minor_version: 0,
                ttl_expires: Instant::now() + std::time::Duration::from_secs(60),
            },
        );

        let conn_key = 3;
        let (events_tx, mut events_rx) = mpsc::channel(16);
        let (response_tx, _response_rx) = oneshot::channel();
        state.record_subscription_state(
            SUB_KEY,
            7,
            &[0x0001, 0x0002, 0x0003],
            &events_tx,
            response_tx,
            "127.0.0.1:40000".parse().unwrap(),
            false,
            conn_key,
            Transport::Tcp,
        );

        crate::runtime::client::handle_incoming_notification(
            &notification_header(0x8001),
            bytes::Bytes::from_static(b"payload"),
            server,
            &state,
            conn_key,
            Transport::Tcp,
        );

        assert_eq!(
            drain(&mut events_rx),
            1,
            "event must be delivered exactly once"
        );
    }

    /// Deduplication is per subscription, not per endpoint: two distinct
    /// subscriptions sharing the client RPC endpoint each get their own copy.
    #[test_log::test]
    fn distinct_subscriptions_on_shared_endpoint_each_receive_event() {
        let mut state = test_state();
        let server: SocketAddrV4 = "127.0.0.1:30509".parse().unwrap();
        discover_udp_service(&state, server);

        let (tx_a, mut rx_a) = mpsc::channel(16);
        let (tx_b, mut rx_b) = mpsc::channel(16);
        for (subscription_id, tx) in [(7, &tx_a), (8, &tx_b)] {
            let (response_tx, _response_rx) = oneshot::channel();
            state.record_subscription_state(
                SUB_KEY,
                subscription_id,
                &[0x0001, 0x0002],
                tx,
                response_tx,
                state.client_rpc_endpoint,
                false,
                0,
                Transport::Udp,
            );
        }

        crate::runtime::client::handle_incoming_notification(
            &notification_header(0x8001),
            bytes::Bytes::from_static(b"payload"),
            server,
            &state,
            0,
            Transport::Udp,
        );

        assert_eq!(drain(&mut rx_a), 1, "subscription A receives exactly once");
        assert_eq!(drain(&mut rx_b), 1, "subscription B receives exactly once");
    }

    /// TCP and UDP subscriptions of the same service may both carry connection
    /// key 0 (UDP: shared client endpoint; TCP: reused RPC connection). A
    /// notification must only reach subscriptions of the transport it arrived on.
    #[test_log::test]
    fn notification_routing_with_shared_conn_key_respects_transport() {
        let udp: SocketAddrV4 = "10.0.0.1:30509".parse().unwrap();
        let tcp: SocketAddrV4 = "10.0.0.1:30510".parse().unwrap();
        let mut state = test_state();
        state.discovered.insert(
            SUB_KEY,
            DiscoveredService {
                offered_endpoints: crate::OfferedEndpoints::Both { udp, tcp },
                sd_endpoint: "10.0.0.1:30490".parse().unwrap(),
                minor_version: 0,
                ttl_expires: Instant::now() + std::time::Duration::from_secs(60),
            },
        );

        let (udp_tx, mut udp_rx) = mpsc::channel(4);
        let (tcp_tx, mut tcp_rx) = mpsc::channel(4);
        let local: SocketAddrV4 = "127.0.0.1:40000".parse().unwrap();
        let (response_tx, _) = oneshot::channel();
        state.record_subscription_state(
            SUB_KEY,
            1,
            &[0x0001],
            &udp_tx,
            response_tx,
            local,
            false,
            0,
            Transport::Udp,
        );
        let (response_tx, _) = oneshot::channel();
        state.record_subscription_state(
            SUB_KEY,
            2,
            &[0x0002],
            &tcp_tx,
            response_tx,
            local,
            false,
            0,
            Transport::Tcp,
        );

        let header = crate::wire::Header {
            service_id: SUB_KEY.service_id,
            method_id: 0x8001,
            length: 8,
            client_id: 0,
            session_id: 1,
            protocol_version: 1,
            interface_version: 1,
            message_type: crate::wire::MessageType::Notification,
            return_code: crate::ReturnCode::Ok,
        };
        let notify = |state: &RuntimeState, from, transport| {
            crate::runtime::client::handle_incoming_notification(
                &header,
                bytes::Bytes::new(),
                from,
                state,
                0,
                transport,
            );
        };

        notify(&state, tcp, Transport::Tcp);
        assert!(
            tcp_rx.try_recv().is_ok(),
            "TCP subscriber must receive TCP event"
        );
        assert!(
            udp_rx.try_recv().is_err(),
            "UDP subscriber must not receive TCP event"
        );

        notify(&state, udp, Transport::Udp);
        assert!(
            udp_rx.try_recv().is_ok(),
            "UDP subscriber must receive UDP event"
        );
        assert!(
            tcp_rx.try_recv().is_err(),
            "TCP subscriber must not receive UDP event"
        );
    }

    fn udp_offer(endpoint: SocketAddrV4) -> DiscoveredService {
        DiscoveredService {
            offered_endpoints: OfferedEndpoints::UdpOnly(endpoint),
            sd_endpoint: endpoint,
            minor_version: 0,
            ttl_expires: Instant::now(),
        }
    }

    /// Two instances of one service sharing a dedicated UDP subscription socket
    /// are told apart by the server endpoint each notification comes from; two
    /// major versions offered from one endpoint by the interface version.
    /// (None discovered: the endpoints the subscriptions were sent to decide.)
    #[test_log::test]
    fn udp_subscription_routes_tell_instances_apart_by_sender() {
        let instance_1 = ServiceKey {
            service_id: 0x1234,
            instance_id: 1,
            major_version: 1,
        };
        let instance_2 = ServiceKey {
            instance_id: 2,
            ..instance_1
        };
        let instance_2_v2 = ServiceKey {
            major_version: 2,
            ..instance_2
        };
        let server_1: SocketAddrV4 = "10.0.0.1:30501".parse().unwrap();
        let server_2: SocketAddrV4 = "10.0.0.2:30501".parse().unwrap();
        let discovered = DashMap::new();

        let (tx_1, _rx_1) = mpsc::channel(1);
        let (tx_2, _rx_2) = mpsc::channel(1);
        let (tx_2_v2, _rx_2_v2) = mpsc::channel(1);
        let routes = UdpSubscriptionRoutes::new(instance_1, server_1, tx_1.clone());
        assert!(routes.add(instance_2, server_2, tx_2.clone()));
        assert!(routes.add(instance_2_v2, server_2, tx_2_v2.clone()));

        for (from, interface_version, expected) in [
            (server_1, 1, &tx_1),
            (server_2, 1, &tx_2),
            (server_2, 2, &tx_2_v2),
        ] {
            assert!(
                matches!(
                    routes.route(0x1234, interface_version, from, &discovered),
                    UdpRoute::Deliver(_, tx) if tx.same_channel(expected)
                ),
                "a v{interface_version} notification from {from} must reach the subscription \
                 of that instance and major version"
            );
        }
        assert!(
            matches!(
                routes.route(0x1234, 1, "10.0.0.3:30501".parse().unwrap(), &discovered),
                UdpRoute::Unrouted
            ),
            "a notification from no subscribed server must not be guessed"
        );
        assert!(
            matches!(
                routes.route(0x5678, 1, server_1, &discovered),
                UdpRoute::Unrouted
            ),
            "a notification of another service must not be delivered"
        );
    }

    /// An instance that left a shared dedicated UDP subscription socket may still
    /// send there (its StopSubscribe is pending or lost, or only its offer expired
    /// on the client). The remaining instance of the same service must not
    /// receive those notifications.
    #[test_log::test]
    fn udp_subscription_routes_ignore_departed_instance() {
        let departed = ServiceKey {
            service_id: 0x1234,
            instance_id: 1,
            major_version: 1,
        };
        let remaining = ServiceKey {
            instance_id: 2,
            ..departed
        };
        let departed_server: SocketAddrV4 = "10.0.0.1:30501".parse().unwrap();
        let remaining_server: SocketAddrV4 = "10.0.0.2:30501".parse().unwrap();

        // Departed instance still discovered (dropped subscription) or expired.
        for departed_still_discovered in [true, false] {
            let discovered = DashMap::new();
            discovered.insert(remaining, udp_offer(remaining_server));
            if departed_still_discovered {
                discovered.insert(departed, udp_offer(departed_server));
            }

            let (departed_tx, departed_rx) = mpsc::channel(1);
            let (remaining_tx, _remaining_rx) = mpsc::channel(1);
            let routes = UdpSubscriptionRoutes::new(departed, departed_server, departed_tx);
            assert!(routes.add(remaining, remaining_server, remaining_tx.clone()));
            drop(departed_rx);

            assert!(
                matches!(
                    routes.route(0x1234, 1, departed_server, &discovered),
                    UdpRoute::Unrouted
                ),
                "departed instance's notification must not reach the remaining instance \
                 (departed still discovered: {departed_still_discovered})"
            );
            assert!(matches!(
                routes.route(0x1234, 1, remaining_server, &discovered),
                UdpRoute::Deliver(_, tx) if tx.same_channel(&remaining_tx)
            ));
        }
    }

    /// A discovered offer that moved to a new endpoint (offer refresh) decides the
    /// sender over the endpoint the subscription was originally sent to.
    #[test_log::test]
    fn udp_subscription_routes_follow_discovered_offer_endpoint() {
        let key = ServiceKey {
            service_id: 0x1234,
            instance_id: 1,
            major_version: 1,
        };
        let old_endpoint: SocketAddrV4 = "10.0.0.1:30501".parse().unwrap();
        let new_endpoint: SocketAddrV4 = "10.0.0.1:30502".parse().unwrap();
        let discovered = DashMap::new();
        discovered.insert(key, udp_offer(new_endpoint));

        let (tx, _rx) = mpsc::channel(1);
        let routes = UdpSubscriptionRoutes::new(key, old_endpoint, tx.clone());

        assert!(matches!(
            routes.route(0x1234, 1, new_endpoint, &discovered),
            UdpRoute::Deliver(_, delivered) if delivered.same_channel(&tx)
        ));
        assert!(matches!(
            routes.route(0x1234, 1, old_endpoint, &discovered),
            UdpRoute::Unrouted
        ));
    }

    /// A subscription sharing a dedicated UDP subscription socket keeps receiving
    /// after the socket owner is dropped; the socket closes once every subscription
    /// is dropped, and then takes no more subscriptions.
    #[test_log::test]
    fn udp_subscription_routes_close_when_every_subscription_dropped() {
        let owner = ServiceKey {
            service_id: 0x1111,
            instance_id: 1,
            major_version: 1,
        };
        let sharer = ServiceKey {
            service_id: 0x2222,
            ..owner
        };
        // One server offers both services from one endpoint.
        let server: SocketAddrV4 = "10.0.0.1:30501".parse().unwrap();
        let discovered = DashMap::new();

        let (owner_tx, owner_rx) = mpsc::channel(1);
        let (sharer_tx, sharer_rx) = mpsc::channel(1);
        let routes = UdpSubscriptionRoutes::new(owner, server, owner_tx);
        assert!(routes.add(sharer, server, sharer_tx.clone()));

        drop(owner_rx);
        assert!(
            matches!(
                routes.route(sharer.service_id, 1, server, &discovered),
                UdpRoute::Deliver(_, tx) if tx.same_channel(&sharer_tx)
            ),
            "the sharing subscription must outlive the socket owner"
        );
        assert!(matches!(
            routes.route(owner.service_id, 1, server, &discovered),
            UdpRoute::Unrouted
        ));

        drop(sharer_rx);
        assert!(matches!(
            routes.route(sharer.service_id, 1, server, &discovered),
            UdpRoute::Closed
        ));
        let (late_tx, _late_rx) = mpsc::channel(1);
        assert!(
            !routes.add(owner, server, late_tx),
            "a closed socket must not take new subscriptions"
        );
    }
}
