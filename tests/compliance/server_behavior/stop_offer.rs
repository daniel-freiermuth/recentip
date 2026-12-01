//! Shutdown StopOffer Tests (Server Under Test)
//!
//! # Test Setup
//! - Library: Acts as **server** (offers a service, then shuts the runtime down)
//! - Raw socket: Acts as **observer** (captures SD multicast)
//!
//! # Requirements Covered
//! - feat_req_someipsd_47: StopOffer is an OfferService entry with TTL=0

use super::helpers::{TEST_SERVICE_ID, TEST_SERVICE_VERSION, covers, parse_sd_message};
use recentip::prelude::*;

use std::sync::{Arc, Mutex};
use std::time::Duration;

/// SD entry type of OfferService (a StopOffer is an OfferService with TTL=0)
const OFFER_SERVICE_ENTRY_TYPE: u8 = 0x01;

/// Shutting the runtime down withdraws every offering that is still alive.
///
/// The offering handle outlives `shutdown()`, so the StopOffer cannot come
/// from dropping the handle; it must be sent by the runtime's shutdown path.
#[test_log::test]
fn runtime_shutdown_sends_stop_offer_for_live_offerings() {
    covers!(feat_req_someipsd_47);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        let offering = runtime
            .offer(TEST_SERVICE_ID, InstanceId::Id(0x0001))
            .version(TEST_SERVICE_VERSION.0, TEST_SERVICE_VERSION.1)
            .udp()
            .start()
            .await
            .unwrap();

        // Let the observer see the service announced first
        tokio::time::sleep(Duration::from_millis(500)).await;

        runtime.shutdown().await;
        drop(offering);
        Ok(())
    });

    let observed = Arc::new(Mutex::new((false, false)));
    let observed_clone = Arc::clone(&observed);

    sim.client("observer", async move {
        let sd_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30490").await?;
        sd_socket.join_multicast_v4("239.255.0.1".parse().unwrap(), "0.0.0.0".parse().unwrap())?;

        let mut buf = [0u8; 1500];
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);

        while let Ok(Ok((len, _))) =
            tokio::time::timeout_at(deadline, sd_socket.recv_from(&mut buf)).await
        {
            let Some((_header, sd_msg)) = parse_sd_message(&buf[..len]) else {
                continue;
            };
            for entry in &sd_msg.entries {
                if entry.entry_type as u8 != OFFER_SERVICE_ENTRY_TYPE
                    || entry.service_id != TEST_SERVICE_ID
                {
                    continue;
                }
                let mut seen = observed_clone.lock().unwrap();
                if entry.ttl == 0 {
                    seen.1 = true;
                } else {
                    seen.0 = true;
                }
            }
        }

        Ok(())
    });

    sim.run().unwrap();

    let (saw_offer, saw_stop_offer) = *observed.lock().unwrap();
    assert!(saw_offer, "Observer should see the service offered first");
    assert!(
        saw_stop_offer,
        "Runtime shutdown must multicast a StopOffer (TTL=0) for the live offering"
    );
}
