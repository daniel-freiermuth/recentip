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

use super::client::DroppedEventTracker;
use super::sd::Action;
use crate::config::{MethodConfig, RuntimeConfig, Transport};
use crate::error::Result;
use crate::runtime::event_loop::cluster_sd_actions;
use crate::tcp::{FIRST_SUBSCRIPTION_CONN_KEY, TcpSendMessage};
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

    /// Check if `other` (a concrete, offered key) satisfies `self` (a find pattern).
    /// Wildcards apply on the `self` side only:
    /// - `instance_id` 0xFFFF matches any instance
    /// - `major_version` 0xFF matches any version
    ///
    /// 0xFFFF / 0xFF in `other` are compared literally: they are reserved values
    /// (`feat_req_someip_579`) that never name an offered service instance.
    pub(crate) const fn matches(self, other: Self) -> bool {
        self.service_id == other.service_id
            && (self.instance_id == 0xFFFF || self.instance_id == other.instance_id)
            && (self.major_version == 0xFF || self.major_version == other.major_version)
    }
}

impl From<ServiceKey> for crate::wire::ServiceInstanceIds {
    fn from(key: ServiceKey) -> Self {
        Self {
            service_id: key.service_id,
            instance_id: key.instance_id,
            major_version: key.major_version,
        }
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
            Self::Tcp(tx) => {
                crate::tcp::ensure_fits_tcp_message(data.len())?;
                tx.send(TcpSendMessage { data, to })
                    .await
                    .map_err(|_| Error::RuntimeShutdown)
            }
        }
    }
}

// ============================================================================
// OFFERED SERVICES (SERVER-SIDE)
// ============================================================================

/// UDP RPC socket an offered service is reachable on
#[derive(Clone)]
pub struct UdpRpc {
    pub(crate) endpoint: SocketAddrV4,
    pub(crate) sender: RpcTransportSender,
}

/// TCP RPC listener an offered service is reachable on
#[derive(Clone)]
pub struct TcpRpc {
    pub(crate) endpoint: SocketAddrV4,
    pub(crate) sender: RpcTransportSender,
    /// Channel to close TCP connections from a specific peer (feat_req_someipsd_872)
    pub(crate) close_peer_tx: mpsc::Sender<(Ipv4Addr, Vec<u16>)>,
}

/// Tracked offered service (our offerings)
pub struct OfferedService {
    pub(crate) minor_version: u32,
    pub(crate) requests_tx: mpsc::Sender<crate::handles::ServiceEvent>,
    pub(crate) last_offer: Instant,
    /// UDP socket (if offering via UDP)
    pub(crate) udp: Option<UdpRpc>,
    /// TCP listener (if offering via TCP)
    pub(crate) tcp: Option<TcpRpc>,
    /// Configuration for which methods use EXCEPTION message type
    pub(crate) method_config: MethodConfig,
    /// Whether currently announcing via SD (false = bound but not announced)
    pub(crate) is_announcing: bool,
}

impl OfferedService {
    /// Endpoint and sender of the RPC socket this service is reachable on via `transport`
    pub(crate) fn rpc_socket(
        &self,
        transport: Transport,
    ) -> Option<(SocketAddrV4, &RpcTransportSender)> {
        match transport {
            Transport::Udp => self.udp.as_ref().map(|u| (u.endpoint, &u.sender)),
            Transport::Tcp => self.tcp.as_ref().map(|t| (t.endpoint, &t.sender)),
        }
    }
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
    pub(crate) notify: mpsc::Sender<super::command::ServiceFound>,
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
    /// Events dropped because `events_tx` was full (shared UDP endpoint / TCP path)
    pub(crate) dropped_events: DroppedEventTracker,
    /// Server TCP endpoint of the pooled connection carrying this subscription's
    /// events (`None` for UDP). Together with `tcp_conn_key` it is that
    /// connection's pool key.
    pub(crate) tcp_server_endpoint: Option<SocketAddrV4>,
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

/// Key for a subscribe call waiting for its ACKs.
/// One subscribe call uses the same `subscription_id` for all its eventgroups.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AwaitingAckKey {
    pub(crate) service_id: u16,
    pub(crate) instance_id: u16,
    pub(crate) major_version: u8,
    pub(crate) subscription_id: u64,
}

/// A subscribe call waiting for ALL its eventgroups to be `ACKed` (or any `NACKed`)
pub struct AwaitingAck {
    /// Eventgroups not yet `ACKed`
    pub(crate) remaining: HashSet<u16>,
    /// Response channel to send result when all `ACKed` or any `NACKed`
    pub(crate) response: oneshot::Sender<crate::error::Result<u64>>,
}

// ============================================================================
// SERVER-SIDE RESPONSE TRACKING
// ============================================================================

/// Pending server response (server-side) - holds context to send response back
#[derive(Debug, Clone)]
pub struct PendingServerResponse {
    /// Header identifiers of the request, echoed in the response (`feat_req_someip_655`)
    pub(crate) request_ids: crate::wire::MessageIds,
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
    /// Pending RPC calls waiting for responses
    pub(crate) pending_calls: HashMap<CallKey, PendingCall>,
    /// Subscription IDs waiting for ACK/NACK, per eventgroup
    pub(crate) pending_subscriptions: HashMap<PendingSubscriptionKey, Vec<u64>>,
    /// Subscribe calls waiting for ALL ACKs (or any NACK)
    /// "All or nothing" semantics: subscription only succeeds if ALL eventgroups ACK
    pub(crate) awaiting_ack: HashMap<AwaitingAckKey, AwaitingAck>,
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
    /// Server endpoint and fixed local port of each in-flight fixed-port TCP
    /// Subscribe, keyed by its service and `conn_key`. Its connection is not in
    /// the pool yet, so a concurrent Subscribe of another service to the same
    /// server from the same port learns from here to share that slot.
    /// Cleared together with `pending_tcp_conn_keys`.
    pending_fixed_port_tcp_slots: HashMap<(ServiceKey, u64), (SocketAddrV4, u16)>,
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
            pending_calls: HashMap::new(),
            pending_subscriptions: HashMap::new(),
            awaiting_ack: HashMap::new(),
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
            pending_fixed_port_tcp_slots: HashMap::new(),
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
        let taken = self.tcp_conn_keys_of(service_key);

