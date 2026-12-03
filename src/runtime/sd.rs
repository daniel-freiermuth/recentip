//! # Service Discovery Message Handling (Internal)
//!
//! This module handles SOME/IP Service Discovery (SD) protocol messages.
//! It is `pub(crate)` — internal to the library.
//!
//! ## Service Discovery Overview
//!
//! SD runs over UDP multicast (default: 239.255.0.1:30490) and provides:
//!
//! - **Service announcement**: Servers advertise available services
//! - **Service discovery**: Clients find services dynamically
//! - **Subscription management**: Event subscription negotiation
//!
//! ## SD Entry Types
//!
//! | Entry Type | Direction | Purpose |
//! |------------|-----------|---------|
//! | `OfferService` | Server → Network | "I'm offering this service" |
//! | `StopOfferService` | Server → Network | "I'm no longer offering this" |
//! | `FindService` | Client → Network | "Is anyone offering this service?" |
//! | `SubscribeEventgroup` | Client → Server | "I want to receive these events" |
//! | `SubscribeEventgroupAck` | Server → Client | "Subscription accepted" |
//! | `SubscribeEventgroupNack` | Server → Client | "Subscription rejected" |
//! | `StopSubscribeEventgroup` | Client → Server | "I no longer want these events" |
//!
//! ## Module Structure
//!
//! - **Handlers**: `handle_offer()`, `handle_find_request()`, `handle_subscribe_request()`, etc.
//! - **Builders**: `build_offer_message()`, `build_find_message()`, `build_subscribe_ack()`, etc.
//! - **Actions**: [`Action`] enum represents side effects for the runtime to execute
//!
//! ## Action Pattern
//!
//! Handlers don't perform I/O directly. They modify state and return [`Action`]
//! values. The runtime's event loop collects these actions and executes them:
//!
//! ```rust,ignore
//! // (Internal API - not accessible from user code)
//! let actions = handle_offer(&entry, &sd_message, from, &mut state);
//! for action in actions {
//!     match action {
//!         Action::SendSd { message, target } => { /* send via SD socket */ }
//!         Action::NotifyFound { key, availability } => { /* notify handles */ }
//!         // ...
//!     }
//! }
//! ```
//!
//! ## Contributor Notes
//!
//! When adding new SD features:
//! 1. Add handler function for the entry type
//! 2. Add builder function for outgoing messages
//! 3. Add [`Action`] variant if new side effect needed
//! 4. Wire up in `runtime.rs` event loop

use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Duration;

use bytes::Bytes;
use tokio::sync::mpsc::error::TrySendError;
use tokio::time::Instant;

use super::state::{
    DiscoveredService, MultiEventgroupSubscriptionKey, OfferedService, PendingServerResponse,
    PendingSubscriptionKey, RuntimeState, ServerSubscription, ServiceKey, SubscriberKey,
};
use crate::OfferedEndpoints;
use crate::config::{SD_TTL_INFINITE, Transport};
use crate::wire::{L4Protocol, SdEntry, SdMessage, SdOption};

// ============================================================================
// ACTION TYPE
// ============================================================================

/// Action to execute after handling an event
pub enum Action {
    /// Send an SD message to a specific target
    SendSd {
        message: SdMessage,
        target: SocketAddrV4,
    },
    /// Notify find requests about a discovered service and stop them (feat_req_someipsd_867)
    NotifyFound {
        key: ServiceKey,
        endpoints: OfferedEndpoints,
        sd_endpoint: SocketAddrV4,
    },
    /// Send a SOME/IP RPC message as a client (uses client RPC socket or TCP pool)
    SendClientMessage {
        data: Bytes,
        target: SocketAddrV4,
        /// Transport to use (TCP or UDP), determined by discovered service endpoint
        transport: crate::config::Transport,
    },
    /// Send a SOME/IP RPC message as a server (uses service's RPC socket)
    SendServerMessage {
        service_key: ServiceKey,
        data: Bytes,
        target: SocketAddrV4,
        /// Transport to use (TCP or UDP) - should match what subscriber used
        transport: crate::config::Transport,
    },
    /// Track a pending server response
    TrackServerResponse {
        context: PendingServerResponse,
        receiver: tokio::sync::oneshot::Receiver<super::command::ServerReply>,
    },
    ///Emit an SD event to all monitors
    EmitSdEvent { event: crate::SdEvent },
    /// Reset TCP connections to a peer (due to reboot detection)
    /// Per `feat_req_someipsd_872`: Reset TCP state when peer reboots
    ResetPeerTcpConnections {
        peer: Ipv4Addr,
        /// Server-side TCP ports to close (connections FROM peer to our services)
        server_ports: Vec<u16>,
        /// Client-side TCP endpoints to close (connections TO these service endpoints).
        /// Stored as full `SocketAddrV4` so split-server topologies (where the SD peer
        /// and the TCP host are at different IPs) are handled correctly.
        client_endpoints: Vec<SocketAddrV4>,
    },
}

// ============================================================================
// SD MESSAGE HANDLERS
// ============================================================================

