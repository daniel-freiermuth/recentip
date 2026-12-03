//! FindService Phase Tests (Client Under Test)
//!
//! Tests that verify the client stops sending FindService entries once the
//! corresponding OfferService has been received.
//!
//! # Test Setup
//! - Library: Acts as **client** (finds the service and keeps the proxy)
//! - Raw socket: Acts as **wire server** (answers the first FindService with an
//!   offer and counts every FindService it sees)
//!
//! # Requirements Covered
//! - feat_req_someipsd_867: Sending FindService stops after the OfferService arrives
//! - feat_req_someipsd_812: The Client shall stop finding a service if the OfferService arrives
//! - feat_req_someipsd_238: FindService is only sent while no valid OfferService is known

use super::helpers::{TEST_SERVICE_ID, build_sd_offer_with_session, covers, parse_sd_message};
use recentip::prelude::*;
use recentip::wire::SdEntryType;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

/// feat_req_someipsd_867: Client stops sending FindService after receiving the offer
///
/// Sending FindService entries shall be stopped after receiving the corresponding
/// OfferService entries by jumping to the Main Phase in which no FindService entries
/// are sent.
///
/// # Setup
/// - Wire server answers the first FindService with one multicast OfferService
///   (TTL 3600s, so the offer stays valid for the whole test)
/// - Library client awaits `find()` and keeps the proxy alive
///
/// # Expected
/// - No FindService for the service reaches the wire after `find()` resolved,
///   even across several `cyclic_offer_delay` periods (find repetition interval)
#[test_log::test]
fn client_stops_find_service_after_offer_received() {
    covers!(
        feat_req_someipsd_867,
        feat_req_someipsd_812,
        feat_req_someipsd_238
    );

    let finds_seen = Arc::new(AtomicUsize::new(0));
    let finds_server = Arc::clone(&finds_seen);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(15))
        .build();

    // Wire server: answers the first FindService with a long-lived offer, then only
    // counts FindService entries for the test service.
    sim.host("wire_server", move || {
        let finds_seen = Arc::clone(&finds_server);

        async move {
            let server_ip = crate::helpers::ipv4(turmoil::lookup("wire_server"));
            let sd_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30490").await?;
            sd_socket
                .join_multicast_v4("239.255.0.1".parse().unwrap(), "0.0.0.0".parse().unwrap())?;
            let sd_multicast: SocketAddr = "239.255.0.1:30490".parse().unwrap();

            let mut buf = [0u8; 1500];
            let mut offered = false;

            loop {
                let (len, from) = sd_socket.recv_from(&mut buf).await?;
                let Some((_header, sd_msg)) = parse_sd_message(&buf[..len]) else {
                    continue;
                };

                for entry in &sd_msg.entries {
                    if entry.entry_type != SdEntryType::FindService
                        || entry.service_id != TEST_SERVICE_ID
                    {
                        continue;
                    }

                    let count = finds_seen.fetch_add(1, Ordering::SeqCst) + 1;
                    eprintln!("[wire_server] FindService #{count} from {from}");

                    if !offered {
                        let offer = build_sd_offer_with_session(
                            TEST_SERVICE_ID,
                            0x0001,
                            1, // major_version
                            0, // minor_version
                            server_ip,
                            30509,
                            3600,
                            1,
                            true,  // reboot flag (first message)
                            false, // multicast offer
                        );
                        sd_socket.send_to(&offer, sd_multicast).await?;
                        offered = true;
                    }
                }
            }
        }
    });

    // Library client: finds the service and keeps the proxy alive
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
        .expect("find() timed out")
        .expect("service should be discovered");
        let finds_until_discovery = finds_seen.load(Ordering::SeqCst);

        // Well beyond DEFAULT_FIND_REPETITIONS * cyclic_offer_delay (3 * 1000ms)
        tokio::time::sleep(Duration::from_secs(5)).await;

        let finds_after_discovery = finds_seen.load(Ordering::SeqCst) - finds_until_discovery;
        assert_eq!(
            finds_after_discovery, 0,
            "Client must stop sending FindService once the OfferService was received \
             (feat_req_someipsd_867)"
        );

        drop(proxy);
        Ok(())
    });

    sim.run().unwrap();
}
