//! Basic API tests using turmoil for network simulation.

use crate::helpers::configure_tracing;
use recentip::handle::ServiceEvent;
use recentip::{EventId, EventgroupId, InstanceId, MethodId, OfferedEndpoints, ServiceId};
use std::net::SocketAddrV4;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

mod helpers;
#[path = "api_tests/transport_policy.rs"]
mod transport_policy;

/// Type alias for turmoil-based runtime for convenience

// Wire values for TestService
const TEST_SERVICE_ID: u16 = 0x1234;
const TEST_SERVICE_VERSION: (u8, u32) = (1, 0);

// Wire values for TestServiceNew (same service ID, different version)
const TEST_SERVICE_NEW_VERSION: (u8, u32) = (2, 0);

// Wire values for AnotherService
const ANOTHER_SERVICE_ID: u16 = 0x5678;
const ANOTHER_SERVICE_VERSION: (u8, u32) = (2, 1);

#[test_log::test]
fn test_runtime_creation() {
    let mut sim = turmoil::Builder::new().build();

    sim.host("server", || async {
        let _runtime = crate::helpers::start_turmoil_runtime("server").await;

        // Runtime created successfully if we reach here (would panic on error)

        Ok(())
    });

    sim.run().unwrap();
}
#[test_log::test]
fn test_find_service() {
    let mut sim = turmoil::Builder::new().build();

    sim.host("client", || async {
        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        // Try to find a service that doesn't exist - should fail
        let result = runtime.find(TEST_SERVICE_ID).await;

        // Should fail since no server is offering this service
        assert!(result.is_err());

        Ok(())
    });

    sim.run().unwrap();
}

#[test_log::test]
fn test_offer_service() {
    let mut sim = turmoil::Builder::new().build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        // Offer a service
        let offering = runtime
            .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
            .version(TEST_SERVICE_VERSION.0, TEST_SERVICE_VERSION.1)
            .udp()
            .start()
            .await;

        assert!(offering.is_ok(), "Offering should succeed");

        let offering = offering.unwrap();
        assert_eq!(offering.service_id(), ServiceId::new(0x1234).unwrap());
        assert_eq!(offering.instance_id(), InstanceId::Id(0x0001));

        Ok(())
    });

    sim.run().unwrap();
}

/// feat_req_someip_579: Instance IDs 0x0000 and 0xFFFF shall not be used for a
/// service instance, so offering one must fail instead of being announced.
#[test_log::test]
fn test_offer_reserved_instance_id_rejected() {
    let mut sim = turmoil::Builder::new().build();

    sim.client("server", async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        for instance in [
            InstanceId::Any,
            InstanceId::Id(0x0000),
            InstanceId::Id(0xFFFF),
        ] {
            let result = runtime
                .offer(TEST_SERVICE_ID, instance)
                .version(TEST_SERVICE_VERSION.0, TEST_SERVICE_VERSION.1)
                .udp()
                .start()
                .await;

            assert!(
                matches!(result, Err(recentip::Error::Config(_))),
                "Offering reserved instance {instance:?} must fail with a config error, got {:?}",
                result.as_ref().map(|_| ())
            );
        }

        Ok(())
    });

    sim.run().unwrap();
}

#[test_log::test]
fn test_instance_id() {
    // Test InstanceId::Any
    assert!(InstanceId::Any.is_any());
    assert_eq!(InstanceId::Any.value(), 0xFFFF);

    // Test InstanceId::Id
    let id = InstanceId::Id(42);
    assert!(!id.is_any());
    assert_eq!(id.value(), 42);

    // Test from raw values
    assert_eq!(InstanceId::new(0xFFFF), Some(InstanceId::Any));
    assert_eq!(InstanceId::new(0x0001), Some(InstanceId::Id(0x0001)));
    assert_eq!(InstanceId::new(0x0000), None); // Reserved
}

#[test_log::test]
fn test_service_id() {
    // Valid IDs
    assert!(ServiceId::new(0x0001).is_some());
    assert!(ServiceId::new(0xFFFE).is_some());

    // Reserved IDs
    assert!(ServiceId::new(0x0000).is_none());
    assert!(ServiceId::new(0xFFFF).is_none());
}

// ============================================================================
// SERVICE DISCOVERY INTEGRATION TESTS
// ============================================================================

#[test_log::test]
fn test_service_discovery_offer_find() {
    // Test that a client can discover a server's offered service
    let mut sim = turmoil::Builder::new().build();

    // Server offers a service
    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        let _offering = runtime
            .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
            .version(TEST_SERVICE_VERSION.0, TEST_SERVICE_VERSION.1)
            .udp()
            .start()
            .await
            .unwrap();

        // Keep the server running for a bit so the client can discover it
        tokio::time::sleep(Duration::from_millis(500)).await;

        Ok(())
    });

    // Client finds the service
    sim.host("client", || async {
        // Give server time to start
        tokio::time::sleep(Duration::from_millis(50)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let proxy = runtime.find(TEST_SERVICE_ID);

        // Wait for discovery (with timeout)
        let result = tokio::time::timeout(Duration::from_millis(300), proxy).await;

        assert!(
            result.is_ok(),
            "Service should be discovered within timeout"
        );
        let available_proxy = result.unwrap().expect("Service available");
        assert_eq!(
            available_proxy.service_id(),
            ServiceId::new(0x1234).unwrap()
        );

        Ok(())
    });

    sim.run().unwrap();
}

#[test_log::test]
fn test_multiple_services() {
    // Test offering and finding multiple services
    let mut sim = turmoil::Builder::new().build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        // Offer two different services
        let _offering1 = runtime
            .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
            .version(TEST_SERVICE_VERSION.0, TEST_SERVICE_VERSION.1)
            .udp()
            .start()
            .await
            .unwrap();
        let _offering2 = runtime
            .offer(ANOTHER_SERVICE_ID, InstanceId::Id(0x0002))
            .version(ANOTHER_SERVICE_VERSION.0, ANOTHER_SERVICE_VERSION.1)
            .udp()
            .start()
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_millis(500)).await;
        Ok(())
    });

    sim.host("client", || async {
        tokio::time::sleep(Duration::from_millis(50)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        // Find both services
        let proxy1 = runtime.find(TEST_SERVICE_ID);
        let proxy2 = runtime.find(ANOTHER_SERVICE_ID);

        // Wait for both to be discovered
        let result1 = tokio::time::timeout(Duration::from_millis(300), proxy1).await;
        let result2 = tokio::time::timeout(Duration::from_millis(300), proxy2).await;

        assert!(result1.is_ok(), "TestService should be discovered");
        assert!(result2.is_ok(), "AnotherService should be discovered");

        Ok(())
    });

    sim.run().unwrap();
}

#[test_log::test]
fn test_specific_instance_id() {
    // Test finding a specific instance ID
    let mut sim = turmoil::Builder::new().build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        // Offer instance 0x0001
        let _offering = runtime
            .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
            .version(TEST_SERVICE_VERSION.0, TEST_SERVICE_VERSION.1)
            .udp()
            .start()
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_millis(500)).await;
        Ok(())
    });

    sim.host("client", || async {
        tokio::time::sleep(Duration::from_millis(50)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        // Find specific instance
        let proxy = runtime
            .find(TEST_SERVICE_ID)
            .instance(InstanceId::Id(0x0001));

        let result = tokio::time::timeout(Duration::from_millis(300), proxy).await;

        assert!(result.is_ok(), "Specific instance should be discovered");
        let available = result.unwrap().expect("Service available");
        // Note: After discovery, the instance ID might be updated to the actual ID
        assert_eq!(available.service_id(), ServiceId::new(0x1234).unwrap());

        Ok(())
    });

    sim.run().unwrap();
}

#[test_log::test]
fn test_offering_handle_drop() {
    // Test that dropping an offering handle sends StopOffer
    let mut sim = turmoil::Builder::new().build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        {
            let _offering = runtime
                .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
                .version(TEST_SERVICE_VERSION.0, TEST_SERVICE_VERSION.1)
                .udp()
                .start()
                .await
                .unwrap();
            // offering dropped here
        }

        // Brief pause to let StopOffer propagate
        tokio::time::sleep(Duration::from_millis(50)).await;

        Ok(())
    });

    sim.run().unwrap();
}

