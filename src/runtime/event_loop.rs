//! # `SomeIp` Event Loop
//!
//! Internal event loop that processes commands and I/O events.
//!
//! This module contains the `runtime_task` function which is the core of the
//! SOME/IP runtime. It runs as a background tokio task and handles:
//!
//! - Service Discovery (SD) messages
//! - RPC request/response handling
//! - TCP and UDP message routing
//! - Periodic tasks (cyclic offers, TTL expiry)

use std::collections::VecDeque;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use tokio::sync::mpsc;

use crate::OfferedEndpoints;
use crate::config::{PortSpec, RuntimeConfig, Transport};
use crate::net::{TcpListener, TcpStream, UdpSocket};
use crate::runtime::ServiceFound;
use crate::runtime::client::{handle_incoming_notification, handle_incoming_response};
use crate::runtime::server::{handle_incoming_fire_forget, handle_incoming_request};
use crate::runtime::{
    Command, SequencedTeardown, ServerReply, TeardownCommand, client,
    client_concurrent::handle_subscribe_tcp,
    sd::{
        Action, build_find_message, build_offer_message, handle_find_request, handle_offer,
        handle_stop_offer as handle_sd_stop_offer, handle_subscribe_ack, handle_subscribe_nack,
        handle_subscribe_request, handle_unsubscribe_request, is_tcp_endpoint_in_use,
    },
    server::{self, build_server_reply},
    state::{
        PendingServerResponse, PendingSubscriptionKey, RpcMessage, RpcSendMessage, RuntimeState,
        SdChannel, ServiceKey,
    },
};
use crate::tcp::{ClientTcpMessage, ServerTcpMessage, TcpCleanupRequest, TcpConnectionPool};
use crate::wire::{
    Header, MessageType, SD_METHOD_ID, SD_SERVICE_ID, SdEntry, SdEntryType, SdMessage, SdOption,
    validate_protocol_version,
};

// ============================================================================
// SUBSCRIBE STATE UPDATE TYPES
// ============================================================================

/// State update from a Subscribe command task back to the event loop.
///
/// Subscribe commands are processed concurrently in spawned tasks to avoid
/// blocking the event loop during TCP connection establishment. The task
/// sends state updates back to the event loop via a channel, and the event
/// loop applies these updates to RuntimeState.
pub enum SubscribeStateUpdate {
    /// Subscribe operation completed successfully - apply state changes
    Success {
        /// Closure that applies all state changes (subscriptions, pending, etc.)
        apply_state: Box<dyn FnOnce(&mut RuntimeState) + Send>,
    },
    /// Subscribe operation failed - send error to response channel
    Failed {
        /// The response channel to send the error to
        response: tokio::sync::oneshot::Sender<crate::error::Result<u64>>,
        /// The error that occurred
        error: crate::error::Error,
        /// Pre-allocated conn_key to release back to the pending set
        release_conn_key: (crate::runtime::state::ServiceKey, u64),
    },
}

// ============================================================================
// RUNTIME TASK
// ============================================================================

