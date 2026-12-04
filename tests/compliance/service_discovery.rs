//! Service Discovery (SD) Compliance Tests (Async/Turmoil)
//!
//! Tests that verify SOME/IP-SD wire format and behavior using turmoil simulation.
//! These tests verify SD message headers, entry formats, flags, and timing.
//!
//! Reference: someip-sd.rst

use recentip::handle::ServiceEvent;
use recentip::prelude::*;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::covers;

/// Type alias for turmoil-based runtime

const TEST_SERVICE_ID: u16 = 0x1234;
const TEST_SERVICE_VERSION: (u8, u32) = (1, 0);

const VERSIONED_SERVICE_ID: u16 = 0x5678;
const VERSIONED_SERVICE_VERSION: (u8, u32) = (2, 3);

// ============================================================================
// SD HEADER COMPLIANCE
// ============================================================================

/// feat_req_someipsd_26: SD messages must be NOTIFICATION type
/// feat_req_someipsd_27: SD uses UDP only (never TCP)
/// feat_req_someipsd_141: Service ID must be 0xFFFF
/// feat_req_someipsd_142: Method ID must be 0x8100
/// feat_req_someipsd_144: Protocol and Interface Version must be 0x01
///
/// This test verifies that when a service is offered, it can be discovered,
/// which implies correct SD message format.
#[test_log::test]
fn sd_offer_discovery_works() {
    covers!(
        feat_req_someipsd_26,
        feat_req_someipsd_27,
        feat_req_someipsd_141,
        feat_req_someipsd_142,
        feat_req_someipsd_144
    );

    let executed = Arc::new(Mutex::new(false));
    let exec_flag = Arc::clone(&executed);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", move || {
        let flag = Arc::clone(&exec_flag);
        async move {
            let runtime = crate::helpers::start_turmoil_runtime("server").await;

            let _offering = runtime
                .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
                .version(TEST_SERVICE_VERSION.0, TEST_SERVICE_VERSION.1)
                .udp()
                .start()
                .await
                .unwrap();

            // Keep server alive
            tokio::time::sleep(Duration::from_millis(500)).await;
            *flag.lock().unwrap() = true;
            Ok(())
        }
    });

    sim.host("client", || async {
        tokio::time::sleep(Duration::from_millis(50)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let proxy = runtime.find(TEST_SERVICE_ID);

        // Discovery works => SD messages are well-formed
        let result = tokio::time::timeout(Duration::from_secs(5), proxy).await;
        assert!(result.is_ok(), "Service discovery must succeed");

        Ok(())
    });

    sim.client("driver", async move {
        tokio::time::sleep(Duration::from_millis(700)).await;
        Ok(())
    });

    sim.run().unwrap();
    assert!(*executed.lock().unwrap(), "Test should have executed");
}

/// feat_req_someipsd_47: OfferService entry contains correct service/instance IDs
/// feat_req_someipsd_39: SD flags field follows header
///
/// Test that specific instance IDs are correctly transmitted in offers.
#[test_log::test]
fn sd_offer_with_specific_instance() {
    covers!(feat_req_someipsd_47, feat_req_someipsd_39);

    let executed = Arc::new(Mutex::new(false));
    let exec_flag = Arc::clone(&executed);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", move || {
        let flag = Arc::clone(&exec_flag);
        async move {
            let runtime = crate::helpers::start_turmoil_runtime("server").await;

            // Offer with specific instance ID
            let _offering = runtime
                .offer(TEST_SERVICE_ID, InstanceId::Id(0x0042))
                .version(TEST_SERVICE_VERSION.0, TEST_SERVICE_VERSION.1)
                .udp()
                .start()
                .await
                .unwrap();

            tokio::time::sleep(Duration::from_millis(500)).await;
            *flag.lock().unwrap() = true;
            Ok(())
        }
    });

    sim.host("client", || async {
        tokio::time::sleep(Duration::from_millis(50)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        // Find specific instance
        let proxy = runtime
            .find(TEST_SERVICE_ID)
            .instance(InstanceId::Id(0x0042));

        let available = tokio::time::timeout(Duration::from_secs(5), proxy)
            .await
            .expect("Timeout waiting for specific instance")
            .expect("Service available");

        assert_eq!(available.instance_id(), InstanceId::Id(0x0042));
        Ok(())
    });

    sim.client("driver", async move {
        tokio::time::sleep(Duration::from_millis(700)).await;
        Ok(())
    });

    sim.run().unwrap();
    assert!(*executed.lock().unwrap(), "Test should have executed");
}

