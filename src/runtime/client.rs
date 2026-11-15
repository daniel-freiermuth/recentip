//! # Client-Side Handlers (Internal)
//!
//! This module contains handlers for client-side SOME/IP operations.
//! It is `pub(crate)` — internal to the library.
//!
//! ## Responsibilities
//!
//! | Handler | Command | Purpose |
//! |---------|---------|----------|
//! | `handle_find` | `Find` | Register service discovery request |
//! | `handle_call` | `Call` | Send RPC request, track pending response |
//! | `handle_fire_and_forget` | `FireAndForget` | Send one-way request |
//! | `handle_subscribe` | `Subscribe` | Request eventgroup subscription |
//! | `handle_unsubscribe` | `Unsubscribe` | Cancel subscription |
//! | `handle_incoming_response` | — | Process RPC response from server |
//! | `handle_incoming_notification` | — | Process event from server |
//!
//! ## Data Flow
//!
//! ```text
//! User calls proxy.call()
//!        │
//!        ▼
//! OfferedService sends Command::Call
//!        │
//!        ▼
//! SomeIp receives command
//!        │
//!        ▼
//! handle_call() adds to pending_calls, returns Action::SendClientMessage
//!        │
//!        ▼
//! SomeIp sends message via client RPC socket
//!        │
//!        ▼
//! Server processes and responds
//!        │
//!        ▼
//! SomeIp receives on client RPC socket
//!        │
//!        ▼
//! handle_incoming_response() matches pending_call, sends result via oneshot
//!        │
//!        ▼
//! User's .await completes with Response
//! ```
//!
//! ## Contributor Notes
//!
//! - All handlers take `&mut RuntimeState` and return `Vec<Action>`
//! - No I/O is performed directly; actions are returned to the runtime
//! - Session IDs are allocated from `state.next_client_session_id()`

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;

use bytes::Bytes;
use tokio::time::Instant;

use super::command::ServiceFound;
use super::sd::{
    Action, build_find_message, build_subscribe_message_multi, build_unsubscribe_message_multi,
};
use super::state::{
    CallKey, ClientSubscription, DedicatedSubscriptionSocket, FindRequest, PendingCall,
    RuntimeState, ServiceKey, UdpRoute, UdpSubscriptionRoutes,
};
use crate::config::{DEFAULT_FIND_REPETITIONS, PortSpec, Transport};
use crate::net::UdpSocket;
use crate::wire::{Header, MessageType};
use crate::{Event, EventId, Response, ReturnCode};
use tokio::sync::mpsc::{self, error::TrySendError};

// ============================================================================
// DROPPED EVENT TRACKING
// ============================================================================

/// Counts events dropped because a subscription's event channel was full.
///
/// Limits warn logging to one message when a backlog starts and one when
/// delivery resumes, instead of one per dropped event.
#[derive(Debug, Default)]
pub struct DroppedEventTracker {
    dropped: u64,
}

impl DroppedEventTracker {
    /// Records a dropped event. Returns `true` if it starts a new backlog.
    const fn record_drop(&mut self) -> bool {
        let starts_backlog = self.dropped == 0;
        self.dropped = self.dropped.saturating_add(1);
        starts_backlog
    }

    /// Records a delivered event. Returns the number of events dropped since
    /// the previous delivery, or `None` if there was no backlog.
    fn record_delivery(&mut self) -> Option<u64> {
        let dropped = std::mem::take(&mut self.dropped);
        (dropped > 0).then_some(dropped)
    }

    /// Events dropped since the last delivery.
    #[cfg(test)]
    pub const fn pending_drops(&self) -> u64 {
        self.dropped
    }
}

// ============================================================================
// PER-SUBSCRIPTION UDP SOCKET
// ============================================================================

/// Wait until a dedicated subscription socket left on `port` by a dropped subscription
/// is closed, so that `port` can be bound again.
///
/// The dropped `Subscription` closes its event channel before the runtime handles its
/// `Unsubscribe`, but the socket task only releases the socket once it gets polled.
/// A task with a subscription whose channel is still open serves a live subscription;
/// it is left alone (the following bind then reports `AddrInUse`, as the port really
/// is in use).
async fn await_released_subscription_socket(state: &mut RuntimeState, port: u16) {
    let Some(previous) = state.dedicated_subscription_sockets.remove(&port) else {
        return;
    };
    if !previous.routes.is_unused() {
        state.dedicated_subscription_sockets.insert(port, previous);
        return;
    }
    // Closing the routes wakes the task, so it exits on its next poll.
    previous.routes.close();
    if let Err(e) = previous.task.await {
        tracing::warn!(
            "UDP subscription socket task on port {} failed: {}",
            port,
            e
        );
    }
}

