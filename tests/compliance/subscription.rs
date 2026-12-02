//! Subscription and Eventgroup Compliance Tests (Async/Turmoil)
//!
//! Tests the publish/subscribe (Pub/Sub) behavior per SOME/IP-SD specification.
//!
//! Reference: someip-sd.rst (Eventgroup entries and subscription handling)

use recentip::handle::ServiceEvent;
use recentip::prelude::*;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::helpers::configure_tracing;
use crate::wire_format::helpers::{
    ParsedSdOption, SD_METHOD_ID, SD_SERVICE_ID, SdEntryType, SdOfferBuilder,
    SdSubscribeAckBuilder, SomeIpPacketBuilder, parse_sd_packet,
};

use crate::covers;

/// Type alias for turmoil-based runtime

const EVENT_SERVICE_ID: u16 = 0x1234;
const EVENT_SERVICE_VERSION: (u8, u32) = (1, 0);

// ============================================================================
// SUBSCRIPTION FLOW
// ============================================================================

/// feat_req_someipsd_576: Subscribe entry type (0x06)
/// feat_req_someipsd_109: Eventgroup Entry is 16 bytes
///
/// Client can subscribe to an eventgroup and receive events.
#[test_log::test]
fn subscribe_and_receive_events() {
    covers!(feat_req_someipsd_576, feat_req_someipsd_109);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    let executed = Arc::new(Mutex::new(false));
    let exec_flag = Arc::clone(&executed);

    sim.host("server", move || {
        let flag = Arc::clone(&exec_flag);
        async move {
            let runtime = crate::helpers::start_turmoil_runtime("server").await;

            let offering = runtime
                .offer(EVENT_SERVICE_ID, InstanceId::Id(0x0001))
                .version(EVENT_SERVICE_VERSION.0, EVENT_SERVICE_VERSION.1)
                .udp()
                .start()
                .await
                .unwrap();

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

            event_handle.notify(b"event1").await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            event_handle.notify(b"event2").await.unwrap();

            tokio::time::sleep(Duration::from_millis(500)).await;
            *flag.lock().unwrap() = true;
            Ok(())
        }
    });

    sim.host("client", || async {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let proxy = crate::helpers::discover(runtime.find(EVENT_SERVICE_ID)).await;

        // Subscribe to eventgroup
        let eventgroup = EventgroupId::new(0x0001).unwrap();
        let mut subscription =
            tokio::time::timeout(Duration::from_secs(5), proxy.subscribe(eventgroup))
                .await
                .expect("Subscribe timeout")
                .expect("Subscribe should succeed");

        // Receive first event
        let event1 = tokio::time::timeout(Duration::from_secs(5), subscription.next())
            .await
            .expect("Event1 timeout");
        assert!(event1.is_some());
        assert_eq!(event1.unwrap().payload.as_ref(), b"event1");

        // Receive second event
        let event2 = tokio::time::timeout(Duration::from_secs(5), subscription.next())
            .await
            .expect("Event2 timeout");
        assert!(event2.is_some());
        assert_eq!(event2.unwrap().payload.as_ref(), b"event2");

        Ok(())
    });

    sim.client("driver", async move {
        tokio::time::sleep(Duration::from_millis(2000)).await;
        Ok(())
    });

    sim.run().unwrap();
    assert!(*executed.lock().unwrap(), "Test should have executed");
}

/// feat_req_someipsd_576: SubscribeAck entry type (0x07)
///
/// Server must acknowledge subscriptions with SubscribeAck.
#[test_log::test]
fn subscribe_receives_ack() {
    covers!(feat_req_someipsd_576);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    let executed = Arc::new(Mutex::new(false));
    let exec_flag = Arc::clone(&executed);

    sim.host("server", move || {
        let flag = Arc::clone(&exec_flag);
        async move {
            let runtime = crate::helpers::start_turmoil_runtime("server").await;

            let _offering = runtime
                .offer(EVENT_SERVICE_ID, InstanceId::Id(0x0001))
                .version(EVENT_SERVICE_VERSION.0, EVENT_SERVICE_VERSION.1)
                .udp()
                .start()
                .await
                .unwrap();

            tokio::time::sleep(Duration::from_millis(1000)).await;
            *flag.lock().unwrap() = true;
            Ok(())
        }
    });

    sim.host("client", || async {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let proxy = crate::helpers::discover(runtime.find(EVENT_SERVICE_ID)).await;

        let eventgroup = EventgroupId::new(0x0001).unwrap();

        // Subscribe should succeed (implying SubscribeAck was received)
        let result = tokio::time::timeout(Duration::from_secs(5), proxy.subscribe(eventgroup))
            .await
            .expect("Subscribe timeout");

        assert!(result.is_ok(), "Subscription should be acknowledged");

        Ok(())
    });

    sim.client("driver", async move {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        Ok(())
    });

    sim.run().unwrap();
    assert!(*executed.lock().unwrap(), "Test should have executed");
}

/// feat_req_someipsd_178: StopSubscribe uses TTL=0
///
/// When subscription handle is dropped, StopSubscribe should be sent.
#[test_log::test]
fn unsubscribe_on_drop() {
    covers!(feat_req_someipsd_178);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    let executed = Arc::new(Mutex::new(false));
    let exec_flag = Arc::clone(&executed);

    sim.host("server", move || {
        let flag = Arc::clone(&exec_flag);
        async move {
            let runtime = crate::helpers::start_turmoil_runtime("server").await;

            let offering = runtime
                .offer(EVENT_SERVICE_ID, InstanceId::Id(0x0001))
                .version(EVENT_SERVICE_VERSION.0, EVENT_SERVICE_VERSION.1)
                .udp()
                .start()
                .await
                .unwrap();

            // Wait for subscribe
            tokio::time::sleep(Duration::from_millis(500)).await;

            let eventgroup = EventgroupId::new(0x0001).unwrap();
            let event_id = EventId::new(0x8001).unwrap();

            let event_handle = offering
                .event(event_id)
                .eventgroup(eventgroup)
                .create()
                .await
                .unwrap();

            // Send an event - should be delivered
            event_handle.notify(b"before_unsub").await.unwrap();

            // Wait for unsubscribe
            tokio::time::sleep(Duration::from_millis(500)).await;

            // Send another event - should NOT be delivered (client unsubscribed)
            // (We can't directly test this without packet inspection, but the flow is verified)
            let _ = event_handle.notify(b"after_unsub").await;

            tokio::time::sleep(Duration::from_millis(200)).await;
            *flag.lock().unwrap() = true;
            Ok(())
        }
    });

    sim.host("client", || async {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let proxy = crate::helpers::discover(runtime.find(EVENT_SERVICE_ID)).await;

        let eventgroup = EventgroupId::new(0x0001).unwrap();

        {
            let mut subscription =
                tokio::time::timeout(Duration::from_secs(5), proxy.subscribe(eventgroup))
                    .await
                    .expect("Subscribe timeout")
                    .expect("Subscribe should succeed");

            // Receive the first event
            let event = tokio::time::timeout(Duration::from_secs(5), subscription.next())
                .await
                .expect("Event timeout");
            assert!(event.is_some());
            assert_eq!(event.unwrap().payload.as_ref(), b"before_unsub");

            // subscription dropped here - triggers StopSubscribe
        }

        // Brief wait
        tokio::time::sleep(Duration::from_millis(100)).await;

        Ok(())
    });

    sim.client("driver", async move {
        tokio::time::sleep(Duration::from_millis(2000)).await;
        Ok(())
    });

    sim.run().unwrap();
    assert!(*executed.lock().unwrap(), "Test should have executed");
}

// ============================================================================
// MULTIPLE EVENTGROUPS
// ============================================================================

/// feat_req_someipsd_109: Multiple eventgroups can be subscribed
#[test_log::test]
fn subscribe_multiple_eventgroups() {
    covers!(feat_req_someipsd_109);
    subscribe_multiple_eventgroups_over(Transport::Udp);
}

/// TCP variant: Multiple eventgroups can be subscribed over TCP
#[test_log::test]
fn subscribe_multiple_eventgroups_tcp() {
    covers!(feat_req_someipsd_109);
    subscribe_multiple_eventgroups_over(Transport::Tcp);
}