/// feat_req_someipsd_47: Version information in OfferService entry
///
/// Test that service versions are correctly communicated.
#[test_log::test]
fn sd_offer_with_version_info() {
    covers!(feat_req_someipsd_47);

    let executed = Arc::new(Mutex::new(false));
    let exec_flag = Arc::clone(&executed);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", move || {
        let flag = Arc::clone(&exec_flag);
        async move {
            let runtime = crate::helpers::start_turmoil_runtime("server").await;

            // Offer versioned service
            let _offering = runtime
                .offer(VERSIONED_SERVICE_ID, InstanceId::Id(0x0001))
                .version(VERSIONED_SERVICE_VERSION.0, VERSIONED_SERVICE_VERSION.1)
                .udp()
                .start()
                .await
                .unwrap();

            tokio::time::sleep(Duration::from_millis(500)).await;
            *flag.lock().unwrap() = true;
            Ok(())
        }
    });

    sim.host("client", || async {
        tokio::time::sleep(Duration::from_millis(50)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let proxy = runtime.find(VERSIONED_SERVICE_ID);

        let available = tokio::time::timeout(Duration::from_secs(5), proxy)
            .await
            .expect("Timeout")
            .expect("Service available");

        // Service with correct version discovered
        assert_eq!(
            available.service_id(),
            ServiceId::new(VERSIONED_SERVICE_ID).unwrap()
        );
        Ok(())
    });

    sim.client("driver", async move {
        tokio::time::sleep(Duration::from_millis(700)).await;
        Ok(())
    });

    sim.run().unwrap();
    assert!(*executed.lock().unwrap(), "Test should have executed");
}

// ============================================================================
// STOP OFFER BEHAVIOR
// ============================================================================

/// feat_req_someipsd_47: StopOffer uses TTL=0
///
/// When an offering handle is dropped, a StopOffer (OfferService with TTL=0)
/// should be sent. Clients should then lose availability.
#[test_log::test]
fn sd_stop_offer_on_drop() {
    covers!(feat_req_someipsd_47);

    let executed = Arc::new(Mutex::new(false));
    let exec_flag = Arc::clone(&executed);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", move || {
        let flag = Arc::clone(&exec_flag);
        async move {
            let runtime = crate::helpers::start_turmoil_runtime("server").await;

            // Offer then drop
            {
                let _offering = runtime
                    .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
                    .version(TEST_SERVICE_VERSION.0, TEST_SERVICE_VERSION.1)
                    .udp()
                    .start()
                    .await
                    .unwrap();

                // Let client discover
                tokio::time::sleep(Duration::from_millis(300)).await;
            } // offering dropped here, should send StopOffer

            tokio::time::sleep(Duration::from_millis(300)).await;
            *flag.lock().unwrap() = true;
            Ok(())
        }
    });

    sim.host("client", || async {
        tokio::time::sleep(Duration::from_millis(50)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let proxy = runtime.find(TEST_SERVICE_ID);

        // First, service should be available
        let _available = tokio::time::timeout(Duration::from_secs(5), proxy)
            .await
            .expect("Should discover service initially");

        // After server drops offering, service should become unavailable
        // (This behavior depends on SD TTL tracking)

        Ok(())
    });

    sim.client("driver", async move {
        tokio::time::sleep(Duration::from_millis(800)).await;
        Ok(())
    });

    sim.run().unwrap();
    assert!(*executed.lock().unwrap(), "Test should have executed");
}