/// Handle an `OfferService` entry
///
/// When we receive an `OfferService`, we:
/// 1. Update our discovered services table
/// 2. Notify any pending find requests
/// 3. **[`feat_req_someipsd_428/431/631`]** If we have active subscriptions for this service,
///    send `SubscribeEventgroup` in response (offer-triggered subscription)
pub fn handle_offer(
    entry: &SdEntry,
    sd_message: &SdMessage,
    from: SocketAddrV4,
    state: &mut RuntimeState,
    actions: &mut Vec<Action>,
) {
    // Get UDP endpoint from SD option.
    // Per feat_req_someipsd_1135: reject entries whose endpoint options reference
    // topologically incorrect IP Addresses. 0.0.0.0 (unspecified) is never a valid
    // routable address and is therefore always topologically invalid — the entire
    // entry must be ignored (not just the option).
    let udp_endpoint = match sd_message.get_udp_endpoint(entry) {
        Some(ep) if ep.ip().is_unspecified() => {
            tracing::warn!(
                "Ignoring OfferService {:04x}:{:04x}: UDP endpoint IP is unspecified (0.0.0.0) \
                 — topologically invalid [feat_req_someipsd_1135]",
                entry.service_id,
                entry.instance_id
            );
            return;
        }
        other => other,
    };

    // Get TCP endpoint from SD option.
    // Same topological-correctness check as above.
    let tcp_endpoint = match sd_message.get_tcp_endpoint(entry) {
        Some(ep) if ep.ip().is_unspecified() => {
            tracing::warn!(
                "Ignoring OfferService {:04x}:{:04x}: TCP endpoint IP is unspecified (0.0.0.0) \
                 — topologically invalid [feat_req_someipsd_1135]",
                entry.service_id,
                entry.instance_id
            );
            return;
        }
        other => other,
    };

    let offered_endpoints = match (udp_endpoint, tcp_endpoint) {
        (None, Some(tcp_endpoint)) => OfferedEndpoints::TcpOnly(tcp_endpoint),
        (Some(udp_endpoint), None) => OfferedEndpoints::UdpOnly(udp_endpoint),
        (Some(udp), Some(tcp)) => OfferedEndpoints::Both { udp, tcp },
        (None, None) => {
            tracing::error!(
                "Received OfferService for {:04x}:{:04x} v{} with no valid endpoints from {}",
                entry.service_id,
                entry.instance_id,
                entry.major_version,
                from
            );
            return;
        }
    };

    let key = ServiceKey {
        service_id: entry.service_id,
        instance_id: entry.instance_id,
        major_version: entry.major_version,
    };

    let ttl_duration = Duration::from_secs(u64::from(entry.ttl));

    tracing::debug!(
        "Discovered service {:04x}:{:04x} at udp={:?} tcp={:?} (TTL={})",
        entry.service_id,
        entry.instance_id,
        udp_endpoint,
        tcp_endpoint,
        entry.ttl
    );

    let existing_alive = state.discovered.get(&key).map(|svc| svc.is_alive());
    let is_new = existing_alive.is_none();
    state.discovered.insert(
        key,
        DiscoveredService {
            offered_endpoints: offered_endpoints.clone(),
            sd_endpoint: from, // Store the SD source for Subscribe messages
            minor_version: entry.minor_version,
            ttl_expires: Instant::now() + ttl_duration,
        },
    );

    tracing::debug!(
        "[OFFER] {} service {:04X}:{:04X} v{} from {} (UDP:{:?}, TCP:{:?}, TTL:{}s)",
        if is_new { "Added" } else { "Updated" },
        key.service_id,
        key.instance_id,
        key.major_version,
        from.ip(),
        udp_endpoint,
        tcp_endpoint,
        entry.ttl
    );

    // An expired entry that the periodic purge has not removed yet does not resolve
    // finds (see client::handle_find), so its refresh must notify pending finds.
    if existing_alive != Some(true) {
        actions.push(Action::NotifyFound {
            key,
            endpoints: offered_endpoints,
            sd_endpoint: from,
        });
    }

    if is_new {
        // Emit SD event to monitors
        actions.push(Action::EmitSdEvent {
            event: crate::SdEvent::ServiceAvailable {
                service_id: entry.service_id,
                instance_id: entry.instance_id,
                major_version: entry.major_version,
                minor_version: entry.minor_version,
                udp_endpoint,
                tcp_endpoint,
                ttl: entry.ttl,
            },
        });
    }

    // [feat_req_someipsd_428/431/631] Offer-triggered subscription renewal
    // If we have active subscriptions for this service, respond with SubscribeEventgroup.
    // Per feat_req_someipsd_631: "Subscriptions shall NOT be triggered cyclically
    // but SHALL be triggered by OfferService entries."

    // Check if we have any subscriptions for this service first
    let Some(subscriptions) = state.subscriptions.get(&key) else {
        return;
    };
    if subscriptions.is_empty() {
        return;
    }

    // Determine the actual local IP address to put in the endpoint option.
    // Per feat_req_someipsd_814, we must provide a valid routable IP.
    // config.advertised_ip() always returns a valid address (UnicastAddress invariant).
    let endpoint_ip = state.config.unicast_ip();

    let sd_flags = state.sd_flags(true); // We should have a better signature

    let mut sd_messages_to_be_queued = Vec::new();

    for sub in subscriptions {
        // Skip if TTL is infinite (0xFFFFFF) - no renewal needed
        if state.config.subscribe_ttl == SD_TTL_INFINITE {
            tracing::trace!(
                "Skipping renewal for {:04x}:{:04x} eventgroup {:04x} (infinite TTL)",
                entry.service_id,
                entry.instance_id,
                sub.eventgroup_id
            );
            continue;
        }

        // Skip if this subscription has a pending ACK - don't send duplicate Subscribe
        // This can happen when we receive a periodic Offer while waiting for ACK/NACK
        let pending_key = PendingSubscriptionKey {
            service_id: entry.service_id,
            instance_id: entry.instance_id,
            major_version: entry.major_version,
            eventgroup_id: sub.eventgroup_id,
        };
        if state.pending_subscriptions.contains_key(&pending_key) {
            tracing::trace!(
                "Skipping renewal for {:04x}:{:04x} eventgroup {:04x} (pending ACK)",
                entry.service_id,
                entry.instance_id,
                sub.eventgroup_id
            );
            continue;
        }

        // Use this subscription's local endpoint for renewal
        let endpoint_for_subscribe = SocketAddrV4::new(endpoint_ip, sub.local_endpoint.port());
        tracing::debug!(
            "Queueing offer-triggered subscription renewal for {:04x}:{:04x} v{} eventgroups {:?} via {:?} (port {}) for time-based clustering",
            entry.service_id,
            entry.instance_id,
            entry.major_version,
            sub.eventgroup_id,
            sub.transport,
            endpoint_for_subscribe.port()
        );

        // Build SubscribeEventgroup message with all eventgroups
        let msg = build_subscribe_message(
            entry.service_id,
            entry.instance_id,
            entry.major_version,
            sub.eventgroup_id,
            endpoint_for_subscribe,
            endpoint_for_subscribe.port(),
            sd_flags,
            state.config.subscribe_ttl,
            sub.transport,
        );

        // Queue for time-based clustering instead of sending immediately
        sd_messages_to_be_queued.push((msg, from));
    }
    for (message, target) in sd_messages_to_be_queued {
        state.queue_unicast_sd(message, target);
    }
}