/// The main runtime task
pub async fn runtime_task<U: UdpSocket, T: TcpStream, L: TcpListener<Stream = T>>(
    sd_multicast_socket: U,
    sd_unicast_socket: Option<U>,
    config: RuntimeConfig,
    mut cmd_rx: mpsc::Receiver<Command>,
    mut teardown_rx: mpsc::UnboundedReceiver<SequencedTeardown>,
    mut method_rx: mpsc::Receiver<RpcMessage>,
    rpc_tx: mpsc::Sender<RpcMessage>,
    mut tcp_rpc_rx: mpsc::Receiver<ServerTcpMessage>,
    tcp_rpc_tx: mpsc::Sender<ServerTcpMessage>,
    mut tcp_client_rx: mpsc::Receiver<ClientTcpMessage>,
    mut tcp_cleanup_rx: mpsc::Receiver<TcpCleanupRequest>,
    mut state: RuntimeState,
    tcp_pool: TcpConnectionPool<T>,
) {
    // TcpConnectionPool now uses DashMap internally for lock-free concurrent access
    let tcp_pool = Arc::new(tcp_pool);

    // Channel for Subscribe state updates from spawned tasks
    let (subscribe_update_tx, mut subscribe_update_rx) = mpsc::channel::<SubscribeStateUpdate>(32);

    let mut mc_buf = [0u8; 65535];
    let mut uc_buf = [0u8; 65535];
    let cycle_interval = Duration::from_millis(config.cyclic_offer_delay);
    let mut next_periodic_cycle_at = tokio::time::Instant::now() + cycle_interval;
    state.last_periodic_cycle = Some(next_periodic_cycle_at);

    // Track pending server responses
    let mut pending_responses: FuturesUnordered<
        std::pin::Pin<Box<dyn Future<Output = (PendingServerResponse, ServerReply)> + Send>>,
    > = FuturesUnordered::new();

    // Number of commands received from `cmd_rx`, and teardowns waiting for the
    // commands enqueued before them (see `SequencedTeardown`).
    let mut received_commands: u64 = 0;
    let mut pending_teardowns: VecDeque<SequencedTeardown> = VecDeque::new();

    loop {
        tokio::select! {
            // Handle incoming SD packets from the multicast SD socket
            result = sd_multicast_socket.recv_from(&mut mc_buf) => {
                match result {
                    Ok((len, from)) => {
                        let Some(received) = mc_buf.get(..len) else {
                            continue;
                        };
                        let mut data: &[u8] = received;

                        let Some(header) = Header::parse(&mut data) else {
                            tracing::warn!("Received invalid SOME/IP header on SD multicast socket from {}", from);
                            continue;
                        };

                        if header.service_id != SD_SERVICE_ID || header.method_id != SD_METHOD_ID {
                            tracing::warn!("Received non-SD message on SD multicast socket from {}", from);
                            continue;
                        }


                        let expect_unicast = sd_unicast_socket.is_some().then_some(false);
                        if let Some(actions) = handle_sd_message(&header, &mut data, from, &mut state, expect_unicast) {
                            for action in actions {
                                execute_action(&sd_multicast_socket, sd_unicast_socket.as_ref(), &config, &mut state, action, &mut pending_responses, &tcp_pool).await;
                            }
                        }
                    }
                    Err(e) => {
                        tracing::error!("Error receiving SD packet on multicast socket: {}", e);
                    }
                }
            }

            // Handle incoming SD packets from the unicast SD socket (when configured).
            // Receives unicast SD responses (e.g. SubscribeEventgroupAck) directed
            // at this runtime's specific IP, avoiding SO_REUSEPORT misdirection.
            result = async {
                if let Some(ref s) = sd_unicast_socket {
                    s.recv_from(&mut uc_buf).await
                } else {
                    std::future::pending().await
                }
            } => {
                match result {
                    Ok((len, from)) => {
                        let Some(received) = uc_buf.get(..len) else {
                            continue;
                        };
                        let mut data: &[u8] = received;

                        let Some(header) = Header::parse(&mut data) else {
                            tracing::warn!("Received invalid SOME/IP header on SD unicast socket from {}", from);
                            continue;
                        };

                        if header.service_id != SD_SERVICE_ID || header.method_id != SD_METHOD_ID {
                            tracing::warn!("Received non-SD message on SD unicast socket from {}", from);
                            continue;
                        }

                        if let Some(actions) = handle_sd_message(&header, &mut data, from, &mut state, Some(true)) {
                            for action in actions {
                                execute_action(&sd_multicast_socket, sd_unicast_socket.as_ref(), &config, &mut state, action, &mut pending_responses, &tcp_pool).await;
                            }
                        }
                    }
                    Err(e) => {
                        tracing::error!("Error receiving SD packet on unicast socket: {}", e);
                    }
                }
            }

            // Handle incoming messages from UDP data socket tasks
            Some(method_msg) = method_rx.recv() => {
                // Convert to Bytes for unified handling (this is the one copy for UDP)
                let Some((header, payload)) = parse_method_message(&method_msg.data, method_msg.from) else {
                    tracing::warn!("Received invalid SOME/IP message on TCP server socket from {}", method_msg.from);
                    continue;
                };

                match header.message_type {
                    MessageType::Request => {
                        let action = handle_incoming_request(&header, payload, method_msg.from, &state, Transport::Udp, method_msg.local_port);
                        if let Some(action) = action {
                            execute_action(&sd_multicast_socket, sd_unicast_socket.as_ref(), &config, &mut state, action, &mut pending_responses, &tcp_pool).await;
                        }
                    },
                    MessageType::RequestNoReturn =>
                        handle_incoming_fire_forget(&header, payload, method_msg.from, &state, Transport::Udp, method_msg.local_port),
                    MessageType::Notification => handle_incoming_notification(&header, payload, method_msg.from, &mut state, 0, Transport::Udp),
                    MessageType::Response |
                    MessageType::Error => handle_incoming_response(&header, payload, &mut state),
                    MessageType::TpRequest |
                    MessageType::TpRequestNoReturn |
                    MessageType::TpNotification |
                    MessageType::TpResponse |
                    MessageType::TpError =>
                        tracing::warn!("Received unexpected {:?} message on UDP data socket from {} \
                            (service_id=0x{:04X}) — dropping",header.message_type,method_msg.from,header.service_id),
                }
            }

            // Handle incoming RPC messages from TCP server connections
            Some(tcp_msg) = tcp_rpc_rx.recv() => {
                // Server-side TCP message - find the service key based on service_id and instance_id
                // provided by the TCP server (which knows which service accepted the connection).
                // TCP data is already Bytes - zero-copy path
                let Some((header, payload)) = parse_method_message(&tcp_msg.data, tcp_msg.from) else {
                    tracing::warn!("Received invalid SOME/IP message on TCP server socket from {}", tcp_msg.from);
                    continue;
                };

                match header.message_type {
                    MessageType::Request => {
                        let possible_action = handle_incoming_request(&header, payload, tcp_msg.from, &state, Transport::Tcp, tcp_msg.local_port);
                        if let Some(action) = possible_action {
                            execute_action(&sd_multicast_socket, sd_unicast_socket.as_ref(), &config, &mut state, action, &mut pending_responses, &tcp_pool).await;
                        }
                    }
                    MessageType::RequestNoReturn=>{
                        handle_incoming_fire_forget(&header, payload, tcp_msg.from, &state, Transport::Tcp, tcp_msg.local_port);
                    }
                    MessageType::TpRequest|
                    MessageType::TpRequestNoReturn|
                    MessageType::TpNotification|
                    MessageType::TpResponse|
                    MessageType::TpError|
                    MessageType::Response|
                    MessageType::Notification|
                    MessageType::Error=>
                        tracing::warn!("Received unexpected {:?} message on server TCP connection from {} \
                            (service_id=0x{:04X}) — dropping",header.message_type,tcp_msg.from,header.service_id),
                }
            }

            // Handle responses received on client TCP connections
            Some(tcp_msg) = tcp_client_rx.recv() => {
                // Client-side TCP message - responses to RPC calls we made as a client
                // Process them like any other incoming packet
                // TCP data is already Bytes - zero-copy path
                let Some((header, payload)) = parse_method_message(&tcp_msg.data, tcp_msg.from) else {
                    tracing::warn!("Received invalid SOME/IP message on TCP server socket from {}", tcp_msg.from);
                    continue;
                };

                match header.message_type {
                    MessageType::Request |
                    MessageType::RequestNoReturn |
                    MessageType::TpRequest |
                    MessageType::TpRequestNoReturn |
                    MessageType::TpNotification |
                    MessageType::TpResponse |
                    MessageType::TpError =>
                        tracing::warn!(
                            "Received unexpected {:?} message on client TCP connection from {} \
                            (service_id=0x{:04X}) — dropping",
                            header.message_type, tcp_msg.from, header.service_id
                        ),
                    MessageType::Notification => handle_incoming_notification(&header, payload, tcp_msg.from, &mut state, tcp_msg.subscription_id, Transport::Tcp),
                    MessageType::Response |
                    MessageType::Error => handle_incoming_response(&header, payload, &mut state),
                }
            }

            // Handle TCP connection cleanup requests
            Some(cleanup_request) = tcp_cleanup_rx.recv() => {
                tcp_pool.handle_cleanup(&cleanup_request);
            }

            // Flush pending initial offers if deadline has passed AND we're not too close to periodic cycle
            () = async {
                if let Some(deadline) = state.pending_offers_deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                if let Some(actions) = flush_pending_initial_offers(&config, &mut state) {
                    for action in actions {
                        execute_action(&sd_multicast_socket, sd_unicast_socket.as_ref(), &config, &mut state, action, &mut pending_responses, &tcp_pool).await;
                    }
                }
            }

            // Flush pending unicast SD actions when deadline is reached
            () = state.await_pending_unicast_sd_flush_deadline() => {
                for action in state.flush_pending_unicast_sd() {
                    execute_action(&sd_multicast_socket, sd_unicast_socket.as_ref(), &config, &mut state, action, &mut pending_responses, &tcp_pool).await;
                }
            }

            // Handle teardown from dropped handles
            Some(teardown) = teardown_rx.recv() => {
                pending_teardowns.push_back(teardown);
                for action in take_due_teardowns(&mut pending_teardowns, received_commands, &mut state) {
                    execute_action(&sd_multicast_socket, sd_unicast_socket.as_ref(), &config, &mut state, action, &mut pending_responses, &tcp_pool).await;
                }
            }

            // Handle commands from handles
            cmd = cmd_rx.recv() => {
                // Apply teardowns issued before this command was enqueued, so a
                // dropped offering's StopOffer can never remove a later re-offer.
                // On shutdown, apply every pending teardown.
                while let Ok(teardown) = teardown_rx.try_recv() {
                    pending_teardowns.push_back(teardown);
                }
                let due = if matches!(cmd, Some(Command::Shutdown) | None) {
                    u64::MAX
                } else {
                    received_commands
                };
                for action in take_due_teardowns(&mut pending_teardowns, due, &mut state) {
                    execute_action(&sd_multicast_socket, sd_unicast_socket.as_ref(), &config, &mut state, action, &mut pending_responses, &tcp_pool).await;
                }
                if cmd.is_some() {
                    received_commands += 1;
                }
                match cmd {
                    Some(Command::Shutdown) | None => {
                        tracing::info!("SomeIp shutting down, draining {} pending responses", pending_responses.len());
                        // Send unicast SD still waiting for its clustering deadline
                        // (StopSubscribes from dropped subscriptions, ACK/NACKs, find-triggered offers)
                        for action in state.flush_pending_unicast_sd() {
                            execute_action(&sd_multicast_socket, sd_unicast_socket.as_ref(), &config, &mut state, action, &mut pending_responses, &tcp_pool).await;
                        }
                        // Send StopOffer for all offered services
                        send_stop_offers(&sd_multicast_socket, &config, &mut state).await;

                        // Drain all pending responses before exiting
                        // This ensures responses in flight are sent even after offerings are dropped
                        while let Some((context, reply)) = pending_responses.next().await {
                            let response_data = build_server_reply(&context, &reply);

                            // Send response via the captured RPC transport
                            if let Err(e) = context.rpc_transport.send(response_data, context.client_addr).await {
                                tracing::error!("Failed to send response during shutdown: {}", e);
                            }
                        }
                        tracing::info!("SomeIp shutdown complete");
                        break;
                    }
                    // Special handling for Offer - needs async socket/listener creation
                    Some(Command::Offer { service_id, instance_id, major_version, minor_version, offer_config, response }) => {
                        server::handle_offer_command::<U, T, L>(
                            service_id, instance_id, major_version, minor_version, offer_config, response,
                            &config, &mut state, &rpc_tx, &tcp_rpc_tx
                        ).await;                    }
                    // Special handling for Subscribe
                    // - TCP subscriptions: spawn as concurrent task to avoid blocking on connection establishment (feat_req_someipsd_767)
                    // - UDP subscriptions: handle inline since binding is instant and doesn't block
                    Some(Command::Subscribe { service_id, instance_id, major_version, eventgroup_ids, events, response, transport, remote_endpoint, sd_endpoint, local_port }) => {
                        let service_key = ServiceKey::new(service_id, instance_id, major_version);

                        if transport == Transport::Tcp {
                            let tcp_pool_clone = Arc::clone(&tcp_pool);
                            let update_tx = subscribe_update_tx.clone();
                            let subscription_id = state.next_subscription_id();
                            let sd_flags = state.sd_flags(true);
                            let subscribe_ttl = state.config.subscribe_ttl;
                            let local_ip = state.config.unicast_ip();

                            // Allocate conn_key inside the event loop so concurrent Subscribe
                            // commands for the same service always get distinct slots, even when
                            // their tasks haven't committed state yet. The connection a slot
                            // holds is reused as is, so a fixed port picks the slot by port.
                            let conn_key = match local_port {
                                PortSpec::Fixed(port) => state.allocate_tcp_conn_key_for_port(
                                    service_key,
                                    remote_endpoint,
                                    port,
                                    &tcp_pool.connection_slots(remote_endpoint),
                                ),
                                PortSpec::Any => state.allocate_tcp_conn_key(service_key),
                            };

                            tokio::spawn(async move {
                                handle_subscribe_tcp::<T>(
                                    service_id,
                                    instance_id,
                                    major_version,
                                    eventgroup_ids,
                                    events,
                                    response,
                                    tcp_pool_clone,
                                    update_tx,
                                    sd_endpoint,
                                    remote_endpoint,
                                    subscription_id,
                                    sd_flags,
                                    subscribe_ttl,
                                    conn_key,
                                    local_ip,
                                    local_port,
                                ).await;
                            });
                        } else {
                            // UDP path: Handle inline (binding is instant)
                            client::handle_subscribe_udp::<U>(
                                service_id, instance_id, major_version, eventgroup_ids,
                                events, response, sd_endpoint, local_port, &mut state
                            ).await;
                        }
                    }
                    Some(cmd) => {
                        if let Some(actions) = handle_command(cmd, &mut state) {
                            for action in actions {
                                execute_action(&sd_multicast_socket, sd_unicast_socket.as_ref(), &config, &mut state, action, &mut pending_responses, &tcp_pool).await;
                            }
                        }
                    }
                }
                // Apply teardowns that were waiting for exactly this command.
                for action in take_due_teardowns(&mut pending_teardowns, received_commands, &mut state) {
                    execute_action(&sd_multicast_socket, sd_unicast_socket.as_ref(), &config, &mut state, action, &mut pending_responses, &tcp_pool).await;
                }
            }

            // Handle Subscribe state updates from spawned tasks
            Some(update) = subscribe_update_rx.recv() => {
                match update {
                    SubscribeStateUpdate::Success { apply_state } => {
                        // Apply state changes from the Subscribe task
                        apply_state(&mut state);
                    }
                    SubscribeStateUpdate::Failed { response, error, release_conn_key } => {
                        // Release the pre-allocated conn_key before reporting the error
                        let (key, conn_key) = release_conn_key;
                        state.release_pending_tcp_conn_key(key, conn_key);
                        // Send error back to caller
                        let _ = response.send(Err(error));
                    }
                }
            }

            // Periodic tasks (cyclic offers, find retries)
            () = tokio::time::sleep_until(next_periodic_cycle_at) => {
                let now = tokio::time::Instant::now();
                // Track when periodic cycle runs (use the scheduled time, not now)
                state.last_periodic_cycle = Some(next_periodic_cycle_at);

                // Schedule next cycle
                next_periodic_cycle_at = now + cycle_interval;

                // Also flush any pending initial offers at this time
                if let Some(actions) = flush_pending_initial_offers(&config, &mut state) {
                    for action in actions {
                        execute_action(&sd_multicast_socket, sd_unicast_socket.as_ref(), &config, &mut state, action, &mut pending_responses, &tcp_pool).await;
                    }
                }

                if let Some(actions) = handle_periodic(&mut state) {
                    for action in actions {
                        execute_action(&sd_multicast_socket, sd_unicast_socket.as_ref(), &config, &mut state, action, &mut pending_responses, &tcp_pool).await;
                    }
                }
            }

            // Handle completed server responses
            Some((context, reply)) = pending_responses.next() => {
                let response_data = build_server_reply(&context, &reply);

                // Send response via the captured RPC transport
                // This works even if the service offering has been dropped
                if let Err(e) = context.rpc_transport.send(response_data, context.client_addr).await {
                    tracing::error!("Failed to send response via RPC transport: {}", e);
                }
            }
        }
    }

    // Release the UDP RPC ports before `shutdown()` returns, so a fixed port can be bound
    // again right away.
    server::close_udp_rpc_sockets(&mut state).await;
}

fn parse_method_message(data: &Bytes, from: SocketAddrV4) -> Option<(Header, Bytes)> {
    let mut cursor = &data[..];
    let Some(header) = Header::parse(&mut cursor) else {
        tracing::warn!(
            "Received invalid SOME/IP header on TCP server socket from {}",
            from
        );
        return None;
    };

    if header.service_id == SD_SERVICE_ID {
        tracing::warn!("Received SD message on method socket from {}", from);
        return None;
    }
    // Validate protocol version - silently drop messages with wrong version
    if validate_protocol_version(header.protocol_version).is_err() {
        tracing::warn!(
            "Dropping message with invalid protocol version 0x{:02X} from {}",
            header.protocol_version,
            from
        );
        return None;
    }

    if data.len() < Header::SIZE + header.payload_length() {
        tracing::warn!(
            "Received incomplete SOME/IP message from {}: expected length {}, actual length {}",
            from,
            Header::SIZE + header.payload_length(),
            data.len()
        );
        return None;
    }
    // Zero-copy slice of the payload from the message buffer
    let payload = data.slice(Header::SIZE..Header::SIZE + header.payload_length());
    Some((header, payload))
}

