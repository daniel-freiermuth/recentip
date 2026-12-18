//! TCP Pub/Sub Compliance Tests
//!
//! Tests for TCP-based event delivery in the Publish/Subscribe flow.
//! These complement the UDP tests in sd_pubsub.rs.
//!
//! Run with: cargo nextest run --features turmoil tcp_pubsub
//!
//! # Status
//!
//! **NOTE**: TCP event delivery for pub/sub is not yet fully implemented.
//! The server-to-client event path over TCP requires the client to establish
//! a TCP connection to the server BEFORE subscribing (per feat_req_someipsd_767),
//! and the server sends events back on that connection.
//!
//! These tests are marked `#[ignore]` until TCP pub/sub is implemented.
//! UDP pub/sub works correctly (see sd_pubsub.rs).
//!
//! # Test Categories
//!
//! 1. Basic TCP subscription and event delivery
//! 2. Multiple subscribers receiving events over TCP
//! 3. TCP connection handling (reconnection, cleanup)
//! 4. Large payload handling (TCP advantage over UDP)

use recentip::prelude::*;

use crate::client_behavior::helpers::{
    build_sd_offer_tcp_only, build_sd_subscribe_ack_with_session, parse_sd_message,
};
use recentip::Transport;
use recentip::wire::{Header, MessageType, SdEntryType};
use std::collections::HashSet;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::helpers::configure_tracing;

use crate::covers;

/// Type alias for turmoil-based runtime

const TCP_PUB_SUB_SERVICE_ID: u16 = 0x2345;
const TCP_PUB_SUB_SERVICE_VERSION: (u8, u32) = (1, 0);

// ============================================================================
// 1. BASIC TCP SUBSCRIPTION AND EVENT DELIVERY
// ============================================================================

/// Basic test: Server offers TCP, client subscribes and receives events.
///
/// [feat_req_someipsd_767] Client opens TCP connection before SubscribeEventgroup.
/// [feat_req_someipsd_786] SubscribeEventgroup can reference TCP endpoint option.
#[test_log::test]
fn tcp_basic_subscribe_and_receive_events() {
    covers!(feat_req_someipsd_767, feat_req_someipsd_786);

    let events_received = Arc::new(AtomicUsize::new(0));
    let events_clone = Arc::clone(&events_received);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        // Offer service via TCP only
        let offering = runtime
            .offer(TCP_PUB_SUB_SERVICE_ID, InstanceId::Id(0x0001))
            .version(TCP_PUB_SUB_SERVICE_VERSION.0, TCP_PUB_SUB_SERVICE_VERSION.1)
            .tcp()
            .start()
            .await
            .unwrap();

        eprintln!("[server] TCP service offered");

        // Wait for subscription
        tokio::time::sleep(Duration::from_millis(500)).await;

        // Send events via TCP
        let eventgroup = EventgroupId::new(0x0001).unwrap();
        let event_id = EventId::new(0x8001).unwrap();
        let event_handle = offering
            .event(event_id)
            .eventgroup(eventgroup)
            .create()
            .await
            .unwrap();

        for i in 0..5 {
            let payload = format!("tcp_event_{}", i);
            event_handle.notify(payload.as_bytes()).await.unwrap();
            eprintln!("[server] Sent: {}", payload);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        tokio::time::sleep(Duration::from_secs(2)).await;
        Ok(())
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::turmoil_builder("client")
            .preferred_transport(Transport::Tcp)
            .start_turmoil()
            .await
            .unwrap();

        let proxy = crate::helpers::discover(runtime.find(TCP_PUB_SUB_SERVICE_ID)).await;

        eprintln!("[client] Service discovered");

        let eventgroup = EventgroupId::new(0x0001).unwrap();
        let mut subscription =
            tokio::time::timeout(Duration::from_secs(5), proxy.subscribe(eventgroup))
                .await
                .expect("Subscribe timeout")
                .expect("Subscribe success");

        eprintln!("[client] Subscribed to eventgroup via TCP");

        // Receive events
        while let Some(event) = tokio::time::timeout(Duration::from_secs(3), subscription.next())
            .await
            .ok()
            .flatten()
        {
            let payload = String::from_utf8_lossy(&event.payload);
            eprintln!("[client] Received: {}", payload);
            events_clone.fetch_add(1, Ordering::SeqCst);
        }

        Ok(())
    });

    sim.run().unwrap();

    let count = events_received.load(Ordering::SeqCst);
    assert!(
        count >= 3,
        "Should have received at least 3 TCP events, got {}",
        count
    );
}

/// Test that multiple clients can subscribe to the same TCP eventgroup.
///
/// [feat_req_someipsd_432] Server tracks subscription state per client.
#[test_log::test]
fn tcp_multiple_subscribers_receive_events() {
    covers!(feat_req_someipsd_432);

    let client1_events = Arc::new(AtomicUsize::new(0));
    let client2_events = Arc::new(AtomicUsize::new(0));
    let c1_events = Arc::clone(&client1_events);
    let c2_events = Arc::clone(&client2_events);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        let offering = runtime
            .offer(TCP_PUB_SUB_SERVICE_ID, InstanceId::Id(0x0001))
            .version(TCP_PUB_SUB_SERVICE_VERSION.0, TCP_PUB_SUB_SERVICE_VERSION.1)
            .tcp()
            .start()
            .await
            .unwrap();

        eprintln!("[server] TCP service offered");

        // Wait for both subscriptions
        tokio::time::sleep(Duration::from_millis(800)).await;

        // Send events - both clients should receive
        let eventgroup = EventgroupId::new(0x0001).unwrap();
        let event_id = EventId::new(0x8001).unwrap();
        let event_handle = offering
            .event(event_id)
            .eventgroup(eventgroup)
            .create()
            .await
            .unwrap();

        for i in 0..3 {
            let payload = format!("broadcast_{}", i);
            event_handle.notify(payload.as_bytes()).await.unwrap();
            eprintln!("[server] Broadcast: {}", payload);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        tokio::time::sleep(Duration::from_secs(2)).await;
        Ok(())
    });

    sim.client("client1", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::turmoil_builder("client1")
            .preferred_transport(Transport::Tcp)
            .start_turmoil()
            .await
            .unwrap();

        let proxy = crate::helpers::discover(runtime.find(TCP_PUB_SUB_SERVICE_ID)).await;

        let eventgroup = EventgroupId::new(0x0001).unwrap();
        let mut sub = proxy.subscribe(eventgroup).await.unwrap();
        eprintln!("[client1] Subscribed");

        while let Some(event) = tokio::time::timeout(Duration::from_secs(3), sub.next())
            .await
            .ok()
            .flatten()
        {
            let payload = String::from_utf8_lossy(&event.payload);
            eprintln!("[client1] Received: {}", payload);
            c1_events.fetch_add(1, Ordering::SeqCst);
        }

        Ok(())
    });

    sim.client("client2", async move {
        tokio::time::sleep(Duration::from_millis(150)).await;

        let runtime = crate::helpers::turmoil_builder("client2")
            .preferred_transport(Transport::Tcp)
            .start_turmoil()
            .await
            .unwrap();

        let proxy = crate::helpers::discover(runtime.find(TCP_PUB_SUB_SERVICE_ID)).await;

        let eventgroup = EventgroupId::new(0x0001).unwrap();
        let mut sub = proxy.subscribe(eventgroup).await.unwrap();
        eprintln!("[client2] Subscribed");

        while let Some(event) = tokio::time::timeout(Duration::from_secs(3), sub.next())
            .await
            .ok()
            .flatten()
        {
            let payload = String::from_utf8_lossy(&event.payload);
            eprintln!("[client2] Received: {}", payload);
            c2_events.fetch_add(1, Ordering::SeqCst);
        }

        Ok(())
    });

    sim.run().unwrap();

    let c1 = client1_events.load(Ordering::SeqCst);
    let c2 = client2_events.load(Ordering::SeqCst);

    eprintln!("Results: client1={}, client2={}", c1, c2);
    assert!(
        c1 >= 2,
        "Client1 should have received at least 2 events, got {}",
        c1
    );
    assert!(
        c2 >= 2,
        "Client2 should have received at least 2 events, got {}",
        c2
    );
}

// ============================================================================
// 2. TCP LARGE PAYLOAD HANDLING
// ============================================================================

/// Test that TCP can handle large payloads that would exceed UDP MTU.
///
/// UDP is typically limited to ~1400 bytes without SOME/IP-TP.
/// TCP should handle much larger payloads seamlessly.
#[test_log::test]
fn tcp_large_payload_events() {
    let events_received = Arc::new(AtomicUsize::new(0));
    let payload_sizes_received = Arc::new(std::sync::Mutex::new(Vec::new()));
    let events_clone = Arc::clone(&events_received);
    let sizes_clone = Arc::clone(&payload_sizes_received);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        let offering = runtime
            .offer(TCP_PUB_SUB_SERVICE_ID, InstanceId::Id(0x0001))
            .version(TCP_PUB_SUB_SERVICE_VERSION.0, TCP_PUB_SUB_SERVICE_VERSION.1)
            .tcp()
            .start()
            .await
            .unwrap();

        eprintln!("[server] TCP service offered");
        tokio::time::sleep(Duration::from_millis(500)).await;

        let eventgroup = EventgroupId::new(0x0001).unwrap();
        let event_id = EventId::new(0x8001).unwrap();
        let event_handle = offering
            .event(event_id)
            .eventgroup(eventgroup)
            .create()
            .await
            .unwrap();

        // Send payloads of increasing sizes
        let sizes = [100, 1000, 5000, 10000, 30000];
        for size in sizes {
            let payload: Vec<u8> = (0..size).map(|i| (i % 256) as u8).collect();
            event_handle.notify(&payload).await.unwrap();
            eprintln!("[server] Sent {} byte payload", size);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        tokio::time::sleep(Duration::from_secs(2)).await;
        Ok(())
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::turmoil_builder("client")
            .preferred_transport(Transport::Tcp)
            .start_turmoil()
            .await
            .unwrap();

        let proxy = crate::helpers::discover(runtime.find(TCP_PUB_SUB_SERVICE_ID)).await;

        let eventgroup = EventgroupId::new(0x0001).unwrap();
        let mut sub = proxy.subscribe(eventgroup).await.unwrap();
        eprintln!("[client] Subscribed");

        while let Some(event) = tokio::time::timeout(Duration::from_secs(5), sub.next())
            .await
            .ok()
            .flatten()
        {
            let size = event.payload.len();
            eprintln!("[client] Received {} byte payload", size);
            sizes_clone.lock().unwrap().push(size);
            events_clone.fetch_add(1, Ordering::SeqCst);
        }

        Ok(())
    });

    sim.run().unwrap();

    let count = events_received.load(Ordering::SeqCst);
    let sizes = payload_sizes_received.lock().unwrap();

    eprintln!("Received {} events with sizes: {:?}", count, *sizes);

    assert!(
        count >= 3,
        "Should have received at least 3 large payload events, got {}",
        count
    );

    // Verify we received at least one large payload (> 1400 bytes, which exceeds UDP MTU)
    let has_large = sizes.iter().any(|&s| s > 1400);
    assert!(
        has_large,
        "Should have received at least one payload > 1400 bytes (UDP MTU limit)"
    );
}