/// Handle a `StopOfferService` entry
pub fn handle_stop_offer(entry: &SdEntry, state: &mut RuntimeState, actions: &mut Vec<Action>) {
    let key = ServiceKey {
        service_id: entry.service_id,
        instance_id: entry.instance_id,
        major_version: entry.major_version,
    };

    if let Some((_key, service)) = state.discovered.remove(&key) {
        tracing::debug!(
            "Service {:04x}:{:04x} v{} stopped offering",
            entry.service_id,
            entry.instance_id,
            entry.major_version
        );

        // Close any client subscriptions for this service
        // When the service goes away, subscription channels should close
        // so that subscription.next() returns None
        state.subscriptions.remove(&key);

        let offered_tcp_endpoint = match service.offered_endpoints {
            OfferedEndpoints::TcpOnly(tcp) => Some(tcp),
            OfferedEndpoints::UdpOnly(_) => None,
            OfferedEndpoints::Both { tcp, .. } => Some(tcp),
        };

        // Queue TCP cleanup if this service had a TCP endpoint
        // Per feat_req_someipsd_872: TCP connections should be reset when service stops
        // A pooled connection is keyed by the remote endpoint, so it is shared with every
        // other service offered on the same server TCP port (feat_req_someip_644). Only
        // reset it once no remaining discovered service uses that endpoint.
        if let Some(tcp_endpoint) = offered_tcp_endpoint
            && !is_tcp_endpoint_in_use(state, tcp_endpoint)
        {
            let peer_ip = tcp_endpoint.ip();
            let client_port = tcp_endpoint.port();

            tracing::debug!(
                "Queuing TCP cleanup for stopped service {:04x}:{:04x} at {}:{}",
                entry.service_id,
                entry.instance_id,
                peer_ip,
                client_port,
            );

            actions.push(Action::ResetPeerTcpConnections {
                peer: *peer_ip,
                server_ports: Vec::new(), // We're the client, not the server
                client_endpoints: vec![tcp_endpoint],
            });
        }

        // Emit SD event to monitors
        actions.push(Action::EmitSdEvent {
            event: crate::SdEvent::ServiceUnavailable {
                service_id: entry.service_id,
                instance_id: entry.instance_id,
            },
        });
    }
}

/// Whether any discovered service still offers `tcp_endpoint`, i.e. the pooled TCP
/// connection to that endpoint is still shared with a live service.
fn is_tcp_endpoint_in_use(state: &RuntimeState, tcp_endpoint: SocketAddrV4) -> bool {
    state.discovered.iter().any(|service| {
        matches!(
            service.offered_endpoints,
            OfferedEndpoints::TcpOnly(tcp) | OfferedEndpoints::Both { tcp, .. } if tcp == tcp_endpoint
        )
    })
}

