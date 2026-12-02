use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use recentip::config::{TransportPolicy, TransportPreference};
use recentip::{EventId, EventgroupId, InstanceId, OfferedService, Subscription};
use tracing::Instrument;

use super::helpers::{
    TEST_SERVICE_ID, build_sd_offer_with_session, build_sd_subscribe_ack_with_session,
    parse_sd_message,
};

// Wire values for ServiceA
const SERVICE_A_ID: u16 = 0x5674;
const SERVICE_A_VERSION: (u8, u32) = (1, 0);

#[test_log::test]
fn test_subscribe_drop_unsubscribes_in_time() {
    let mut sim = turmoil::Builder::new()
        .max_message_latency(Duration::from_millis(0))
        .simulation_duration(Duration::from_secs(30))
        .build();

    let unsub_send_time = Arc::new(Mutex::new(None));
    let unsub_receive_time = Arc::new(Mutex::new(None));

    let unsub_receive_time_clone = unsub_receive_time.clone();
    sim.host("server", move || {
        let received_unsub = unsub_receive_time_clone.clone();
        async move {
            let runtime = crate::helpers::start_turmoil_runtime("server").await;

            // Offer instance 1
            let mut offering = runtime
                .offer(SERVICE_A_ID, InstanceId::Id(0x0001))
                .version(SERVICE_A_VERSION.0, SERVICE_A_VERSION.1)
                .udp()
                .start()
                .await
                .unwrap();

            let event_handle = offering
                .event(EventId::new(0x8001).unwrap())
                .eventgroup(EventgroupId::new(1).unwrap())
                .create()
                .await
                .unwrap();

            loop {
                event_handle.notify("test".as_bytes()).await.unwrap();
                let target = tokio::time::Instant::now() + Duration::from_secs(1);
                let mut remaining = target - tokio::time::Instant::now();
                while remaining.as_secs_f32() > 0.0 {
                    if let Ok(Some(event)) = tokio::time::timeout(remaining, offering.next()).await
                    {
                        match event {
                            recentip::ServiceEvent::Unsubscribe { .. } => {
                                received_unsub
                                    .lock()
                                    .unwrap()
                                    .replace(tokio::time::Instant::now());
                            }
                            _ => {}
                        }
                    }
                    remaining = target - tokio::time::Instant::now();
                }
            }
        }
    });

    let unsub_send_time_clone = unsub_send_time.clone();
    sim.client("client", async move {
        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let service = runtime
            .find(SERVICE_A_ID)
            .instance(InstanceId::Id(1))
            .await
            .unwrap();

        let mut subscription = service
            .subscribe(EventgroupId::new(1).unwrap())
            .await
            .unwrap();

        let _event = subscription.next().await.unwrap();

        drop(subscription);
        unsub_send_time_clone
            .lock()
            .unwrap()
            .replace(tokio::time::Instant::now());

        tokio::time::sleep(Duration::from_secs(5)).await;

        runtime.shutdown().await;

        tokio::time::sleep(Duration::from_secs(5)).await;

        Ok(())
    });

    sim.run().unwrap();
    let unsub_delay =
        unsub_receive_time.lock().unwrap().unwrap() - unsub_send_time.lock().unwrap().unwrap();
    let delay_expectation = Duration::from_millis(105);

    assert!(
        unsub_delay < delay_expectation,
        "Unsubscribe delay too high: {:?} > {:?}",
        unsub_delay,
        delay_expectation
    );
}

/// SubscribeEventgroup entries seen by the wire server.
#[derive(Default)]
struct WireSubscribeLog {
    /// Eventgroups for which a StopSubscribeEventgroup (TTL=0) arrived
    stopped: BTreeSet<u16>,
    /// SubscribeEventgroup (TTL>0) entries received after the first StopSubscribe, per eventgroup
    renewed_after_stop: BTreeMap<u16, usize>,
}

/// Simulation for [`serve_offers_and_ack_subscribes`] with many eventgroups.
///
/// The wire server ACKs each eventgroup in its own datagram. Zero latency keeps them in
/// order (reordered unicast sessions with the reboot flag set look like a server reboot),
/// and the client socket must buffer more than turmoil's default 64 datagrams.
fn many_eventgroups_sim() -> turmoil::Sim<'static> {
    turmoil::Builder::new()
        .max_message_latency(Duration::from_millis(0))
        .udp_capacity(256)
        .simulation_duration(Duration::from_secs(30))
        .build()
}