// ============================================================================
// 3. TCP SUBSCRIPTION TO DIFFERENT EVENTGROUPS
// ============================================================================

/// Test that clients can subscribe to different eventgroups via TCP.
///
/// [feat_req_someipsd_432] Server tracks subscription state for each eventgroup.
#[test_log::test]
fn tcp_different_eventgroups() {
    let eg1_events = Arc::new(AtomicUsize::new(0));
    let eg2_events = Arc::new(AtomicUsize::new(0));
    let eg1_clone = Arc::clone(&eg1_events);
    let eg2_clone = Arc::clone(&eg2_events);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        let offering = runtime
            .offer(TCP_PUB_SUB_SERVICE_ID, InstanceId::Id(0x0001))
            .version(TCP_PUB_SUB_SERVICE_VERSION.0, TCP_PUB_SUB_SERVICE_VERSION.1)
            .tcp()
            .start()
            .await
            .unwrap();

        eprintln!("[server] TCP service offered");
        tokio::time::sleep(Duration::from_millis(600)).await;

        let eg1 = EventgroupId::new(0x0001).unwrap();
        let eg2 = EventgroupId::new(0x0002).unwrap();
        let event1 = EventId::new(0x8001).unwrap();
        let event2 = EventId::new(0x8002).unwrap();
        let event_handle1 = offering
            .event(event1)
            .eventgroup(eg1)
            .create()
            .await
            .unwrap();
        let event_handle2 = offering
            .event(event2)
            .eventgroup(eg2)
            .create()
            .await
            .unwrap();

        // Send events to eventgroup 1
        for i in 0..3 {
            event_handle1
                .notify(format!("eg1_{}", i).as_bytes())
                .await
                .unwrap();
            eprintln!("[server] Sent to EG1");
        }

        tokio::time::sleep(Duration::from_millis(200)).await;

        // Send events to eventgroup 2
        for i in 0..3 {
            event_handle2
                .notify(format!("eg2_{}", i).as_bytes())
                .await
                .unwrap();
            eprintln!("[server] Sent to EG2");
        }

        tokio::time::sleep(Duration::from_secs(2)).await;
        Ok(())
    });

    // Client 1 subscribes to eventgroup 1 only
    sim.client("client1", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::turmoil_builder("client1")
            .preferred_transport(Transport::Tcp)
            .start_turmoil()
            .await
            .unwrap();

        let proxy = crate::helpers::discover(runtime.find(TCP_PUB_SUB_SERVICE_ID)).await;

        let eg1 = EventgroupId::new(0x0001).unwrap();
        let mut sub = proxy.subscribe(eg1).await.unwrap();
        eprintln!("[client1] Subscribed to EG1");

        while let Some(event) = tokio::time::timeout(Duration::from_secs(3), sub.next())
            .await
            .ok()
            .flatten()
        {
            let payload = String::from_utf8_lossy(&event.payload);
            eprintln!("[client1] EG1 event: {}", payload);
            eg1_clone.fetch_add(1, Ordering::SeqCst);
        }

        Ok(())
    });

    // Client 2 subscribes to eventgroup 2 only
    sim.client("client2", async move {
        tokio::time::sleep(Duration::from_millis(150)).await;

        let runtime = crate::helpers::turmoil_builder("client2")
            .preferred_transport(Transport::Tcp)
            .start_turmoil()
            .await
            .unwrap();

        let proxy = crate::helpers::discover(runtime.find(TCP_PUB_SUB_SERVICE_ID)).await;

        let eg2 = EventgroupId::new(0x0002).unwrap();
        let mut sub = proxy.subscribe(eg2).await.unwrap();
        eprintln!("[client2] Subscribed to EG2");

        while let Some(event) = tokio::time::timeout(Duration::from_secs(3), sub.next())
            .await
            .ok()
            .flatten()
        {
            let payload = String::from_utf8_lossy(&event.payload);
            eprintln!("[client2] EG2 event: {}", payload);
            eg2_clone.fetch_add(1, Ordering::SeqCst);
        }

        Ok(())
    });

    sim.run().unwrap();

    let eg1_count = eg1_events.load(Ordering::SeqCst);
    let eg2_count = eg2_events.load(Ordering::SeqCst);

    eprintln!("Results: EG1={}, EG2={}", eg1_count, eg2_count);
    assert!(
        eg1_count >= 2,
        "Client1 should have received EG1 events, got {}",
        eg1_count
    );
    assert!(
        eg2_count >= 2,
        "Client2 should have received EG2 events, got {}",
        eg2_count
    );
}

// ============================================================================
// 4. TCP AND UDP MIXED IN SAME SERVICE
// ============================================================================

/// Test service offering both TCP and UDP, client selects based on preference.
///
/// [feat_req_someipsd_786] SubscribeEventgroup can reference UDP and/or TCP endpoint.
#[test_log::test]
fn dual_stack_service_client_prefers_tcp() {
    covers!(feat_req_someipsd_786);

    let events_received = Arc::new(AtomicUsize::new(0));
    let events_clone = Arc::clone(&events_received);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        // Offer service via both TCP and UDP
        let offering = runtime
            .offer(TCP_PUB_SUB_SERVICE_ID, InstanceId::Id(0x0001))
            .version(TCP_PUB_SUB_SERVICE_VERSION.0, TCP_PUB_SUB_SERVICE_VERSION.1)
            .tcp()
            .udp()
            .start()
            .await
            .unwrap();

        eprintln!("[server] Dual-stack service offered (TCP + UDP)");
        tokio::time::sleep(Duration::from_millis(500)).await;

        let eventgroup = EventgroupId::new(0x0001).unwrap();
        let event_id = EventId::new(0x8001).unwrap();
        let event_handle = offering
            .event(event_id)
            .eventgroup(eventgroup)
            .create()
            .await
            .unwrap();

        for i in 0..5 {
            let payload = format!("event_{}", i);
            event_handle.notify(payload.as_bytes()).await.unwrap();
            eprintln!("[server] Sent: {}", payload);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        tokio::time::sleep(Duration::from_secs(2)).await;
        Ok(())
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Client prefers TCP
        let runtime = crate::helpers::turmoil_builder("client")
            .preferred_transport(Transport::Tcp)
            .start_turmoil()
            .await
            .unwrap();

        let proxy = crate::helpers::discover(runtime.find(TCP_PUB_SUB_SERVICE_ID)).await;

        let eventgroup = EventgroupId::new(0x0001).unwrap();
        let mut sub = proxy.subscribe(eventgroup).await.unwrap();
        eprintln!("[client] Subscribed (should use TCP)");

        while let Some(event) = tokio::time::timeout(Duration::from_secs(3), sub.next())
            .await
            .ok()
            .flatten()
        {
            let payload = String::from_utf8_lossy(&event.payload);
            eprintln!("[client] Received via TCP: {}", payload);
            events_clone.fetch_add(1, Ordering::SeqCst);
        }

        Ok(())
    });

    sim.run().unwrap();

    let count = events_received.load(Ordering::SeqCst);
    assert!(
        count >= 3,
        "Should have received at least 3 events, got {}",
        count
    );
}

/// Test service offering both TCP and UDP, client prefers UDP.
#[test_log::test]
fn dual_stack_service_client_prefers_udp() {
    let events_received = Arc::new(AtomicUsize::new(0));
    let events_clone = Arc::clone(&events_received);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        // Offer service via both TCP and UDP
        let offering = runtime
            .offer(TCP_PUB_SUB_SERVICE_ID, InstanceId::Id(0x0001))
            .version(TCP_PUB_SUB_SERVICE_VERSION.0, TCP_PUB_SUB_SERVICE_VERSION.1)
            .tcp()
            .udp()
            .start()
            .await
            .unwrap();

        eprintln!("[server] Dual-stack service offered (TCP + UDP)");
        tokio::time::sleep(Duration::from_millis(500)).await;

        let eventgroup = EventgroupId::new(0x0001).unwrap();
        let event_id = EventId::new(0x8001).unwrap();
        let event_handle = offering
            .event(event_id)
            .eventgroup(eventgroup)
            .create()
            .await
            .unwrap();

        for i in 0..5 {
            let payload = format!("event_{}", i);
            event_handle.notify(payload.as_bytes()).await.unwrap();
            eprintln!("[server] Sent: {}", payload);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        tokio::time::sleep(Duration::from_secs(2)).await;
        Ok(())
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Client prefers UDP (default)
        let runtime = crate::helpers::turmoil_builder("client")
            .preferred_transport(Transport::Udp)
            .start_turmoil()
            .await
            .unwrap();

        let proxy = crate::helpers::discover(runtime.find(TCP_PUB_SUB_SERVICE_ID)).await;

        let eventgroup = EventgroupId::new(0x0001).unwrap();
        let mut sub = proxy.subscribe(eventgroup).await.unwrap();
        eprintln!("[client] Subscribed (should use UDP)");

        while let Some(event) = tokio::time::timeout(Duration::from_secs(3), sub.next())
            .await
            .ok()
            .flatten()
        {
            let payload = String::from_utf8_lossy(&event.payload);
            eprintln!("[client] Received via UDP: {}", payload);
            events_clone.fetch_add(1, Ordering::SeqCst);
        }

        Ok(())
    });

    sim.run().unwrap();

    let count = events_received.load(Ordering::SeqCst);
    assert!(
        count >= 3,
        "Should have received at least 3 events, got {}",
        count
    );
}