/// Handle a `FindService` request (we may need to respond with an offer)
///
/// Responses are queued for time-based clustering to prevent session ID collisions
/// when multiple `FindService` requests arrive close together.
pub fn handle_find_request(entry: &SdEntry, from: SocketAddrV4, state: &mut RuntimeState) {
    // Collect responses first to avoid borrowing issues
    let responses: Vec<SdMessage> = state
        .offered
        .iter()
        .filter(|(_, offered)| offered.is_announcing)
        .filter(|(key, _)| {
            entry.service_id == key.service_id
                && (entry.instance_id == 0xFFFF || entry.instance_id == key.instance_id)
        })
        .map(|(key, offered)| {
            build_offer_message(
                *key,
                offered,
                state.sd_flags(true),
                state.config.offer_ttl,
                state.config.unicast_ip(),
            )
        })
        .collect();

    // Queue all responses for time-based clustering
    for response in responses {
        state.queue_unicast_sd(response, from);
    }
}

/// Handle a `SubscribeEventgroup` request
///
/// Per `feat_req_someipsd_1144`: If options are in conflict, respond negatively (NACK)
/// Per `feat_req_someipsd_1137`: Respond with `SubscribeEventgroupNack` for invalid subscribe
///
/// ACKs and NACKs are queued for time-based clustering to prevent session ID collisions.
pub fn handle_subscribe_request(
    entry: &SdEntry,
    sd_message: &SdMessage,
    from: SocketAddrV4,
    state: &mut RuntimeState,
) {
    let key = ServiceKey {
        service_id: entry.service_id,
        instance_id: entry.instance_id,
        major_version: entry.major_version,
    };

    // Get client's endpoint options from the SD message
    // Per feat_req_someipsd_814: Use endpoint option address as provided
    let client_udp_endpoint = sd_message.get_udp_endpoint(entry);
    let client_tcp_endpoint = sd_message.get_tcp_endpoint(entry);

    // Validate that endpoint options contain valid, routable IP addresses
    // Reject unspecified (0.0.0.0) addresses - clients must configure their actual IP
    if let Some(ep) = client_udp_endpoint
        && ep.ip().is_unspecified()
    {
        tracing::warn!(
            "Rejecting subscription for {:04x}:{:04x} eventgroup {:04x} from {}: \
             endpoint option has unspecified IP address (0.0.0.0)",
            entry.service_id,
            entry.instance_id,
            entry.eventgroup_id,
            from
        );

        let mut nack = SdMessage::new(state.sd_flags(true));
        nack.add_entry(SdEntry::subscribe_eventgroup_nack(
            entry.service_id,
            entry.instance_id,
            entry.major_version,
            entry.eventgroup_id,
            entry.counter,
        ));

        state.queue_unicast_sd(nack, from);
        return;
    }
    if let Some(ep) = client_tcp_endpoint
        && ep.ip().is_unspecified()
    {
        tracing::warn!(
            "Rejecting subscription for {:04x}:{:04x} eventgroup {:04x} from {}: \
             endpoint option has unspecified IP address (0.0.0.0)",
            entry.service_id,
            entry.instance_id,
            entry.eventgroup_id,
            from
        );

        let mut nack = SdMessage::new(state.sd_flags(true));
        nack.add_entry(SdEntry::subscribe_eventgroup_nack(
            entry.service_id,
            entry.instance_id,
            entry.major_version,
            entry.eventgroup_id,
            entry.counter,
        ));

        state.queue_unicast_sd(nack, from);
        return;
    }

    if let Some(offered) = state.offered.get(&key) {
        // Check transport compatibility per feat_req_someipsd_1144
        // Server offers UDP and/or TCP. Client requests UDP and/or TCP endpoint.
        let Some((client_endpoint, transport)) = offered
            .udp
            .as_ref()
            .and_then(|_| client_udp_endpoint.map(|ep| (ep, crate::config::Transport::Udp)))
            .or_else(|| {
                offered
                    .tcp
                    .as_ref()
                    .and_then(|_| client_tcp_endpoint.map(|ep| (ep, crate::config::Transport::Tcp)))
            })
        else {
            // Transport mismatch - send NACK
            tracing::warn!(
                "Rejecting subscription for {:04x}:{:04x} eventgroup {:04x} from {}: \
                 transport mismatch (server offers UDP={}, TCP={}; client wants UDP={}, TCP={})",
                entry.service_id,
                entry.instance_id,
                entry.eventgroup_id,
                from,
                offered.udp.is_some(),
                offered.tcp.is_some(),
                client_udp_endpoint.is_some(),
                client_tcp_endpoint.is_some()
            );

            let mut nack = SdMessage::new(state.sd_flags(true));
            nack.add_entry(SdEntry::subscribe_eventgroup_nack(
                entry.service_id,
                entry.instance_id,
                entry.major_version,
                entry.eventgroup_id,
                entry.counter,
            ));

            state.queue_unicast_sd(nack, from);
            return;
        };

        // Track the subscriber - use the endpoint from the option for event delivery
        // Calculate expiration based on client's TTL from the Subscribe message
        // Per feat_req_someipsd_431: TTL=0xFFFFFF means "until next reboot" (infinite)
        let expires_at = if entry.ttl == SD_TTL_INFINITE {
            None // Infinite TTL - never expires
        } else {
            let ttl_duration = Duration::from_secs(u64::from(entry.ttl));
            Some(Instant::now() + ttl_duration)
        };

        let sub_key = SubscriberKey {
            service_id: entry.service_id,
            instance_id: entry.instance_id,
            major_version: entry.major_version,
            eventgroup_id: entry.eventgroup_id,
        };

        // Check if this client already has a subscription - if so, update the expiration
        let is_new_subscription = state
            .server_subscribers
            .get(&sub_key)
            .is_none_or(|subs| !subs.iter().any(|s| s.endpoint == client_endpoint));

        // Only notify the application of NEW subscriptions, not renewals
        // This prevents spurious ServiceEvent::Subscribe for offer-triggered renewals.
        // Subscriptions are auto-accepted and the protocol-level subscriber list is
        // authoritative: publish-only servers never drain `ServiceOffering::next()`,
        // so a lost notification is logged but never turns into a NACK.
        if is_new_subscription {
            match offered
                .requests_tx
                .try_send(super::command::ServiceRequest::Subscribe {
                    eventgroup_id: entry.eventgroup_id,
                    client: client_endpoint,
                    transport,
                }) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => tracing::warn!(
                    "Dropping subscribe notification for {:04x}:{:04x} eventgroup {:04x} from {}: \
                     application request channel full (subscription still accepted)",
                    entry.service_id,
                    entry.instance_id,
                    entry.eventgroup_id,
                    client_endpoint
                ),
                Err(TrySendError::Closed(_)) => tracing::debug!(
                    "Dropping subscribe notification for {:04x}:{:04x} eventgroup {:04x} from {}: \
                     application request channel closed (subscription still accepted)",
                    entry.service_id,
                    entry.instance_id,
                    entry.eventgroup_id,
                    client_endpoint
                ),
            }
        }

        let subscribers = state.server_subscribers.entry(sub_key).or_default();

        if let Some(existing) = subscribers
            .iter_mut()
            .find(|s| s.endpoint == client_endpoint)
        {
            // Renew: update expiration time (and possibly transport)
            existing.expires_at = expires_at;
            existing.transport = transport;
            tracing::debug!(
                "Renewed subscription for {:04x}:{:04x} eventgroup {:04x} from {} via {:?} (TTL={}s)",
                entry.service_id,
                entry.instance_id,
                entry.eventgroup_id,
                client_endpoint,
                transport,
                entry.ttl
            );
        } else {
            // New subscription
            subscribers.push(ServerSubscription {
                endpoint: client_endpoint,
                transport,
                expires_at,
            });
            tracing::debug!(
                "New subscription for {:04x}:{:04x} eventgroup {:04x} from {} via {:?} (TTL={}s)",
                entry.service_id,
                entry.instance_id,
                entry.eventgroup_id,
                client_endpoint,
                transport,
                entry.ttl
            );
        }

        let mut ack = SdMessage::new(state.sd_flags(true));
        // Per feat_req_someipsd_614: TTL shall be the same as in the SubscribeEventgroup
        ack.add_entry(SdEntry::subscribe_eventgroup_ack(
            entry.service_id,
            entry.instance_id,
            entry.major_version,
            entry.eventgroup_id,
            entry.ttl, // Echo client's TTL per spec
            entry.counter,
        ));

        // Queue ACK for time-based clustering
        state.queue_unicast_sd(ack, from);
    } else {
        tracing::warn!(
            "Received SubscribeEventgroup for unknown service {:04x}:{:04x} v{} eventgroup {:04x} from {}",
            entry.service_id,
            entry.instance_id,
            entry.major_version,
            entry.eventgroup_id,
            from
        );

        let mut nack = SdMessage::new(state.sd_flags(true));
        nack.add_entry(SdEntry::subscribe_eventgroup_nack(
            entry.service_id,
            entry.instance_id,
            entry.major_version,
            entry.eventgroup_id,
            entry.counter,
        ));

        state.queue_unicast_sd(nack, from);
    }
}