        // Start from 1, not 0. The value 0 is used as a sentinel in tcp_rpc_rx
        // (server-path messages pass subscription_id = 0). Starting from 1 ensures
        // no subscription ever gets conn_key == 0, preventing accidental delivery of
        // server-path notifications to the first TCP subscription.
        let slot = smallest_free_tcp_slot(&taken);
        self.pending_tcp_conn_keys
            .entry(service_key)
            .or_default()
            .insert(slot);
        slot
    }

    /// Allocate and reserve a TCP `conn_key` for a subscription of `service_key`
    /// to `server` that requires local port `port`.
    ///
    /// `slots` lists the pool's connections to `server` with their local ports
    /// ([`TcpConnectionPool::connection_slots`](crate::tcp::TcpConnectionPool::connection_slots)).
    /// The pool hands out whatever connection a slot holds, so this picks a free
    /// slot whose connection is bound to `port` (an unused connection a dropped
    /// subscription left, or one shared with another service), or that another
    /// service's in-flight Subscribe is connecting to `server` from `port`,
    /// else the smallest free slot that holds no connection and no other
    /// subscription may claim. Existing connections are never closed: one may
    /// still carry method calls, and connecting again from a port an open
    /// connection holds fails with `AddrNotAvailable`.
    pub(crate) fn allocate_tcp_conn_key_for_port(
        &mut self,
        service_key: ServiceKey,
        server: SocketAddrV4,
        port: u16,
        slots: &[(u64, Option<u16>)],
    ) -> u64 {
        let taken = self.tcp_conn_keys_of(service_key);
        let in_flight_to_port = self
            .pending_fixed_port_tcp_slots
            .iter()
            .filter(|&(&(other, _), &bound)| other != service_key && bound == (server, port))
            .map(|(&(_, slot), _)| slot);
        let bound_to_port = slots
            .iter()
            .filter(|&&(_, bound)| bound == Some(port))
            .map(|&(slot, _)| slot)
            .chain(in_flight_to_port)
            .filter(|&slot| slot != 0 && !taken.contains(&slot))
            .min();
        let slot = bound_to_port.unwrap_or_else(|| {
            let mut claimed = taken;
            claimed.extend(slots.iter().map(|&(slot, _)| slot));
            claimed.extend(self.tcp_slots_claimed_by_others(server, service_key));
            smallest_free_tcp_slot(&claimed)
        });
        self.pending_tcp_conn_keys
            .entry(service_key)
            .or_default()
            .insert(slot);
        self.pending_fixed_port_tcp_slots
            .insert((service_key, slot), (server, port));
        slot
    }

    /// TCP `conn_key`s of `service_key`'s committed and in-flight subscriptions.
    fn tcp_conn_keys_of(&self, service_key: ServiceKey) -> HashSet<u64> {
        let committed = self
            .subscriptions
            .get(&service_key)
            .into_iter()
            .flatten()
            .map(|s| s.tcp_conn_key);
        let pending = self
            .pending_tcp_conn_keys
            .get(&service_key)
            .into_iter()
            .flatten()
            .copied();
        committed.chain(pending).collect()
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
        self.pending_fixed_port_tcp_slots
            .remove(&(service_key, conn_key));
    }

    /// `conn_key`s whose pooled connection to `server` a subscription other than
    /// the one `subscriber` is setting up may use.
    ///
    /// Subscriptions of every service count: services offered on the same server
    /// endpoint get the same `conn_key` slots and share those connections. An
    /// in-flight Subscribe of another service counts too, since its task may
    /// already have been handed its slot's connection (pending keys do not
    /// record the server, so they count for every server).
    fn tcp_slots_claimed_by_others(
        &self,
        server: SocketAddrV4,
        subscriber: ServiceKey,
    ) -> impl Iterator<Item = u64> {
        let committed = self
            .subscriptions
            .values()
            .flatten()
            .filter(move |sub| sub.tcp_server_endpoint == Some(server))
            .map(|sub| sub.tcp_conn_key);
        let in_flight = self
            .pending_tcp_conn_keys
            .iter()
            .filter(move |&(&service_key, _)| service_key != subscriber)
            .flat_map(|(_, pending)| pending.iter().copied());
        committed.chain(in_flight)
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

    /// Stop waiting for the ACK of `subscription_id` for `eventgroup_id`.
    ///
    /// Removes its pending entry (and its [`AwaitingAck`] tracking), so a
    /// later subscription of the same eventgroup becomes first waiter and sends its
    /// own Subscribe instead of relying on the ACK of a Subscribe that a following
    /// StopSubscribe has already cancelled on the server.
    pub(crate) fn forget_pending_subscription(
        &mut self,
        key: ServiceKey,
        subscription_id: u64,
        eventgroup_id: u16,
    ) {
        let pending_key = PendingSubscriptionKey {
            service_id: key.service_id,
            instance_id: key.instance_id,
            major_version: key.major_version,
            eventgroup_id,
        };
        if let Some(pending_list) = self.pending_subscriptions.get_mut(&pending_key) {
            pending_list.retain(|&id| id != subscription_id);
            if pending_list.is_empty() {
                self.pending_subscriptions.remove(&pending_key);
            }
        }
        self.awaiting_ack.remove(&AwaitingAckKey {
            service_id: key.service_id,
            instance_id: key.instance_id,
            major_version: key.major_version,
            subscription_id,
        });
    }

    /// Forget subscription endpoints that no UDP [`ClientSubscription`] uses any more.
    ///
    /// Only `handle_unsubscribe` unregisters ports: a NACK, StopOffer, peer reboot or
    /// TTL expiry removes the subscription state without it. Its dedicated socket then
    /// closes once [`Self::prune_udp_subscription_routes`] drops its last route, so
    /// reusing such a port would advertise an endpoint nothing listens on: drop it
    /// before any endpoint selection. The shared client RPC endpoint is always bound.
    ///
    /// A dedicated socket keeps only the routes of [`ClientSubscription`]s that still
    /// exist, and each of them references the socket's port, so every port with a
    /// running socket is kept. A referenced port is kept even if its socket closed: the
    /// server still sends that subscription's events there, so a fresh socket bound on
    /// it would receive another service's events. Callers unsubscribe abandoned
    /// subscriptions first (see `handle_subscribe_udp`).
    ///
    /// Every path that removes subscription state without `handle_unsubscribe` must
    /// leave a server that no longer sends to the port: a peer reboot leaves it no
    /// subscription, nor does the NACKed eventgroup, after StopOffer it deleted them
    /// (`feat_req_someipsd_830`), and the client sends StopSubscribe for the other
    /// eventgroups of a NACKed multi-eventgroup subscription and on offer TTL expiry
    /// (`stop_removed_udp_subscriptions`).
    pub(crate) fn prune_closed_subscription_endpoints(&mut self) {
        let rpc_port = self.client_rpc_endpoint.port();
        let subscribed_ports: HashSet<u16> = self
            .subscriptions
            .values()
            .flatten()
            .filter(|sub| sub.transport == Transport::Udp)
            .map(|sub| sub.local_endpoint.port())
            .collect();
        self.subscription_endpoint_usage
            .retain(|port, _| *port == rpc_port || subscribed_ports.contains(port));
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
    /// 2. All-or-nothing completion (response sent only once every eventgroup
    ///    is ACKed; any NACK fails the whole subscription)
    /// 3. Track the subscription ID per eventgroup, collecting first-waiter IDs
    ///
    /// Returns eventgroup IDs that need a Subscribe SD message (first-waiter only —
    /// if another subscription for the same eventgroup is already pending, no
    /// duplicate SD message is needed).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_subscription_state(
        &mut self,
        key: ServiceKey,
        subscription_id: u64,
        eventgroup_ids: &vec1::Vec1<u16>,
        events_tx: &mpsc::Sender<crate::Event>,
        response: oneshot::Sender<crate::error::Result<u64>>,
        endpoint: SocketAddrV4,
        has_dedicated_socket: bool,
        tcp_conn_key: u64,
        tcp_server_endpoint: Option<SocketAddrV4>,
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
                tcp_server_endpoint,
                transport,
                dropped_events: DroppedEventTracker::default(),
            });
        }

        // 2. All-or-nothing tracking
        self.awaiting_ack.insert(
            AwaitingAckKey {
                service_id: key.service_id,
                instance_id: key.instance_id,
                major_version: key.major_version,
                subscription_id,
            },
            AwaitingAck {
                remaining: eventgroup_ids.iter().copied().collect(),
                response,
            },
        );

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
            pending_list.push(subscription_id);
            if is_first_waiter {
                eventgroups_to_subscribe.push(eventgroup_id);
            }
        }

        eventgroups_to_subscribe
    }
}