/// Socket an outgoing SD message is sent from.
///
/// Unicast SD goes out on the unicast socket (dual-socket mode) so its source IP matches
/// `sd_unicast`: the multicast socket is bound to the multicast address, and its source IP for
/// unicast sends is routing-determined (e.g. 127.0.0.1), not the configured `sd_unicast` IP.
/// Multicast SD and single-socket mode use the multicast socket.
fn sd_send_socket<'a, S>(message: &SdMessage, multicast: &'a S, unicast: Option<&'a S>) -> &'a S {
    if message.flags & SdMessage::FLAG_UNICAST != 0 {
        unicast.unwrap_or(multicast)
    } else {
        multicast
    }
}

/// Execute an action
async fn execute_action<U: UdpSocket, T: TcpStream>(
    sd_multicast_socket: &U,
    sd_unicast_socket: Option<&U>,
    _config: &RuntimeConfig,
    state: &mut RuntimeState,
    action: Action,
    pending_responses: &mut FuturesUnordered<
        std::pin::Pin<Box<dyn Future<Output = (PendingServerResponse, ServerReply)> + Send>>,
    >,
    tcp_pool: &Arc<TcpConnectionPool<T>>,
) {
    match action {
        Action::SendSd {
            mut message,
            target,
        } => {
            // Session counter and Reboot flag per channel (feat_req_someipsd_41, _765)
            let session_id = state.next_sd_session_id(&mut message);
            let entry_types: Vec<String> = message
                .entries
                .iter()
                .map(|e| {
                    format!(
                        "{:?} {}:{:04X} v{} EG:{:04X}",
                        e.entry_type, e.service_id, e.instance_id, e.major_version, e.eventgroup_id
                    )
                })
                .collect();
            tracing::debug!(
                "[{:?}] Sending SD to {} ({}): session_id={}, {} entries: {:?}",
                tokio::time::Instant::now(),
                target,
                if message.flags & SdMessage::FLAG_UNICAST != 0 {
                    "unicast"
                } else {
                    "multicast"
                },
                session_id,
                message.entries.len(),
                entry_types
            );
            let data = message.serialize(session_id);
            let socket = sd_send_socket(&message, sd_multicast_socket, sd_unicast_socket);
            if let Err(e) = socket.send_to(&data, target).await {
                tracing::error!("Failed to send SD message: {}", e);
            }
        }
        Action::NotifyFound {
            key: found_key,
            endpoints,
            sd_endpoint,
        } => {
            // Notify all matching find requests and stop them: no further FindService
            // is sent once the corresponding OfferService arrived (feat_req_someipsd_867)
            state.find_requests.retain(|req_key, request| {
                if !req_key.matches(found_key) {
                    return true;
                }
                let _ = request.notify.try_send(ServiceFound {
                    key: found_key,
                    offered_endpoints: endpoints.clone(),
                    sd_endpoint,
                });
                false
            });
        }
        Action::SendClientMessage {
            data,
            target,
            transport,
        } => {
            // Use TCP or UDP based on transport determined by the discovered service endpoint
            tracing::debug!(
                "SendClientMessage: target={}, transport={:?}, data_len={}",
                target,
                transport,
                data.len()
            );
            if transport == Transport::Tcp {
                // Send via TCP connection pool (establishes connection if needed)
                tracing::debug!("Sending via TCP pool to {}", target);
                if let Err(e) = tcp_pool.send(target, data.clone()).await {
                    tracing::error!("Failed to send client SOME/IP message via TCP: {}", e);
                    client::fail_unsent_call(&data, e.into(), &mut state.pending_calls);
                }
            } else {
                // Client messages use dedicated client RPC socket (NOT SD socket)
                // Per feat_req_someip_676: Port 30490 is only for SD, not for RPC
                if let Err(e) = state
                    .client_rpc_tx
                    .send(RpcSendMessage { data, to: target })
                    .await
                {
                    tracing::error!("Failed to send client SOME/IP message via UDP: {}", e);
                }
            }
        }
        Action::SendServerMessage {
            service_key,
            data,
            target,
            transport,
        } => {
            // Server messages use the service's method transport (UDP or TCP)
            if let Some(offered) = state.offered.get(&service_key) {
                let method_transport = match transport {
                    crate::config::Transport::Tcp => offered.tcp.as_ref().map(|t| &t.sender),
                    crate::config::Transport::Udp => offered.udp.as_ref().map(|u| &u.sender),
                };
                if let Some(method_transport) = method_transport {
                    if let Err(e) = method_transport.send(data, target).await {
                        tracing::error!("Failed to send server message via {:?}: {}", transport, e);
                    }
                } else {
                    tracing::error!(
                        "Service {:04x}:{:04x} does not have {:?} transport configured",
                        service_key.service_id,
                        service_key.instance_id,
                        transport
                    );
                }
            } else {
                tracing::error!(
                    "Attempted to send server message for unknown service {:04x}:{:04x}",
                    service_key.service_id,
                    service_key.instance_id
                );
            }
        }
        Action::TrackServerResponse { context, receiver } => {
            let fut = Box::pin(async move {
                // Responder vanished without replying (e.g. its sender was dropped):
                // answer with a generic E_NOT_OK so the client is not left hanging.
                let reply = receiver
                    .await
                    .unwrap_or(ServerReply::Refused(crate::ApplicationError::NotOk));
                (context, reply)
            });
            pending_responses.push(fut);
        }
        Action::ResetPeerTcpConnections {
            peer,
            server_ports,
            client_endpoints,
        } => {
            // Close TCP connections related to the rebooted peer
            tracing::info!(
                "Detected reboot of peer {}, closing TCP connections: server_ports={:?}, client_endpoints={:?}",
                peer,
                server_ports,
                client_endpoints
            );

            // Close exactly the client-side TCP connections that belonged to removed
            // services (identified by their TCP SocketAddr).  We do NOT use
            // close_all_to_peer(peer_ip) because in a split-server topology the TCP
            // host may be shared by services from different SD peers; closing by IP
            // would incorrectly terminate connections to unrelated services.
            // Per feat_req_someipsd_872: reset TCP state on peer reboot.
            tcp_pool.close_endpoints(&client_endpoints);

            // Close server-side TCP connections from this peer (only specific ports)
            // These are connections FROM the peer TO our services
            // For each offered service with a TCP server, tell it to close specific connections
            if !server_ports.is_empty() {
                for offered in state.offered.values() {
                    if let Some(tcp) = &offered.tcp {
                        // Non-blocking send - channel might be full or closed
                        // Send (peer_ip, server_ports) tuple
                        match tcp.close_peer_tx.try_send((peer, server_ports.clone())) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => tracing::warn!(
                                "TCP close-peer channel full, not resetting server connections from {} (ports {:?})",
                                peer,
                                server_ports
                            ),
                            Err(mpsc::error::TrySendError::Closed(_)) => tracing::debug!(
                                "TCP close-peer channel closed, not resetting server connections from {}",
                                peer
                            ),
                        }
                    }
                }
            }
        }
        Action::EmitSdEvent { event } => {
            // Send event to all SD monitors.
            // Closed receiver => evict the monitor; full channel => drop this event only.
            state
                .sd_monitors
                .retain(|monitor| match monitor.try_send(event.clone()) {
                    Ok(()) => true,
                    Err(mpsc::error::TrySendError::Full(dropped)) => {
                        tracing::warn!("SD monitor channel full, dropping SD event {:?}", dropped);
                        true
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => false,
                });
        }
    }
}

/// Handle an SD message
fn handle_sd_message(
    header: &Header,
    cursor: &mut &[u8],
    from: SocketAddrV4,
    state: &mut RuntimeState,
    expect_unicast_flag: Option<bool>,
) -> Option<Vec<Action>> {
    // Per feat_req_someipsd_41 / feat_req_someip_649: session_id=0 is reserved and
    // must be silently dropped.
    if header.session_id == 0 {
        tracing::warn!(
            "SD message from {} has session_id=0 (reserved); dropping",
            from
        );
        return None;
    }

    // Parse SD payload
    let sd_message = SdMessage::parse(cursor)?;

    // In dual-socket mode, verify the unicast flag matches the receiving socket
    if let Some(expected_unicast) = expect_unicast_flag {
        let is_unicast = (sd_message.flags & SdMessage::FLAG_UNICAST) != 0;
        if is_unicast != expected_unicast {
            tracing::warn!(
                "SD message from {} has unexpected unicast flag (expected={}, actual={}); dropping",
                from,
                expected_unicast,
                is_unicast,
            );
            return None;
        }
    }

    tracing::trace!(
        "Received SD message from {} with {} entries",
        from,
        sd_message.entries.len()
    );

    let mut actions = Vec::new();

    // Extract session info and check for peer reboot
    let peer_ip = *from.ip();
    if let Some(reboot_actions) = detect_and_handle_peer_reboot(header, &sd_message, peer_ip, state)
    {
        actions.extend(reboot_actions);
    }

    // Process SD entries - new Offers will re-add services after reboot clear
    process_sd_entries(&sd_message, from, state, &mut actions);

    // Cluster multiple SendSd actions with SD messages going to the same target
    // This prevents duplicate session IDs and reboot detection issues
    actions = cluster_sd_actions(actions);

    if actions.is_empty() {
        None
    } else {
        Some(actions)
    }
}

/// Detect peer reboot and handle all consequences
///
/// Returns actions to execute (TCP connection resets, etc.)
fn detect_and_handle_peer_reboot(
    header: &Header,
    sd_message: &SdMessage,
    peer_ip: Ipv4Addr,
    state: &mut RuntimeState,
) -> Option<Vec<Action>> {
    // Extract session info for reboot detection (feat_req_someipsd_764, feat_req_someipsd_765)
    let peer_reboot_flag = (sd_message.flags & SdMessage::FLAG_REBOOT) != 0;
    let peer_unicast_flag = (sd_message.flags & SdMessage::FLAG_UNICAST) != 0;
    let session_id = header.session_id;

    // Determine the channel type based on the UNICAST flag in the SD message
    // Per feat_req_someipsd_765, each peer has separate session counters for:
    // - Multicast channel (FLAG_UNICAST = 0)
    // - Unicast channel (FLAG_UNICAST = 1)
    let channel = if peer_unicast_flag {
        SdChannel::Unicast
    } else {
        SdChannel::Multicast
    };

    tracing::debug!(
        "[{:?}] SD from {} on {:?} channel: session_id={}, reboot_flag={}, entries: {:}",
        tokio::time::Instant::now(),
        peer_ip,
        channel,
        session_id,
        peer_reboot_flag,
        sd_message
            .entries
            .iter()
            .map(|e| format!("{e}"))
            .collect::<Vec<_>>()
            .join(", "),
    );

    // Check for peer reboot using proper session tracking
    tracing::debug!(
        "Checking reboot for peer_ip={} on {:?} channel",
        peer_ip,
        channel
    );
    let peer_state = state.peer_sessions.entry(peer_ip).or_default();
    let reboot_detected = peer_state.check_reboot_and_reset(channel, session_id, peer_reboot_flag);

    if reboot_detected {
        tracing::info!("Detected reboot of peer {}", peer_ip);
        Some(handle_peer_reboot(peer_ip, state))
    } else {
        None
    }
}