/// Counts WARN events emitted by `Responder`'s drop guard.
struct ResponderWarnings(Arc<std::sync::atomic::AtomicUsize>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for ResponderWarnings {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        let meta = event.metadata();
        if *meta.level() == tracing::Level::WARN && meta.target().ends_with("server::responder") {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Calls still queued when the offering is dropped never reached the
/// application: dropping them must not warn that the application forgot to
/// reply. The client still gets an answer instead of timing out.
#[test]
fn test_offering_drop_with_queued_call_does_not_blame_application() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tracing_subscriber::layer::SubscriberExt as _;

    let warnings = Arc::new(AtomicUsize::new(0));
    let _log = tracing::subscriber::set_default(
        tracing_subscriber::registry().with(ResponderWarnings(Arc::clone(&warnings))),
    );

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();
    let call_sent = Arc::new(AtomicBool::new(false));
    let server_call_sent = Arc::clone(&call_sent);

    sim.host("server", move || {
        let call_sent = Arc::clone(&server_call_sent);
        async move {
            let runtime = crate::helpers::start_turmoil_runtime("server").await;
            let offering = runtime
                .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
                .version(TEST_SERVICE_VERSION.0, TEST_SERVICE_VERSION.1)
                .udp()
                .start()
                .await
                .unwrap();

            // Never call `next()`: the call stays queued in the offering.
            while !call_sent.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
            drop(offering);
            tokio::time::sleep(Duration::from_millis(200)).await;
            Ok(())
        }
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let runtime = crate::helpers::start_turmoil_runtime("client").await;
        let proxy = tokio::time::timeout(
            Duration::from_secs(5),
            runtime
                .find(TEST_SERVICE_ID)
                .instance(InstanceId::Id(0x0001)),
        )
        .await
        .expect("Timeout waiting for service")
        .expect("Service available");

        let call = proxy.call(MethodId::new(0x0042).unwrap(), b"queued");
        call_sent.store(true, Ordering::SeqCst);
        let response = tokio::time::timeout(Duration::from_secs(5), call)
            .await
            .expect("queued call must be answered, not left to time out");
        assert!(
            !matches!(&response, Ok(r) if r.is_ok()),
            "queued call unexpectedly succeeded: {response:?}"
        );
        Ok(())
    });

    sim.run().unwrap();
    assert_eq!(
        warnings.load(Ordering::Relaxed),
        0,
        "Responder warned about a call the application never received"
    );
}

#[test_log::test]
fn test_method_call_rpc() {
    // Test full RPC round-trip: client calls method, server responds
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        // Offer the service
        let mut offering = runtime
            .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
            .version(TEST_SERVICE_VERSION.0, TEST_SERVICE_VERSION.1)
            .udp()
            .start()
            .await
            .unwrap();

        // Wait for and handle one method call
        if let Some(event) = offering.next().await {
            match event {
                ServiceEvent::Call {
                    method,
                    payload,
                    responder,
                    ..
                } => {
                    // Echo the payload back with method ID prepended
                    let mut response = vec![method.value() as u8];
                    response.extend_from_slice(&payload);
                    responder.reply(&response).unwrap();
                }
                _ => panic!("Expected Call event"),
            }
        }

        Ok(())
    });

    sim.host("client", || async {
        // Give server time to start
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        // Find the service
        let proxy = runtime
            .find(TEST_SERVICE_ID)
            .instance(InstanceId::Id(0x0001));

        // Wait for service to become available
        let proxy = tokio::time::timeout(Duration::from_secs(5), proxy)
            .await
            .expect("Timeout waiting for service")
            .expect("Service available");

        // Call a method
        let method = MethodId::new(0x0042).unwrap();
        let payload = b"hello";
        let response = tokio::time::timeout(Duration::from_secs(5), proxy.call(method, payload))
            .await
            .expect("Timeout waiting for response")
            .expect("Call should succeed");

        // Verify response
        assert_eq!(response.payload[0], 0x42); // method ID
        assert_eq!(&response.payload[1..], b"hello"); // echoed payload

        Ok(())
    });

    sim.run().unwrap();
}

const PUBSUB_SERVICE_ID: u16 = 0x1234;
const PUBSUB_SERVICE_VERSION: (u8, u32) = (1, 0);

/// Library auto-renewal test: Events continue beyond initial TTL.
#[test_log::test]
fn library_auto_renews_subscription() {
    let events_received = Arc::new(Mutex::new(Vec::<(Duration, String)>::new()));
    let events_clone = Arc::clone(&events_received);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;
        let offering = runtime
            .offer(PUBSUB_SERVICE_ID, InstanceId::Id(0x0001))
            .version(PUBSUB_SERVICE_VERSION.0, PUBSUB_SERVICE_VERSION.1)
            .udp()
            .start()
            .await
            .unwrap();

        let eventgroup = EventgroupId::new(0x0001).unwrap();
        let event_id = EventId::new(0x8001).unwrap();

        // Create the event handle once
        let event_handle = offering
            .event(event_id)
            .eventgroup(eventgroup)
            .create()
            .await
            .unwrap();

        let mut i = 0;
        loop {
            event_handle
                .notify(format!("event{}", i).as_bytes())
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(500)).await;
            i += 1;
        }
    });

    sim.client("client", async move {
        let start = tokio::time::Instant::now();
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::turmoil_builder("client")
            .subscribe_ttl(2)
            .start_turmoil()
            .await
            .unwrap();
        let proxy = crate::helpers::discover(runtime.find(PUBSUB_SERVICE_ID)).await;

        let eventgroup = EventgroupId::new(0x0001).unwrap();
        let mut subscription = proxy.subscribe(eventgroup).await.unwrap();

        // Collect events with timestamps
        let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(200), subscription.next()).await {
                Ok(Some(event)) => {
                    let elapsed = start.elapsed();
                    let payload = String::from_utf8_lossy(&event.payload).to_string();
                    eprintln!("Received {} at {:?}", payload, elapsed);
                    events_clone.lock().unwrap().push((elapsed, payload));
                }
                Ok(None) => break,
                Err(_) => continue,
            }
        }
        Ok(())
    });

    sim.run().unwrap();

    let events = events_received.lock().unwrap();

    // Should receive events throughout the 5s window, not just first 2s
    assert!(
        events.len() >= 10,
        "Should receive more than 9 events due to auto-renewal (got {})",
        events.len()
    );

    // Verify we received events AFTER the initial 2s TTL would have expired
    let events_after_ttl = events
        .iter()
        .filter(|(elapsed, _)| *elapsed > Duration::from_secs(2))
        .count();
    assert!(
        events_after_ttl >= 3,
        "Should receive events after initial TTL expires (auto-renewal). Got {} events after 2s",
        events_after_ttl
    );
}

#[test_log::test]
fn test_event_subscription() {
    // Test event subscription: client subscribes, server sends events
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        // Offer the service
        let offering = runtime
            .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
            .version(TEST_SERVICE_VERSION.0, TEST_SERVICE_VERSION.1)
            .udp()
            .start()
            .await
            .unwrap();

        // Wait for client to discover and subscribe
        tokio::time::sleep(Duration::from_millis(500)).await;

        // Send some events
        let eventgroup = EventgroupId::new(0x0001).unwrap();
        let event_id = EventId::new(0x8001).unwrap();

        let event_handle = offering
            .event(event_id)
            .eventgroup(eventgroup)
            .create()
            .await
            .unwrap();
        event_handle.notify(b"event1").await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        event_handle.notify(b"event2").await.unwrap();

        // Keep server alive for a bit
        tokio::time::sleep(Duration::from_millis(500)).await;

        Ok(())
    });

    sim.host("client", || async {
        // Give server time to start
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        // Find the service
        let proxy = runtime
            .find(TEST_SERVICE_ID)
            .instance(InstanceId::Id(0x0001));

        // Wait for service to become available
        let proxy = tokio::time::timeout(Duration::from_secs(5), proxy)
            .await
            .expect("Timeout waiting for service")
            .expect("Service available");

        // Subscribe to eventgroup
        let eventgroup = EventgroupId::new(0x0001).unwrap();
        let mut subscription =
            tokio::time::timeout(Duration::from_secs(5), proxy.subscribe(eventgroup))
                .await
                .expect("Timeout subscribing")
                .expect("Subscribe should succeed");

        // Wait for events
        let event1 = tokio::time::timeout(Duration::from_secs(5), subscription.next())
            .await
            .expect("Timeout waiting for event1");

        assert!(event1.is_some(), "Should receive first event");
        let event1 = event1.unwrap();
        assert_eq!(event1.event_id.value(), 0x8001);
        assert_eq!(&event1.payload[..], b"event1");

        let event2 = tokio::time::timeout(Duration::from_secs(5), subscription.next())
            .await
            .expect("Timeout waiting for event2");

        assert!(event2.is_some(), "Should receive second event");
        let event2 = event2.unwrap();
        assert_eq!(&event2.payload[..], b"event2");

        Ok(())
    });

    sim.run().unwrap();
}

/// Test that subscribe() returns an error when the server responds with SubscribeEventgroupNack.
///
/// Per SOME/IP-SD specification, when a server rejects a subscription it sends a NACK
/// (SubscribeEventgroupAck with TTL=0 or SubscribeEventgroupNack type 0x07 with TTL=0).
/// The client should propagate this rejection to the caller.
#[test_log::test]
fn subscribe_returns_error_on_nack() {
    use recentip::EventgroupId;

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    // Raw server that sends NACK for all subscriptions
    sim.host("server", || async {
        let my_ip: std::net::Ipv4Addr = turmoil::lookup("server").to_string().parse().unwrap();

        let sd_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30490").await?;
        sd_socket.join_multicast_v4("239.255.0.1".parse().unwrap(), "0.0.0.0".parse().unwrap())?;

        let sd_multicast: std::net::SocketAddr = "239.255.0.1:30490".parse().unwrap();

        // Use WireServer for proper session ID and reboot flag handling
        let mut wire_server = helpers::WireServer::new();

        let mut buf = [0u8; 1500];

        loop {
            // Send periodic offers (with incrementing session ID, reboot only on first)
            let offer = wire_server.build_offer(0x1234, 0x0001, 1, 0, my_ip, 30509, 3600);
            sd_socket.send_to(&offer, sd_multicast).await?;

            let result =
                tokio::time::timeout(Duration::from_millis(200), sd_socket.recv_from(&mut buf))
                    .await;

            if let Ok(Ok((len, from))) = result {
                if let Some((_header, sd_msg)) = parse_sd_message(&buf[..len]) {
                    for entry in &sd_msg.entries {
                        // SubscribeEventgroup is type 0x06
                        if entry.entry_type as u8 == 0x06 && entry.service_id == 0x1234 {
                            // Send NACK (TTL=0) with proper session handling
                            let nack = wire_server.build_subscribe_nack(
                                entry.service_id,
                                entry.instance_id,
                                entry.major_version,
                                entry.eventgroup_id,
                            );
                            sd_socket.send_to(&nack, from).await?;
                        }
                    }
                }
            }
        }
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let proxy = crate::helpers::discover(
            runtime
                .find(PUBSUB_SERVICE_ID)
                .instance(InstanceId::Id(0x0001)),
        )
        .await;

        let eventgroup = EventgroupId::new(0x0001).unwrap();

        // Subscribe should return an error when server sends NACK
        let result =
            tokio::time::timeout(Duration::from_secs(2), proxy.subscribe(eventgroup)).await;

        match result {
            Ok(Ok(_)) => panic!("Subscribe should have returned an error on NACK"),
            Ok(Err(_)) => { /* Expected: subscribe failed due to NACK */ }
            Err(_) => panic!("Subscribe should not timeout waiting for NACK"),
        }

        Ok(())
    });

    sim.run().unwrap();
}