// ============================================================================
// 5. TCP-ONLY SERVER BEHAVIOR
// ============================================================================

/// Test that a client with UDP preference still works when server is TCP-only.
///
/// The client should adapt to the available transport.
#[test_log::test]
fn tcp_only_server_udp_preferring_client() {
    let events_received = Arc::new(AtomicUsize::new(0));
    let events_clone = Arc::clone(&events_received);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        // Offer service via TCP only
        let offering = runtime
            .offer(TCP_PUB_SUB_SERVICE_ID, InstanceId::Id(0x0001))
            .version(TCP_PUB_SUB_SERVICE_VERSION.0, TCP_PUB_SUB_SERVICE_VERSION.1)
            .tcp()
            .start()
            .await
            .unwrap();

        eprintln!("[server] TCP-only service offered");
        tokio::time::sleep(Duration::from_millis(500)).await;

        let eventgroup = EventgroupId::new(0x0001).unwrap();
        let event_id = EventId::new(0x8001).unwrap();
        let event_handle = offering
            .event(event_id)
            .eventgroup(eventgroup)
            .create()
            .await
            .unwrap();

        for i in 0..3 {
            event_handle
                .notify(format!("tcp_{}", i).as_bytes())
                .await
                .unwrap();
            eprintln!("[server] Sent via TCP");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        tokio::time::sleep(Duration::from_secs(2)).await;
        Ok(())
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Client prefers UDP, but server is TCP-only
        let runtime = crate::helpers::turmoil_builder("client")
            .preferred_transport(Transport::Udp) // Preference, not requirement
            .start_turmoil()
            .await
            .unwrap();

        let proxy = crate::helpers::discover(runtime.find(TCP_PUB_SUB_SERVICE_ID)).await;

        let eventgroup = EventgroupId::new(0x0001).unwrap();
        // Should succeed even though client prefers UDP - it adapts to TCP
        let mut sub = proxy.subscribe(eventgroup).await.unwrap();
        eprintln!("[client] Subscribed (adapted to TCP)");

        while let Some(event) = tokio::time::timeout(Duration::from_secs(3), sub.next())
            .await
            .ok()
            .flatten()
        {
            let payload = String::from_utf8_lossy(&event.payload);
            eprintln!("[client] Received: {}", payload);
            events_clone.fetch_add(1, Ordering::SeqCst);
        }

        Ok(())
    });

    sim.run().unwrap();

    let count = events_received.load(Ordering::SeqCst);
    assert!(
        count >= 2,
        "Should have received events despite transport preference mismatch, got {}",
        count
    );
}

// ============================================================================
// TCP CONNECTION HANDLING
// ============================================================================

/// Test that subscribing to one TCP service that's slow/unresponsive
/// doesn't block subscribing to another TCP service.
///
/// Scenario:
/// - Service A and B both offered via TCP only
/// - Service B's TCP listener never accepts connections (simulates hanging server)
/// - Client subscribes to B first (blocks on TCP connect), then A
/// - Events from A should still arrive despite B connection hanging
///
/// This verifies that:
/// - TCP connection attempts don't block the entire runtime
/// - Multiple concurrent TCP operations work correctly
/// - Events from healthy services arrive even when others are problematic
#[test]
fn tcp_slow_service_doesnt_block_other_services() {
    let events_from_a = Arc::new(AtomicUsize::new(0));
    let events_a_clone = Arc::clone(&events_from_a);

    configure_tracing();

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    // Service A - healthy, accepts connections and sends events
    sim.host("service_a", || async {
        let runtime = crate::helpers::start_turmoil_runtime("service_a").await;

        let offering = runtime
            .offer(0x1111u16, InstanceId::Id(0x0001))
            .version(1, 0)
            .tcp()
            .start()
            .await
            .unwrap();

        tracing::info!("[service_a] Service offered via TCP");

        // Wait for subscription
        tokio::time::sleep(Duration::from_millis(500)).await;

        // Send events
        let eventgroup = EventgroupId::new(0x0001).unwrap();
        let event_id = EventId::new(0x8001).unwrap();
        let event_handle = offering
            .event(event_id)
            .eventgroup(eventgroup)
            .create()
            .await
            .unwrap();

        for i in 0..10 {
            let payload = format!("event_from_a_{}", i);
            event_handle.notify(payload.as_bytes()).await.unwrap();
            tracing::info!("[service_a] Sent: {}", payload);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        tokio::time::sleep(Duration::from_secs(5)).await;
        Ok(())
    });

    // Service B - will be partitioned after discovery to simulate hanging TCP connection
    sim.host("service_b", || async {
        let runtime = crate::helpers::start_turmoil_runtime("service_b").await;

        let _offering = runtime
            .offer(0x2222u16, InstanceId::Id(0x0001))
            .version(1, 0)
            .tcp()
            .start()
            .await
            .unwrap();

        tracing::info!("[service_b] Service offered via TCP (will have packets held)");

        // Keep the offering alive
        tokio::time::sleep(Duration::from_secs(30)).await;
        Ok(())
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::turmoil_builder("client")
            .preferred_transport(Transport::Tcp)
            .start_turmoil()
            .await
            .unwrap();

        tracing::info!("[client] Runtime started");

        // Discovery phase - sequential is fine, this is fast
        tracing::info!("[client] Discovering services sequentially...");

        // Find B first
        let proxy_b = tokio::time::timeout(Duration::from_secs(5), runtime.find(0x2222u16))
            .await
            .expect("B should be discoverable via SD")
            .expect("Service B should be available");
        tracing::info!("[client] Service B discovered");

        // Find A second
        let proxy_a = tokio::time::timeout(Duration::from_secs(5), runtime.find(0x1111u16))
            .await
            .expect("A should be discoverable via SD")
            .expect("Service A should be available");
        tracing::info!("[client] Service A discovered");

        // Hold all traffic between service_b and client to simulate hanging connection
        // This prevents TCP handshake from completing
        turmoil::hold("service_b", "client");
        tracing::info!("[client] Traffic held - service_b connections will hang");

        // Now the interesting part: parallel subscriptions
        // B is requested first, but will hang on TCP connection
        // A is requested shortly after and should succeed
        tracing::info!("[client] Starting parallel subscriptions (B first, then A)...");

        let eventgroup = EventgroupId::new(0x0001).unwrap();

        // Start subscribe to B (will hang trying to open TCP connection)
        let subscribe_b_fut = async {
            tracing::info!("[client] Attempting to subscribe to B...");
            match tokio::time::timeout(
                Duration::from_secs(8),
                proxy_b.subscribe(eventgroup)
            ).await {
                Ok(Ok(_sub)) => tracing::warn!("[client] Subscribe to B succeeded (unexpected - traffic should be held!)"),
                Ok(Err(e)) => tracing::info!("[client] Subscribe to B failed with error: {:?}", e),
                Err(_) => tracing::info!("[client] Subscribe to B timed out (expected - traffic held causes connection to hang)"),
            }
        };

        // Start subscribe to A after a small delay
        let subscribe_a_fut = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            tracing::info!("[client] Attempting to subscribe to A...");

            let mut subscription_a = tokio::time::timeout(
                Duration::from_secs(5),
                proxy_a.subscribe(eventgroup)
            )
            .await
            .expect("Subscribe to A should not timeout")
            .expect("Subscribe to A should succeed");

            tracing::info!("[client] Subscribed to A successfully! Receiving events...");

            // Receive events from A while B subscription might still be pending
            while let Some(event) = tokio::time::timeout(Duration::from_secs(3), subscription_a.next())
                .await
                .ok()
                .flatten()
            {
                let payload = String::from_utf8_lossy(&event.payload);
                tracing::info!("[client] Received from A: {}", payload);
                events_a_clone.fetch_add(1, Ordering::SeqCst);
            }
        };

        // Run both subscriptions concurrently
        // B will hang, but A should complete successfully
        tokio::join!(subscribe_b_fut, subscribe_a_fut);

        Ok(())
    });

    sim.run().unwrap();

    let count = events_from_a.load(Ordering::SeqCst);
    assert!(
        count >= 3,
        "Should have received events from service A despite B being unresponsive, got {}",
        count
    );
}

// ============================================================================
// 6. CONCURRENT SUBSCRIPTION ISOLATION (REGRESSION TEST FOR STALE conn_key BUG)
// ============================================================================