fn subscribe_multiple_eventgroups_over(transport: Transport) {
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    let executed = Arc::new(Mutex::new(false));
    let exec_flag = Arc::clone(&executed);

    let flag = Arc::clone(&exec_flag);
    sim.client("server", async move {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        let offer = runtime
            .offer(EVENT_SERVICE_ID, InstanceId::Id(0x0001))
            .version(EVENT_SERVICE_VERSION.0, EVENT_SERVICE_VERSION.1);
        let offering = match transport {
            Transport::Udp => offer.udp(),
            Transport::Tcp => offer.tcp(),
        }
        .start()
        .await
        .unwrap();

        tokio::time::sleep(Duration::from_millis(1000)).await;

        // Send to different eventgroups with different event IDs
        let eg1 = EventgroupId::new(0x0001).unwrap();
        let eg2 = EventgroupId::new(0x0002).unwrap();
        let event_id1 = EventId::new(0x8001).unwrap();
        let event_id2 = EventId::new(0x8002).unwrap();
        let event_handle1 = offering
            .event(event_id1)
            .eventgroup(eg1)
            .create()
            .await
            .unwrap();
        let event_handle2 = offering
            .event(event_id2)
            .eventgroup(eg2)
            .create()
            .await
            .unwrap();

        event_handle1.notify(b"group1_event").await.unwrap();
        event_handle2.notify(b"group2_event").await.unwrap();

        tokio::time::sleep(Duration::from_millis(500)).await;
        *flag.lock().unwrap() = true;
        Ok(())
    });

    sim.client("client", async {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let proxy = crate::helpers::discover(runtime.find(EVENT_SERVICE_ID)).await;

        // Subscribe to both eventgroups
        let eg1 = EventgroupId::new(0x0001).unwrap();
        let eg2 = EventgroupId::new(0x0002).unwrap();

        let mut sub1 = tokio::time::timeout(Duration::from_secs(5), proxy.subscribe(eg1))
            .await
            .expect("Sub1 timeout")
            .expect("Sub1 should succeed");

        let mut sub2 = tokio::time::timeout(Duration::from_secs(5), proxy.subscribe(eg2))
            .await
            .expect("Sub2 timeout")
            .expect("Sub2 should succeed");

        // Receive from both subscriptions. Each subscription receives only events
        // for its eventgroup (proper isolation per SOME/IP spec): UDP uses
        // per-subscription sockets, TCP a separate connection (conn_key) per eventgroup.
        let event1 = tokio::time::timeout(Duration::from_secs(5), sub1.next())
            .await
            .expect("Event1 timeout");
        let event2 = tokio::time::timeout(Duration::from_secs(5), sub2.next())
            .await
            .expect("Event2 timeout");

        // Verify both events were received
        assert!(event1.is_some());
        assert!(event2.is_some());

        // Each subscription receives only its eventgroup's events
        assert_eq!(event1.unwrap().payload.as_ref(), b"group1_event");
        assert_eq!(event2.unwrap().payload.as_ref(), b"group2_event");

        Ok(())
    });

    sim.run().unwrap();
    assert!(*executed.lock().unwrap(), "Test should have executed");
}

// ============================================================================
// EVENT ID COMPLIANCE
// ============================================================================

/// feat_req_someip_101: Event IDs have high bit set (0x8000-0xFFFF)
#[test_log::test]
fn event_id_has_high_bit() {
    covers!(feat_req_someip_101);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    let executed = Arc::new(Mutex::new(false));
    let exec_flag = Arc::clone(&executed);

    sim.host("server", move || {
        let flag = Arc::clone(&exec_flag);
        async move {
            let runtime = crate::helpers::start_turmoil_runtime("server").await;

            let offering = runtime
                .offer(EVENT_SERVICE_ID, InstanceId::Id(0x0001))
                .version(EVENT_SERVICE_VERSION.0, EVENT_SERVICE_VERSION.1)
                .udp()
                .start()
                .await
                .unwrap();

            tokio::time::sleep(Duration::from_millis(500)).await;

            let eventgroup = EventgroupId::new(0x0001).unwrap();
            // Event ID with high bit set
            let event_id = EventId::new(0x8100).unwrap();
            let event_handle = offering
                .event(event_id)
                .eventgroup(eventgroup)
                .create()
                .await
                .unwrap();

            event_handle.notify(b"data").await.unwrap();

            tokio::time::sleep(Duration::from_millis(500)).await;
            *flag.lock().unwrap() = true;
            Ok(())
        }
    });

    sim.host("client", || async {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let proxy = crate::helpers::discover(runtime.find(EVENT_SERVICE_ID)).await;

        let eventgroup = EventgroupId::new(0x0001).unwrap();
        let mut subscription =
            tokio::time::timeout(Duration::from_secs(5), proxy.subscribe(eventgroup))
                .await
                .expect("Subscribe timeout")
                .expect("Subscribe should succeed");

        let event = tokio::time::timeout(Duration::from_secs(5), subscription.next())
            .await
            .expect("Event timeout");

        assert!(event.is_some());
        let event = event.unwrap();
        // Event ID should have high bit set
        assert!(event.event_id.value() >= 0x8000);
        assert_eq!(event.event_id.value(), 0x8100);

        Ok(())
    });

    sim.client("driver", async move {
        tokio::time::sleep(Duration::from_millis(2000)).await;
        Ok(())
    });

    sim.run().unwrap();
    assert!(*executed.lock().unwrap(), "Test should have executed");
}

// ============================================================================
// RPC AND EVENTS COMBINED
// ============================================================================

/// Services can handle both RPC calls and emit events
#[test_log::test]
fn mixed_rpc_and_events() {
    covers!(feat_req_someip_103, feat_req_someipsd_576);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    let executed = Arc::new(Mutex::new(false));
    let exec_flag = Arc::clone(&executed);

    sim.host("server", move || {
        let flag = Arc::clone(&exec_flag);
        async move {
            let runtime = crate::helpers::start_turmoil_runtime("server").await;

            let mut offering = runtime
                .offer(EVENT_SERVICE_ID, InstanceId::Id(0x0001))
                .version(EVENT_SERVICE_VERSION.0, EVENT_SERVICE_VERSION.1)
                .udp()
                .start()
                .await
                .unwrap();

            // Wait for subscription
            tokio::time::sleep(Duration::from_millis(500)).await;

            // Handle events - may receive Subscribe first, then Call
            let mut call_handled = false;
            for _ in 0..5 {
                if let Some(event) = tokio::time::timeout(Duration::from_secs(5), offering.next())
                    .await
                    .ok()
                    .flatten()
                {
                    match event {
                        ServiceEvent::Call { responder, .. } => {
                            responder.reply(b"response").unwrap();
                            call_handled = true;
                            break;
                        }
                        ServiceEvent::Subscribe { .. } => {
                            // Expected - subscription arrived, continue to wait for call
                        }
                        _ => {}
                    }
                }
            }
            assert!(call_handled, "Should have handled an RPC call");

            // Emit event after RPC
            let eventgroup = EventgroupId::new(0x0001).unwrap();
            let event_id = EventId::new(0x8001).unwrap();
            let event_handle = offering
                .event(event_id)
                .eventgroup(eventgroup)
                .create()
                .await
                .unwrap();
            event_handle.notify(b"post_rpc_event").await.unwrap();

            tokio::time::sleep(Duration::from_millis(500)).await;
            *flag.lock().unwrap() = true;
            Ok(())
        }
    });

    sim.host("client", || async {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let proxy = crate::helpers::discover(runtime.find(EVENT_SERVICE_ID)).await;

        // Subscribe to events
        let eventgroup = EventgroupId::new(0x0001).unwrap();
        let mut subscription =
            tokio::time::timeout(Duration::from_secs(5), proxy.subscribe(eventgroup))
                .await
                .expect("Subscribe timeout")
                .expect("Subscribe should succeed");

        // Make RPC call
        let method = MethodId::new(0x0001).unwrap();
        let response = tokio::time::timeout(Duration::from_secs(5), proxy.call(method, b"request"))
            .await
            .expect("RPC timeout")
            .expect("RPC should succeed");

        assert_eq!(response.payload.as_ref(), b"response");

        // Receive event
        let event = tokio::time::timeout(Duration::from_secs(5), subscription.next())
            .await
            .expect("Event timeout");
        assert!(event.is_some());
        assert_eq!(event.unwrap().payload.as_ref(), b"post_rpc_event");

        Ok(())
    });

    sim.client("driver", async move {
        tokio::time::sleep(Duration::from_millis(2000)).await;
        Ok(())
    });

    sim.run().unwrap();
    assert!(*executed.lock().unwrap(), "Test should have executed");
}

// ============================================================================
// MULTI-EVENTGROUP SUBSCRIPTION LIFECYCLE
// ============================================================================