/// Helper: Spawn a per-subscription UDP socket task
///
/// Creates a dedicated UDP socket for a subscription, binds it to an ephemeral port,
/// and spawns a task to receive events and route them directly to the subscription's
/// `events_tx` channel. Subscriptions of other services that share the socket are
/// added to its routes; their events are routed to them instead.
/// The task (and with it the socket) ends as soon as every `Subscription` on the
/// socket is dropped, without waiting for another datagram.
/// The task is tracked in `RuntimeState::dedicated_subscription_sockets`; a fixed port
/// still held by the task of dropped subscriptions is awaited before binding it again.
///
/// `remote` is the server endpoint the subscription is sent to.
///
/// Returns the local endpoint (IP + ephemeral port) to use in the SD Subscribe message.
async fn spawn_udp_subscription_socket<U: UdpSocket>(
    state: &mut RuntimeState,
    unicast_ip: Ipv4Addr,
    key: ServiceKey,
    remote: SocketAddrV4,
    events_tx: mpsc::Sender<crate::Event>,
    eventgroup_id: u16,
    local_port: PortSpec,
) -> std::io::Result<SocketAddrV4> {
    if let PortSpec::Fixed(port) = local_port {
        await_released_subscription_socket(state, port).await;
    }
    let socket = match local_port {
        PortSpec::Any => U::bind(SocketAddrV4::new(unicast_ip, 0)).await?,
        PortSpec::Fixed(port) => U::bind(SocketAddrV4::new(unicast_ip, port)).await?,
        /*
        PortSpec::Range(start, end) => {
            let mut last_err = None;
            let mut bound = None;
            for port in start..=end {
                match U::bind(SocketAddrV4::new(unicast_ip, port)).await {
                    Ok(s) => {
                        bound = Some(s);
                        break;
                    }
                    Err(e) => {
                        last_err = Some(e);
                    }
                }
            }
            let no_port_err = || {
                std::io::Error::new(
                    std::io::ErrorKind::AddrInUse,
                    format!("no port available in range {start}..={end}"),
                )
            };
            bound.ok_or_else(|| last_err.unwrap_or_else(no_port_err))?
        } */
    };
    let bound_addr = socket.local_addr()?;

    // Use advertised IP for the SD Subscribe message
    let local_endpoint = SocketAddrV4::new(unicast_ip, bound_addr.port());

    tracing::debug!(
        "Created dedicated UDP socket {} for subscription to {:04x}:{:04x} eventgroup {:04x}",
        local_endpoint,
        key.service_id,
        key.instance_id,
        eventgroup_id
    );

    let routes = UdpSubscriptionRoutes::new(key, remote, events_tx);
    let task_routes = routes.clone();
    let discovered = Arc::clone(&state.discovered);

    // Spawn task to receive events on this dedicated socket
    let task = tokio::spawn(async move {
        let mut buf = vec![0u8; 65535];
        // Subscriptions of several services may share this socket, so a full channel is
        // tracked per subscription. Only backlogged subscriptions have an entry.
        let mut drops: HashMap<ServiceKey, DroppedEventTracker> = HashMap::new();
        // Channels of the subscriptions on the socket, refreshed once they are all
        // dropped or routes were removed; `None` once the socket is closed.
        let mut open_channels = task_routes.open_channels();
        loop {
            let Some(channels) = open_channels.as_deref() else {
                tracing::debug!(
                    "All subscriptions dropped for socket {}, shutting down receiver task",
                    local_endpoint
                );
                break;
            };
            // Wait for a datagram, or for every Subscription (receiver) to be dropped:
            // the server stops sending after StopSubscribe, so waiting for the next
            // datagram alone would keep the socket (and its port) bound indefinitely.
            let received = tokio::select! {
                result = socket.recv_from(&mut buf) => Some(result),
                () = every_channel_closed(channels) => None,
                () = task_routes.removed() => None,
            };
            let Some(received) = received else {
                open_channels = task_routes.open_channels();
                continue;
            };
            match received {
                Ok((len, from)) => {
                    let Some(data) = buf.get(..len) else {
                        continue;
                    };
                    let mut cursor = data;

                    // Parse SOME/IP header
                    let Some(header) = Header::parse(&mut cursor) else {
                        tracing::warn!(
                            "Received invalid SOME/IP header on subscription socket {} from {}",
                            local_endpoint,
                            from
                        );
                        continue;
                    };

                    // Only process notifications (events)
                    if header.message_type != MessageType::Notification {
                        tracing::trace!(
                            "Ignoring non-notification message type {:?} on subscription socket {}",
                            header.message_type,
                            local_endpoint
                        );
                        continue;
                    }

                    // Extract event
                    let Some(event_id) = EventId::new(header.method_id) else {
                        tracing::warn!(
                            "Invalid event ID {:04x} on subscription socket {}",
                            header.method_id,
                            local_endpoint
                        );
                        continue;
                    };

                    let payload_len = header.payload_length();
                    if cursor.len() < payload_len {
                        tracing::warn!(
                            "Incomplete payload on subscription socket {}: expected {}, got {}",
                            local_endpoint,
                            payload_len,
                            cursor.len()
                        );
                        continue;
                    }

                    let Some(payload_slice) = cursor.get(..payload_len) else {
                        continue;
                    };
                    let payload = Bytes::copy_from_slice(payload_slice);
                    let event = Event { event_id, payload };

                    // Route the event to the subscription of the service instance that
                    // sent it: subscriptions of other services may share this socket.
                    let (route_key, events_tx) = match task_routes.route(
                        header.service_id,
                        header.interface_version,
                        from,
                        &discovered,
                    ) {
                        UdpRoute::Deliver(route_key, events_tx) => (route_key, events_tx),
                        UdpRoute::Unrouted => {
                            tracing::debug!(
                                "No subscription for service {:04x} from {} on subscription socket {}, dropping event {:04x}",
                                header.service_id,
                                from,
                                local_endpoint,
                                header.method_id
                            );
                            continue;
                        }
                        UdpRoute::Closed => {
                            tracing::debug!(
                                "All subscriptions dropped for socket {}, shutting down receiver task",
                                local_endpoint
                            );
                            break;
                        }
                    };

                    // A full channel drops only this event (same as the shared-endpoint
                    // path). A subscription dropped meanwhile is pruned on the next event.
                    match events_tx.try_send(event) {
                        Ok(()) => {
                            if let Some(dropped) = drops
                                .remove(&route_key)
                                .and_then(|mut backlog| backlog.record_delivery())
                            {
                                tracing::warn!(
                                    "Subscription socket {} resumed event delivery to {:04x}:{:04x} v{} after dropping {} events (channel full)",
                                    local_endpoint,
                                    route_key.service_id,
                                    route_key.instance_id,
                                    route_key.major_version,
                                    dropped
                                );
                            }
                        }
                        Err(TrySendError::Full(_)) => {
                            // Application is not keeping up: drop this event, keep receiving.
                            if drops.entry(route_key).or_default().record_drop() {
                                tracing::warn!(
                                    "Event channel full for {:04x}:{:04x} v{} on subscription socket {}, dropping its events until the application catches up",
                                    route_key.service_id,
                                    route_key.instance_id,
                                    route_key.major_version,
                                    local_endpoint
                                );
                            }
                        }
                        Err(TrySendError::Closed(_)) => {}
                    }
                }
                Err(e) => {
                    tracing::error!(
                        "Error receiving on subscription socket {}: {}",
                        local_endpoint,
                        e
                    );
                    break;
                }
            }
        }

        task_routes.close();
        tracing::debug!("UDP subscription socket {} task exiting", local_endpoint);
    });

    // Forget tasks that have ended, so ports bound with `PortSpec::Any` do not accumulate.
    state
        .dedicated_subscription_sockets
        .retain(|_, socket| !socket.task.is_finished());
    state.dedicated_subscription_sockets.insert(
        local_endpoint.port(),
        DedicatedSubscriptionSocket { task, routes },
    );

    Ok(local_endpoint)
}

/// Wait until every channel in `channels` is closed (its `Subscription` dropped).
async fn every_channel_closed(channels: &[mpsc::Sender<Event>]) {
    for channel in channels {
        channel.closed().await;
    }
}