/// Wire-level server: offers [`TEST_SERVICE_ID`] cyclically (1 s, TTL 3), ACKs every
/// SubscribeEventgroup in its own datagram and records the entries in `log`.
async fn serve_offers_and_ack_subscribes(log: Arc<Mutex<WireSubscribeLog>>) -> turmoil::Result {
    let my_ip: std::net::Ipv4Addr = turmoil::lookup("wire_server").to_string().parse().unwrap();
    let sd_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30490").await?;
    sd_socket.join_multicast_v4("239.255.0.1".parse().unwrap(), "0.0.0.0".parse().unwrap())?;
    let sd_multicast: std::net::SocketAddr = "239.255.0.1:30490".parse().unwrap();

    let mut buf = [0u8; 65535];
    let mut last_offer = tokio::time::Instant::now() - Duration::from_secs(10);
    let mut next_multicast_session_id: u16 = 1;
    let mut next_unicast_session_id: u16 = 1;

    loop {
        if last_offer.elapsed() >= Duration::from_secs(1) {
            let offer = build_sd_offer_with_session(
                TEST_SERVICE_ID,
                0x0001,
                1,
                0,
                my_ip,
                30509,
                3,
                next_multicast_session_id,
                next_multicast_session_id == 1,
                false,
            );
            next_multicast_session_id += 1;
            sd_socket.send_to(&offer, sd_multicast).await?;
            last_offer = tokio::time::Instant::now();
        }

        let Ok(Ok((len, from))) =
            tokio::time::timeout(Duration::from_millis(100), sd_socket.recv_from(&mut buf)).await
        else {
            continue;
        };
        let Some((_header, sd_msg)) = parse_sd_message(&buf[..len]) else {
            continue;
        };
        for entry in &sd_msg.entries {
            if entry.entry_type != recentip::wire::SdEntryType::SubscribeEventgroup
                || entry.service_id != TEST_SERVICE_ID
            {
                continue;
            }
            if entry.ttl == 0 {
                log.lock().unwrap().stopped.insert(entry.eventgroup_id);
                continue;
            }
            {
                let mut log = log.lock().unwrap();
                if !log.stopped.is_empty() {
                    *log.renewed_after_stop
                        .entry(entry.eventgroup_id)
                        .or_default() += 1;
                }
            }
            let ack = build_sd_subscribe_ack_with_session(
                entry.service_id,
                entry.instance_id,
                entry.major_version,
                entry.eventgroup_id,
                entry.ttl,
                next_unicast_session_id,
            );
            next_unicast_session_id += 1;
            sd_socket.send_to(&ack, from).await?;
        }
    }
}

/// Find the service offered by [`serve_offers_and_ack_subscribes`].
async fn find_wire_service(
    runtime: &recentip::SomeIp<
        turmoil::net::UdpSocket,
        turmoil::net::TcpStream,
        turmoil::net::TcpListener,
    >,
) -> OfferedService {
    crate::helpers::discover(
        runtime
            .find(TEST_SERVICE_ID)
            .instance(InstanceId::Id(0x0001)),
    )
    .await
}

/// Subscribe to eventgroups `1..=count` of `proxy` in one `Subscription`.
async fn subscribe_eventgroups(proxy: &OfferedService, count: u16) -> Subscription {
    let mut builder = proxy.subscribe(EventgroupId::new(1).unwrap());
    for eventgroup in 2..=count {
        builder = builder.and(EventgroupId::new(eventgroup).unwrap());
    }
    tokio::time::timeout(Duration::from_secs(5), builder)
        .await
        .expect("Subscribe timeout")
        .expect("Subscribe should succeed")
}