/// Handle a `StopSubscribeEventgroup` request
pub fn handle_unsubscribe_request(
    entry: &SdEntry,
    sd_message: &SdMessage,
    from: SocketAddrV4,
    state: &mut RuntimeState,
) {
    tracing::debug!(
        "Received StopSubscribe for {:04x}:{:04x} eventgroup {:04x} from {}",
        entry.service_id,
        entry.instance_id,
        entry.eventgroup_id,
        from
    );

    let key = ServiceKey {
        service_id: entry.service_id,
        instance_id: entry.instance_id,
        major_version: entry.major_version,
    };

    if let Some(offered) = state.offered.get(&key) {
        // Per feat_req_someipsd_814: Use endpoint option address as provided
        let client_udp_endpoint = sd_message.get_udp_endpoint(entry);
        let client_tcp_endpoint = sd_message.get_tcp_endpoint(entry);

        // Validate that endpoint options contain valid, routable IP addresses
        // Reject unspecified (0.0.0.0) addresses
        if let Some(ep) = client_udp_endpoint
            && ep.ip().is_unspecified()
        {
            tracing::warn!(
                "Rejecting unsubscribe for {:04x}:{:04x} eventgroup {:04x} from {}: \
                 endpoint option has unspecified IP address (0.0.0.0)",
                entry.service_id,
                entry.instance_id,
                entry.eventgroup_id,
                from
            );
            return;
        }
        if let Some(ep) = client_tcp_endpoint
            && ep.ip().is_unspecified()
        {
            tracing::warn!(
                "Rejecting unsubscribe for {:04x}:{:04x} eventgroup {:04x} from {}: \
                 endpoint option has unspecified IP address (0.0.0.0)",
                entry.service_id,
                entry.instance_id,
                entry.eventgroup_id,
                from
            );
            return;
        }

        let Some((client_endpoint, transport)) = offered
            .udp
            .as_ref()
            .and_then(|_| client_udp_endpoint.map(|ep| (ep, crate::config::Transport::Udp)))
            .or_else(|| {
                offered
                    .tcp
                    .as_ref()
                    .and_then(|_| client_tcp_endpoint.map(|ep| (ep, crate::config::Transport::Tcp)))
            })
        else {
            // Transport mismatch - send NACK
            tracing::warn!(
                "Rejecting subscription for {:04x}:{:04x} eventgroup {:04x} from {}: \
                    transport mismatch (server offers UDP={}, TCP={}; client wants UDP={}, TCP={})",
                entry.service_id,
                entry.instance_id,
                entry.eventgroup_id,
                from,
                offered.udp.is_some(),
                offered.tcp.is_some(),
                client_udp_endpoint.is_some(),
                client_tcp_endpoint.is_some()
            );
            return;
        };

        // StopSubscribe has no negative acknowledgement: the subscriber is removed
        // regardless, but a lost application notification must not go unnoticed.
        match offered
            .requests_tx
            .try_send(super::command::ServiceRequest::Unsubscribe {
                eventgroup_id: entry.eventgroup_id,
                client: client_endpoint,
                transport,
            }) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => tracing::warn!(
                "Dropping unsubscribe notification for {:04x}:{:04x} eventgroup {:04x} from {}: \
                 application request channel full",
                entry.service_id,
                entry.instance_id,
                entry.eventgroup_id,
                client_endpoint
            ),
            Err(TrySendError::Closed(_)) => tracing::debug!(
                "Dropping unsubscribe notification for {:04x}:{:04x} eventgroup {:04x} from {}: \
                 application request channel closed",
                entry.service_id,
                entry.instance_id,
                entry.eventgroup_id,
                client_endpoint
            ),
        }

        // Remove the subscriber
        let sub_key = SubscriberKey {
            service_id: entry.service_id,
            instance_id: entry.instance_id,
            major_version: entry.major_version,
            eventgroup_id: entry.eventgroup_id,
        };
        if let Some(subscribers) = state.server_subscribers.get_mut(&sub_key) {
            // Remove the subscriber with matching endpoint
            subscribers.retain(|sub| sub.endpoint != client_endpoint);
        }
    } else {
        tracing::warn!(
            "Received Unsubscribe for unknown service {:04x}:{:04x} eventgroup {:04x} from {}",
            entry.service_id,
            entry.instance_id,
            entry.eventgroup_id,
            from
        );
    }
}