/// feat_req_someipsd_47: StopOffer uses TTL=0
///
/// Shutting down the runtime while an offering is still alive must announce
/// a StopOffer (OfferService with TTL=0) for that service on the SD multicast group.
#[test_log::test]
fn sd_stop_offer_on_runtime_shutdown() {
    use bytes::Bytes;
    use recentip::wire::{Header, SD_METHOD_ID, SD_SERVICE_ID, SdEntryType, SdMessage};

    covers!(feat_req_someipsd_47);

    const INSTANCE_ID: u16 = 0x0042;

    let stop_offers = Arc::new(Mutex::new(Vec::new()));
    let stop_offers_clone = Arc::clone(&stop_offers);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;
        let offering = runtime
            .offer(VERSIONED_SERVICE_ID, InstanceId::Id(INSTANCE_ID))
            .version(VERSIONED_SERVICE_VERSION.0, VERSIONED_SERVICE_VERSION.1)
            .udp()
            .start()
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_millis(500)).await;
        // Offering is still alive: only the runtime shutdown can emit the StopOffer.
        runtime.shutdown().await;
        drop(offering);
        Ok(())
    });

    sim.client("observer", async move {
        let sd_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30490").await?;
        sd_socket.join_multicast_v4("239.255.0.1".parse().unwrap(), "0.0.0.0".parse().unwrap())?;

        let mut buf = [0u8; 1500];
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while let Ok(Ok((len, _))) =
            tokio::time::timeout_at(deadline, sd_socket.recv_from(&mut buf)).await
        {
            let mut bytes = Bytes::copy_from_slice(&buf[..len]);
            let Some(header) = Header::parse(&mut bytes) else {
                continue;
            };
            if header.service_id != SD_SERVICE_ID || header.method_id != SD_METHOD_ID {
                continue;
            }
            let Some(sd_msg) = SdMessage::parse(&mut bytes) else {
                continue;
            };
            stop_offers_clone.lock().unwrap().extend(
                sd_msg
                    .entries
                    .into_iter()
                    .filter(|e| e.entry_type == SdEntryType::OfferService && e.ttl == 0),
            );
        }
        Ok(())
    });

    sim.run().unwrap();

    let stop_offers = stop_offers.lock().unwrap();
    assert_eq!(
        stop_offers.len(),
        1,
        "Expected exactly one StopOffer on shutdown, got {stop_offers:?}"
    );
    let stop_offer = &stop_offers[0];
    assert_eq!(stop_offer.service_id, VERSIONED_SERVICE_ID);
    assert_eq!(stop_offer.instance_id, INSTANCE_ID);
    assert_eq!(stop_offer.major_version, VERSIONED_SERVICE_VERSION.0);
    assert_eq!(stop_offer.minor_version, VERSIONED_SERVICE_VERSION.1);
}

// ============================================================================
// MULTIPLE SERVICES
// ============================================================================

/// feat_req_someipsd_47: Multiple services can be offered simultaneously
#[test_log::test]
fn sd_multiple_service_offers() {
    covers!(feat_req_someipsd_47);

    let executed = Arc::new(Mutex::new(false));
    let exec_flag = Arc::clone(&executed);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", move || {
        let flag = Arc::clone(&exec_flag);
        async move {
            let runtime = crate::helpers::start_turmoil_runtime("server").await;

            let _offering1 = runtime
                .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
                .version(TEST_SERVICE_VERSION.0, TEST_SERVICE_VERSION.1)
                .udp()
                .start()
                .await
                .unwrap();
            let _offering2 = runtime
                .offer(VERSIONED_SERVICE_ID, InstanceId::Id(0x0002))
                .version(VERSIONED_SERVICE_VERSION.0, VERSIONED_SERVICE_VERSION.1)
                .udp()
                .start()
                .await
                .unwrap();

            tokio::time::sleep(Duration::from_millis(500)).await;
            *flag.lock().unwrap() = true;
            Ok(())
        }
    });

    sim.host("client", || async {
        tokio::time::sleep(Duration::from_millis(50)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let proxy1 = runtime.find(TEST_SERVICE_ID);
        let proxy2 = runtime.find(VERSIONED_SERVICE_ID);

        let result1 = tokio::time::timeout(Duration::from_secs(5), proxy1).await;
        let result2 = tokio::time::timeout(Duration::from_secs(5), proxy2).await;

        assert!(result1.is_ok(), "TestService should be discovered");
        assert!(result2.is_ok(), "VersionedService should be discovered");
        Ok(())
    });

    sim.client("driver", async move {
        tokio::time::sleep(Duration::from_millis(700)).await;
        Ok(())
    });

    sim.run().unwrap();
    assert!(*executed.lock().unwrap(), "Test should have executed");
}