#[test_log::test]
fn test_many_version_subscribe_to_one() {
    let mut sim = turmoil::Builder::new().build();

    let sub_arrived = Arc::new(AtomicBool::new(false));

    let sub_arrived_clone = Arc::clone(&sub_arrived);
    sim.host("host", move || {
        let flag_clone = sub_arrived_clone.clone();
        async move {
            let runtime = crate::helpers::start_turmoil_runtime("host").await;

            // Macro to create an offering that panics on Subscribe
            macro_rules! unexpected_offering {
                ($runtime:expr, $version:expr) => {{
                    let mut offering = $runtime
                        .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
                        .version($version, TEST_SERVICE_VERSION.1)
                        .start()
                        .await
                        .unwrap();
                    async move {
                        while let Some(event) = offering.next().await {
                            match event {
                                ServiceEvent::Subscribe { .. } => {
                                    panic!("Unexpected Subscribe for TestService v{}", $version);
                                }
                                _ => {}
                            }
                        }
                    }
                }};
            }

            let mut offering = runtime
                .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
                .version(27, TEST_SERVICE_VERSION.1)
                .udp()
                .start()
                .await
                .unwrap();
            let expected_offering = async {
                while let Some(event) = offering.next().await {
                    match event {
                        ServiceEvent::Subscribe { .. } => {
                            tracing::info!("Handled expected Subscribe for TestService v27");
                            flag_clone.store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                        _ => {}
                    }
                }
            };
            tokio::join!(
                unexpected_offering!(runtime, 1),
                unexpected_offering!(runtime, 2),
                unexpected_offering!(runtime, 3),
                unexpected_offering!(runtime, 4),
                unexpected_offering!(runtime, 5),
                unexpected_offering!(runtime, 6),
                unexpected_offering!(runtime, 7),
                unexpected_offering!(runtime, 8),
                unexpected_offering!(runtime, 9),
                unexpected_offering!(runtime, 10),
                unexpected_offering!(runtime, 11),
                unexpected_offering!(runtime, 12),
                unexpected_offering!(runtime, 13),
                unexpected_offering!(runtime, 14),
                unexpected_offering!(runtime, 15),
                unexpected_offering!(runtime, 16),
                unexpected_offering!(runtime, 17),
                unexpected_offering!(runtime, 18),
                unexpected_offering!(runtime, 19),
                unexpected_offering!(runtime, 20),
                unexpected_offering!(runtime, 21),
                unexpected_offering!(runtime, 22),
                unexpected_offering!(runtime, 23),
                unexpected_offering!(runtime, 24),
                unexpected_offering!(runtime, 25),
                unexpected_offering!(runtime, 26),
                expected_offering,
                unexpected_offering!(runtime, 28),
                unexpected_offering!(runtime, 29),
                unexpected_offering!(runtime, 30),
                unexpected_offering!(runtime, 31),
                unexpected_offering!(runtime, 32),
                unexpected_offering!(runtime, 33),
                unexpected_offering!(runtime, 34),
                unexpected_offering!(runtime, 35),
                unexpected_offering!(runtime, 36),
                unexpected_offering!(runtime, 37),
                unexpected_offering!(runtime, 38),
                unexpected_offering!(runtime, 39),
                unexpected_offering!(runtime, 40),
                unexpected_offering!(runtime, 41),
                unexpected_offering!(runtime, 42),
                unexpected_offering!(runtime, 43),
                unexpected_offering!(runtime, 44),
                unexpected_offering!(runtime, 45),
                unexpected_offering!(runtime, 46),
                unexpected_offering!(runtime, 47),
                unexpected_offering!(runtime, 48),
                unexpected_offering!(runtime, 49),
                unexpected_offering!(runtime, 50),
                unexpected_offering!(runtime, 51),
                unexpected_offering!(runtime, 52),
                unexpected_offering!(runtime, 53),
                unexpected_offering!(runtime, 54),
                unexpected_offering!(runtime, 55),
                unexpected_offering!(runtime, 56),
            );

            Ok(())
        }
    });

    sim.client("client", async {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let proxy_v1 = runtime.find(TEST_SERVICE_ID).major_version(27);
        let proxy = tokio::time::timeout(Duration::from_secs(5), proxy_v1)
            .await
            .expect("Discovery timeout")
            .expect("Service v1 available");

        proxy
            .subscribe(EventgroupId::new(0x0001).unwrap())
            .await
            .unwrap();

        Ok(())
    });

    sim.run().unwrap();

    assert!(
        sub_arrived.load(std::sync::atomic::Ordering::SeqCst),
        "Expected subscription for version 27 did not arrive"
    );
}

#[test]
fn test_multiple_versions_subscribe_both_data() {
    configure_tracing();
    // TODO: intended to show that pending subscriptions is broken, but it works
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("host", move || async move {
        let runtime = crate::helpers::start_turmoil_runtime("host").await;

        let offering1 = runtime
            .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
            .version(1, TEST_SERVICE_VERSION.1)
            .start()
            .await
            .unwrap();

        let offering2 = runtime
            .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
            .version(2, TEST_SERVICE_NEW_VERSION.1)
            .start()
            .await
            .unwrap();

        let offering3 = runtime
            .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
            .version(3, TEST_SERVICE_NEW_VERSION.1)
            .start()
            .await
            .unwrap();

        let offering4 = runtime
            .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
            .version(4, TEST_SERVICE_NEW_VERSION.1)
            .start()
            .await
            .unwrap();

        let offering5 = runtime
            .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
            .version(5, TEST_SERVICE_NEW_VERSION.1)
            .start()
            .await
            .unwrap();

        // Create event handles once
        let event1 = offering1
            .event(EventId::new(0x8001).unwrap())
            .eventgroup(EventgroupId::new(1).unwrap())
            .create()
            .await
            .unwrap();
        let event2 = offering2
            .event(EventId::new(0x8002).unwrap())
            .eventgroup(EventgroupId::new(1).unwrap())
            .create()
            .await
            .unwrap();
        let event3 = offering3
            .event(EventId::new(0x8003).unwrap())
            .eventgroup(EventgroupId::new(1).unwrap())
            .create()
            .await
            .unwrap();
        let event4 = offering4
            .event(EventId::new(0x8004).unwrap())
            .eventgroup(EventgroupId::new(1).unwrap())
            .create()
            .await
            .unwrap();
        let event5 = offering5
            .event(EventId::new(0x8005).unwrap())
            .eventgroup(EventgroupId::new(1).unwrap())
            .create()
            .await
            .unwrap();

        loop {
            event1.notify("1".as_bytes()).await.unwrap();
            event2.notify("2".as_bytes()).await.unwrap();
            event3.notify("3".as_bytes()).await.unwrap();
            event4.notify("4".as_bytes()).await.unwrap();
            event5.notify("5".as_bytes()).await.unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    });

    sim.client("client", async {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let proxy_v1 = runtime
            .find(TEST_SERVICE_ID)
            .major_version(1)
            .await
            .unwrap();
        let async1 = proxy_v1.subscribe(EventgroupId::new(1).unwrap());

        let proxy_v2 = runtime
            .find(TEST_SERVICE_ID)
            .major_version(2)
            .await
            .unwrap();
        let async2 = proxy_v2.subscribe(EventgroupId::new(1).unwrap());

        let proxy_v3 = runtime
            .find(TEST_SERVICE_ID)
            .major_version(3)
            .await
            .unwrap();
        let async3 = proxy_v3.subscribe(EventgroupId::new(1).unwrap());

        let proxy_v4 = runtime
            .find(TEST_SERVICE_ID)
            .major_version(4)
            .await
            .unwrap();
        let async4 = proxy_v4.subscribe(EventgroupId::new(1).unwrap());

        let proxy_v5 = runtime
            .find(TEST_SERVICE_ID)
            .major_version(5)
            .await
            .unwrap();
        let async5 = proxy_v5.subscribe(EventgroupId::new(1).unwrap());

        let (sub1, sub2, sub3, sub4, sub5) = tokio::join!(async1, async2, async3, async4, async5);
        let mut sub1 = sub1.expect("Sub 1 shuld have succeeded");
        let mut sub2 = sub2.expect("Sub 2 shuld have succeeded");
        let mut sub3 = sub3.expect("Sub 3 shuld have succeeded");
        let mut sub4 = sub4.expect("Sub 4 shuld have succeeded");
        let mut sub5 = sub5.expect("Sub 5 shuld have succeeded");

        assert_eq!(
            sub1.next()
                .await
                .expect("Should receive event on sub 1")
                .payload,
            "1".as_bytes()
        );
        assert_eq!(
            sub2.next()
                .await
                .expect("Should receive event on sub 2")
                .payload,
            "2".as_bytes()
        );
        assert_eq!(
            sub3.next()
                .await
                .expect("Should receive event on sub 3")
                .payload,
            "3".as_bytes()
        );
        assert_eq!(
            sub4.next()
                .await
                .expect("Should receive event on sub 4")
                .payload,
            "4".as_bytes()
        );
        assert_eq!(
            sub5.next()
                .await
                .expect("Should receive event on sub 5")
                .payload,
            "5".as_bytes()
        );
        Ok(())
    });

    sim.run().unwrap();
}

#[test_log::test]
fn test_multiple_versions_subscribed_one_dropped() {
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    let sub_arrived = Arc::new(AtomicBool::new(false));
    let sub_arrived_clone = Arc::clone(&sub_arrived);

    sim.host("host", move || {
        let flag = sub_arrived_clone.clone();
        async move {
            let runtime = crate::helpers::start_turmoil_runtime("host").await;

            let offering1 = runtime
                .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
                .version(1, TEST_SERVICE_VERSION.1)
                .start()
                .await
                .unwrap();

            let offering2 = runtime
                .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
                .version(2, TEST_SERVICE_NEW_VERSION.1)
                .start()
                .await
                .unwrap();

            let mut offering3 = runtime
                .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
                .version(3, TEST_SERVICE_NEW_VERSION.1)
                .start()
                .await
                .unwrap();

            let offering4 = runtime
                .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
                .version(4, TEST_SERVICE_NEW_VERSION.1)
                .start()
                .await
                .unwrap();

            let offering5 = runtime
                .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
                .version(5, TEST_SERVICE_NEW_VERSION.1)
                .start()
                .await
                .unwrap();

            // Create event handles once
            let event1 = offering1
                .event(EventId::new(0x8001).unwrap())
                .eventgroup(EventgroupId::new(1).unwrap())
                .create()
                .await
                .unwrap();
            let event2 = offering2
                .event(EventId::new(0x8002).unwrap())
                .eventgroup(EventgroupId::new(1).unwrap())
                .create()
                .await
                .unwrap();
            let event3 = offering3
                .event(EventId::new(0x8003).unwrap())
                .eventgroup(EventgroupId::new(1).unwrap())
                .create()
                .await
                .unwrap();
            let event4 = offering4
                .event(EventId::new(0x8004).unwrap())
                .eventgroup(EventgroupId::new(1).unwrap())
                .create()
                .await
                .unwrap();
            let event5 = offering5
                .event(EventId::new(0x8005).unwrap())
                .eventgroup(EventgroupId::new(1).unwrap())
                .create()
                .await
                .unwrap();

            loop {
                event1.notify("1".as_bytes()).await.unwrap();
                event2.notify("2".as_bytes()).await.unwrap();
                event3.notify("3".as_bytes()).await.unwrap();
                event4.notify("4".as_bytes()).await.unwrap();
                event5.notify("5".as_bytes()).await.unwrap();
                tokio::time::sleep(Duration::from_secs(1)).await;
                if let Ok(Some(e)) =
                    tokio::time::timeout(Duration::from_millis(50), offering3.next()).await
                {
                    match e {
                        ServiceEvent::Unsubscribe { .. } => {
                            tracing::info!(
                                "Received Unsubscribe for v3 offering, stopping notifications"
                            );
                            flag.store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                        _ => {}
                    }
                }
            }
        }
    });

    sim.client("client", async {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let mut proxy_v1 = runtime
            .find(TEST_SERVICE_ID)
            .major_version(1)
            .instance(InstanceId::Id(0x0001))
            .await
            .unwrap()
            .subscribe(EventgroupId::new(1).unwrap())
            .await
            .unwrap();
        let async1 = async {
            let mut received = 0;
            let now = tokio::time::Instant::now();
            while now.elapsed() < Duration::from_secs(15) {
                let event = proxy_v1.next().await.unwrap();
                received += 1;
                let payload_str = String::from_utf8_lossy(&event.payload);
                assert_eq!(payload_str, "1");
                tracing::info!(
                    "Received v1 event: {:?}",
                    String::from_utf8_lossy(&event.payload)
                );
            }
            assert!(received > 13, "Should have received v1 events");
        };

        let mut proxy_v2 = runtime
            .find(TEST_SERVICE_ID)
            .major_version(2)
            .instance(InstanceId::Id(0x0001))
            .await
            .unwrap()
            .subscribe(EventgroupId::new(1).unwrap())
            .await
            .unwrap();
        let async2 = async {
            let mut received = 0;
            let now = tokio::time::Instant::now();
            while now.elapsed() < Duration::from_secs(15) {
                let event = proxy_v2.next().await.unwrap();
                received += 1;
                let payload_str = String::from_utf8_lossy(&event.payload);
                assert_eq!(payload_str, "2");
                tracing::info!(
                    "Received v2 event: {:?}",
                    String::from_utf8_lossy(&event.payload)
                );
            }
            assert!(received > 13, "Should have received v2 events");
        };

        let mut proxy_v3 = runtime
            .find(TEST_SERVICE_ID)
            .major_version(3)
            .instance(InstanceId::Id(0x0001))
            .await
            .unwrap()
            .subscribe(EventgroupId::new(1).unwrap())
            .await
            .unwrap();
        let async3 = async {
            let _event = proxy_v3.next().await.unwrap();
            tracing::info!("Received first v3 event");
            let _event = proxy_v3.next().await.unwrap();
            tracing::info!("Received second v3 event, now dropping subscription");
            drop(proxy_v3);
        };

        let mut proxy_v4 = runtime
            .find(TEST_SERVICE_ID)
            .major_version(4)
            .instance(InstanceId::Id(0x0001))
            .await
            .unwrap()
            .subscribe(EventgroupId::new(1).unwrap())
            .await
            .unwrap();
        let async4 = async {
            let mut received = 0;
            let now = tokio::time::Instant::now();
            while now.elapsed() < Duration::from_secs(15) {
                let event = proxy_v4.next().await.unwrap();
                received += 1;
                let payload_str = String::from_utf8_lossy(&event.payload);
                assert_eq!(payload_str, "4");
                tracing::info!(
                    "Received v4 event: {:?}",
                    String::from_utf8_lossy(&event.payload)
                );
            }
            assert!(received > 13, "Should have received v4 events");
        };

        let mut proxy_v5 = runtime
            .find(TEST_SERVICE_ID)
            .major_version(5)
            .instance(InstanceId::Id(0x0001))
            .await
            .unwrap()
            .subscribe(EventgroupId::new(1).unwrap())
            .await
            .unwrap();
        let async5 = async {
            let mut received = 0;
            let now = tokio::time::Instant::now();
            while now.elapsed() < Duration::from_secs(15) {
                let event = proxy_v5.next().await.unwrap();
                received += 1;
                let payload_str = String::from_utf8_lossy(&event.payload);
                assert_eq!(payload_str, "5");
                tracing::info!(
                    "Received v5 event: {:?}",
                    String::from_utf8_lossy(&event.payload)
                );
            }
            assert!(received > 13, "Should have received v5 events");
        };

        tokio::join!(async1, async2, async3, async4, async5);

        Ok(())
    });

    sim.run().unwrap();

    assert!(
        sub_arrived.load(std::sync::atomic::Ordering::SeqCst),
        "Expected unsubscribe for version 3 did not arrive"
    );
}

#[test_log::test]
fn test_finds_late() {
    let mut sim = turmoil::Builder::new().build();

    sim.host("host", || async {
        let runtime = crate::helpers::start_turmoil_runtime("host").await;

        // TODO make sure that the first round of FINDS has already happened by then
        // requires FindSchedule config in client
        tokio::time::sleep(Duration::from_secs(3)).await;

        let mut offering1 = runtime
            .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
            .version(1, TEST_SERVICE_VERSION.1)
            .start()
            .await
            .unwrap();

        loop {
            if let Some(event) = offering1.next().await {
                match event {
                    ServiceEvent::Subscribe { .. } => {
                        tracing::info!("Handled expected Subscribe for TestService v1");
                    }
                    _ => {}
                }
            }
        }
    });

    sim.client("client", async {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        runtime
            .find(TEST_SERVICE_ID)
            .major_version(1)
            .instance(InstanceId::Id(0x0001))
            .await
            .expect("Service v1 available");

        Ok(())
    });

    sim.run().unwrap();
}

proptest::proptest! {
    /// Property: Client can find services by major version with instance wildcard.
    /// Two services are offered with different instance IDs and major versions,
    /// and the client finds them using only the major version (any instance).
    #[cfg(feature = "slow-tests")]
    #[test_log::test]
    fn test_find_instance_wildcard(
        instance1 in 1u16..=0xFFFEu16,
        instance2 in 1u16..=0xFFFEu16,
        version1 in 1u8..=0xFEu8,
        version2 in 1u8..=0xFEu8,
    ) {
        // Ensure versions are different so we can distinguish them
        proptest::prop_assume!(version1 != version2);

        let mut sim = turmoil::Builder::new().build();

        let v1 = version1;
        let v2 = version2;
        let i1 = instance1;
        let i2 = instance2;

        sim.host("host", move || async move {
            let runtime = crate::helpers::start_turmoil_runtime("host").await;

            let mut offering1 = runtime
                .offer(TEST_SERVICE_ID, InstanceId::Id(i1)).version(v1, 0)
                .start()
                .await
                .unwrap();

            let mut offering2 = runtime
                .offer(TEST_SERVICE_ID, InstanceId::Id(i2)).version(v2, 0)
                .start()
                .await
                .unwrap();

            loop {
                tokio::select! {
                    Some(event) = offering1.next() => {
                        match event {
                            ServiceEvent::Subscribe { .. } => {
                                tracing::info!("Handled Subscribe for instance {} version {}", i1, v1);
                            }
                            _ => {}
                        }
                    }
                    Some(event) = offering2.next() => {
                        match event {
                            ServiceEvent::Subscribe { .. } => {
                                tracing::info!("Handled Subscribe for instance {} version {}", i2, v2);
                            }
                            _ => {}
                        }
                    }
                }
            }
        });

        sim.client("client", async move {
            tokio::time::sleep(Duration::from_millis(100)).await;

            let runtime = crate::helpers::start_turmoil_runtime("client").await;

            // Find by major version only (instance wildcard)
            let _proxy_v1 = runtime
                .find(TEST_SERVICE_ID).major_version(v1)
                .await
                .expect("Service with version1 available");

            let _proxy_v2 = runtime
                .find(TEST_SERVICE_ID).major_version(v2)
                .await
                .expect("Service with version2 available");

            Ok(())
        });

        sim.run().unwrap();
    }
}

proptest::proptest! {
    /// Property: Client can find services by specific instance ID with version wildcard.
    /// Two services are offered with different instance IDs and major versions,
    /// and the client finds them using the specific instance ID (any version).
    #[cfg(feature = "slow-tests")]
    #[test_log::test]
    fn test_find_version_wildcard(
        instance1 in 1u16..=0xFFFEu16,
        instance2 in 1u16..=0xFFFEu16,
        version1 in 1u8..=0xFEu8,
        version2 in 1u8..=0xFEu8,
    ) {
        // Ensure instances are different so we can distinguish them
        proptest::prop_assume!(instance1 != instance2);

        let mut sim = turmoil::Builder::new().build();

        let v1 = version1;
        let v2 = version2;
        let i1 = instance1;
        let i2 = instance2;

        sim.host("host", move || async move {
            let runtime = crate::helpers::start_turmoil_runtime("host").await;

            let mut offering1 = runtime
                .offer(TEST_SERVICE_ID, InstanceId::Id(i1)).version(v1, 0)
                .start()
                .await
                .unwrap();

            let mut offering2 = runtime
                .offer(TEST_SERVICE_ID, InstanceId::Id(i2)).version(v2, 0)
                .start()
                .await
                .unwrap();

            loop {
                tokio::select! {
                    Some(event) = offering1.next() => {
                        match event {
                            ServiceEvent::Subscribe { .. } => {
                                tracing::info!("Handled Subscribe for instance {} version {}", i1, v1);
                            }
                            _ => {}
                        }
                    }
                    Some(event) = offering2.next() => {
                        match event {
                            ServiceEvent::Subscribe { .. } => {
                                tracing::info!("Handled Subscribe for instance {} version {}", i2, v2);
                            }
                            _ => {}
                        }
                    }
                }
            }
        });

        sim.client("client", async move {
            tokio::time::sleep(Duration::from_millis(100)).await;

            let runtime = crate::helpers::start_turmoil_runtime("client").await;

            // Find by instance ID only (version wildcard via default)
            let _proxy_i1 = runtime
                .find(TEST_SERVICE_ID)
                .instance(InstanceId::Id(i1))
                .await
                .expect("Service with instance1 available");

            let _proxy_i2 = runtime
                .find(TEST_SERVICE_ID)
                .instance(InstanceId::Id(i2))
                .await
                .expect("Service with instance2 available");

            Ok(())
        });

        sim.run().unwrap();
    }
}

#[test_log::test]
fn test_find_two_versions_late() {
    let mut sim = turmoil::Builder::new().build();

    sim.host("host", || async {
        let runtime = crate::helpers::start_turmoil_runtime("host").await;

        // TODO make sure that the first round of FINDS has already happened by then
        // requires FindSchedule config in client
        tokio::time::sleep(Duration::from_secs(3)).await;

        let mut offering1 = runtime
            .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
            .version(1, TEST_SERVICE_VERSION.1)
            .start()
            .await
            .unwrap();

        let mut offering2 = runtime
            .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
            .version(2, TEST_SERVICE_NEW_VERSION.1)
            .start()
            .await
            .unwrap();

        loop {
            tokio::select! {
                Some(event) = offering1.next() => {
                    match event {
                        ServiceEvent::Subscribe { .. } => {
                            tracing::info!("Handled expected Subscribe for TestService v1");
                        }
                        _ => {}
                    }
                }
                Some(event) = offering2.next() => {
                    match event {
                        ServiceEvent::Subscribe { .. } => {
                            tracing::info!("Handled expected Subscribe for TestServiceNew v2");
                        }
                        _ => {}
                    }
                }
            }
        }
    });

    sim.client("client", async {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let proxy_v1 = runtime
            .find(TEST_SERVICE_ID)
            .major_version(1)
            .instance(InstanceId::Id(0x0001));

        let proxy_v2 = runtime
            .find(TEST_SERVICE_ID)
            .major_version(2)
            .instance(InstanceId::Id(0x0001));

        let (found_1, found_2) = tokio::join!(proxy_v1, proxy_v2,);

        found_1.expect("Service v1 available");
        found_2.expect("Service v2 available");

        Ok(())
    });

    sim.run().unwrap();
}

#[test_log::test]
fn test_two_concurrent_versions() {
    let mut sim = turmoil::Builder::new().build();

    sim.host("host", || async {
        let runtime = crate::helpers::start_turmoil_runtime("host").await;

        let mut offering1 = runtime
            .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001)).version(TEST_SERVICE_VERSION.0, TEST_SERVICE_VERSION.1)
            .udp()
            .start()
            .await
            .unwrap();

        let mut offering2 = runtime
            .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001)).version(TEST_SERVICE_NEW_VERSION.0, TEST_SERVICE_NEW_VERSION.1)
            .udp()
            .start()
            .await
            .unwrap();

        loop {
            tokio::select! {
                Some(event) = offering1.next() => {
                    match event {
                        ServiceEvent::Call { method, payload, responder, .. } => {
                            let mut response = vec![method.value() as u8];
                            response.extend_from_slice(&payload);
                            responder.reply(&response).unwrap();
                            tracing::info!("Handled expected call for TestService v1");
                        }
                        ServiceEvent::FireForget { method, .. } => {
                            panic!("Unexpected FireForget for TestService v1: method={:?}", method);
                        }
                        _ => {}
                    }
                }
                Some(event) = offering2.next() => {
                    match event {
                        ServiceEvent::Call { method, .. } => {
                            panic!("Unexpected Call for TestServiceNew v2: method={:?}", method);
                        }
                        ServiceEvent::FireForget { method, .. } => {
                            tracing::info!("Handled expected FireForget for TestServiceNew v2: method={:?}", method);
                        }
                        _ => {}
                    }
                }
            }
        }
    });

    sim.client("client", async {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let proxy_v1 = runtime
            .find(TEST_SERVICE_ID)
            .major_version(1)
            .instance(InstanceId::Id(0x0001));
        let proxy_v1 = tokio::time::timeout(Duration::from_secs(5), proxy_v1)
            .await
            .expect("Discovery timeout")
            .expect("Service v1 available");

        let proxy_v2 = runtime
            .find(TEST_SERVICE_ID)
            .major_version(2)
            .instance(InstanceId::Id(0x0001));
        let proxy_v2 = tokio::time::timeout(Duration::from_secs(5), proxy_v2)
            .await
            .expect("Discovery timeout")
            .expect("Service v2 available");

        // Call method on v1
        let method = MethodId::new(0x0042).unwrap();
        let payload = b"hello v1";
        let response = tokio::time::timeout(Duration::from_secs(5), proxy_v1.call(method, payload))
            .await
            .expect("Timeout waiting for response")
            .expect("Call should succeed");

        assert_eq!(response.payload[0], 0x42);
        assert_eq!(&response.payload[1..], b"hello v1");

        // Fire-and-forget on v2
        let method_ff = MethodId::new(0x0050).unwrap();
        proxy_v2
            .fire_and_forget(method_ff, b"hello v2")
            .await
            .unwrap();

        Ok(())
    });

    sim.run().unwrap();
}

