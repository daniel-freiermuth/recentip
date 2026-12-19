//! # Server-Side Handlers (Internal)
//!
//! This module contains handlers for server-side SOME/IP operations.
//! It is `pub(crate)` — internal to the library.
//!
//! ## Responsibilities
//!
//! | Handler | Command | Purpose |
//! |---------|---------|----------|
//! | `handle_offer_command` | `Offer` | Create sockets, start offering service |
//! | `handle_bind_command` | `Bind` | Create sockets without SD announcement |
//! | `handle_notify` | `Notify` | Send event to all subscribers |
//! | `handle_start_announcing` | `StartAnnouncing` | Begin SD offers for bound service |
//! | `handle_stop_announcing` | `StopAnnouncing` | Stop SD offers, keep socket |
//! | `handle_incoming_request` | — | Process RPC request from client |
//!
//! ## Socket Management
//!
//! When a service is offered/bound:
//! 1. A dedicated RPC socket is created (UDP or TCP listener)
//! 2. The socket's sender is stored in `OfferedService`
//! 3. Incoming messages are forwarded to the runtime via channels
//!
//! ## Request/Response Flow
//!
//! ```text
//! Client sends RPC request
//!        │
//!        ▼
//! Server's RPC socket receives
//!        │
//!        ▼
//! SomeIp forwards to handle_incoming_request()
//!        │
//!        ▼
//! Creates ServiceEvent, sends to ServiceOffering's channel
//!        │
//!        ▼
//! User processes, calls responder.reply()
//!        │
//!        ▼
//! Responder sends result via oneshot to runtime
//!        │
//!        ▼
//! SomeIp sends response via OfferedService's RPC socket
//! ```
//!
//! ## Contributor Notes
//!
//! - `handle_offer_command` and `handle_bind_command` are async (create sockets)
//! - Other handlers are sync and return `Vec<Action>`
//! - Server responses must use the same transport as the request

use std::net::SocketAddrV4;
use std::time::Duration;

use bytes::Bytes;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use super::command::ServerReply;
use super::sd::{Action, build_stop_offer_message};
use super::state::{
    OfferedService, PendingServerResponse, RpcMessage, RpcSendMessage, RpcTransportSender,
    RuntimeState, ServerUdpRpcSocket, ServiceKey, SubscriberKey, TcpRpc, UdpRpc,
};
use crate::config::RuntimeConfig;
use crate::error::{Error, Result};
use crate::handles::{Responder, ServiceEvent};
use crate::net::{TcpListener, TcpStream, UdpSocket};
use crate::tcp::{ServerTcpMessage, TcpServer, ensure_fits_tcp_message};
use crate::wire::{ClientId, Header, MessageIds, MessageType, SessionId};
use crate::{ClientInfo, EventId, InstanceId, MethodId, ReturnCode, ServiceId};

// ============================================================================
// ASYNC COMMAND HANDLERS (NEED SOCKET CREATION)
// ============================================================================