/// Dropping a `Subscription` sends StopSubscribeEventgroup for every one of its
/// eventgroups, even when it holds more eventgroups than the runtime's command
/// channel (64 slots) can queue. `Drop` runs synchronously, so on a current-thread
/// runtime (turmoil) the event loop cannot drain the channel during the drop.
///
/// Setup:
/// - Wire-level server offers cyclically (1 s, TTL 3) and ACKs every SubscribeEventgroup
/// - Client subscribes to eventgroups 1..=65 in one `Subscription`, drops it and stays alive
/// - Server records the StopSubscribe entries and any SubscribeEventgroup after them
#[test_log::test]
fn test_drop_unsubscribes_all_eventgroups_beyond_command_channel_capacity() {
    const EVENTGROUP_COUNT: u16 = 65;

    let mut sim = many_eventgroups_sim();

    let log = Arc::new(Mutex::new(WireSubscribeLog::default()));
    let log_server = Arc::clone(&log);
    sim.host("wire_server", move || {
        serve_offers_and_ack_subscribes(Arc::clone(&log_server))
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::turmoil_builder("client")
            .subscribe_ttl(5)
            .start_turmoil()
            .await
            .unwrap();

        let proxy = find_wire_service(&runtime).await;
        let subscription = subscribe_eventgroups(&proxy, EVENTGROUP_COUNT).await;

        // Drop between two offers so no renewal is in flight
        tokio::time::sleep(Duration::from_millis(1500)).await;
        drop(subscription);

        // Stay alive across several cyclic offers
        tokio::time::sleep(Duration::from_secs(8)).await;

        Ok(())
    });

    sim.run().unwrap();

    let log = log.lock().unwrap();
    let missing: Vec<u16> = (1..=EVENTGROUP_COUNT)
        .filter(|eventgroup| !log.stopped.contains(eventgroup))
        .collect();
    assert!(
        missing.is_empty() && log.renewed_after_stop.is_empty(),
        "StopSubscribe received for {} eventgroups; missing: {:?}. \
         SubscribeEventgroup entries received after the drop: {:?}",
        log.stopped.len(),
        missing,
        log.renewed_after_stop
    );
}

/// Dropping a `Subscription` and subscribing again right away on the same fixed local
/// port succeeds: the runtime applies the dropped subscription's unsubscribes before
/// the new Subscribe, so the port is free by then.
///
/// The dropped subscription holds many eventgroups. Each is a separately queued
/// unsubscribe that the new Subscribe could overtake if that ordering were lost, so
/// such a regression fails this test reliably instead of occasionally.
#[test_log::test]
fn test_resubscribe_on_fixed_port_right_after_dropping_many_eventgroups_succeeds() {
    const EVENTGROUP_COUNT: u16 = 200;
    const CLIENT_PORT: u16 = 49700;

    let mut sim = many_eventgroups_sim();
    sim.host("wire_server", || {
        serve_offers_and_ack_subscribes(Arc::default())
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::turmoil_builder("client")
            .transport_policy(TransportPolicy::new(vec![
                TransportPreference::udp().with_port(CLIENT_PORT),
            ]))
            .start_turmoil()
            .await
            .unwrap();

        let proxy = find_wire_service(&runtime).await;
        let subscription = subscribe_eventgroups(&proxy, EVENTGROUP_COUNT).await;

        drop(subscription);
        let resubscribed = tokio::time::timeout(
            Duration::from_secs(5),
            proxy.subscribe(EventgroupId::new(1).unwrap()),
        )
        .await
        .expect("Re-subscribe timeout");
        if let Err(e) = resubscribed {
            panic!(
                "re-subscribing on fixed port {CLIENT_PORT} right after dropping a \
                 {EVENTGROUP_COUNT}-eventgroup subscription must succeed, got: {e}"
            );
        }

        Ok(())
    });

    sim.run().unwrap();
}