/// Handle all consequences of a peer reboot
///
/// Per feat_req_someipsd_871: Services shall be expired if not updated after reboot.
/// Per feat_req_someipsd_872: TCP connections to rebooted peer shall be reset.
///
/// Returns actions to execute (SD monitor events, TCP connection resets)
fn handle_peer_reboot(peer_ip: Ipv4Addr, state: &mut RuntimeState) -> Vec<Action> {
    let mut actions = Vec::new();

    // Expire services (notifying SD monitors) and collect TCP ports to close
    let (has_kept_subscriptions, removed_service_tcp_endpoints) =
        expire_services_from_rebooted_peer(peer_ip, state, &mut actions);

    // Expire server-side subscriptions and collect TCP ports to close
    let expired_tcp_ports = expire_server_subscriptions_from_rebooted_peer(peer_ip, state);

    // Expire client-side subscriptions
    expire_client_subscriptions_to_rebooted_peer(peer_ip, state);

    // Queue TCP connection reset action
    queue_tcp_reset_for_rebooted_peer(
        peer_ip,
        has_kept_subscriptions,
        expired_tcp_ports,
        removed_service_tcp_endpoints,
        &mut actions,
    );

    actions
}

/// Expire services from a rebooted peer
///
/// Queues a `ServiceExpired` SD event for every removed service.
///
/// Returns (has_kept_subscriptions, removed_service_tcp_endpoints). TCP endpoints
/// that a remaining discovered service still offers are not returned.
fn expire_services_from_rebooted_peer(
    peer_ip: Ipv4Addr,
    state: &mut RuntimeState,
    actions: &mut Vec<Action>,
) -> (bool, Vec<SocketAddrV4>) {
    tracing::debug!("Expiring services from rebooted peer {}", peer_ip);

    // Find all services from this peer.
    // A service is "from this peer" when any of its transport endpoints resolve to
    // `peer_ip`, OR when the SD OfferService message itself came from `peer_ip`
    // (split-server case: SD host and TCP/UDP host are at different IPs).
    let mut services_to_remove = Vec::new();
    for entry in state.discovered.iter() {
        // The SD source IP is the canonical owner of a service. In a split-server
        // topology the TCP/UDP transport endpoints may be on a different host; using
        // those IPs would incorrectly expire services that merely share a TCP host
        // with the rebooted peer.
        let is_from_peer = *entry.value().sd_endpoint.ip() == peer_ip;
        if is_from_peer {
            services_to_remove.push(*entry.key());
        }
    }

    let mut has_kept_subscriptions = false;
    let mut removed_service_tcp_endpoints: Vec<SocketAddrV4> = Vec::new();

    for key in services_to_remove {
        // Check if we should keep this service (has subscriptions with pending ACKs)
        let should_keep_service = state.subscriptions.get(&key).is_some_and(|subs| {
            subs.iter().any(|sub| {
                let pending_key = PendingSubscriptionKey {
                    service_id: key.service_id,
                    instance_id: key.instance_id,
                    major_version: key.major_version,
                    eventgroup_id: sub.eventgroup_id,
                };
                state.pending_subscriptions.contains_key(&pending_key)
            })
        });

        if should_keep_service {
            // Keep the service AND subscription (server knows about both)
            has_kept_subscriptions = true;
            tracing::debug!(
                "Keeping service {:04X}:{:04X} and subscription (has pending ACK, server knows about it)",
                key.service_id,
                key.instance_id
            );
        } else {
            // Remove service and subscription
            if let Some((_, svc)) = state.discovered.remove(&key) {
                tracing::debug!(
                    "Removed service {:04X}:{:04X} from peer {} (not yet re-offered after reboot)",
                    key.service_id,
                    key.instance_id,
                    peer_ip
                );

                // Collect TCP endpoint of this service for connection cleanup.
                // We store the full SocketAddr (not just port) so that in split-server
                // topologies the TCP connection can be found by its actual remote IP.
                match svc.offered_endpoints {
                    OfferedEndpoints::TcpOnly(ep) => {
                        removed_service_tcp_endpoints.push(ep);
                        tracing::debug!(
                            "Marking TCP endpoint {} for closure (service {:04X}:{:04X} removed)",
                            ep,
                            key.service_id,
                            key.instance_id
                        );
                    }
                    OfferedEndpoints::UdpOnly(_) => { /* no TCP endpoint to track */ }
                    OfferedEndpoints::Both { udp: _, tcp } => {
                        removed_service_tcp_endpoints.push(tcp);
                        tracing::debug!(
                            "Marking TCP endpoint {} for closure (service {:04X}:{:04X} removed)",
                            tcp,
                            key.service_id,
                            key.instance_id
                        );
                    }
                }

                state.find_requests.remove(&key);
                state.subscriptions.remove(&key);

                // Emit SD event to monitors
                actions.push(Action::EmitSdEvent {
                    event: crate::SdEvent::ServiceExpired {
                        service_id: key.service_id,
                        instance_id: key.instance_id,
                    },
                });
            }
        }
    }

    // A pooled TCP connection is keyed by the remote endpoint, so it is shared with
    // every other service offered on that endpoint (feat_req_someip_644) — in a
    // split-server topology also with services announced by other SD peers. Only
    // reset endpoints that no remaining discovered service uses.
    removed_service_tcp_endpoints.retain(|tcp_endpoint| {
        let in_use = is_tcp_endpoint_in_use(state, *tcp_endpoint);
        if in_use {
            tracing::debug!(
                "Keeping TCP endpoint {} open: still used by another discovered service",
                tcp_endpoint
            );
        }
        !in_use
    });

    (has_kept_subscriptions, removed_service_tcp_endpoints)
}

/// Expire server-side subscriptions from a rebooted client
///
/// Returns TCP ports of expired subscriptions
fn expire_server_subscriptions_from_rebooted_peer(
    peer_ip: Ipv4Addr,
    state: &mut RuntimeState,
) -> Vec<u16> {
    tracing::debug!("Expiring subscriptions from rebooted peer {}", peer_ip);

    let mut expired_tcp_ports: Vec<u16> = Vec::new();
    let subscriber_keys: Vec<_> = state.server_subscribers.keys().copied().collect();

    for key in subscriber_keys {
        if let Some(subs) = state.server_subscribers.get_mut(&key) {
            let before_count = subs.len();
            // Collect ports of TCP subscriptions from this peer before removing
            for sub in subs.iter() {
                if *sub.endpoint.ip() == peer_ip && sub.transport == Transport::Tcp {
                    expired_tcp_ports.push(sub.endpoint.port());
                }
            }
            subs.retain(|sub| *sub.endpoint.ip() != peer_ip);
            let removed = before_count - subs.len();
            if removed > 0 {
                tracing::debug!(
                    "Removed {} subscription(s) from peer {} for service {:04X}:{:04X}",
                    removed,
                    peer_ip,
                    key.service_id,
                    key.instance_id
                );
            }
        }
    }
    state.server_subscribers.retain(|_, subs| !subs.is_empty());

    expired_tcp_ports
}

/// Expire client-side subscriptions to a rebooted server
///
/// Subscriptions with pending ACKs are NOT expired - the server knows about them.
fn expire_client_subscriptions_to_rebooted_peer(peer_ip: Ipv4Addr, state: &mut RuntimeState) {
    tracing::debug!(
        "Expiring client-side subscriptions for rebooted peer {}",
        peer_ip
    );

    let subscriptions_to_remove: Vec<_> = state
        .subscriptions
        .iter()
        .filter_map(|(key, subs)| {
            // Check if this subscription is to the rebooted peer
            if let Some(svc) = state.discovered.get(key) {
                // Same rule as expire_services_from_rebooted_peer: SD source IP only.
                let is_from_peer = *svc.sd_endpoint.ip() == peer_ip;
                if is_from_peer {
                    // Check if ANY eventgroup in this subscription is pending ACK
                    // If so, don't expire - the server knows about this subscription
                    let has_pending = subs.iter().any(|sub| {
                        let pending_key = PendingSubscriptionKey {
                            service_id: key.service_id,
                            instance_id: key.instance_id,
                            major_version: key.major_version,
                            eventgroup_id: sub.eventgroup_id,
                        };
                        state.pending_subscriptions.contains_key(&pending_key)
                    });

                    if has_pending {
                        tracing::debug!(
                            "Not expiring subscription {:04X}:{:04X} - has pending ACK (server knows about it)",
                            key.service_id,
                            key.instance_id
                        );
                    } else {
                        return Some(*key);
                    }
                }
            }
            None
        })
        .collect();

    for key in subscriptions_to_remove {
        if let Some(subs) = state.subscriptions.remove(&key) {
            let count = subs.len();
            tracing::debug!(
                "Expired {} subscription(s) to {:04X}:{:04X} (peer {} rebooted)",
                count,
                key.service_id,
                key.instance_id,
                peer_ip
            );
        }
    }
}

/// Queue TCP connection reset action for a rebooted peer
fn queue_tcp_reset_for_rebooted_peer(
    peer_ip: Ipv4Addr,
    has_kept_subscriptions: bool,
    expired_tcp_ports: Vec<u16>,
    removed_service_tcp_endpoints: Vec<SocketAddrV4>,
    actions: &mut Vec<Action>,
) {
    if has_kept_subscriptions {
        tracing::debug!(
            "Keeping TCP pool open for peer {} - have subscriptions with pending ACKs, but closing: server_ports={:?}, client_endpoints={:?}",
            peer_ip,
            expired_tcp_ports,
            removed_service_tcp_endpoints
        );
        // Close specific connections:
        // - Server-side: expired_tcp_ports (connections FROM peer on these local ports)
        // - Client-side: removed_service_tcp_endpoints (connections TO these service endpoints)
        // Do NOT close entire client pool - new connections exist for kept subscriptions
        if !expired_tcp_ports.is_empty() || !removed_service_tcp_endpoints.is_empty() {
            tracing::debug!(
                "Closing expired TCP connections from peer {}: server_ports={:?}, client_endpoints={:?}",
                peer_ip,
                expired_tcp_ports,
                removed_service_tcp_endpoints
            );
            actions.push(Action::ResetPeerTcpConnections {
                peer: peer_ip,
                server_ports: expired_tcp_ports,
                client_endpoints: removed_service_tcp_endpoints,
            });
        }
        tracing::debug!("Keeping TCP pool open - have subscriptions with pending ACKs");
    } else {
        tracing::debug!(
            "Closing ALL TCP connections from peer {} (no subscriptions with pending ACKs, safe to reset entire pool)",
            peer_ip
        );
        // No subscriptions kept — close connections to the removed services
        actions.push(Action::ResetPeerTcpConnections {
            peer: peer_ip,
            server_ports: expired_tcp_ports,
            client_endpoints: removed_service_tcp_endpoints,
        });
    }
}