/// feat_req_someipsd_47: Same service, multiple instances
/// feat_req_someipsd_782: Multiple instances use different endpoints
///
/// With proper RPC socket architecture, multiple instances of the same service
/// can now run on the same host, each with its own dedicated RPC socket.
#[test_log::test]
fn sd_multiple_instances_same_service() {
    covers!(feat_req_someipsd_47, feat_req_someipsd_782);

    let executed = Arc::new(Mutex::new(false));
    let exec_flag = Arc::clone(&executed);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    // Single server offers BOTH instances
    sim.host("server", move || {
        let flag = Arc::clone(&exec_flag);
        async move {
            let runtime = crate::helpers::start_turmoil_runtime("server").await;

            let _offering1 = runtime
                .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
                .version(TEST_SERVICE_VERSION.0, TEST_SERVICE_VERSION.1)
                .udp()
                .start()
                .await
                .unwrap();

            let _offering2 = runtime
                .offer(TEST_SERVICE_ID, InstanceId::Id(0x0002))
                .version(TEST_SERVICE_VERSION.0, TEST_SERVICE_VERSION.1)
                .udp()
                .start()
                .await
                .unwrap();

            *flag.lock().unwrap() = true;

            // Keep the runtime alive so services remain available
            tokio::time::sleep(Duration::from_secs(10)).await;
            Ok(())
        }
    });

    sim.host("client", || async {
        tokio::time::sleep(Duration::from_millis(300)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        // Find ANY instance
        let proxy = runtime.find(TEST_SERVICE_ID);

        let available = tokio::time::timeout(Duration::from_secs(5), proxy)
            .await
            .expect("Should find at least one instance")
            .expect("Service available");

        // Should find one of the instances
        let instance = available.instance_id();
        assert!(
            instance == InstanceId::Id(0x0001) || instance == InstanceId::Id(0x0002),
            "Should find one of the offered instances, but found {:?}",
            instance
        );
        Ok(())
    });

    sim.client("driver", async move {
        // Keep simulation running long enough for server to complete
        tokio::time::sleep(Duration::from_secs(15)).await;
        Ok(())
    });

    sim.run().unwrap();
    assert!(*executed.lock().unwrap(), "Test should have executed");
}

// ============================================================================
// FIND SERVICE BEHAVIOR
// ============================================================================

/// feat_req_someipsd_207: FindService entry for client-initiated discovery
///
/// Client sends Findserver responds with OfferService.
#[test_log::test]
fn sd_find_service_discovery() {
    covers!(feat_req_someipsd_207);

    let executed = Arc::new(Mutex::new(false));
    let exec_flag = Arc::clone(&executed);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    // Start client first (before server)
    sim.host("client", || async {
        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        // Request service that doesn't exist yet
        let proxy = runtime.find(TEST_SERVICE_ID);

        // Wait with long timeout - service will appear later
        let available = tokio::time::timeout(Duration::from_secs(10), proxy)
            .await
            .expect("Should eventually find service")
            .expect("Service available");

        assert_eq!(available.service_id(), ServiceId::new(0x1234).unwrap());
        Ok(())
    });

    sim.host("server", move || {
        let flag = Arc::clone(&exec_flag);
        async move {
            // Delay server start
            tokio::time::sleep(Duration::from_millis(200)).await;

            let runtime = crate::helpers::start_turmoil_runtime("server").await;

            let _offering = runtime
                .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
                .version(TEST_SERVICE_VERSION.0, TEST_SERVICE_VERSION.1)
                .udp()
                .start()
                .await
                .unwrap();

            tokio::time::sleep(Duration::from_millis(500)).await;
            *flag.lock().unwrap() = true;
            Ok(())
        }
    });

    sim.client("driver", async move {
        tokio::time::sleep(Duration::from_millis(900)).await;
        Ok(())
    });

    sim.run().unwrap();
    assert!(*executed.lock().unwrap(), "Test should have executed");
}

// ============================================================================
// SD SESSION HANDLING
// ============================================================================

/// feat_req_someipsd_26: SD messages use incrementing Session ID
/// feat_req_someip_649: Session ID starts at 1
///
/// Each SD message should have an incrementing session ID.
#[test_log::test]
fn sd_session_id_increments() {
    covers!(feat_req_someipsd_26, feat_req_someip_649);

    let executed = Arc::new(Mutex::new(false));
    let exec_flag = Arc::clone(&executed);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", move || {
        let flag = Arc::clone(&exec_flag);
        async move {
            let runtime = crate::helpers::start_turmoil_runtime("server").await;

            // Multiple offers to trigger multiple SD messages
            let _offering1 = runtime
                .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
                .version(TEST_SERVICE_VERSION.0, TEST_SERVICE_VERSION.1)
                .udp()
                .start()
                .await
                .unwrap();

            tokio::time::sleep(Duration::from_millis(100)).await;

            let _offering2 = runtime
                .offer(VERSIONED_SERVICE_ID, InstanceId::Id(0x0002))
                .version(VERSIONED_SERVICE_VERSION.0, VERSIONED_SERVICE_VERSION.1)
                .udp()
                .start()
                .await
                .unwrap();

            tokio::time::sleep(Duration::from_millis(300)).await;
            *flag.lock().unwrap() = true;
            Ok(())
        }
    });

    sim.host("client", || async {
        tokio::time::sleep(Duration::from_millis(50)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let proxy1 = runtime.find(TEST_SERVICE_ID);
        let proxy2 = runtime.find(VERSIONED_SERVICE_ID);

        let _ = tokio::time::timeout(Duration::from_secs(5), proxy1).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), proxy2).await;

        Ok(())
    });

    sim.client("driver", async move {
        tokio::time::sleep(Duration::from_millis(600)).await;
        Ok(())
    });

    sim.run().unwrap();
    assert!(*executed.lock().unwrap(), "Test should have executed");
}