#[test_log::test]
fn test_two_subscribers_one_drops() {
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", move || {
        async move {
            let runtime = crate::helpers::start_turmoil_runtime("server").await;

            // Offer instance 1
            let mut offering = runtime
                .offer(SERVICE_A_ID, InstanceId::Id(0x0001))
                .version(SERVICE_A_VERSION.0, SERVICE_A_VERSION.1)
                .udp()
                .start()
                .await
                .unwrap();

            let event_handle = offering
                .event(EventId::new(0x8001).unwrap())
                .eventgroup(EventgroupId::new(1).unwrap())
                .create()
                .await
                .unwrap();

            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                tracing::info!("Server: Sending event");
                event_handle.notify("test".as_bytes()).await.unwrap();
                if let Ok(Some(event)) =
                    tokio::time::timeout(Duration::from_millis(10), offering.next()).await
                {
                    match event {
                        recentip::ServiceEvent::Unsubscribe { .. } => {
                            tracing::info!("Server: Received unsubscribe");
                        }
                        _ => {}
                    }
                }
            }
        }
    });

    sim.client("client", async move {
        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let service = runtime
            .find(SERVICE_A_ID)
            .instance(InstanceId::Id(1))
            .await
            .unwrap();

        let flow1 = async {
            let mut subscription = service
                .subscribe(EventgroupId::new(1).unwrap())
                .await
                .unwrap();

            let now = tokio::time::Instant::now();
            while now.elapsed() < Duration::from_secs(5) {
                let _event = subscription.next().await.unwrap();
                tracing::info!("Received event in flow 1");
            }

            drop(subscription);
        };
        let flow2 = async {
            let mut subscription = service
                .subscribe(EventgroupId::new(1).unwrap())
                .await
                .unwrap();

            let mut event_count = 0;
            let now = tokio::time::Instant::now();
            while now.elapsed() < Duration::from_secs(15) {
                let _event = subscription.next().await.unwrap();
                tracing::info!("Received event in flow 2");
                event_count += 1;
            }
            assert!(
                event_count > 14,
                "Did not receive enough events: {}",
                event_count
            );
        };

        let _t = tokio::join!(flow1, flow2);

        runtime.shutdown().await;

        Ok(())
    });

    sim.run().unwrap();
}

#[test_log::test]
fn test_dangling_subscription_cannot_unsubscribe() {
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", move || {
        async move {
            let runtime = crate::helpers::start_turmoil_runtime("server").await;

            // Offer instance 1
            let mut offering = runtime
                .offer(SERVICE_A_ID, InstanceId::Id(0x0001))
                .version(SERVICE_A_VERSION.0, SERVICE_A_VERSION.1)
                .udp()
                .start()
                .await
                .unwrap();

            let event_handle = offering
                .event(EventId::new(0x8001).unwrap())
                .eventgroup(EventgroupId::new(1).unwrap())
                .create()
                .await
                .unwrap();

            for i in 0..10 {
                tokio::time::sleep(Duration::from_secs(1)).await;
                tracing::info!("Server: Sending event 1.{i}");
                event_handle.notify("test".as_bytes()).await.unwrap();
                if let Ok(Some(event)) =
                    tokio::time::timeout(Duration::from_millis(10), offering.next()).await
                {
                    match event {
                        recentip::ServiceEvent::Unsubscribe { .. } => {
                            tracing::info!("Server: Received unsubscribe");
                        }
                        _ => {}
                    }
                }
            }

            tracing::info!("Server: Dropping offering to stop offering");
            drop(offering);
            tokio::time::sleep(Duration::from_secs(4)).await;

            tracing::info!("Server: Re-offering service");
            let mut offering2 = runtime
                .offer(SERVICE_A_ID, InstanceId::Id(0x0001))
                .version(SERVICE_A_VERSION.0, SERVICE_A_VERSION.1)
                .udp()
                .start()
                .await
                .unwrap();

            let event_handle2 = offering2
                .event(EventId::new(0x8001).unwrap())
                .eventgroup(EventgroupId::new(1).unwrap())
                .create()
                .await
                .unwrap();

            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                tracing::info!("Server: Sending event");
                event_handle2.notify("test".as_bytes()).await.unwrap();
                if let Ok(Some(event)) =
                    tokio::time::timeout(Duration::from_millis(10), offering2.next()).await
                {
                    match event {
                        recentip::ServiceEvent::Unsubscribe { .. } => {
                            tracing::info!("Server: Received unsubscribe");
                        }
                        _ => {}
                    }
                }
            }
        }
    });

    sim.client("client", async move {
        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let service = runtime
            .find(SERVICE_A_ID).instance(InstanceId::Id(1))

            .await
            .unwrap();

        let mut subscription1 = service
            .subscribe(EventgroupId::new(1).unwrap())
            .await
            .unwrap();
        tracing::info!("Subscription 1 established");

        while let Some(_) = tokio::time::timeout(Duration::from_secs(5), subscription1.next()).await.expect("This should not time out. When the server stops sending events, we should get None as a result of the StopOffer.") {
            tracing::info!("Received event for sub1");
        }
        tracing::info!("Sub1 seems dead");

        // Wait for the server to re-offer the service before trying to subscribe again
        // The server has a 4-second delay between dropping the offering and re-offering
        tokio::time::sleep(Duration::from_secs(5)).await;

        tracing::info!("Trying to subscribe again after dangling subscription");
        let mut subscription2 = service
            .subscribe(EventgroupId::new(1).unwrap())
            .await
            .unwrap();
        tracing::info!("Subscription 2 established");

        let mut event_count = 0;
        let now = tokio::time::Instant::now();
        while now.elapsed() < Duration::from_secs(5) {
            let _event = subscription2.next().await.unwrap();
            tracing::info!("Received event in flow 1");
            event_count += 1;
        }
        tracing::info!("Received {} events in flow 1", event_count);
        tracing::info!("Dropping subscription 1");
        drop(subscription1);
        while now.elapsed() < Duration::from_secs(10) {
            let _event = subscription2.next().await.unwrap();
            tracing::info!("Received event in flow 1");
            event_count += 1;
        }
        assert!(event_count > 8, "Did not receive enough events: {}", event_count);

        runtime.shutdown().await;

        Ok(())
    });

    sim.run().unwrap();
}

