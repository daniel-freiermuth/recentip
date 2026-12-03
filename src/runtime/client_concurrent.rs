//! Concurrent TCP Subscribe command handling
//!
//! This module implements concurrent TCP Subscribe command processing to avoid blocking
//! the event loop during TCP connection establishment.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

use crate::config::{PortSpec, Transport};
use crate::error::Error;
use crate::net::TcpStream;
use crate::runtime::event_loop::SubscribeStateUpdate;
use crate::runtime::sd::build_subscribe_message_multi;
use crate::runtime::state::{RuntimeState, ServiceKey};
use crate::tcp::TcpConnectionPool;
use crate::{Event, InstanceId, ServiceId};

/// Handle Subscribe command for TCP transport concurrently.
///
/// This function runs in a spawned task and performs TCP connection establishment
/// (which may take up to 2 seconds on timeout). Once the connection is established,
/// it sends a state update back to the event loop with a closure that applies all
/// the necessary state mutations.
///
/// Per `feat_req_someipsd_767`:
/// > "The client shall open a TCP connection to the server and should be ready
/// > to receive message on that connection before sending the SubscribeEventgroup entry"
#[allow(clippy::too_many_arguments)]
pub async fn handle_subscribe_tcp<T: TcpStream>(
    service_id: ServiceId,
    instance_id: InstanceId,
    major_version: u8,
    eventgroup_ids: vec1::Vec1<u16>,
    events: mpsc::Sender<Event>,
    response: oneshot::Sender<crate::error::Result<u64>>,
    tcp_pool: Arc<TcpConnectionPool<T>>,
    update_tx: mpsc::Sender<SubscribeStateUpdate>,
    sd_endpoint: SocketAddrV4,
    tcp_endpoint: SocketAddrV4,
    subscription_id: u64,
    sd_flags: u8,
    subscribe_ttl: u32,
    // Pre-allocated connection key assigned by the event loop before spawning.
    // Using a pre-allocated key (rather than deriving it inside the task from
    // a snapshot of existing keys) ensures that concurrent subscribe tasks for
    // the same service instance always receive distinct slots.
    conn_key: u64,
    local_ip: Ipv4Addr,
    local_port: PortSpec,
) {
    let key = ServiceKey::new(service_id, instance_id, major_version);

    // conn_key is pre-allocated by the event loop — no slot search needed here.

    // Establish TCP connection. On port conflict, propagate the error back to
    // SubscriptionBuilder which retries with the next policy entry.
    let (endpoint_for_subscribe, routing_conn_key) = match tcp_pool
        .ensure_connected(tcp_endpoint, conn_key, local_ip, local_port)
        .await
    {
        Ok((local_addr, routing_conn_key)) => {
            tracing::debug!(
                "TCP connection established to {} (local addr: {}, conn_key: {}) for subscription to {:04x}:{:04x} eventgroups {:?}",
                tcp_endpoint,
                local_addr,
                routing_conn_key,
                service_id.value(),
                instance_id.value(),
                eventgroup_ids
            );
            (local_addr, routing_conn_key)
        }
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::AddrInUse | std::io::ErrorKind::AddrNotAvailable
            ) =>
        {
            tracing::debug!(
                "TCP connect from {:?} to {} failed ({}), port conflict",
                local_port,
                tcp_endpoint,
                e
            );
            let _ = update_tx
                .send(SubscribeStateUpdate::Failed {
                    response,
                    error: Error::Io(e),
                    release_conn_key: (key, conn_key),
                })
                .await;
            return;
        }
        Err(e) => {
            tracing::error!(
                "Failed to establish TCP connection to {} for subscription: {}",
                tcp_endpoint,
                e
            );
            let _ = update_tx
                .send(SubscribeStateUpdate::Failed {
                    response,
                    error: Error::Io(e),
                    release_conn_key: (key, conn_key),
                })
                .await;
            return;
        }
    };

    // Build the Subscribe SD message
    let msg = build_subscribe_message_multi(
        service_id.value(),
        instance_id.value(),
        major_version,
        &eventgroup_ids,
        endpoint_for_subscribe,
        endpoint_for_subscribe.port(),
        sd_flags,
        subscribe_ttl,
        Transport::Tcp,
    );

    // Send state update with closure to apply changes
    let update = SubscribeStateUpdate::Success {
        apply_state: Box::new(move |state: &mut RuntimeState| {
            // The conn_key is now committed to `subscriptions` — release it from pending.
            state.release_pending_tcp_conn_key(key, conn_key);

            // Record subscription state (subscriptions + pending tracking).
            // Route by the key of the connection actually used: a reused RPC
            // connection tags its events with 0, not with the allocated conn_key.
            let eventgroups_to_subscribe = state.record_subscription_state(
                key,
                subscription_id,
                &eventgroup_ids,
                &events,
                response,
                endpoint_for_subscribe,
                false,
                routing_conn_key,
                Some(tcp_endpoint),
                Transport::Tcp,
            );

            // Queue the Subscribe SD message.
            //
            // The first-waiter result only de-duplicates Subscribes that would
            // advertise an endpoint already being subscribed. A dedicated
            // connection (`routing_conn_key == conn_key`) has its own local
            // endpoint and notifications are routed by `conn_key`, so the
            // server must learn it even while another subscription to the same
            // eventgroup awaits its ACK; otherwise this subscription never
            // receives events. A reused RPC connection shares its endpoint, so
            // the de-duplication still applies there.
            let dedicated_connection = routing_conn_key == conn_key;
            if dedicated_connection || !eventgroups_to_subscribe.is_empty() {
                tracing::debug!(
                    "Subscribing to {:04x}:{:04x} v{} eventgroups {:?} via TCP (endpoint: {}, subscription_id: {})",
                    service_id.value(),
                    instance_id.value(),
                    major_version,
                    eventgroup_ids,
                    endpoint_for_subscribe,
                    subscription_id
                );
                state.queue_unicast_sd(msg, sd_endpoint);
            }
        }),
    };

    let _ = update_tx.send(update).await;
}