/// Complete a UDP subscription: record state and queue the SD Subscribe message.
///
/// This is the common tail shared by every branch in [`handle_subscribe_udp`]:
/// 1. Push [`ClientSubscription`] entries for each eventgroup
/// 2. Track pending subscriptions (all-or-nothing for multi-eventgroup)
/// 3. Build and queue the SD Subscribe message via time-based clustering
#[allow(clippy::too_many_arguments)]
fn complete_udp_subscription(
    state: &mut RuntimeState,
    key: ServiceKey,
    subscription_id: u64,
    eventgroup_ids: &vec1::Vec1<u16>,
    events_tx: &mpsc::Sender<Event>,
    response: tokio::sync::oneshot::Sender<crate::error::Result<u64>>,
    endpoint: SocketAddrV4,
    has_dedicated_socket: bool,
    sd_endpoint: SocketAddrV4,
) {
    // `handle_subscribe_udp` assigns the shared RPC endpoint only to a service
    // that does not use it yet: as its first subscription, or through
    // `find_reusable_subscription_endpoint` / `find_existing_port_for_spec`,
    // which skip ports the service is registered on. So an RPC endpoint here is
    // new to the server for this service.
    let rpc_endpoint_new_for_service = endpoint.port() == state.client_rpc_endpoint.port();

    let first_waiter_eventgroups = state.record_subscription_state(
        key,
        subscription_id,
        eventgroup_ids,
        events_tx,
        response,
        endpoint,
        has_dedicated_socket,
        0,
        None,
        Transport::Udp,
    );

    // The first-waiter result only de-duplicates Subscribes for an endpoint the
    // server already knows for this service. Otherwise the server must learn
    // the endpoint even while another subscription to the same eventgroup
    // awaits its ACK, or this subscription never receives events:
    // - a dedicated socket (freshly spawned, or another service's that this
    //   subscription was routed on) is new to the server for this service and
    //   delivers only to the subscriptions routed on it;
    // - the shared RPC endpoint, when this service does not use it yet (e.g.
    //   the first subscription sits on a dedicated fixed-port socket), routes
    //   per service to all non-dedicated subscriptions.
    let eventgroups_to_subscribe = if has_dedicated_socket || rpc_endpoint_new_for_service {
        eventgroup_ids.to_vec()
    } else {
        first_waiter_eventgroups
    };

    if !eventgroups_to_subscribe.is_empty() {
        tracing::debug!(
            "Queueing subscribe to {:04x}:{:04x} v{} eventgroups {:?} via UDP endpoint {} for time-based clustering",
            key.service_id,
            key.instance_id,
            key.major_version,
            eventgroups_to_subscribe,
            endpoint,
        );

        let msg = build_subscribe_message_multi(
            key,
            &eventgroups_to_subscribe,
            endpoint,
            endpoint.port(),
            state.sd_flags(true),
            state.config.subscribe_ttl,
            Transport::Udp,
        );
        state.queue_unicast_sd(msg, sd_endpoint);
    }
}

// ============================================================================
// COMMAND HANDLERS (CLIENT-SIDE)
// ============================================================================

/// Determine the routable IP address to use in endpoint options
///
/// Per `feat_req_someipsd_814`, endpoint options must contain valid routable IP addresses.
/// Returns the configured advertised IP; `sd_unicast` is a [`UnicastAddress`] so this
/// is always valid.
const fn get_endpoint_ip(state: &RuntimeState) -> Ipv4Addr {
    state.config.unicast_ip()
}

/// Handle `Command::Find`
pub fn handle_find(
    service_id: crate::ServiceId,
    instance_id: crate::InstanceId,
    major_version: crate::MajorVersion,
    notify: tokio::sync::mpsc::Sender<ServiceFound>,
    state: &mut RuntimeState,
    actions: &mut Vec<Action>,
) {
    let search_key = ServiceKey::new(service_id, instance_id, major_version.value());

    // Check if we already have a matching discovered service whose offer is still alive.
    // Wildcards apply on the search side only (see ServiceKey::matches()). Expired entries
    // linger until the periodic purge and must not resolve a find.
    let found = state
        .discovered
        .iter()
        .find(|entry| search_key.matches(*entry.key()) && entry.is_alive());

    if let Some(discovered_service) = found {
        let _ = notify.try_send(ServiceFound {
            key: *discovered_service.key(),
            offered_endpoints: discovered_service.value().offered_endpoints.clone(),
            sd_endpoint: discovered_service.value().sd_endpoint,
        });
    } else {
        state.find_requests.insert(
            search_key,
            FindRequest {
                notify,
                repetitions_left: DEFAULT_FIND_REPETITIONS,
                last_find: Instant::now(),
            },
        );

        let msg = build_find_message(
            search_key,
            state.sd_flags(false), // Multicast FindService, so FLAG_UNICAST=0
            state.config.find_ttl,
        );

        actions.push(Action::SendSd {
            message: msg,
            target: state.config.sd_multicast_addr(),
        });
    }
}

/// Handle `Command::Call`
pub fn handle_call(
    service_id: crate::ServiceId,
    interface_version: u8,
    method_id: crate::MethodId,
    payload: &Bytes,
    response: tokio::sync::oneshot::Sender<crate::error::Result<Response>>,
    target_endpoint: SocketAddrV4,
    target_transport: Transport,
    state: &mut RuntimeState,
    actions: &mut Vec<Action>,
) {
    let session_id = state.next_payload_session_id();
    let client_id = state.client_id;

    // Build request message
    let request_data = build_request(
        service_id,
        method_id,
        ClientId(client_id),
        SessionId(session_id),
        interface_version,
        payload,
    );

    // Register pending call
    let call_key = CallKey {
        client_id,
        session_id,
    };
    state
        .pending_calls
        .insert(call_key, PendingCall { response });

    actions.push(Action::SendClientMessage {
        data: request_data,
        target: target_endpoint,
        transport: target_transport,
    });
}

/// Handle `Command::FireAndForget`
pub fn handle_fire_and_forget(
    service_id: crate::ServiceId,
    interface_version: u8,
    method_id: crate::MethodId,
    payload: &Bytes,
    target_endpoint: SocketAddrV4,
    target_transport: Transport,
    state: &RuntimeState,
    actions: &mut Vec<Action>,
) {
    let session_id = 0;
    let client_id = state.client_id;

    // Build fire-and-forget message (no response tracking needed)
    let request_data = build_fire_and_forget(
        service_id,
        method_id,
        ClientId(client_id),
        SessionId(session_id),
        interface_version,
        payload,
    );

    actions.push(Action::SendClientMessage {
        data: request_data,
        target: target_endpoint,
        transport: target_transport,
    });
}

