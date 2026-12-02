//! Proxy Teardown Tests (Client Under Test)
//!
//! Tests that dropping a discovered `OfferedService` withdraws the client's
//! interest in the service on the wire.
//!
//! # Test Setup
//! - Library: Acts as **client** (finds the service, then drops the proxy)
//! - Raw socket: Acts as **wire server** (answers FindService, counts them)

use super::helpers::{TEST_SERVICE_ID, build_sd_offer_with_session, parse_sd_message};
use recentip::prelude::*;
use recentip::wire::SdEntryType;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

/// Dropping a discovered proxy stops the remaining FindService repetitions.
///
/// # Setup
/// - Wire server answers the first FindService with an OfferService
/// - Library client discovers the service and drops the proxy immediately,
///   keeping its runtime alive for longer than all find repetitions would take
///
/// # Expected
/// - Only the initial FindService is ever sent; no repetitions follow the drop
#[test_log::test]
fn dropping_discovered_proxy_stops_find_repetitions() {
    let finds_seen = Arc::new(AtomicUsize::new(0));
    let finds_server = Arc::clone(&finds_seen);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(20))
        .build();

    sim.host("wire_server", move || {
        let finds = Arc::clone(&finds_server);

        async move {
            let sd_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30490").await?;
            sd_socket
                .join_multicast_v4("239.255.0.1".parse().unwrap(), "0.0.0.0".parse().unwrap())?;
            let sd_multicast: SocketAddr = "239.255.0.1:30490".parse().unwrap();
            let my_ip = match turmoil::lookup("wire_server") {
                std::net::IpAddr::V4(ip) => ip,
                std::net::IpAddr::V6(_) => panic!("expected IPv4 address for wire_server"),
            };

            let mut buf = [0u8; 1500];
            let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
            let mut offered = false;

            while tokio::time::Instant::now() < deadline {
                let Ok(Ok((len, _from))) =
                    tokio::time::timeout(Duration::from_millis(100), sd_socket.recv_from(&mut buf))
                        .await
                else {
                    continue;
                };
                let Some((_hdr, sd_msg)) = parse_sd_message(&buf[..len]) else {
                    continue;
                };
                let find_count = sd_msg
                    .entries
                    .iter()
                    .filter(|e| {
                        e.entry_type == SdEntryType::FindService && e.service_id == TEST_SERVICE_ID
                    })
                    .count();
                if find_count == 0 {
                    continue;
                }
                finds.fetch_add(find_count, Ordering::SeqCst);

                if !offered {
                    let offer = build_sd_offer_with_session(
                        TEST_SERVICE_ID,
                        0x0001,
                        1,
                        0,
                        my_ip,
                        30509,
                        3600,
                        1,
                        true,
                        false,
                    );
                    sd_socket.send_to(&offer, sd_multicast).await?;
                    offered = true;
                }
            }
            Ok(())
        }
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let proxy = tokio::time::timeout(
            Duration::from_millis(500),
            runtime
                .find(TEST_SERVICE_ID)
                .instance(InstanceId::Id(0x0001)),
        )
        .await
        .expect("discovery must complete before the first find repetition")
        .expect("service available");
        drop(proxy);

        // Outlast every remaining find repetition with the runtime still alive.
        tokio::time::sleep(Duration::from_secs(5)).await;
        drop(runtime);
        Ok(())
    });

    sim.run().unwrap();

    assert_eq!(
        finds_seen.load(Ordering::SeqCst),
        1,
        "dropping the proxy must stop the FindService repetitions"
    );
}