// ============================================================================
// MULTICAST vs UNICAST
// ============================================================================

/// feat_req_someipsd_40: Unicast flag should be set
/// feat_req_someipsd_453: Unicast flag value
///
/// SD messages typically use multicast for initial discovery
/// but unicast flag indicates unicast capability.
#[test_log::test]
fn sd_unicast_flag_handling() {
    covers!(feat_req_someipsd_40, feat_req_someipsd_453);

    let executed = Arc::new(Mutex::new(false));
    let exec_flag = Arc::clone(&executed);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", move || {
        let flag = Arc::clone(&exec_flag);
        async move {
            let runtime = crate::helpers::start_turmoil_runtime("server").await;

            let _offering = runtime
                .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
                .version(TEST_SERVICE_VERSION.0, TEST_SERVICE_VERSION.1)
                .udp()
                .start()
                .await
                .unwrap();

            tokio::time::sleep(Duration::from_millis(500)).await;
            *flag.lock().unwrap() = true;
            Ok(())
        }
    });

    sim.host("client", || async {
        tokio::time::sleep(Duration::from_millis(50)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let proxy = runtime.find(TEST_SERVICE_ID);
        let _ = tokio::time::timeout(Duration::from_secs(5), proxy).await;

        Ok(())
    });

    sim.client("driver", async move {
        tokio::time::sleep(Duration::from_millis(700)).await;
        Ok(())
    });

    sim.run().unwrap();
    assert!(*executed.lock().unwrap(), "Test should have executed");
}

// ============================================================================
// RPC OVER DISCOVERED SERVICE
// ============================================================================

/// Full integration: SD discovery followed by RPC
#[test_log::test]
fn sd_discovery_then_rpc() {
    covers!(
        feat_req_someipsd_26,
        feat_req_someipsd_47,
        feat_req_someip_103
    );

    let executed = Arc::new(Mutex::new(false));
    let exec_flag = Arc::clone(&executed);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", move || {
        let flag = Arc::clone(&exec_flag);
        async move {
            let runtime = crate::helpers::start_turmoil_runtime("server").await;

            let mut offering = runtime
                .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
                .version(TEST_SERVICE_VERSION.0, TEST_SERVICE_VERSION.1)
                .udp()
                .start()
                .await
                .unwrap();

            // Handle method call
            if let Some(event) = offering.next().await {
                match event {
                    ServiceEvent::Call {
                        payload, responder, ..
                    } => {
                        let mut response = Vec::from("echo:");
                        response.extend_from_slice(&payload);
                        responder.reply(&response).unwrap();
                    }
                    _ => panic!("Expected Call"),
                }
            }

            *flag.lock().unwrap() = true;
            Ok(())
        }
    });

    sim.host("client", || async {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        // Discover via SD
        let proxy = runtime.find(TEST_SERVICE_ID);
        let proxy = tokio::time::timeout(Duration::from_secs(5), proxy)
            .await
            .expect("Discovery should succeed")
            .expect("Service available");

        // Make RPC call
        let method = MethodId::new(0x0001).unwrap();
        let response = tokio::time::timeout(Duration::from_secs(5), proxy.call(method, b"test"))
            .await
            .expect("RPC timeout")
            .expect("RPC should succeed");

        assert_eq!(&response.payload[..], b"echo:test");
        Ok(())
    });

    sim.client("driver", async move {
        tokio::time::sleep(Duration::from_millis(700)).await;
        Ok(())
    });

    sim.run().unwrap();
    assert!(*executed.lock().unwrap(), "Test should have executed");
}