/// Handle `Command::Offer` which requires async socket creation
pub async fn handle_offer_command<U: UdpSocket, T: TcpStream, L: TcpListener<Stream = T>>(
    service_id: ServiceId,
    instance_id: InstanceId,
    major_version: u8,
    minor_version: u32,
    offer_config: crate::config::OfferConfig,
    response: oneshot::Sender<Result<mpsc::Receiver<ServiceEvent>>>,
    config: &RuntimeConfig,
    state: &mut RuntimeState,
    rpc_tx: &mpsc::Sender<RpcMessage>,
    tcp_rpc_tx: &mpsc::Sender<ServerTcpMessage>,
) {
    let key = ServiceKey::new(service_id, instance_id, major_version);

    // Create channel for service requests
    let (requests_tx, requests_rx) = mpsc::channel(64);

    // Track the sockets this offer is reachable on
    let mut udp: Option<UdpRpc> = None;
    let mut tcp: Option<TcpRpc> = None;

    // Port selection for this instance.
    //
    // Each instance of the SAME service_id MUST use a different port: the SOME/IP
    // RPC header carries `service_id` but has no `instance_id` field. If two
    // instances shared a port the server could not route an incoming request to
    // the correct instance. The port is the only instance discriminator at the
    // RPC layer (instance_id lives in SD only).
    //
    // Instances of DIFFERENT service_ids CAN share one socket; the service_id
    // in the header is enough to route those unambiguously. `handle_offer_command`
    // checks for a shareable socket before binding a fresh one (see below).
    //
    // For auto-port (configured port == 0), `state.next_server_rpc_port` provides
    // the starting candidate. The counter advances by 1 on every successful
    // auto-port bind AND on every `AddrInUse` skip, so it is strictly monotonically
    // increasing: neither StopOffer + re-offer nor ports pre-occupied by other
    // processes can cause a collision with a still-running service.
    //
    // The scan covers the unprivileged port space (FIRST_AUTO_PORT..=u16::MAX),
    // failing only if every port in that range is occupied.

    // Create UDP transport if configured
    if let Some(port) = offer_config.udp_port {
        // Try to reuse an existing socket from a service with a DIFFERENT service_id.
        // For auto-port (port == 0) any existing socket qualifies; for an explicit port
        // only a socket already bound to that exact port qualifies.
        // The RPC header's service_id field is sufficient for routing so sharing is safe.
        udp = find_shareable_udp_socket(state, service_id, port);

        if udp.is_none() {
            if port == 0 {
                // Auto-port: scan forward with wrap-around through the
                // unprivileged port space, visiting each candidate exactly
                // once. Wraps u16::MAX → FIRST_AUTO_PORT so privileged/
                // well-known ports are never auto-assigned.
                let mut bound = false;
                for candidate in auto_port_scan(state.next_server_rpc_port) {
                    let next = next_auto_port(candidate);
                    let rpc_addr = SocketAddrV4::new(*state.local_endpoint.ip(), candidate);
                    match U::bind(rpc_addr).await {
                        Ok(rpc_socket) => {
                            match spawn_rpc_socket_task(state, rpc_socket, rpc_tx.clone()) {
                                Ok((endpoint, rpc_send_tx)) => {
                                    udp = Some(UdpRpc {
                                        endpoint,
                                        sender: RpcTransportSender::Udp(rpc_send_tx),
                                    });
                                    state.next_server_rpc_port = next;
                                }
                                Err(e) => {
                                    tracing::error!(
                                        "Failed to get local address for UDP RPC: {}",
                                        e
                                    );
                                    let _ = response.send(Err(Error::Io(e)));
                                    return;
                                }
                            }
                            bound = true;
                            break;
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                            tracing::debug!("UDP RPC auto-port {candidate}: in use, scanning next");
                            state.next_server_rpc_port = next;
                        }
                        Err(e) => {
                            tracing::error!("Failed to bind UDP RPC on {}: {}", rpc_addr, e);
                            let _ = response.send(Err(Error::Io(e)));
                            return;
                        }
                    }
                }
                if !bound {
                    let _ = response.send(Err(Error::Io(std::io::Error::new(
                        std::io::ErrorKind::AddrInUse,
                        "no free UDP RPC port found (entire port space exhausted)",
                    ))));
                    return;
                }
            } else if let Some((endpoint, rpc_send_tx)) = reclaim_udp_rpc_socket(state, port).await
            {
                // A stopped offering's socket on this port is still open: take it over.
                udp = Some(UdpRpc {
                    endpoint,
                    sender: RpcTransportSender::Udp(rpc_send_tx),
                });
            } else {
                // Explicit port: single attempt, no retry.
                let rpc_addr = SocketAddrV4::new(*state.local_endpoint.ip(), port);
                match U::bind(rpc_addr).await {
                    Ok(rpc_socket) => {
                        match spawn_rpc_socket_task(state, rpc_socket, rpc_tx.clone()) {
                            Ok((endpoint, rpc_send_tx)) => {
                                udp = Some(UdpRpc {
                                    endpoint,
                                    sender: RpcTransportSender::Udp(rpc_send_tx),
                                });
                            }
                            Err(e) => {
                                tracing::error!("Failed to get local address for UDP RPC: {}", e);
                                let _ = response.send(Err(Error::Io(e)));
                                return;
                            }
                        }
                    }
                    Err(e) => {
                        tracing::error!("Failed to bind UDP RPC on {}: {}", rpc_addr, e);
                        let _ = response.send(Err(Error::Io(e)));
                        return;
                    }
                }
            }
        }
    }

    // Create TCP transport if configured
    if let Some(port) = offer_config.tcp_port {
        if port == 0 {
            // Auto-port: one pass with wrap-around (see UDP above).
            let mut bound = false;
            for candidate in auto_port_scan(state.next_server_rpc_port) {
                let next = next_auto_port(candidate);
                let rpc_addr = SocketAddrV4::new(*state.local_endpoint.ip(), candidate);
                match L::bind(rpc_addr).await {
                    Ok(listener) => {
                        match TcpServer::<T>::spawn(
                            listener,
                            tcp_rpc_tx.clone(),
                            config.magic_cookies,
                            config.tcp_keepalive_server.clone(),
                        ) {
                            Ok(tcp_server) => {
                                tcp = Some(TcpRpc {
                                    endpoint: tcp_server.local_addr,
                                    sender: RpcTransportSender::Tcp(tcp_server.send_tx),
                                    close_peer_tx: tcp_server.close_peer_tx,
                                });
                                state.next_server_rpc_port = next;
                            }
                            Err(e) => {
                                tracing::error!(
                                    "Failed to create TCP server on {}: {}",
                                    rpc_addr,
                                    e
                                );
                                let _ = response.send(Err(Error::Io(e)));
                                return;
                            }
                        }
                        bound = true;
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                        tracing::debug!("TCP RPC auto-port {candidate}: in use, scanning next");
                        state.next_server_rpc_port = next;
                    }
                    Err(e) => {
                        tracing::error!("Failed to bind TCP listener on {}: {}", rpc_addr, e);
                        let _ = response.send(Err(Error::Io(e)));
                        return;
                    }
                }
            }
            if !bound {
                let _ = response.send(Err(Error::Io(std::io::Error::new(
                    std::io::ErrorKind::AddrInUse,
                    "no free TCP RPC port found (entire port space exhausted)",
                ))));
                return;
            }
        } else {
            // Explicit port: try to reuse an existing socket first (same rule as UDP —
            // different service_ids may share one listener), then bind fresh.
            tcp = find_shareable_tcp_socket(state, service_id, port);

            if tcp.is_none() {
                let rpc_addr = SocketAddrV4::new(*state.local_endpoint.ip(), port);
                match L::bind(rpc_addr).await {
                    Ok(listener) => {
                        match TcpServer::<T>::spawn(
                            listener,
                            tcp_rpc_tx.clone(),
                            config.magic_cookies,
                            config.tcp_keepalive_server.clone(),
                        ) {
                            Ok(tcp_server) => {
                                tcp = Some(TcpRpc {
                                    endpoint: tcp_server.local_addr,
                                    sender: RpcTransportSender::Tcp(tcp_server.send_tx),
                                    close_peer_tx: tcp_server.close_peer_tx,
                                });
                            }
                            Err(e) => {
                                tracing::error!(
                                    "Failed to create TCP server on {}: {}",
                                    rpc_addr,
                                    e
                                );
                                let _ = response.send(Err(Error::Io(e)));
                                return;
                            }
                        }
                    }
                    Err(e) => {
                        tracing::error!("Failed to bind TCP listener on {}: {}", rpc_addr, e);
                        let _ = response.send(Err(Error::Io(e)));
                        return;
                    }
                }
            }
        }
    }

    // Ensure at least one transport was created
    if udp.is_none() && tcp.is_none() {
        tracing::error!("No transport configured for offer");
        let _ = response.send(Err(Error::Config(crate::error::ConfigError::new(
            "No transport configured",
        ))));
        return;
    }

    // Store the offered service
    state.offered.insert(
        key,
        OfferedService {
            minor_version,
            requests_tx,
            last_offer: Instant::now(),
            udp,
            tcp,
            method_config: offer_config.method_config,
            is_announcing: true, // Offer immediately announces
        },
    );

    // Queue this offer for time-based clustered sending (within ~50ms)
    // This prevents multiple session IDs when starting multiple services quickly
    state.pending_initial_offers.push(key);
    if state.pending_offers_deadline.is_none() {
        // Set deadline for first pending offer - but only if it won't be too close to periodic cycle
        const MIN_SD_MSG_DISTANCE: Duration = Duration::from_millis(150);

        let proposed_deadline = Instant::now() + MIN_SD_MSG_DISTANCE;

        // Check if proposed deadline would be too close to the next (or last) periodic cycle
        let should_set_deadline = state.last_periodic_cycle.is_some_and(|last_cycle| {
            let cycle_interval = Duration::from_millis(state.config.cyclic_offer_delay);
            let next_cycle = last_cycle + cycle_interval;

            proposed_deadline + MIN_SD_MSG_DISTANCE < next_cycle
        });

        if should_set_deadline {
            state.pending_offers_deadline = Some(proposed_deadline);
            tracing::debug!(
                "[OFFER] {:#?} Queued initial offer for {}:{:04X} v{} (will flush clustered within {:#?})",
                tokio::time::Instant::now(),
                key.service_id,
                key.instance_id,
                major_version,
                MIN_SD_MSG_DISTANCE
            );
        } else {
            tracing::debug!(
                "[{:?}] [OFFER] Queued initial offer for {}:{:04X} v{} (will flush at next periodic cycle)",
                tokio::time::Instant::now(),
                key.service_id,
                key.instance_id,
                major_version
            );
        }
    } else {
        tracing::debug!(
            "[OFFER] Queued initial offer for {}:{:04X} v{} (already scheduled for flush)",
            key.service_id,
            key.instance_id,
            major_version
        );
    }

    let _ = response.send(Ok(requests_rx));
}