/// Handle `Command::Subscribe` for UDP transport
///
/// This handler processes UDP subscriptions synchronously (inline in the event loop)
/// since UDP socket binding is instant and doesn't block.
///
/// For UDP subscriptions, creates a dedicated UDP socket with ephemeral port per subscription
/// to enable proper eventgroup isolation (per-subscription sockets like TCP's per-subscription connections).
///
/// ## Endpoint Reuse Strategy
/// - Reuse shared endpoint across DIFFERENT services (for efficiency)
/// - Use dedicated socket for SAME service different eventgroup (for correct event routing)
///
/// The SOME/IP event wire format doesn't include eventgroup info, so if multiple
/// eventgroups of the same service share an endpoint, the server sends all events
/// to that endpoint and the client can't distinguish which subscription should
/// receive which event.
pub async fn handle_subscribe_udp<U: UdpSocket>(
    service_id: crate::ServiceId,
    instance_id: crate::InstanceId,
    major_version: u8,
    eventgroup_ids: vec1::Vec1<u16>,
    incoming_events_channel: tokio::sync::mpsc::Sender<Event>,
    result_response_channel: tokio::sync::oneshot::Sender<crate::error::Result<u64>>,
    sd_endpoint: SocketAddrV4,
    remote_endpoint: SocketAddrV4,
    local_port: PortSpec,
    state: &mut RuntimeState,
) {
    let key = ServiceKey::new(service_id, instance_id, major_version);

    // Generate a single subscription ID for all eventgroups
    let subscription_id = state.next_subscription_id();

    // UDP subscription endpoint selection
    let endpoint_ip = get_endpoint_ip(state);
    unsubscribe_abandoned_udp_subscriptions(state);
    state.prune_closed_subscription_endpoints();

    // Check if this service already has a subscription - if so, need a different endpoint
    // to ensure events are routed to the correct subscription
    let service_already_has_subscription = state
        .subscriptions
        .get(&key)
        .is_some_and(|subs| !subs.is_empty());

    // With a single port per attempt, just check if it's already owned by this
    // service. If so, fail immediately — SubscriptionBuilder retries with the
    // next policy entry.
    if service_already_has_subscription
        && let PortSpec::Fixed(p) = local_port
        && state
            .subscription_endpoint_usage
            .get(&p)
            .is_some_and(|svcs| svcs.contains(&(service_id.value(), instance_id.value())))
    {
        let _ = result_response_channel.send(Err(crate::error::Error::Io(std::io::Error::from(
            std::io::ErrorKind::AddrInUse,
        ))));
        return;
    }

    let (endpoint_for_subscribe, has_dedicated_socket) = if service_already_has_subscription {
        // This service already has a subscription using some endpoint.
        // Try to REUSE an existing endpoint from a DIFFERENT service first —
        // but only when no specific local port was requested (otherwise we must bind
        // to the requested port and cannot share someone else's socket).
        // Only create a new socket if no reusable endpoint exists.
        let reuse_port = if local_port == PortSpec::Any {
            state.find_reusable_subscription_endpoint(service_id.value(), instance_id.value())
        } else {
            // local_port was selected above to not be already owned by this service.
            state.find_existing_port_for_spec(local_port)
        };
        if let Some(reusable_port) = reuse_port
            && let Some(has_dedicated_socket) = attach_to_subscription_endpoint(
                state,
                reusable_port,
                key,
                remote_endpoint,
                &incoming_events_channel,
            )
        {
            // Found an endpoint used by other services but not this one - reuse it!
            let reused_endpoint = SocketAddrV4::new(endpoint_ip, reusable_port);
            tracing::debug!(
                "Reusing existing endpoint {} for subscription to {:04x}:{:04x} eventgroups {:?}",
                reused_endpoint,
                service_id.value(),
                instance_id.value(),
                eventgroup_ids
            );

            // Register this service's usage of the endpoint
            state.register_subscription_endpoint(
                reusable_port,
                service_id.value(),
                instance_id.value(),
            );

            complete_udp_subscription(
                state,
                key,
                subscription_id,
                &eventgroup_ids,
                &incoming_events_channel,
                result_response_channel,
                reused_endpoint,
                has_dedicated_socket,
                sd_endpoint,
            );
            return;
        } // end reuse_port check

        // No reusable/existing endpoint found — create a new dedicated socket
        match spawn_udp_subscription_socket::<U>(
            state,
            endpoint_ip,
            key,
            remote_endpoint,
            incoming_events_channel.clone(),
            *eventgroup_ids.first(),
            local_port,
        )
        .await
        {
            Ok(dedicated_endpoint) => {
                tracing::debug!(
                    "Created dedicated UDP socket {} for subscription to {:04x}:{:04x} eventgroups {:?} (no reusable endpoint)",
                    dedicated_endpoint,
                    service_id.value(),
                    instance_id.value(),
                    eventgroup_ids
                );

                // Register this new endpoint's usage
                state.register_subscription_endpoint(
                    dedicated_endpoint.port(),
                    service_id.value(),
                    instance_id.value(),
                );

                complete_udp_subscription(
                    state,
                    key,
                    subscription_id,
                    &eventgroup_ids,
                    &incoming_events_channel,
                    result_response_channel,
                    dedicated_endpoint,
                    true,
                    sd_endpoint,
                );
                return;
            }
            Err(e) => {
                tracing::error!(
                    "Failed to create dedicated UDP socket for subscription: {}",
                    e
                );
                let _ = result_response_channel.send(Err(crate::error::Error::Io(e)));
                return;
            }
        }
    } else if local_port != PortSpec::Any {
        // First subscription for this service with a specific port.
        // If a socket is already bound to that port (by a previous subscription for a different
        // service), share it rather than trying to bind again.
        if let Some(existing_port) = state.find_existing_port_for_spec(local_port)
            && let Some(has_dedicated_socket) = attach_to_subscription_endpoint(
                state,
                existing_port,
                key,
                remote_endpoint,
                &incoming_events_channel,
            )
        {
            state.register_subscription_endpoint(
                existing_port,
                service_id.value(),
                instance_id.value(),
            );
            // Fall through to the completion at the bottom of the function.
            (
                SocketAddrV4::new(endpoint_ip, existing_port),
                has_dedicated_socket,
            )
        } else {
            // No existing socket — bind a dedicated one on the requested port.
            match spawn_udp_subscription_socket::<U>(
                state,
                endpoint_ip,
                key,
                remote_endpoint,
                incoming_events_channel.clone(),
                *eventgroup_ids.first(),
                local_port,
            )
            .await
            {
                Ok(dedicated_endpoint) => {
                    state.register_subscription_endpoint(
                        dedicated_endpoint.port(),
                        service_id.value(),
                        instance_id.value(),
                    );

                    complete_udp_subscription(
                        state,
                        key,
                        subscription_id,
                        &eventgroup_ids,
                        &incoming_events_channel,
                        result_response_channel,
                        dedicated_endpoint,
                        true,
                        sd_endpoint,
                    );
                    return;
                }
                Err(e) => {
                    tracing::error!(
                        "Failed to create dedicated UDP socket for subscription: {}",
                        e
                    );
                    let _ = result_response_channel.send(Err(crate::error::Error::Io(e)));
                    return;
                }
            }
        } // close `else { match ... }` arm of `if let Some(existing_port) ...`
    } else {
        // First subscription for this service - use the shared RPC endpoint
        state.register_subscription_endpoint(
            state.client_rpc_endpoint.port(),
            service_id.value(),
            instance_id.value(),
        );
        (
            SocketAddrV4::new(endpoint_ip, state.client_rpc_endpoint.port()),
            false,
        )
    };

    complete_udp_subscription(
        state,
        key,
        subscription_id,
        &eventgroup_ids,
        &incoming_events_channel,
        result_response_channel,
        endpoint_for_subscribe,
        has_dedicated_socket,
        sd_endpoint,
    );
}

/// Unsubscribe UDP subscriptions whose events can no longer reach anyone.
///
/// A subscribe future dropped before its response (e.g. by a timeout) never yields a
/// `Subscription`, so no `Unsubscribe` ever arrives for it, yet its entries stay in
/// `state.subscriptions` and keep the server sending to their endpoint. Unsubscribing
/// them sends StopSubscribe and releases their endpoint, so the port can be bound
/// again without receiving this service's events in another subscription.
///
/// Their pending ACK is forgotten as well: the StopSubscribe cancels their Subscribe
/// on the server, so a retry of the same eventgroup must send its own Subscribe
/// (after the StopSubscribe) rather than wait for the cancelled one's ACK.
fn unsubscribe_abandoned_udp_subscriptions(state: &mut RuntimeState) {
    let abandoned: Vec<(ServiceKey, u64, u16)> = state
        .subscriptions
        .iter()
        .flat_map(|(key, subs)| {
            subs.iter()
                .filter(|sub| sub.transport == Transport::Udp && sub.events_tx.is_closed())
                .map(|sub| (*key, sub.subscription_id, sub.eventgroup_id))
        })
        .collect();
    for (key, subscription_id, eventgroup_id) in abandoned {
        let (Some(service_id), Some(instance_id)) = (
            crate::ServiceId::new(key.service_id),
            crate::InstanceId::new(key.instance_id),
        ) else {
            continue;
        };
        state.forget_pending_subscription(key, subscription_id, eventgroup_id);
        tracing::debug!(
            "Unsubscribing abandoned subscription {} on {:04x}:{:04x} v{} eventgroup {:04x}",
            subscription_id,
            key.service_id,
            key.instance_id,
            key.major_version,
            eventgroup_id
        );
        handle_unsubscribe(
            service_id,
            instance_id,
            key.major_version,
            eventgroup_id,
            subscription_id,
            state,
        );
    }
}