/// Handle a `SubscribeEventgroupAck`
pub fn handle_subscribe_ack(entry: &SdEntry, state: &mut RuntimeState) {
    tracing::debug!(
        "Subscription acknowledged for {:04x}:{:04x} eventgroup {:04x}",
        entry.service_id,
        entry.instance_id,
        entry.eventgroup_id
    );

    // Get pending subscriptions for this eventgroup
    let pending_key = PendingSubscriptionKey {
        service_id: entry.service_id,
        instance_id: entry.instance_id,
        major_version: entry.major_version,
        eventgroup_id: entry.eventgroup_id,
    };

    if let Some(pending_list) = state.pending_subscriptions.remove(&pending_key) {
        for pending in pending_list {
            // Check if this is part of a multi-eventgroup subscription
            let multi_key = MultiEventgroupSubscriptionKey {
                service_id: entry.service_id,
                instance_id: entry.instance_id,
                major_version: entry.major_version,
                subscription_id: pending.subscription_id,
            };

            if let Some(multi_sub) = state.multi_eventgroup_subscriptions.get_mut(&multi_key) {
                // Mark this eventgroup as ACKed
                multi_sub.acked_eventgroups.insert(entry.eventgroup_id);

                // Check if ALL eventgroups in this subscription are now ACKed
                let all_acked = multi_sub
                    .eventgroup_ids
                    .iter()
                    .all(|eg| multi_sub.acked_eventgroups.contains(eg));

                if all_acked {
                    // Remove from multi_eventgroup_subscriptions and send success
                    if let Some(completed) = state.multi_eventgroup_subscriptions.remove(&multi_key)
                        && let Some(response) = completed.response
                    {
                        let _ = response.send(Ok(pending.subscription_id));
                    }
                }
                // If not all ACKed yet, wait for more ACKs
            } else if let Some(response) = pending.response {
                // Single-eventgroup subscription - respond immediately
                let _ = response.send(Ok(pending.subscription_id));
            }
        }
    }
}