// ============================================================================
// SYNC COMMAND HANDLERS (SERVER-SIDE)
// ============================================================================

/// Handle `Command::RegisterEvent` - validate event ID uniqueness
pub fn handle_register_event(
    service_id: ServiceId,
    instance_id: InstanceId,
    major_version: u8,
    event_id: u16,
    state: &mut RuntimeState,
) -> Result<()> {
    let key = ServiceKey::new(service_id, instance_id, major_version);

    // Check if the service is actually being offered
    if !state.offered.contains_key(&key) {
        return Err(Error::Config(crate::error::ConfigError::new(format!(
            "Cannot register event for service {}/{}/{} that is not being offered",
            service_id.value(),
            instance_id.value(),
            major_version
        ))));
    }

    // Get or create the event set for this service
    let events = state.registered_events.entry(key).or_default();

    // Check if event_id is already registered
    if events.contains(&event_id) {
        return Err(Error::Config(crate::error::ConfigError::new(format!(
            "Event ID 0x{:04x} already registered for service {}/{}/{}",
            event_id,
            service_id.value(),
            instance_id.value(),
            major_version
        ))));
    }

    // Register the event
    events.insert(event_id);
    Ok(())
}

/// Handle `Command::StopOffer`
pub fn handle_stop_offer(
    service_id: ServiceId,
    instance_id: InstanceId,
    major_version: u8,
    state: &mut RuntimeState,
    actions: &mut Vec<Action>,
) {
    let key = ServiceKey::new(service_id, instance_id, major_version);

    if let Some(offered) = state.offered.remove(&key) {
        let msg = build_stop_offer_message(key, &offered, state.sd_flags(false));

        actions.push(Action::SendSd {
            message: msg,
            target: state.config.sd_multicast_addr(),
        });
    }

    // Clean up registered events for this service
    state.registered_events.remove(&key);
}