/// Send StopSubscribe for UDP subscriptions removed while the server may still hold them.
///
/// Used when subscription state is dropped without an `Unsubscribe`, but the server
/// may still send events to the subscriptions' endpoints until their subscribe TTL
/// ends:
/// - the service's offer TTL expired: offers stopped reaching this client, yet the
///   server may still run;
/// - a multi-eventgroup subscription failed on the NACK of one eventgroup: the server
///   accepted (or will accept) the others.
///
/// Once their socket closes, such a port can be bound by another subscription, which
/// would then receive this service's events, so the server is told to stop first.
pub fn stop_removed_udp_subscriptions(
    state: &mut RuntimeState,
    key: ServiceKey,
    subscriptions: &[ClientSubscription],
    sd_endpoint: SocketAddrV4,
) {
    let endpoint_ip = get_endpoint_ip(state);
    let mut stopped = std::collections::HashSet::new();
    for sub in subscriptions
        .iter()
        .filter(|sub| sub.transport == Transport::Udp)
    {
        let port = sub.local_endpoint.port();
        if !stopped.insert((sub.eventgroup_id, port)) {
            continue;
        }
        tracing::debug!(
            "Stopping removed subscription to {:04x}:{:04x} v{} eventgroup {:04x} on port {}",
            key.service_id,
            key.instance_id,
            key.major_version,
            sub.eventgroup_id,
            port
        );
        let msg = build_unsubscribe_message_multi(
            key,
            &[sub.eventgroup_id],
            SocketAddrV4::new(endpoint_ip, port),
            port,
            state.sd_flags(true),
            Transport::Udp,
        );
        state.queue_unicast_sd(msg, sd_endpoint);
    }
}

/// Attach a subscription of `key` to the subscription endpoint already open on `port`.
///
/// Returns whether the subscription then receives its events on a dedicated socket
/// (`Some(true)`: added to that socket's routes) or on the shared client RPC endpoint
/// (`Some(false)`: routed by the event loop), or `None` if no open UDP subscription
/// socket on `port` can deliver its events.
fn attach_to_subscription_endpoint(
    state: &RuntimeState,
    port: u16,
    key: ServiceKey,
    remote: SocketAddrV4,
    events_tx: &mpsc::Sender<Event>,
) -> Option<bool> {
    if port == state.client_rpc_endpoint.port() {
        return Some(false);
    }
    let socket = state.dedicated_subscription_sockets.get(&port)?;
    socket
        .routes
        .add(key, remote, events_tx.clone())
        .then_some(true)
}

/// Handle the unsubscribe of one eventgroup of a dropped `Subscription`
pub fn handle_unsubscribe(
    service_id: crate::ServiceId,
    instance_id: crate::InstanceId,
    major_version: u8,
    eventgroup_id: u16,
    subscription_id: u64,
    state: &mut RuntimeState,
) {
    let key = ServiceKey::new(service_id, instance_id, major_version);

    // First, gather info we need while holding an immutable borrow, then modify
    let (removed_endpoint, remaining_for_eventgroup, transport) = {
        let Some(subs) = state.subscriptions.get_mut(&key) else {
            tracing::warn!(
                "Unsubscribe for unknown service sub_id {} on {:04x}:{:04x} v{} eventgroup {:04x}",
                subscription_id,
                service_id.value(),
                instance_id.value(),
                major_version,
                eventgroup_id
            );
            return;
        };

        // Capture the local_endpoint of the subscription being removed (for endpoint reuse tracking)
        // Note: A multi-eventgroup subscription has multiple entries (one per eventgroup),
        // all sharing the same subscription_id but with different eventgroup_ids.
        // We need to find and remove only the entry for this specific eventgroup.
        let removed = subs
            .iter()
            .find(|s| s.subscription_id == subscription_id && s.eventgroup_id == eventgroup_id)
            .map(|s| (s.local_endpoint, s.transport));

        let removed_endpoint = removed.map(|(endpoint, _)| endpoint);
        let transport = removed.map(|(_, transport)| transport);

        // Remove only the entry for this specific eventgroup (not all entries with this subscription_id)
        subs.retain(|s| {
            !(s.subscription_id == subscription_id && s.eventgroup_id == eventgroup_id)
        });

        // Count remaining subscriptions of this eventgroup on the same endpoint port.
        // The server keeps one subscriber per (eventgroup, endpoint), so only these
        // share the server-side subscription that a StopSubscribe would end; one on
        // another port keeps its own and is unaffected by stopping this endpoint.
        let remaining_for_eventgroup = removed_endpoint.map_or(0, |endpoint| {
            subs.iter()
                .filter(|s| {
                    s.eventgroup_id == eventgroup_id && s.local_endpoint.port() == endpoint.port()
                })
                .count()
        });

        (removed_endpoint, remaining_for_eventgroup, transport)
    };

    // Check if this specific port is still used by any remaining subscription for this
    // service instance. The endpoint registry tracks (service_id, instance_id) without the
    // major version, so subscriptions of every major version keep a shared port registered.
    // This holds for a dedicated socket too: it stays open while any subscription is
    // routed on it, so another major version sharing it keeps the port registered.
    let port_still_in_use = removed_endpoint.is_none_or(|endpoint| {
        state
            .subscriptions
            .iter()
            .filter(|(k, _)| k.service_id == key.service_id && k.instance_id == key.instance_id)
            .flat_map(|(_, subs)| subs)
            .any(|s| s.local_endpoint.port() == endpoint.port())
    });

    // If this port is no longer used by any subscription for this service, unregister it
    // This allows the port to be reused by future subscriptions.
    // Only UDP subscriptions are tracked in the endpoint registry (TCP local ports
    // are not UDP sockets and must never be offered for UDP reuse).
    if !port_still_in_use
        && transport == Some(Transport::Udp)
        && let Some(endpoint) = removed_endpoint
    {
        state.unregister_subscription_endpoint(
            endpoint.port(),
            service_id.value(),
            instance_id.value(),
        );
        tracing::debug!(
            "Unregistered service {:04x}:{:04x} from endpoint port {} (no more subscriptions using this port)",
            service_id.value(),
            instance_id.value(),
            endpoint.port()
        );
    }

    // Only send SD StopSubscribe if no other subscription of this eventgroup still
    // uses the same endpoint
    if remaining_for_eventgroup > 0 {
        tracing::debug!(
            "Subscription {} dropped for {:04x}:{:04x} v{} eventgroup {:04x}, but {} other(s) remain",
            subscription_id,
            service_id.value(),
            instance_id.value(),
            major_version,
            eventgroup_id,
            remaining_for_eventgroup
        );
        return;
    }

    // No entry was found: the subscription is already gone, e.g. a `Subscription`
    // dropped just before another subscribe unsubscribed it as abandoned
    // (`unsubscribe_abandoned_udp_subscriptions`), which already sent StopSubscribe.
    let Some(subscription_endpoint) = removed_endpoint else {
        tracing::debug!(
            "No StopSubscribe for {:04x}:{:04x} eventgroup {:04x}: \
             subscription {} already removed",
            service_id.value(),
            instance_id.value(),
            eventgroup_id,
            subscription_id
        );
        return;
    };

    // We should ge this from the subscription
    let sd_endpoint = if let Some(discovered) = state.discovered.get(&key) {
        discovered.sd_endpoint
    } else {
        tracing::warn!(
            "Trying to unsubscribe from eventgroup {:04x} on service {:04x} instance {:04x}, but service not discovered",
            eventgroup_id,
            service_id.value(),
            instance_id.value()
        );
        return;
    };

    tracing::info!(
        "Unsubscribing from {:04x}:{:04x} v{} eventgroup {:04x}",
        service_id.value(),
        instance_id.value(),
        major_version,
        eventgroup_id
    );

    // Per feat_req_someipsd_1177: StopSubscribeEventgroup shall reference the same
    // options the SubscribeEventgroup Entry referenced. For TCP the endpoint is the
    // connection's local address, which can differ from `sd_unicast`.
    let endpoint_for_unsubscribe = subscription_endpoint;

    let Some(transport) = transport else {
        tracing::error!(
            "Cannot unsubscribe from {:04x}:{:04x} eventgroup {:04x}: \
                 subscription transport type unknown",
            service_id.value(),
            instance_id.value(),
            eventgroup_id
        );
        return;
    };

    let msg = build_unsubscribe_message_multi(
        key,
        &[eventgroup_id],
        endpoint_for_unsubscribe,
        subscription_endpoint.port(),
        state.sd_flags(true),
        transport,
    );

    // Queue unsubscribe for time-based clustering with other SD messages
    state.queue_unicast_sd(msg, sd_endpoint);
}