/// Process SD entries in a message
fn process_sd_entries(
    sd_message: &SdMessage,
    from: SocketAddrV4,
    state: &mut RuntimeState,
    actions: &mut Vec<Action>,
) {
    for entry in &sd_message.entries {
        match entry.entry_type {
            SdEntryType::OfferService => {
                if entry.is_stop() {
                    handle_sd_stop_offer(entry, state, actions);
                } else {
                    handle_offer(entry, sd_message, from, state, actions);
                }
            }
            SdEntryType::FindService => {
                handle_find_request(entry, from, state);
            }
            SdEntryType::SubscribeEventgroup => {
                if entry.is_stop() {
                    handle_unsubscribe_request(entry, sd_message, from, state);
                } else {
                    handle_subscribe_request(entry, sd_message, from, state);
                }
            }
            SdEntryType::SubscribeEventgroupAck => {
                if entry.is_stop() {
                    handle_subscribe_nack(entry, state);
                } else {
                    handle_subscribe_ack(entry, state);
                }
            }
        }
    }
}

/// Cluster multiple `SendSd` actions going to the same target into a single SD message
///
/// This prevents duplicate session IDs when responding to multi-entry SD messages
/// (e.g., client sends Subscribe for multiple eventgroups, server responds with
/// multiple Acks in ONE SD message instead of separate messages with different session IDs)
///
/// **Important:** When merging messages, option indices in entries are recalculated to point
/// to the correct positions in the merged option array. Option indices are `u8` on the wire,
/// so a message that cannot be merged without an index exceeding 255 starts a new SD message
/// for the same target instead. Likewise, a merge that would push the SD payload past
/// [`MAX_SD_PAYLOAD_LEN`] starts a new SD message, so clustering never makes a datagram
/// that needs IP fragmentation.
pub fn cluster_sd_actions(actions: Vec<Action>) -> Vec<Action> {
    use std::collections::HashMap;

    let mut sd_by_target: HashMap<SocketAddrV4, Vec<SdMessage>> = HashMap::new();
    let mut other_actions = Vec::new();

    for action in actions {
        match action {
            Action::SendSd { message, target } => {
                let clusters = sd_by_target.entry(target).or_default();

                // Merge into the latest message for this target if the merged payload fits
                // into one UDP datagram and every rebased index fits
                let merge = clusters.last_mut().and_then(|clustered| {
                    if !fits_udp_payload(clustered, &message) {
                        return None;
                    }
                    let entries = rebase_option_indices(
                        &message.entries,
                        clustered.options.len(),
                        message.options.len(),
                    )?;
                    Some((clustered, entries))
                });

                match merge {
                    Some((clustered, entries)) => {
                        clustered.options.extend(message.options);
                        for sd_entry in entries {
                            clustered.add_entry(sd_entry);
                        }
                    }
                    // First message for this target, or the merge would exceed the UDP
                    // payload limit or overflow the u8 option indices: keep it as its own
                    // message with its own indices
                    None => clusters.push(message),
                }
            }
            other => other_actions.push(other),
        }
    }

    // Convert clustered SD messages back to actions
    other_actions.extend(sd_by_target.into_iter().flat_map(|(target, messages)| {
        messages
            .into_iter()
            .map(move |message| Action::SendSd { message, target })
    }));

    other_actions
}

/// SOME/IP payload limit over UDP (feat_req_someip_318, feat_req_someip_166): SOME/IP
/// messages must not be fragmented, so a clustered SD payload stays within 1400 bytes.
const MAX_SD_PAYLOAD_LEN: usize = 1400;

/// Whether appending the entries and options of `message` to `clustered` keeps the SD
/// payload within [`MAX_SD_PAYLOAD_LEN`].
fn fits_udp_payload(clustered: &SdMessage, message: &SdMessage) -> bool {
    let added = message.entries.len() * SdEntry::SIZE
        + message.options.iter().map(SdOption::size).sum::<usize>();
    clustered.payload_len() + added <= MAX_SD_PAYLOAD_LEN
}

/// Rebase the option indices of `entries` by `offset` (the number of options already in the
/// target message), for a message contributing `num_options` options.
///
/// Returns `None` if the merged option array or any rebased index would not be addressable
/// by the `u8` option index field.
fn rebase_option_indices(
    entries: &[SdEntry],
    offset: usize,
    num_options: usize,
) -> Option<Vec<SdEntry>> {
    const MAX_OPTIONS: usize = u8::MAX as usize + 1;
    if offset + num_options > MAX_OPTIONS {
        return None;
    }
    let rebase = |index: u8| u8::try_from(usize::from(index) + offset).ok();

    entries
        .iter()
        .map(|entry| {
            let mut sd_entry = entry.clone();
            if sd_entry.num_options_1 > 0 {
                sd_entry.index_1st_option = rebase(sd_entry.index_1st_option)?;
            }
            if sd_entry.num_options_2 > 0 {
                sd_entry.index_2nd_option = rebase(sd_entry.index_2nd_option)?;
            }
            Some(sd_entry)
        })
        .collect()
}

/// Handle a command from a handle
fn handle_command(cmd: Command, state: &mut RuntimeState) -> Option<Vec<Action>> {
    let mut actions = Vec::new();

    match cmd {
        Command::Find {
            service_id,
            instance_id,
            major_version,
            notify,
        } => {
            client::handle_find(
                service_id,
                instance_id,
                major_version,
                notify,
                state,
                &mut actions,
            );
        }

        Command::Call {
            service_id,
            interface_version,
            method_id,
            payload,
            response,
            target_endpoint,
            target_transport,
        } => {
            client::handle_call(
                service_id,
                interface_version,
                method_id,
                &payload,
                response,
                target_endpoint,
                target_transport,
                state,
                &mut actions,
            );
        }

        Command::FireAndForget {
            service_id,
            interface_version,
            method_id,
            payload,
            target_endpoint,
            target_transport,
        } => {
            client::handle_fire_and_forget(
                service_id,
                interface_version,
                method_id,
                &payload,
                target_endpoint,
                target_transport,
                state,
                &mut actions,
            );
        }

        // Subscribe is handled separately in runtime_task for async TCP connection
        Command::Subscribe { .. } => {}

        Command::RegisterEvent {
            service_id,
            instance_id,
            major_version,
            event_id,
            response,
        } => {
            let result = server::handle_register_event(
                service_id,
                instance_id,
                major_version,
                event_id,
                state,
            );
            let _ = response.send(result);
        }

        Command::Notify {
            service_id,
            instance_id,
            major_version,
            eventgroup_ids,
            event_id,
            payload,
        } => {
            server::handle_notify(
                service_id,
                instance_id,
                major_version,
                &eventgroup_ids,
                event_id,
                &payload,
                state,
                &mut actions,
            );
        }

        Command::MonitorSd { events } => {
            state.sd_monitors.push(events);
        }

        // These are handled separately in runtime_task for async socket creation
        Command::Shutdown | Command::Offer { .. } => {}
    }

    if actions.is_empty() {
        None
    } else {
        Some(actions)
    }
}

/// Apply, in order, every pending teardown whose preceding commands have all
/// been received (`after_commands <= received_commands`).
///
/// Teardowns arrive in `after_commands` order, so this stops at the first one
/// that still has to wait.
fn take_due_teardowns(
    pending: &mut VecDeque<SequencedTeardown>,
    received_commands: u64,
    state: &mut RuntimeState,
) -> Vec<Action> {
    let mut actions = Vec::new();
    while pending
        .front()
        .is_some_and(|t| t.after_commands <= received_commands)
    {
        if let Some(teardown) = pending.pop_front() {
            actions.extend(handle_teardown(teardown.command, state));
        }
    }
    actions
}

/// Handle a teardown command from a dropped handle
fn handle_teardown(cmd: TeardownCommand, state: &mut RuntimeState) -> Vec<Action> {
    let mut actions = Vec::new();

    match cmd {
        TeardownCommand::StopOffer {
            service_id,
            instance_id,
            major_version,
        } => {
            server::handle_stop_offer(service_id, instance_id, major_version, state, &mut actions);
        }

        TeardownCommand::Unsubscribe {
            service_id,
            instance_id,
            major_version,
            eventgroup_id,
            subscription_id,
        } => {
            client::handle_unsubscribe(
                service_id,
                instance_id,
                major_version,
                eventgroup_id,
                subscription_id,
                state,
            );
        }
    }

    actions
}