/// Handle `Command::Notify`
pub fn handle_notify(
    service_id: ServiceId,
    instance_id: InstanceId,
    major_version: u8,
    eventgroup_ids: &[u16],
    event_id: EventId,
    payload: &Bytes,
    state: &RuntimeState,
    actions: &mut Vec<Action>,
) {
    // manually reviewed: 2026-01-31
    let service_key = ServiceKey::new(service_id, instance_id, major_version);

    // Collect all unique subscribers across all eventgroups
    // Deduplicate by endpoint to avoid sending the same event multiple times to the same client.
    let mut seen_subscribers = std::collections::HashSet::new();

    for &eventgroup_id in eventgroup_ids {
        let sub_key = SubscriberKey {
            service_id: service_id.value(),
            instance_id: instance_id.value(),
            major_version,
            eventgroup_id,
        };

        if let Some(subs) = state.server_subscribers.get(&sub_key) {
            for s in subs {
                seen_subscribers.insert((s.endpoint, s.transport));
            }
        }
    }

    if !seen_subscribers.is_empty() {
        // Build notification message
        //
        // Session ID = 0: We intentionally do not use session handling for events.
        // Per feat_req_someip_667, session handling is optional for events/notifications
        // ("shall use session handling if required by the application").
        // Per feat_req_someip_700, session_id=0 indicates no session handling.
        // Note: If SOME/IP-TP is ever needed for large events, session handling
        // becomes mandatory (feat_req_someiptp_762) and this must change.
        let notification_data = build_notification(
            service_id,
            event_id,
            ClientId(state.client_id),
            SessionId(0), // No session handling for events (see comment above)
            major_version,
            payload,
        );

        for (subscriber, transport) in seen_subscribers {
            actions.push(Action::SendServerMessage {
                service_key,
                data: notification_data.clone(),
                target: subscriber,
                transport,
            });
        }
    }
}

// ============================================================================
// INCOMING MESSAGE HANDLERS (SERVER-SIDE)
// ============================================================================