// ============================================================================
// INCOMING MESSAGE HANDLERS (CLIENT-SIDE)
// ============================================================================

/// Handle an incoming response (client-side)
pub fn handle_incoming_response(header: &Header, payload: Bytes, state: &mut RuntimeState) {
    let call_key = CallKey {
        client_id: header.client_id,
        session_id: header.session_id,
    };

    if let Some(pending) = state.pending_calls.remove(&call_key) {
        let response = Response {
            return_code: header.return_code,
            payload,
        };

        let _ = pending.response.send(Ok(response));
    } else {
        tracing::trace!(
            "Received response for unknown call {:04x}:{:04x}",
            header.client_id,
            header.session_id
        );
    }
}

/// Fail the pending call of `request`, which could not be sent, so that its
/// caller does not wait for a response that cannot come.
///
/// A request without a pending call (fire-and-forget) is left alone.
pub fn fail_unsent_call(
    request: &[u8],
    error: crate::error::Error,
    pending_calls: &mut std::collections::HashMap<CallKey, PendingCall>,
) {
    let Some(header) = Header::parse(&mut &*request) else {
        return;
    };
    let call_key = CallKey {
        client_id: header.client_id,
        session_id: header.session_id,
    };
    if let Some(pending) = pending_calls.remove(&call_key) {
        let _ = pending.response.send(Err(error));
    }
}

/// Handle an incoming notification (event)
pub fn handle_incoming_notification(
    header: &Header,
    payload: Bytes,
    from: SocketAddrV4,
    state: &mut RuntimeState,
    subscription_id: u64,
    transport: Transport,
) {
    // Method ID is the event ID for notifications
    let Some(event_id) = EventId::new(header.method_id) else {
        return; // Invalid event ID
    };

    let event = Event { event_id, payload };

    // Determine which service instance this event is from by looking up the 'from' address
    // in discovered services
    // TODO: we need to be more precise here
    let Some(key): Option<ServiceKey> = state
        .discovered
        .iter()
        .find(|entry| entry.key().service_id == header.service_id && entry.value().sends_from(from))
        .map(|entry| *entry.key())
    else {
        tracing::warn!(
            "Received event {:04x} from unknown service {:04x} at {}",
            header.method_id,
            header.service_id,
            from
        );
        return;
    };

    // Find subscriptions for this service (dynamic via SD)
    // TCP connection sharing strategy:
    // - Different services CAN share connection (route by service_id in header)
    // - Same service different eventgroups use separate connections (slot-based conn_key)
    //
    // Routing logic uses tcp_conn_key to match events to subscriptions:
    // - Events arrive with a connection's subscription_id (the conn_key used when connecting)
    // - Route to subscriptions with matching tcp_conn_key
    //
    // A multi-eventgroup subscription is stored as one `ClientSubscription` per
    // eventgroup, all sharing `subscription_id` and `events_tx`. The event header
    // carries no eventgroup, so deliver at most once per `subscription_id`.
    if let Some(subs) = state.subscriptions.get_mut(&key) {
        let mut delivered: Vec<u64> = Vec::new();
        for sub in subs {
            // UDP subscriptions have dedicated sockets and skip this path entirely
            if sub.has_dedicated_socket {
                continue; // This subscription receives events on its own dedicated socket
            }

            // Connection keys are only meaningful within one transport: UDP subscriptions
            // on the shared endpoint use 0.
            if sub.transport != transport {
                continue;
            }

            // TCP subscriptions: Route based on connection key matching
            // The subscription_id in TcpMessage is the conn_key used when the connection was established.
            // Route events to subscriptions with matching tcp_conn_key.
            if sub.tcp_conn_key != subscription_id {
                continue;
            }

            if delivered.contains(&sub.subscription_id) {
                continue;
            }
            delivered.push(sub.subscription_id);

            forward_event(
                &sub.events_tx,
                &mut sub.dropped_events,
                event.clone(),
                format_args!(
                    "subscription {} (service {:04x}, {:?}, from {})",
                    sub.subscription_id, key.service_id, sub.transport, from
                ),
            );
        }
    }
}

/// Forwards `event` to an event channel fed by the runtime event loop
/// (shared UDP endpoint, TCP connections).
///
/// A full channel drops only this event; the backlog start and the resume
/// (with the dropped count) are logged once each via `drops`. A closed
/// channel means the receiver was dropped; its entry is cleaned up by the
/// unsubscribe path, so it is only logged at debug level.
fn forward_event(
    events_tx: &mpsc::Sender<Event>,
    drops: &mut DroppedEventTracker,
    event: Event,
    receiver: std::fmt::Arguments<'_>,
) {
    match events_tx.try_send(event) {
        Ok(()) => {
            if let Some(dropped) = drops.record_delivery() {
                tracing::warn!(
                    "{} resumed event delivery after dropping {} events (channel full)",
                    receiver,
                    dropped
                );
            }
        }
        Err(TrySendError::Full(dropped)) => {
            if drops.record_drop() {
                tracing::warn!(
                    "Event channel full for {}, dropping events starting with {:04x} until the application catches up",
                    receiver,
                    dropped.event_id.value()
                );
            }
        }
        Err(TrySendError::Closed(dropped)) => tracing::debug!(
            "Event channel closed for {}, dropping event {:04x}",
            receiver,
            dropped.event_id.value()
        ),
    }
}