/// Two concurrent TCP subscriptions for *different* eventgroups of the *same*
/// service instance must receive events in isolation — no cross-delivery.
///
/// # Bug
///
/// When a single client subscribes to EG1 and EG2 **concurrently** (via
/// `tokio::join!`), both spawned `handle_subscribe_tcp` tasks capture the same
/// stale `used_conn_keys` snapshot (`{}`).  Both therefore choose `conn_key = 0`
/// and share a single TCP connection.
///
/// `handle_incoming_notification` routes by `tcp_conn_key`, not by eventgroup
/// ID.  With both subscriptions sharing `conn_key = 0` every TCP notification
/// (regardless of its event ID) is delivered to **both** subscribers.
///
/// # Expected behaviour
///
/// Each concurrent subscription must get a unique `conn_key` and therefore an
/// independent TCP connection.  An event sent to EG1 only must arrive on the
/// EG1 subscriber channel and **not** on the EG2 subscriber channel.
///
/// This test fails with the bug (EG2 receives EG1 events) and passes once the
/// fix (allocate `conn_key` inside the event loop before spawning the task) is
/// applied.
#[test_log::test]
fn tcp_concurrent_subscriptions_isolated_event_delivery() {
    let eg1_received = Arc::new(AtomicUsize::new(0));
    let eg2_received = Arc::new(AtomicUsize::new(0));
    let eg1_clone = Arc::clone(&eg1_received);
    let eg2_clone = Arc::clone(&eg2_received);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        let offering = runtime
            .offer(TCP_PUB_SUB_SERVICE_ID, InstanceId::Id(0x0001))
            .version(TCP_PUB_SUB_SERVICE_VERSION.0, TCP_PUB_SUB_SERVICE_VERSION.1)
            .tcp()
            .start()
            .await
            .unwrap();

        tracing::info!("[server] TCP service offered, waiting for subscriptions");

        // Give the client time to subscribe to both eventgroups before sending events.
        tokio::time::sleep(Duration::from_millis(800)).await;

        // Only create and send events for EG1.  EG2 has no event handle — the
        // server never publishes anything to it.
        let eg1 = EventgroupId::new(0x0001).unwrap();
        let event_id_1 = EventId::new(0x8001).unwrap();
        let event_handle1 = offering
            .event(event_id_1)
            .eventgroup(eg1)
            .create()
            .await
            .unwrap();

        for i in 0..5u8 {
            event_handle1.notify(&[i]).await.unwrap();
            tracing::info!("[server] Sent EG1 event #{}", i);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // Keep the service alive so the client can drain its buffers.
        tokio::time::sleep(Duration::from_secs(2)).await;
        Ok(())
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::turmoil_builder("client")
            .preferred_transport(Transport::Tcp)
            .start_turmoil()
            .await
            .unwrap();

        let proxy = crate::helpers::discover(runtime.find(TCP_PUB_SUB_SERVICE_ID)).await;

        let eg1 = EventgroupId::new(0x0001).unwrap();
        let eg2 = EventgroupId::new(0x0002).unwrap();

        // Subscribe to both eventgroups *concurrently*.
        //
        // With the bug both subscribe commands are queued in the event loop's
        // mpsc channel before either is processed.  Both tasks therefore see
        // an identical stale `used_conn_keys = {}` snapshot and each chooses
        // `conn_key = 0`.
        let (sub1_result, sub2_result) = tokio::join!(proxy.subscribe(eg1), proxy.subscribe(eg2),);

        let mut sub1 = sub1_result.expect("Subscribe to EG1 should succeed");
        let mut sub2 = sub2_result.expect("Subscribe to EG2 should succeed");

        tracing::info!("[client] Subscribed to both EG1 and EG2 concurrently");

        // Collect events from both subscription channels concurrently.
        let collect_eg1 = {
            let counter = Arc::clone(&eg1_clone);
            async move {
                while let Some(event) = tokio::time::timeout(Duration::from_secs(3), sub1.next())
                    .await
                    .ok()
                    .flatten()
                {
                    tracing::info!(
                        "[client] EG1 received event_id={:04x}",
                        event.event_id.value()
                    );
                    counter.fetch_add(1, Ordering::SeqCst);
                }
            }
        };

        let collect_eg2 = {
            let counter = Arc::clone(&eg2_clone);
            async move {
                while let Some(event) = tokio::time::timeout(Duration::from_secs(3), sub2.next())
                    .await
                    .ok()
                    .flatten()
                {
                    // Any event here is a cross-delivery from the shared conn_key bug.
                    tracing::warn!(
                        "[client] EG2 unexpectedly received event_id={:04x} — cross-delivery bug!",
                        event.event_id.value()
                    );
                    counter.fetch_add(1, Ordering::SeqCst);
                }
            }
        };

        tokio::join!(collect_eg1, collect_eg2);
        Ok(())
    });

    sim.run().unwrap();

    let eg1_count = eg1_received.load(Ordering::SeqCst);
    let eg2_count = eg2_received.load(Ordering::SeqCst);

    tracing::info!("Results: EG1={}, EG2={}", eg1_count, eg2_count);

    assert!(
        eg1_count >= 3,
        "EG1 subscriber should receive EG1 events, got {}",
        eg1_count
    );
    assert_eq!(
        eg2_count, 0,
        "EG2 subscriber must receive NO events (server only sent to EG1); \
         got {} — this is the concurrent conn_key stale-snapshot cross-delivery bug",
        eg2_count
    );
}

// ============================================================================
// 7. RPC CONNECTION REUSED FOR SUBSCRIPTION
// ============================================================================

/// A TCP subscription that reuses an already-established RPC connection
/// (feat_req_someip_644: one TCP connection per client–server pair) must still
/// receive the events the server pushes over that connection.
///
/// The RPC call opens the connection first; the subsequent `subscribe()`
/// advertises that connection's local address in its SubscribeEventgroup, so
/// the server sends every notification over the RPC connection.  The client
/// must route those notifications to the subscriber.
#[test_log::test]
fn tcp_subscription_reusing_rpc_connection_receives_events() {
    covers!(feat_req_someip_644, feat_req_someipsd_767);

    let received = Arc::new(AtomicUsize::new(0));
    let received_clone = Arc::clone(&received);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        let offering = runtime
            .offer(TCP_PUB_SUB_SERVICE_ID, InstanceId::Id(0x0001))
            .version(TCP_PUB_SUB_SERVICE_VERSION.0, TCP_PUB_SUB_SERVICE_VERSION.1)
            .tcp()
            .start()
            .await
            .unwrap();

        let event_handle = offering
            .event(EventId::new(0x8001).unwrap())
            .eventgroup(EventgroupId::new(0x0001).unwrap())
            .create()
            .await
            .unwrap();

        // Give the client time to call the method and subscribe.
        tokio::time::sleep(Duration::from_millis(1500)).await;

        for i in 0..5u8 {
            event_handle.notify(&[i]).await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        tokio::time::sleep(Duration::from_secs(3)).await;
        Ok(())
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::turmoil_builder("client")
            .preferred_transport(Transport::Tcp)
            .start_turmoil()
            .await
            .unwrap();

        let proxy = crate::helpers::discover(runtime.find(TCP_PUB_SUB_SERVICE_ID)).await;

        // 1. RPC first — opens the TCP connection (RPC slot).
        proxy
            .fire_and_forget(MethodId::new(0x0001).unwrap(), b"ping")
            .await
            .unwrap();

        // 2. Subscribe — reuses the RPC connection.
        let mut sub = proxy
            .subscribe(EventgroupId::new(0x0001).unwrap())
            .await
            .expect("Subscribe should succeed");

        while let Some(event) = tokio::time::timeout(Duration::from_secs(3), sub.next())
            .await
            .ok()
            .flatten()
        {
            tracing::info!("[client] received event_id={:04x}", event.event_id.value());
            received_clone.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    });

    sim.run().unwrap();

    let count = received.load(Ordering::SeqCst);
    assert!(
        count >= 3,
        "Subscriber sharing the RPC TCP connection should receive events, got {count}"
    );
}

const TCP_SHARED_PORT_SERVICE_A: u16 = 0x2346;
const TCP_SHARED_PORT_SERVICE_B: u16 = 0x2347;

/// StopOffer of one service must not break another service that shares the
/// same server TCP port (and therefore the same pooled client connection).
///
/// The server offers A and B on one fixed TCP port; the client subscribes to
/// both over TCP, so both subscriptions ride one client TCP connection
/// (`feat_req_someip_644`). When A is stopped, B is still offered and still
/// subscribed, so B's events must keep arriving on that connection.
#[test_log::test]
fn tcp_stop_offer_of_one_service_keeps_shared_connection_for_other() {
    use recentip::handle::ServiceEvent;

    const SERVER_TCP_PORT: u16 = 30520;

    covers!(feat_req_someip_644, feat_req_someipsd_767);

    let b_events_received = Arc::new(AtomicUsize::new(0));
    let b_events_clone = Arc::clone(&b_events_received);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        let mut offering_a = runtime
            .offer(TCP_SHARED_PORT_SERVICE_A, InstanceId::Id(0x0001))
            .version(TCP_PUB_SUB_SERVICE_VERSION.0, TCP_PUB_SUB_SERVICE_VERSION.1)
            .tcp_port(SERVER_TCP_PORT)
            .start()
            .await
            .unwrap();
        let mut offering_b = runtime
            .offer(TCP_SHARED_PORT_SERVICE_B, InstanceId::Id(0x0001))
            .version(TCP_PUB_SUB_SERVICE_VERSION.0, TCP_PUB_SUB_SERVICE_VERSION.1)
            .tcp_port(SERVER_TCP_PORT)
            .start()
            .await
            .unwrap();

        let mut a_subscribed = false;
        let mut b_subscribed = false;
        while !(a_subscribed && b_subscribed) {
            tokio::select! {
                Some(event) = offering_a.next(), if !a_subscribed => {
                    a_subscribed = matches!(event, ServiceEvent::Subscribe { .. });
                }
                Some(event) = offering_b.next(), if !b_subscribed => {
                    b_subscribed = matches!(event, ServiceEvent::Subscribe { .. });
                }
            }
        }
        tracing::info!("[server] Both services subscribed");

        let event_handle_b = offering_b
            .event(EventId::new(0x8001).unwrap())
            .eventgroup(EventgroupId::new(0x0001).unwrap())
            .create()
            .await
            .unwrap();

        // Stop offering A only; B stays offered on the shared TCP port.
        drop(offering_a);
        tracing::info!("[server] Stopped offering A");
        tokio::time::sleep(Duration::from_secs(1)).await;

        for i in 0..5u8 {
            event_handle_b.notify(&[i]).await.unwrap();
            tracing::info!("[server] Sent B event #{}", i);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        tokio::time::sleep(Duration::from_secs(2)).await;
        Ok(())
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::turmoil_builder("client")
            .preferred_transport(Transport::Tcp)
            .start_turmoil()
            .await
            .unwrap();

        let proxy_a = tokio::time::timeout(
            Duration::from_secs(5),
            runtime.find(TCP_SHARED_PORT_SERVICE_A),
        )
        .await
        .expect("Discovery A timeout")
        .expect("Service A available");
        let proxy_b = tokio::time::timeout(
            Duration::from_secs(5),
            runtime.find(TCP_SHARED_PORT_SERVICE_B),
        )
        .await
        .expect("Discovery B timeout")
        .expect("Service B available");

        let eventgroup = EventgroupId::new(0x0001).unwrap();
        let mut sub_a = tokio::time::timeout(Duration::from_secs(5), proxy_a.subscribe(eventgroup))
            .await
            .expect("Subscribe A timeout")
            .expect("Subscribe A success");
        let mut sub_b = tokio::time::timeout(Duration::from_secs(5), proxy_b.subscribe(eventgroup))
            .await
            .expect("Subscribe B timeout")
            .expect("Subscribe B success");

        // A's subscription ends once the client has processed A's StopOffer.
        let a_end = tokio::time::timeout(Duration::from_secs(5), sub_a.next())
            .await
            .expect("Subscription A must end after StopOffer of A");
        assert!(a_end.is_none(), "A must not deliver events");
        tracing::info!("[client] Subscription A ended (StopOffer processed)");

        while let Some(event) = tokio::time::timeout(Duration::from_secs(3), sub_b.next())
            .await
            .ok()
            .flatten()
        {
            tracing::info!("[client] B received {:?}", event.payload);
            b_events_clone.fetch_add(1, Ordering::SeqCst);
        }

        Ok(())
    });

    sim.run().unwrap();

    let count = b_events_received.load(Ordering::SeqCst);
    assert!(
        count >= 3,
        "Service B must keep receiving TCP events after StopOffer of service A \
         (shared server TCP port); got {count}"
    );
}