/// Handle an incoming request (server-side)
/// i.e. process RPC request from client
pub fn handle_incoming_request(
    header: &Header,
    payload: Bytes,
    from: SocketAddrV4,
    state: &RuntimeState,
    transport: crate::config::Transport,
    port: u16,
) -> Option<Action> {
    // TODO: instead of sending the error here, can we send it already when receiving?
    // Find the offering:
    // - service_key is always Some (server RPC socket); matches the port that received the packet
    // - If service_id matches exactly → route to that service
    // - If it doesn't → event_loop already tried an exact match, so this is truly unknown → error
    // - The unreachable None arm is kept for completeness but never reached in practice
    let Some((service_key, offering, rpc_transport)) =
        state.offered.iter().find_map(|(key, svc)| {
            // The socket that received the request is also the one the response goes out on
            let (endpoint, sender) = svc.rpc_socket(transport)?;
            (key.service_id == header.service_id && endpoint.port() == port)
                .then(|| (key, svc, sender.clone()))
        })
    else {
        // Service ID mismatch. The event_loop already tried an exact
        // (port + service_id) lookup before falling back to `key`, so
        // there is no same-port service with this service_id to route to.
        // Send E_UNKNOWN_SERVICE and return.
        //
        // Per feat_req_someip_816: E_UNKNOWN_SERVICE is optional but may be
        // sent when the Service ID is unknown.
        let Some(key) = state
            .offered
            .iter()
            .find(|(_, svc)| {
                svc.rpc_socket(transport)
                    .is_some_and(|(endpoint, _)| endpoint.port() == port)
            })
            .map(|(k, _)| k)
        else {
            tracing::error!(
                "Received request on port {} which doesn't match any offered service's RPC port",
                port
            );
            return None;
        };
        tracing::warn!(
            "Unknown service: socket belongs to service 0x{:04x} but header has 0x{:04x} from {}",
            key.service_id,
            header.service_id,
            from
        );
        let response_data = build_response(
            MessageIds::from(header),
            header.interface_version,
            ReturnCode::UnknownService,
            &[],
            false,
        );
        return Some(Action::SendServerMessage {
            service_key: *key,
            data: response_data,
            target: from,
            transport,
        });
    };

    // Validate method_id early: high bit set means event ID, not method ID
    // Per SOME/IP spec: method IDs are 0x0000-0x7FFF, event IDs are 0x8000-0xFFFE
    let Some(method) = MethodId::new(header.method_id) else {
        tracing::warn!(
            "Received request with invalid method_id 0x{:04x} (high bit set = event ID, not method ID) from {}",
            header.method_id,
            from
        );

        // Send E_MALFORMED_MESSAGE (0x09) response
        let response_data = build_response(
            MessageIds::from(header),
            header.interface_version,
            ReturnCode::MalformedMessage, // method_id field contains an event ID
            &[],
            offering.method_config.uses_exception(header.method_id),
        );

        return Some(Action::SendServerMessage {
            service_key: *service_key,
            data: response_data,
            target: from,
            transport,
        });
    };

    // Validate interface version (which equals major version per feat_req_someip_92)
    // Per feat_req_someip_371: return E_WRONG_INTERFACE_VERSION (0x08) on mismatch
    // Per feat_req_someip_718: this check comes after service ID check
    if header.interface_version != service_key.major_version {
        tracing::warn!(
            "Interface version mismatch for service 0x{:04x}: expected 0x{:02x}, got 0x{:02x} from {}",
            header.service_id,
            service_key.major_version,
            header.interface_version,
            from
        );

        // Send E_WRONG_INTERFACE_VERSION (0x08) response
        let response_data = build_response(
            MessageIds::from(header),
            header.interface_version, // Echo back the client's interface version
            ReturnCode::WrongInterfaceVersion,
            &[],
            offering.method_config.uses_exception(header.method_id),
        );

        return Some(Action::SendServerMessage {
            service_key: *service_key,
            data: response_data,
            target: from,
            transport,
        });
    }

    // Create a response channel
    let (response_tx, response_rx) = oneshot::channel();

    // Check if this method uses EXCEPTION for errors
    let uses_exception = offering.method_config.uses_exception(header.method_id);

    // Send request to the offering handle
    match offering.requests_tx.try_send(ServiceEvent::Call {
        method,
        payload,
        client: ClientInfo {
            address: from,
            transport,
        },
        responder: Responder {
            response: Some(response_tx),
        },
    }) {
        Ok(()) => {
            // Track this pending response - will be polled in the main loop
            let context = PendingServerResponse {
                request_ids: MessageIds::from(header),
                interface_version: header.interface_version,
                client_addr: from,
                uses_exception,
                rpc_transport,
            };
            Some(Action::TrackServerResponse {
                context,
                receiver: response_rx,
            })
        }
        Err(e) => {
            match e {
                TrySendError::Full(_) => tracing::warn!(
                    "Rejecting request for {:04x}:{:04x} from {}: application request channel full",
                    header.service_id,
                    header.method_id,
                    from
                ),
                TrySendError::Closed(_) => tracing::debug!(
                    "Rejecting request for {:04x}:{:04x} from {}: application request channel closed",
                    header.service_id,
                    header.method_id,
                    from
                ),
            }
            // The call never reached the application: disarm its responder so
            // dropping it does not warn about a missing reply.
            if let ServiceEvent::Call { mut responder, .. } = e.into_inner() {
                responder.response = None;
            }

            // Answer instead of letting the client time out.
            let response_data = build_response(
                MessageIds::from(header),
                header.interface_version,
                ReturnCode::NotReady,
                &[],
                uses_exception,
            );
            Some(Action::SendServerMessage {
                service_key: *service_key,
                data: response_data,
                target: from,
                transport,
            })
        }
    }
}