/// Tests multi-eventgroup subscription lifecycle:
/// - Server offers one service with 4 eventgroups (EG1, EG2, EG3, EG4)
/// - Event1 belongs to EG1 and EG2
/// - Event2 belongs to EG3 and EG4
/// - Client subscribes to EG1+EG2 (sub1) and EG3+EG4 (sub2)
/// - Server sends Event1 and Event2
/// - Client drops sub1, server sees unsubscribe
/// - Client re-subscribes to EG1+EG2
/// - Server sends Event1 again
#[test]
fn multi_eventgroup_subscription_lifecycle() {
    covers!(feat_req_someipsd_109, feat_req_someipsd_433);

    configure_tracing();

    // Tracking
    let subscribe_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let unsubscribe_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let events_sub1 = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let events_sub2 = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));

    let subscribe_count_server = Arc::clone(&subscribe_count);
    let unsubscribe_count_server = Arc::clone(&unsubscribe_count);
    let events_sub1_client = Arc::clone(&events_sub1);
    let events_sub2_client = Arc::clone(&events_sub2);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    // Channels for synchronization
    let (phase1_tx, phase1_rx) = tokio::sync::oneshot::channel::<()>();
    let (phase2_tx, phase2_rx) = tokio::sync::oneshot::channel::<()>();
    let (phase3_tx, phase3_rx) = tokio::sync::oneshot::channel::<()>();
    let (phase4_tx, phase4_rx) = tokio::sync::oneshot::channel::<()>();

    let phase1_tx = Arc::new(Mutex::new(Some(phase1_tx)));
    let phase2_tx = Arc::new(Mutex::new(Some(phase2_tx)));
    let phase3_tx = Arc::new(Mutex::new(Some(phase3_tx)));
    let phase4_tx = Arc::new(Mutex::new(Some(phase4_tx)));

    sim.host("server", move || {
        let subscribe_count = Arc::clone(&subscribe_count_server);
        let unsubscribe_count = Arc::clone(&unsubscribe_count_server);
        let phase1_tx = Arc::clone(&phase1_tx);
        let phase2_tx = Arc::clone(&phase2_tx);
        let phase3_tx = Arc::clone(&phase3_tx);
        let phase4_tx = Arc::clone(&phase4_tx);

        async move {
            let runtime = tokio::time::timeout(
                Duration::from_secs(5),
                crate::helpers::turmoil_builder("server").start_turmoil(),
            )
            .await
            .expect("Timeout starting UDP server runtime")
            .unwrap();

            let mut offering = tokio::time::timeout(
                Duration::from_secs(5),
                runtime
                    .offer(EVENT_SERVICE_ID, InstanceId::Id(0x0001))
                    .version(EVENT_SERVICE_VERSION.0, EVENT_SERVICE_VERSION.1)
                    .udp()
                    .start(),
            )
            .await
            .expect("Timeout starting UDP offering")
            .unwrap();

            // Create eventgroups and events
            let eg1 = EventgroupId::new(0x0001).unwrap();
            let eg2 = EventgroupId::new(0x0002).unwrap();
            let eg3 = EventgroupId::new(0x0003).unwrap();
            let eg4 = EventgroupId::new(0x0004).unwrap();

            // Event1 belongs to EG1 and EG2
            let event1_handle = offering
                .event(EventId::new(0x8001).unwrap())
                .eventgroup(eg1)
                .eventgroup(eg2)
                .create()
                .await
                .unwrap();

            // Event2 belongs to EG3 and EG4
            let event2_handle = offering
                .event(EventId::new(0x8002).unwrap())
                .eventgroup(eg3)
                .eventgroup(eg4)
                .create()
                .await
                .unwrap();

            // Wait for initial subscriptions (should be 4 unique eventgroups: EG1, EG2, EG3, EG4)
            let mut eg_subs: std::collections::HashSet<u16> = std::collections::HashSet::new();
            while eg_subs.len() < 4 {
                match tokio::time::timeout(Duration::from_secs(5), offering.next()).await {
                    Ok(Some(ServiceEvent::Subscribe { eventgroup, .. })) => {
                        tracing::info!(
                            "[server] Subscribe received for EG {:04X}",
                            eventgroup.value()
                        );
                        subscribe_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        eg_subs.insert(eventgroup.value());
                    }
                    Ok(Some(_)) => continue,
                    Ok(None) => panic!("[server] Offering stream ended unexpectedly"),
                    Err(_) => panic!(
                        "[server] Timeout waiting for subscriptions. Got: {:?}",
                        eg_subs
                    ),
                }
            }
            tracing::info!("[server] All 4 subscriptions received: {:?}", eg_subs);

            // Phase 1: Send Event1 and Event2
            event1_handle.notify(b"event1_first").await.unwrap();
            event2_handle.notify(b"event2_first").await.unwrap();
            tracing::info!("[server] Sent event1 and event2");

            // Signal phase 1 complete
            if let Some(tx) = phase1_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }

            // Wait for unsubscribe (client drops sub1 - EG1 and EG2)
            let mut unsubs_received = 0;
            while unsubs_received < 2 {
                match tokio::time::timeout(Duration::from_secs(50), offering.next()).await {
                    Ok(Some(ServiceEvent::Unsubscribe { eventgroup, .. })) => {
                        tracing::info!(
                            "[server] Unsubscribe received for EG {:04X}",
                            eventgroup.value()
                        );
                        unsubscribe_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        unsubs_received += 1;
                    }
                    Ok(Some(_)) => continue,
                    Ok(None) => panic!("[server] Offering stream ended unexpectedly"),
                    Err(_) => panic!("[server] Timeout waiting for unsubscribe"),
                }
            }
            tracing::info!("[server] Unsubscribes received for EG1 and EG2");

            // Signal phase 2 complete (unsubscribes received)
            if let Some(tx) = phase2_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }

            // Wait for re-subscription (EG1 and EG2)
            let mut resubs_received = 0;
            while resubs_received < 2 {
                match tokio::time::timeout(Duration::from_secs(5), offering.next()).await {
                    Ok(Some(ServiceEvent::Subscribe { eventgroup, .. })) => {
                        tracing::info!(
                            "[server] Re-subscribe received for EG {:04X}",
                            eventgroup.value()
                        );
                        subscribe_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        resubs_received += 1;
                    }
                    Ok(Some(_)) => continue,
                    Ok(None) => panic!("[server] Offering stream ended unexpectedly"),
                    Err(_) => panic!("[server] Timeout waiting for re-subscription"),
                }
            }
            tracing::info!("[server] Re-subscriptions received for EG1 and EG2");

            // Signal phase 3 complete (re-subscriptions received)
            if let Some(tx) = phase3_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }

            // Phase 4: Send Event1 again
            event1_handle.notify(b"event1_second").await.unwrap();
            tracing::info!("[server] Sent event1 second time");

            // Signal phase 4 complete
            if let Some(tx) = phase4_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }

            tokio::time::sleep(Duration::from_millis(500)).await;
            Ok(())
        }
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = tokio::time::timeout(
            Duration::from_secs(5),
            crate::helpers::turmoil_builder("client")
                .start_turmoil(),
        )
        .await
        .expect("Timeout starting UDP client runtime")
        .unwrap();

        let proxy = crate::helpers::discover(runtime.find(EVENT_SERVICE_ID)).await;
        tracing::info!("[client] Service discovered");

        let eg1 = EventgroupId::new(0x0001).unwrap();
        let eg2 = EventgroupId::new(0x0002).unwrap();
        let eg3 = EventgroupId::new(0x0003).unwrap();
        let eg4 = EventgroupId::new(0x0004).unwrap();

        // Subscribe to EG1+EG2 (sub1)
        let mut sub1 = tokio::time::timeout(
            Duration::from_secs(5),
            proxy
                .subscribe(eg1)
                .and(eg2),
        )
        .await
        .expect("Timeout subscribing to EG1+EG2")
        .expect("Sub1 should succeed");
        tracing::info!("[client] Subscription 1 (EG1+EG2) established");

        // Subscribe to EG3+EG4 (sub2)
        let mut sub2 = tokio::time::timeout(
            Duration::from_secs(5),
            proxy
                .subscribe(eg3)
                .and(eg4),
        )
        .await
        .expect("Timeout subscribing to EG3+EG4")
        .expect("Sub2 should succeed");
        tracing::info!("[client] Subscription 2 (EG3+EG4) established");

        // Wait for phase 1 (server sends events)
        tokio::time::timeout(Duration::from_secs(5), phase1_rx)
            .await
            .expect("Timeout waiting for phase 1 signal")
            .expect("Phase 1 signal");

        // Collect events with timeout
        let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        while tokio::time::Instant::now() < deadline {
            tokio::select! {
                event = sub1.next() => {
                    if let Some(e) = event {
                        tracing::info!("[client] Sub1 received: {:?}", String::from_utf8_lossy(&e.payload));
                        events_sub1_client.lock().unwrap().push(e.payload.to_vec());
                    }
                }
                event = sub2.next() => {
                    if let Some(e) = event {
                        tracing::info!("[client] Sub2 received: {:?}", String::from_utf8_lossy(&e.payload));
                        events_sub2_client.lock().unwrap().push(e.payload.to_vec());
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        // Drop sub1 to trigger unsubscribe
        tracing::info!("[client] Dropping subscription 1");
        drop(sub1);

        // Wait for phase 2 (server receives unsubscribes)
        tokio::time::timeout(Duration::from_secs(5), phase2_rx)
            .await
            .expect("Timeout waiting for phase 2 signal")
            .expect("Phase 2 signal");

        // Re-subscribe to EG1+EG2
        let mut sub1_new = tokio::time::timeout(
            Duration::from_secs(5),
            proxy
                .subscribe(eg1)
                .and(eg2),
        )
        .await
        .expect("Timeout re-subscribing to EG1+EG2")
        .expect("Sub1 re-subscription should succeed");
        tracing::info!("[client] Subscription 1 (EG1+EG2) re-established");

        // Wait for phase 3 (server receives re-subscriptions)
        tokio::time::timeout(Duration::from_secs(2), phase3_rx)
            .await
            .expect("Timeout waiting for phase 3 signal")
            .expect("Phase 3 signal");

        // Wait for phase 4 (server sends event1 again)
        tokio::time::timeout(Duration::from_secs(2), phase4_rx)
            .await
            .expect("Timeout waiting for phase 4 signal")
            .expect("Phase 4 signal");

        // Collect event from new sub1
        let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(1)).await;
            match tokio::time::timeout(Duration::from_millis(100), sub1_new.next()).await {
                Ok(Some(e)) => {
                    tracing::info!(
                        "[client] Sub1 (new) received: {:?}",
                        String::from_utf8_lossy(&e.payload)
                    );
                    events_sub1_client.lock().unwrap().push(e.payload.to_vec());
                    break;
                }
                Ok(None) => break,
                Err(_) => continue,
            }
        }

        // Keep sub2 alive until end
        drop(sub2);
        drop(sub1_new);

        Ok(())
    });

    sim.run().unwrap();

    // Verify results
    let sub_count = subscribe_count.load(std::sync::atomic::Ordering::SeqCst);
    let unsub_count = unsubscribe_count.load(std::sync::atomic::Ordering::SeqCst);
    let sub1_events = events_sub1.lock().unwrap();
    let sub2_events = events_sub2.lock().unwrap();

    eprintln!("Subscribe count: {}", sub_count);
    eprintln!("Unsubscribe count: {}", unsub_count);
    eprintln!("Sub1 events: {:?}", *sub1_events);
    eprintln!("Sub2 events: {:?}", *sub2_events);

    // At least 6 subscribes (4 initial + 2 re-subscribe), may have some duplicates
    assert!(
        sub_count >= 6,
        "Should have at least 6 subscribe events (4 initial + 2 re-subscribe), got {}",
        sub_count
    );
    // Exactly 2 unsubscribes (EG1 and EG2)
    assert_eq!(
        unsub_count, 2,
        "Should have 2 unsubscribe events (EG1 and EG2), got {}",
        unsub_count,
    );

    // Event1 is in both EG1 and EG2, but sub1 is a single subscription:
    // each event on the wire must be delivered exactly once.
    let count =
        |events: &[Vec<u8>], payload: &[u8]| events.iter().filter(|e| *e == payload).count();
    assert_eq!(
        count(&sub1_events, b"event1_first"),
        1,
        "Sub1 should receive event1_first exactly once before drop. Got: {:?}",
        *sub1_events
    );
    assert!(
        sub1_events.iter().any(|e| e == b"event1_second"),
        "Sub1 should receive event1_second after re-subscribe"
    );

    // Sub2 should have received event2 once
    let sub2_event2_count = sub2_events
        .iter()
        .filter(|e| e.starts_with(b"event2"))
        .count();
    assert_eq!(sub2_event2_count, 1, "Sub2 should receive event2 once");
}