/// Handle a `SubscribeEventgroupNack`
pub fn handle_subscribe_nack(entry: &SdEntry, state: &mut RuntimeState) {
    let key = ServiceKey {
        service_id: entry.service_id,
        instance_id: entry.instance_id,
        major_version: entry.major_version,
    };

    tracing::debug!(
        "Subscription rejected for {:04x}:{:04x} v{} eventgroup {:04x}",
        entry.service_id,
        entry.instance_id,
        entry.major_version,
        entry.eventgroup_id
    );

    // Get pending subscriptions for this eventgroup
    let pending_key = PendingSubscriptionKey {
        service_id: entry.service_id,
        instance_id: entry.instance_id,
        major_version: entry.major_version,
        eventgroup_id: entry.eventgroup_id,
    };

    if let Some(pending_list) = state.pending_subscriptions.remove(&pending_key) {
        for pending in pending_list {
            // Check if this is part of a multi-eventgroup subscription
            let multi_key = MultiEventgroupSubscriptionKey {
                service_id: entry.service_id,
                instance_id: entry.instance_id,
                major_version: entry.major_version,
                subscription_id: pending.subscription_id,
            };

            if let Some(multi_sub) = state.multi_eventgroup_subscriptions.remove(&multi_key) {
                // NACK received - fail the entire multi-eventgroup subscription immediately
                if let Some(response) = multi_sub.response {
                    let _ = response.send(Err(crate::error::Error::SubscriptionRejected));
                }

                // Clean up any eventgroups that were already added to subscriptions
                if let Some(subs) = state.subscriptions.get_mut(&key) {
                    subs.retain(|s| s.subscription_id != pending.subscription_id);
                }

                // Remove remaining pending subscriptions for other eventgroups of this subscription
                for &eg_id in &multi_sub.eventgroup_ids {
                    if eg_id != entry.eventgroup_id {
                        let other_pending_key = PendingSubscriptionKey {
                            service_id: entry.service_id,
                            instance_id: entry.instance_id,
                            major_version: entry.major_version,
                            eventgroup_id: eg_id,
                        };
                        if let Some(other_pending_list) =
                            state.pending_subscriptions.get_mut(&other_pending_key)
                        {
                            other_pending_list
                                .retain(|p| p.subscription_id != pending.subscription_id);
                        }
                    }
                }
            } else if let Some(response) = pending.response {
                // Single-eventgroup subscription - respond with error
                let _ = response.send(Err(crate::error::Error::SubscriptionRejected));
            }
        }
    }

    // Also remove the client subscriptions for this eventgroup if they were added
    if let Some(subs) = state.subscriptions.get_mut(&key) {
        subs.retain(|s| s.eventgroup_id != entry.eventgroup_id);
    }
}

// ============================================================================
// SD MESSAGE BUILDING
// ============================================================================

/// Build an `OfferService` SD message for the given offered service.
///
/// This advertises all configured endpoints (TCP and/or UDP) in the SD message.
/// `unicast_ip` overrides the IP from the stored endpoints so peers know
/// the routable address to use.
pub fn build_offer_message(
    key: ServiceKey,
    offered: &OfferedService,
    sd_flags: u8,
    ttl: u32,
    unicast_ip: Ipv4Addr,
) -> SdMessage {
    let mut msg = SdMessage::new(sd_flags);
    let mut option_indices = Vec::new();

    // Add UDP endpoint option if present
    if let Some(udp) = &offered.udp {
        let opt_idx = msg.add_option(SdOption::Ipv4Endpoint {
            addr: unicast_ip,
            port: udp.endpoint.port(),
            protocol: L4Protocol::Udp,
        });
        option_indices.push(opt_idx);
    }

    // Add TCP endpoint option if present
    if let Some(tcp) = &offered.tcp {
        let opt_idx = msg.add_option(SdOption::Ipv4Endpoint {
            addr: unicast_ip,
            port: tcp.endpoint.port(),
            protocol: L4Protocol::Tcp,
        });
        option_indices.push(opt_idx);
    }

    let first_opt_idx = option_indices.first().copied().unwrap_or(0);
    let num_options = option_indices.len() as u8;

    msg.add_entry(SdEntry::offer_service(
        key.service_id,
        key.instance_id,
        offered.major_version,
        offered.minor_version,
        ttl,
        first_opt_idx,
        num_options,
    ));
    msg
}