/// Handle an incoming fire-and-forget request (server-side, no response)
pub fn handle_incoming_fire_forget(
    header: &Header,
    payload: Bytes,
    from: SocketAddrV4,
    state: &RuntimeState,
    transport: crate::config::Transport,
    port: u16,
) {
    // Find matching offering with service_id validation
    // If service_key is provided (from server RPC socket), validate service_id matches
    let Some((service_key, offered)) = state.offered.iter().find(|(key, svc)| {
        key.service_id == header.service_id
            && svc
                .rpc_socket(transport)
                .is_some_and(|(endpoint, _)| endpoint.port() == port)
    }) else {
        return;
    };

    // Validate interface version (which equals major version per feat_req_someip_92)
    // Per feat_req_someip_654: no error response for fire-and-forget, just silently drop
    if header.interface_version != service_key.major_version {
        tracing::warn!(
            "Fire-and-forget interface version mismatch for service 0x{:04x}: expected 0x{:02x}, got 0x{:02x} from {}",
            header.service_id,
            service_key.major_version,
            header.interface_version,
            from
        );
        // Silently ignore - fire-and-forget doesn't get error responses
        return;
    }

    // High bit set means event ID, not method ID; silently drop like any other
    // malformed fire-and-forget.
    let Some(method) = MethodId::new(header.method_id) else {
        tracing::debug!(
            "Dropping fire-forget with invalid method_id 0x{:04x} (high bit set = event, not method)",
            header.method_id
        );
        return;
    };

    // Send fire-and-forget request to the offering handle (no response channel).
    // Per feat_req_someip_654 there is no error response; log the drop instead.
    match offered.requests_tx.try_send(ServiceEvent::FireForget {
        method,
        payload,
        client: ClientInfo {
            address: from,
            transport,
        },
    }) {
        Ok(()) => {}
        Err(TrySendError::Full(_)) => tracing::warn!(
            "Dropping fire-and-forget request {:04x}:{:04x} from {}: application request channel full",
            header.service_id,
            header.method_id,
            from
        ),
        Err(TrySendError::Closed(_)) => tracing::debug!(
            "Dropping fire-and-forget request {:04x}:{:04x} from {}: application request channel closed",
            header.service_id,
            header.method_id,
            from
        ),
    }
    // No response tracking needed - fire and forget
}

// ============================================================================
// MESSAGE BUILDING (SERVER-SIDE)
// ============================================================================

/// Build a SOME/IP response message
///
/// Per SOME/IP specification:
/// - `feat_req_someip_726`: If EXCEPTION is not configured, errors use RESPONSE (0x80)
/// - `feat_req_someip_106`: EXCEPTION (0x81) is optional and must be configured per-method
/// - `feat_req_someip_107`: Receiving errors on both 0x80 and 0x81 must be supported
pub fn build_response(
    request_ids: MessageIds,
    interface_version: u8,
    return_code: ReturnCode,
    payload: &[u8],
    uses_exception: bool,
) -> Bytes {
    // feat_req_someip_655: Error message must copy request header fields
    // feat_req_someip_727: Error messages have return code != 0x00
    // Only use EXCEPTION (0x81) if configured for this method AND it's an error
    let message_type = if return_code != ReturnCode::Ok && uses_exception {
        MessageType::Error
    } else {
        MessageType::Response
    };

    crate::wire::build_someip_message(
        request_ids,
        interface_version,
        message_type,
        return_code,
        payload,
    )
}

/// Build the wire response for an application reply to a tracked request.
///
/// Single source of truth for mapping [`ServerReply`] to a return code, used
/// by both the normal event-loop path and the shutdown drain.
///
/// A reply too large for TCP would make the client close the connection
/// (`next_tcp_frame`); it is answered with `E_NOT_OK` instead so the call
/// still completes.
pub fn build_server_reply(context: &PendingServerResponse, reply: &ServerReply) -> Bytes {
    let (return_code, payload, uses_exception): (ReturnCode, &[u8], bool) = match reply {
        ServerReply::Ok(payload)
            if matches!(context.rpc_transport, RpcTransportSender::Tcp(_))
                && ensure_fits_tcp_message(Header::SIZE.saturating_add(payload.len()))
                    .inspect_err(|e| {
                        tracing::error!(
                            "Replacing response to {} with E_NOT_OK: {}",
                            context.client_addr,
                            e
                        );
                    })
                    .is_err() =>
        {
            (ReturnCode::NotOk, &[], context.uses_exception)
        }
        // uses_exception doesn't matter for OK responses
        ServerReply::Ok(payload) => (ReturnCode::Ok, payload, false),
        ServerReply::Refused(error) => (error.return_code(), &[], context.uses_exception),
    };
    build_response(
        context.request_ids,
        context.interface_version,
        return_code,
        payload,
        uses_exception,
    )
}

/// Build a SOME/IP notification (event) message
pub fn build_notification(
    service_id: ServiceId,
    event_id: EventId,
    client_id: ClientId,
    session_id: SessionId,
    interface_version: u8,
    payload: &[u8],
) -> Bytes {
    crate::wire::build_someip_message(
        MessageIds {
            service_id: service_id.value(),
            method_id: event_id.value(), // Event ID goes in method_id field
            client_id: client_id.0,
            session_id: session_id.0,
        },
        interface_version,
        MessageType::Notification,
        ReturnCode::Ok,
        payload,
    )
}

// ============================================================================
// HELPER FUNCTIONS
// ============================================================================