// ============================================================================
// MESSAGE BUILDING (CLIENT-SIDE)
// ============================================================================

use crate::wire::{ClientId, MessageIds, SessionId, build_someip_message};

/// Header identifiers of an outgoing method call.
const fn method_call_ids(
    service_id: crate::ServiceId,
    method_id: crate::MethodId,
    client_id: ClientId,
    session_id: SessionId,
) -> MessageIds {
    MessageIds {
        service_id: service_id.value(),
        method_id: method_id.value(),
        client_id: client_id.0,
        session_id: session_id.0,
    }
}

/// Build a SOME/IP request message
pub fn build_request(
    service_id: crate::ServiceId,
    method_id: crate::MethodId,
    client_id: ClientId,
    session_id: SessionId,
    interface_version: u8,
    payload: &[u8],
) -> Bytes {
    build_someip_message(
        method_call_ids(service_id, method_id, client_id, session_id),
        interface_version,
        MessageType::Request,
        ReturnCode::Ok,
        payload,
    )
}

/// Build a SOME/IP fire-and-forget (`REQUEST_NO_RETURN`) message
pub fn build_fire_and_forget(
    service_id: crate::ServiceId,
    method_id: crate::MethodId,
    client_id: ClientId,
    session_id: SessionId,
    interface_version: u8,
    payload: &[u8],
) -> Bytes {
    build_someip_message(
        method_call_ids(service_id, method_id, client_id, session_id),
        interface_version,
        MessageType::RequestNoReturn,
        ReturnCode::Ok,
        payload,
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::future::{Future, ready};
    use std::io;
    use std::time::Duration;

    /// A request that could not be sent fails its call instead of leaving the
    /// caller waiting for a response forever; other calls stay pending.
    #[test]
    fn unsent_request_fails_only_its_own_call() {
        let mut pending_calls = HashMap::new();
        let (unsent_tx, mut unsent_rx) = tokio::sync::oneshot::channel();
        let (other_tx, mut other_rx) = tokio::sync::oneshot::channel();
        let unsent = CallKey {
            client_id: 0x0001,
            session_id: 0x0007,
        };
        let other = CallKey {
            client_id: 0x0001,
            session_id: 0x0008,
        };
        pending_calls.insert(
            unsent,
            PendingCall {
                response: unsent_tx,
            },
        );
        pending_calls.insert(other, PendingCall { response: other_tx });

        let request = build_request(
            crate::ServiceId::new(0x1234).unwrap(),
            crate::MethodId::new(0x0001).unwrap(),
            ClientId(0x0001),
            SessionId(0x0007),
            1,
            b"payload",
        );
        let error = std::io::Error::from(std::io::ErrorKind::WouldBlock);
        fail_unsent_call(&request, error.into(), &mut pending_calls);

        assert!(matches!(unsent_rx.try_recv(), Ok(Err(_))));
        assert!(other_rx.try_recv().is_err(), "other call must stay pending");
        assert_eq!(pending_calls.keys().collect::<Vec<_>>(), vec![&other]);
    }

    #[test]
    fn dropped_event_tracker_reports_backlog_start_once() {
        let mut drops = DroppedEventTracker::default();
        assert!(drops.record_drop());
        assert!(!drops.record_drop());
        assert!(!drops.record_drop());
    }

    #[test]
    fn dropped_event_tracker_reports_count_on_resume_and_resets() {
        let mut drops = DroppedEventTracker::default();
        assert_eq!(drops.record_delivery(), None);
        drops.record_drop();
        drops.record_drop();
        assert_eq!(drops.record_delivery(), Some(2));
        assert_eq!(drops.record_delivery(), None);
        assert!(
            drops.record_drop(),
            "a new backlog starts after delivery resumed"
        );
        assert_eq!(drops.record_delivery(), Some(1));
    }

    /// A UDP socket that never receives a datagram: with `RECEIVE_FAILS`, every
    /// receive fails; otherwise every receive waits forever.
    struct TestSocket<const RECEIVE_FAILS: bool>(SocketAddrV4);

    /// A UDP socket whose every receive fails.
    type ReceiveFailingSocket = TestSocket<true>;
    /// A UDP socket on which no datagram ever arrives.
    type SilentSocket = TestSocket<false>;

    impl<const RECEIVE_FAILS: bool> UdpSocket for TestSocket<RECEIVE_FAILS> {
        fn bind(addr: SocketAddrV4) -> impl Future<Output = io::Result<Self>> + Send {
            ready(Ok(Self(addr)))
        }

        fn send_to(
            &self,
            buf: &[u8],
            _target: SocketAddrV4,
        ) -> impl Future<Output = io::Result<usize>> + Send {
            ready(Ok(buf.len()))
        }

        fn recv_from(
            &self,
            _buf: &mut [u8],
        ) -> impl Future<Output = io::Result<(usize, SocketAddrV4)>> + Send {
            async {
                if RECEIVE_FAILS {
                    Err(io::Error::other("receive failed"))
                } else {
                    std::future::pending().await
                }
            }
        }

        fn join_multicast_v4(&self, _multiaddr: Ipv4Addr, _interface: Ipv4Addr) -> io::Result<()> {
            Ok(())
        }

        fn leave_multicast_v4(&self, _multiaddr: Ipv4Addr, _interface: Ipv4Addr) -> io::Result<()> {
            Ok(())
        }

        fn local_addr(&self) -> io::Result<SocketAddrV4> {
            Ok(self.0)
        }
    }

    fn test_state() -> RuntimeState {
        let config = crate::config::RuntimeConfig {
            sd_multicast: crate::config::MulticastAddress::try_from(Ipv4Addr::new(239, 255, 0, 1))
                .unwrap(),
            sd_unicast: crate::config::UnicastAddress::try_from(Ipv4Addr::LOCALHOST).unwrap(),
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
        };
        let (client_rpc_tx, _) = mpsc::channel(1);
        RuntimeState::new(
            "127.0.0.1:30490".parse().unwrap(),
            "127.0.0.1:49152".parse().unwrap(),
            client_rpc_tx,
            config,
        )
    }

    /// A dedicated UDP subscription socket whose receive fails delivers no more
    /// events, so it must take no more subscriptions: one that would share its
    /// port then binds a socket of its own (`attach_to_subscription_endpoint`
    /// returns `None`) instead of waiting on a dead socket forever.
    #[test_log::test(tokio::test)]
    async fn udp_subscription_socket_takes_no_subscriptions_after_receive_error() {
        let owner = ServiceKey {
            service_id: 0x1111,
            instance_id: 1,
            major_version: 1,
        };
        let sharer = ServiceKey {
            service_id: 0x2222,
            ..owner
        };
        let server: SocketAddrV4 = "10.0.0.1:30501".parse().unwrap();
        let mut state = test_state();
        // The owner's subscription stays alive: only the receive error closes the socket.
        let (owner_tx, _owner_rx) = mpsc::channel(1);

        let local = spawn_udp_subscription_socket::<ReceiveFailingSocket>(
            &mut state,
            Ipv4Addr::new(10, 0, 0, 2),
            owner,
            server,
            owner_tx,
            1,
            PortSpec::Fixed(40000),
        )
        .await
        .unwrap();

        let socket = state
            .dedicated_subscription_sockets
            .get_mut(&local.port())
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), &mut socket.task)
            .await
            .expect("the socket task must end once its receive fails")
            .unwrap();

        let (sharer_tx, _sharer_rx) = mpsc::channel(1);
        assert!(
            attach_to_subscription_endpoint(&state, local.port(), sharer, server, &sharer_tx)
                .is_none(),
            "a socket that no longer receives must not take new subscriptions"
        );
    }

    /// Spawn a [`SilentSocket`] subscription socket on `port` for `owner`.
    async fn spawn_silent_socket(
        state: &mut RuntimeState,
        port: u16,
        owner: ServiceKey,
        owner_tx: mpsc::Sender<Event>,
    ) {
        spawn_udp_subscription_socket::<SilentSocket>(
            state,
            Ipv4Addr::new(10, 0, 0, 2),
            owner,
            "10.0.0.1:30501".parse().unwrap(),
            owner_tx,
            1,
            PortSpec::Fixed(port),
        )
        .await
        .unwrap();
    }

    /// Without any datagram arriving, a shared dedicated UDP subscription socket
    /// stays open while any subscription on it is alive (the owner's drop alone
    /// must not close it) and closes once every subscription on it is dropped.
    #[test_log::test(tokio::test)]
    async fn shared_udp_subscription_socket_closes_once_every_subscription_dropped() {
        let owner = ServiceKey {
            service_id: 0x1111,
            instance_id: 1,
            major_version: 1,
        };
        let sharer = ServiceKey {
            service_id: 0x2222,
            ..owner
        };
        let port = 40001;
        let mut state = test_state();
        let (owner_tx, owner_rx) = mpsc::channel(1);
        spawn_silent_socket(&mut state, port, owner, owner_tx).await;
        let (sharer_tx, sharer_rx) = mpsc::channel(1);
        assert_eq!(
            attach_to_subscription_endpoint(
                &state,
                port,
                sharer,
                "10.0.0.1:30501".parse().unwrap(),
                &sharer_tx
            ),
            Some(true)
        );
        drop(sharer_tx);
        let task = &mut state
            .dedicated_subscription_sockets
            .get_mut(&port)
            .unwrap()
            .task;

        drop(owner_rx);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut *task)
                .await
                .is_err(),
            "the socket must stay open for the sharing subscription"
        );

        drop(sharer_rx);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the socket must close once every subscription is dropped")
            .unwrap();
    }

    /// A subscription asking for the fixed port of a dedicated UDP subscription
    /// socket whose subscription is still alive must not take the socket away
    /// from it: only the socket of dropped subscriptions is released for rebinding.
    #[test_log::test(tokio::test)]
    async fn live_udp_subscription_socket_is_kept_when_its_fixed_port_is_requested() {
        let owner = ServiceKey {
            service_id: 0x1111,
            instance_id: 1,
            major_version: 1,
        };
        let other = ServiceKey {
            service_id: 0x2222,
            ..owner
        };
        let port = 40003;
        let mut state = test_state();
        let (owner_tx, mut owner_rx) = mpsc::channel(1);
        spawn_silent_socket(&mut state, port, owner, owner_tx).await;
        // Let the receiver task start waiting on the subscription's channel.
        tokio::task::yield_now().await;

        let (other_tx, _other_rx) = mpsc::channel(1);
        spawn_silent_socket(&mut state, port, other, other_tx).await;
        tokio::task::yield_now().await;

        assert!(
            matches!(owner_rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)),
            "the live subscription must keep its socket"
        );
    }

    /// A subscription removed from the runtime (e.g. its service stopped offering)
    /// ends even though no datagram arrives on its dedicated UDP subscription
    /// socket: the receiver task must not keep its channel open.
    #[test_log::test(tokio::test)]
    async fn pruned_udp_subscription_ends_without_traffic() {
        let owner = ServiceKey {
            service_id: 0x1111,
            instance_id: 1,
            major_version: 1,
        };
        let port = 40002;
        let mut state = test_state();
        let (owner_tx, mut owner_rx) = mpsc::channel(1);
        spawn_silent_socket(&mut state, port, owner, owner_tx).await;
        // Let the receiver task start waiting on the subscription's channel.
        tokio::task::yield_now().await;

        // `state.subscriptions` holds no subscription of `owner`.
        state.prune_udp_subscription_routes();

        let ended = tokio::time::timeout(Duration::from_secs(5), owner_rx.recv())
            .await
            .expect("the pruned subscription must end");
        assert!(ended.is_none());
        let task = &mut state
            .dedicated_subscription_sockets
            .get_mut(&port)
            .unwrap()
            .task;
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the socket must close once its last subscription is pruned")
            .unwrap();
    }

    /// The runtime removed a dedicated-socket subscription (`StopOffer`, peer reboot, TTL
    /// expiry) while the application still holds the ended `Subscription`: its fixed port
    /// must be bindable again at once, before the socket task got polled.
    #[cfg(feature = "turmoil")]
    #[test]
    fn fixed_port_rebinds_once_runtime_removed_subscription_still_held() -> turmoil::Result {
        let mut sim = turmoil::Builder::new().build();
        sim.client("client", async {
            let mut state = test_state();
            let key = ServiceKey {
                service_id: 0x1234,
                instance_id: 1,
                major_version: 1,
            };
            let remote: SocketAddrV4 = "10.0.0.1:30501".parse()?;
            // The application keeps the receiver: the event channel stays open.
            let (events_tx, _subscription) = mpsc::channel(1);

            let endpoint = spawn_udp_subscription_socket::<turmoil::net::UdpSocket>(
                &mut state,
                Ipv4Addr::UNSPECIFIED,
                key,
                remote,
                events_tx.clone(),
                1,
                PortSpec::Any,
            )
            .await?;
            // The runtime removed the last ClientSubscription of the socket. Nothing is
            // awaited before the rebind, so the socket task has not run since.
            state.prune_udp_subscription_routes();

            let rebound = spawn_udp_subscription_socket::<turmoil::net::UdpSocket>(
                &mut state,
                Ipv4Addr::UNSPECIFIED,
                key,
                remote,
                events_tx,
                1,
                PortSpec::Fixed(endpoint.port()),
            )
            .await;
            assert!(
                rebound.is_ok(),
                "port {} still bound after the runtime removed its subscription: {:?}",
                endpoint.port(),
                rebound.err()
            );
            Ok(())
        });
        sim.run()
    }
}