// ============================================================================
// TEST HELPERS
// ============================================================================

/// Parse a SOME/IP-SD message from raw bytes
fn parse_sd_message(data: &[u8]) -> Option<(SomeIpHeader, SdMessage)> {
    if data.len() < 16 {
        return None;
    }

    let header = SomeIpHeader {
        service_id: u16::from_be_bytes([data[0], data[1]]),
        method_id: u16::from_be_bytes([data[2], data[3]]),
    };

    // Verify SD message (service=0xFFFF, method=0x8100)
    if header.service_id != 0xFFFF || header.method_id != 0x8100 {
        return None;
    }

    let sd_payload = &data[16..];
    if sd_payload.len() < 12 {
        return None;
    }

    let flags = sd_payload[0];
    let entries_len =
        u32::from_be_bytes([sd_payload[4], sd_payload[5], sd_payload[6], sd_payload[7]]) as usize;

    if sd_payload.len() < 8 + entries_len {
        return None;
    }

    let entries_data = &sd_payload[8..8 + entries_len];
    let mut entries = Vec::new();

    let mut offset = 0;
    while offset + 16 <= entries_data.len() {
        let entry = &entries_data[offset..offset + 16];
        entries.push(SdEntry {
            entry_type: entry[0].into(),
            service_id: u16::from_be_bytes([entry[4], entry[5]]),
            instance_id: u16::from_be_bytes([entry[6], entry[7]]),
            major_version: entry[8],
            eventgroup_id: u16::from_be_bytes([entry[14], entry[15]]),
        });
        offset += 16;
    }

    // Parse options array
    let options_offset = 8 + entries_len;
    let options = if sd_payload.len() > options_offset + 4 {
        let _options_len = u32::from_be_bytes([
            sd_payload[options_offset],
            sd_payload[options_offset + 1],
            sd_payload[options_offset + 2],
            sd_payload[options_offset + 3],
        ]) as usize;
        Vec::new() // Simplified: don't parse options
    } else {
        Vec::new()
    };

    Some((
        header,
        SdMessage {
            flags,
            entries,
            options,
        },
    ))
}