/// Two concurrent TCP subscriptions to the *same* eventgroup must both
/// receive events.
///
/// # Bug
///
/// Every TCP Subscribe gets its own pre-allocated `conn_key` and therefore its
/// own TCP connection (local endpoint). The second subscription, however, was
/// only recorded as a non-first waiter in `pending_subscriptions`, so its
/// SubscribeEventgroup was never sent. The server never learned about the
/// second connection, sent events only on the first one, and the client routes
/// TCP notifications by `conn_key` — so the second subscriber starved. With an
/// infinite subscribe TTL there is no offer-triggered renewal to repair this.
///
/// [feat_req_someipsd_767] Client opens TCP connection before SubscribeEventgroup.
#[test_log::test]
fn tcp_concurrent_subscriptions_same_eventgroup_both_receive_events() {
    covers!(feat_req_someipsd_767);

    let sub1_received = Arc::new(AtomicUsize::new(0));
    let sub2_received = Arc::new(AtomicUsize::new(0));
    let sub1_clone = Arc::clone(&sub1_received);
    let sub2_clone = Arc::clone(&sub2_received);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        let offering = runtime
            .offer(TCP_PUB_SUB_SERVICE_ID, InstanceId::Id(0x0001))
            .version(TCP_PUB_SUB_SERVICE_VERSION.0, TCP_PUB_SUB_SERVICE_VERSION.1)
            .tcp()
            .start()
            .await
            .unwrap();

        // Give the client time to subscribe twice before sending events.
        tokio::time::sleep(Duration::from_millis(800)).await;

        let eg1 = EventgroupId::new(0x0001).unwrap();
        let event_handle = offering
            .event(EventId::new(0x8001).unwrap())
            .eventgroup(eg1)
            .create()
            .await
            .unwrap();

        for i in 0..5u8 {
            event_handle.notify(&[i]).await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        tokio::time::sleep(Duration::from_secs(2)).await;
        Ok(())
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Infinite subscribe TTL disables offer-triggered renewal, so a
        // missing initial Subscribe is never repaired.
        let runtime = crate::helpers::turmoil_builder("client")
            .preferred_transport(Transport::Tcp)
            .subscribe_ttl(0xFF_FFFF)
            .start_turmoil()
            .await
            .unwrap();

        let proxy = crate::helpers::discover(runtime.find(TCP_PUB_SUB_SERVICE_ID)).await;

        let eg1 = EventgroupId::new(0x0001).unwrap();

        let (sub1_result, sub2_result) = tokio::join!(proxy.subscribe(eg1), proxy.subscribe(eg1));
        let mut sub1 = sub1_result.expect("First subscribe should succeed");
        let mut sub2 = sub2_result.expect("Second subscribe should succeed");

        let collect_sub1 = async move {
            while tokio::time::timeout(Duration::from_secs(3), sub1.next())
                .await
                .ok()
                .flatten()
                .is_some()
            {
                sub1_clone.fetch_add(1, Ordering::SeqCst);
            }
        };
        let collect_sub2 = async move {
            while tokio::time::timeout(Duration::from_secs(3), sub2.next())
                .await
                .ok()
                .flatten()
                .is_some()
            {
                sub2_clone.fetch_add(1, Ordering::SeqCst);
            }
        };

        tokio::join!(collect_sub1, collect_sub2);
        Ok(())
    });

    sim.run().unwrap();

    let sub1_count = sub1_received.load(Ordering::SeqCst);
    let sub2_count = sub2_received.load(Ordering::SeqCst);

    assert!(
        sub1_count >= 3,
        "First subscriber should receive events, got {sub1_count}"
    );
    assert!(
        sub2_count >= 3,
        "Second subscriber to the same eventgroup should receive events, got {sub2_count}"
    );
}

/// The TCP endpoint option of the initial Subscribe, of every offer-triggered
/// renewal, and of the StopSubscribe must be the TCP connection's local
/// address, even when `sd_unicast` is not the source address the OS picks for
/// the connection (multi-homed hosts).
///
/// The server keys TCP subscribers by that exact address. A renewal naming
/// `sd_unicast:port` registers a second subscriber without a TCP connection,
/// the real subscriber is never renewed and expires after `subscribe_ttl`,
/// and events stop while the client's Subscription stays open.
///
/// [feat_req_someipsd_431] Offer-triggered renewal keeps the subscription alive.
/// [feat_req_someipsd_1177] StopSubscribe references the same options as the Subscribe.
#[test_log::test]
fn tcp_renewal_and_stop_subscribe_use_connection_endpoint_when_sd_unicast_differs() {
    covers!(feat_req_someipsd_431, feat_req_someipsd_1177);

    // Not the client host's turmoil address: the TCP connection's source differs.
    const CLIENT_SD_UNICAST: &str = "10.9.9.9";
    const SUBSCRIBE_TTL_SECS: u32 = 3;
    const RECEIVE_WINDOW: Duration = Duration::from_secs(10);

    let subscribe_addrs = Arc::new(std::sync::Mutex::new(Vec::new()));
    let unsubscribe_addrs = Arc::new(std::sync::Mutex::new(Vec::new()));
    let last_event_after = Arc::new(std::sync::Mutex::new(None::<Duration>));
    let server_subscribe_addrs = Arc::clone(&subscribe_addrs);
    let server_unsubscribe_addrs = Arc::clone(&unsubscribe_addrs);
    let client_last_event_after = Arc::clone(&last_event_after);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", move || {
        let subscribe_addrs = Arc::clone(&server_subscribe_addrs);
        let unsubscribe_addrs = Arc::clone(&server_unsubscribe_addrs);
        async move {
            let runtime = crate::helpers::start_turmoil_runtime("server").await;
            let mut offering = runtime
                .offer(TCP_PUB_SUB_SERVICE_ID, InstanceId::Id(0x0001))
                .version(TCP_PUB_SUB_SERVICE_VERSION.0, TCP_PUB_SUB_SERVICE_VERSION.1)
                .tcp()
                .start()
                .await
                .unwrap();
            let event_handle = offering
                .event(EventId::new(0x8001).unwrap())
                .eventgroup(EventgroupId::new(0x0001).unwrap())
                .create()
                .await
                .unwrap();

            let mut notify_tick = tokio::time::interval(Duration::from_millis(200));
            let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
            while tokio::time::Instant::now() < deadline {
                tokio::select! {
                    _ = notify_tick.tick() => {
                        event_handle.notify(b"tick").await.unwrap();
                    }
                    event = offering.next() => match event {
                        Some(recentip::handle::ServiceEvent::Subscribe { client, .. }) => {
                            subscribe_addrs.lock().unwrap().push(client.address);
                        }
                        Some(recentip::handle::ServiceEvent::Unsubscribe { client, .. }) => {
                            unsubscribe_addrs.lock().unwrap().push(client.address);
                            break;
                        }
                        Some(_) => {}
                        None => break,
                    },
                }
            }
            Ok(())
        }
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = recentip::configure()
            .sd_multicast_group(crate::helpers::DEFAULT_SD_MULTICAST)
            .sd_unicast(CLIENT_SD_UNICAST.parse().unwrap())
            .preferred_transport(Transport::Tcp)
            .subscribe_ttl(SUBSCRIBE_TTL_SECS)
            .start_turmoil()
            .await
            .unwrap();

        let proxy =
            tokio::time::timeout(Duration::from_secs(5), runtime.find(TCP_PUB_SUB_SERVICE_ID))
                .await
                .expect("Discovery timeout")
                .expect("Service available");
        let mut subscription = tokio::time::timeout(
            Duration::from_secs(5),
            proxy.subscribe(EventgroupId::new(0x0001).unwrap()),
        )
        .await
        .expect("Subscribe timeout")
        .expect("Subscribe success");

        let subscribed_at = tokio::time::Instant::now();
        let window_end = subscribed_at + RECEIVE_WINDOW;
        while let Ok(Some(_event)) = tokio::time::timeout_at(window_end, subscription.next()).await
        {
            *client_last_event_after.lock().unwrap() = Some(subscribed_at.elapsed());
        }

        // Dropping the subscription sends the StopSubscribe.
        drop(subscription);
        tokio::time::sleep(Duration::from_secs(2)).await;
        Ok(())
    });

    sim.run().unwrap();

    let subscribe_addrs = subscribe_addrs.lock().unwrap().clone();
    let unsubscribe_addrs = unsubscribe_addrs.lock().unwrap().clone();
    let last_event_after = *last_event_after.lock().unwrap();

    let first = *subscribe_addrs
        .first()
        .expect("server should see the client's Subscribe");
    assert_ne!(
        first.ip().to_string(),
        CLIENT_SD_UNICAST,
        "precondition: the TCP connection's source must differ from sd_unicast"
    );
    assert_eq!(
        subscribe_addrs,
        vec![first],
        "renewals must refresh the connection's subscriber, not register another one"
    );
    assert_eq!(
        unsubscribe_addrs,
        vec![first],
        "StopSubscribe must reference the endpoint of the Subscribe"
    );
    let last_event_after = last_event_after.expect("client should receive events");
    assert!(
        last_event_after >= RECEIVE_WINDOW - Duration::from_secs(1),
        "events must keep arriving past subscribe_ttl ({SUBSCRIBE_TTL_SECS}s); \
         last event {last_event_after:?} after subscribing"
    );
}