/// Returns the UDP socket of an existing offered service that can be shared
/// by a new service with `my_service_id`.
///
/// Sharing is permissible only between services with **different** `service_id`s:
/// the SOME/IP RPC header carries `service_id`, so incoming requests can be
/// unambiguously routed even when multiple services share one socket. Same-service-id
/// instances MUST each have their own port because the header has no `instance_id`.
fn find_shareable_udp_socket(
    state: &RuntimeState,
    my_service_id: ServiceId,
    port_hint: u16,
) -> Option<UdpRpc> {
    state.offered.iter().find_map(|(key, svc)| {
        let udp = svc.udp.as_ref()?;
        // For auto-port (0) any socket qualifies; for a fixed port only
        // one already bound to that exact port qualifies.
        (key.service_id != my_service_id.value()
            && (port_hint == 0 || udp.endpoint.port() == port_hint))
            .then(|| udp.clone())
    })
}

/// Returns the TCP listener of an existing offered service that can be shared
/// by a new service with `my_service_id`.
///
/// Same sharing semantics as [`find_shareable_udp_socket`]: only different `service_id`s
/// may share one listener because the SOME/IP RPC header carries `service_id` (but not
/// `instance_id`), so incoming requests are routable even on a shared port.
fn find_shareable_tcp_socket(
    state: &RuntimeState,
    my_service_id: ServiceId,
    port_hint: u16,
) -> Option<TcpRpc> {
    state.offered.iter().find_map(|(key, svc)| {
        let tcp = svc.tcp.as_ref()?;
        (key.service_id != my_service_id.value()
            && (port_hint == 0 || tcp.endpoint.port() == port_hint))
            .then(|| tcp.clone())
    })
}

/// Spawns a task to handle an RPC socket shared by one or more services, and tracks it
/// in `state.server_udp_rpc_sockets`.
pub fn spawn_rpc_socket_task<U: UdpSocket>(
    state: &mut RuntimeState,
    rpc_socket: U,
    rpc_tx_to_runtime: mpsc::Sender<RpcMessage>,
) -> std::io::Result<(SocketAddrV4, mpsc::Sender<RpcSendMessage>)> {
    let local_endpoint = rpc_socket.local_addr()?;
    let local_port = local_endpoint.port();
    let (send_tx, mut send_rx) = mpsc::channel::<RpcSendMessage>(100);

    let task = tokio::spawn(async move {
        let mut buf = [0u8; 65535];

        loop {
            tokio::select! {
                // Receive incoming RPC messages and forward to runtime task
                result = rpc_socket.recv_from(&mut buf) => {
                    match result {
                        Ok((len, from)) => {
                            let Some(received) = buf.get(..len) else {
                                continue;
                            };
                            let data = received.to_vec();
                            let msg = RpcMessage { local_port, data: data.into(), from };
                            if !forward_rpc_message(&rpc_socket, &rpc_tx_to_runtime, &mut send_rx, msg).await {
                                break;
                            }
                        }
                        Err(e) => {
                            tracing::error!("Error receiving on RPC socket port {local_port}: {e}");
                        }
                    }
                }

                // Send outgoing RPC messages - exit when channel closes
                msg = send_rx.recv() => {
                    if let Some(send_msg) = msg {
                        send_rpc_message(&rpc_socket, send_msg, local_port).await;
                    } else {
                        // Sender was dropped (service stopped offering) - exit
                        tracing::debug!("RPC socket task on port {local_port} shutting down - sender dropped");
                        break;
                    }
                }
            }
        }
    });

    // Entries of ended tasks are no longer needed; their ports are free.
    state
        .server_udp_rpc_sockets
        .retain(|_, socket| !socket.task.is_finished());
    state.server_udp_rpc_sockets.insert(
        local_port,
        ServerUdpRpcSocket {
            task,
            endpoint: local_endpoint,
            send_tx: send_tx.downgrade(),
        },
    );

    Ok((local_endpoint, send_tx))
}

async fn send_rpc_message<U: UdpSocket>(rpc_socket: &U, msg: RpcSendMessage, local_port: u16) {
    if let Err(e) = rpc_socket.send_to(&msg.data, msg.to).await {
        tracing::error!("Error sending on RPC socket port {local_port}: {e}");
    }
}

/// Forward a received RPC message to the runtime task.
///
/// While the runtime channel is full, keep sending the queued outgoing messages: the
/// runtime may itself be waiting for this task to release its port
/// (`reclaim_udp_rpc_socket`). Returns `false` when the task should end: the runtime is
/// gone, or the last sender is gone (no offering and no pending response uses this
/// socket any more, so nothing could answer the request).
async fn forward_rpc_message<U: UdpSocket>(
    rpc_socket: &U,
    rpc_tx_to_runtime: &mpsc::Sender<RpcMessage>,
    send_rx: &mut mpsc::Receiver<RpcSendMessage>,
    msg: RpcMessage,
) -> bool {
    let local_port = msg.local_port;
    loop {
        tokio::select! {
            permit = rpc_tx_to_runtime.reserve() => {
                let Ok(permit) = permit else {
                    tracing::debug!("RPC socket task on port {local_port} shutting down - runtime closed");
                    return false;
                };
                permit.send(msg);
                return true;
            }
            outgoing = send_rx.recv() => {
                let Some(send_msg) = outgoing else {
                    tracing::debug!("RPC socket task on port {local_port} shutting down - sender dropped");
                    return false;
                };
                send_rpc_message(rpc_socket, send_msg, local_port).await;
            }
        }
    }
}