/// Simplified SOME/IP header for test parsing
#[derive(Debug)]
struct SomeIpHeader {
    service_id: u16,
    method_id: u16,
}

/// Simplified SD message for test parsing
#[derive(Debug)]
struct SdMessage {
    #[allow(dead_code)]
    flags: u8,
    entries: Vec<SdEntry>,
    #[allow(dead_code)]
    options: Vec<SdOption>,
}

/// Simplified SD entry for test parsing
#[derive(Debug)]
struct SdEntry {
    entry_type: SdEntryType,
    service_id: u16,
    instance_id: u16,
    major_version: u8,
    eventgroup_id: u16,
}

/// SD entry types
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(u8)]
enum SdEntryType {
    FindService = 0x00,
    OfferService = 0x01,
    SubscribeEventgroup = 0x06,
    SubscribeEventgroupAck = 0x07,
    Unknown = 0xFF,
}

impl From<u8> for SdEntryType {
    fn from(v: u8) -> Self {
        match v {
            0x00 => SdEntryType::FindService,
            0x01 => SdEntryType::OfferService,
            0x06 => SdEntryType::SubscribeEventgroup,
            0x07 => SdEntryType::SubscribeEventgroupAck,
            _ => SdEntryType::Unknown,
        }
    }
}

/// Placeholder for SD options
#[derive(Debug)]
struct SdOption;

/// Test that duplicate event IDs are detected and rejected
#[test_log::test]
fn test_duplicate_event_id_rejected() {
    let mut sim = turmoil::Builder::new().build();

    sim.client("server", async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        let offering = runtime
            .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
            .version(TEST_SERVICE_VERSION.0, TEST_SERVICE_VERSION.1)
            .udp()
            .start()
            .await
            .unwrap();

        let eventgroup = EventgroupId::new(0x0001).unwrap();
        let event_id = EventId::new(0x8001).unwrap();

        // Create first event handle - should succeed
        let _event1 = offering
            .event(event_id)
            .eventgroup(eventgroup)
            .create()
            .await
            .unwrap();

        // Try to create a second event handle with the same event ID - should fail
        let result = offering
            .event(event_id)
            .eventgroup(eventgroup)
            .create()
            .await;

        assert!(
            result.is_err(),
            "Expected duplicate event ID to be rejected"
        );
        let err = result.unwrap_err();
        assert!(
            matches!(err, recentip::Error::Config(_)),
            "Expected Config error, got: {:?}",
            err
        );

        // Verify error message contains relevant information
        let err_msg = format!("{:?}", err);
        assert!(
            err_msg.contains("already registered"),
            "Error should mention 'already registered', got: {}",
            err_msg
        );
        assert!(
            err_msg.contains("0x8001"),
            "Error should include event ID 0x8001, got: {}",
            err_msg
        );

        Ok(())
    });

    sim.run().unwrap();
}