/// Build a `StopOfferService` SD message
pub fn build_stop_offer_message(
    key: ServiceKey,
    offered: &OfferedService,
    sd_flags: u8,
) -> SdMessage {
    let mut msg = SdMessage::new(sd_flags);
    msg.add_entry(SdEntry::stop_offer_service(
        key.service_id,
        key.instance_id,
        offered.major_version,
        offered.minor_version,
    ));
    msg
}

/// Build a `FindService` SD message
pub fn build_find_message(
    service_id: u16,
    instance_id: u16,
    major_version: u8,
    sd_flags: u8,
    ttl: u32,
) -> SdMessage {
    let mut msg = SdMessage::new(sd_flags);
    msg.add_entry(SdEntry::find_service(
        service_id,
        instance_id,
        major_version,
        0xFFFF_FFFF, // Minor version is always ANY on wire per spec
        ttl,
    ));
    msg
}

/// Build a `SubscribeEventgroup` SD message
pub fn build_subscribe_message(
    service_id: u16,
    instance_id: u16,
    major_version: u8,
    eventgroup_id: u16,
    local_endpoint: SocketAddrV4,
    client_rpc_port: u16,
    sd_flags: u8,
    ttl: u32,
    transport: Transport,
) -> SdMessage {
    build_subscribe_message_multi(
        service_id,
        instance_id,
        major_version,
        &[eventgroup_id],
        local_endpoint,
        client_rpc_port,
        sd_flags,
        ttl,
        transport,
    )
}

/// Build a Subscribe SD message with multiple eventgroups
///
/// Clusters multiple `SubscribeEventgroup` entries into ONE SD message
/// to prevent duplicate session IDs and reboot detection issues.
pub fn build_subscribe_message_multi(
    service_id: u16,
    instance_id: u16,
    major_version: u8,
    eventgroup_ids: &[u16],
    local_endpoint: SocketAddrV4,
    client_rpc_port: u16,
    sd_flags: u8,
    ttl: u32,
    transport: Transport,
) -> SdMessage {
    let protocol = match transport {
        Transport::Tcp => L4Protocol::Tcp,
        Transport::Udp => L4Protocol::Udp,
    };

    let mut msg = SdMessage::new(sd_flags);
    let opt_idx = msg.add_option(SdOption::Ipv4Endpoint {
        addr: *local_endpoint.ip(),
        port: client_rpc_port,
        protocol,
    });

    // Add one SubscribeEventgroup entry per eventgroup, all sharing the same endpoint option
    for &eventgroup_id in eventgroup_ids {
        let mut entry = SdEntry::subscribe_eventgroup(
            service_id,
            instance_id,
            major_version,
            eventgroup_id,
            ttl,
            0,
        );
        entry.index_1st_option = opt_idx;
        entry.num_options_1 = 1;
        msg.add_entry(entry);
    }
    msg
}

/// Build an Unsubscribe (`StopSubscribeEventgroup`) SD message
pub fn build_unsubscribe_message(
    service_id: u16,
    instance_id: u16,
    major_version: u8,
    eventgroup_id: u16,
    local_endpoint: SocketAddrV4,
    client_rpc_port: u16,
    sd_flags: u8,
    transport: Transport,
) -> SdMessage {
    build_unsubscribe_message_multi(
        service_id,
        instance_id,
        major_version,
        &[eventgroup_id],
        local_endpoint,
        client_rpc_port,
        sd_flags,
        transport,
    )
}

/// Build an Unsubscribe SD message with multiple eventgroups
///
/// Clusters multiple `StopSubscribeEventgroup` entries into ONE SD message
/// to prevent duplicate session IDs and reboot detection issues.
pub fn build_unsubscribe_message_multi(
    service_id: u16,
    instance_id: u16,
    major_version: u8,
    eventgroup_ids: &[u16],
    local_endpoint: SocketAddrV4,
    client_rpc_port: u16,
    sd_flags: u8,
    transport: Transport,
) -> SdMessage {
    let protocol = match transport {
        Transport::Tcp => L4Protocol::Tcp,
        Transport::Udp => L4Protocol::Udp,
    };

    let mut msg = SdMessage::new(sd_flags);
    // Include the same endpoint option as in Subscribe so server knows which subscriber to remove
    let opt_idx = msg.add_option(SdOption::Ipv4Endpoint {
        addr: *local_endpoint.ip(),
        port: client_rpc_port,
        protocol,
    });

    // Add one StopSubscribeEventgroup entry per eventgroup, all sharing the same endpoint option
    for &eventgroup_id in eventgroup_ids {
        let mut entry = SdEntry::subscribe_eventgroup(
            service_id,
            instance_id,
            major_version,
            eventgroup_id,
            0, // TTL=0 indicates unsubscribe
            0,
        );
        entry.index_1st_option = opt_idx;
        entry.num_options_1 = 1;
        msg.add_entry(entry);
    }
    msg
}
