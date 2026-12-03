//! Proxy Teardown Tests (Client Under Test)
//!
//! Tests that dropping a discovered `OfferedService` leaves other discoveries of
//! the same service alone.
//!
//! # Test Setup
//! - Library: Acts as **client** (discovers the service, starts a second
//!   discovery, then drops the first proxy)
//! - Raw socket: Acts as **wire server** (offers, withdraws and re-offers)

use super::helpers::{TEST_SERVICE_ID, build_sd_offer_with_session, parse_sd_message};
use recentip::prelude::*;
use recentip::wire::SdEntryType;

use std::future::IntoFuture;
use std::net::SocketAddr;
use std::time::Duration;

/// Dropping a proxy does not cancel a pending `find()` for the same service.
///
/// The find request a proxy came from is gone once the proxy exists (the
/// matching OfferService removes it), so a teardown sent on drop could only hit
/// a later `find()` with the same criteria.
///
/// # Setup
/// - Wire server answers the first FindService with an offer, withdraws it
///   300 ms later (StopOffer) and re-offers 1.5 s after that
/// - Library client discovers the service, waits for the withdrawal, starts a
///   second `find()` with the same criteria, and drops the first proxy while
///   the second discovery is still pending
///
/// # Expected
/// - The second `find()` resolves with the re-offered service
#[test_log::test]
fn dropping_proxy_keeps_pending_find_for_same_service() {
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(20))
        .build();

    sim.host("wire_server", || async {
        let sd_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30490").await?;
        sd_socket.join_multicast_v4("239.255.0.1".parse().unwrap(), "0.0.0.0".parse().unwrap())?;
        let sd_multicast: SocketAddr = "239.255.0.1:30490".parse().unwrap();
        let my_ip = match turmoil::lookup("wire_server") {
            std::net::IpAddr::V4(ip) => ip,
            std::net::IpAddr::V6(_) => panic!("expected IPv4 address for wire_server"),
        };
        let offer = |ttl, session_id| {
            build_sd_offer_with_session(
                TEST_SERVICE_ID,
                0x0001,
                1,
                0,
                my_ip,
                30509,
                ttl,
                session_id,
                true,
                false,
            )
        };

        // Answer the first FindService for the test service.
        let mut buf = [0u8; 1500];
        loop {
            let (len, _from) = sd_socket.recv_from(&mut buf).await?;
            let Some((_hdr, sd_msg)) = parse_sd_message(&buf[..len]) else {
                continue;
            };
            if sd_msg.entries.iter().any(|e| {
                e.entry_type == SdEntryType::FindService && e.service_id == TEST_SERVICE_ID
            }) {
                break;
            }
        }
        sd_socket.send_to(&offer(3600, 1), sd_multicast).await?;

        tokio::time::sleep(Duration::from_millis(300)).await;
        sd_socket.send_to(&offer(0, 2), sd_multicast).await?;

        tokio::time::sleep(Duration::from_millis(1500)).await;
        sd_socket.send_to(&offer(3600, 3), sd_multicast).await?;

        tokio::time::sleep(Duration::from_secs(5)).await;
        Ok(())
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let runtime = crate::helpers::start_turmoil_runtime("client").await;
        let find = || {
            runtime
                .find(TEST_SERVICE_ID)
                .instance(InstanceId::Id(0x0001))
                .into_future()
        };

        let first = tokio::time::timeout(Duration::from_millis(500), find())
            .await
            .expect("first discovery must complete before the first find repetition")
            .expect("service available");

        tokio::time::timeout(Duration::from_secs(1), async {
            while first.is_offer_alive() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("StopOffer must withdraw the first discovery");

        // Run the second discovery long enough to register its find request.
        let mut second = find();
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut second)
                .await
                .is_err(),
            "second discovery must still be pending before the re-offer"
        );

        drop(first);

        let second = tokio::time::timeout(Duration::from_secs(3), second)
            .await
            .expect("re-offer must resolve the pending discovery")
            .expect("dropping the first proxy must not cancel the pending discovery");
        assert!(second.is_offer_alive());

        drop(second);
        drop(runtime);
        Ok(())
    });

    sim.run().unwrap();
}