/// Dropping one of two TCP subscriptions to the same eventgroup must send a
/// StopSubscribeEventgroup for that subscription's own connection endpoint.
///
/// # Bug
///
/// Each TCP subscription on a dedicated connection subscribes its own local
/// endpoint (see `tcp_concurrent_subscriptions_same_eventgroup_both_receive_events`).
/// `handle_unsubscribe` only sent a StopSubscribeEventgroup once no other
/// subscription to the eventgroup remained, regardless of endpoint. Dropping
/// one of them left its endpoint subscribed on the server (forever with an
/// infinite subscribe TTL), and dropping both only unsubscribed the endpoint
/// that was dropped last.
///
/// [feat_req_someipsd_1177] StopSubscribeEventgroup references the same options
/// as the SubscribeEventgroup it stops.
#[test_log::test]
fn tcp_dropping_one_of_two_same_eventgroup_subscriptions_unsubscribes_its_endpoint() {
    covers!(feat_req_someipsd_1177);

    let subscribed: Arc<Mutex<Vec<SocketAddrV4>>> = Arc::default();
    let unsubscribed: Arc<Mutex<Vec<SocketAddrV4>>> = Arc::default();
    let unsubscribed_while_one_remains = Arc::new(AtomicUsize::new(0));
    let remaining_received = Arc::new(AtomicUsize::new(0));

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    let server_subscribed = Arc::clone(&subscribed);
    let server_unsubscribed = Arc::clone(&unsubscribed);
    sim.host("server", move || {
        let subscribed = Arc::clone(&server_subscribed);
        let unsubscribed = Arc::clone(&server_unsubscribed);
        async move {
            let runtime = crate::helpers::start_turmoil_runtime("server").await;

            let mut offering = runtime
                .offer(TCP_PUB_SUB_SERVICE_ID, InstanceId::Id(0x0001))
                .version(TCP_PUB_SUB_SERVICE_VERSION.0, TCP_PUB_SUB_SERVICE_VERSION.1)
                .tcp()
                .start()
                .await
                .unwrap();

            let eg1 = EventgroupId::new(0x0001).unwrap();
            let event_handle = offering
                .event(EventId::new(0x8001).unwrap())
                .eventgroup(eg1)
                .create()
                .await
                .unwrap();

            let mut ticker = tokio::time::interval(Duration::from_millis(100));
            let mut counter = 0u8;
            loop {
                tokio::select! {
                    event = offering.next() => match event {
                        Some(recentip::ServiceEvent::Subscribe { eventgroup, client })
                            if eventgroup == eg1 =>
                        {
                            subscribed.lock().unwrap().push(client.address);
                        }
                        Some(recentip::ServiceEvent::Unsubscribe { eventgroup, client })
                            if eventgroup == eg1 =>
                        {
                            unsubscribed.lock().unwrap().push(client.address);
                        }
                        Some(_) => {}
                        None => break,
                    },
                    _ = ticker.tick() => {
                        event_handle.notify(&[counter]).await.unwrap();
                        counter = counter.wrapping_add(1);
                    }
                }
            }
            Ok(())
        }
    });

    let client_unsubscribed = Arc::clone(&unsubscribed);
    let client_unsubscribed_while_one_remains = Arc::clone(&unsubscribed_while_one_remains);
    let client_remaining_received = Arc::clone(&remaining_received);
    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Infinite subscribe TTL disables offer-triggered renewal: the server
        // only learns about a subscription ending through StopSubscribe.
        let runtime = crate::helpers::turmoil_builder("client")
            .preferred_transport(Transport::Tcp)
            .subscribe_ttl(0xFF_FFFF)
            .start_turmoil()
            .await
            .unwrap();

        let proxy = crate::helpers::discover(runtime.find(TCP_PUB_SUB_SERVICE_ID)).await;

        let eg1 = EventgroupId::new(0x0001).unwrap();
        let (dropped, remaining) = tokio::join!(proxy.subscribe(eg1), proxy.subscribe(eg1));
        let dropped = dropped.expect("First subscribe should succeed");
        let mut remaining = remaining.expect("Second subscribe should succeed");

        drop(dropped);
        tokio::time::sleep(Duration::from_millis(500)).await;
        client_unsubscribed_while_one_remains
            .store(client_unsubscribed.lock().unwrap().len(), Ordering::SeqCst);

        // The remaining subscription's endpoint must stay subscribed.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while let Ok(Some(_)) = tokio::time::timeout_at(deadline, remaining.next()).await {
            client_remaining_received.fetch_add(1, Ordering::SeqCst);
        }

        drop(remaining);
        tokio::time::sleep(Duration::from_millis(500)).await;
        Ok(())
    });

    sim.run().unwrap();

    let subscribed = subscribed.lock().unwrap().clone();
    let unsubscribed = unsubscribed.lock().unwrap().clone();
    let subscribed_set: HashSet<_> = subscribed.iter().copied().collect();
    let unsubscribed_set: HashSet<_> = unsubscribed.iter().copied().collect();

    assert_eq!(
        subscribed_set.len(),
        2,
        "both subscriptions must subscribe their own connection endpoint, got {subscribed:?}"
    );
    assert_eq!(
        unsubscribed_while_one_remains.load(Ordering::SeqCst),
        1,
        "dropping one subscription must stop its endpoint while the other remains \
         (subscribed {subscribed:?}, unsubscribed {unsubscribed:?})"
    );
    let remaining_count = remaining_received.load(Ordering::SeqCst);
    assert!(
        remaining_count >= 3,
        "the remaining subscription must keep receiving events, got {remaining_count}"
    );
    assert_eq!(
        unsubscribed_set, subscribed_set,
        "every subscribed endpoint must be stopped once both subscriptions are dropped \
         (unsubscribed {unsubscribed:?})"
    );
}

/// A TCP subscription that takes over the connection slot of a dropped
/// subscription must not receive the dropped subscription's eventgroup.
///
/// # Bug
///
/// Dropping one of two subscriptions to eventgroup 1 sent no StopSubscribe for
/// its connection endpoint, and the connection stays open. The next TCP
/// subscription of the service (to eventgroup 2) gets the freed `conn_key`,
/// reuses that connection, and, since TCP notifications are routed by
/// `conn_key` only, also received eventgroup 1's events. Sending the
/// StopSubscribe is not enough on its own: it is queued for SD clustering, so
/// a subscription made right after the drop reused the connection before the
/// server processed the StopSubscribe.
///
/// [feat_req_someipsd_1177] StopSubscribeEventgroup references the same options
/// as the SubscribeEventgroup it stops.
#[test_log::test]
fn tcp_subscription_reusing_dropped_connection_slot_gets_no_stale_eventgroup_events() {
    covers!(feat_req_someipsd_1177);

    let eg2_received = Arc::new(AtomicUsize::new(0));
    let eg1_leaked = Arc::new(AtomicUsize::new(0));
    let eg2_clone = Arc::clone(&eg2_received);
    let eg1_clone = Arc::clone(&eg1_leaked);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        let offering = runtime
            .offer(TCP_PUB_SUB_SERVICE_ID, InstanceId::Id(0x0001))
            .version(TCP_PUB_SUB_SERVICE_VERSION.0, TCP_PUB_SUB_SERVICE_VERSION.1)
            .tcp()
            .start()
            .await
            .unwrap();

        let eg1_event = offering
            .event(EventId::new(0x8001).unwrap())
            .eventgroup(EventgroupId::new(0x0001).unwrap())
            .create()
            .await
            .unwrap();
        let eg2_event = offering
            .event(EventId::new(0x8002).unwrap())
            .eventgroup(EventgroupId::new(0x0002).unwrap())
            .create()
            .await
            .unwrap();

        loop {
            eg1_event.notify(b"eg1").await.unwrap();
            eg2_event.notify(b"eg2").await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::turmoil_builder("client")
            .preferred_transport(Transport::Tcp)
            .subscribe_ttl(0xFF_FFFF)
            .start_turmoil()
            .await
            .unwrap();

        let proxy = crate::helpers::discover(runtime.find(TCP_PUB_SUB_SERVICE_ID)).await;

        let eg1 = EventgroupId::new(0x0001).unwrap();
        let (dropped, kept) = tokio::join!(proxy.subscribe(eg1), proxy.subscribe(eg1));
        let dropped = dropped.expect("First eventgroup 1 subscribe should succeed");
        let _kept = kept.expect("Second eventgroup 1 subscribe should succeed");

        // Subscribe right away: the dropped subscription's StopSubscribe is
        // still queued for SD clustering at this point.
        drop(dropped);

        let mut eg2_sub = tokio::time::timeout(
            Duration::from_secs(5),
            proxy.subscribe(EventgroupId::new(0x0002).unwrap()),
        )
        .await
        .expect("Subscribe timeout")
        .expect("Eventgroup 2 subscribe should succeed");

        let deadline = tokio::time::Instant::now() + Duration::from_millis(1500);
        while let Ok(Some(event)) = tokio::time::timeout_at(deadline, eg2_sub.next()).await {
            if event.event_id.value() == 0x8002 {
                eg2_clone.fetch_add(1, Ordering::SeqCst);
            } else {
                eg1_clone.fetch_add(1, Ordering::SeqCst);
            }
        }
        Ok(())
    });

    sim.run().unwrap();

    let eg2_count = eg2_received.load(Ordering::SeqCst);
    let eg1_count = eg1_leaked.load(Ordering::SeqCst);
    assert!(
        eg2_count >= 3,
        "eventgroup 2 subscription must receive its events, got {eg2_count}"
    );
    assert_eq!(
        eg1_count, 0,
        "eventgroup 2 subscription must not receive eventgroup 1 events of the dropped subscription"
    );
}