/// Before binding the fixed UDP RPC `port` again, deal with a socket this runtime still
/// holds on it although no offered service uses it any more.
///
/// - Still open (a response to a request it received is pending): returns it, and the
///   new offering takes it over.
/// - Closing (no sender left): waits until its task has released the port.
///
/// While an offered service uses `port`, nothing is done; binding it then reports
/// `AddrInUse`, as the port really is in use.
async fn reclaim_udp_rpc_socket(
    state: &mut RuntimeState,
    port: u16,
) -> Option<(SocketAddrV4, mpsc::Sender<RpcSendMessage>)> {
    let port_offered = state.offered.values().any(|svc| {
        svc.udp
            .as_ref()
            .is_some_and(|udp| udp.endpoint.port() == port)
    });
    if port_offered {
        return None;
    }
    let previous = state.server_udp_rpc_sockets.remove(&port)?;
    if let Some(send_tx) = previous.send_tx.upgrade() {
        let endpoint = previous.endpoint;
        state.server_udp_rpc_sockets.insert(port, previous);
        return Some((endpoint, send_tx));
    }
    // No sender left: the task sends what is still queued, then exits.
    if let Err(e) = previous.task.await {
        tracing::warn!("UDP RPC socket task on port {} failed: {}", port, e);
    }
    None
}

/// Close all server UDP RPC sockets and wait until their ports are released.
///
/// Called on shutdown, after all pending responses have been handed to the sockets:
/// dropping the offered services drops the last senders, each task sends what is still
/// queued and exits.
pub async fn close_udp_rpc_sockets(state: &mut RuntimeState) {
    state.offered.clear();
    for (port, socket) in state.server_udp_rpc_sockets.drain() {
        if let Err(e) = socket.task.await {
            tracing::warn!("UDP RPC socket task on port {} failed: {}", port, e);
        }
    }
}

/// Lowest port the auto-port scan hands out. Ports below this are privileged
/// on Linux/QNX by default (binding fails with `PermissionDenied` for
/// unprivileged processes) and are well-known ports reserved for system
/// services, so auto-assigned RPC endpoints never use them.
const FIRST_AUTO_PORT: u16 = 1024;

/// Normalize the auto-port counter to a valid scan candidate.
fn auto_port_candidate(counter: u16) -> u16 {
    counter.max(FIRST_AUTO_PORT)
}

/// Auto-port candidates for a scan starting at `counter`: each port of
/// `FIRST_AUTO_PORT..=u16::MAX` exactly once, ascending from the normalized
/// counter and wrapping `u16::MAX` back to [`FIRST_AUTO_PORT`].
fn auto_port_scan(counter: u16) -> impl Iterator<Item = u16> {
    let start = auto_port_candidate(counter);
    (start..=u16::MAX).chain(FIRST_AUTO_PORT..start)
}

/// Next auto-port candidate after `candidate`, wrapping `u16::MAX` back to
/// [`FIRST_AUTO_PORT`].
const fn next_auto_port(candidate: u16) -> u16 {
    if candidate == u16::MAX {
        FIRST_AUTO_PORT
    } else {
        candidate + 1
    }
}

#[cfg(test)]
mod auto_port_tests {
    use super::*;

    #[test]
    fn wrap_after_max_skips_privileged_ports() {
        assert_eq!(next_auto_port(u16::MAX), 1024);
    }

    #[test]
    fn counter_in_privileged_range_starts_at_first_unprivileged_port() {
        assert_eq!(auto_port_candidate(1), 1024);
        assert_eq!(auto_port_candidate(0), 1024);
        assert_eq!(auto_port_candidate(30491), 30491);
    }

    #[test]
    fn scan_advances_by_one_below_max() {
        assert_eq!(next_auto_port(30491), 30492);
        assert_eq!(next_auto_port(u16::MAX - 1), u16::MAX);
    }

    #[test]
    fn scan_visits_each_unprivileged_port_once_wrapping_at_max() {
        let ports: Vec<u16> = auto_port_scan(u16::MAX - 1).collect();
        assert_eq!(ports.len(), usize::from(u16::MAX - FIRST_AUTO_PORT) + 1);
        assert_eq!(
            ports.get(..3),
            Some(&[u16::MAX - 1, u16::MAX, FIRST_AUTO_PORT][..])
        );
        assert_eq!(ports.last(), Some(&(u16::MAX - 2)));

        let from_privileged: Vec<u16> = auto_port_scan(1).collect();
        assert_eq!(from_privileged.first(), Some(&FIRST_AUTO_PORT));
        assert_eq!(from_privileged.last(), Some(&u16::MAX));
        assert_eq!(from_privileged.len(), ports.len());
    }
}