/// A subscription served by a dedicated UDP socket (fixed client port) must end
/// (`next()` returns `None`) when the server stops offering, and the runtime must
/// release the socket, even while the application still holds the `Subscription`.
#[test_log::test]
fn test_stop_offer_ends_dedicated_socket_subscription() {
    use recentip::config::{TransportPolicy, TransportPreference};

    const CLIENT_PORT: u16 = 49634;

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", move || async move {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        let offering = runtime
            .offer(SERVICE_A_ID, InstanceId::Id(0x0001))
            .version(SERVICE_A_VERSION.0, SERVICE_A_VERSION.1)
            .udp()
            .start()
            .await
            .unwrap();

        let event_handle = offering
            .event(EventId::new(0x8001).unwrap())
            .eventgroup(EventgroupId::new(1).unwrap())
            .create()
            .await
            .unwrap();

        for _ in 0..6 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            event_handle.notify("test".as_bytes()).await.unwrap();
        }
        // No datagram may follow the StopOffer: the socket must be released without one.
        tokio::time::sleep(Duration::from_millis(500)).await;

        tracing::info!("Server: Dropping offering to stop offering");
        drop(event_handle);
        drop(offering);
        // Keep the runtime alive so the StopOffer is sent.
        tokio::time::sleep(Duration::from_secs(60)).await;
        Ok(())
    });

    sim.client("client", async move {
        let runtime = crate::helpers::turmoil_builder("client")
            .transport_policy(TransportPolicy::new(vec![
                TransportPreference::udp().with_port(CLIENT_PORT),
            ]))
            .start_turmoil()
            .await
            .unwrap();

        let service = runtime
            .find(SERVICE_A_ID)
            .instance(InstanceId::Id(1))
            .await
            .unwrap();

        let mut subscription = service
            .subscribe(EventgroupId::new(1).unwrap())
            .await
            .unwrap();

        let mut event_count = 0;
        while tokio::time::timeout(Duration::from_secs(5), subscription.next())
            .await
            .expect("next() must return None after the server stops offering")
            .is_some()
        {
            event_count += 1;
        }
        assert!(event_count > 0, "no event arrived on the dedicated socket");

        // The socket task ends on its next poll once the subscription has ended.
        // Turmoil binds every UDP socket to the unspecified address.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let rebound =
            turmoil::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, CLIENT_PORT)).await;
        assert!(
            rebound.is_ok(),
            "port {CLIENT_PORT} still bound after StopOffer: {rebound:?}"
        );

        drop(subscription);
        runtime.shutdown().await;
        Ok(())
    });

    sim.run().unwrap();
}