/// A service's new TCP subscription must not inherit the dropped subscription's
/// connection while another service keeps that connection open.
///
/// Two services offered on one server TCP port share the client's pooled
/// connection for their first subscriptions (same target, same `conn_key`).
/// Dropping service A's eventgroup 1 subscription leaves the connection open
/// for B. A's next subscription (to eventgroup 2) must use a new connection:
/// on the shared one the server still sends A's eventgroup 1 events until it
/// has processed the queued StopSubscribe, and TCP notifications are routed
/// by service ID and `conn_key` only.
///
/// [feat_req_someipsd_1177] StopSubscribeEventgroup references the same options
/// as the SubscribeEventgroup it stops.
#[test_log::test]
fn tcp_subscription_after_drop_does_not_inherit_connection_shared_with_other_service() {
    const SERVER_TCP_PORT: u16 = 30520;

    covers!(feat_req_someipsd_1177);

    let eg2_received = Arc::new(AtomicUsize::new(0));
    let eg1_leaked = Arc::new(AtomicUsize::new(0));
    let eg2_clone = Arc::clone(&eg2_received);
    let eg1_clone = Arc::clone(&eg1_leaked);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        let offering_a = runtime
            .offer(TCP_SHARED_PORT_SERVICE_A, InstanceId::Id(0x0001))
            .version(TCP_PUB_SUB_SERVICE_VERSION.0, TCP_PUB_SUB_SERVICE_VERSION.1)
            .tcp_port(SERVER_TCP_PORT)
            .start()
            .await
            .unwrap();
        let _offering_b = runtime
            .offer(TCP_SHARED_PORT_SERVICE_B, InstanceId::Id(0x0001))
            .version(TCP_PUB_SUB_SERVICE_VERSION.0, TCP_PUB_SUB_SERVICE_VERSION.1)
            .tcp_port(SERVER_TCP_PORT)
            .start()
            .await
            .unwrap();

        let eg1_event = offering_a
            .event(EventId::new(0x8001).unwrap())
            .eventgroup(EventgroupId::new(0x0001).unwrap())
            .create()
            .await
            .unwrap();
        let eg2_event = offering_a
            .event(EventId::new(0x8002).unwrap())
            .eventgroup(EventgroupId::new(0x0002).unwrap())
            .create()
            .await
            .unwrap();

        loop {
            eg1_event.notify(b"eg1").await.unwrap();
            eg2_event.notify(b"eg2").await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::turmoil_builder("client")
            .preferred_transport(Transport::Tcp)
            .subscribe_ttl(0xFF_FFFF)
            .start_turmoil()
            .await
            .unwrap();

        let proxy_a = crate::helpers::discover(runtime.find(TCP_SHARED_PORT_SERVICE_A)).await;
        let proxy_b = crate::helpers::discover(runtime.find(TCP_SHARED_PORT_SERVICE_B)).await;

        let eg1 = EventgroupId::new(0x0001).unwrap();
        let dropped = proxy_a.subscribe(eg1).await.expect("Subscribe A eg1");
        let _kept_b = proxy_b.subscribe(eg1).await.expect("Subscribe B eg1");

        drop(dropped);

        let mut eg2_sub = tokio::time::timeout(
            Duration::from_secs(5),
            proxy_a.subscribe(EventgroupId::new(0x0002).unwrap()),
        )
        .await
        .expect("Subscribe timeout")
        .expect("Subscribe A eg2");

        let deadline = tokio::time::Instant::now() + Duration::from_millis(1500);
        while let Ok(Some(event)) = tokio::time::timeout_at(deadline, eg2_sub.next()).await {
            if event.event_id.value() == 0x8002 {
                eg2_clone.fetch_add(1, Ordering::SeqCst);
            } else {
                eg1_clone.fetch_add(1, Ordering::SeqCst);
            }
        }
        Ok(())
    });

    sim.run().unwrap();

    let eg2_count = eg2_received.load(Ordering::SeqCst);
    let eg1_count = eg1_leaked.load(Ordering::SeqCst);
    assert!(
        eg2_count >= 3,
        "eventgroup 2 subscription must receive its events, got {eg2_count}"
    );
    assert_eq!(
        eg1_count, 0,
        "eventgroup 2 subscription must not receive eventgroup 1 events of the dropped subscription"
    );
}

/// Dropping the last TCP subscription must not lose the response of a method
/// call that is in flight on that subscription's connection.
///
/// The pool sends RPC over any established connection to the server
/// (feat_req_someip_644), so after subscribing first, calls travel on the
/// subscription's dedicated connection. Closing that connection when the
/// subscription is dropped must wait for outstanding responses; otherwise the
/// call never completes (`Proxy::call` has no timeout of its own).
#[test_log::test]
fn tcp_dropping_subscription_keeps_connection_until_in_flight_call_is_answered() {
    covers!(feat_req_someip_644);

    let response: Arc<Mutex<Option<String>>> = Arc::default();
    let response_clone = Arc::clone(&response);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        let mut offering = runtime
            .offer(TCP_PUB_SUB_SERVICE_ID, InstanceId::Id(0x0001))
            .version(TCP_PUB_SUB_SERVICE_VERSION.0, TCP_PUB_SUB_SERVICE_VERSION.1)
            .tcp()
            .start()
            .await
            .unwrap();

        let _event_handle = offering
            .event(EventId::new(0x8001).unwrap())
            .eventgroup(EventgroupId::new(0x0001).unwrap())
            .create()
            .await
            .unwrap();

        while let Some(event) = offering.next().await {
            if let recentip::ServiceEvent::Call { responder, .. } = event {
                // Answer only after the client has dropped its subscription.
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    responder.reply(b"pong").unwrap();
                });
            }
        }
        Ok(())
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::turmoil_builder("client")
            .preferred_transport(Transport::Tcp)
            .start_turmoil()
            .await
            .unwrap();

        let proxy = crate::helpers::discover(runtime.find(TCP_PUB_SUB_SERVICE_ID)).await;

        // Subscribing first opens the dedicated connection the call then uses.
        let subscription = proxy
            .subscribe(EventgroupId::new(0x0001).unwrap())
            .await
            .expect("Subscribe should succeed");

        let (call_result, ()) = tokio::join!(
            tokio::time::timeout(
                Duration::from_secs(5),
                proxy.call(MethodId::new(0x0001).unwrap(), b"ping"),
            ),
            async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                drop(subscription);
            },
        );
        *response_clone.lock().unwrap() = Some(match call_result {
            Ok(Ok(response)) => String::from_utf8_lossy(&response.payload).into_owned(),
            Ok(Err(e)) => format!("error: {e}"),
            Err(_) => "timeout".to_owned(),
        });
        Ok(())
    });

    sim.run().unwrap();

    assert_eq!(
        response.lock().unwrap().as_deref(),
        Some("pong"),
        "the call in flight while its connection's last subscription was dropped must be answered"
    );
}

const WIRE_SERVICE_ID: u16 = 0x2348;
const WIRE_TCP_PORT: u16 = 30509;
const WIRE_SERVICE_B_ID: u16 = 0x2349;
const WIRE_TCP_PORT_B: u16 = 30510;

/// [`WIRE_SERVICE_ID`] on [`WIRE_TCP_PORT`], for [`spawn_wire_tcp_server`].
const WIRE_SERVICE: &[(u16, u16); 1] = &[(WIRE_SERVICE_ID, WIRE_TCP_PORT)];

/// Wire-level server for the dedicated-connection lifecycle tests.
///
/// Offers every `(service ID, TCP port)` of `services` once, with `offer_ttl`,
/// answers every SubscribeEventgroup with an ACK, or with a NACK if `nack`, and
/// every Request with an empty Response. Returns, per service, the number of
/// client TCP connections currently open to its port.
fn spawn_wire_tcp_server<const N: usize>(
    sim: &mut turmoil::Sim<'_>,
    services: &'static [(u16, u16); N],
    offer_ttl: u32,
    nack: bool,
) -> [Arc<AtomicUsize>; N] {
    let open: [_; N] = std::array::from_fn(|_| Arc::new(AtomicUsize::new(0)));
    let open_server = open.clone();
    sim.host("wire_server", move || {
        let open = open_server.clone();
        async move {
            let my_ip: Ipv4Addr = turmoil::lookup("wire_server").to_string().parse().unwrap();

            for (&(_, port), open) in services.iter().zip(open) {
                let tcp_listener =
                    turmoil::net::TcpListener::bind(format!("0.0.0.0:{port}")).await?;
                tokio::spawn(async move {
                    while let Ok((stream, _)) = tcp_listener.accept().await {
                        open.fetch_add(1, Ordering::SeqCst);
                        let open = Arc::clone(&open);
                        tokio::spawn(async move {
                            answer_wire_requests(stream).await;
                            open.fetch_sub(1, Ordering::SeqCst);
                        });
                    }
                });
            }

            let sd_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30490").await?;
            sd_socket
                .join_multicast_v4("239.255.0.1".parse().unwrap(), "0.0.0.0".parse().unwrap())?;
            let sd_multicast: SocketAddr = "239.255.0.1:30490".parse().unwrap();

            let mut buf = [0u8; 65535];
            let mut offered = HashSet::new();
            let mut next_multicast_session_id = 1u16;
            let mut next_unicast_session_id = 1u16;
            loop {
                let (len, from) = sd_socket.recv_from(&mut buf).await?;
                let Some((_header, sd_msg)) = parse_sd_message(&buf[..len]) else {
                    continue;
                };
                for entry in &sd_msg.entries {
                    let Some(&(_, port)) = services.iter().find(|(id, _)| *id == entry.service_id)
                    else {
                        continue;
                    };
                    match entry.entry_type {
                        SdEntryType::FindService if offered.insert(entry.service_id) => {
                            let offer = build_sd_offer_tcp_only(
                                entry.service_id,
                                0x0001,
                                1,
                                0,
                                my_ip,
                                port,
                                offer_ttl,
                                next_multicast_session_id,
                                true,
                                false,
                            );
                            next_multicast_session_id += 1;
                            sd_socket.send_to(&offer, sd_multicast).await?;
                        }
                        SdEntryType::SubscribeEventgroup if entry.ttl > 0 => {
                            let reply = build_sd_subscribe_ack_with_session(
                                entry.service_id,
                                entry.instance_id,
                                entry.major_version,
                                entry.eventgroup_id,
                                if nack { 0 } else { 0xFF_FFFF },
                                next_unicast_session_id,
                            );
                            next_unicast_session_id += 1;
                            sd_socket.send_to(&reply, from).await?;
                        }
                        _ => {}
                    }
                }
            }
        }
    });
    open
}