/// Test that different event IDs can be registered for the same service
#[test_log::test]
fn test_unique_event_ids_accepted() {
    let mut sim = turmoil::Builder::new().build();

    sim.client("server", async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        let offering = runtime
            .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
            .version(TEST_SERVICE_VERSION.0, TEST_SERVICE_VERSION.1)
            .udp()
            .start()
            .await
            .unwrap();

        let eventgroup = EventgroupId::new(0x0001).unwrap();

        // Create multiple event handles with different event IDs - all should succeed
        let _event1 = offering
            .event(EventId::new(0x8001).unwrap())
            .eventgroup(eventgroup)
            .create()
            .await
            .unwrap();
        let _event2 = offering
            .event(EventId::new(0x8002).unwrap())
            .eventgroup(eventgroup)
            .create()
            .await
            .unwrap();
        let _event3 = offering
            .event(EventId::new(0x8003).unwrap())
            .eventgroup(eventgroup)
            .create()
            .await
            .unwrap();

        Ok(())
    });

    sim.run().unwrap();
}

/// Test that the same event ID can be used in different service instances
#[test_log::test]
fn test_same_event_id_different_services() {
    let mut sim = turmoil::Builder::new().build();

    sim.client("server", async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        let event_id = EventId::new(0x8001).unwrap();
        let eventgroup = EventgroupId::new(0x0001).unwrap();

        // Same event ID in different service IDs - should succeed
        let offering1 = runtime
            .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
            .version(1, 0)
            .udp()
            .start()
            .await
            .unwrap();
        let _event1 = offering1
            .event(event_id)
            .eventgroup(eventgroup)
            .create()
            .await
            .unwrap();

        let offering2 = runtime
            .offer(ANOTHER_SERVICE_ID, InstanceId::Id(0x0001))
            .version(1, 0)
            .udp()
            .start()
            .await
            .unwrap();
        let _event2 = offering2
            .event(event_id)
            .eventgroup(eventgroup)
            .create()
            .await
            .unwrap();

        // Same event ID in different instances - should succeed
        let offering3 = runtime
            .offer(TEST_SERVICE_ID, InstanceId::Id(0x0002))
            .version(1, 0)
            .udp()
            .start()
            .await
            .unwrap();
        let _event3 = offering3
            .event(event_id)
            .eventgroup(eventgroup)
            .create()
            .await
            .unwrap();

        // Same event ID in different major versions - should succeed
        let offering4 = runtime
            .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
            .version(2, 0)
            .udp()
            .start()
            .await
            .unwrap();
        let _event4 = offering4
            .event(event_id)
            .eventgroup(eventgroup)
            .create()
            .await
            .unwrap();

        Ok(())
    });

    sim.run().unwrap();
}

/// Test creating a static proxy without service discovery
#[test_log::test]
fn test_static_proxy_creation() {
    use recentip::handle::OfferedService;

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(5))
        .build();

    // Server offers a service at a known endpoint
    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        let mut offering = runtime
            .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
            .version(1, 0)
            .udp_port(30501)
            .start()
            .await
            .unwrap();

        // Handle one request
        if let Some(ServiceEvent::Call {
            method, responder, ..
        }) = offering.next().await
        {
            assert_eq!(method, MethodId::new(0x0001).unwrap());
            responder.reply(b"response").unwrap();
        }

        Ok(())
    });

    // Client connects directly without service discovery
    sim.client("client", async {
        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let server_ip = turmoil::lookup("server");
        let endpoint = format!("{}:30501", server_ip).parse().unwrap();

        // Create static proxy - no service discovery involved
        let proxy = OfferedService::new(
            &runtime,
            ServiceId::new(TEST_SERVICE_ID).unwrap(),
            InstanceId::Id(0x0001),
            1, // major_version
            OfferedEndpoints::UdpOnly(endpoint),
            SocketAddrV4::new(*endpoint.ip(), 30490),
        );

        // Use the proxy like any other
        let response = proxy
            .call(MethodId::new(0x0001).unwrap(), b"request")
            .await
            .unwrap();
        assert_eq!(&*response.payload, b"response");

        Ok(())
    });

    sim.run().unwrap();
}

/// Test that is_offer_alive() returns true after discovery
#[test_log::test]
fn test_is_offer_alive_after_discovery() {
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(10))
        .build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        let _offering = runtime
            .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
            .version(1, 0)
            .udp()
            .start()
            .await
            .unwrap();

        // Keep offering throughout the test
        tokio::time::sleep(Duration::from_secs(8)).await;

        Ok(())
    });

    sim.client("client", async {
        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        // Find the service
        let proxy = runtime.find(TEST_SERVICE_ID).await.unwrap();

        // Service should be alive right after discovery
        assert!(
            proxy.is_offer_alive(),
            "Service should be alive immediately after discovery"
        );

        // Still alive after some time (within TTL)
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(
            proxy.is_offer_alive(),
            "Service should still be alive after 1s"
        );

        Ok(())
    });

    sim.run().unwrap();
}

/// Test that is_offer_alive() returns false before discovery
#[test_log::test]
fn test_is_offer_alive_before_discovery() {
    use recentip::handle::OfferedService;

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(5))
        .build();

    sim.client("client", async {
        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        // Create a static proxy to a non-existent service
        let endpoint = "192.168.1.100:30501".parse().unwrap();
        let proxy = OfferedService::new(
            &runtime,
            ServiceId::new(TEST_SERVICE_ID).unwrap(),
            InstanceId::Id(0x0001),
            1,
            OfferedEndpoints::UdpOnly(endpoint),
            SocketAddrV4::new(*endpoint.ip(), 30490),
        );

        // Service has never been discovered, should not be alive
        assert!(
            !proxy.is_offer_alive(),
            "Service should not be alive when never discovered"
        );

        Ok(())
    });

    sim.run().unwrap();
}

/// Test that is_offer_alive() returns false after TTL expires
#[test_log::test]
fn test_is_offer_alive_ttl_expiration() {
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    let server_stopped = Arc::new(AtomicBool::new(false));
    let server_stopped_clone = Arc::clone(&server_stopped);

    sim.host("server", move || {
        let server_stopped = Arc::clone(&server_stopped_clone);
        async move {
            let runtime = crate::helpers::turmoil_builder("server")
                .offer_ttl(3) // Short TTL for testing (3 seconds)
                .start_turmoil()
                .await
                .unwrap();

            let offering = runtime
                .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
                .version(1, 0)
                .udp()
                .start()
                .await
                .unwrap();

            // Offer for a short time
            tokio::time::sleep(Duration::from_secs(2)).await;

            // Stop offering - drop the offering handle
            drop(offering);
            server_stopped.store(true, std::sync::atomic::Ordering::SeqCst);

            // Wait for TTL to expire
            tokio::time::sleep(Duration::from_secs(10)).await;

            Ok(())
        }
    });

    sim.client("client", async move {
        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        // Find the service while it's being offered
        let proxy = runtime.find(TEST_SERVICE_ID).await.unwrap();

        // Should be alive initially
        assert!(
            proxy.is_offer_alive(),
            "Service should be alive after discovery"
        );

        // Wait for server to stop and TTL to expire
        // TTL is 3s, wait 5s to be sure
        tokio::time::sleep(Duration::from_secs(5)).await;

        // Verify server has stopped
        assert!(
            server_stopped.load(std::sync::atomic::Ordering::SeqCst),
            "Server should have stopped offering"
        );

        // Service should no longer be alive (TTL expired)
        assert!(
            !proxy.is_offer_alive(),
            "Service should not be alive after TTL expiration"
        );

        Ok(())
    });

    sim.run().unwrap();
}

/// Test that is_offer_alive() detects TTL expiry gap when offers are refreshed
/// less often than their TTL.
/// Uses a static proxy (no Find requests) to observe the gap between TTL expiry
/// and the next offer. A raw wire-level server is needed because the runtime
/// refuses `cyclic_offer_delay >= offer_ttl`: it sends offers with TTL=5s at
/// t~0.5s and t~10.5s, leaving a 5-second window where the service appears dead.
#[test_log::test]
fn test_is_offer_alive_ttl_cleanup() {
    use recentip::handle::OfferedService;

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(20))
        .build();

    sim.host("server", || async {
        let my_ip: std::net::Ipv4Addr = turmoil::lookup("server").to_string().parse().unwrap();
        let sd_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30490").await?;
        let sd_multicast: std::net::SocketAddr = "239.255.0.1:30490".parse().unwrap();
        let mut wire_server = helpers::WireServer::new();

        // Offer with TTL 5s, refreshed only every 10s (cyclic delay exceeds TTL)
        for _ in 0..2 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let offer = wire_server.build_offer(TEST_SERVICE_ID, 0x0001, 1, 0, my_ip, 30491, 5);
            sd_socket.send_to(&offer, sd_multicast).await?;
            tokio::time::sleep(Duration::from_millis(9_500)).await;
        }

        Ok(())
    });

    sim.client("client", async {
        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        // Wait for initial offer to be sent by server
        tokio::time::sleep(Duration::from_secs(1)).await;

        let server_ip = turmoil::lookup("server");
        let endpoint = format!("{}:30491", server_ip).parse().unwrap();

        // Create STATIC proxy (no Find requests, no unicast offer responses)
        let proxy = OfferedService::new(
            &runtime,
            ServiceId::new(TEST_SERVICE_ID).unwrap(),
            InstanceId::Id(0x0001),
            1,
            OfferedEndpoints::UdpOnly(endpoint),
            SocketAddrV4::new(*endpoint.ip(), 30490),
        );

        // Wait for SD to discover the service (from multicast offer)
        tokio::time::sleep(Duration::from_secs(1)).await;

        // Should be alive after initial discovery (t~2s, offer was at t~0.5s)
        assert!(
            proxy.is_offer_alive(),
            "Service should be alive after initial multicast offer"
        );

        // Wait past TTL expiry but before next cyclic offer
        // Initial offer at t~0.5s, TTL expires at t~5.5s, next offer at t~10.5s
        // Wait until t~7s to be safely in the gap
        tokio::time::sleep(Duration::from_secs(5)).await;

        // Service should NOT be alive in the gap (t~7s)
        assert!(
            !proxy.is_offer_alive(),
            "Service should not be alive in gap between TTL expiry (5s) and next cyclic offer (10s)"
        );

        // Wait for next cyclic offer (wait until t~12s)
        tokio::time::sleep(Duration::from_secs(5)).await;

        // Service should be alive again after cyclic refresh (t~12s, offer was at t~10.5s)
        assert!(
            proxy.is_offer_alive(),
            "Service should be alive again after cyclic offer refresh"
        );

        Ok(())
    });

    sim.run().unwrap();
}