/// A `subscribe()` future cancelled after its Subscribe command was sent never yields a
/// `Subscription`, so no Unsubscribe is sent. Its dedicated socket must still be released
/// once the event receiver is dropped, without waiting for a datagram.
#[test_log::test]
fn test_cancelled_subscribe_releases_dedicated_socket() {
    use recentip::config::{TransportPolicy, TransportPreference};

    const CLIENT_PORT: u16 = 49635;

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", move || async move {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;
        let _offering = runtime
            .offer(SERVICE_A_ID, InstanceId::Id(0x0001))
            .version(SERVICE_A_VERSION.0, SERVICE_A_VERSION.1)
            .udp()
            .start()
            .await
            .unwrap();
        // Never notify: no datagram may end the client's socket task.
        tokio::time::sleep(Duration::from_secs(60)).await;
        Ok(())
    });

    sim.client("client", async move {
        let runtime = crate::helpers::turmoil_builder("client")
            .transport_policy(TransportPolicy::new(vec![
                TransportPreference::udp().with_port(CLIENT_PORT),
            ]))
            .start_turmoil()
            .await
            .unwrap();

        let service = runtime
            .find(SERVICE_A_ID)
            .instance(InstanceId::Id(1))
            .await
            .unwrap();

        let cancelled = tokio::time::timeout(
            Duration::from_millis(1),
            service.subscribe(EventgroupId::new(1).unwrap()).subscribe(),
        )
        .await;
        assert!(
            cancelled.is_err(),
            "subscribe() must still be awaiting its ACK"
        );

        tokio::time::sleep(Duration::from_secs(3)).await;
        let rebound =
            turmoil::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, CLIENT_PORT)).await;
        assert!(
            rebound.is_ok(),
            "port {CLIENT_PORT} still bound after subscribe() was cancelled: {rebound:?}"
        );

        runtime.shutdown().await;
        Ok(())
    });

    sim.run().unwrap();
}

#[test_log::test]
fn test_two_subscribers_get_events() {
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", move || {
        async move {
            let runtime = crate::helpers::start_turmoil_runtime("server").await;

            // Offer instance 1
            let mut offering = runtime
                .offer(SERVICE_A_ID, InstanceId::Id(0x0001))
                .version(SERVICE_A_VERSION.0, SERVICE_A_VERSION.1)
                .udp()
                .start()
                .await
                .unwrap();

            let event_handle = offering
                .event(EventId::new(0x8001).unwrap())
                .eventgroup(EventgroupId::new(1).unwrap())
                .create()
                .await
                .unwrap();

            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                tracing::info!("Server: Sending event");
                event_handle.notify("test".as_bytes()).await.unwrap();
                if let Ok(Some(event)) =
                    tokio::time::timeout(Duration::from_millis(10), offering.next()).await
                {
                    match event {
                        recentip::ServiceEvent::Unsubscribe { .. } => {
                            tracing::info!("Server: Received unsubscribe");
                        }
                        _ => {}
                    }
                }
            }
        }
    });

    sim.client("client", async move {
        async fn subscribe_and_listen(service: OfferedService) {
            tracing::info!("Starting subscription flow");
            let mut subscription = service
                .subscribe(EventgroupId::new(1).unwrap())
                .await
                .unwrap();

            let now = tokio::time::Instant::now();
            let mut event_count = 0;
            while now.elapsed() < Duration::from_secs(15) {
                let _event = subscription.next().await.unwrap();
                tracing::info!("Received event in flow");
                event_count += 1;
            }
            assert!(
                event_count > 12,
                "Did not receive enough events: {}",
                event_count
            );
        }

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let service = runtime
            .find(SERVICE_A_ID)
            .instance(InstanceId::Id(1))
            .await
            .unwrap();

        let flow1 = subscribe_and_listen(service.clone()).instrument(tracing::info_span!("flow1"));
        let flow2 = subscribe_and_listen(service.clone()).instrument(tracing::info_span!("flow2"));
        let _t = tokio::join!(flow1, flow2);

        runtime.shutdown().await;

        Ok(())
    });

    sim.run().unwrap();
}