/// Read SOME/IP messages off a client connection until it closes, answering
/// every Request with an empty Response.
async fn answer_wire_requests(mut stream: turmoil::net::TcpStream) {
    let mut header_bytes = [0u8; Header::SIZE];
    while stream.read_exact(&mut header_bytes).await.is_ok() {
        let Some(header) = Header::parse(&mut &header_bytes[..]) else {
            return;
        };
        let mut payload = vec![0u8; header.length.saturating_sub(8) as usize];
        if stream.read_exact(&mut payload).await.is_err() {
            return;
        }
        if header.message_type == MessageType::Request {
            let response = Header {
                length: 8,
                message_type: MessageType::Response,
                return_code: recentip::ReturnCode::Ok,
                ..header
            };
            let mut response_bytes = Vec::with_capacity(Header::SIZE);
            response.serialize(&mut response_bytes);
            if stream.write_all(&response_bytes).await.is_err() {
                return;
            }
        }
    }
}

/// Start a TCP-preferring client runtime and discover [`WIRE_SERVICE_ID`].
async fn discover_wire_service() -> (
    SomeIp<turmoil::net::UdpSocket, turmoil::net::TcpStream, turmoil::net::TcpListener>,
    OfferedService,
) {
    let runtime = crate::helpers::turmoil_builder("client")
        .preferred_transport(Transport::Tcp)
        .start_turmoil()
        .await
        .unwrap();
    let proxy = crate::helpers::discover(runtime.find(WIRE_SERVICE_ID)).await;
    (runtime, proxy)
}

/// A NACKed TCP subscription must not leave its dedicated connection open.
///
/// The client opens the connection before subscribing (feat_req_someipsd_767);
/// the NACK removes the subscription without a `Subscription` handle ever
/// existing, so nothing else closes it. Every retry opens a new connection,
/// so leaked ones pile up.
#[test_log::test]
fn tcp_nacked_subscriptions_do_not_leave_connections_open() {
    covers!(feat_req_someipsd_1137, feat_req_someipsd_767);

    let open_at_end = Arc::new(AtomicUsize::new(usize::MAX));
    let open_at_end_clone = Arc::clone(&open_at_end);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    let [open] = spawn_wire_tcp_server(&mut sim, WIRE_SERVICE, 0xFF_FFFF, true);

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let (_runtime, proxy) = discover_wire_service().await;

        for attempt in 0..3 {
            let result = tokio::time::timeout(
                Duration::from_secs(5),
                proxy.subscribe(EventgroupId::new(0x0001).unwrap()),
            )
            .await
            .expect("Subscribe timeout");
            assert!(
                matches!(result, Err(recentip::Error::SubscriptionRejected)),
                "attempt {attempt} must be NACKed"
            );
        }

        tokio::time::sleep(Duration::from_secs(1)).await;
        open_at_end_clone.store(open.load(Ordering::SeqCst), Ordering::SeqCst);
        Ok(())
    });

    sim.run().unwrap();

    assert_eq!(
        open_at_end.load(Ordering::SeqCst),
        0,
        "no TCP connection may stay open once every subscription was NACKed"
    );
}

/// A TCP subscription removed because the service's offer expired must not
/// leave its dedicated connection open.
#[test_log::test]
fn tcp_subscription_removed_by_offer_expiry_does_not_leave_connection_open() {
    covers!(feat_req_someipsd_767);

    let open_at_end = Arc::new(AtomicUsize::new(usize::MAX));
    let open_at_end_clone = Arc::clone(&open_at_end);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    // Offered once with a 2 s TTL and never renewed.
    let [open] = spawn_wire_tcp_server(&mut sim, WIRE_SERVICE, 2, false);

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let (_runtime, proxy) = discover_wire_service().await;

        let mut subscription = tokio::time::timeout(
            Duration::from_secs(5),
            proxy.subscribe(EventgroupId::new(0x0001).unwrap()),
        )
        .await
        .expect("Subscribe timeout")
        .expect("Subscribe should be ACKed");

        let ended = tokio::time::timeout(Duration::from_secs(10), subscription.next())
            .await
            .expect("Subscription must end once the offer expired");
        assert!(ended.is_none(), "no events are sent");

        tokio::time::sleep(Duration::from_secs(1)).await;
        open_at_end_clone.store(open.load(Ordering::SeqCst), Ordering::SeqCst);
        Ok(())
    });

    sim.run().unwrap();

    assert_eq!(
        open_at_end.load(Ordering::SeqCst),
        0,
        "no TCP connection may stay open once the subscription expired with the offer"
    );
}

/// The connection of a dropped subscription that carried calls must close once
/// they are answered.
///
/// Calls travel on the dedicated subscription connection (it is the only one
/// to the server), so the connection task tracks them; a call it fails to
/// match with its response would keep the connection open forever.
#[test_log::test]
fn tcp_dropped_subscription_connection_closes_once_its_calls_are_answered() {
    covers!(feat_req_someip_644, feat_req_someipsd_767);

    let open_counts = Arc::new(Mutex::new(None));
    let open_counts_clone = Arc::clone(&open_counts);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    let [open] = spawn_wire_tcp_server(&mut sim, WIRE_SERVICE, 0xFF_FFFF, false);

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let (_runtime, proxy) = discover_wire_service().await;

        let subscription = tokio::time::timeout(
            Duration::from_secs(5),
            proxy.subscribe(EventgroupId::new(0x0001).unwrap()),
        )
        .await
        .expect("Subscribe timeout")
        .expect("Subscribe should be ACKed");

        // Several calls, so that each one is matched by its own (client ID,
        // session ID) rather than by a coincidentally equal one.
        for _ in 0..2 {
            tokio::time::timeout(
                Duration::from_secs(5),
                proxy.call(MethodId::new(0x0001).unwrap(), b"ping"),
            )
            .await
            .expect("Call timeout")
            .expect("Call should be answered");
        }
        let open_before_drop = open.load(Ordering::SeqCst);

        drop(subscription);
        tokio::time::sleep(Duration::from_secs(1)).await;
        *open_counts_clone.lock().unwrap() = Some((open_before_drop, open.load(Ordering::SeqCst)));
        Ok(())
    });

    sim.run().unwrap();

    assert_eq!(
        *open_counts.lock().unwrap(),
        Some((1, 0)),
        "(open before, open after the drop): the calls must use the subscription's \
         connection, which must close once it carries no unanswered call"
    );
}

/// Connection keys are counted per service, so the first subscriptions of two
/// services offered on different server ports both use `conn_key` 1, on two
/// connections. Dropping one of them must close its own connection and leave
/// the other service's connection open.
#[test_log::test]
fn tcp_dropping_subscription_closes_only_its_own_connection_when_conn_keys_coincide() {
    covers!(feat_req_someipsd_767);

    let open_counts = Arc::new(Mutex::new(None));
    let open_counts_clone = Arc::clone(&open_counts);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    let [open_a, open_b] = spawn_wire_tcp_server(
        &mut sim,
        &[
            (WIRE_SERVICE_ID, WIRE_TCP_PORT),
            (WIRE_SERVICE_B_ID, WIRE_TCP_PORT_B),
        ],
        0xFF_FFFF,
        false,
    );

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let (runtime, proxy_a) = discover_wire_service().await;
        let proxy_b = crate::helpers::discover(runtime.find(WIRE_SERVICE_B_ID)).await;

        let mut subscriptions = Vec::new();
        for proxy in [&proxy_a, &proxy_b] {
            subscriptions.push(
                tokio::time::timeout(
                    Duration::from_secs(5),
                    proxy.subscribe(EventgroupId::new(0x0001).unwrap()),
                )
                .await
                .expect("Subscribe timeout")
                .expect("Subscribe should be ACKed"),
            );
        }
        let open_before_drop = (open_a.load(Ordering::SeqCst), open_b.load(Ordering::SeqCst));

        let _subscription_b = subscriptions.pop();
        drop(subscriptions);
        tokio::time::sleep(Duration::from_secs(1)).await;
        *open_counts_clone.lock().unwrap() = Some((
            open_before_drop,
            (open_a.load(Ordering::SeqCst), open_b.load(Ordering::SeqCst)),
        ));
        Ok(())
    });

    sim.run().unwrap();

    assert_eq!(
        *open_counts.lock().unwrap(),
        Some(((1, 1), (0, 1))),
        "((A, B) open before, (A, B) open after dropping A's subscription)"
    );
}