/// A `find()` issued after the discovered offer's TTL expired, but before the
/// periodic cycle purges the stale entry, must not resolve to the expired
/// service. It must send a FindService and resolve with the fresh (unicast)
/// offer the server sends in response.
///
/// A raw wire-level server is needed because the runtime refuses
/// `cyclic_offer_delay >= offer_ttl`: it answers every FindService with a
/// TTL=2s offer and never re-offers cyclically, so the discovered entry goes
/// stale inside the test window.
#[test_log::test]
fn test_find_after_ttl_expiry_does_not_resolve_to_stale_offer() {
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(20))
        .build();

    sim.host("server", || async {
        let my_ip: std::net::Ipv4Addr = turmoil::lookup("server").to_string().parse().unwrap();
        let sd_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30490").await?;
        sd_socket.join_multicast_v4("239.255.0.1".parse().unwrap(), "0.0.0.0".parse().unwrap())?;
        let mut wire_server = helpers::WireServer::new();
        let mut buf = [0u8; 1500];

        loop {
            let (len, from) = sd_socket.recv_from(&mut buf).await?;
            let Some((_header, sd_msg)) = parse_sd_message(&buf[..len]) else {
                continue;
            };
            let finds_us = sd_msg.entries.iter().any(|entry| {
                entry.entry_type == SdEntryType::FindService && entry.service_id == TEST_SERVICE_ID
            });
            if finds_us {
                let offer = wire_server.build_offer(TEST_SERVICE_ID, 0x0001, 1, 0, my_ip, 30491, 2);
                sd_socket.send_to(&offer, from).await?;
            }
        }
    });

    sim.client("client", async {
        // Client purges expired discoveries only once per cyclic_offer_delay (10 s)
        let runtime = crate::helpers::turmoil_builder("client")
            .cyclic_offer_delay(10_000)
            .start_turmoil()
            .await
            .unwrap();

        let proxy = runtime.find(TEST_SERVICE_ID).await.unwrap();
        assert!(proxy.is_offer_alive());
        drop(proxy);

        // Past the 2 s TTL, before the client's periodic purge at t=10 s
        tokio::time::sleep(Duration::from_secs(5)).await;

        let proxy = tokio::time::timeout(Duration::from_secs(3), runtime.find(TEST_SERVICE_ID))
            .await
            .expect("find should resolve via a fresh offer")
            .unwrap();
        assert!(
            proxy.is_offer_alive(),
            "find must not resolve to a discovered service whose TTL already expired"
        );

        Ok(())
    });

    sim.run().unwrap();
}

/// Test that static proxy can check if service is alive via SD
#[test_log::test]
fn test_is_offer_alive_static_proxy_with_sd() {
    use recentip::handle::OfferedService;

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(10))
        .build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        let _offering = runtime
            .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
            .version(1, 0)
            .udp_port(30501)
            .start()
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_secs(8)).await;

        Ok(())
    });

    sim.client("client", async {
        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let server_ip = turmoil::lookup("server");
        let endpoint = format!("{}:30501", server_ip).parse().unwrap();

        // Create static proxy (bypasses SD for creation)
        let proxy = OfferedService::new(
            &runtime,
            ServiceId::new(TEST_SERVICE_ID).unwrap(),
            InstanceId::Id(0x0001),
            1,
            OfferedEndpoints::UdpOnly(endpoint),
            SocketAddrV4::new(*endpoint.ip(), 30490),
        );

        // Initially not alive (not yet in discovered map)
        assert!(
            !proxy.is_offer_alive(),
            "Static proxy should not show alive before SD discovers it"
        );

        // Wait for SD to discover the service
        tokio::time::sleep(Duration::from_secs(2)).await;

        // Now should be alive (SD has discovered it)
        assert!(
            proxy.is_offer_alive(),
            "Static proxy should show alive after SD discovers the service"
        );

        Ok(())
    });

    sim.run().unwrap();
}

/// Test that discovered_services() returns correct discovered services
#[test_log::test]
fn test_discovered_services() {
    let mut sim = turmoil::Builder::new().build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        let _offering = runtime
            .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
            .version(1, 0)
            .udp()
            .start()
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_secs(15)).await;
        Ok(())
    });

    sim.client("client", async {
        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        // Initially no services discovered
        let discovered = runtime.discovered_services();
        assert_eq!(
            discovered.len(),
            0,
            "Should start with no discovered services"
        );

        // Start discovery
        let _proxy = runtime
            .find(TEST_SERVICE_ID)
            .major_version(1)
            .await
            .unwrap();

        // Wait for discovery
        tokio::time::sleep(Duration::from_secs(2)).await;

        // Now should have one discovered service
        let discovered = runtime.discovered_services();
        assert_eq!(discovered.len(), 1, "Should have discovered one service");

        let service = &discovered[0];
        assert_eq!(
            service.service_id(),
            ServiceId::new(TEST_SERVICE_ID).unwrap()
        );
        assert_eq!(service.instance_id(), InstanceId::Id(0x0001));
        assert_eq!(service.major_version(), 1);
        assert_eq!(*service.endpoint().unwrap().ip(), turmoil::lookup("server"));

        use recentip::config::Transport;
        assert_eq!(service.transport().unwrap(), Transport::Udp);

        // The service should be alive
        assert!(service.is_offer_alive(), "Service should be alive");

        // Wait for TTL to approach expiry but service still offering
        tokio::time::sleep(Duration::from_secs(4)).await;

        // Should still be discovered
        let discovered = runtime.discovered_services();
        assert_eq!(
            discovered.len(),
            1,
            "Service should still be discovered while being offered"
        );

        Ok(())
    });

    sim.run().unwrap();
}

/// `SomeIp::shutdown()` must release the client RPC socket. A process that
/// restarts its runtime would otherwise leak one UDP socket (and the task
/// serving it) per lifecycle. The client does not expose its RPC endpoint, so
/// the server records it from the incoming call.
#[test_log::test]
fn test_shutdown_releases_client_rpc_socket() {
    let mut sim = turmoil::Builder::new().build();

    let client_rpc_addr: Arc<Mutex<Option<SocketAddrV4>>> = Arc::new(Mutex::new(None));
    let recorded = Arc::clone(&client_rpc_addr);

    sim.host("server", move || {
        let recorded = Arc::clone(&recorded);
        async move {
            let runtime = crate::helpers::start_turmoil_runtime("server").await;
            let mut offering = runtime
                .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
                .version(TEST_SERVICE_VERSION.0, TEST_SERVICE_VERSION.1)
                .udp()
                .start()
                .await
                .unwrap();

            while let Some(event) = offering.next().await {
                if let ServiceEvent::Call {
                    client, responder, ..
                } = event
                {
                    *recorded.lock().unwrap() = Some(client.address);
                    responder.reply(b"pong").unwrap();
                }
            }
            Ok(())
        }
    });

    sim.client("client", async move {
        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let proxy = runtime.find(TEST_SERVICE_ID).await.unwrap();
        let response = proxy
            .call(MethodId::new(0x0001).unwrap(), b"ping")
            .await
            .unwrap();
        assert_eq!(&*response.payload, b"pong");
        drop(proxy);

        let recorded_addr = *client_rpc_addr.lock().unwrap();
        let rpc_addr = recorded_addr.expect("server should have recorded the caller address");

        runtime.shutdown().await;
        tokio::time::sleep(Duration::from_secs(1)).await;

        // turmoil only binds the wildcard address; the port is what conflicts.
        let rebind_addr = SocketAddrV4::new(std::net::Ipv4Addr::UNSPECIFIED, rpc_addr.port());
        let rebind = turmoil::net::UdpSocket::bind(rebind_addr).await;
        assert!(
            rebind.is_ok(),
            "client RPC socket {rpc_addr} still bound after shutdown: {:?}",
            rebind.err()
        );
        Ok(())
    });

    sim.run().unwrap();
}