/// `drop(subscription); runtime.shutdown().await` back to back must still send the
/// StopSubscribeEventgroup (TTL=0) promised by `Subscription`'s drop contract.
///
/// The drop queues the StopSubscribe for unicast SD clustering; shutdown runs before
/// the clustering deadline fires and must flush that queue instead of discarding it.
#[test_log::test]
fn test_subscribe_drop_then_shutdown_sends_stop_subscribe() {
    // (eventgroup_id, ttl) of every SubscribeEventgroup entry the wire server receives
    let subscribe_entries: Arc<Mutex<Vec<(u16, u32)>>> = Arc::new(Mutex::new(Vec::new()));

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    let subscribe_entries_server = Arc::clone(&subscribe_entries);
    sim.host("wire_server", move || {
        let subscribe_entries = Arc::clone(&subscribe_entries_server);
        async move {
            let my_ip: std::net::Ipv4Addr =
                turmoil::lookup("wire_server").to_string().parse().unwrap();

            let sd_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30490").await?;
            sd_socket
                .join_multicast_v4("239.255.0.1".parse().unwrap(), "0.0.0.0".parse().unwrap())?;
            let sd_multicast: SocketAddr = "239.255.0.1:30490".parse().unwrap();

            let mut buf = [0u8; 1500];
            let mut last_offer = tokio::time::Instant::now() - Duration::from_secs(10);
            let mut next_multicast_session_id = 1;
            let mut next_unicast_session_id = 1;
            loop {
                if last_offer.elapsed() >= Duration::from_millis(500) {
                    let offer = build_sd_offer_with_session(
                        TEST_SERVICE_ID,
                        0x0001,
                        1,
                        0,
                        my_ip,
                        30509,
                        10,
                        next_multicast_session_id,
                        true,  // reboot_flag
                        false, // unicast_flag (multicast)
                    );
                    next_multicast_session_id += 1;
                    sd_socket.send_to(&offer, sd_multicast).await?;
                    last_offer = tokio::time::Instant::now();
                }
                let Ok(Ok((len, from))) =
                    tokio::time::timeout(Duration::from_millis(100), sd_socket.recv_from(&mut buf))
                        .await
                else {
                    continue;
                };
                let Some((_header, sd_msg)) = parse_sd_message(&buf[..len]) else {
                    continue;
                };
                for entry in &sd_msg.entries {
                    // SubscribeEventgroup = 0x06; TTL=0 is StopSubscribeEventgroup
                    if entry.entry_type as u8 != 0x06 || entry.service_id != TEST_SERVICE_ID {
                        continue;
                    }
                    subscribe_entries
                        .lock()
                        .unwrap()
                        .push((entry.eventgroup_id, entry.ttl));
                    if entry.ttl > 0 {
                        let ack = build_sd_subscribe_ack_with_session(
                            entry.service_id,
                            entry.instance_id,
                            entry.major_version,
                            entry.eventgroup_id,
                            entry.ttl,
                            next_unicast_session_id,
                        );
                        next_unicast_session_id += 1;
                        sd_socket.send_to(&ack, from).await?;
                    }
                }
            }
        }
    });

    sim.client("client", async move {
        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let service = tokio::time::timeout(
            Duration::from_secs(5),
            runtime
                .find(TEST_SERVICE_ID)
                .instance(InstanceId::Id(0x0001)),
        )
        .await
        .expect("Discovery timeout")
        .expect("Service available");

        let subscription = tokio::time::timeout(
            Duration::from_secs(5),
            service.subscribe(EventgroupId::new(1).unwrap()),
        )
        .await
        .expect("Subscribe timeout")
        .expect("Subscribe should succeed");

        drop(subscription);
        runtime.shutdown().await;

        // Give the wire server time to receive anything the client sent before exiting
        tokio::time::sleep(Duration::from_secs(1)).await;

        Ok(())
    });

    sim.run().unwrap();

    let entries = subscribe_entries.lock().unwrap();
    assert!(
        entries.contains(&(1, 0)),
        "Server must receive StopSubscribeEventgroup (TTL=0) for eventgroup 1 \
         when the subscription is dropped right before shutdown; received (eventgroup, ttl): {:?}",
        *entries
    );
}