/// Handle periodic tasks
fn handle_periodic(state: &mut RuntimeState) -> Option<Vec<Action>> {
    use tokio::time::Instant;

    let mut actions = Vec::new();
    let now = Instant::now();
    let offer_interval = Duration::from_millis(state.config.cyclic_offer_delay);

    // Capture values before mutable borrow
    let sd_flags = state.sd_flags(false); // Multicast periodic messages, so FLAG_UNICAST=0
    let offer_ttl = state.config.offer_ttl;
    let find_ttl = state.config.find_ttl;
    let sd_multicast = state.config.sd_multicast_addr();

    // Cyclic offers (only for services that are announcing)
    for (key, offered) in &mut state.offered {
        // Skip services that are bound but not announcing
        if !offered.is_announcing {
            continue;
        }

        let elapsed = now.duration_since(offered.last_offer);
        tracing::debug!(
            "[{:?}] [OFFER] Checking cyclic offer for {}:{:04X} v{}: elapsed={:?}ms, interval={:?}ms",
            now,
            key.service_id,
            key.instance_id,
            key.major_version,
            elapsed.as_millis(),
            offer_interval.as_millis()
        );

        if elapsed >= offer_interval / 2 {
            offered.last_offer = now;
            tracing::debug!(
                "[OFFER] [{:?}] Sending cyclic offer for {}:{:04X} v{}",
                now,
                key.service_id,
                key.instance_id,
                key.major_version
            );

            let msg = build_offer_message(
                *key,
                offered,
                sd_flags,
                offer_ttl,
                state.config.unicast_ip(),
            );

            actions.push(Action::SendSd {
                message: msg,
                target: sd_multicast,
            });
        }
    }

    // Find request repetitions
    let find_interval = Duration::from_millis(state.config.cyclic_offer_delay);
    let mut expired_finds = Vec::new();

    for (key, find_req) in &mut state.find_requests {
        if find_req.repetitions_left > 0 && now.duration_since(find_req.last_find) >= find_interval
        {
            find_req.last_find = now;
            find_req.repetitions_left -= 1;

            let msg = build_find_message(*key, sd_flags, find_ttl);

            actions.push(Action::SendSd {
                message: msg,
                target: sd_multicast,
            });
        } else if find_req.repetitions_left == 0 {
            expired_finds.push(*key);
        }
    }

    for key in expired_finds {
        state.find_requests.remove(&key);
    }

    // Check for expired discovered services
    let mut expired_discovered = Vec::new();
    for entry in state.discovered.iter() {
        if !entry.is_alive() {
            expired_discovered.push(*entry.key());
        }
    }

    let mut expired_tcp_endpoints: Vec<SocketAddrV4> = Vec::new();
    for key in expired_discovered {
        if let Some((_, service)) = state.discovered.remove(&key) {
            // Also clear any cached subscriptions to this service since it's no longer
            // available, telling the server (which may still run) to stop sending.
            if let Some(subscriptions) = state.subscriptions.remove(&key) {
                client::stop_removed_udp_subscriptions(
                    state,
                    key,
                    &subscriptions,
                    service.sd_endpoint,
                );
            }

            if let OfferedEndpoints::TcpOnly(tcp) | OfferedEndpoints::Both { tcp, .. } =
                service.offered_endpoints
                && !expired_tcp_endpoints.contains(&tcp)
            {
                expired_tcp_endpoints.push(tcp);
            }

            // Emit SD event to monitors
            actions.push(Action::EmitSdEvent {
                event: crate::SdEvent::ServiceExpired {
                    service_id: key.service_id,
                    instance_id: key.instance_id,
                },
            });
        }
    }

    // feat_req_someip_679: close the client TCP connection once all services using it
    // timed out. The pooled connection is shared by every service offered on the same
    // endpoint (feat_req_someip_644), so keep it while any discovered service still uses it.
    for tcp_endpoint in expired_tcp_endpoints {
        if !is_tcp_endpoint_in_use(state, tcp_endpoint) {
            tracing::debug!(
                "Queuing TCP cleanup for {} (all services using it timed out)",
                tcp_endpoint
            );
            actions.push(Action::ResetPeerTcpConnections {
                peer: *tcp_endpoint.ip(),
                server_ports: Vec::new(), // We're the client, not the server
                client_endpoints: vec![tcp_endpoint],
            });
        }
    }

    // Expire stale server-side subscriptions (feat_req_someipsd_445)
    // Remove subscriptions whose TTL has elapsed without renewal
    // Note: expires_at=None means infinite TTL (0xFFFFFF) per feat_req_someipsd_431
    for subscribers in state.server_subscribers.values_mut() {
        let before_count = subscribers.len();
        subscribers.retain(|sub| match sub.expires_at {
            None => true, // Infinite TTL - never expires
            Some(expires_at) if now >= expires_at => {
                tracing::debug!("Subscription from {} expired (TTL elapsed)", sub.endpoint);
                false
            }
            Some(_) => true,
        });
        let expired_count = before_count - subscribers.len();
        if expired_count > 0 {
            tracing::debug!("{} subscription(s) expired", expired_count);
        }
    }

    // Clean up empty subscription entries
    state
        .server_subscribers
        .retain(|_, subscribers| !subscribers.is_empty());

    // Cluster SD actions going to the same target to prevent duplicate session IDs
    // This is especially important for cyclic offers when multiple services are offered
    actions = cluster_sd_actions(actions);

    if actions.is_empty() {
        None
    } else {
        Some(actions)
    }
}

/// Flush pending initial offers - sends all queued offers in one clustered message
///
/// This is called when the flush deadline is reached (~50ms after first offer).
/// Clustering prevents multiple session IDs when starting multiple services quickly.
fn flush_pending_initial_offers(
    config: &RuntimeConfig,
    state: &mut RuntimeState,
) -> Option<Vec<Action>> {
    if state.pending_initial_offers.is_empty() {
        state.pending_offers_deadline = None;
        return None;
    }

    let sd_flags = state.sd_flags(false); // Multicast
    let target = config.sd_multicast_addr();
    let mut actions = Vec::new();

    // Build one offer message per pending offer; clustering merges them into as few SD
    // messages as the UDP payload limit and the u8 option indices allow
    for key in &state.pending_initial_offers {
        if let Some(offered) = state.offered.get_mut(key) {
            offered.last_offer = tokio::time::Instant::now();
            let message = build_offer_message(
                *key,
                offered,
                sd_flags,
                config.offer_ttl,
                config.unicast_ip(),
            );
            actions.push(Action::SendSd { message, target });
        }
    }

    tracing::debug!(
        "[OFFER] Flushing {} pending initial offers (clustered SD message)",
        state.pending_initial_offers.len()
    );

    state.pending_initial_offers.clear();
    state.pending_offers_deadline = None;

    Some(cluster_sd_actions(actions))
}

/// Send `StopOffer` for all offered services (on shutdown)
async fn send_stop_offers<U: UdpSocket>(
    sd_socket: &U,
    config: &RuntimeConfig,
    state: &mut RuntimeState,
) {
    if state.offered.is_empty() {
        return;
    }

    let mut msg = SdMessage::new(state.sd_flags(false));
    for (key, offered) in &state.offered {
        msg.add_entry(SdEntry::stop_offer_service(
            (*key).into(),
            offered.minor_version,
        ));
    }

    let session_id = state.next_multicast_session_id();
    let data = msg.serialize(session_id);
    let target = config.sd_multicast_addr();
    if let Err(e) = sd_socket.send_to(&data, target).await {
        tracing::warn!(
            "Failed to send shutdown StopOffer for {} service(s) to {}: {}; peers keep them until TTL expiry",
            state.offered.len(),
            target,
            e
        );
    }
}