/// Fire-and-forget calls queued before `shutdown()` must still reach the wire,
/// even while datagrams keep arriving on the client RPC socket. The runtime is
/// gone by then, so forwarding those datagrams fails; that must not end the
/// socket task before it has sent everything still queued for it.
#[test_log::test]
fn test_shutdown_sends_queued_fire_and_forget_under_inbound_traffic() {
    const MESSAGES: usize = 20;

    let mut sim = turmoil::Builder::new().build();

    let client_rpc_addr: Arc<Mutex<Option<SocketAddrV4>>> = Arc::new(Mutex::new(None));
    let received = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let recorded = Arc::clone(&client_rpc_addr);
    let counter = Arc::clone(&received);
    sim.host("server", move || {
        let recorded = Arc::clone(&recorded);
        let counter = Arc::clone(&counter);
        async move {
            let runtime = crate::helpers::start_turmoil_runtime("server").await;
            let mut offering = runtime
                .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
                .version(TEST_SERVICE_VERSION.0, TEST_SERVICE_VERSION.1)
                .udp()
                .start()
                .await
                .unwrap();

            while let Some(event) = offering.next().await {
                match event {
                    ServiceEvent::Call {
                        client, responder, ..
                    } => {
                        *recorded.lock().unwrap() = Some(client.address);
                        responder.reply(b"pong").unwrap();
                    }
                    ServiceEvent::FireForget { .. } => {
                        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    _ => {}
                }
            }
            Ok(())
        }
    });

    // Keeps datagrams arriving on the client RPC socket through shutdown.
    let target = Arc::clone(&client_rpc_addr);
    sim.host("flooder", move || {
        let target = Arc::clone(&target);
        async move {
            let socket = turmoil::net::UdpSocket::bind("0.0.0.0:0").await?;
            loop {
                let addr = *target.lock().unwrap();
                if let Some(addr) = addr {
                    for _ in 0..50 {
                        socket.send_to(&[0u8; 16], addr).await?;
                    }
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
    });

    let delivered = Arc::clone(&received);
    sim.client("client", async move {
        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let proxy = runtime.find(TEST_SERVICE_ID).await.unwrap();
        let response = proxy
            .call(MethodId::new(0x0001).unwrap(), b"ping")
            .await
            .unwrap();
        assert_eq!(&*response.payload, b"pong");
        // Let the inbound flood start.
        tokio::time::sleep(Duration::from_millis(10)).await;

        for _ in 0..MESSAGES {
            proxy
                .fire_and_forget(MethodId::new(0x0002).unwrap(), b"fnf")
                .await
                .unwrap();
        }
        drop(proxy);
        runtime.shutdown().await;
        tokio::time::sleep(Duration::from_secs(1)).await;

        let count = delivered.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            count, MESSAGES,
            "fire-and-forget calls accepted before shutdown were lost"
        );
        Ok(())
    });

    sim.run().unwrap();
}

/// A TTL of 0 means "stop" on the wire (StopOffer / StopSubscribe), and a
/// cyclic offer delay of 0 floods the SD multicast group. TTLs above the
/// 24-bit wire maximum cannot be encoded, and a cyclic offer delay that is
/// not strictly shorter than the offer TTL lets every offer expire before
/// it is refreshed. The builder must reject these values instead of starting
/// a runtime that can never be (reliably) discovered / subscribed to.
#[test_log::test]
fn test_start_rejects_invalid_sd_timing() {
    use recentip::config::{MulticastAddress, UnicastAddress};
    type Builder = recentip::SomeIpBuilder<UnicastAddress, MulticastAddress>;
    type Configure = fn(Builder) -> Builder;
    const TOO_LARGE_TTL: u32 = 0xFF_FFFF + 1;
    let cases: [(&str, Configure); 10] = [
        ("offer_ttl", |b| b.offer_ttl(0)),
        ("find_ttl", |b| b.find_ttl(0)),
        ("subscribe_ttl", |b| b.subscribe_ttl(0)),
        ("cyclic_offer_delay", |b| b.cyclic_offer_delay(0)),
        ("offer_ttl", |b| b.offer_ttl(TOO_LARGE_TTL)),
        ("find_ttl", |b| b.find_ttl(TOO_LARGE_TTL)),
        ("subscribe_ttl", |b| b.subscribe_ttl(u32::MAX)),
        ("cyclic_offer_delay", |b| {
            b.offer_ttl(1).cyclic_offer_delay(1000)
        }),
        ("cyclic_offer_delay", |b| {
            b.offer_ttl(3).cyclic_offer_delay(5000)
        }),
        // Delay equal to the default offer_ttl (3600 s): offers expire exactly
        // when they would be refreshed.
        ("cyclic_offer_delay", |b| b.cyclic_offer_delay(3_600_000)),
    ];

    for (field, configure) in cases {
        let mut sim = turmoil::Builder::new()
            .simulation_duration(Duration::from_secs(5))
            .build();

        sim.client("node", async move {
            let builder = crate::helpers::turmoil_builder("node");
            let result = configure(builder).start_turmoil().await;

            match result {
                Err(recentip::Error::Config(e)) => assert!(
                    e.message.contains(field),
                    "Config error should name {field}, got: {}",
                    e.message
                ),
                Err(e) => panic!("{field}: expected Config error, got: {e:?}"),
                Ok(_) => panic!("{field}: start() must reject the value, but succeeded"),
            }
            Ok(())
        });

        sim.run().unwrap();
    }
}

/// Boundary values that satisfy the SD timing invariants must still start:
/// the 24-bit maximum TTL (`SD_TTL_INFINITE`, "until next reboot"), a cyclic
/// offer delay just below the offer TTL, and a cyclic offer delay not below
/// the TTL when offers never expire.
#[test_log::test]
fn test_start_accepts_boundary_sd_timing() {
    use recentip::config::{MulticastAddress, SD_TTL_INFINITE, UnicastAddress};
    type Builder = recentip::SomeIpBuilder<UnicastAddress, MulticastAddress>;
    type Configure = fn(Builder) -> Builder;
    let cases: [(&str, Configure); 3] = [
        ("delay just below offer_ttl", |b| {
            b.offer_ttl(1).cyclic_offer_delay(999)
        }),
        ("all TTLs at 24-bit maximum", |b| {
            b.offer_ttl(SD_TTL_INFINITE)
                .find_ttl(SD_TTL_INFINITE)
                .subscribe_ttl(SD_TTL_INFINITE)
        }),
        ("infinite offer_ttl with delay equal to it", |b| {
            b.offer_ttl(SD_TTL_INFINITE)
                .cyclic_offer_delay(u64::from(SD_TTL_INFINITE) * 1000)
        }),
    ];

    for (case, configure) in cases {
        let mut sim = turmoil::Builder::new()
            .simulation_duration(Duration::from_secs(5))
            .build();

        sim.client("node", async move {
            let builder = crate::helpers::turmoil_builder("node");
            if let Err(e) = configure(builder).start_turmoil().await {
                panic!("{case}: start() must accept the configuration, got: {e:?}");
            }
            Ok(())
        });

        sim.run().unwrap();
    }
}

/// Dropping a `ServiceOffering` while publishers keep the bounded command
/// channel saturated with `notify()` calls must still stop the offer: the
/// StopOffer reaches the network while the runtime is alive, not only at
/// runtime shutdown.
#[test_log::test]
fn drop_offering_under_saturated_command_channel_stops_offer() {
    const PUBLISHERS: usize = 128;
    const NOTIFIES_PER_PUBLISHER: usize = 50;

    let unavailable_seen = Arc::new(AtomicBool::new(false));
    let unavailable_clone = Arc::clone(&unavailable_seen);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", || async {
        // Let the monitor start first so it sees the offer lifecycle.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        let offering = runtime
            .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
            .version(TEST_SERVICE_VERSION.0, TEST_SERVICE_VERSION.1)
            .udp()
            .start()
            .await
            .unwrap();
        let event = offering
            .event(EventId::new(0x8001).unwrap())
            .eventgroup(EventgroupId::new(0x01).unwrap())
            .create()
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_millis(500)).await;

        // Flood the command channel: far more concurrently looping notify()
        // publishers than its capacity, so it is full when the offering drops.
        let publishers: Vec<_> = (0..PUBLISHERS)
            .map(|_| {
                let event = event.clone();
                tokio::spawn(async move {
                    for _ in 0..NOTIFIES_PER_PUBLISHER {
                        event.notify(b"payload").await?;
                    }
                    Ok::<_, recentip::Error>(())
                })
            })
            .collect();
        tokio::task::yield_now().await;

        drop(offering);

        for publisher in publishers {
            publisher.await.unwrap().unwrap();
        }
        // Keep the runtime alive well past the monitor's observation window so
        // the shutdown-time StopOffer cannot satisfy the assertion.
        tokio::time::sleep(Duration::from_secs(5)).await;
        Ok(())
    });

    sim.client("monitor", async move {
        let runtime = crate::helpers::start_turmoil_runtime("monitor").await;
        let mut sd_events = runtime.monitor_sd().await.unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(200), sd_events.recv()).await {
                Ok(Some(recentip::SdEvent::ServiceUnavailable {
                    service_id: TEST_SERVICE_ID,
                    instance_id: 0x0001,
                })) => {
                    unavailable_clone.store(true, std::sync::atomic::Ordering::SeqCst);
                    break;
                }
                Ok(Some(_)) | Err(_) => {}
                Ok(None) => break,
            }
        }
        Ok(())
    });

    sim.run().unwrap();

    assert!(
        unavailable_seen.load(std::sync::atomic::Ordering::SeqCst),
        "StopOffer must be observed on the network after dropping the offering"
    );
}

/// `SomeIp::shutdown` must stop the runtime even while handles that keep the
/// command channel open are still alive: every offer is withdrawn with a
/// StopOffer by the time `shutdown()` returns.
#[test_log::test]
fn shutdown_withdraws_offers_of_still_held_offerings() {
    let unavailable_seen = Arc::new(AtomicBool::new(false));
    let unavailable_clone = Arc::clone(&unavailable_seen);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", || async {
        // Let the monitor start first so it sees the offer lifecycle.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        let offering = runtime
            .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
            .version(TEST_SERVICE_VERSION.0, TEST_SERVICE_VERSION.1)
            .udp()
            .start()
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_millis(500)).await;
        runtime.shutdown().await;

        // The offering outlives the monitor's observation window, so only the
        // shutdown itself can produce the StopOffer.
        tokio::time::sleep(Duration::from_secs(5)).await;
        drop(offering);
        Ok(())
    });

    sim.client("monitor", async move {
        let runtime = crate::helpers::start_turmoil_runtime("monitor").await;
        let mut sd_events = runtime.monitor_sd().await.unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(200), sd_events.recv()).await {
                Ok(Some(recentip::SdEvent::ServiceUnavailable {
                    service_id: TEST_SERVICE_ID,
                    instance_id: 0x0001,
                })) => {
                    unavailable_clone.store(true, std::sync::atomic::Ordering::SeqCst);
                    break;
                }
                Ok(Some(_)) | Err(_) => {}
                Ok(None) => break,
            }
        }
        Ok(())
    });

    sim.run().unwrap();

    assert!(
        unavailable_seen.load(std::sync::atomic::Ordering::SeqCst),
        "shutdown() must send StopOffer even while the ServiceOffering is still held"
    );
}