/// TCP version: Tests multi-eventgroup subscription lifecycle over TCP:
/// - Server offers one service with 4 eventgroups (EG1, EG2, EG3, EG4) via TCP
/// - Event1 belongs to EG1 and EG2
/// - Event2 belongs to EG3 and EG4
/// - Client subscribes to EG1+EG2 (sub1) and EG3+EG4 (sub2) via TCP
/// - Server sends Event1 and Event2
/// - Client drops sub1, server sees unsubscribe
/// - Client re-subscribes to EG1+EG2
/// - Server sends Event1 again
///
/// This validates TCP connection slot-based reuse: when sub1 is dropped and resub1 is created,
/// the library reuses existing TCP connections based on slot assignment.
#[test]
fn multi_eventgroup_subscription_lifecycle_tcp() {
    covers!(feat_req_someipsd_109, feat_req_someipsd_433);

    configure_tracing();

    // Tracking
    let subscribe_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let unsubscribe_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let events_sub1 = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let events_sub2 = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));

    let subscribe_count_server = Arc::clone(&subscribe_count);
    let unsubscribe_count_server = Arc::clone(&unsubscribe_count);
    let events_sub1_client = Arc::clone(&events_sub1);
    let events_sub2_client = Arc::clone(&events_sub2);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    // Channels for synchronization
    let (phase1_tx, phase1_rx) = tokio::sync::oneshot::channel::<()>();
    let (phase2_tx, phase2_rx) = tokio::sync::oneshot::channel::<()>();
    let (phase2b_tx, phase2b_rx) = tokio::sync::oneshot::channel::<()>(); // Event2 while sub1 dropped
    let (phase3_tx, phase3_rx) = tokio::sync::oneshot::channel::<()>();
    let (phase4_tx, phase4_rx) = tokio::sync::oneshot::channel::<()>();
    let (phase5_tx, phase5_rx) = tokio::sync::oneshot::channel::<()>(); // Final Event2

    let phase1_tx = Arc::new(Mutex::new(Some(phase1_tx)));
    let phase2_tx = Arc::new(Mutex::new(Some(phase2_tx)));
    let phase2b_tx = Arc::new(Mutex::new(Some(phase2b_tx)));
    let phase3_tx = Arc::new(Mutex::new(Some(phase3_tx)));
    let phase4_tx = Arc::new(Mutex::new(Some(phase4_tx)));
    let phase5_tx = Arc::new(Mutex::new(Some(phase5_tx)));

    sim.host("server", move || {
        let subscribe_count = Arc::clone(&subscribe_count_server);
        let unsubscribe_count = Arc::clone(&unsubscribe_count_server);
        let phase1_tx = Arc::clone(&phase1_tx);
        let phase2_tx = Arc::clone(&phase2_tx);
        let phase2b_tx = Arc::clone(&phase2b_tx);
        let phase3_tx = Arc::clone(&phase3_tx);
        let phase4_tx = Arc::clone(&phase4_tx);
        let phase5_tx = Arc::clone(&phase5_tx);

        async move {
            let runtime = tokio::time::timeout(
                Duration::from_secs(5),
                crate::helpers::turmoil_builder("server").start_turmoil(),
            )
            .await
            .expect("Timeout starting TCP server runtime")
            .unwrap();

            // Offer service via TCP
            let mut offering = tokio::time::timeout(
                Duration::from_secs(5),
                runtime
                    .offer(EVENT_SERVICE_ID, InstanceId::Id(0x0001))
                    .version(EVENT_SERVICE_VERSION.0, EVENT_SERVICE_VERSION.1)
                    .tcp()
                    .start(),
            )
            .await
            .expect("Timeout starting TCP offering")
            .unwrap();

            // Create eventgroups and events
            let eg1 = EventgroupId::new(0x0001).unwrap();
            let eg2 = EventgroupId::new(0x0002).unwrap();
            let eg3 = EventgroupId::new(0x0003).unwrap();
            let eg4 = EventgroupId::new(0x0004).unwrap();

            // Event1 belongs to EG1 and EG2
            let event1_handle = offering
                .event(EventId::new(0x8001).unwrap())
                .eventgroup(eg1)
                .eventgroup(eg2)
                .create()
                .await
                .unwrap();

            // Event2 belongs to EG3 and EG4
            let event2_handle = offering
                .event(EventId::new(0x8002).unwrap())
                .eventgroup(eg3)
                .eventgroup(eg4)
                .create()
                .await
                .unwrap();

            // Wait for initial subscriptions (should be 4 unique eventgroups: EG1, EG2, EG3, EG4)
            let mut eg_subs: std::collections::HashSet<u16> = std::collections::HashSet::new();
            let subscription_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while eg_subs.len() < 4 {
                if tokio::time::Instant::now() > subscription_deadline {
                    panic!(
                        "[tcp_server] Overall timeout waiting for subscriptions. Got: {:?}",
                        eg_subs
                    );
                }
                match tokio::time::timeout(Duration::from_secs(2), offering.next()).await {
                    Ok(Some(ServiceEvent::Subscribe { eventgroup, .. })) => {
                        tracing::info!(
                            "[tcp_server] Subscribe received for EG {:04X}",
                            eventgroup.value()
                        );
                        subscribe_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        eg_subs.insert(eventgroup.value());
                    }
                    Ok(Some(_)) => continue,
                    Ok(None) => panic!("[tcp_server] Offering stream ended unexpectedly"),
                    Err(_) => panic!(
                        "[tcp_server] Timeout waiting for subscriptions. Got: {:?}",
                        eg_subs
                    ),
                }
            }
            tracing::info!(
                "[tcp_server] All 4 TCP subscriptions received: {:?}",
                eg_subs
            );

            // Phase 1: Send Event1 and Event2
            event1_handle.notify(b"tcp_event1_first").await.unwrap();
            event2_handle.notify(b"tcp_event2_first").await.unwrap();
            tracing::info!("[tcp_server] Sent tcp_event1 and tcp_event2");

            // Signal phase 1 complete
            if let Some(tx) = phase1_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }

            // Wait for unsubscribe (client drops sub1 - EG1 and EG2)
            let mut unsubs_received = 0;
            let unsubscribe_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while unsubs_received < 2 {
                if tokio::time::Instant::now() > unsubscribe_deadline {
                    panic!(
                        "[tcp_server] Overall timeout waiting for unsubscribes. Got: {}",
                        unsubs_received
                    );
                }
                match tokio::time::timeout(Duration::from_secs(5), offering.next()).await {
                    Ok(Some(ServiceEvent::Unsubscribe { eventgroup, .. })) => {
                        tracing::info!(
                            "[tcp_server] Unsubscribe received for EG {:04X}",
                            eventgroup.value()
                        );
                        unsubscribe_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        unsubs_received += 1;
                    }
                    Ok(Some(_)) => continue,
                    Ok(None) => panic!("[tcp_server] Offering stream ended unexpectedly"),
                    Err(_) => panic!("[tcp_server] Timeout waiting for unsubscribe"),
                }
            }
            tracing::info!("[tcp_server] Unsubscribes received for EG1 and EG2");

            // Signal phase 2 complete (unsubscribes received)
            if let Some(tx) = phase2_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }

            // Phase 2b: Send Event2 while sub1 is dropped (sub2 should still receive it)
            event2_handle
                .notify(b"tcp_event2_while_sub1_dropped")
                .await
                .unwrap();
            tracing::info!("[tcp_server] Sent tcp_event2 while sub1 is dropped");

            // Signal phase 2b complete
            if let Some(tx) = phase2b_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }

            // Wait for re-subscription (EG1 and EG2 specifically)
            let mut resubs_received = std::collections::HashSet::new();
            let resubscribe_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while !resubs_received.contains(&eg1) || !resubs_received.contains(&eg2) {
                if tokio::time::Instant::now() > resubscribe_deadline {
                    panic!(
                        "[tcp_server] Overall timeout waiting for re-subscriptions. Got: {:?}",
                        resubs_received
                    );
                }
                match tokio::time::timeout(Duration::from_secs(2), offering.next()).await {
                    Ok(Some(ServiceEvent::Subscribe { eventgroup, .. })) => {
                        tracing::info!(
                            "[tcp_server] Re-subscribe received for EG {:04X}",
                            eventgroup.value()
                        );
                        subscribe_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if eventgroup == eg1 || eventgroup == eg2 {
                            resubs_received.insert(eventgroup);
                        }
                    }
                    Ok(Some(_)) => continue,
                    Ok(None) => panic!("[tcp_server] Offering stream ended unexpectedly"),
                    Err(_) => panic!("[tcp_server] Timeout waiting for re-subscription"),
                }
            }
            tracing::info!("[tcp_server] Re-subscriptions received for EG1 and EG2");

            // Signal phase 3 complete (re-subscriptions received)
            if let Some(tx) = phase3_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }

            tokio::time::sleep(Duration::from_millis(1000)).await;

            // Phase 4: Send Event1 and Event2 after re-subscribe
            event1_handle.notify(b"tcp_event1_second").await.unwrap();
            event2_handle
                .notify(b"tcp_event2_after_resub")
                .await
                .unwrap();
            tracing::info!("[tcp_server] Sent tcp_event1 and tcp_event2 after re-subscribe");

            // Signal phase 4 complete
            if let Some(tx) = phase4_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }

            // Small delay for events to be received
            tokio::time::sleep(Duration::from_millis(100)).await;

            // Signal phase 5 complete (all events sent)
            if let Some(tx) = phase5_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }

            tokio::time::sleep(Duration::from_millis(5000)).await;
            Ok(())
        }
    });

    sim.client("client", async move {
        let runtime = tokio::time::timeout(
            Duration::from_secs(5),
            crate::helpers::turmoil_builder("client")
                .preferred_transport(recentip::Transport::Tcp)
                .start_turmoil(),
        )
        .await
        .expect("Timeout starting client runtime")
        .unwrap();

        let proxy = crate::helpers::discover(runtime.find(EVENT_SERVICE_ID)).await;
        tracing::info!("[tcp_client] Service discovered via TCP");

        let eg1 = EventgroupId::new(0x0001).unwrap();
        let eg2 = EventgroupId::new(0x0002).unwrap();
        let eg3 = EventgroupId::new(0x0003).unwrap();
        let eg4 = EventgroupId::new(0x0004).unwrap();

        // Subscribe to EG1+EG2 (sub1) via TCP
        let mut sub1 = tokio::time::timeout(
            Duration::from_secs(5),
            proxy
                .subscribe(eg1)
                .and(eg2),
        )
        .await
        .expect("Timeout subscribing to EG1+EG2")
        .expect("TCP Sub1 should succeed");
        tracing::info!("[tcp_client] TCP Subscription 1 (EG1+EG2) established");

        // Subscribe to EG3+EG4 (sub2) via TCP
        let mut sub2 = tokio::time::timeout(
            Duration::from_secs(5),
            proxy
                .subscribe(eg3)
                .and(eg4),
        )
        .await
        .expect("Timeout subscribing to EG3+EG4")
        .expect("TCP Sub2 should succeed");
        tracing::info!("[tcp_client] TCP Subscription 2 (EG3+EG4) established");

        // Wait for phase 1 (server sends events)
        tokio::time::timeout(Duration::from_secs(5), phase1_rx)
            .await
            .expect("Timeout waiting for phase 1 signal")
            .expect("Phase 1 signal");

        // Collect events with timeout
        let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        while tokio::time::Instant::now() < deadline {
            tokio::select! {
                event = sub1.next() => {
                    if let Some(e) = event {
                        tracing::info!("[tcp_client] Sub1 received: {:?}", String::from_utf8_lossy(&e.payload));
                        events_sub1_client.lock().unwrap().push(e.payload.to_vec());
                    }
                }
                event = sub2.next() => {
                    if let Some(e) = event {
                        tracing::info!("[tcp_client] Sub2 received: {:?}", String::from_utf8_lossy(&e.payload));
                        events_sub2_client.lock().unwrap().push(e.payload.to_vec());
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        // Drop sub1 to trigger unsubscribe
        tracing::info!("[tcp_client] Dropping TCP subscription 1");
        drop(sub1);

        // Wait for phase 2 (server receives unsubscribes)
        tokio::time::timeout(Duration::from_secs(3), phase2_rx)
            .await
            .expect("Timeout waiting for phase 2 signal")
            .expect("Phase 2 signal");

        // Wait for phase 2b (server sends Event2 while sub1 is dropped)
        tokio::time::timeout(Duration::from_secs(3), phase2b_rx)
            .await
            .expect("Timeout waiting for phase 2b signal")
            .expect("Phase 2b signal");

        // Collect Event2 that was sent while sub1 was dropped
        let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(1)).await;
            match tokio::time::timeout(Duration::from_millis(50), sub2.next()).await {
                Ok(Some(e)) => {
                    eprintln!("[tcp_client] Sub2 received while sub1 dropped: {:?}", String::from_utf8_lossy(&e.payload));
                    events_sub2_client.lock().unwrap().push(e.payload.to_vec());
                }
                Ok(None) => break,
                Err(_) => continue,
            }
        }

        // Re-subscribe to EG1+EG2 via TCP
        let mut sub1_new = tokio::time::timeout(
            Duration::from_secs(5),
            proxy
                .subscribe(eg1)
                .and(eg2),
        )
        .await
        .expect("Timeout re-subscribing to EG1+EG2")
        .expect("TCP Sub1 re-subscription should succeed");
        tracing::info!("[tcp_client] TCP Subscription 1 (EG1+EG2) re-established");

        // Wait for phase 3 (server receives re-subscriptions)
        tokio::time::timeout(Duration::from_secs(3), phase3_rx)
            .await
            .expect("Timeout waiting for phase 3 signal")
            .expect("Phase 3 signal");

        // Wait for phase 4 (server sends event1 and event2 again)
        tokio::time::timeout(Duration::from_secs(3), phase4_rx)
            .await
            .expect("Timeout waiting for phase 4 signal")
            .expect("Phase 4 signal");

        // Wait for phase 5 (all events sent)
        tokio::time::timeout(Duration::from_secs(3), phase5_rx)
            .await
            .expect("Timeout waiting for phase 5 signal")
            .expect("Phase 5 signal");

        // Collect events from both subscriptions
        let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        while tokio::time::Instant::now() < deadline {
            tokio::select! {
                event = sub1_new.next() => {
                    if let Some(e) = event {
                        tracing::info!("[tcp_client] Sub1 (new) received: {:?}", String::from_utf8_lossy(&e.payload));
                        events_sub1_client.lock().unwrap().push(e.payload.to_vec());
                    } else {
                        tracing::debug!("[tcp_client] Sub1 (new) stream ended");
                    }
                }
                event = sub2.next() => {
                    if let Some(e) = event {
                        tracing::info!("[tcp_client] Sub2 received after resub: {:?}", String::from_utf8_lossy(&e.payload));
                        events_sub2_client.lock().unwrap().push(e.payload.to_vec());
                    } else {
                        tracing::debug!("[tcp_client] Sub2 stream ended");
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(50)) => {
                    tracing::debug!("[tcp_client] No more events received in this interval");
                }
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        // Keep sub2 alive until end
        drop(sub2);
        drop(sub1_new);

        Ok(())
    });

    sim.run().unwrap();

    // Verify results
    let sub_count = subscribe_count.load(std::sync::atomic::Ordering::SeqCst);
    let unsub_count = unsubscribe_count.load(std::sync::atomic::Ordering::SeqCst);
    let sub1_events = events_sub1.lock().unwrap();
    let sub2_events = events_sub2.lock().unwrap();

    eprintln!("TCP Subscribe count: {}", sub_count);
    eprintln!("TCP Unsubscribe count: {}", unsub_count);
    eprintln!(
        "TCP Sub1 events: {:?}",
        sub1_events
            .iter()
            .map(|e| String::from_utf8_lossy(e).to_string())
            .collect::<Vec<_>>()
    );
    eprintln!(
        "TCP Sub2 events: {:?}",
        sub2_events
            .iter()
            .map(|e| String::from_utf8_lossy(e).to_string())
            .collect::<Vec<_>>()
    );

    // At least 6 subscribes (4 initial + 2 re-subscribe), may have some duplicates
    assert!(
        sub_count >= 6,
        "Should have at least 6 TCP subscribe events (4 initial + 2 re-subscribe), got {}",
        sub_count
    );
    // Exactly 2 unsubscribes (EG1 and EG2)
    assert_eq!(
        unsub_count, 2,
        "Should have 2 TCP unsubscribe events (EG1 and EG2), got {}",
        unsub_count,
    );

    // Sub1 should have received tcp_event1_first (before drop) and tcp_event1_second (after re-subscribe)
    // exactly once each, even though Event1 is in both EG1 and EG2.
    let count =
        |events: &[Vec<u8>], payload: &[u8]| events.iter().filter(|e| *e == payload).count();
    assert_eq!(
        count(&sub1_events, b"tcp_event1_first"),
        1,
        "TCP Sub1 should receive tcp_event1_first exactly once before drop. Got: {:?}",
        *sub1_events
    );
    assert_eq!(
        count(&sub1_events, b"tcp_event1_second"),
        1,
        "TCP Sub1 should receive tcp_event1_second exactly once after re-subscribe. Got: {:?}",
        *sub1_events
    );

    // Sub1 should NOT receive Event2 (it's only subscribed to EG1+EG2, not EG3+EG4)
    let sub1_has_any_event2 = sub1_events.iter().any(|e| {
        let s = String::from_utf8_lossy(e);
        s.contains("event2")
    });
    assert!(
        !sub1_has_any_event2,
        "TCP Sub1 should NOT receive any Event2 (subscribed to EG1+EG2, not EG3+EG4). Got: {:?}",
        sub1_events
            .iter()
            .map(|e| String::from_utf8_lossy(e).to_string())
            .collect::<Vec<_>>()
    );

    // Sub2 (EG3+EG4) should have received each of the three Event2 sends exactly once:
    // - tcp_event2_first (initial)
    // - tcp_event2_while_sub1_dropped (while sub1 was dropped)
    // - tcp_event2_after_resub (after re-subscribe)
    for payload in [
        &b"tcp_event2_first"[..],
        b"tcp_event2_while_sub1_dropped",
        b"tcp_event2_after_resub",
    ] {
        assert_eq!(
            count(&sub2_events, payload),
            1,
            "TCP Sub2 should receive {:?} exactly once. Got: {:?}",
            String::from_utf8_lossy(payload),
            *sub2_events
        );
    }
}

// ============================================================================
// TCP CONNECTION SHARING ACROSS SERVICES
// ============================================================================

/// Test TCP connection sharing across different services
///
/// Wire-level server offers two different services over TCP (same port).
/// Library client subscribes to both services concurrently.
/// Only ONE TCP connection should be established (connection sharing).
/// Server sends events for both services - both subscriptions receive their respective events.
#[test_log::test]
fn tcp_connection_shared_across_services_concurrent_subscribe() {
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let tcp_connections = Arc::new(AtomicUsize::new(0));
    let tcp_connections_server = Arc::clone(&tcp_connections);

    let events1 = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let events2 = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let events1_clone = Arc::clone(&events1);
    let events2_clone = Arc::clone(&events2);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .max_message_latency(Duration::from_millis(30))
        .build();

    // Wire-level server offering two services over TCP
    sim.host("server", move || {
        let tcp_conn_count = Arc::clone(&tcp_connections_server);
        async move {
            // SD socket for service discovery
            let sd_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30490")
                .await
                .unwrap();
            sd_socket
                .join_multicast_v4("239.255.0.1".parse().unwrap(), "0.0.0.0".parse().unwrap())
                .unwrap();

            // TCP listener for subscriptions (both services use same port)
            let tcp_listener = turmoil::net::TcpListener::bind("0.0.0.0:30492")
                .await
                .unwrap();

            // Track TCP connections: port -> (stream, subscribed_services)
            // When we receive a subscription, we extract the client's port from the endpoint option
            // When a TCP connection arrives, we match it by port and associate it with services
            let tcp_streams: Arc<Mutex<std::collections::HashMap<u16, (turmoil::net::TcpStream, HashSet<u16>)>>> =
                Arc::new(Mutex::new(std::collections::HashMap::new()));
            let tcp_conn_for_accept = Arc::clone(&tcp_conn_count);
            let streams_for_accept = Arc::clone(&tcp_streams);
            tokio::spawn(async move {
                loop {
                    match tcp_listener.accept().await {
                        Ok((stream, addr)) => {
                            let count = tcp_conn_for_accept.fetch_add(1, Ordering::SeqCst) + 1;
                            let port = addr.port();
                            tracing::info!("TCP connection #{} from {} (port {})", count, addr, port);

                            // Store stream indexed by client port
                            streams_for_accept.lock().unwrap().insert(port, (stream, HashSet::new()));
                        }
                        Err(_) => break,
                    }
                }
            });

            let mut buf = vec![0u8; 65535];
            let mut unicast_session_id = 1u16;
            let mut multicast_session_id = 1u16;
            let mut subscriptions = HashSet::new(); // Track (service_id, instance_id, eventgroup_id)
            let mut events_sent = false;

            // Set overall timeout for the SD loop
            let sd_deadline = tokio::time::Instant::now() + Duration::from_secs(10);

            loop {
                if tokio::time::Instant::now() > sd_deadline {
                    tracing::warn!("SD loop timeout reached");
                    break;
                }

                let (len, from) = match tokio::time::timeout(
                    Duration::from_secs(2),
                    sd_socket.recv_from(&mut buf),
                )
                .await
                {
                    Ok(Ok(result)) => result,
                    Ok(Err(_)) => continue,
                    Err(_) => {
                        // Timeout - check if we should send events
                        tracing::info!("Recv timeout: events_sent={}, subscriptions.len()={}", events_sent, subscriptions.len());
                        if !events_sent && subscriptions.len() == 2 {
                            tokio::time::sleep(Duration::from_millis(200)).await;

                            tracing::info!("Both subscriptions complete, {} TCP connections", tcp_conn_count.load(Ordering::SeqCst));

                            let event1 = SomeIpPacketBuilder::notification(0x5555, 0x8001)
                                .payload(b"event_from_service1")
                                .build();
                            let event2 = SomeIpPacketBuilder::notification(0x6666, 0x8002)
                                .payload(b"event_from_service2")
                                .build();

                            let mut streams = tcp_streams.lock().unwrap();
                            for (port, (stream, services)) in streams.iter_mut() {
                                use tokio::io::AsyncWriteExt;

                                if services.contains(&0x5555) {
                                    let _ = AsyncWriteExt::write_all(stream, &event1).await;
                                    tracing::info!("Sent event1 (service 0x5555) to TCP port {}", port);
                                }

                                if services.contains(&0x6666) {
                                    let _ = AsyncWriteExt::write_all(stream, &event2).await;
                                    tracing::info!("Sent event2 (service 0x6666) to TCP port {}", port);
                                }
                            }

                            tokio::time::sleep(Duration::from_millis(2000)).await;
                            break;
                        }
                        continue;
                    }
                };

                let data = &buf[..len];

                // Parse SD packet using helper
                let Some((header, sd_msg)) = parse_sd_packet(data) else {
                    continue;
                };

                // Verify it's an SD message
                if header.service_id != SD_SERVICE_ID || header.method_id != SD_METHOD_ID {
                    continue;
                }

                // Check first entry type to determine message kind
                let Some(first_entry) = sd_msg.entries.first() else {
                    continue;
                };

                match first_entry.entry_type {
                    SdEntryType::FindService => {
                        // FindService - respond with offers for both services
                        let server_ip: std::net::Ipv4Addr = match turmoil::lookup("server") {
                            std::net::IpAddr::V4(addr) => addr,
                            _ => continue,
                        };

                        // Offer Service 1 (0x5555)
                        let offer1 = SdOfferBuilder::new(0x5555, 0x0001, server_ip.into(), 30492)
                            .tcp()
                            .session_id(multicast_session_id)
                            .build();
                        multicast_session_id += 1;
                        let _ = sd_socket.send_to(&offer1, from).await;

                        tokio::time::sleep(Duration::from_millis(50)).await;

                        // Offer Service 2 (0x6666)
                        let offer2 = SdOfferBuilder::new(0x6666, 0x0002, server_ip.into(), 30492)
                            .tcp()
                            .session_id(multicast_session_id)
                            .build();
                        multicast_session_id += 1;
                        let _ = sd_socket.send_to(&offer2, from).await;
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    SdEntryType::SubscribeEventgroup => {
                        // SubscribeEventgroup - process ALL entries in the message
                        // A single SD message can contain multiple subscription entries

                        // Extract client port from endpoint option (same for all entries)
                        let client_port = sd_msg.options.first().and_then(|opt| {
                            if let ParsedSdOption::Ipv4Endpoint { port, .. } = opt {
                                Some(*port)
                            } else {
                                None
                            }
                        });

                        // Process all subscribe entries
                        let subscribe_entries: Vec<_> = sd_msg.subscribe_entries().collect();
                        let num_entries = subscribe_entries.len();

                        for (i, entry) in subscribe_entries.into_iter().enumerate() {
                            tracing::info!(
                                "Subscribe entry {}/{}: service {:04x}:{:04x} EG {:04x}",
                                i + 1,
                                num_entries,
                                entry.service_id,
                                entry.instance_id,
                                entry.eventgroup_id
                            );

                            subscriptions.insert((entry.service_id, entry.instance_id, entry.eventgroup_id));

                            // Associate this service with the client's TCP connection
                            if let Some(port) = client_port {
                                let mut streams_guard = tcp_streams.lock().unwrap();
                                if let Some((_, services)) = streams_guard.get_mut(&port) {
                                    services.insert(entry.service_id);
                                    tracing::info!(
                                        "Associated service {:04x} with TCP connection on port {}",
                                        entry.service_id,
                                        port
                                    );
                                } else {
                                    tracing::warn!(
                                        "Client port {} not found in TCP connections (service {:04x})",
                                        port,
                                        entry.service_id
                                    );
                                }
                            }

                            // Send SubscribeEventgroupAck for THIS entry
                            let ack = SdSubscribeAckBuilder::new(
                                entry.service_id,
                                entry.instance_id,
                                entry.eventgroup_id,
                            )
                            .major_version(entry.major_version)
                            .ttl(entry.ttl)
                            .session_id(unicast_session_id)
                            .build();
                            unicast_session_id += 1;
                            let _ = sd_socket.send_to(&ack, from).await;

                            tracing::info!(
                                "Subscription ACK sent for service {:04x}:{:04x} EG {:04x}",
                                entry.service_id,
                                entry.instance_id,
                                entry.eventgroup_id
                            );

                            // Wait 50ms between SD messages to prevent out-of-order delivery
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }

                        tokio::time::sleep(Duration::from_millis(50)).await;

                        // Check if we now have both subscriptions and should send events
                        if !events_sent && subscriptions.len() == 2 {
                            tokio::time::sleep(Duration::from_millis(200)).await;

                            tracing::info!("Both subscriptions complete, {} TCP connections", tcp_conn_count.load(Ordering::SeqCst));

                            let event1 = SomeIpPacketBuilder::notification(0x5555, 0x8001)
                                .payload(b"event_from_service1")
                                .build();
                            let event2 = SomeIpPacketBuilder::notification(0x6666, 0x8002)
                                .payload(b"event_from_service2")
                                .build();

                            let mut streams = tcp_streams.lock().unwrap();
                            for (port, (stream, services)) in streams.iter_mut() {
                                use tokio::io::AsyncWriteExt;

                                if services.contains(&0x5555) {
                                    let _ = AsyncWriteExt::write_all(stream, &event1).await;
                                    tracing::info!("Sent event1 (service 0x5555) to TCP port {}", port);
                                }

                                if services.contains(&0x6666) {
                                    let _ = AsyncWriteExt::write_all(stream, &event2).await;
                                    tracing::info!("Sent event2 (service 0x6666) to TCP port {}", port);
                                }
                            }
                            events_sent = true;

                            tokio::time::sleep(Duration::from_millis(500)).await;
                        }
                    }
                    _ => {}
                }
            }

            tracing::info!("Server SD loop exiting");
            Ok(())
        }
    });

    // Library client
    sim.client("client", async move {
        let events1 = Arc::clone(&events1_clone);
        let events2 = Arc::clone(&events2_clone);

        tokio::time::sleep(Duration::from_millis(100)).await;

            let runtime = crate::helpers::start_turmoil_runtime("client").await;

            // Find both services
            let service1_fut = runtime.find(0x5555u16);
            let service2_fut = runtime.find(0x6666u16);

            let (proxy1_res, proxy2_res) = tokio::join!(
                tokio::time::timeout(Duration::from_secs(3), service1_fut),
                tokio::time::timeout(Duration::from_secs(3), service2_fut)
            );

            let proxy1 = proxy1_res
                .expect("Service 1 discovery timeout")
                .expect("Service 1 should be available");
            let proxy2 = proxy2_res
                .expect("Service 2 discovery timeout")
                .expect("Service 2 should be available");

            tracing::info!("Both services discovered");

            // Subscribe to both services concurrently
            let eg1 = EventgroupId::new(0x0001).unwrap();
            let eg2 = EventgroupId::new(0x0001).unwrap();

            let sub1_fut = proxy1.subscribe(eg1);
            let sub2_fut = proxy2.subscribe(eg2);

            let (sub1_res, sub2_res) = tokio::join!(
                tokio::time::timeout(Duration::from_secs(3), sub1_fut),
                tokio::time::timeout(Duration::from_secs(3), sub2_fut)
            );

            let mut subscription1 = sub1_res
                .expect("Sub1 timeout")
                .expect("Sub1 should succeed");
            let mut subscription2 = sub2_res
                .expect("Sub2 timeout")
                .expect("Sub2 should succeed");

            tracing::info!("Both subscriptions established");

            // Collect events from both subscriptions
            let deadline = tokio::time::Instant::now() + Duration::from_millis(1500);
            while tokio::time::Instant::now() < deadline {
                tokio::select! {
                    event = subscription1.next() => {
                        if let Some(e) = event {
                            tracing::info!("Subscription1 received: {:?}", String::from_utf8_lossy(&e.payload));
                            events1.lock().unwrap().push(e.payload.to_vec());
                        }
                    }
                    event = subscription2.next() => {
                        if let Some(e) = event {
                            tracing::info!("Subscription2 received: {:?}", String::from_utf8_lossy(&e.payload));
                            events2.lock().unwrap().push(e.payload.to_vec());
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                }

                // Break early if we got both events
                if !events1.lock().unwrap().is_empty() && !events2.lock().unwrap().is_empty() {
                    break;
                }
            }

            Ok(())
    });

    sim.run().unwrap();

    // Verify TCP connection sharing
    let connection_count = tcp_connections.load(Ordering::SeqCst);

    assert_eq!(
        connection_count, 1,
        "Expected exactly 1 TCP connection (shared across services), but got {}",
        connection_count
    );

    // Verify events were received correctly
    let events1_vec = events1.lock().unwrap();
    let events2_vec = events2.lock().unwrap();

    tracing::info!(
        "Service 0x5555 events: {:?}",
        events1_vec
            .iter()
            .map(|e| String::from_utf8_lossy(e))
            .collect::<Vec<_>>()
    );
    tracing::info!(
        "Service 0x6666 events: {:?}",
        events2_vec
            .iter()
            .map(|e| String::from_utf8_lossy(e))
            .collect::<Vec<_>>()
    );

    assert!(
        !events1_vec.is_empty(),
        "Should receive at least one event from service 0x5555"
    );
    assert!(
        !events2_vec.is_empty(),
        "Should receive at least one event from service 0x6666"
    );

    assert!(
        events1_vec.iter().all(|e| e == b"event_from_service1"),
        "Service 0x5555 should receive 'event_from_service1'"
    );
    assert!(
        events2_vec.iter().all(|e| e == b"event_from_service2"),
        "Service 0x6666 should receive 'event_from_service2'"
    );
}

/// Two concurrent UDP subscriptions to the *same* eventgroup must both
/// receive events.
///
/// # Bug
///
/// The second subscription is issued while the first one still awaits its
/// SubscribeAck. Because the service already has a subscription, it gets a
/// different local endpoint (a dedicated socket, or another service's port).
/// It was, however, only recorded as a non-first waiter in
/// `pending_subscriptions`, so its SubscribeEventgroup was never sent. The
/// server never learned the second endpoint, the first ACK resolved both
/// waiters, and the second subscriber starved. With an infinite subscribe
/// TTL there is no offer-triggered renewal to repair this.
#[test_log::test]
fn udp_concurrent_subscriptions_same_eventgroup_both_receive_events() {
    covers!(feat_req_someipsd_576);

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
            .offer(EVENT_SERVICE_ID, InstanceId::Id(0x0001))
            .version(EVENT_SERVICE_VERSION.0, EVENT_SERVICE_VERSION.1)
            .udp()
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
            .preferred_transport(recentip::Transport::Udp)
            .subscribe_ttl(0xFF_FFFF)
            .start_turmoil()
            .await
            .unwrap();

        let proxy = tokio::time::timeout(Duration::from_secs(5), runtime.find(EVENT_SERVICE_ID))
            .await
            .expect("Discovery timeout")
            .expect("Service available");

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

/// A second concurrent UDP subscription that reuses *another service's*
/// dedicated subscription port must not cause that service's subscription to
/// receive foreign events.
///
/// A port in `subscription_endpoint_usage` other than the RPC port belongs to a
/// dedicated socket whose receive task forwards every datagram to the one
/// subscription that spawned it. The reusing subscription is served by the
/// shared RPC socket, so advertising the reused port in a SubscribeEventgroup
/// would leak its service's events into the socket owner's subscription.
#[test_log::test]
fn udp_concurrent_subscription_reusing_other_service_port_does_not_leak_events() {
    covers!(feat_req_someipsd_576);

    const SERVICE_A: u16 = 0x1234;
    const SERVICE_B: u16 = 0x5678;

    let a2_events: Arc<Mutex<Vec<u16>>> = Arc::new(Mutex::new(Vec::new()));
    let b_events: Arc<Mutex<Vec<u16>>> = Arc::new(Mutex::new(Vec::new()));
    let a2_clone = Arc::clone(&a2_events);
    let b_clone = Arc::clone(&b_events);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        let offering_a = runtime
            .offer(SERVICE_A, InstanceId::Id(0x0001))
            .version(1, 0)
            .udp()
            .start()
            .await
            .unwrap();
        let offering_b = runtime
            .offer(SERVICE_B, InstanceId::Id(0x0001))
            .version(1, 0)
            .udp()
            .start()
            .await
            .unwrap();

        // Give the client time to subscribe before sending events.
        tokio::time::sleep(Duration::from_millis(1500)).await;

        let eg1 = EventgroupId::new(0x0001).unwrap();
        let eg2 = EventgroupId::new(0x0002).unwrap();
        let a1 = offering_a
            .event(EventId::new(0x8001).unwrap())
            .eventgroup(eg1)
            .create()
            .await
            .unwrap();
        let a2 = offering_a
            .event(EventId::new(0x8002).unwrap())
            .eventgroup(eg2)
            .create()
            .await
            .unwrap();
        let b1 = offering_b
            .event(EventId::new(0x8003).unwrap())
            .eventgroup(eg1)
            .create()
            .await
            .unwrap();

        for i in 0..5u8 {
            a1.notify(&[i]).await.unwrap();
            a2.notify(&[i]).await.unwrap();
            b1.notify(&[i]).await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        tokio::time::sleep(Duration::from_secs(2)).await;
        Ok(())
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::turmoil_builder("client")
            .preferred_transport(recentip::Transport::Udp)
            .subscribe_ttl(0xFF_FFFF)
            .start_turmoil()
            .await
            .unwrap();

        let proxy_a = tokio::time::timeout(Duration::from_secs(5), runtime.find(SERVICE_A))
            .await
            .expect("Discovery timeout A")
            .expect("Service A available");
        let proxy_b = tokio::time::timeout(Duration::from_secs(5), runtime.find(SERVICE_B))
            .await
            .expect("Discovery timeout B")
            .expect("Service B available");

        let eg1 = EventgroupId::new(0x0001).unwrap();
        let eg2 = EventgroupId::new(0x0002).unwrap();

        // A.eg1 takes the RPC port, A.eg2 gets a dedicated port D.
        let _sub_a1 = proxy_a.subscribe(eg1).await.expect("A.eg1 subscribe");
        let mut sub_a2 = proxy_a.subscribe(eg2).await.expect("A.eg2 subscribe");

        // B's first subscription takes the RPC port; the concurrent second one
        // reuses A's dedicated port D.
        let (b1_result, b2_result) = tokio::join!(proxy_b.subscribe(eg1), proxy_b.subscribe(eg1));
        let mut sub_b1 = b1_result.expect("First B subscribe should succeed");
        let mut sub_b2 = b2_result.expect("Second B subscribe should succeed");

        let b_clone2 = Arc::clone(&b_clone);
        let collect_a2 = async move {
            while let Some(event) = tokio::time::timeout(Duration::from_secs(4), sub_a2.next())
                .await
                .ok()
                .flatten()
            {
                a2_clone.lock().unwrap().push(event.event_id.value());
            }
        };
        let collect_b1 = async move {
            while tokio::time::timeout(Duration::from_secs(4), sub_b1.next())
                .await
                .ok()
                .flatten()
                .is_some()
            {}
        };
        let collect_b2 = async move {
            while let Some(event) = tokio::time::timeout(Duration::from_secs(4), sub_b2.next())
                .await
                .ok()
                .flatten()
            {
                b_clone2.lock().unwrap().push(event.event_id.value());
            }
        };

        tokio::join!(collect_a2, collect_b1, collect_b2);
        Ok(())
    });

    sim.run().unwrap();

    let a2 = a2_events.lock().unwrap().clone();
    let b2 = b_events.lock().unwrap().clone();

    assert!(
        a2.iter().all(|&id| id == 0x8002),
        "A.eg2 must only receive its own events, got {a2:x?}"
    );
    assert!(a2.len() >= 3, "A.eg2 should receive events, got {a2:x?}");
    assert!(
        b2.iter().all(|&id| id == 0x8003) && b2.len() >= 3,
        "Second B subscriber should receive B's events, got {b2:x?}"
    );
}

/// A second concurrent UDP subscription that reuses the shared RPC port while
/// the first one sits on a dedicated fixed-port socket must receive events.
///
/// The first subscription of the service binds a dedicated socket on a fixed
/// port. The concurrent second subscription (any port) reuses the shared RPC
/// endpoint, which this service does not use yet. Its Subscribe must be sent
/// even though it is not the first waiter: the server otherwise only knows the
/// fixed port, whose socket delivers solely to the first subscription.
#[test_log::test]
fn udp_concurrent_subscription_on_rpc_port_after_fixed_port_receives_events() {
    covers!(feat_req_someipsd_576);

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
            .offer(EVENT_SERVICE_ID, InstanceId::Id(0x0001))
            .version(EVENT_SERVICE_VERSION.0, EVENT_SERVICE_VERSION.1)
            .udp()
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
            .preferred_transport(recentip::Transport::Udp)
            .subscribe_ttl(0xFF_FFFF)
            .start_turmoil()
            .await
            .unwrap();

        let fixed_port_policy =
            TransportPolicy::new(vec![TransportPreference::udp().with_port(49777)]);
        let proxy1 = tokio::time::timeout(Duration::from_secs(5), runtime.find(EVENT_SERVICE_ID))
            .await
            .expect("Discovery timeout")
            .expect("Service available")
            .with_transport_policy(fixed_port_policy);
        let proxy2 = tokio::time::timeout(Duration::from_secs(5), runtime.find(EVENT_SERVICE_ID))
            .await
            .expect("Discovery timeout")
            .expect("Service available");

        let eg1 = EventgroupId::new(0x0001).unwrap();

        let (sub1_result, sub2_result) = tokio::join!(proxy1.subscribe(eg1), proxy2.subscribe(eg1));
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
        "Fixed-port subscriber should receive events, got {sub1_count}"
    );
    assert!(
        sub2_count >= 3,
        "Subscriber on the shared RPC port should receive events, got {sub2_count}"
    );
}