// ============================================================================
// UNIT TESTS
// ============================================================================

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::runtime::state::{OfferedService, RpcTransportSender, TcpRpc, UdpRpc};
    use crate::wire::{L4Protocol, SdOption};

    const TARGET_A: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(192, 168, 0, 10), 30490);
    const TARGET_B: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(192, 168, 0, 20), 30490);

    /// Unicast SD must leave from the unicast socket in dual-socket mode so its source IP is
    /// `sd_unicast`; multicast SD (with or without Reboot) always uses the multicast socket.
    #[test]
    fn sd_send_socket_follows_unicast_flag() {
        let unicast_msg = SdMessage::new(SdMessage::FLAG_UNICAST | SdMessage::FLAG_REBOOT);
        let multicast_msgs = [SdMessage::new(SdMessage::FLAG_REBOOT), SdMessage::new(0)];

        assert_eq!(
            *sd_send_socket(&unicast_msg, &"multicast", Some(&"unicast")),
            "unicast"
        );
        assert_eq!(
            *sd_send_socket(&unicast_msg, &"multicast", None),
            "multicast",
            "single-socket mode sends unicast SD on the only socket"
        );
        for message in &multicast_msgs {
            assert_eq!(
                *sd_send_socket(message, &"multicast", Some(&"unicast")),
                "multicast",
                "flags {:#04X}",
                message.flags
            );
        }
    }

    fn endpoint(last_octet: u8, port: u16) -> SdOption {
        SdOption::Ipv4Endpoint {
            addr: Ipv4Addr::new(10, 0, 0, last_octet),
            port,
            protocol: L4Protocol::Udp,
        }
    }

    /// Smallest serializable option (3 bytes), distinguished by `tag`: 256 of them fit into
    /// one UDP-sized SD message, so tests can reach the u8 option-index limit.
    fn tiny_option(tag: u8) -> SdOption {
        SdOption::Unknown {
            option_type: tag,
            data: Bytes::new(),
        }
    }

    /// Ack entry referencing `num_1` options at `idx_1` (run 1) and `num_2` at `idx_2` (run 2).
    fn ack_entry(eventgroup_id: u16, idx_1: u8, num_1: u8, idx_2: u8, num_2: u8) -> SdEntry {
        let service = crate::wire::ServiceInstanceIds {
            service_id: 0x1234,
            instance_id: 0x0001,
            major_version: 1,
        };
        let subscribe = SdEntry::subscribe_eventgroup(service, eventgroup_id, 3, 0);
        let mut entry = SdEntry::subscribe_eventgroup_ack(&subscribe, subscribe.ttl);
        entry.index_1st_option = idx_1;
        entry.num_options_1 = num_1;
        entry.index_2nd_option = idx_2;
        entry.num_options_2 = num_2;
        entry
    }

    fn send_sd(
        flags: u8,
        entries: Vec<SdEntry>,
        options: Vec<SdOption>,
        target: SocketAddrV4,
    ) -> Action {
        let mut message = SdMessage::new(flags);
        for option in options {
            message.add_option(option);
        }
        for entry in entries {
            message.add_entry(entry);
        }
        Action::SendSd { message, target }
    }

    /// Extract all `SendSd` actions keyed by target; panics on duplicate targets.
    fn sd_messages_by_target(
        actions: &[Action],
    ) -> std::collections::HashMap<SocketAddrV4, &SdMessage> {
        let mut by_target = std::collections::HashMap::new();
        for action in actions {
            if let Action::SendSd { message, target } = action {
                assert!(
                    by_target.insert(*target, message).is_none(),
                    "target {target} must appear in exactly one SendSd after clustering"
                );
            }
        }
        by_target
    }

    /// Resolve the options an entry references through its run-1 and run-2 indices.
    fn referenced_options<'a>(message: &'a SdMessage, entry: &SdEntry) -> Vec<&'a SdOption> {
        let run = |idx: u8, num: u8| {
            let start = usize::from(idx);
            message.options[start..start + usize::from(num)].iter()
        };
        run(entry.index_1st_option, entry.num_options_1)
            .chain(run(entry.index_2nd_option, entry.num_options_2))
            .collect()
    }

    #[test_log::test]
    fn cluster_sd_actions_empty_input_yields_no_actions() {
        assert!(cluster_sd_actions(Vec::new()).is_empty());
    }

    #[test_log::test]
    fn cluster_sd_actions_merges_same_target_and_rebases_option_indices() {
        let first = send_sd(
            SdMessage::FLAG_UNICAST,
            vec![ack_entry(1, 0, 1, 1, 1), ack_entry(2, 0, 0, 0, 0)],
            vec![endpoint(1, 1000), endpoint(2, 2000)],
            TARGET_A,
        );
        let second = send_sd(
            SdMessage::FLAG_REBOOT | SdMessage::FLAG_UNICAST,
            vec![ack_entry(3, 1, 2, 0, 1)],
            vec![endpoint(3, 3000), endpoint(4, 4000), endpoint(5, 5000)],
            TARGET_A,
        );

        let clustered = cluster_sd_actions(vec![first, second]);

        assert_eq!(clustered.len(), 1);
        let messages = sd_messages_by_target(&clustered);
        let merged = messages[&TARGET_A];
        assert_eq!(
            merged.flags,
            SdMessage::FLAG_UNICAST,
            "flags of the first message to a target win"
        );
        assert_eq!(
            merged.options,
            vec![
                endpoint(1, 1000),
                endpoint(2, 2000),
                endpoint(3, 3000),
                endpoint(4, 4000),
                endpoint(5, 5000),
            ]
        );
        assert_eq!(
            merged
                .entries
                .iter()
                .map(|e| e.eventgroup_id)
                .collect::<Vec<_>>(),
            vec![1, 2, 3],
            "entries keep submission order"
        );

        // Entries of the first message are unchanged (offset 0).
        assert_eq!(merged.entries[0], ack_entry(1, 0, 1, 1, 1));
        // Entries without options keep their (meaningless) indices untouched.
        assert_eq!(merged.entries[1], ack_entry(2, 0, 0, 0, 0));
        // Entries of the second message are shifted by the 2 options already present.
        assert_eq!(merged.entries[2], ack_entry(3, 3, 2, 2, 1));

        // Every entry still resolves to the endpoints its original message referenced.
        assert_eq!(
            referenced_options(merged, &merged.entries[0]),
            vec![&endpoint(1, 1000), &endpoint(2, 2000)]
        );
        assert_eq!(
            referenced_options(merged, &merged.entries[2]),
            vec![&endpoint(4, 4000), &endpoint(5, 5000), &endpoint(3, 3000)]
        );
    }

    #[test_log::test]
    fn cluster_sd_actions_rebases_only_the_option_run_that_is_used() {
        // Run 2 unused (num_options_2 == 0): its index must not be shifted, and vice versa.
        let first = send_sd(
            0,
            vec![ack_entry(1, 0, 1, 0, 0)],
            vec![endpoint(1, 1000)],
            TARGET_A,
        );
        let second = send_sd(
            0,
            vec![ack_entry(2, 0, 1, 0, 0), ack_entry(3, 0, 0, 0, 1)],
            vec![endpoint(2, 2000)],
            TARGET_A,
        );

        let clustered = cluster_sd_actions(vec![first, second]);

        let messages = sd_messages_by_target(&clustered);
        let merged = messages[&TARGET_A];
        assert_eq!(merged.entries[1], ack_entry(2, 1, 1, 0, 0));
        assert_eq!(merged.entries[2], ack_entry(3, 0, 0, 1, 1));
    }

    #[test_log::test]
    fn cluster_sd_actions_keeps_distinct_targets_separate() {
        let to_a = send_sd(
            0,
            vec![ack_entry(1, 0, 1, 0, 0)],
            vec![endpoint(1, 1000)],
            TARGET_A,
        );
        let to_b = send_sd(
            0,
            vec![ack_entry(2, 0, 1, 0, 0)],
            vec![endpoint(2, 2000)],
            TARGET_B,
        );

        let clustered = cluster_sd_actions(vec![to_a, to_b]);

        assert_eq!(clustered.len(), 2);
        let messages = sd_messages_by_target(&clustered);
        for (target, eventgroup_id, option) in [
            (TARGET_A, 1, endpoint(1, 1000)),
            (TARGET_B, 2, endpoint(2, 2000)),
        ] {
            let message = messages[&target];
            assert_eq!(message.options, vec![option]);
            assert_eq!(message.entries, vec![ack_entry(eventgroup_id, 0, 1, 0, 0)]);
        }
    }

    #[test_log::test]
    fn cluster_sd_actions_preserves_non_sd_actions_in_order() {
        let reset = |last_octet: u8| Action::ResetPeerTcpConnections {
            peer: Ipv4Addr::new(10, 0, 0, last_octet),
            server_ports: vec![u16::from(last_octet)],
            client_endpoints: Vec::new(),
        };
        let actions = vec![
            reset(1),
            send_sd(
                0,
                vec![ack_entry(1, 0, 1, 0, 0)],
                vec![endpoint(1, 1000)],
                TARGET_A,
            ),
            reset(2),
            send_sd(
                0,
                vec![ack_entry(2, 0, 1, 0, 0)],
                vec![endpoint(2, 2000)],
                TARGET_A,
            ),
            reset(3),
        ];

        let clustered = cluster_sd_actions(actions);

        assert_eq!(clustered.len(), 4);
        let peers: Vec<Ipv4Addr> = clustered
            .iter()
            .filter_map(|action| match action {
                Action::ResetPeerTcpConnections { peer, .. } => Some(*peer),
                _ => None,
            })
            .collect();
        assert_eq!(
            peers,
            vec![
                Ipv4Addr::new(10, 0, 0, 1),
                Ipv4Addr::new(10, 0, 0, 2),
                Ipv4Addr::new(10, 0, 0, 3),
            ]
        );
        let messages = sd_messages_by_target(&clustered);
        assert_eq!(messages[&TARGET_A].entries.len(), 2);
        assert_eq!(
            messages[&TARGET_A].entries[1],
            ack_entry(2, 1, 1, 0, 0),
            "SendSd among other actions is still clustered and rebased"
        );
    }

    /// Boundary: the last option index representable in the u8 wire field (255)
    /// is reached exactly, without clamping.
    #[test_log::test]
    fn cluster_sd_actions_rebases_to_highest_representable_option_index() {
        let filler: Vec<SdOption> = (0..=254u8).map(tiny_option).collect();
        let first = send_sd(0, vec![ack_entry(1, 0, 1, 0, 0)], filler, TARGET_A);
        let second = send_sd(
            0,
            vec![ack_entry(2, 0, 1, 0, 0)],
            vec![endpoint(2, 2000)],
            TARGET_A,
        );

        let clustered = cluster_sd_actions(vec![first, second]);

        let messages = sd_messages_by_target(&clustered);
        let merged = messages[&TARGET_A];
        assert_eq!(merged.options.len(), 256);
        assert_eq!(merged.entries[1], ack_entry(2, 255, 1, 0, 0));
        assert_eq!(
            referenced_options(merged, &merged.entries[1]),
            vec![&endpoint(2, 2000)]
        );
    }

    /// Resolve every entry of every `SendSd` to `target` to the options it references,
    /// keyed by eventgroup id. Asserts every message keeps its options addressable by u8.
    fn resolved_entries_for(
        actions: &[Action],
        target: SocketAddrV4,
    ) -> std::collections::HashMap<u16, Vec<&SdOption>> {
        let mut resolved = std::collections::HashMap::new();
        for action in actions {
            if let Action::SendSd { message, target: t } = action {
                if *t != target {
                    continue;
                }
                assert!(
                    message.options.len() <= 256,
                    "option indices are u8: at most 256 options per SD message"
                );
                for entry in &message.entries {
                    resolved.insert(entry.eventgroup_id, referenced_options(message, entry));
                }
            }
        }
        resolved
    }

    /// Merging past index 255 must not clamp the rebased index (saturating_add).
    #[test_log::test]
    fn cluster_sd_actions_does_not_clamp_option_index_beyond_255() {
        let filler: Vec<SdOption> = (0..=254u8).map(tiny_option).collect();
        let first = send_sd(0, vec![ack_entry(1, 0, 1, 0, 0)], filler, TARGET_A);
        let second = send_sd(
            0,
            vec![ack_entry(2, 1, 1, 0, 0)],
            vec![endpoint(2, 2000), endpoint(2, 2001)],
            TARGET_A,
        );

        let clustered = cluster_sd_actions(vec![first, second]);

        let resolved = resolved_entries_for(&clustered, TARGET_A);
        assert_eq!(resolved[&1], vec![&tiny_option(0)]);
        assert_eq!(resolved[&2], vec![&endpoint(2, 2001)]);
    }

    /// Merging after 256 options must not wrap the offset back to 0 (`len() as u8`).
    #[test_log::test]
    fn cluster_sd_actions_does_not_wrap_option_offset_at_256() {
        let filler: Vec<SdOption> = (0..=255u8).map(tiny_option).collect();
        let first = send_sd(0, vec![ack_entry(1, 0, 1, 0, 0)], filler, TARGET_A);
        let second = send_sd(
            0,
            vec![ack_entry(2, 0, 1, 0, 0)],
            vec![endpoint(2, 2000)],
            TARGET_A,
        );

        let clustered = cluster_sd_actions(vec![first, second]);

        let resolved = resolved_entries_for(&clustered, TARGET_A);
        assert_eq!(resolved[&1], vec![&tiny_option(0)]);
        assert_eq!(resolved[&2], vec![&endpoint(2, 2000)]);
    }

    /// The merged option array itself must stay addressable (<= 256 options), even when the
    /// incoming entries only reference low indices that would still fit after rebasing.
    #[test_log::test]
    fn cluster_sd_actions_does_not_merge_past_256_options_with_unreferenced_options() {
        let first = send_sd(
            0,
            vec![ack_entry(1, 0, 1, 0, 0)],
            vec![endpoint(1, 1000)],
            TARGET_A,
        );
        let second_options: Vec<SdOption> = (0..=255u8).map(tiny_option).collect();
        let second = send_sd(0, vec![ack_entry(2, 7, 1, 0, 0)], second_options, TARGET_A);

        let clustered = cluster_sd_actions(vec![first, second]);

        assert_eq!(
            clustered.len(),
            2,
            "257 options cannot share one SD message"
        );
        let resolved = resolved_entries_for(&clustered, TARGET_A);
        assert_eq!(resolved[&1], vec![&endpoint(1, 1000)]);
        assert_eq!(resolved[&2], vec![&tiny_option(7)]);
    }

    /// SOME/IP payload limit over UDP (feat_req_someip_318, feat_req_someip_166): the SD
    /// payload of one message, i.e. everything after the 16-byte SOME/IP header.
    const UDP_PAYLOAD_LIMIT: usize = 1400;

    /// Opaque option whose serialized size is exactly `size` bytes (3-byte option header).
    fn option_of_size(size: usize) -> SdOption {
        SdOption::Unknown {
            option_type: 0x77,
            data: vec![0; size - 3].into(),
        }
    }

    fn sd_payload_sizes(actions: &[Action]) -> Vec<usize> {
        actions
            .iter()
            .filter_map(|action| match action {
                Action::SendSd { message, .. } => Some(message.serialize_payload().len()),
                _ => None,
            })
            .collect()
    }

    /// Boundary: a merge that yields exactly 1400 bytes of SD payload stays one message.
    #[test_log::test]
    fn cluster_sd_actions_merges_up_to_udp_payload_limit() {
        // 12 bytes SD header + 2 entries * 16 + 1344 + 12 option bytes = 1400
        let first = send_sd(
            0,
            vec![ack_entry(1, 0, 1, 0, 0)],
            vec![option_of_size(1344)],
            TARGET_A,
        );
        let second = send_sd(
            0,
            vec![ack_entry(2, 0, 1, 0, 0)],
            vec![endpoint(2, 2000)],
            TARGET_A,
        );

        let clustered = cluster_sd_actions(vec![first, second]);

        assert_eq!(sd_payload_sizes(&clustered), vec![UDP_PAYLOAD_LIMIT]);
    }

    /// A merge that would yield 1401 bytes of SD payload starts a new message instead.
    #[test_log::test]
    fn cluster_sd_actions_does_not_merge_past_udp_payload_limit() {
        let first = send_sd(
            0,
            vec![ack_entry(1, 0, 1, 0, 0)],
            vec![option_of_size(1345)],
            TARGET_A,
        );
        let second = send_sd(
            0,
            vec![ack_entry(2, 0, 1, 0, 0)],
            vec![endpoint(2, 2000)],
            TARGET_A,
        );

        let clustered = cluster_sd_actions(vec![first, second]);

        assert_eq!(
            sd_payload_sizes(&clustered).len(),
            2,
            "1401 bytes must be split"
        );
        let resolved = resolved_entries_for(&clustered, TARGET_A);
        assert_eq!(resolved[&1], vec![&option_of_size(1345)]);
        assert_eq!(resolved[&2], vec![&endpoint(2, 2000)]);
    }

    #[allow(clippy::expect_used)]
    fn test_config() -> RuntimeConfig {
        RuntimeConfig {
            sd_multicast: crate::config::MulticastAddress::try_from(Ipv4Addr::new(239, 255, 0, 1))
                .expect("valid multicast"),
            sd_unicast: crate::config::UnicastAddress::try_from(Ipv4Addr::LOCALHOST)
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

    /// State offering `services` services with UDP + TCP endpoints, all pending initial offers.
    #[allow(clippy::expect_used)]
    fn udp_tcp_offering_state(config: &RuntimeConfig, services: u16) -> RuntimeState {
        let (client_rpc_tx, _) = mpsc::channel(1);
        let mut state = RuntimeState::new(
            "127.0.0.1:30490".parse().expect("valid addr"),
            "127.0.0.1:49152".parse().expect("valid addr"),
            client_rpc_tx,
            config.clone(),
        );
        let (requests_tx, _requests_rx) = mpsc::channel(1);
        for service_id in 0..services {
            let key = ServiceKey {
                service_id,
                instance_id: 1,
                major_version: 1,
            };
            state.offered.insert(
                key,
                OfferedService {
                    minor_version: 0,
                    requests_tx: requests_tx.clone(),
                    last_offer: tokio::time::Instant::now(),
                    udp: Some(UdpRpc {
                        endpoint: SocketAddrV4::new(Ipv4Addr::LOCALHOST, 10_000 + service_id),
                        sender: RpcTransportSender::Udp(mpsc::channel(1).0),
                    }),
                    tcp: Some(TcpRpc {
                        endpoint: SocketAddrV4::new(Ipv4Addr::LOCALHOST, 20_000 + service_id),
                        sender: RpcTransportSender::Tcp(mpsc::channel(1).0),
                        close_peer_tx: mpsc::channel(1).0,
                    }),
                    method_config: crate::config::MethodConfig::default(),
                    is_announcing: true,
                },
            );
            state.pending_initial_offers.push(key);
        }

        state
    }

    /// Offer `services` services with UDP + TCP endpoints and flush them as initial offers.
    #[allow(clippy::expect_used)]
    fn flush_udp_tcp_offers(config: &RuntimeConfig, services: u16) -> Vec<Action> {
        let mut state = udp_tcp_offering_state(config, services);
        flush_pending_initial_offers(config, &mut state).expect("offers flushed")
    }

    /// Every service `0..services` is offered exactly with its own UDP and TCP endpoints.
    fn assert_each_service_advertises_own_endpoints(
        config: &RuntimeConfig,
        actions: &[Action],
        services: u16,
    ) {
        let mut offered_ports = std::collections::HashMap::new();
        for action in actions {
            assert!(
                matches!(action, Action::SendSd { .. }),
                "only SendSd expected"
            );
            let Action::SendSd { message, .. } = action else {
                continue;
            };
            assert!(message.options.len() <= 256);
            for entry in &message.entries {
                offered_ports.insert(entry.service_id, referenced_options(message, entry));
            }
        }
        assert_eq!(offered_ports.len(), usize::from(services));
        for service_id in 0..services {
            let unicast = config.unicast_ip();
            assert_eq!(
                offered_ports[&service_id],
                vec![
                    &SdOption::Ipv4Endpoint {
                        addr: unicast,
                        port: 10_000 + service_id,
                        protocol: L4Protocol::Udp,
                    },
                    &SdOption::Ipv4Endpoint {
                        addr: unicast,
                        port: 20_000 + service_id,
                        protocol: L4Protocol::Tcp,
                    },
                ],
                "service {service_id} must advertise its own endpoints"
            );
        }
    }

    /// Once `close_udp_rpc_sockets` has returned, the port of an offered service's UDP RPC
    /// socket is free, so `shutdown().await` can return with the port released.
    #[allow(clippy::expect_used)]
    #[tokio::test]
    async fn close_udp_rpc_sockets_releases_offered_port_before_returning() {
        let (client_rpc_tx, _) = mpsc::channel(1);
        let mut state = RuntimeState::new(
            "127.0.0.1:30490".parse().expect("valid addr"),
            "127.0.0.1:49152".parse().expect("valid addr"),
            client_rpc_tx,
            test_config(),
        );
        let socket =
            <tokio::net::UdpSocket as UdpSocket>::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
                .await
                .expect("bind RPC socket");
        let (rpc_tx, _rpc_rx) = mpsc::channel(1);
        let (endpoint, send_tx) = server::spawn_rpc_socket_task(&mut state, socket, rpc_tx)
            .expect("spawn RPC socket task");
        let (requests_tx, _requests_rx) = mpsc::channel(1);
        state.offered.insert(
            ServiceKey {
                service_id: 0x1234,
                instance_id: 1,
                major_version: 1,
            },
            OfferedService {
                minor_version: 0,
                requests_tx,
                last_offer: tokio::time::Instant::now(),
                udp: Some(UdpRpc {
                    endpoint,
                    sender: RpcTransportSender::Udp(send_tx),
                }),
                tcp: None,
                method_config: crate::config::MethodConfig::default(),
                is_announcing: true,
            },
        );

        server::close_udp_rpc_sockets(&mut state).await;

        // Synchronous bind on a current-thread runtime: the socket task cannot run between
        // the return of `close_udp_rpc_sockets` and this bind.
        let rebind = std::net::UdpSocket::bind(endpoint);
        assert!(
            rebind.is_ok(),
            "port {} must be free once close_udp_rpc_sockets returned: {rebind:?}",
            endpoint.port()
        );
    }

    /// 130 services offering UDP + TCP need 260 endpoint options: the initial-offer flush
    /// must not let option indices wrap, so every Offer still advertises its own ports.
    #[tokio::test]
    async fn flush_pending_initial_offers_keeps_option_indices_beyond_255() {
        const SERVICES: u16 = 130;
        let config = test_config();

        let actions = flush_udp_tcp_offers(&config, SERVICES);

        assert_each_service_advertises_own_endpoints(&config, &actions, SERVICES);
    }

    /// 37 UDP + TCP offers take 12 + 37 * 40 = 1492 bytes of SD payload: the initial-offer
    /// flush must split them so no multicast SD datagram exceeds the UDP payload limit
    /// (and IP fragmentation).
    #[tokio::test]
    async fn flush_pending_initial_offers_keeps_sd_payload_within_udp_limit() {
        const SERVICES: u16 = 37;
        let config = test_config();

        let actions = flush_udp_tcp_offers(&config, SERVICES);

        let sizes = sd_payload_sizes(&actions);
        assert!(
            sizes.iter().all(|&size| size <= UDP_PAYLOAD_LIMIT),
            "SD payload sizes {sizes:?} exceed {UDP_PAYLOAD_LIMIT} bytes"
        );
        assert_each_service_advertises_own_endpoints(&config, &actions, SERVICES);
    }

    /// A batch split into several multicast SD messages is built with one flags byte, but each
    /// message draws its session ID when sent. When the multicast counter wraps inside the
    /// batch, the message after 0xFFFF must not carry the reboot flag (feat_req_someipsd_41),
    /// or receivers see 0xFFFF → 1 with reboot set and detect a reboot (feat_req_someipsd_764).
    #[allow(clippy::expect_used)]
    #[tokio::test]
    async fn split_sd_batch_across_session_wraparound_does_not_signal_reboot() {
        let config = test_config();
        let mut state = udp_tcp_offering_state(&config, 37);
        for _ in 1..0xFFFFu16 {
            state.next_multicast_session_id();
        }
        let actions = flush_pending_initial_offers(&config, &mut state).expect("offers flushed");
        assert_eq!(
            actions.len(),
            2,
            "precondition: batch split into two SD messages"
        );

        let mut receiver = crate::runtime::state::PeerChannelSession::default();
        let mut sent = Vec::new();
        for action in actions {
            let Action::SendSd { mut message, .. } = action else {
                continue;
            };
            let session_id = state.next_sd_session_id(&mut message);
            let reboot = message.flags & SdMessage::FLAG_REBOOT != 0;
            sent.push((session_id, reboot));
            assert!(
                !receiver.check_and_update(session_id, reboot),
                "receiver detected a false reboot; sent (session, reboot): {sent:?}"
            );
        }
        assert_eq!(sent, vec![(0xFFFF, true), (1, false)]);
    }

    /// On a peer reboot the client resets the TCP endpoint of a removed service only
    /// when no remaining discovered service offers it: the pooled connection is keyed
    /// by the remote endpoint and shared by every service offered there.
    #[test_log::test]
    fn handle_peer_reboot_resets_only_tcp_endpoints_no_remaining_service_uses() {
        let other_peer = SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 1), 30490);
        let rebooted_peer = SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 2), 30490);
        // Also offered by a service of `other_peer`: must stay open.
        let shared = SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 3), 40005);
        // Offered only by services of the rebooted peer (two of them): must be reset.
        let exclusive = SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 3), 40006);

        let (client_rpc_tx, _) = mpsc::channel(1);
        let mut state = RuntimeState::new(
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, 30490),
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, 49152),
            client_rpc_tx,
            test_config(),
        );
        for (service_id, sd_endpoint, tcp) in [
            (0x0001, other_peer, shared),
            (0x0002, rebooted_peer, shared),
            (0x0003, rebooted_peer, exclusive),
            (0x0004, rebooted_peer, exclusive),
        ] {
            state.discovered.insert(
                ServiceKey {
                    service_id,
                    instance_id: 1,
                    major_version: 1,
                },
                crate::runtime::state::DiscoveredService {
                    offered_endpoints: OfferedEndpoints::TcpOnly(tcp),
                    sd_endpoint,
                    minor_version: 0,
                    ttl_expires: tokio::time::Instant::now() + Duration::from_secs(60),
                },
            );
        }

        let actions = handle_peer_reboot(*rebooted_peer.ip(), &mut state);

        let reset_endpoints: Vec<SocketAddrV4> = actions
            .iter()
            .filter_map(|action| match action {
                Action::ResetPeerTcpConnections {
                    client_endpoints, ..
                } => Some(client_endpoints.iter().copied()),
                _ => None,
            })
            .flatten()
            .collect();
        assert!(
            reset_endpoints.contains(&exclusive),
            "endpoint used only by expired services must be reset: {reset_endpoints:?}"
        );
        assert!(
            !reset_endpoints.contains(&shared),
            "endpoint still offered by another peer's service must stay open: {reset_endpoints:?}"
        );
        assert_eq!(
            state.discovered.len(),
            1,
            "only the other peer's service remains discovered"
        );
    }
}