/// Smallest TCP `conn_key` slot from [`FIRST_SUBSCRIPTION_CONN_KEY`] up that is
/// not in `claimed`.
///
/// `n` claimed slots leave at least one of the first `n + 1` slots free, so the
/// search is bounded by the size of `claimed`.
fn smallest_free_tcp_slot(claimed: &HashSet<u64>) -> u64 {
    let last = FIRST_SUBSCRIPTION_CONN_KEY + claimed.len() as u64;
    (FIRST_SUBSCRIPTION_CONN_KEY..last)
        .find(|slot| !claimed.contains(slot))
        .unwrap_or(last)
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
            let subscribe = SdEntry::subscribe_eventgroup(
                crate::wire::ServiceInstanceIds {
                    service_id: 0x1234,
                    instance_id: 1,
                    major_version: 1,
                },
                1,
                3,
                0,
            );
            ack.add_entry(SdEntry::subscribe_eventgroup_ack(&subscribe, subscribe.ttl));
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

    /// The auto-port counter starts one above the SD port and must never be 0
    /// (and never overflow): with sd_port u16::MAX it falls back to 1, which
    /// the auto-port scan in `server.rs` raises to its first unprivileged port.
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

    fn record(
        state: &mut RuntimeState,
        eventgroup_ids: &vec1::Vec1<u16>,
    ) -> oneshot::Receiver<Result<u64>> {
        record_udp_on_port(state, 7, eventgroup_ids, SUB_PORT)
    }

    fn record_udp_on_port(
        state: &mut RuntimeState,
        subscription_id: u64,
        eventgroup_ids: &vec1::Vec1<u16>,
        port: u16,
    ) -> oneshot::Receiver<Result<u64>> {
        record_on(state, subscription_id, eventgroup_ids, port, Transport::Udp)
    }

    fn record_on(
        state: &mut RuntimeState,
        subscription_id: u64,
        eventgroup_ids: &vec1::Vec1<u16>,
        port: u16,
        transport: Transport,
    ) -> oneshot::Receiver<Result<u64>> {
        let (events_tx, _events_rx) = mpsc::channel(1);
        let (response_tx, response_rx) = oneshot::channel();
        state.record_subscription_state(
            SUB_KEY,
            subscription_id,
            eventgroup_ids,
            &events_tx,
            response_tx,
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
            false,
            0,
            None,
            transport,
        );
        response_rx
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

    /// Record a single-eventgroup UDP subscription of `key` on `endpoint`, as
    /// `handle_subscribe_udp` does once it has chosen the endpoint.
    fn record_udp(
        state: &mut RuntimeState,
        key: ServiceKey,
        subscription_id: u64,
        eventgroup_id: u16,
        endpoint: SocketAddrV4,
        has_dedicated_socket: bool,
    ) -> oneshot::Receiver<Result<u64>> {
        let (events_tx, _events_rx) = mpsc::channel(1);
        let (response_tx, response_rx) = oneshot::channel();
        state.record_subscription_state(
            key,
            subscription_id,
            &vec1::vec1![eventgroup_id],
            &events_tx,
            response_tx,
            endpoint,
            has_dedicated_socket,
            0,
            None,
            Transport::Udp,
        );
        response_rx
    }

    /// Dropping the last UDP subscription on a port must release the port from
    /// the endpoint registry; otherwise a later fixed-port UDP subscription
    /// would "reuse" a socket that no longer exists.
    #[test_log::test]
    fn unsubscribing_last_udp_user_releases_endpoint() {
        let mut state = test_state();
        let _response_rx = record(&mut state, &vec1::vec1![0x0010]);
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
        let _response_rx = record(&mut state, &vec1::vec1![0x0010, 0x0020]);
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

    /// The endpoint registry tracks (`service_id`, `instance_id`) without the major
    /// version. Dropping the last major-1 subscription on a port must keep the port
    /// registered while a major-2 subscription of the same instance still uses it;
    /// otherwise the next major-2 subscription to another eventgroup reuses the port
    /// and both major-2 subscriptions receive each other's events.
    #[test_log::test]
    fn unsubscribing_one_major_version_keeps_endpoint_of_another() {
        let mut state = test_state();
        let _response_rx = record(&mut state, &vec1::vec1![0x0010]);
        let _other_major_response_rx = record_udp(
            &mut state,
            ServiceKey {
                major_version: 2,
                ..SUB_KEY
            },
            8,
            0x0010,
            SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, SUB_PORT),
            false,
        );
        state.register_subscription_endpoint(SUB_PORT, SUB_KEY.service_id, SUB_KEY.instance_id);

        unsubscribe(&mut state, 0x0010);

        assert!(
            state
                .subscription_endpoint_usage
                .get(&SUB_PORT)
                .is_some_and(|users| users.contains(&(SUB_KEY.service_id, SUB_KEY.instance_id))),
            "port must stay registered while the major-2 subscription still uses it"
        );
    }

    /// A dedicated socket stays open while any subscription is routed on it.
    /// Dropping the subscription that bound it must keep the port registered
    /// while a subscription of another major version still shares it; otherwise
    /// a later fixed-port subscription would try to bind the port again and fail
    /// with `AddrInUse` instead of sharing the open socket.
    #[test_log::test]
    fn unsubscribing_dedicated_socket_owner_keeps_port_shared_by_other_major() {
        let mut state = test_state();
        let port_endpoint = SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, SUB_PORT);
        let _owner_response_rx = record_udp(&mut state, SUB_KEY, 7, 0x0010, port_endpoint, true);
        let _other_major_response_rx = record_udp(
            &mut state,
            ServiceKey {
                major_version: 2,
                ..SUB_KEY
            },
            8,
            0x0010,
            port_endpoint,
            true,
        );
        state.register_subscription_endpoint(SUB_PORT, SUB_KEY.service_id, SUB_KEY.instance_id);

        unsubscribe(&mut state, 0x0010);

        assert_eq!(
            state.find_existing_port_for_spec(PortSpec::Fixed(SUB_PORT)),
            Some(SUB_PORT),
            "port must stay registered while another major version shares its socket"
        );
    }

    /// Two subscriptions to the same eventgroup: the first shares the client RPC
    /// port, the second bound a dedicated socket on a fixed port. Dropping the
    /// second must release its own port, not decide by the first subscription's
    /// endpoint; otherwise the next subscription with that fixed port fails with
    /// `AddrInUse` although no socket is bound on the port anymore.
    #[test_log::test]
    fn unsubscribing_dedicated_second_subscriber_of_eventgroup_releases_its_port() {
        let mut state = test_state();
        let rpc_endpoint = state.client_rpc_endpoint;
        let _first_response_rx = record_udp(&mut state, SUB_KEY, 6, 0x0010, rpc_endpoint, false);
        let _response_rx = record_udp(
            &mut state,
            SUB_KEY,
            7,
            0x0010,
            SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, SUB_PORT),
            true,
        );
        state.register_subscription_endpoint(
            rpc_endpoint.port(),
            SUB_KEY.service_id,
            SUB_KEY.instance_id,
        );
        state.register_subscription_endpoint(SUB_PORT, SUB_KEY.service_id, SUB_KEY.instance_id);

        unsubscribe(&mut state, 0x0010);

        assert_eq!(
            state.find_existing_port_for_spec(PortSpec::Fixed(SUB_PORT)),
            None,
            "port must be released once the subscription owning its socket is dropped"
        );
    }

    /// Different services with the same instance ID share the client RPC port.
    /// Dropping one service's subscription there must release the port for that
    /// service although the other service still uses it; otherwise the
    /// service's next subscription, which goes through endpoint reuse because the
    /// service still has a subscription on a dedicated socket, skips the RPC port
    /// and binds another socket.
    #[test_log::test]
    fn unsubscribing_releases_shared_port_still_used_by_another_service() {
        let mut state = test_state();
        let rpc_endpoint = state.client_rpc_endpoint;
        let other_service = ServiceKey {
            service_id: 0x5678,
            ..SUB_KEY
        };
        let _response_rx = record_udp(&mut state, SUB_KEY, 7, 0x0010, rpc_endpoint, false);
        let _dedicated_response_rx = record_udp(
            &mut state,
            SUB_KEY,
            8,
            0x0020,
            SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, SUB_PORT),
            true,
        );
        let _other_service_response_rx =
            record_udp(&mut state, other_service, 9, 0x0010, rpc_endpoint, false);
        state.register_subscription_endpoint(
            rpc_endpoint.port(),
            SUB_KEY.service_id,
            SUB_KEY.instance_id,
        );
        state.register_subscription_endpoint(SUB_PORT, SUB_KEY.service_id, SUB_KEY.instance_id);
        state.register_subscription_endpoint(
            rpc_endpoint.port(),
            other_service.service_id,
            other_service.instance_id,
        );

        unsubscribe(&mut state, 0x0010);

        assert_eq!(
            state.find_reusable_subscription_endpoint(SUB_KEY.service_id, SUB_KEY.instance_id),
            Some(rpc_endpoint.port()),
            "the client RPC port must be reusable by the service whose subscription on it was dropped"
        );
    }

    /// A second service offered on the same server TCP endpoint as [`SUB_KEY`].
    const OTHER_KEY: ServiceKey = ServiceKey {
        service_id: 0x5678,
        ..SUB_KEY
    };

    /// Server TCP endpoint of the pooled connections in the TCP slot tests.
    fn tcp_server() -> SocketAddrV4 {
        "127.0.0.1:30509".parse().unwrap()
    }

    /// Record a TCP subscription of `key` riding the pooled connection
    /// `(tcp_server(), conn_key)`.
    fn record_tcp(state: &mut RuntimeState, key: ServiceKey, subscription_id: u64, conn_key: u64) {
        let (events_tx, _events_rx) = mpsc::channel(1);
        let (response_tx, _response_rx) = oneshot::channel();
        state.record_subscription_state(
            key,
            subscription_id,
            &vec1::vec1![0x0010],
            &events_tx,
            response_tx,
            "127.0.0.1:40000".parse().unwrap(),
            false,
            conn_key,
            Some(tcp_server()),
            Transport::Tcp,
        );
    }

    const PORT_P: u16 = 19910;
    const PORT_Q: u16 = 19911;

    /// A fixed-port subscription gets the slot whose connection is already
    /// bound to its port, whichever slot that is, whether the connection was
    /// left by a dropped subscription or is shared with another service.
    #[test_log::test]
    fn fixed_port_slot_reuses_connection_bound_to_port() {
        let slots = [(1, Some(PORT_P)), (2, Some(PORT_Q))];
        let mut state = test_state();
        assert_eq!(
            state.allocate_tcp_conn_key_for_port(SUB_KEY, tcp_server(), PORT_Q, &slots),
            2
        );

        let mut state = test_state();
        record_tcp(&mut state, OTHER_KEY, 8, 1);
        assert_eq!(
            state.allocate_tcp_conn_key_for_port(SUB_KEY, tcp_server(), PORT_P, &slots),
            1
        );
    }

    /// Without a connection bound to its port, a fixed-port subscription gets a
    /// slot that holds no connection and that no other subscription may claim:
    /// not one holding a connection from another port, not another service's
    /// committed or in-flight slot on that server.
    #[test_log::test]
    fn fixed_port_slot_avoids_connections_from_other_ports_and_claimed_slots() {
        let mut state = test_state();
        record_tcp(&mut state, OTHER_KEY, 8, 2);
        state
            .pending_tcp_conn_keys
            .entry(OTHER_KEY)
            .or_default()
            .insert(3);

        assert_eq!(
            state.allocate_tcp_conn_key_for_port(
                SUB_KEY,
                tcp_server(),
                PORT_Q,
                &[(1, Some(PORT_P))]
            ),
            4
        );
    }

    /// Another service's in-flight Subscribe to the same server from the same
    /// fixed port opens the connection this subscription needs, before that
    /// connection shows up in the pool: share its slot, as services on one
    /// server endpoint share connections. An in-flight Subscribe from another
    /// port or to another server is not shared.
    #[test_log::test]
    fn fixed_port_slot_shares_other_service_in_flight_slot_for_same_port() {
        let mut state = test_state();
        assert_eq!(
            state.allocate_tcp_conn_key_for_port(OTHER_KEY, tcp_server(), PORT_P, &[]),
            1
        );
        assert_eq!(
            state.allocate_tcp_conn_key_for_port(SUB_KEY, tcp_server(), PORT_P, &[]),
            1
        );

        let mut state = test_state();
        let other_server: SocketAddrV4 = "127.0.0.2:30509".parse().unwrap();
        assert_eq!(
            state.allocate_tcp_conn_key_for_port(OTHER_KEY, other_server, PORT_P, &[]),
            1
        );
        assert_eq!(
            state.allocate_tcp_conn_key_for_port(OTHER_KEY, tcp_server(), PORT_Q, &[]),
            2
        );
        assert_eq!(
            state.allocate_tcp_conn_key_for_port(SUB_KEY, tcp_server(), PORT_P, &[]),
            3
        );
    }

    /// A subscription's own live connection bound to the port is not shared
    /// with a second subscription of the same service; that one gets a fresh
    /// slot (and its connect then reports the port conflict).
    #[test_log::test]
    fn fixed_port_slot_never_reuses_own_service_slot() {
        let mut state = test_state();
        record_tcp(&mut state, SUB_KEY, 7, 1);

        assert_eq!(
            state.allocate_tcp_conn_key_for_port(
                SUB_KEY,
                tcp_server(),
                PORT_Q,
                &[(1, Some(PORT_Q))]
            ),
            2
        );
    }

    fn is_registered(state: &RuntimeState, port: u16) -> bool {
        state.find_existing_port_for_spec(PortSpec::Fixed(port)) == Some(port)
    }

    /// The prune keeps exactly the ports something still listens on or a server still
    /// sends to: the always-bound client RPC endpoint and every port of a UDP
    /// subscription. A TCP subscription's local port is no UDP socket and keeps
    /// nothing.
    #[test_log::test]
    fn prune_keeps_rpc_port_and_ports_of_udp_subscriptions_only() {
        let mut state = test_state();
        let rpc_port = state.client_rpc_endpoint.port();
        let (udp_port, tcp_port, unused_port) = (40000, 40001, 40002);
        let _udp = record_on(
            &mut state,
            7,
            &vec1::vec1![0x0010],
            udp_port,
            Transport::Udp,
        );
        let _tcp = record_on(
            &mut state,
            8,
            &vec1::vec1![0x0020],
            tcp_port,
            Transport::Tcp,
        );
        for port in [rpc_port, udp_port, tcp_port, unused_port] {
            state.register_subscription_endpoint(port, SUB_KEY.service_id, SUB_KEY.instance_id);
        }

        state.prune_closed_subscription_endpoints();

        assert!(
            is_registered(&state, rpc_port),
            "client RPC port is always bound"
        );
        assert!(
            is_registered(&state, udp_port),
            "port of a UDP subscription must be kept: the server still sends there"
        );
        assert!(
            !is_registered(&state, tcp_port),
            "a TCP subscription must not keep a UDP endpoint registered"
        );
        assert!(
            !is_registered(&state, unused_port),
            "port without a UDP subscription must be pruned"
        );
    }

    /// (eventgroup, endpoint port) of every queued StopSubscribe.
    fn queued_stop_subscribes(state: &RuntimeState) -> Vec<(u16, u16)> {
        let mut stops: Vec<(u16, u16)> = state
            .pending_unicast_sd
            .iter()
            .filter_map(|action| match action {
                Action::SendSd { message, .. } => Some(message),
                _ => None,
            })
            .flat_map(|message| {
                message
                    .entries
                    .iter()
                    .filter(|entry| {
                        entry.entry_type == crate::wire::SdEntryType::SubscribeEventgroup
                            && entry.ttl == 0
                    })
                    .filter_map(|entry| {
                        message
                            .get_udp_endpoint(entry)
                            .map(|endpoint| (entry.eventgroup_id, endpoint.port()))
                    })
            })
            .collect();
        stops.sort_unstable();
        stops
    }

    const OTHER_PORT: u16 = 40001;

    /// A NACK of one eventgroup fails the whole multi-eventgroup subscription; the
    /// server holds no subscriber for the NACKed eventgroup, but still serves the
    /// accepted one, which must be stopped.
    #[test_log::test]
    fn multi_eventgroup_nack_stops_only_accepted_eventgroups() {
        let mut state = test_state();
        discover_udp_service(&state, "127.0.0.1:30490".parse().unwrap());
        let _response_rx = record(&mut state, &vec1::vec1![0x0001, 0x0002]);

        crate::runtime::sd::handle_subscribe_nack(&nack(0x0002), &mut state);

        assert_eq!(queued_stop_subscribes(&state), vec![(0x0001, SUB_PORT)]);
    }

    /// The server keeps one subscriber per (eventgroup, endpoint): only a remaining
    /// subscription of the same eventgroup on the same port shares the server-side
    /// subscription and suppresses the StopSubscribe. One of the same eventgroup on
    /// another port, or of another eventgroup on the same port, does not.
    #[test_log::test]
    fn multi_eventgroup_nack_stops_accepted_eventgroup_unless_shared_on_same_port() {
        let mut state = test_state();
        discover_udp_service(&state, "127.0.0.1:30490".parse().unwrap());
        let _rejected = record(&mut state, &vec1::vec1![0x0001, 0x0002]);
        let _same_eventgroup_other_port =
            record_udp_on_port(&mut state, 8, &vec1::vec1![0x0001], OTHER_PORT);
        let _other_eventgroup_same_port =
            record_udp_on_port(&mut state, 9, &vec1::vec1![0x0003], SUB_PORT);

        crate::runtime::sd::handle_subscribe_nack(&nack(0x0002), &mut state);

        assert_eq!(queued_stop_subscribes(&state), vec![(0x0001, SUB_PORT)]);

        let mut state = test_state();
        discover_udp_service(&state, "127.0.0.1:30490".parse().unwrap());
        let _rejected = record(&mut state, &vec1::vec1![0x0001, 0x0002]);
        let _same_eventgroup_same_port =
            record_udp_on_port(&mut state, 8, &vec1::vec1![0x0001], SUB_PORT);

        crate::runtime::sd::handle_subscribe_nack(&nack(0x0002), &mut state);

        assert_eq!(queued_stop_subscribes(&state), vec![]);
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
            &vec1::vec1![0x0001, 0x0002],
            &events_tx,
            response_tx,
            state.client_rpc_endpoint,
            false,
            0,
            None,
            Transport::Udp,
        );

        crate::runtime::client::handle_incoming_notification(
            &notification_header(0x8001),
            bytes::Bytes::from_static(b"payload"),
            server,
            &mut state,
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
            &vec1::vec1![0x0001, 0x0002, 0x0003],
            &events_tx,
            response_tx,
            "127.0.0.1:40000".parse().unwrap(),
            false,
            conn_key,
            Some(server),
            Transport::Tcp,
        );

        crate::runtime::client::handle_incoming_notification(
            &notification_header(0x8001),
            bytes::Bytes::from_static(b"payload"),
            server,
            &mut state,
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
                &vec1::vec1![0x0001, 0x0002],
                tx,
                response_tx,
                state.client_rpc_endpoint,
                false,
                0,
                None,
                Transport::Udp,
            );
        }

        crate::runtime::client::handle_incoming_notification(
            &notification_header(0x8001),
            bytes::Bytes::from_static(b"payload"),
            server,
            &mut state,
            0,
            Transport::Udp,
        );

        assert_eq!(drain(&mut rx_a), 1, "subscription A receives exactly once");
        assert_eq!(drain(&mut rx_b), 1, "subscription B receives exactly once");
    }

    /// UDP subscriptions on the shared client endpoint carry connection key 0.
    /// Connection keys are only meaningful within one transport, so a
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
            &vec1::vec1![0x0001],
            &udp_tx,
            response_tx,
            local,
            false,
            0,
            None,
            Transport::Udp,
        );
        let (response_tx, _) = oneshot::channel();
        state.record_subscription_state(
            SUB_KEY,
            2,
            &vec1::vec1![0x0002],
            &tcp_tx,
            response_tx,
            local,
            false,
            0,
            Some(tcp),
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
        let notify = |state: &mut RuntimeState, from, transport| {
            crate::runtime::client::handle_incoming_notification(
                &header,
                bytes::Bytes::new(),
                from,
                state,
                0,
                transport,
            );
        };

        notify(&mut state, tcp, Transport::Tcp);
        assert!(
            tcp_rx.try_recv().is_ok(),
            "TCP subscriber must receive TCP event"
        );
        assert!(
            udp_rx.try_recv().is_err(),
            "UDP subscriber must not receive TCP event"
        );

        notify(&mut state, udp, Transport::Udp);
        assert!(
            udp_rx.try_recv().is_ok(),
            "UDP subscriber must receive UDP event"
        );
        assert!(
            tcp_rx.try_recv().is_err(),
            "TCP subscriber must not receive UDP event"
        );
    }

    /// A burst exceeding the event channel capacity of a shared-endpoint
    /// subscription drops only the overflow: the drops are counted, and
    /// delivery resumes (resetting the count) once the application drains.
    #[test_log::test]
    fn shared_endpoint_burst_drops_overflow_and_resumes_delivery() {
        let mut state = test_state();
        let server: SocketAddrV4 = "127.0.0.1:30509".parse().unwrap();
        discover_udp_service(&state, server);

        let (events_tx, mut events_rx) = mpsc::channel(2);
        let (response_tx, _response_rx) = oneshot::channel();
        state.record_subscription_state(
            SUB_KEY,
            7,
            &vec1::vec1![0x0001],
            &events_tx,
            response_tx,
            state.client_rpc_endpoint,
            false,
            0,
            None,
            Transport::Udp,
        );
        let pending_drops = |state: &RuntimeState| {
            state
                .subscriptions
                .get(&SUB_KEY)
                .and_then(|subs| subs.first())
                .map(|sub| sub.dropped_events.pending_drops())
        };
        let notify = |state: &mut RuntimeState| {
            crate::runtime::client::handle_incoming_notification(
                &notification_header(0x8001),
                bytes::Bytes::from_static(b"payload"),
                server,
                state,
                0,
                Transport::Udp,
            );
        };

        for _ in 0..5 {
            notify(&mut state);
        }
        assert_eq!(
            pending_drops(&state),
            Some(3),
            "overflow beyond capacity is counted"
        );
        assert_eq!(drain(&mut events_rx), 2, "channel holds its capacity");

        notify(&mut state);
        assert_eq!(drain(&mut events_rx), 1, "delivery resumes after the burst");
        assert_eq!(
            pending_drops(&state),
            Some(0),
            "resume resets the drop count"
        );
    }

    // ------------------------------------------------------------------------
    // SubscribeEventgroup ACK/NACK bookkeeping
    // ------------------------------------------------------------------------

    fn subscribe(eventgroup_id: u16) -> crate::wire::SdEntry {
        crate::wire::SdEntry::subscribe_eventgroup(SUB_KEY.into(), eventgroup_id, 3, 0)
    }

    fn ack(eventgroup_id: u16) -> crate::wire::SdEntry {
        let subscribe = subscribe(eventgroup_id);
        crate::wire::SdEntry::subscribe_eventgroup_ack(&subscribe, subscribe.ttl)
    }

    fn nack(eventgroup_id: u16) -> crate::wire::SdEntry {
        crate::wire::SdEntry::subscribe_eventgroup_nack(&subscribe(eventgroup_id))
    }

    /// Records a UDP subscription on the shared client RPC endpoint.
    /// Returns its response receiver and the eventgroups it must send a
    /// Subscribe for (those it is the first waiter of).
    fn record_on_shared_endpoint(
        state: &mut RuntimeState,
        subscription_id: u64,
        eventgroup_ids: &vec1::Vec1<u16>,
        events_tx: &mpsc::Sender<crate::Event>,
    ) -> (oneshot::Receiver<Result<u64>>, Vec<u16>) {
        let (response_tx, response_rx) = oneshot::channel();
        let to_subscribe = state.record_subscription_state(
            SUB_KEY,
            subscription_id,
            eventgroup_ids,
            events_tx,
            response_tx,
            state.client_rpc_endpoint,
            false,
            0,
            None,
            Transport::Udp,
        );
        (response_rx, to_subscribe)
    }

    /// A NACK fails the whole subscription, so it must stop counting as a
    /// waiter of its other eventgroups: the next subscriber of such an
    /// eventgroup is the first waiter again and sends its own Subscribe.
    #[test_log::test]
    fn nack_releases_failed_subscription_as_waiter_of_other_eventgroups() {
        let mut state = test_state();
        let (events_tx, _events_rx) = mpsc::channel(1);
        let (mut failed_rx, _) =
            record_on_shared_endpoint(&mut state, 7, &vec1::vec1![0x0001, 0x0002], &events_tx);

        crate::runtime::sd::handle_subscribe_nack(&nack(0x0001), &mut state);
        assert!(matches!(
            failed_rx.try_recv(),
            Ok(Err(crate::error::Error::SubscriptionRejected))
        ));

        let (_rx, to_subscribe) =
            record_on_shared_endpoint(&mut state, 8, &vec1::vec1![0x0002], &events_tx);
        assert_eq!(
            to_subscribe,
            vec![0x0002],
            "the rejected subscription must not keep 0x0002 pending for the next subscriber"
        );
    }

    /// A NACK for one subscription must leave a concurrent subscription of the
    /// same service intact: it still completes on its own ACK and still
    /// receives events, while the rejected subscription receives none.
    #[test_log::test]
    fn nack_leaves_concurrent_subscription_of_same_service_intact() {
        let mut state = test_state();
        let server: SocketAddrV4 = "127.0.0.1:30509".parse().unwrap();
        discover_udp_service(&state, server);

        let (rejected_tx, mut rejected_events) = mpsc::channel(16);
        let (surviving_tx, mut surviving_events) = mpsc::channel(16);
        let (mut rejected_rx, _) =
            record_on_shared_endpoint(&mut state, 7, &vec1::vec1![0x0001, 0x0002], &rejected_tx);
        let (mut surviving_rx, to_subscribe) =
            record_on_shared_endpoint(&mut state, 8, &vec1::vec1![0x0002], &surviving_tx);
        assert!(
            to_subscribe.is_empty(),
            "0x0002 is already pending, so no second Subscribe is needed"
        );

        crate::runtime::sd::handle_subscribe_nack(&nack(0x0001), &mut state);
        assert!(matches!(
            rejected_rx.try_recv(),
            Ok(Err(crate::error::Error::SubscriptionRejected))
        ));
        assert!(
            surviving_rx.try_recv().is_err(),
            "the NACK of 0x0001 must not answer a subscription to 0x0002 only"
        );

        crate::runtime::sd::handle_subscribe_ack(&ack(0x0002), &mut state);
        assert!(
            matches!(surviving_rx.try_recv(), Ok(Ok(8))),
            "the surviving subscription must complete on its own ACK"
        );

        crate::runtime::client::handle_incoming_notification(
            &notification_header(0x8001),
            bytes::Bytes::from_static(b"payload"),
            server,
            &mut state,
            0,
            Transport::Udp,
        );
        assert_eq!(
            drain(&mut surviving_events),
            1,
            "surviving subscription receives the event"
        );
        assert_eq!(
            drain(&mut rejected_events),
            0,
            "rejected subscription receives nothing"
        );
    }

    /// feat_req_someip_579: 0xFFFF (instance) / 0xFF (major) are wildcards only
    /// in the find pattern (`self`); in the offered key (`other`) they are literal.
    #[test]
    fn service_key_matches_wildcards_only_on_find_side() {
        let key = |instance_id, major_version| ServiceKey {
            service_id: 0x1234,
            instance_id,
            major_version,
        };
        let specific = key(0x0001, 2);
        let wildcard = key(0xFFFF, 0xFF);

        assert!(specific.matches(specific));
        assert!(wildcard.matches(specific));
        assert!(key(0xFFFF, 2).matches(specific));
        assert!(key(0x0001, 0xFF).matches(specific));
        assert!(!specific.matches(wildcard));
        assert!(!specific.matches(key(0xFFFF, 2)));
        assert!(!specific.matches(key(0x0001, 0xFF)));
        assert!(!specific.matches(key(0x0002, 2)));
        assert!(!specific.matches(key(0x0001, 3)));
        assert!(!wildcard.matches(ServiceKey {
            service_id: 0x4321,
            ..specific
        }));
    }

    /// A cancelled subscribe whose pending ACK is forgotten must neither keep its
    /// eventgroup pending nor be answered by an ACK: the next subscriber of the
    /// eventgroup sends its own Subscribe, and a still waiting one completes on the ACK.
    #[test_log::test]
    fn forgotten_pending_subscription_leaves_other_waiters_and_next_first_waiter() {
        let mut state = test_state();
        let (events_tx, _events_rx) = mpsc::channel(1);
        let (mut cancelled_rx, _) =
            record_on_shared_endpoint(&mut state, 7, &vec1::vec1![0x0001], &events_tx);
        let (mut waiting_rx, _) =
            record_on_shared_endpoint(&mut state, 8, &vec1::vec1![0x0001], &events_tx);

        state.forget_pending_subscription(SUB_KEY, 7, 0x0001);
        crate::runtime::sd::handle_subscribe_ack(&ack(0x0001), &mut state);

        assert!(
            matches!(waiting_rx.try_recv(), Ok(Ok(8))),
            "the remaining waiter must complete on the ACK"
        );
        assert!(
            matches!(
                cancelled_rx.try_recv(),
                Err(oneshot::error::TryRecvError::Closed)
            ),
            "the forgotten subscription must not be answered"
        );

        let (_retry_rx, _) =
            record_on_shared_endpoint(&mut state, 9, &vec1::vec1![0x0001], &events_tx);
        state.forget_pending_subscription(SUB_KEY, 9, 0x0001);
        let (_next_rx, to_subscribe) =
            record_on_shared_endpoint(&mut state, 10, &vec1::vec1![0x0001], &events_tx);
        assert_eq!(
            to_subscribe,
            vec![0x0001],
            "the forgotten subscription must not keep 0x0001 pending for the next subscriber"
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
