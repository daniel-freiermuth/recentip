//! Teardown Ordering Tests (Server Under Test)
//!
//! Dropping a `ServiceOffering` sends its StopOffer on a dedicated teardown
//! path. These tests verify that this path never overtakes commands the
//! application enqueued before the drop.
//!
//! # Test Setup
//! - Library: Acts as **server** (offers service, sends events, drops offering)
//! - Raw socket: Acts as **client** (subscribes via raw SD, records notifications)

use super::helpers::{build_sd_subscribe_with_udp_endpoint, parse_header, parse_sd_message};
use recentip::prelude::*;

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SERVICE_ID: u16 = 0x1234;
const SERVICE_MAJOR: u8 = 1;
const EVENT_ID: u16 = 0x8001;
const EVENT_PORT: u16 = 40001;

/// A notification accepted by `notify()` before the offering is dropped must
/// still go out on the wire: the drop's StopOffer may not overtake it.
#[test_log::test]
fn notify_accepted_before_offering_drop_is_sent() {
    let received = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let received_clone = Arc::clone(&received);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        let mut offering = runtime
            .offer(SERVICE_ID, InstanceId::Id(0x0001))
            .version(SERVICE_MAJOR, 0)
            .udp()
            .start()
            .await
            .unwrap();
        let event = offering
            .event(EventId::new(EVENT_ID).unwrap())
            .eventgroup(EventgroupId::new(0x0001).unwrap())
            .create()
            .await
            .unwrap();

        tokio::time::timeout(
            Duration::from_secs(5),
            crate::helpers::wait_for_subscription(&mut offering),
        )
        .await
        .expect("Timeout waiting for subscription")
        .expect("Sub expected");

        event.notify(b"last").await.unwrap();
        drop(offering);

        tokio::time::sleep(Duration::from_secs(2)).await;
        Ok(())
    });

    sim.client("raw_client", async move {
        let sd_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30490").await?;
        sd_socket.join_multicast_v4("239.255.0.1".parse().unwrap(), "0.0.0.0".parse().unwrap())?;
        let event_socket = turmoil::net::UdpSocket::bind(("0.0.0.0", EVENT_PORT)).await?;

        let mut buf = [0u8; 1500];
        let mut server_sd_endpoint: Option<SocketAddr> = None;
        for _ in 0..100 {
            if let Ok(Ok((len, from))) =
                tokio::time::timeout(Duration::from_millis(100), sd_socket.recv_from(&mut buf))
                    .await
                && let Some((_header, sd_msg)) = parse_sd_message(&buf[..len])
                && sd_msg
                    .entries
                    .iter()
                    .any(|e| e.entry_type as u8 == 0x01 && e.ttl > 0 && e.service_id == SERVICE_ID)
            {
                server_sd_endpoint = Some(SocketAddr::new(from.ip(), 30490));
                break;
            }
        }
        let server_sd_ep = server_sd_endpoint.expect("Should discover the offer");

        let client_ip: std::net::Ipv4Addr =
            turmoil::lookup("raw_client").to_string().parse().unwrap();
        let subscribe = build_sd_subscribe_with_udp_endpoint(
            SERVICE_ID,
            0x0001,
            SERVICE_MAJOR,
            0x0001,
            0x00FF_FFFF,
            client_ip,
            EVENT_PORT,
            0x0001,
        );
        sd_socket.send_to(&subscribe, server_sd_ep).await?;

        while let Ok(Ok((len, _from))) =
            tokio::time::timeout(Duration::from_secs(2), event_socket.recv_from(&mut buf)).await
        {
            let data = &buf[..len];
            if let Some(header) = parse_header(data)
                && header.method_id == EVENT_ID
            {
                received_clone.lock().unwrap().push(data[16..].to_vec());
            }
        }
        Ok(())
    });

    sim.run().unwrap();

    assert_eq!(
        *received.lock().unwrap(),
        vec![b"last".to_vec()],
        "notification accepted before the drop must be sent"
    );
}
