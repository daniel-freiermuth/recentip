//! Subscription Endpoint Reuse Tests
//!
//! Tests verifying that subscription endpoints (ports) are reused efficiently
//! when subscribing to multiple different services, as opposed to creating
//! a separate socket/port for every subscription.
//!
//! These are wire-level tests where we implement a mock SOME/IP server
//! and observe what endpoints the client library uses for subscriptions.

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, Mutex};
use std::time::Duration;

// ============================================================================
// HELPER FUNCTIONS: Build raw SD messages
// ============================================================================

/// Build a raw SOME/IP-SD OfferService message
fn build_sd_offer(
    service_id: u16,
    instance_id: u16,
    major_version: u8,
    minor_version: u32,
    endpoint_ip: Ipv4Addr,
    endpoint_port: u16,
    protocol: u8, // 0x11=UDP, 0x06=TCP
    ttl: u32,
    session_id: u16,
    reboot_flag: bool,
    unicast_flag: bool,
) -> Vec<u8> {
    let mut packet = Vec::with_capacity(56);

    // === SOME/IP Header (16 bytes) ===
    packet.extend_from_slice(&0xFFFFu16.to_be_bytes()); // Service ID = SD
    packet.extend_from_slice(&0x8100u16.to_be_bytes()); // Method ID = SD
    let length_offset = packet.len();
    packet.extend_from_slice(&0u32.to_be_bytes()); // Length placeholder
    packet.extend_from_slice(&0x0000u16.to_be_bytes()); // Client ID
    packet.extend_from_slice(&session_id.to_be_bytes()); // Session ID
    packet.push(0x01); // Protocol Version
    packet.push(0x01); // Interface Version
    packet.push(0x02); // Message Type = NOTIFICATION
    packet.push(0x00); // Return Code = E_OK

    // === SD Payload ===
    let mut flags = if unicast_flag { 0x40u8 } else { 0x00u8 };
    if reboot_flag {
        flags |= 0x80;
    }
    packet.push(flags);
    packet.extend_from_slice(&[0x00, 0x00, 0x00]); // Reserved

    // Entries array length (16 bytes for one entry)
    packet.extend_from_slice(&16u32.to_be_bytes());

    // === OfferService Entry (16 bytes) ===
    packet.push(0x01); // Type = OfferService
    packet.push(0x00); // Index 1st options
    packet.push(0x00); // Index 2nd options
    packet.push(0x10); // # of opt 1 | # of opt 2
    packet.extend_from_slice(&service_id.to_be_bytes());
    packet.extend_from_slice(&instance_id.to_be_bytes());
    packet.push(major_version);
    let ttl_bytes = ttl.to_be_bytes();
    packet.extend_from_slice(&ttl_bytes[1..4]); // TTL (24-bit)
    packet.extend_from_slice(&minor_version.to_be_bytes());

    // Options array length (12 bytes for IPv4 endpoint)
    packet.extend_from_slice(&12u32.to_be_bytes());

    // === IPv4 Endpoint Option (12 bytes) ===
    packet.extend_from_slice(&9u16.to_be_bytes()); // Length
    packet.push(0x04); // Type = IPv4 Endpoint
    packet.push(0x00); // Reserved
    packet.extend_from_slice(&endpoint_ip.octets());
    packet.push(0x00); // Reserved
    packet.push(protocol); // L4 Protocol
    packet.extend_from_slice(&endpoint_port.to_be_bytes());

    // Fix up length field
    let length = (packet.len() - 8) as u32;
    packet[length_offset..length_offset + 4].copy_from_slice(&length.to_be_bytes());

    packet
}

/// Build a raw SOME/IP-SD SubscribeEventgroupAck message
fn build_sd_subscribe_ack(
    service_id: u16,
    instance_id: u16,
    major_version: u8,
    eventgroup_id: u16,
    ttl: u32,
    session_id: u16,
    reboot_flag: bool,
) -> Vec<u8> {
    let mut packet = Vec::with_capacity(48);

    // === SOME/IP Header (16 bytes) ===
    packet.extend_from_slice(&0xFFFFu16.to_be_bytes()); // Service ID = SD
    packet.extend_from_slice(&0x8100u16.to_be_bytes()); // Method ID = SD
    let length_offset = packet.len();
    packet.extend_from_slice(&0u32.to_be_bytes()); // Length placeholder
    packet.extend_from_slice(&0x0000u16.to_be_bytes()); // Client ID
    packet.extend_from_slice(&session_id.to_be_bytes()); // Session ID
    packet.push(0x01); // Protocol Version
    packet.push(0x01); // Interface Version
    packet.push(0x02); // Message Type = NOTIFICATION
    packet.push(0x00); // Return Code = E_OK

    // === SD Payload ===
    let mut flags = 0x40u8;
    if reboot_flag {
        flags |= 0x80;
    }
    packet.push(flags);
    packet.extend_from_slice(&[0x00, 0x00, 0x00]); // Reserved

    // Entries array length (16 bytes for one entry)
    packet.extend_from_slice(&16u32.to_be_bytes());

    // === SubscribeEventgroupAck Entry (16 bytes) ===
    packet.push(0x07); // Type = SubscribeEventgroupAck
    packet.push(0x00); // Index 1st options
    packet.push(0x00); // Index 2nd options
    packet.push(0x00); // # of options
    packet.extend_from_slice(&service_id.to_be_bytes());
    packet.extend_from_slice(&instance_id.to_be_bytes());
    packet.push(major_version);
    let ttl_bytes = ttl.to_be_bytes();
    packet.extend_from_slice(&ttl_bytes[1..4]); // TTL (24-bit)
    packet.push(0x00); // Reserved
    packet.push(0x00); // Counter
    packet.extend_from_slice(&eventgroup_id.to_be_bytes());

    // Options array length (0 bytes)
    packet.extend_from_slice(&0u32.to_be_bytes());

    // Fix up length field
    let length = (packet.len() - 8) as u32;
    packet[length_offset..length_offset + 4].copy_from_slice(&length.to_be_bytes());

    packet
}

/// Parse SD message and extract IPv4 endpoint from first option
fn extract_ipv4_endpoint(data: &[u8]) -> Option<SocketAddr> {
    if data.len() < 16 {
        return None;
    }

    let mut cursor = &data[16..]; // Skip SOME/IP header

    // Skip flags (1) + reserved (3)
    if cursor.len() < 4 {
        return None;
    }
    cursor = &cursor[4..];

    // Read entries length
    if cursor.len() < 4 {
        return None;
    }
    let entries_len = u32::from_be_bytes([cursor[0], cursor[1], cursor[2], cursor[3]]) as usize;
    cursor = &cursor[4..];

    // Skip entries
    if cursor.len() < entries_len {
        return None;
    }
    cursor = &cursor[entries_len..];

    // Read options length
    if cursor.len() < 4 {
        return None;
    }
    let _options_len = u32::from_be_bytes([cursor[0], cursor[1], cursor[2], cursor[3]]);
    cursor = &cursor[4..];

    // Parse first option
    if cursor.len() < 12 {
        return None;
    }

    let _length = u16::from_be_bytes([cursor[0], cursor[1]]);
    let option_type = cursor[2];

    if option_type != 0x04 {
        return None; // Not IPv4 endpoint
    }

    let ip = Ipv4Addr::new(cursor[4], cursor[5], cursor[6], cursor[7]);
    let port = u16::from_be_bytes([cursor[10], cursor[11]]);

    Some(SocketAddr::from((ip, port)))
}

// ============================================================================
// UDP SUBSCRIPTION ENDPOINT REUSE TESTS
// ============================================================================

/// Test that UDP subscriptions to different services SHOULD reuse the same port
/// to minimize resource usage while still maintaining protocol correctness
#[test_log::test]
fn udp_different_services_reuse_endpoint() {
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(10))
        .build();

    let endpoints_observed = Arc::new(Mutex::new(HashSet::new()));
    let endpoints_clone = Arc::clone(&endpoints_observed);

    // Wire-level server that tracks subscription endpoints
    sim.host("server", move || {
        let endpoints = Arc::clone(&endpoints_clone);
        async move {
            let sd_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30490")
                .await
                .unwrap();

            sd_socket
                .join_multicast_v4("239.255.0.1".parse().unwrap(), "0.0.0.0".parse().unwrap())?;

            let mut buf = vec![0u8; 65535];
            // Track unique services subscribed (using bitmask: bit 0 = service 0x1111, bit 1 = service 0x2222)
            let mut services_subscribed: u32 = 0;
            let mut next_multicast_session_id = 1;
            let mut next_unicast_session_id = 1;

            // Handle SD messages
            loop {
                let (len, from) = match tokio::time::timeout(
                    Duration::from_secs(5),
                    sd_socket.recv_from(&mut buf),
                )
                .await
                {
                    Ok(Ok(result)) => result,
                    Ok(Err(e)) => {
                        tracing::error!("Socket error: {}", e);
                        continue;
                    }
                    Err(_) => break, // Timeout, end test
                };

                let data = &buf[..len];

                // Check if it's an SD message (service_id=0xFFFF, method_id=0x8100)
                if data.len() < 16 {
                    continue;
                }
                let service_id = u16::from_be_bytes([data[0], data[1]]);
                let method_id = u16::from_be_bytes([data[2], data[3]]);

                if service_id != 0xFFFF || method_id != 0x8100 {
                    continue;
                }

                // Parse entry type
                if data.len() < 36 {
                    continue;
                }
                let entry_type = data[24]; // Flags(1) + Reserved(3) + EntriesLen(4) + EntryType(1)

                match entry_type {
                    0x00 => {
                        // FindService - send offers for both services
                        let offer1 = build_sd_offer(
                            0x1111,
                            0x0001,
                            1,
                            0,
                            crate::helpers::ipv4(turmoil::lookup("server")),
                            30491,
                            0x11, // UDP
                            0xFFFFFF,
                            next_multicast_session_id,
                            true,  // reboot_flag
                            false, // unicast_flag (multicast)
                        );
                        next_multicast_session_id += 1;
                        let _ = sd_socket.send_to(&offer1, from).await;
                        tokio::time::sleep(Duration::from_millis(100)).await;

                        let offer2 = build_sd_offer(
                            0x2222,
                            0x0002,
                            1,
                            0,
                            crate::helpers::ipv4(turmoil::lookup("server")),
                            30492,
                            0x11, // UDP
                            0xFFFFFF,
                            next_multicast_session_id,
                            true,  // reboot_flag
                            false, // unicast_flag (multicast)
                        );
                        next_multicast_session_id += 1;
                        let _ = sd_socket.send_to(&offer2, from).await;
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    0x06 => {
                        // SubscribeEventgroup - extract endpoint and send ACK
                        if let Some(endpoint) = extract_ipv4_endpoint(data) {
                            tracing::info!("Subscription from endpoint {}", endpoint);
                            endpoints.lock().unwrap().insert(endpoint);

                            // Parse entry to get service details
                            let service_id = u16::from_be_bytes([data[28], data[29]]);
                            let instance_id = u16::from_be_bytes([data[30], data[31]]);
                            let major_version = data[32];
                            let eventgroup_id = u16::from_be_bytes([data[38], data[39]]);
                            let ttl_bytes = [0, data[33], data[34], data[35]];
                            let ttl = u32::from_be_bytes(ttl_bytes);

                            // Track unique services by setting appropriate bit
                            if service_id == 0x1111 {
                                services_subscribed |= 0x01;
                            } else if service_id == 0x2222 {
                                services_subscribed |= 0x02;
                            }

                            let ack = build_sd_subscribe_ack(
                                service_id,
                                instance_id,
                                major_version,
                                eventgroup_id,
                                ttl,
                                next_unicast_session_id,
                                true, // reboot_flag
                            );
                            next_unicast_session_id += 1;
                            let _ = sd_socket.send_to(&ack, from).await;
                            tokio::time::sleep(Duration::from_millis(93)).await;
                        }
                    }
                    _ => {}
                }

                // After receiving subscriptions for both services, wait a bit then end
                if services_subscribed == 0x03 {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    break;
                }
            }

            tracing::info!(
                "Server observed {} unique endpoint(s)",
                endpoints.lock().unwrap().len()
            );

            Ok(())
        }
    });

    // Client subscribes to two different services
    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        // Subscribe to service 1
        let proxy1 = runtime
            .find(0x1111)
            .instance(recentip::InstanceId::Id(0x0001))
            .await
            .unwrap();
        let _sub1 = proxy1
            .subscribe(recentip::EventgroupId::new(0x0001).unwrap())
            .await
            .unwrap();

        // Subscribe to service 2
        let proxy2 = runtime
            .find(0x2222)
            .instance(recentip::InstanceId::Id(0x0002))
            .await
            .unwrap();
        let _sub2 = proxy2
            .subscribe(recentip::EventgroupId::new(0x0001).unwrap())
            .await
            .unwrap();

        // Keep subscriptions alive
        tokio::time::sleep(Duration::from_secs(2)).await;

        Ok(())
    });

    sim.run().unwrap();

    let observed_endpoints = endpoints_observed.lock().unwrap();

    // DESIRED behavior: subscriptions to different services should reuse the same port
    // Each service has a unique (service_id, instance_id) pair in event notifications,
    // so the runtime can route events correctly without needing separate ports
    assert_eq!(
        observed_endpoints.len(),
        1,
        "Expected 1 shared subscription endpoint (reused for both services). Found: {}",
        observed_endpoints.len()
    );

    tracing::info!("✓ UDP subscriptions to different services reuse the same endpoint");
}

/// Test that UDP subscriptions to different instances (same service) reuse the same port
#[test_log::test]
fn udp_different_instances_reuse_endpoint() {
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(10))
        .max_message_latency(Duration::from_millis(10))
        .build();

    let endpoints_observed = Arc::new(Mutex::new(HashSet::new()));
    let endpoints_clone = Arc::clone(&endpoints_observed);

    sim.host("server", move || {
        let endpoints = Arc::clone(&endpoints_clone);
        async move {
            let sd_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30490")
                .await
                .unwrap();

            sd_socket
                .join_multicast_v4("239.255.0.1".parse().unwrap(), "0.0.0.0".parse().unwrap())?;

            let mut buf = vec![0u8; 65535];
            // Track unique instances subscribed (using bitmask: bit 0 = instance 0x0001, bit 1 = instance 0x0002)
            let mut instances_subscribed: u32 = 0;
            let mut next_multicast_session_id = 1;
            let mut next_unicast_session_id = 1;

            loop {
                let (len, from) = match tokio::time::timeout(
                    Duration::from_secs(5),
                    sd_socket.recv_from(&mut buf),
                )
                .await
                {
                    Ok(Ok(result)) => result,
                    Ok(Err(e)) => {
                        tracing::error!("Socket error: {}", e);
                        continue;
                    }
                    Err(_) => break,
                };

                let data = &buf[..len];

                if data.len() < 16 {
                    continue;
                }
                let service_id = u16::from_be_bytes([data[0], data[1]]);
                let method_id = u16::from_be_bytes([data[2], data[3]]);

                if service_id != 0xFFFF || method_id != 0x8100 {
                    continue;
                }

                if data.len() < 36 {
                    continue;
                }
                let entry_type = data[24];

                match entry_type {
                    0x00 => {
                        // FindService - offer two instances of service 0x4444
                        let offer1 = build_sd_offer(
                            0x4444,
                            0x0001,
                            1,
                            0,
                            crate::helpers::ipv4(turmoil::lookup("server")),
                            30491,
                            0x11,
                            0xFFFFFF,
                            next_multicast_session_id,
                            true,  // reboot_flag
                            false, // unicast_flag (multicast)
                        );
                        next_multicast_session_id += 1;
                        let _ = sd_socket.send_to(&offer1, from).await;
                        tokio::time::sleep(Duration::from_millis(93)).await;

                        let offer2 = build_sd_offer(
                            0x4444,
                            0x0002,
                            1,
                            0,
                            crate::helpers::ipv4(turmoil::lookup("server")),
                            30492,
                            0x11,
                            0xFFFFFF,
                            next_multicast_session_id,
                            true,  // reboot_flag
                            false, // unicast_flag (multicast)
                        );
                        next_multicast_session_id += 1;
                        let _ = sd_socket.send_to(&offer2, from).await;
                        tokio::time::sleep(Duration::from_millis(93)).await;
                    }
                    0x06 => {
                        if let Some(endpoint) = extract_ipv4_endpoint(data) {
                            endpoints.lock().unwrap().insert(endpoint);

                            let service_id = u16::from_be_bytes([data[28], data[29]]);
                            let instance_id = u16::from_be_bytes([data[30], data[31]]);
                            let major_version = data[32];
                            let eventgroup_id = u16::from_be_bytes([data[38], data[39]]);
                            let ttl_bytes = [0, data[33], data[34], data[35]];
                            let ttl = u32::from_be_bytes(ttl_bytes);

                            // Track unique instances by setting appropriate bit
                            if instance_id == 0x0001 {
                                instances_subscribed |= 0x01;
                            } else if instance_id == 0x0002 {
                                instances_subscribed |= 0x02;
                            }

                            let ack = build_sd_subscribe_ack(
                                service_id,
                                instance_id,
                                major_version,
                                eventgroup_id,
                                ttl,
                                next_unicast_session_id,
                                true, // reboot_flag
                            );
                            next_unicast_session_id += 1;
                            let _ = sd_socket.send_to(&ack, from).await;
                            tokio::time::sleep(Duration::from_millis(93)).await;
                        }
                    }
                    _ => {}
                }

                // Break when both instances have subscribed
                if instances_subscribed == 0x03 {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    break;
                }
            }

            Ok(())
        }
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let proxy1 = runtime
            .find(0x4444)
            .instance(recentip::InstanceId::Id(0x0001))
            .await
            .unwrap();
        let _sub1 = proxy1
            .subscribe(recentip::EventgroupId::new(0x0001).unwrap())
            .await
            .unwrap();

        let proxy2 = runtime
            .find(0x4444)
            .instance(recentip::InstanceId::Id(0x0002))
            .await
            .unwrap();
        let _sub2 = proxy2
            .subscribe(recentip::EventgroupId::new(0x0001).unwrap())
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_secs(2)).await;

        Ok(())
    });

    sim.run().unwrap();

    let observed_endpoints = endpoints_observed.lock().unwrap();

    assert_eq!(
        observed_endpoints.len(),
        1,
        "Expected 1 shared subscription endpoint (reused for both instances). Found: {}",
        observed_endpoints.len()
    );

    tracing::info!("✓ UDP subscriptions to different instances reuse the same endpoint");
}

/// Test that UDP subscriptions to different major versions reuse the same port
#[test_log::test]
fn udp_different_major_versions_reuse_endpoint() {
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(10))
        .max_message_latency(Duration::from_millis(10))
        .build();

    let endpoints_observed = Arc::new(Mutex::new(HashSet::new()));
    let endpoints_clone = Arc::clone(&endpoints_observed);

    sim.host("server", move || {
        let endpoints = Arc::clone(&endpoints_clone);
        async move {
            let sd_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30490")
                .await
                .unwrap();

            sd_socket
                .join_multicast_v4("239.255.0.1".parse().unwrap(), "0.0.0.0".parse().unwrap())?;

            let mut buf = vec![0u8; 65535];
            // Track unique major versions subscribed (bitmask: bit 0 = v1, bit 1 = v2)
            let mut versions_subscribed: u32 = 0;
            let mut next_multicast_session_id = 1;
            let mut next_unicast_session_id = 1;

            loop {
                let (len, from) = match tokio::time::timeout(
                    Duration::from_secs(5),
                    sd_socket.recv_from(&mut buf),
                )
                .await
                {
                    Ok(Ok(result)) => result,
                    Ok(Err(e)) => {
                        tracing::error!("Socket error: {}", e);
                        continue;
                    }
                    Err(_) => break, // Timeout, end test
                };

                let data = &buf[..len];

                if data.len() < 16 {
                    continue;
                }
                let service_id = u16::from_be_bytes([data[0], data[1]]);
                let method_id = u16::from_be_bytes([data[2], data[3]]);

                if service_id != 0xFFFF || method_id != 0x8100 {
                    continue;
                }

                if data.len() < 36 {
                    continue;
                }
                let entry_type = data[24];

                match entry_type {
                    0x00 => {
                        // FindService - offer two versions of service 0x5555
                        let offer1 = build_sd_offer(
                            0x5555,
                            0x0001,
                            1,
                            0,
                            crate::helpers::ipv4(turmoil::lookup("server")),
                            30491,
                            0x11,
                            0xFFFFFF,
                            next_multicast_session_id,
                            true,  // reboot_flag
                            false, // unicast_flag (multicast)
                        );
                        next_multicast_session_id += 1;
                        let _ = sd_socket.send_to(&offer1, from).await;
                        tokio::time::sleep(Duration::from_millis(93)).await;

                        let offer2 = build_sd_offer(
                            0x5555,
                            0x0001,
                            2,
                            0,
                            crate::helpers::ipv4(turmoil::lookup("server")),
                            30491, // Same port as v1
                            0x11,
                            0xFFFFFF,
                            next_multicast_session_id,
                            true,  // reboot_flag
                            false, // unicast_flag (multicast)
                        );
                        next_multicast_session_id += 1;
                        let _ = sd_socket.send_to(&offer2, from).await;
                        tokio::time::sleep(Duration::from_millis(93)).await;
                    }
                    0x06 => {
                        if let Some(endpoint) = extract_ipv4_endpoint(data) {
                            endpoints.lock().unwrap().insert(endpoint);

                            let service_id = u16::from_be_bytes([data[28], data[29]]);
                            let instance_id = u16::from_be_bytes([data[30], data[31]]);
                            let major_version = data[32];
                            let eventgroup_id = u16::from_be_bytes([data[38], data[39]]);
                            let ttl_bytes = [0, data[33], data[34], data[35]];
                            let ttl = u32::from_be_bytes(ttl_bytes);

                            // Track unique major versions by setting appropriate bit
                            if major_version == 1 {
                                versions_subscribed |= 0x01;
                            } else if major_version == 2 {
                                versions_subscribed |= 0x02;
                            }

                            let ack = build_sd_subscribe_ack(
                                service_id,
                                instance_id,
                                major_version,
                                eventgroup_id,
                                ttl,
                                next_unicast_session_id,
                                true, // reboot_flag
                            );
                            next_unicast_session_id += 1;
                            let _ = sd_socket.send_to(&ack, from).await;
                            tokio::time::sleep(Duration::from_millis(93)).await;
                        }
                    }
                    _ => {}
                }

                // After receiving subscriptions for both versions, wait a bit then end
                if versions_subscribed == 0x03 {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    break;
                }
            }

            tracing::info!(
                "Server observed {} unique endpoint(s)",
                endpoints.lock().unwrap().len()
            );

            Ok(())
        }
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let proxy1 = runtime
            .find(0x5555)
            .instance(recentip::InstanceId::Id(0x0001))
            .major_version(1)
            .await
            .unwrap();
        let _sub1 = proxy1
            .subscribe(recentip::EventgroupId::new(0x0001).unwrap())
            .await
            .unwrap();

        let proxy2 = runtime
            .find(0x5555)
            .instance(recentip::InstanceId::Id(0x0001))
            .major_version(2)
            .await
            .unwrap();
        let _sub2 = proxy2
            .subscribe(recentip::EventgroupId::new(0x0001).unwrap())
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_secs(2)).await;

        Ok(())
    });

    sim.run().unwrap();

    let observed_endpoints = endpoints_observed.lock().unwrap();

    assert_eq!(
        observed_endpoints.len(),
        1,
        "Expected 1 shared subscription endpoint (reused for both versions). Found: {}",
        observed_endpoints.len()
    );

    tracing::info!("✓ UDP subscriptions to different major versions reuse the same endpoint");
}

// ============================================================================
// TCP SUBSCRIPTION ENDPOINT REUSE TESTS
// ============================================================================

/// Test that TCP subscriptions to different services reuse the same connection
#[test_log::test]
fn tcp_different_services_reuse_connection() {
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(10))
        .max_message_latency(Duration::from_millis(85))
        .build();

    let connections_observed = Arc::new(Mutex::new(HashSet::new()));
    let connections_clone = Arc::clone(&connections_observed);

    sim.host("server", move || {
        let connections = Arc::clone(&connections_clone);
        async move {
            let sd_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30490")
                .await
                .unwrap();

            sd_socket
                .join_multicast_v4("239.255.0.1".parse().unwrap(), "0.0.0.0".parse().unwrap())?;

            let tcp_listener = turmoil::net::TcpListener::bind("0.0.0.0:30500")
                .await
                .unwrap();

            let connections_task = Arc::clone(&connections);
            tokio::spawn(async move {
                loop {
                    match tcp_listener.accept().await {
                        Ok((stream, addr)) => {
                            tracing::info!("TCP connection from {}", addr);
                            connections_task.lock().unwrap().insert(addr);
                            tokio::spawn(async move {
                                let _stream = stream;
                                tokio::time::sleep(Duration::from_secs(10)).await;
                            });
                        }
                        Err(_) => break,
                    }
                }
            });

            let mut buf = vec![0u8; 65535];
            // Track unique services subscribed (using bitmask: bit 0 = service 0x6666, bit 1 = service 0x7777)
            let mut services_subscribed: u32 = 0;
            let mut next_multicast_session_id = 1;
            let mut next_unicast_session_id = 1;

            loop {
                let (len, from) = match tokio::time::timeout(
                    Duration::from_secs(5),
                    sd_socket.recv_from(&mut buf),
                )
                .await
                {
                    Ok(Ok(result)) => result,
                    Ok(Err(e)) => {
                        tracing::error!("Socket error: {}", e);
                        continue;
                    }
                    Err(_) => break,
                };

                let data = &buf[..len];

                if data.len() < 16 {
                    continue;
                }
                let service_id = u16::from_be_bytes([data[0], data[1]]);
                let method_id = u16::from_be_bytes([data[2], data[3]]);

                if service_id != 0xFFFF || method_id != 0x8100 {
                    continue;
                }

                if data.len() < 36 {
                    continue;
                }
                let entry_type = data[24];

                match entry_type {
                    0x00 => {
                        let offer1 = build_sd_offer(
                            0x6666,
                            0x0001,
                            1,
                            0,
                            crate::helpers::ipv4(turmoil::lookup("server")),
                            30500,
                            0x06,
                            0xFFFFFF,
                            next_multicast_session_id,
                            true,  // reboot_flag
                            false, // unicast_flag (multicast)
                        );
                        next_multicast_session_id += 1;
                        let _ = sd_socket.send_to(&offer1, from).await;
                        tokio::time::sleep(Duration::from_millis(93)).await;

                        let offer2 = build_sd_offer(
                            0x7777,
                            0x0002,
                            1,
                            0,
                            crate::helpers::ipv4(turmoil::lookup("server")),
                            30500,
                            0x06,
                            0xFFFFFF,
                            next_multicast_session_id,
                            true,  // reboot_flag
                            false, // unicast_flag (multicast)
                        );
                        next_multicast_session_id += 1;
                        let _ = sd_socket.send_to(&offer2, from).await;
                        tokio::time::sleep(Duration::from_millis(93)).await;
                    }
                    0x06 => {
                        let service_id = u16::from_be_bytes([data[28], data[29]]);
                        let instance_id = u16::from_be_bytes([data[30], data[31]]);
                        let major_version = data[32];
                        let eventgroup_id = u16::from_be_bytes([data[38], data[39]]);
                        let ttl_bytes = [0, data[33], data[34], data[35]];
                        let ttl = u32::from_be_bytes(ttl_bytes);

                        // Track unique services by setting appropriate bit
                        if service_id == 0x6666 {
                            services_subscribed |= 0x01;
                        } else if service_id == 0x7777 {
                            services_subscribed |= 0x02;
                        }

                        let ack = build_sd_subscribe_ack(
                            service_id,
                            instance_id,
                            major_version,
                            eventgroup_id,
                            ttl,
                            next_unicast_session_id,
                            true, // reboot_flag
                        );
                        next_unicast_session_id += 1;
                        let _ = sd_socket.send_to(&ack, from).await;
                        tokio::time::sleep(Duration::from_millis(93)).await;
                    }
                    _ => {}
                }

                // Break when both services have subscribed
                if services_subscribed == 0x03 {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    break;
                }
            }

            tracing::info!(
                "Server observed {} TCP connection(s)",
                connections.lock().unwrap().len()
            );

            Ok(())
        }
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::turmoil_builder("client")
            .preferred_transport(recentip::config::Transport::Tcp)
            .start_turmoil()
            .await
            .unwrap();

        let proxy1 = runtime
            .find(0x6666)
            .instance(recentip::InstanceId::Id(0x0001))
            .await
            .unwrap();
        let _sub1 = proxy1
            .subscribe(recentip::EventgroupId::new(0x0001).unwrap())
            .await
            .unwrap();

        let proxy2 = runtime
            .find(0x7777)
            .instance(recentip::InstanceId::Id(0x0002))
            .await
            .unwrap();
        let _sub2 = proxy2
            .subscribe(recentip::EventgroupId::new(0x0001).unwrap())
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_secs(2)).await;

        Ok(())
    });

    sim.run().unwrap();

    let observed_connections = connections_observed.lock().unwrap();

    // TCP subscriptions to DIFFERENT services share the same connection.
    // Routing works correctly because the event header contains service_id.
    assert_eq!(
        observed_connections.len(),
        1,
        "Expected 1 shared TCP connection for different services. Found: {}",
        observed_connections.len()
    );

    tracing::info!("✓ TCP subscriptions to different services reuse the same connection");
}

/// Test that TCP subscriptions to different instances reuse the same connection
#[test_log::test]
fn tcp_different_instances_reuse_connection() {
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(10))
        .build();

    let connections_observed = Arc::new(Mutex::new(HashSet::new()));
    let connections_clone = Arc::clone(&connections_observed);

    sim.host("server", move || {
        let connections = Arc::clone(&connections_clone);
        async move {
            let sd_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30490")
                .await
                .unwrap();

            sd_socket
                .join_multicast_v4("239.255.0.1".parse().unwrap(), "0.0.0.0".parse().unwrap())?;

            let tcp_listener = turmoil::net::TcpListener::bind("0.0.0.0:30500")
                .await
                .unwrap();

            let connections_task = Arc::clone(&connections);
            tokio::spawn(async move {
                loop {
                    match tcp_listener.accept().await {
                        Ok((stream, addr)) => {
                            tracing::info!("TCP connection from {}", addr);
                            connections_task.lock().unwrap().insert(addr);
                            tokio::spawn(async move {
                                let _stream = stream;
                                tokio::time::sleep(Duration::from_secs(10)).await;
                            });
                        }
                        Err(_) => break,
                    }
                }
            });

            let mut buf = vec![0u8; 65535];
            // Track unique instances subscribed (using bitmask: bit 0 = instance 0x0001, bit 1 = instance 0x0002)
            let mut instances_subscribed: u32 = 0;
            let mut next_multicast_session_id = 1;
            let mut next_unicast_session_id = 1;

            loop {
                let (len, from) = match tokio::time::timeout(
                    Duration::from_secs(5),
                    sd_socket.recv_from(&mut buf),
                )
                .await
                {
                    Ok(Ok(result)) => result,
                    Ok(Err(e)) => {
                        tracing::error!("Socket error: {}", e);
                        continue;
                    }
                    Err(_) => break,
                };

                let data = &buf[..len];

                if data.len() < 16 {
                    continue;
                }
                let service_id = u16::from_be_bytes([data[0], data[1]]);
                let method_id = u16::from_be_bytes([data[2], data[3]]);

                if service_id != 0xFFFF || method_id != 0x8100 {
                    continue;
                }

                if data.len() < 36 {
                    continue;
                }
                let entry_type = data[24];

                match entry_type {
                    0x00 => {
                        let offer1 = build_sd_offer(
                            0x8888,
                            0x0001,
                            1,
                            0,
                            crate::helpers::ipv4(turmoil::lookup("server")),
                            30500,
                            0x06,
                            0xFFFFFF,
                            next_multicast_session_id,
                            true,  // reboot_flag
                            false, // unicast_flag (multicast)
                        );
                        next_multicast_session_id += 1;
                        let _ = sd_socket.send_to(&offer1, from).await;
                        tokio::time::sleep(Duration::from_millis(100)).await;

                        let offer2 = build_sd_offer(
                            0x8888,
                            0x0002,
                            1,
                            0,
                            crate::helpers::ipv4(turmoil::lookup("server")),
                            30500,
                            0x06,
                            0xFFFFFF,
                            next_multicast_session_id,
                            true,  // reboot_flag
                            false, // unicast_flag (multicast)
                        );
                        next_multicast_session_id += 1;
                        let _ = sd_socket.send_to(&offer2, from).await;
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    0x06 => {
                        let service_id = u16::from_be_bytes([data[28], data[29]]);
                        let instance_id = u16::from_be_bytes([data[30], data[31]]);
                        let major_version = data[32];
                        let eventgroup_id = u16::from_be_bytes([data[38], data[39]]);
                        let ttl_bytes = [0, data[33], data[34], data[35]];
                        let ttl = u32::from_be_bytes(ttl_bytes);

                        // Track unique instances by setting appropriate bit
                        if instance_id == 0x0001 {
                            instances_subscribed |= 0x01;
                        } else if instance_id == 0x0002 {
                            instances_subscribed |= 0x02;
                        }

                        let ack = build_sd_subscribe_ack(
                            service_id,
                            instance_id,
                            major_version,
                            eventgroup_id,
                            ttl,
                            next_unicast_session_id,
                            true, // reboot_flag
                        );
                        next_unicast_session_id += 1;
                        let _ = sd_socket.send_to(&ack, from).await;
                        tokio::time::sleep(Duration::from_millis(93)).await;
                    }
                    _ => {}
                }

                // Break when both instances have subscribed
                if instances_subscribed == 0x03 {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    break;
                }
            }

            Ok(())
        }
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::turmoil_builder("client")
            .preferred_transport(recentip::config::Transport::Tcp)
            .start_turmoil()
            .await
            .unwrap();

        let proxy1 = runtime
            .find(0x8888)
            .instance(recentip::InstanceId::Id(0x0001))
            .await
            .unwrap();
        let _sub1 = proxy1
            .subscribe(recentip::EventgroupId::new(0x0001).unwrap())
            .await
            .unwrap();

        let proxy2 = runtime
            .find(0x8888)
            .instance(recentip::InstanceId::Id(0x0002))
            .await
            .unwrap();
        let _sub2 = proxy2
            .subscribe(recentip::EventgroupId::new(0x0001).unwrap())
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_secs(2)).await;

        Ok(())
    });

    sim.run().unwrap();

    let observed_connections = connections_observed.lock().unwrap();

    // TCP subscriptions to DIFFERENT instances share the same connection.
    // Routing works correctly because we match by server endpoint -> instance.
    assert_eq!(
        observed_connections.len(),
        1,
        "Expected 1 shared TCP connection for different instances. Found: {}",
        observed_connections.len()
    );

    tracing::info!("✓ TCP subscriptions to different instances reuse the same connection");
}

/// Test that TCP subscriptions to different major versions reuse the same connection
#[test_log::test]
fn tcp_different_major_versions_reuse_connection() {
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(10))
        .max_message_latency(Duration::from_millis(10))
        .build();

    let connections_observed = Arc::new(Mutex::new(HashSet::new()));
    let connections_clone = Arc::clone(&connections_observed);

    sim.host("server", move || {
        let connections = Arc::clone(&connections_clone);
        async move {
            let sd_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30490")
                .await
                .unwrap();

            sd_socket
                .join_multicast_v4("239.255.0.1".parse().unwrap(), "0.0.0.0".parse().unwrap())?;

            let tcp_listener = turmoil::net::TcpListener::bind("0.0.0.0:30500")
                .await
                .unwrap();

            let connections_task = Arc::clone(&connections);
            tokio::spawn(async move {
                loop {
                    match tcp_listener.accept().await {
                        Ok((stream, addr)) => {
                            tracing::info!("TCP connection from {}", addr);
                            connections_task.lock().unwrap().insert(addr);
                            tokio::spawn(async move {
                                let _stream = stream;
                                tokio::time::sleep(Duration::from_secs(10)).await;
                            });
                        }
                        Err(_) => break,
                    }
                }
            });

            let mut buf = vec![0u8; 65535];
            // Track unique major versions subscribed (using bitmask: bit 0 = version 1, bit 1 = version 2)
            let mut versions_subscribed: u32 = 0;
            let mut next_multicast_session_id = 1;
            let mut next_unicast_session_id = 1;

            loop {
                let (len, from) = match tokio::time::timeout(
                    Duration::from_secs(5),
                    sd_socket.recv_from(&mut buf),
                )
                .await
                {
                    Ok(Ok(result)) => result,
                    Ok(Err(e)) => {
                        tracing::error!("Socket error: {}", e);
                        continue;
                    }
                    Err(_) => break,
                };

                let data = &buf[..len];

                if data.len() < 16 {
                    continue;
                }
                let service_id = u16::from_be_bytes([data[0], data[1]]);
                let method_id = u16::from_be_bytes([data[2], data[3]]);

                if service_id != 0xFFFF || method_id != 0x8100 {
                    continue;
                }

                if data.len() < 36 {
                    continue;
                }
                let entry_type = data[24];

                match entry_type {
                    0x00 => {
                        // Offer two major versions of the same service on SAME port
                        let offer_v1 = build_sd_offer(
                            0x9999,
                            0x0001,
                            1,
                            0,
                            crate::helpers::ipv4(turmoil::lookup("server")),
                            30500,
                            0x06,
                            0xFFFFFF,
                            next_multicast_session_id,
                            true,  // reboot_flag
                            false, // unicast_flag (multicast)
                        );
                        next_multicast_session_id += 1;
                        let _ = sd_socket.send_to(&offer_v1, from).await;
                        tokio::time::sleep(Duration::from_millis(93)).await;

                        let offer_v2 = build_sd_offer(
                            0x9999,
                            0x0001,
                            2,
                            0,
                            crate::helpers::ipv4(turmoil::lookup("server")),
                            30500, // Same port as v1
                            0x06,
                            0xFFFFFF,
                            next_multicast_session_id,
                            true,  // reboot_flag
                            false, // unicast_flag (multicast)
                        );
                        next_multicast_session_id += 1;
                        let _ = sd_socket.send_to(&offer_v2, from).await;
                        tokio::time::sleep(Duration::from_millis(93)).await;
                    }
                    0x06 => {
                        let service_id = u16::from_be_bytes([data[28], data[29]]);
                        let instance_id = u16::from_be_bytes([data[30], data[31]]);
                        let major_version = data[32];
                        let eventgroup_id = u16::from_be_bytes([data[38], data[39]]);
                        let ttl_bytes = [0, data[33], data[34], data[35]];
                        let ttl = u32::from_be_bytes(ttl_bytes);

                        // Track unique major versions by setting appropriate bit
                        if major_version == 1 {
                            versions_subscribed |= 0x01;
                        } else if major_version == 2 {
                            versions_subscribed |= 0x02;
                        }

                        let ack = build_sd_subscribe_ack(
                            service_id,
                            instance_id,
                            major_version,
                            eventgroup_id,
                            ttl,
                            next_unicast_session_id,
                            true, // reboot_flag
                        );
                        next_unicast_session_id += 1;
                        let _ = sd_socket.send_to(&ack, from).await;
                        tokio::time::sleep(Duration::from_millis(93)).await;
                    }
                    _ => {}
                }

                // Break when both major versions have subscribed
                if versions_subscribed == 0x03 {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    break;
                }
            }

            Ok(())
        }
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::turmoil_builder("client")
            .preferred_transport(recentip::config::Transport::Tcp)
            .start_turmoil()
            .await
            .unwrap();

        let proxy_v1 = runtime
            .find(0x9999)
            .instance(recentip::InstanceId::Id(0x0001))
            .major_version(1)
            .await
            .unwrap();

        let _sub1 = proxy_v1
            .subscribe(recentip::EventgroupId::new(0x0001).unwrap())
            .await
            .unwrap();

        let proxy_v2 = runtime
            .find(0x9999)
            .instance(recentip::InstanceId::Id(0x0001))
            .major_version(2)
            .await
            .unwrap();

        let _sub2 = proxy_v2
            .subscribe(recentip::EventgroupId::new(0x0001).unwrap())
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_secs(2)).await;

        Ok(())
    });

    sim.run().unwrap();

    let observed_connections = connections_observed.lock().unwrap();

    // TCP subscriptions to DIFFERENT major versions share the same connection.
    // Routing works correctly because we match by (service_id, server_endpoint).
    assert_eq!(
        observed_connections.len(),
        1,
        "Expected 1 shared TCP connection for different major versions. Found: {}",
        observed_connections.len()
    );

    tracing::info!("✓ TCP subscriptions to different major versions reuse the same connection");
}

// ============================================================================
// MULTIPLE EVENTGROUPS PER SERVICE ENDPOINT REUSE TESTS
// ============================================================================

/// Test that subscriptions to multiple eventgroups across two services use
/// minimal endpoints by sharing across services.
///
/// Key insight: Events contain service_id in the header, so we can always
/// distinguish events from different services. We only need separate endpoints
/// for different eventgroups within the SAME service.
///
/// Scenario:
/// - Server offers S1 (0x1111) and S2 (0x2222) with 2 eventgroups each
/// - Each service has 2 events: Event1 and Event2
/// - EG1 (0x0001) contains only Event1
/// - EG2 (0x0002) contains both Event1 and Event2
/// - Client subscribes to both eventgroups on both services (4 subscriptions)
///
/// Expected (ideal): 2 endpoints
/// - Endpoint A: S1-EG1 + S2-EG1 (share across services)
/// - Endpoint B: S1-EG2 + S2-EG2 (share across services)
#[test_log::test]
fn udp_multiple_eventgroups_per_service_share_endpoint() {
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(10))
        .build();

    let endpoints_observed = Arc::new(Mutex::new(HashSet::new()));
    let endpoints_clone = Arc::clone(&endpoints_observed);

    // Track subscriptions by (service_id, eventgroup_id)
    let subscriptions_received = Arc::new(Mutex::new(HashSet::new()));
    let subscriptions_clone = Arc::clone(&subscriptions_received);

    sim.host("server", move || {
        let endpoints = Arc::clone(&endpoints_clone);
        let subscriptions = Arc::clone(&subscriptions_clone);
        async move {
            let sd_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30490")
                .await
                .unwrap();

            sd_socket
                .join_multicast_v4("239.255.0.1".parse().unwrap(), "0.0.0.0".parse().unwrap())?;

            let mut buf = vec![0u8; 65535];
            let mut next_multicast_session_id = 1;
            let mut next_unicast_session_id = 1;

            loop {
                let (len, from) = match tokio::time::timeout(
                    Duration::from_secs(5),
                    sd_socket.recv_from(&mut buf),
                )
                .await
                {
                    Ok(Ok(result)) => result,
                    Ok(Err(e)) => {
                        tracing::error!("Socket error: {}", e);
                        continue;
                    }
                    Err(_) => break, // Timeout, end test
                };

                let data = &buf[..len];

                if data.len() < 16 {
                    continue;
                }
                let service_id = u16::from_be_bytes([data[0], data[1]]);
                let method_id = u16::from_be_bytes([data[2], data[3]]);

                if service_id != 0xFFFF || method_id != 0x8100 {
                    continue;
                }

                if data.len() < 36 {
                    continue;
                }
                let entry_type = data[24];

                match entry_type {
                    0x00 => {
                        // FindService - offer both services S1 and S2
                        let offer_s1 = build_sd_offer(
                            0x1111, // S1
                            0x0001,
                            1,
                            0,
                            crate::helpers::ipv4(turmoil::lookup("server")),
                            30491,
                            0x11, // UDP
                            0xFFFFFF,
                            next_multicast_session_id,
                            true,  // reboot_flag
                            false, // unicast_flag (multicast)
                        );
                        next_multicast_session_id += 1;
                        let _ = sd_socket.send_to(&offer_s1, from).await;
                        tokio::time::sleep(Duration::from_millis(100)).await;

                        let offer_s2 = build_sd_offer(
                            0x2222, // S2
                            0x0001,
                            1,
                            0,
                            crate::helpers::ipv4(turmoil::lookup("server")),
                            30492,
                            0x11, // UDP
                            0xFFFFFF,
                            next_multicast_session_id,
                            true,  // reboot_flag
                            false, // unicast_flag (multicast)
                        );
                        next_multicast_session_id += 1;
                        let _ = sd_socket.send_to(&offer_s2, from).await;
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    0x06 => {
                        // SubscribeEventgroup
                        if let Some(endpoint) = extract_ipv4_endpoint(data) {
                            let sub_service_id = u16::from_be_bytes([data[28], data[29]]);
                            let instance_id = u16::from_be_bytes([data[30], data[31]]);
                            let major_version = data[32];
                            let eventgroup_id = u16::from_be_bytes([data[38], data[39]]);
                            let ttl_bytes = [0, data[33], data[34], data[35]];
                            let ttl = u32::from_be_bytes(ttl_bytes);

                            tracing::info!(
                                "Subscription from {} for service {:04x} eventgroup {:04x}",
                                endpoint,
                                sub_service_id,
                                eventgroup_id
                            );

                            endpoints.lock().unwrap().insert(endpoint);
                            subscriptions
                                .lock()
                                .unwrap()
                                .insert((sub_service_id, eventgroup_id));

                            let ack = build_sd_subscribe_ack(
                                sub_service_id,
                                instance_id,
                                major_version,
                                eventgroup_id,
                                ttl,
                                next_unicast_session_id,
                                true, // reboot_flag
                            );
                            next_unicast_session_id += 1;
                            let _ = sd_socket.send_to(&ack, from).await;
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }
                    _ => {}
                }

                // After receiving all 4 subscriptions (2 services × 2 eventgroups), exit
                if subscriptions.lock().unwrap().len() >= 4 {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    break;
                }
            }

            tracing::info!(
                "Server observed {} unique endpoint(s) for {} subscriptions",
                endpoints.lock().unwrap().len(),
                subscriptions.lock().unwrap().len()
            );

            Ok(())
        }
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        // Discover S1
        let proxy_s1 = runtime
            .find(0x1111)
            .instance(recentip::InstanceId::Id(0x0001))
            .await
            .unwrap();

        // Subscribe to S1 EG1 (contains Event1)
        let _sub_s1_eg1 = proxy_s1
            .subscribe(recentip::EventgroupId::new(0x0001).unwrap())
            .await
            .unwrap();

        // Subscribe to S1 EG2 (contains Event1 + Event2)
        let _sub_s1_eg2 = proxy_s1
            .subscribe(recentip::EventgroupId::new(0x0002).unwrap())
            .await
            .unwrap();

        // Discover S2
        let proxy_s2 = runtime
            .find(0x2222)
            .instance(recentip::InstanceId::Id(0x0001))
            .await
            .unwrap();

        // Subscribe to S2 EG1 (contains Event1)
        let _sub_s2_eg1 = proxy_s2
            .subscribe(recentip::EventgroupId::new(0x0001).unwrap())
            .await
            .unwrap();

        // Subscribe to S2 EG2 (contains Event1 + Event2)
        let _sub_s2_eg2 = proxy_s2
            .subscribe(recentip::EventgroupId::new(0x0002).unwrap())
            .await
            .unwrap();

        // Keep subscriptions alive
        tokio::time::sleep(Duration::from_secs(2)).await;

        Ok(())
    });

    sim.run().unwrap();

    let observed_endpoints = endpoints_observed.lock().unwrap();
    let subs = subscriptions_received.lock().unwrap();

    // Verify we got all 4 subscriptions
    assert_eq!(
        subs.len(),
        4,
        "Expected 4 subscriptions (2 services × 2 eventgroups). Got: {}",
        subs.len()
    );

    // Endpoint reuse strategy:
    // - Events contain service_id in header → easy to route across services
    // - Multiple eventgroups within SAME service are harder to distinguish
    //
    // Expected: share endpoints across services, separate by eventgroup "slot"
    // - Endpoint A: S1-EG1 + S2-EG1 (same eventgroup, different services)
    // - Endpoint B: S1-EG2 + S2-EG2 (same eventgroup, different services)
    // → 2 endpoints total
    assert_eq!(
        observed_endpoints.len(),
        2,
        "Expected 2 endpoints (share across services, separate by eventgroup). \
         Received subscriptions on {} endpoints: {:?}",
        observed_endpoints.len(),
        observed_endpoints
    );

    tracing::info!(
        "✓ Multiple eventgroups test: {} endpoints for 4 subscriptions",
        observed_endpoints.len()
    );
}

/// Test that TCP subscriptions to multiple eventgroups across two services use
/// minimal connections by sharing across services.
///
/// Key insight: Events contain service_id in the header, so we can always
/// distinguish events from different services. We only need separate connections
/// for different eventgroups within the SAME service.
///
/// Scenario:
/// - Server offers S1 (0x1111) and S2 (0x2222) with 2 eventgroups each via TCP
/// - Each service has 2 events: Event1 and Event2
/// - EG1 (0x0001) contains only Event1
/// - EG2 (0x0002) contains both Event1 and Event2
/// - Client subscribes to both eventgroups on both services (4 subscriptions)
///
/// Expected (ideal): 2 TCP connections
/// - Connection A: S1-EG1 + S2-EG1 (share across services)
/// - Connection B: S1-EG2 + S2-EG2 (share across services)
#[test_log::test]
fn tcp_multiple_eventgroups_per_service_share_connection() {
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(10))
        .max_message_latency(Duration::from_millis(90))
        .build();

    let connections_observed = Arc::new(Mutex::new(HashSet::new()));
    let connections_clone = Arc::clone(&connections_observed);

    // Track subscriptions by (service_id, eventgroup_id)
    let subscriptions_received = Arc::new(Mutex::new(HashSet::new()));
    let subscriptions_clone = Arc::clone(&subscriptions_received);

    sim.host("server", move || {
        let connections = Arc::clone(&connections_clone);
        let subscriptions = Arc::clone(&subscriptions_clone);
        async move {
            let sd_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30490")
                .await
                .unwrap();

            sd_socket
                .join_multicast_v4("239.255.0.1".parse().unwrap(), "0.0.0.0".parse().unwrap())?;

            // Single TCP listener for both services
            let tcp_listener = turmoil::net::TcpListener::bind("0.0.0.0:30500")
                .await
                .unwrap();

            let connections_task = Arc::clone(&connections);
            tokio::spawn(async move {
                loop {
                    match tcp_listener.accept().await {
                        Ok((stream, addr)) => {
                            tracing::info!("TCP connection from {}", addr);
                            connections_task.lock().unwrap().insert(addr);
                            tokio::spawn(async move {
                                let _stream = stream;
                                tokio::time::sleep(Duration::from_secs(10)).await;
                            });
                        }
                        Err(_) => break,
                    }
                }
            });

            let mut buf = vec![0u8; 65535];
            let mut next_multicast_session_id = 1;
            let mut next_unicast_session_id = 1;

            loop {
                let (len, from) = match tokio::time::timeout(
                    Duration::from_secs(5),
                    sd_socket.recv_from(&mut buf),
                )
                .await
                {
                    Ok(Ok(result)) => result,
                    Ok(Err(e)) => {
                        tracing::error!("Socket error: {}", e);
                        continue;
                    }
                    Err(_) => break, // Timeout, end test
                };

                let data = &buf[..len];

                if data.len() < 16 {
                    continue;
                }
                let service_id = u16::from_be_bytes([data[0], data[1]]);
                let method_id = u16::from_be_bytes([data[2], data[3]]);

                if service_id != 0xFFFF || method_id != 0x8100 {
                    continue;
                }

                if data.len() < 36 {
                    continue;
                }
                let entry_type = data[24];

                match entry_type {
                    0x00 => {
                        // FindService - offer both services S1 and S2 via TCP
                        let offer_s1 = build_sd_offer(
                            0x1111, // S1
                            0x0001,
                            1,
                            0,
                            crate::helpers::ipv4(turmoil::lookup("server")),
                            30500,
                            0x06, // TCP
                            0xFFFFFF,
                            next_multicast_session_id,
                            true,  // reboot_flag
                            false, // unicast_flag (multicast)
                        );
                        next_multicast_session_id += 1;
                        let _ = sd_socket.send_to(&offer_s1, from).await;
                        tokio::time::sleep(Duration::from_millis(93)).await;

                        let offer_s2 = build_sd_offer(
                            0x2222, // S2
                            0x0001,
                            1,
                            0,
                            crate::helpers::ipv4(turmoil::lookup("server")),
                            30500,
                            0x06, // TCP
                            0xFFFFFF,
                            next_multicast_session_id,
                            true,  // reboot_flag
                            false, // unicast_flag (multicast)
                        );
                        next_multicast_session_id += 1;
                        let _ = sd_socket.send_to(&offer_s2, from).await;
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    0x06 => {
                        // SubscribeEventgroup
                        let sub_service_id = u16::from_be_bytes([data[28], data[29]]);
                        let instance_id = u16::from_be_bytes([data[30], data[31]]);
                        let major_version = data[32];
                        let eventgroup_id = u16::from_be_bytes([data[38], data[39]]);
                        let ttl_bytes = [0, data[33], data[34], data[35]];
                        let ttl = u32::from_be_bytes(ttl_bytes);

                        tracing::info!(
                            "Subscription for service {:04x} eventgroup {:04x}",
                            sub_service_id,
                            eventgroup_id
                        );

                        subscriptions
                            .lock()
                            .unwrap()
                            .insert((sub_service_id, eventgroup_id));

                        let ack = build_sd_subscribe_ack(
                            sub_service_id,
                            instance_id,
                            major_version,
                            eventgroup_id,
                            ttl,
                            next_unicast_session_id,
                            true, // reboot_flag
                        );
                        next_unicast_session_id += 1;
                        let _ = sd_socket.send_to(&ack, from).await;
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    _ => {}
                }

                // After receiving all 4 subscriptions, exit
                if subscriptions.lock().unwrap().len() >= 4 {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    break;
                }
            }

            tracing::info!(
                "Server observed {} TCP connection(s) for {} subscriptions",
                connections.lock().unwrap().len(),
                subscriptions.lock().unwrap().len()
            );

            Ok(())
        }
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::turmoil_builder("client")
            .preferred_transport(recentip::config::Transport::Tcp)
            .start_turmoil()
            .await
            .unwrap();

        // Discover S1
        let proxy_s1 = runtime
            .find(0x1111)
            .instance(recentip::InstanceId::Id(0x0001))
            .await
            .unwrap();

        // Subscribe to S1 EG1 (contains Event1)
        let _sub_s1_eg1 = proxy_s1
            .subscribe(recentip::EventgroupId::new(0x0001).unwrap())
            .await
            .unwrap();

        // Subscribe to S1 EG2 (contains Event1 + Event2)
        let _sub_s1_eg2 = proxy_s1
            .subscribe(recentip::EventgroupId::new(0x0002).unwrap())
            .await
            .unwrap();

        // Discover S2
        let proxy_s2 = runtime
            .find(0x2222)
            .instance(recentip::InstanceId::Id(0x0001))
            .await
            .unwrap();

        // Subscribe to S2 EG1 (contains Event1)
        let _sub_s2_eg1 = proxy_s2
            .subscribe(recentip::EventgroupId::new(0x0001).unwrap())
            .await
            .unwrap();

        // Subscribe to S2 EG2 (contains Event1 + Event2)
        let _sub_s2_eg2 = proxy_s2
            .subscribe(recentip::EventgroupId::new(0x0002).unwrap())
            .await
            .unwrap();

        // Keep subscriptions alive
        tokio::time::sleep(Duration::from_secs(2)).await;

        Ok(())
    });

    sim.run().unwrap();

    let observed_connections = connections_observed.lock().unwrap();
    let subs = subscriptions_received.lock().unwrap();

    // Verify we got all 4 subscriptions
    assert_eq!(
        subs.len(),
        4,
        "Expected 4 subscriptions (2 services × 2 eventgroups). Got: {}",
        subs.len()
    );

    // TCP connection reuse strategy:
    // - Events contain service_id in header → easy to route across services
    // - Multiple eventgroups within SAME service are harder to distinguish
    //
    // Expected: share connections across services, separate by eventgroup "slot"
    // - Connection A: S1-EG1 + S2-EG1 (same eventgroup, different services)
    // - Connection B: S1-EG2 + S2-EG2 (same eventgroup, different services)
    // → 2 connections total
    assert_eq!(
        observed_connections.len(),
        2,
        "Expected 2 TCP connections (share across services, separate by eventgroup). \
         Received subscriptions on {} connections: {:?}",
        observed_connections.len(),
        observed_connections
    );

    tracing::info!(
        "✓ Multiple eventgroups TCP test: {} connections for 4 subscriptions",
        observed_connections.len()
    );
}

/// When a client both subscribes to events **and** makes RPC calls to the same
/// TCP server, exactly one TCP connection should be used for both — matching
/// `feat_req_someip_644` ("single TCP connection per client–server pair").
///
/// The subscription establishes the connection first (required by
/// `feat_req_someipsd_767` before sending `SubscribeEventgroup`). Any
/// subsequent RPC call to the same server endpoint must reuse that connection
/// rather than opening a second one.
#[test_log::test]
fn tcp_subscription_and_rpc_share_single_connection() {
    use tokio::io::AsyncReadExt;

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(10))
        .max_message_latency(Duration::from_millis(85))
        .build();

    let connections_observed = Arc::new(Mutex::new(HashSet::new()));
    let connections_clone = Arc::clone(&connections_observed);

    const SVC_ID: u16 = 0x5500;
    const INSTANCE_ID: u16 = 0x0001;
    const MAJOR_VERSION: u8 = 1;
    const EVENTGROUP_ID: u16 = 0x0001;
    const METHOD_ID: u16 = 0x0001;
    const TCP_PORT: u16 = 30500;

    sim.host("server", move || {
        let connections = Arc::clone(&connections_clone);
        async move {
            let sd_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30490")
                .await
                .unwrap();
            sd_socket
                .join_multicast_v4("239.255.0.1".parse().unwrap(), "0.0.0.0".parse().unwrap())?;

            let tcp_listener = turmoil::net::TcpListener::bind(format!("0.0.0.0:{TCP_PORT}"))
                .await
                .unwrap();

            // Accept connections and drain their data; count unique remote addrs.
            let connections_task = Arc::clone(&connections);
            tokio::spawn(async move {
                loop {
                    match tcp_listener.accept().await {
                        Ok((mut stream, addr)) => {
                            tracing::info!("TCP connection from {}", addr);
                            connections_task.lock().unwrap().insert(addr);
                            // Drain incoming bytes so the write side of the client doesn't stall.
                            tokio::spawn(async move {
                                let mut buf = [0u8; 4096];
                                loop {
                                    match stream.read(&mut buf).await {
                                        Ok(0) | Err(_) => break,
                                        _ => {}
                                    }
                                }
                            });
                        }
                        Err(_) => break,
                    }
                }
            });

            let server_ip = crate::helpers::ipv4(turmoil::lookup("server"));
            let mut buf = vec![0u8; 65535];
            let mut mc_session = 1u16;
            let mut uc_session = 1u16;
            let mut subscribed = false;

            loop {
                let (len, from) = match tokio::time::timeout(
                    Duration::from_secs(5),
                    sd_socket.recv_from(&mut buf),
                )
                .await
                {
                    Ok(Ok(r)) => r,
                    _ => break,
                };

                let data = &buf[..len];
                if data.len() < 36 {
                    continue;
                }
                let svc = u16::from_be_bytes([data[0], data[1]]);
                let mth = u16::from_be_bytes([data[2], data[3]]);
                if svc != 0xFFFF || mth != 0x8100 {
                    continue;
                }

                match data[24] {
                    0x00 => {
                        // FindService — offer SVC_ID via TCP
                        let offer = build_sd_offer(
                            SVC_ID,
                            INSTANCE_ID,
                            MAJOR_VERSION,
                            0,
                            server_ip,
                            TCP_PORT,
                            0x06, // TCP
                            0xFFFFFF,
                            mc_session,
                            true,
                            false,
                        );
                        mc_session += 1;
                        let _ = sd_socket.send_to(&offer, from).await;
                    }
                    0x06 => {
                        // SubscribeEventgroup
                        let ttl = u32::from_be_bytes([0, data[33], data[34], data[35]]);
                        let ack = build_sd_subscribe_ack(
                            SVC_ID,
                            INSTANCE_ID,
                            MAJOR_VERSION,
                            EVENTGROUP_ID,
                            ttl,
                            uc_session,
                            true,
                        );
                        uc_session += 1;
                        let _ = sd_socket.send_to(&ack, from).await;
                        subscribed = true;
                        // Give a bit of time after ACK for client to process, then we're done.
                        tokio::time::sleep(Duration::from_millis(300)).await;
                    }
                    _ => {}
                }

                if subscribed {
                    // Wait for the client to send the RPC call and then exit.
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    break;
                }
            }

            tracing::info!(
                "Server observed {} TCP connection(s)",
                connections.lock().unwrap().len()
            );
            Ok(())
        }
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::turmoil_builder("client")
            .preferred_transport(recentip::config::Transport::Tcp)
            .start_turmoil()
            .await
            .unwrap();

        // 1. Find the service and subscribe (opens the TCP connection).
        let proxy = runtime
            .find(SVC_ID)
            .instance(recentip::InstanceId::Id(INSTANCE_ID))
            .await
            .unwrap();

        let _sub = proxy
            .subscribe(recentip::EventgroupId::new(EVENTGROUP_ID).unwrap())
            .await
            .unwrap();

        // 2. Make a fire-and-forget RPC call on the same service/proxy.
        //    This must reuse the subscription TCP connection, not open a new one.
        let method = recentip::MethodId::new(METHOD_ID).unwrap();
        proxy.fire_and_forget(method, b"ping").await.unwrap();

        tokio::time::sleep(Duration::from_secs(1)).await;
        Ok(())
    });

    sim.run().unwrap();

    let observed = connections_observed.lock().unwrap();
    assert_eq!(
        observed.len(),
        1,
        "Expected exactly 1 TCP connection for both subscription and RPC to the same server. \
         Got {} connection(s) from addresses: {:?}",
        observed.len(),
        *observed
    );

    tracing::info!("✓ Subscription and RPC share a single TCP connection");
}

/// Mirror of `tcp_subscription_and_rpc_share_single_connection` but with the
/// order of operations swapped: the RPC call is made **before** subscribing.
///
/// The RPC call opens the TCP connection first (in the first subscription slot).
/// The subsequent `subscribe()` must detect the existing connection and reuse it
/// rather than opening a second TCP connection to the same server endpoint.
/// Only one connection should be observed by the server in total.
#[test_log::test]
fn tcp_rpc_first_then_subscription_shares_connection() {
    use tokio::io::AsyncReadExt;

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(10))
        .max_message_latency(Duration::from_millis(85))
        .build();

    let connections_observed = Arc::new(Mutex::new(HashSet::new()));
    let connections_clone = Arc::clone(&connections_observed);

    const SVC_ID: u16 = 0x5501;
    const INSTANCE_ID: u16 = 0x0001;
    const MAJOR_VERSION: u8 = 1;
    const EVENTGROUP_ID: u16 = 0x0001;
    const METHOD_ID: u16 = 0x0001;
    const TCP_PORT: u16 = 30501;

    sim.host("server", move || {
        let connections = Arc::clone(&connections_clone);
        async move {
            let sd_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30490")
                .await
                .unwrap();
            sd_socket
                .join_multicast_v4("239.255.0.1".parse().unwrap(), "0.0.0.0".parse().unwrap())?;

            let tcp_listener = turmoil::net::TcpListener::bind(format!("0.0.0.0:{TCP_PORT}"))
                .await
                .unwrap();

            let connections_task = Arc::clone(&connections);
            tokio::spawn(async move {
                loop {
                    match tcp_listener.accept().await {
                        Ok((mut stream, addr)) => {
                            tracing::info!("TCP connection from {}", addr);
                            connections_task.lock().unwrap().insert(addr);
                            tokio::spawn(async move {
                                let mut buf = [0u8; 4096];
                                loop {
                                    match stream.read(&mut buf).await {
                                        Ok(0) | Err(_) => break,
                                        _ => {}
                                    }
                                }
                            });
                        }
                        Err(_) => break,
                    }
                }
            });

            let server_ip = crate::helpers::ipv4(turmoil::lookup("server"));
            let mut buf = vec![0u8; 65535];
            let mut mc_session = 1u16;
            let mut uc_session = 1u16;
            let mut subscribed = false;

            loop {
                let (len, from) = match tokio::time::timeout(
                    Duration::from_secs(5),
                    sd_socket.recv_from(&mut buf),
                )
                .await
                {
                    Ok(Ok(r)) => r,
                    _ => break,
                };

                let data = &buf[..len];
                if data.len() < 36 {
                    continue;
                }
                let svc = u16::from_be_bytes([data[0], data[1]]);
                let mth = u16::from_be_bytes([data[2], data[3]]);
                if svc != 0xFFFF || mth != 0x8100 {
                    continue;
                }

                match data[24] {
                    0x00 => {
                        // FindService — offer SVC_ID via TCP
                        let offer = build_sd_offer(
                            SVC_ID,
                            INSTANCE_ID,
                            MAJOR_VERSION,
                            0,
                            server_ip,
                            TCP_PORT,
                            0x06, // TCP
                            0xFFFFFF,
                            mc_session,
                            true,
                            false,
                        );
                        mc_session += 1;
                        let _ = sd_socket.send_to(&offer, from).await;
                    }
                    0x06 => {
                        // SubscribeEventgroup
                        let ttl = u32::from_be_bytes([0, data[33], data[34], data[35]]);
                        let ack = build_sd_subscribe_ack(
                            SVC_ID,
                            INSTANCE_ID,
                            MAJOR_VERSION,
                            EVENTGROUP_ID,
                            ttl,
                            uc_session,
                            true,
                        );
                        uc_session += 1;
                        let _ = sd_socket.send_to(&ack, from).await;
                        subscribed = true;
                        tokio::time::sleep(Duration::from_millis(300)).await;
                    }
                    _ => {}
                }

                if subscribed {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    break;
                }
            }

            tracing::info!(
                "Server observed {} TCP connection(s)",
                connections.lock().unwrap().len()
            );
            Ok(())
        }
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::turmoil_builder("client")
            .preferred_transport(recentip::config::Transport::Tcp)
            .start_turmoil()
            .await
            .unwrap();

        let proxy = runtime
            .find(SVC_ID)
            .instance(recentip::InstanceId::Id(INSTANCE_ID))
            .await
            .unwrap();

        // 1. RPC call first — opens the TCP connection.
        let method = recentip::MethodId::new(METHOD_ID).unwrap();
        proxy.fire_and_forget(method, b"ping").await.unwrap();

        // 2. Subscribe — must reuse the connection opened by the RPC call.
        let _sub = proxy
            .subscribe(recentip::EventgroupId::new(EVENTGROUP_ID).unwrap())
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_secs(1)).await;
        Ok(())
    });

    sim.run().unwrap();

    let observed = connections_observed.lock().unwrap();
    assert_eq!(
        observed.len(),
        1,
        "Expected exactly 1 TCP connection when RPC precedes subscription to the same server. \
         Got {} connection(s) from addresses: {:?}",
        observed.len(),
        *observed
    );

    tracing::info!("✓ RPC-first, then subscription: single TCP connection reused");
}

// ============================================================================
// EVENT CHANNEL OVERFLOW (BACKPRESSURE) TESTS
// ============================================================================

/// Service used by the burst test.
const BURST_SERVICE_ID: u16 = 0x1234;
/// Events per eventgroup in the burst; far beyond the client's event channel capacity.
const BURST: u16 = 200;
/// Event in EG1 (first subscription → shared client RPC endpoint).
const SHARED_EVENT: u16 = 0x8001;
/// Event in EG2 (second eventgroup of the same service → dedicated UDP socket).
const DEDICATED_EVENT: u16 = 0x8002;
/// Payload marking the last event the server sends after the burst.
const TAIL_SEQUENCE: u16 = u16::MAX;

/// Drain `subscription` until the tail event arrives or `deadline` elapses.
///
/// Returns the burst sequence numbers received (in arrival order) and whether
/// the tail event was seen.
async fn drain_until_tail(
    subscription: &mut recentip::Subscription,
    deadline: Duration,
) -> (Vec<u16>, bool) {
    let mut burst = Vec::new();
    let collect = async {
        while let Some(event) = subscription.next().await {
            let sequence = u16::from_be_bytes(
                event
                    .payload
                    .as_ref()
                    .try_into()
                    .expect("burst payload is a big-endian u16"),
            );
            if sequence == TAIL_SEQUENCE {
                return true;
            }
            burst.push(sequence);
        }
        false
    };
    let tail_seen = tokio::time::timeout(deadline, collect)
        .await
        .unwrap_or(false);
    (burst, tail_seen)
}

/// A burst larger than the subscription's event channel must only drop the
/// overflow; the subscription must keep delivering afterwards.
///
/// The client subscribes to two eventgroups of the same service:
/// - EG1 is the first subscription → shared client RPC endpoint
/// - EG2 is the second subscription of the same service → dedicated UDP socket
///
/// The server sends a burst far beyond the channel capacity on both
/// eventgroups while the application is not reading, then (after the app had
/// time to drain) one tail event per eventgroup. Both subscription kinds must
/// deliver the tail event: overflow drops events, it does not end the
/// subscription.
#[test_log::test]
fn udp_event_burst_beyond_channel_capacity_keeps_subscription_alive() {
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        // Keep turmoil's per-socket buffer out of the way: the only bound under
        // test is the library's subscription event channel.
        .udp_capacity(4 * usize::from(BURST))
        .build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        let mut offering = runtime
            .offer(BURST_SERVICE_ID, recentip::InstanceId::Id(0x0001))
            .version(1, 0)
            .udp()
            .start()
            .await
            .unwrap();

        let shared_event = offering
            .event(recentip::EventId::new(SHARED_EVENT).unwrap())
            .eventgroup(recentip::EventgroupId::new(0x0001).unwrap())
            .create()
            .await
            .unwrap();
        let dedicated_event = offering
            .event(recentip::EventId::new(DEDICATED_EVENT).unwrap())
            .eventgroup(recentip::EventgroupId::new(0x0002).unwrap())
            .create()
            .await
            .unwrap();

        for _ in 0..2 {
            tokio::time::timeout(
                Duration::from_secs(5),
                crate::helpers::wait_for_subscription(&mut offering),
            )
            .await
            .expect("timed out waiting for both eventgroup subscriptions")
            .expect("offering closed before both subscriptions arrived");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;

        // Burst far beyond the client's channel capacity while the app is not reading.
        for sequence in 0..BURST {
            let payload = sequence.to_be_bytes();
            shared_event.notify(&payload).await.unwrap();
            dedicated_event.notify(&payload).await.unwrap();
        }

        // Give the client time to drain, then prove both subscriptions still deliver.
        tokio::time::sleep(Duration::from_secs(2)).await;
        let tail = TAIL_SEQUENCE.to_be_bytes();
        shared_event.notify(&tail).await.unwrap();
        dedicated_event.notify(&tail).await.unwrap();

        tokio::time::sleep(Duration::from_secs(3)).await;
        Ok(())
    });

    sim.client("client", async {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let proxy = tokio::time::timeout(
            Duration::from_secs(5),
            runtime
                .find(BURST_SERVICE_ID)
                .instance(recentip::InstanceId::Id(0x0001)),
        )
        .await
        .expect("discovery timeout")
        .expect("service available");

        // First subscription of the service → shared client RPC endpoint.
        let mut shared_sub = proxy
            .subscribe(recentip::EventgroupId::new(0x0001).unwrap())
            .await
            .unwrap();
        // Second eventgroup of the same service → dedicated UDP socket.
        let mut dedicated_sub = proxy
            .subscribe(recentip::EventgroupId::new(0x0002).unwrap())
            .await
            .unwrap();

        // Do not read while the burst arrives, so the event channels overflow.
        tokio::time::sleep(Duration::from_secs(1)).await;

        // Drain both concurrently: a subscription left unread while the tail
        // arrives would legitimately drop the tail as overflow.
        let (shared, dedicated) = tokio::join!(
            drain_until_tail(&mut shared_sub, Duration::from_secs(5)),
            drain_until_tail(&mut dedicated_sub, Duration::from_secs(5)),
        );

        for (label, (burst, tail_seen), expected_event) in [
            ("shared-endpoint", shared, SHARED_EVENT),
            ("dedicated-socket", dedicated, DEDICATED_EVENT),
        ] {
            assert!(
                !burst.is_empty() && burst.len() < usize::from(BURST),
                "{label}: burst of {BURST} must overflow the event channel \
                 (received {} burst events)",
                burst.len()
            );
            assert!(
                tail_seen,
                "{label}: subscription stopped delivering after the event channel overflowed \
                 (event {expected_event:04x}, {} burst events drained, tail never arrived)",
                burst.len()
            );
        }

        Ok(())
    });

    sim.run().unwrap();
}

/// Regression: a TCP subscription's local port must never be offered as a
/// reusable UDP subscription endpoint.
///
/// Scenario:
/// - Server offers X (0x6601) TCP-only and Y (0x6602) UDP-only.
/// - Client subscribes X EG1 (TCP), then Y EG1 (shared RPC port), then Y EG2.
/// - Y EG2 needs an endpoint other than the RPC port. The client must bind a
///   real UDP socket for it, not advertise the TCP connection's local port
///   where no UDP socket exists.
/// - Server sends a notification for Y to the advertised Y EG2 endpoint; the
///   client's Y EG2 subscription must receive it.
#[test_log::test]
fn udp_subscription_does_not_reuse_tcp_subscription_port() {
    use tokio::io::AsyncReadExt;

    const SVC_X: u16 = 0x6601;
    const SVC_Y: u16 = 0x6602;
    const INSTANCE_ID: u16 = 0x0001;
    const MAJOR_VERSION: u8 = 1;
    const EVENT_ID: u16 = 0x8001;
    const X_TCP_PORT: u16 = 30502;
    const Y_UDP_PORT: u16 = 30503;

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(15))
        .max_message_latency(Duration::from_millis(10))
        .build();

    let tcp_peers = Arc::new(Mutex::new(HashSet::new()));
    let tcp_peers_server = Arc::clone(&tcp_peers);
    let y_eg2_endpoint = Arc::new(Mutex::new(None::<SocketAddr>));
    let y_eg2_endpoint_server = Arc::clone(&y_eg2_endpoint);
    let y_eg2_received = Arc::new(Mutex::new(None::<Vec<u8>>));
    let y_eg2_received_client = Arc::clone(&y_eg2_received);

    sim.host("server", move || {
        let tcp_peers = Arc::clone(&tcp_peers_server);
        let y_eg2_endpoint = Arc::clone(&y_eg2_endpoint_server);
        async move {
            let sd_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30490")
                .await
                .unwrap();
            sd_socket
                .join_multicast_v4("239.255.0.1".parse().unwrap(), "0.0.0.0".parse().unwrap())?;

            let event_socket = turmoil::net::UdpSocket::bind(format!("0.0.0.0:{Y_UDP_PORT}"))
                .await
                .unwrap();

            let tcp_listener = turmoil::net::TcpListener::bind(format!("0.0.0.0:{X_TCP_PORT}"))
                .await
                .unwrap();
            let tcp_peers_task = Arc::clone(&tcp_peers);
            tokio::spawn(async move {
                while let Ok((mut stream, addr)) = tcp_listener.accept().await {
                    tracing::info!("TCP connection from {}", addr);
                    tcp_peers_task.lock().unwrap().insert(addr);
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        while let Ok(n) = stream.read(&mut buf).await {
                            if n == 0 {
                                break;
                            }
                        }
                    });
                }
            });

            let server_ip = crate::helpers::ipv4(turmoil::lookup("server"));
            let mut buf = vec![0u8; 65535];
            let mut mc_session = 1u16;
            let mut uc_session = 1u16;
            let mut event_sent = false;

            loop {
                let (len, from) = match tokio::time::timeout(
                    Duration::from_secs(5),
                    sd_socket.recv_from(&mut buf),
                )
                .await
                {
                    Ok(Ok(r)) => r,
                    _ => break,
                };

                let data = &buf[..len];
                if data.len() < 36 {
                    continue;
                }
                let svc = u16::from_be_bytes([data[0], data[1]]);
                let mth = u16::from_be_bytes([data[2], data[3]]);
                if svc != 0xFFFF || mth != 0x8100 {
                    continue;
                }

                match data[24] {
                    0x00 => {
                        // FindService — offer X via TCP and Y via UDP
                        let offer_x = build_sd_offer(
                            SVC_X,
                            INSTANCE_ID,
                            MAJOR_VERSION,
                            0,
                            server_ip,
                            X_TCP_PORT,
                            0x06, // TCP
                            0xFFFFFF,
                            mc_session,
                            true,
                            false,
                        );
                        mc_session += 1;
                        let _ = sd_socket.send_to(&offer_x, from).await;
                        // Space SD sends so latency jitter cannot reorder sessions
                        tokio::time::sleep(Duration::from_millis(50)).await;

                        let offer_y = build_sd_offer(
                            SVC_Y,
                            INSTANCE_ID,
                            MAJOR_VERSION,
                            0,
                            server_ip,
                            Y_UDP_PORT,
                            0x11, // UDP
                            0xFFFFFF,
                            mc_session,
                            true,
                            false,
                        );
                        mc_session += 1;
                        let _ = sd_socket.send_to(&offer_y, from).await;
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    0x06 => {
                        // SubscribeEventgroup
                        let sub_svc = u16::from_be_bytes([data[28], data[29]]);
                        let instance_id = u16::from_be_bytes([data[30], data[31]]);
                        let major_version = data[32];
                        let ttl = u32::from_be_bytes([0, data[33], data[34], data[35]]);
                        let eventgroup_id = u16::from_be_bytes([data[38], data[39]]);
                        let endpoint = extract_ipv4_endpoint(data);
                        tracing::info!(
                            "Subscribe {:04x} eg {:04x} from endpoint {:?}",
                            sub_svc,
                            eventgroup_id,
                            endpoint
                        );

                        let ack = build_sd_subscribe_ack(
                            sub_svc,
                            instance_id,
                            major_version,
                            eventgroup_id,
                            ttl,
                            uc_session,
                            true,
                        );
                        uc_session += 1;
                        let _ = sd_socket.send_to(&ack, from).await;
                        tokio::time::sleep(Duration::from_millis(50)).await;

                        if sub_svc == SVC_Y
                            && eventgroup_id == 0x0002
                            && !event_sent
                            && let Some(endpoint) = endpoint
                        {
                            *y_eg2_endpoint.lock().unwrap() = Some(endpoint);
                            tokio::time::sleep(Duration::from_millis(300)).await;

                            // SOME/IP notification for Y, sent to the advertised endpoint
                            let payload = b"y-eg2";
                            let mut event = Vec::with_capacity(16 + payload.len());
                            event.extend_from_slice(&SVC_Y.to_be_bytes());
                            event.extend_from_slice(&EVENT_ID.to_be_bytes());
                            event.extend_from_slice(&(8 + payload.len() as u32).to_be_bytes());
                            event.extend_from_slice(&0x0000u16.to_be_bytes()); // Client ID
                            event.extend_from_slice(&0x0001u16.to_be_bytes()); // Session ID
                            event.push(0x01); // Protocol Version
                            event.push(MAJOR_VERSION); // Interface Version
                            event.push(0x02); // NOTIFICATION
                            event.push(0x00); // E_OK
                            event.extend_from_slice(payload);
                            let _ = event_socket.send_to(&event, endpoint).await;
                            event_sent = true;
                        }
                    }
                    _ => {}
                }

                if event_sent {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    break;
                }
            }
            Ok(())
        }
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        // 1. TCP subscription to X — opens a TCP connection from some local port P.
        let proxy_x = runtime
            .find(SVC_X)
            .instance(recentip::InstanceId::Id(INSTANCE_ID))
            .await
            .unwrap();
        let _sub_x = proxy_x
            .subscribe(recentip::EventgroupId::new(0x0001).unwrap())
            .await
            .unwrap();

        // 2. First UDP subscription to Y — takes the shared RPC port.
        let proxy_y = runtime
            .find(SVC_Y)
            .instance(recentip::InstanceId::Id(INSTANCE_ID))
            .await
            .unwrap();
        let _sub_y_eg1 = proxy_y
            .subscribe(recentip::EventgroupId::new(0x0001).unwrap())
            .await
            .unwrap();

        // 3. Second UDP subscription to Y — needs a different UDP endpoint.
        let mut sub_y_eg2 = proxy_y
            .subscribe(recentip::EventgroupId::new(0x0002).unwrap())
            .await
            .unwrap();

        if let Ok(Some(event)) =
            tokio::time::timeout(Duration::from_secs(3), sub_y_eg2.next()).await
        {
            *y_eg2_received_client.lock().unwrap() = Some(event.payload.to_vec());
        }
        Ok(())
    });

    sim.run().unwrap();

    let tcp_ports: HashSet<u16> = tcp_peers
        .lock()
        .unwrap()
        .iter()
        .map(SocketAddr::port)
        .collect();
    let y_eg2_endpoint = y_eg2_endpoint
        .lock()
        .unwrap()
        .expect("server never saw Subscribe for Y EG2");
    assert!(
        !tcp_ports.is_empty(),
        "server never saw the TCP connection for X"
    );
    assert!(
        !tcp_ports.contains(&y_eg2_endpoint.port()),
        "Y EG2 UDP endpoint {y_eg2_endpoint} reuses the TCP subscription's local port (TCP ports: {tcp_ports:?})"
    );
    assert_eq!(
        y_eg2_received.lock().unwrap().as_deref(),
        Some(&b"y-eg2"[..]),
        "Y EG2 subscription did not receive the event sent to {y_eg2_endpoint}"
    );
}

// ============================================================================
// DEDICATED SOCKET LIFECYCLE TESTS
// ============================================================================

/// Service used by the dedicated-socket release tests.
const RELEASE_SERVICE_ID: u16 = 0x6633;
/// Fixed local port the client binds its dedicated subscription socket to.
const RELEASE_CLIENT_PORT: u16 = 49633;
/// Fixed local port of a second, long-lived dedicated subscription socket.
const RELEASE_OTHER_CLIENT_PORT: u16 = 49634;

/// What the client does right after dropping its fixed-port subscription.
#[derive(Clone, Copy)]
enum AfterDrop {
    /// Stay idle for 500 ms, then bind the port directly (bypassing the runtime).
    BindPortAfterIdle,
    /// Subscribe again on the same port without yielding in between.
    ResubscribeImmediately,
    /// Like `ResubscribeImmediately`, but another eventgroup of the service was
    /// subscribed on its own dedicated socket ([`RELEASE_OTHER_CLIENT_PORT`])
    /// before the drop, and that subscription stays alive throughout.
    ResubscribeImmediatelyWhileOtherSocketOpen,
}

/// Subscribe on [`RELEASE_CLIENT_PORT`], drop the subscription, then run
/// `after_drop`. The server never sends an event, so no datagram ever wakes
/// the dropped subscription's receiver task.
fn run_fixed_port_release_scenario(after_drop: AfterDrop) {
    use recentip::config::{TransportPolicy, TransportPreference};

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        let mut offering = runtime
            .offer(RELEASE_SERVICE_ID, recentip::InstanceId::Id(0x0001))
            .version(1, 0)
            .udp()
            .start()
            .await
            .unwrap();

        // Serve every subscribe attempt without ever sending an event.
        let _ = tokio::time::timeout(Duration::from_secs(10), async {
            while offering.next().await.is_some() {}
        })
        .await;
        Ok(())
    });

    sim.client("client", async move {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::turmoil_builder("client")
            .transport_policy(TransportPolicy::new(vec![
                TransportPreference::udp().with_port(RELEASE_CLIENT_PORT),
            ]))
            .start_turmoil()
            .await
            .unwrap();

        let proxy = tokio::time::timeout(
            Duration::from_secs(5),
            runtime
                .find(RELEASE_SERVICE_ID)
                .instance(recentip::InstanceId::Id(0x0001)),
        )
        .await
        .expect("discovery timeout")
        .expect("service available");

        let eventgroup = recentip::EventgroupId::new(0x0001).unwrap();

        let first = tokio::time::timeout(Duration::from_secs(5), proxy.subscribe(eventgroup))
            .await
            .expect("first subscribe timeout")
            .expect("first subscribe binds the fixed port");

        // Binding another dedicated socket must not make the runtime forget the
        // socket task of `first`, which is still alive at this point.
        let other = match after_drop {
            AfterDrop::ResubscribeImmediatelyWhileOtherSocketOpen => {
                let other_proxy = proxy
                    .clone()
                    .with_transport_policy(TransportPolicy::new(vec![
                        TransportPreference::udp().with_port(RELEASE_OTHER_CLIENT_PORT),
                    ]));
                let other_eventgroup = recentip::EventgroupId::new(0x0002).unwrap();
                let other = tokio::time::timeout(
                    Duration::from_secs(5),
                    other_proxy.subscribe(other_eventgroup),
                )
                .await
                .expect("other subscribe timeout")
                .expect("other subscribe binds its own fixed port");
                Some(other)
            }
            AfterDrop::BindPortAfterIdle | AfterDrop::ResubscribeImmediately => None,
        };
        drop(first);

        match after_drop {
            AfterDrop::BindPortAfterIdle => {
                tokio::time::sleep(Duration::from_millis(500)).await;
                if let Err(e) = turmoil::net::UdpSocket::bind((
                    std::net::Ipv4Addr::UNSPECIFIED,
                    RELEASE_CLIENT_PORT,
                ))
                .await
                {
                    panic!(
                        "dropped subscription still holds fixed port {RELEASE_CLIENT_PORT} \
                         after 500 ms without traffic: {e}"
                    );
                }
            }
            AfterDrop::ResubscribeImmediately
            | AfterDrop::ResubscribeImmediatelyWhileOtherSocketOpen => {
                let second =
                    tokio::time::timeout(Duration::from_secs(5), proxy.subscribe(eventgroup))
                        .await
                        .expect("second subscribe timeout");
                if let Err(e) = second {
                    panic!(
                        "re-subscribing on fixed port {RELEASE_CLIENT_PORT} right after dropping \
                         the previous subscription must succeed, got: {e}"
                    );
                }
            }
        }
        drop(other);

        Ok(())
    });

    sim.run().unwrap();
}

/// Dropping a subscription must close its dedicated UDP socket even when no
/// datagram ever arrives on it again: the port must become bindable.
#[test_log::test]
fn udp_dropped_subscription_releases_fixed_port_without_traffic() {
    run_fixed_port_release_scenario(AfterDrop::BindPortAfterIdle);
}

/// `drop(sub); proxy.subscribe(eg).await` on the same fixed port must succeed:
/// the runtime must not bind the port again while the dropped subscription's
/// socket task has not yet run.
#[test_log::test]
fn udp_resubscribe_on_fixed_port_right_after_drop_succeeds() {
    run_fixed_port_release_scenario(AfterDrop::ResubscribeImmediately);
}

/// Same as [`udp_resubscribe_on_fixed_port_right_after_drop_succeeds`], with
/// another subscription of the service bound to its own dedicated socket in
/// between: opening that socket must not lose track of the dropped
/// subscription's socket task, which still holds the fixed port.
#[test_log::test]
fn udp_resubscribe_on_fixed_port_right_after_drop_succeeds_while_other_socket_open() {
    run_fixed_port_release_scenario(AfterDrop::ResubscribeImmediatelyWhileOtherSocketOpen);
}

// ============================================================================
// STALE SUBSCRIPTION ENDPOINT TESTS
// ============================================================================

/// Service withdrawn by StopOffer and offered again.
const REOFFER_SERVICE_ID: u16 = 0x6634;
/// Fixed local port of the client's dedicated subscription socket (StopOffer test).
const REOFFER_CLIENT_PORT: u16 = 49635;
/// Service whose first subscription is NACKed by a wire-level server.
const NACK_SERVICE_ID: u16 = 0x6635;
/// Fixed local port of the client's dedicated subscription socket (NACK test).
const NACK_CLIENT_PORT: u16 = 49636;
/// Event the server sends to the re-established subscription.
const STALE_TEST_EVENT_ID: u16 = 0x8001;

/// Start a client runtime whose only transport preference is UDP on `port`.
async fn start_fixed_port_client(
    port: u16,
) -> recentip::SomeIp<turmoil::net::UdpSocket, turmoil::net::TcpStream, turmoil::net::TcpListener> {
    use recentip::config::{TransportPolicy, TransportPreference};

    crate::helpers::turmoil_builder("client")
        .transport_policy(TransportPolicy::new(vec![
            TransportPreference::udp().with_port(port),
        ]))
        .start_turmoil()
        .await
        .unwrap()
}

/// A fixed-port subscription whose service was withdrawn (StopOffer) must not
/// leave its port registered once the application drops it: the dedicated
/// socket closed with the subscription, so re-subscribing on the same port
/// after the service is offered again must bind a new socket and get events.
#[test_log::test]
fn udp_resubscribe_on_fixed_port_after_stop_offer_receives_events() {
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;
        let eventgroup = recentip::EventgroupId::new(0x0001).unwrap();

        let mut first = runtime
            .offer(REOFFER_SERVICE_ID, recentip::InstanceId::Id(0x0001))
            .version(1, 0)
            .udp()
            .start()
            .await
            .unwrap();
        tokio::time::timeout(
            Duration::from_secs(5),
            crate::helpers::wait_for_subscription(&mut first),
        )
        .await
        .expect("timed out waiting for the first subscription")
        .expect("offering closed before the first subscription");

        // Withdraw the service (StopOffer) while the client subscription is alive.
        drop(first);
        tokio::time::sleep(Duration::from_secs(1)).await;

        let second = runtime
            .offer(REOFFER_SERVICE_ID, recentip::InstanceId::Id(0x0001))
            .version(1, 0)
            .udp()
            .start()
            .await
            .unwrap();
        let event = second
            .event(recentip::EventId::new(STALE_TEST_EVENT_ID).unwrap())
            .eventgroup(eventgroup)
            .create()
            .await
            .unwrap();

        // The server may count the re-subscription from the same endpoint as a
        // renewal (no `ServiceEvent::Subscribe`), so notify for a fixed period
        // instead of waiting for it.
        for _ in 0..50 {
            event.notify(b"after-reoffer").await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok(())
    });

    sim.client("client", async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let runtime = start_fixed_port_client(REOFFER_CLIENT_PORT).await;
        let eventgroup = recentip::EventgroupId::new(0x0001).unwrap();

        let proxy = tokio::time::timeout(
            Duration::from_secs(5),
            runtime
                .find(REOFFER_SERVICE_ID)
                .instance(recentip::InstanceId::Id(0x0001)),
        )
        .await
        .expect("discovery timeout")
        .expect("service available");
        let first = tokio::time::timeout(Duration::from_secs(5), proxy.subscribe(eventgroup))
            .await
            .expect("first subscribe timeout")
            .expect("first subscribe binds the fixed port");

        // Let the StopOffer arrive before the application drops its subscription.
        tokio::time::sleep(Duration::from_millis(500)).await;
        drop(first);
        drop(proxy);
        // Re-discover only after the server offered again (1 s after its StopOffer):
        // a late multicast offer of the withdrawn offering can re-add the service
        // before that, and subscribing to it would be NACKed.
        tokio::time::sleep(Duration::from_millis(1500)).await;

        let proxy = tokio::time::timeout(
            Duration::from_secs(5),
            runtime
                .find(REOFFER_SERVICE_ID)
                .instance(recentip::InstanceId::Id(0x0001)),
        )
        .await
        .expect("re-discovery timeout")
        .expect("service offered again");
        let mut second = tokio::time::timeout(Duration::from_secs(5), proxy.subscribe(eventgroup))
            .await
            .expect("re-subscribe timeout")
            .expect("re-subscribe on the fixed port succeeds");

        let received = tokio::time::timeout(Duration::from_secs(5), second.next()).await;
        assert!(
            matches!(received, Ok(Some(_))),
            "re-subscription on fixed port {REOFFER_CLIENT_PORT} after StopOffer and re-offer \
             received no event (got {received:?})"
        );
        Ok(())
    });

    sim.run().unwrap();
}

/// A NACKed fixed-port subscription must not leave its port registered: the
/// dedicated socket closed when `subscribe` returned the rejection, so the
/// next subscribe on the same port must bind a new socket and get events.
#[test_log::test]
fn udp_resubscribe_on_fixed_port_after_nack_receives_events() {
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    // Wire-level server: NACKs the first SubscribeEventgroup, ACKs every later
    // one and then sends one event to the endpoint the client advertised.
    sim.host("server", || async {
        let server_ip = crate::helpers::ipv4(turmoil::lookup("server"));
        let sd_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30490").await?;
        sd_socket.join_multicast_v4("239.255.0.1".parse().unwrap(), "0.0.0.0".parse().unwrap())?;
        let event_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30491").await?;
        let sd_multicast: SocketAddr = "239.255.0.1:30490".parse().unwrap();

        let mut multicast_session: u16 = 1;
        let mut unicast_session: u16 = 1;
        let mut rejected_once = false;
        let mut buf = vec![0u8; 65535];

        loop {
            let offer = build_sd_offer(
                NACK_SERVICE_ID,
                0x0001,
                1,
                0,
                server_ip,
                30491,
                0x11, // UDP
                3600,
                multicast_session,
                multicast_session == 1,
                false,
            );
            multicast_session += 1;
            sd_socket.send_to(&offer, sd_multicast).await?;

            let Ok(Ok((len, from))) =
                tokio::time::timeout(Duration::from_millis(200), sd_socket.recv_from(&mut buf))
                    .await
            else {
                continue;
            };
            let data = &buf[..len];
            // Only SubscribeEventgroup (entry type 0x06) for our service.
            if data.len() < 40
                || data[24] != 0x06
                || u16::from_be_bytes([data[28], data[29]]) != NACK_SERVICE_ID
            {
                continue;
            }
            let Some(endpoint) = extract_ipv4_endpoint(data) else {
                continue;
            };
            let eventgroup_id = u16::from_be_bytes([data[38], data[39]]);
            let requested_ttl = u32::from_be_bytes([0, data[33], data[34], data[35]]);

            // TTL 0 turns the SubscribeEventgroupAck entry into a NACK.
            let ttl = if rejected_once { requested_ttl } else { 0 };
            let reply = build_sd_subscribe_ack(
                NACK_SERVICE_ID,
                0x0001,
                1,
                eventgroup_id,
                ttl,
                unicast_session,
                unicast_session == 1,
            );
            unicast_session += 1;
            sd_socket.send_to(&reply, from).await?;

            if rejected_once {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let event = crate::helpers::SomeIpPacketBuilder::notification(
                    NACK_SERVICE_ID,
                    STALE_TEST_EVENT_ID,
                )
                .payload(b"after-nack")
                .build();
                let _ = event_socket.send_to(&event, endpoint).await;
            }
            rejected_once = true;
        }
    });

    sim.client("client", async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let runtime = start_fixed_port_client(NACK_CLIENT_PORT).await;
        let eventgroup = recentip::EventgroupId::new(0x0001).unwrap();

        let proxy = tokio::time::timeout(
            Duration::from_secs(5),
            runtime
                .find(NACK_SERVICE_ID)
                .instance(recentip::InstanceId::Id(0x0001)),
        )
        .await
        .expect("discovery timeout")
        .expect("service available");

        let rejected = tokio::time::timeout(Duration::from_secs(5), proxy.subscribe(eventgroup))
            .await
            .expect("first subscribe timeout");
        assert!(
            matches!(rejected, Err(recentip::Error::SubscriptionRejected)),
            "first subscribe must be rejected by the server's NACK"
        );

        let mut accepted =
            tokio::time::timeout(Duration::from_secs(5), proxy.subscribe(eventgroup))
                .await
                .expect("second subscribe timeout")
                .expect("second subscribe is acknowledged");

        let received = tokio::time::timeout(Duration::from_secs(5), accepted.next()).await;
        assert!(
            matches!(received, Ok(Some(_))),
            "subscription on fixed port {NACK_CLIENT_PORT} after a NACK received no event \
             (got {received:?})"
        );
        Ok(())
    });

    sim.run().unwrap();
}

/// Service whose second-eventgroup subscribe is cancelled before its ACK.
const CANCEL_FIRST_SERVICE_ID: u16 = 0x6636;
/// Service whose second-eventgroup subscription must not reuse the cancelled port.
const CANCEL_SECOND_SERVICE_ID: u16 = 0x6637;

/// A subscribe future cancelled before the ACK closes the dedicated socket it
/// opened; a later `PortSpec::Any` subscription of another service looking for
/// a reusable endpoint must not pick that closed socket's port.
#[test_log::test]
fn udp_subscription_does_not_reuse_port_of_cancelled_subscribe() {
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;

        let _first = runtime
            .offer(CANCEL_FIRST_SERVICE_ID, recentip::InstanceId::Id(0x0001))
            .version(1, 0)
            .udp()
            .start()
            .await
            .unwrap();
        let second = runtime
            .offer(CANCEL_SECOND_SERVICE_ID, recentip::InstanceId::Id(0x0001))
            .version(1, 0)
            .udp()
            .start()
            .await
            .unwrap();
        let event = second
            .event(recentip::EventId::new(STALE_TEST_EVENT_ID).unwrap())
            .eventgroup(recentip::EventgroupId::new(0x0002).unwrap())
            .create()
            .await
            .unwrap();

        for _ in 0..100 {
            event.notify(b"second-eg2").await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok(())
    });

    sim.client("client", async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let runtime = crate::helpers::start_turmoil_runtime("client").await;
        let eventgroup_1 = recentip::EventgroupId::new(0x0001).unwrap();
        let eventgroup_2 = recentip::EventgroupId::new(0x0002).unwrap();

        let first_proxy = tokio::time::timeout(
            Duration::from_secs(5),
            runtime
                .find(CANCEL_FIRST_SERVICE_ID)
                .instance(recentip::InstanceId::Id(0x0001)),
        )
        .await
        .expect("first service discovery timeout")
        .expect("first service available");
        let second_proxy = tokio::time::timeout(
            Duration::from_secs(5),
            runtime
                .find(CANCEL_SECOND_SERVICE_ID)
                .instance(recentip::InstanceId::Id(0x0001)),
        )
        .await
        .expect("second service discovery timeout")
        .expect("second service available");

        // First subscription of the first service → shared client RPC endpoint.
        let _first_eg1 =
            tokio::time::timeout(Duration::from_secs(5), first_proxy.subscribe(eventgroup_1))
                .await
                .expect("first service EG1 subscribe timeout")
                .expect("first service EG1 subscribe");
        // Second eventgroup → dedicated socket; give up before the ACK arrives.
        let cancelled = tokio::time::timeout(
            Duration::from_millis(1),
            first_proxy.subscribe(eventgroup_2),
        )
        .await;
        assert!(
            cancelled.is_err(),
            "first service EG2 subscribe must still await its ACK after 1 ms"
        );

        // First subscription of the second service → shared client RPC endpoint.
        let _second_eg1 =
            tokio::time::timeout(Duration::from_secs(5), second_proxy.subscribe(eventgroup_1))
                .await
                .expect("second service EG1 subscribe timeout")
                .expect("second service EG1 subscribe");
        // Needs an endpoint other than the RPC port: the cancelled socket's port is
        // the only other candidate, but nothing listens on it any more.
        let mut second_eg2 =
            tokio::time::timeout(Duration::from_secs(5), second_proxy.subscribe(eventgroup_2))
                .await
                .expect("second service EG2 subscribe timeout")
                .expect("second service EG2 subscribe");

        let received = tokio::time::timeout(Duration::from_secs(3), second_eg2.next()).await;
        assert!(
            matches!(&received, Ok(Some(event)) if event.event_id.value() == STALE_TEST_EVENT_ID),
            "second service EG2 subscription received no event (got {received:?})"
        );
        Ok(())
    });

    sim.run().unwrap();
}

/// Service whose fixed-port subscribe is cancelled before its ACK.
const ABANDONED_SERVICE_ID: u16 = 0x6638;
/// Service subscribed on the same fixed port right after the cancellation.
const SUCCESSOR_SERVICE_ID: u16 = 0x6639;
/// Fixed local port shared by both subscribe attempts.
const ABANDONED_CLIENT_PORT: u16 = 49637;

/// A subscribe cancelled before its ACK must not leave the server sending its
/// events to the fixed port: once another service's subscription binds that
/// port, it must receive only its own service's events.
#[test_log::test]
fn udp_fixed_port_after_cancelled_subscribe_receives_only_own_service_events() {
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;
        let eventgroup = recentip::EventgroupId::new(0x0001).unwrap();
        let event_id = recentip::EventId::new(STALE_TEST_EVENT_ID).unwrap();

        let abandoned = runtime
            .offer(ABANDONED_SERVICE_ID, recentip::InstanceId::Id(0x0001))
            .version(1, 0)
            .udp()
            .start()
            .await
            .unwrap();
        let successor = runtime
            .offer(SUCCESSOR_SERVICE_ID, recentip::InstanceId::Id(0x0001))
            .version(1, 0)
            .udp()
            .start()
            .await
            .unwrap();
        let abandoned_event = abandoned
            .event(event_id)
            .eventgroup(eventgroup)
            .create()
            .await
            .unwrap();
        let successor_event = successor
            .event(event_id)
            .eventgroup(eventgroup)
            .create()
            .await
            .unwrap();

        for _ in 0..100 {
            abandoned_event.notify(b"from-abandoned").await.unwrap();
            successor_event.notify(b"from-successor").await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok(())
    });

    sim.client("client", async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let runtime = start_fixed_port_client(ABANDONED_CLIENT_PORT).await;
        let eventgroup = recentip::EventgroupId::new(0x0001).unwrap();

        let abandoned_proxy = tokio::time::timeout(
            Duration::from_secs(5),
            runtime
                .find(ABANDONED_SERVICE_ID)
                .instance(recentip::InstanceId::Id(0x0001)),
        )
        .await
        .expect("abandoned service discovery timeout")
        .expect("abandoned service available");
        let successor_proxy = tokio::time::timeout(
            Duration::from_secs(5),
            runtime
                .find(SUCCESSOR_SERVICE_ID)
                .instance(recentip::InstanceId::Id(0x0001)),
        )
        .await
        .expect("successor service discovery timeout")
        .expect("successor service available");

        // Give up before the ACK: no `Subscription` is ever returned for it.
        let cancelled = tokio::time::timeout(
            Duration::from_millis(1),
            abandoned_proxy.subscribe(eventgroup),
        )
        .await;
        assert!(
            cancelled.is_err(),
            "abandoned subscribe must still await its ACK after 1 ms"
        );

        let mut successor_sub = tokio::time::timeout(
            Duration::from_secs(5),
            successor_proxy.subscribe(eventgroup),
        )
        .await
        .expect("successor subscribe timeout")
        .expect("successor subscribe on the fixed port");

        let mut from_abandoned = 0_u32;
        let mut from_successor = 0_u32;
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(event) = successor_sub.next().await {
                match event.payload.as_ref() {
                    b"from-abandoned" => from_abandoned += 1,
                    b"from-successor" => from_successor += 1,
                    other => panic!("unexpected payload {other:?}"),
                }
            }
        })
        .await;

        assert_eq!(
            from_abandoned, 0,
            "successor subscription on fixed port {ABANDONED_CLIENT_PORT} received events of \
             the cancelled subscription's service ({from_successor} of its own)"
        );
        assert!(
            from_successor > 0,
            "successor subscription on fixed port {ABANDONED_CLIENT_PORT} received no event"
        );
        Ok(())
    });

    sim.run().unwrap();
}

/// Service subscribed again right after a cancelled subscribe of the same eventgroup.
const RETRY_SERVICE_ID: u16 = 0x663A;
/// Fixed local port used by both subscribe attempts of the retry test.
const RETRY_CLIENT_PORT: u16 = 49638;

/// Timeout-then-retry: a subscribe cancelled before its ACK, immediately
/// followed by a subscribe of the same eventgroup on the same fixed port, must
/// end with the server subscribed and the retry receiving events.
///
/// The subscribe TTL is infinite, so offer-triggered renewals do not re-send
/// the Subscribe and cannot hide a retry that never subscribed.
#[test_log::test]
fn udp_retry_after_cancelled_subscribe_receives_events() {
    use recentip::config::{TransportPolicy, TransportPreference};

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", || async {
        let runtime = crate::helpers::start_turmoil_runtime("server").await;
        let offering = runtime
            .offer(RETRY_SERVICE_ID, recentip::InstanceId::Id(0x0001))
            .version(1, 0)
            .udp()
            .start()
            .await
            .unwrap();
        let event = offering
            .event(recentip::EventId::new(STALE_TEST_EVENT_ID).unwrap())
            .eventgroup(recentip::EventgroupId::new(0x0001).unwrap())
            .create()
            .await
            .unwrap();

        for _ in 0..120 {
            event.notify(b"retry").await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    });

    sim.client("client", async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let runtime = crate::helpers::turmoil_builder("client")
            .transport_policy(TransportPolicy::new(vec![
                TransportPreference::udp().with_port(RETRY_CLIENT_PORT),
            ]))
            .subscribe_ttl(0xFF_FFFF)
            .start_turmoil()
            .await
            .unwrap();
        let eventgroup = recentip::EventgroupId::new(0x0001).unwrap();

        let proxy = tokio::time::timeout(
            Duration::from_secs(5),
            runtime
                .find(RETRY_SERVICE_ID)
                .instance(recentip::InstanceId::Id(0x0001)),
        )
        .await
        .expect("discovery timeout")
        .expect("service available");

        let cancelled =
            tokio::time::timeout(Duration::from_millis(1), proxy.subscribe(eventgroup)).await;
        assert!(
            cancelled.is_err(),
            "first subscribe must still await its ACK after 1 ms"
        );

        let mut retry = tokio::time::timeout(Duration::from_secs(5), proxy.subscribe(eventgroup))
            .await
            .expect("retry subscribe timeout")
            .expect("retry subscribe on the fixed port");

        let received = tokio::time::timeout(Duration::from_secs(3), retry.next()).await;
        assert!(
            matches!(received, Ok(Some(_))),
            "retry subscription on fixed port {RETRY_CLIENT_PORT} after a cancelled subscribe \
             received no event (got {received:?})"
        );
        Ok(())
    });

    sim.run().unwrap();
}

/// Service whose offers stop reaching the client while its server keeps running.
const EXPIRED_SERVICE_ID: u16 = 0x663B;
/// Service subscribed on the same fixed port after the first one expired.
const SURVIVOR_SERVICE_ID: u16 = 0x663C;
/// Fixed local port shared by both subscriptions of the TTL-expiry test.
const EXPIRY_CLIENT_PORT: u16 = 49639;

/// A subscription removed by discovered-service TTL expiry must be stopped on
/// the server: otherwise the server keeps sending that service's events to the
/// fixed port, and the next subscription bound to it receives them.
///
/// The wire-level server offers the expired service (offer TTL 1 s) only for
/// the first 1.5 s but keeps notifying its subscribers until they send
/// StopSubscribe, like a server whose multicast offers no longer arrive.
#[test_log::test]
fn udp_fixed_port_after_ttl_expiry_receives_only_own_service_events() {
    use crate::wire_format::helpers::{ParsedSdOption, parse_sd_message};

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        // No latency jitter: reordered SD messages of the wire server (its ACKs are
        // sent back to back) would look like a server reboot to the client.
        .max_message_latency(Duration::from_millis(0))
        .build();

    sim.host("server", || async {
        let server_ip = crate::helpers::ipv4(turmoil::lookup("server"));
        let sd_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30490").await?;
        sd_socket.join_multicast_v4("239.255.0.1".parse().unwrap(), "0.0.0.0".parse().unwrap())?;
        let event_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30491").await?;
        let sd_multicast: SocketAddr = "239.255.0.1:30490".parse().unwrap();

        let started = tokio::time::Instant::now();
        let mut multicast_session: u16 = 1;
        let mut unicast_session: u16 = 1;
        // (service_id, client endpoint) of every live subscription.
        let mut subscribers: Vec<(u16, SocketAddr)> = Vec::new();
        let mut buf = vec![0u8; 65535];

        while started.elapsed() < Duration::from_secs(10) {
            // One multicast SD message per 100 ms tick: two sent back to back may
            // arrive reordered, which the client takes for a server reboot. During
            // the first 1.5 s every other tick offers the expiring service.
            let (service_id, ttl) =
                if started.elapsed() < Duration::from_millis(1500) && multicast_session % 2 == 0 {
                    (EXPIRED_SERVICE_ID, 1)
                } else {
                    (SURVIVOR_SERVICE_ID, 3600)
                };
            let offer = build_sd_offer(
                service_id,
                0x0001,
                1,
                0,
                server_ip,
                30491,
                0x11, // UDP
                ttl,
                multicast_session,
                true,
                false,
            );
            multicast_session += 1;
            sd_socket.send_to(&offer, sd_multicast).await?;

            // Handle every SD message of this 100 ms tick (the server also receives
            // its own multicast offers, so one recv per tick would fall behind).
            let tick_end = tokio::time::Instant::now() + Duration::from_millis(100);
            while let Ok(Ok((len, from))) =
                tokio::time::timeout_at(tick_end, sd_socket.recv_from(&mut buf)).await
            {
                let Some((_header, sd)) = parse_sd_message(&buf[..len]) else {
                    continue;
                };
                for entry in sd.subscribe_entries() {
                    let Some(ParsedSdOption::Ipv4Endpoint { addr, port, .. }) =
                        sd.option_at(entry.index_1st_option)
                    else {
                        continue;
                    };
                    let endpoint = SocketAddr::from((*addr, *port));
                    let subscriber = (entry.service_id, endpoint);
                    if entry.is_stop() {
                        subscribers.retain(|s| *s != subscriber);
                        continue;
                    }
                    if !subscribers.contains(&subscriber) {
                        subscribers.push(subscriber);
                    }
                    let ack = build_sd_subscribe_ack(
                        entry.service_id,
                        entry.instance_id,
                        entry.major_version,
                        entry.eventgroup_id,
                        entry.ttl,
                        unicast_session,
                        true,
                    );
                    unicast_session += 1;
                    sd_socket.send_to(&ack, from).await?;
                }
            }

            for &(service_id, endpoint) in &subscribers {
                let payload: &[u8] = if service_id == EXPIRED_SERVICE_ID {
                    b"from-expired"
                } else {
                    b"from-survivor"
                };
                let event = crate::helpers::SomeIpPacketBuilder::notification(
                    service_id,
                    STALE_TEST_EVENT_ID,
                )
                .payload(payload)
                .build();
                let _ = event_socket.send_to(&event, endpoint).await;
            }
        }
        Ok(())
    });

    sim.client("client", async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let runtime = start_fixed_port_client(EXPIRY_CLIENT_PORT).await;
        let eventgroup = recentip::EventgroupId::new(0x0001).unwrap();

        let expired_proxy = tokio::time::timeout(
            Duration::from_secs(5),
            runtime
                .find(EXPIRED_SERVICE_ID)
                .instance(recentip::InstanceId::Id(0x0001)),
        )
        .await
        .expect("expiring service discovery timeout")
        .expect("expiring service available");
        let expired_sub =
            tokio::time::timeout(Duration::from_secs(5), expired_proxy.subscribe(eventgroup))
                .await
                .expect("expiring service subscribe timeout")
                .expect("expiring service subscribe binds the fixed port");

        // Its offers stop after 1.5 s and their 1 s TTL runs out well before this.
        tokio::time::sleep(Duration::from_millis(3500)).await;
        drop(expired_sub);
        drop(expired_proxy);

        let survivor_proxy = tokio::time::timeout(
            Duration::from_secs(5),
            runtime
                .find(SURVIVOR_SERVICE_ID)
                .instance(recentip::InstanceId::Id(0x0001)),
        )
        .await
        .expect("survivor discovery timeout")
        .expect("survivor available");
        let mut survivor_sub =
            tokio::time::timeout(Duration::from_secs(5), survivor_proxy.subscribe(eventgroup))
                .await
                .expect("survivor subscribe timeout")
                .expect("survivor subscribe on the fixed port");

        let mut from_expired = 0_u32;
        let mut from_survivor = 0_u32;
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(event) = survivor_sub.next().await {
                match event.payload.as_ref() {
                    b"from-expired" => from_expired += 1,
                    b"from-survivor" => from_survivor += 1,
                    other => panic!("unexpected payload {other:?}"),
                }
            }
        })
        .await;

        assert_eq!(
            from_expired, 0,
            "survivor subscription on fixed port {EXPIRY_CLIENT_PORT} received events of the \
             TTL-expired service ({from_survivor} of its own)"
        );
        assert!(
            from_survivor > 0,
            "survivor subscription on fixed port {EXPIRY_CLIENT_PORT} received no event"
        );
        Ok(())
    });

    sim.run().unwrap();
}

/// Service whose two-eventgroup subscribe is ACKed for EG1 and NACKed for EG2.
const PARTLY_REJECTED_SERVICE_ID: u16 = 0x663D;
/// Service subscribed on the same fixed port after the rejection.
const AFTER_REJECTION_SERVICE_ID: u16 = 0x663E;
/// Fixed local port shared by both subscribe attempts of the partial-NACK test.
const PARTIAL_NACK_CLIENT_PORT: u16 = 49640;

/// A multi-eventgroup subscribe that is NACKed for one eventgroup fails as a
/// whole, so the eventgroups the server ACKed must be stopped on the server:
/// otherwise it keeps sending their events to the fixed port, and the next
/// subscription bound to it receives them.
#[test_log::test]
fn udp_fixed_port_after_partly_nacked_subscribe_receives_only_own_service_events() {
    use crate::wire_format::helpers::{ParsedSdOption, parse_sd_message};

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        // No latency jitter: reordered SD messages of the wire server (its ACKs are
        // sent back to back) would look like a server reboot to the client.
        .max_message_latency(Duration::from_millis(0))
        .build();

    sim.host("server", || async {
        let server_ip = crate::helpers::ipv4(turmoil::lookup("server"));
        let sd_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30490").await?;
        sd_socket.join_multicast_v4("239.255.0.1".parse().unwrap(), "0.0.0.0".parse().unwrap())?;
        let event_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30491").await?;
        let sd_multicast: SocketAddr = "239.255.0.1:30490".parse().unwrap();

        let started = tokio::time::Instant::now();
        let mut multicast_session: u16 = 1;
        let mut unicast_session: u16 = 1;
        // (service_id, eventgroup_id, client endpoint) of every ACKed subscription.
        let mut subscribers: Vec<(u16, u16, SocketAddr)> = Vec::new();
        let mut buf = vec![0u8; 65535];

        while started.elapsed() < Duration::from_secs(10) {
            // One multicast SD message per 100 ms tick, alternating the services.
            let service_id = if multicast_session % 2 == 0 {
                PARTLY_REJECTED_SERVICE_ID
            } else {
                AFTER_REJECTION_SERVICE_ID
            };
            let offer = build_sd_offer(
                service_id,
                0x0001,
                1,
                0,
                server_ip,
                30491,
                0x11, // UDP
                3600,
                multicast_session,
                true,
                false,
            );
            multicast_session += 1;
            sd_socket.send_to(&offer, sd_multicast).await?;

            let tick_end = tokio::time::Instant::now() + Duration::from_millis(100);
            while let Ok(Ok((len, from))) =
                tokio::time::timeout_at(tick_end, sd_socket.recv_from(&mut buf)).await
            {
                let Some((_header, sd)) = parse_sd_message(&buf[..len]) else {
                    continue;
                };
                for entry in sd.subscribe_entries() {
                    let Some(ParsedSdOption::Ipv4Endpoint { addr, port, .. }) =
                        sd.option_at(entry.index_1st_option)
                    else {
                        continue;
                    };
                    let subscriber = (
                        entry.service_id,
                        entry.eventgroup_id,
                        SocketAddr::from((*addr, *port)),
                    );
                    if entry.is_stop() {
                        subscribers.retain(|s| *s != subscriber);
                        continue;
                    }
                    // TTL 0 turns the SubscribeEventgroupAck entry into a NACK.
                    let rejected =
                        entry.service_id == PARTLY_REJECTED_SERVICE_ID && entry.eventgroup_id == 2;
                    let ttl = if rejected { 0 } else { entry.ttl };
                    if !rejected && !subscribers.contains(&subscriber) {
                        subscribers.push(subscriber);
                    }
                    let reply = build_sd_subscribe_ack(
                        entry.service_id,
                        entry.instance_id,
                        entry.major_version,
                        entry.eventgroup_id,
                        ttl,
                        unicast_session,
                        true,
                    );
                    unicast_session += 1;
                    sd_socket.send_to(&reply, from).await?;
                }
            }

            for &(service_id, _, endpoint) in &subscribers {
                let payload: &[u8] = if service_id == PARTLY_REJECTED_SERVICE_ID {
                    b"from-rejected"
                } else {
                    b"from-successor"
                };
                let event = crate::helpers::SomeIpPacketBuilder::notification(
                    service_id,
                    STALE_TEST_EVENT_ID,
                )
                .payload(payload)
                .build();
                let _ = event_socket.send_to(&event, endpoint).await;
            }
        }
        Ok(())
    });

    sim.client("client", async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let runtime = start_fixed_port_client(PARTIAL_NACK_CLIENT_PORT).await;
        let eventgroup_1 = recentip::EventgroupId::new(0x0001).unwrap();
        let eventgroup_2 = recentip::EventgroupId::new(0x0002).unwrap();

        let rejected_proxy = tokio::time::timeout(
            Duration::from_secs(5),
            runtime
                .find(PARTLY_REJECTED_SERVICE_ID)
                .instance(recentip::InstanceId::Id(0x0001)),
        )
        .await
        .expect("rejected service discovery timeout")
        .expect("rejected service available");
        let rejected = tokio::time::timeout(
            Duration::from_secs(5),
            rejected_proxy.subscribe(eventgroup_1).and(eventgroup_2),
        )
        .await
        .expect("rejected subscribe timeout");
        assert!(
            matches!(rejected, Err(recentip::Error::SubscriptionRejected)),
            "subscribe of EG1 + EG2 must fail on the NACK of EG2"
        );
        // Give the client's StopSubscribe for EG1 time to reach the server. Without
        // that pause, a notification already in flight could still arrive on the
        // rebound port, as after any unsubscribe. What must not happen is that the
        // server keeps sending EG1's events for as long as its subscribe TTL lasts.
        tokio::time::sleep(Duration::from_millis(500)).await;

        let successor_proxy = tokio::time::timeout(
            Duration::from_secs(5),
            runtime
                .find(AFTER_REJECTION_SERVICE_ID)
                .instance(recentip::InstanceId::Id(0x0001)),
        )
        .await
        .expect("successor discovery timeout")
        .expect("successor available");
        let mut successor_sub = tokio::time::timeout(
            Duration::from_secs(5),
            successor_proxy.subscribe(eventgroup_1),
        )
        .await
        .expect("successor subscribe timeout")
        .expect("successor subscribe on the fixed port");

        let mut from_rejected = 0_u32;
        let mut from_successor = 0_u32;
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(event) = successor_sub.next().await {
                match event.payload.as_ref() {
                    b"from-rejected" => from_rejected += 1,
                    b"from-successor" => from_successor += 1,
                    other => panic!("unexpected payload {other:?}"),
                }
            }
        })
        .await;

        assert_eq!(
            from_rejected, 0,
            "successor subscription on fixed port {PARTIAL_NACK_CLIENT_PORT} received events of \
             the rejected subscription's service ({from_successor} of its own)"
        );
        assert!(
            from_successor > 0,
            "successor subscription on fixed port {PARTIAL_NACK_CLIENT_PORT} received no event"
        );
        Ok(())
    });

    sim.run().unwrap();
}

/// Service subscribed twice to EG1 (the second time cancelled), then to EG2.
const DOUBLE_SUBSCRIBE_SERVICE_ID: u16 = 0x663F;
/// Fixed port of the live EG1 subscription.
const DOUBLE_SUBSCRIBE_FIRST_PORT: u16 = 49641;
/// Fixed port of the cancelled second EG1 subscription, later bound for EG2.
const DOUBLE_SUBSCRIBE_SECOND_PORT: u16 = 49642;

/// Dropping one of two subscriptions of the same eventgroup must stop the
/// server sending to the dropped subscription's endpoint, although another
/// subscription of that eventgroup (on another port) stays alive.
///
/// The second EG1 subscribe is never ACKed and gets cancelled, but the server
/// keeps it (an ACK lost on the way). The EG2 subscription that later binds the
/// same port must not receive EG1's events.
#[test_log::test]
fn udp_port_of_dropped_second_subscription_of_eventgroup_receives_only_own_events() {
    use crate::wire_format::helpers::{ParsedSdOption, parse_sd_message};
    use recentip::config::{TransportPolicy, TransportPreference};

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        // No latency jitter: reordered SD messages of the wire server (its ACKs are
        // sent back to back) would look like a server reboot to the client.
        .max_message_latency(Duration::from_millis(0))
        .build();

    sim.host("server", || async {
        let server_ip = crate::helpers::ipv4(turmoil::lookup("server"));
        let sd_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30490").await?;
        sd_socket.join_multicast_v4("239.255.0.1".parse().unwrap(), "0.0.0.0".parse().unwrap())?;
        let event_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30491").await?;
        let sd_multicast: SocketAddr = "239.255.0.1:30490".parse().unwrap();

        let started = tokio::time::Instant::now();
        let mut multicast_session: u16 = 1;
        let mut unicast_session: u16 = 1;
        // (eventgroup_id, client endpoint) of every subscription, ACKed or not.
        let mut subscribers: Vec<(u16, SocketAddr)> = Vec::new();
        let mut buf = vec![0u8; 65535];

        while started.elapsed() < Duration::from_secs(12) {
            let offer = build_sd_offer(
                DOUBLE_SUBSCRIBE_SERVICE_ID,
                0x0001,
                1,
                0,
                server_ip,
                30491,
                0x11, // UDP
                3600,
                multicast_session,
                true,
                false,
            );
            multicast_session += 1;
            sd_socket.send_to(&offer, sd_multicast).await?;

            let tick_end = tokio::time::Instant::now() + Duration::from_millis(100);
            while let Ok(Ok((len, from))) =
                tokio::time::timeout_at(tick_end, sd_socket.recv_from(&mut buf)).await
            {
                let Some((_header, sd)) = parse_sd_message(&buf[..len]) else {
                    continue;
                };
                for entry in sd.subscribe_entries() {
                    let Some(ParsedSdOption::Ipv4Endpoint { addr, port, .. }) =
                        sd.option_at(entry.index_1st_option)
                    else {
                        continue;
                    };
                    let subscriber = (entry.eventgroup_id, SocketAddr::from((*addr, *port)));
                    if entry.is_stop() {
                        subscribers.retain(|s| *s != subscriber);
                        continue;
                    }
                    if !subscribers.contains(&subscriber) {
                        subscribers.push(subscriber);
                    }
                    // The ACK for the second EG1 subscription "gets lost".
                    if entry.eventgroup_id == 1 && *port == DOUBLE_SUBSCRIBE_SECOND_PORT {
                        continue;
                    }
                    let ack = build_sd_subscribe_ack(
                        entry.service_id,
                        entry.instance_id,
                        entry.major_version,
                        entry.eventgroup_id,
                        entry.ttl,
                        unicast_session,
                        true,
                    );
                    unicast_session += 1;
                    sd_socket.send_to(&ack, from).await?;
                }
            }

            for &(eventgroup_id, endpoint) in &subscribers {
                let (event_id, payload): (u16, &[u8]) = if eventgroup_id == 1 {
                    (0x8001, b"eg1")
                } else {
                    (0x8002, b"eg2")
                };
                let event = crate::helpers::SomeIpPacketBuilder::notification(
                    DOUBLE_SUBSCRIBE_SERVICE_ID,
                    event_id,
                )
                .payload(payload)
                .build();
                let _ = event_socket.send_to(&event, endpoint).await;
            }
        }
        Ok(())
    });

    sim.client("client", async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let runtime = crate::helpers::turmoil_builder("client")
            .transport_policy(TransportPolicy::new(vec![
                TransportPreference::udp().with_port(DOUBLE_SUBSCRIBE_FIRST_PORT),
                TransportPreference::udp().with_port(DOUBLE_SUBSCRIBE_SECOND_PORT),
            ]))
            .start_turmoil()
            .await
            .unwrap();
        let eventgroup_1 = recentip::EventgroupId::new(0x0001).unwrap();
        let eventgroup_2 = recentip::EventgroupId::new(0x0002).unwrap();

        let proxy = tokio::time::timeout(
            Duration::from_secs(5),
            runtime
                .find(DOUBLE_SUBSCRIBE_SERVICE_ID)
                .instance(recentip::InstanceId::Id(0x0001)),
        )
        .await
        .expect("discovery timeout")
        .expect("service available");

        // Live EG1 subscription on the first port.
        let _first_eg1 =
            tokio::time::timeout(Duration::from_secs(5), proxy.subscribe(eventgroup_1))
                .await
                .expect("first EG1 subscribe timeout")
                .expect("first EG1 subscribe");
        // Second EG1 subscription goes to the second port; its ACK never comes.
        let cancelled =
            tokio::time::timeout(Duration::from_secs(1), proxy.subscribe(eventgroup_1)).await;
        assert!(
            cancelled.is_err(),
            "second EG1 subscribe must time out without an ACK"
        );

        // The first port is taken by EG1, so EG2 binds the second port again.
        let mut eg2 = tokio::time::timeout(Duration::from_secs(5), proxy.subscribe(eventgroup_2))
            .await
            .expect("EG2 subscribe timeout")
            .expect("EG2 subscribe on the second port");

        // Discard what was in flight before the server processed a StopSubscribe
        // sent with this subscribe, then count.
        let _ = tokio::time::timeout(Duration::from_millis(500), async {
            while eg2.next().await.is_some() {}
        })
        .await;
        let mut eg1_events = 0_u32;
        let mut eg2_events = 0_u32;
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(event) = eg2.next().await {
                match event.payload.as_ref() {
                    b"eg1" => eg1_events += 1,
                    b"eg2" => eg2_events += 1,
                    other => panic!("unexpected payload {other:?}"),
                }
            }
        })
        .await;

        assert_eq!(
            eg1_events, 0,
            "EG2 subscription on port {DOUBLE_SUBSCRIBE_SECOND_PORT} received EG1 events of \
             the cancelled subscription ({eg2_events} of its own)"
        );
        assert!(
            eg2_events > 0,
            "EG2 subscription on port {DOUBLE_SUBSCRIBE_SECOND_PORT} received no event"
        );
        Ok(())
    });

    sim.run().unwrap();
}

// ============================================================================
// EVENT ROUTING ON SHARED SUBSCRIPTION ENDPOINTS
// ============================================================================

/// First service of the event routing tests.
const ROUTING_SERVICE_A: u16 = 0x1111;
/// Second service of the event routing tests.
const ROUTING_SERVICE_B: u16 = 0x2222;

/// Subscriber endpoint the server saw per (service ID, eventgroup ID).
type SubscriberEndpoints = Arc<Mutex<HashMap<(u16, u16), SocketAddrV4>>>;

/// The single event a routing service notifies for `eventgroup`, as a
/// subscription receives it: (event ID, payload naming service and eventgroup).
fn routing_event(service_id: u16, eventgroup: u16) -> (u16, Vec<u8>) {
    (
        0x8000 | eventgroup,
        [service_id.to_be_bytes(), eventgroup.to_be_bytes()].concat(),
    )
}

/// Wait for the next Subscribe on `offering`: (eventgroup ID, subscriber endpoint).
async fn next_subscriber(offering: &mut recentip::ServiceOffering) -> Option<(u16, SocketAddrV4)> {
    loop {
        if let recentip::handle::ServiceEvent::Subscribe { eventgroup, client } =
            offering.next().await?
        {
            return Some((eventgroup.value(), client.address));
        }
    }
}

/// Server of the event routing tests.
///
/// Offers both routing services over UDP with one event per eventgroup in
/// `1..=eventgroups`, records every subscriber endpoint in `subscribers`, and
/// once each eventgroup of both services has a subscriber, notifies every
/// event once (see [`routing_event`]). With `stop_service_b`, service B stops
/// offering first, and only service A's events are notified.
async fn run_routing_server(
    eventgroups: u16,
    subscribers: SubscriberEndpoints,
    stop_service_b: bool,
) -> turmoil::Result {
    let runtime = crate::helpers::start_turmoil_runtime("server").await;

    let mut offerings = Vec::new();
    let mut events = Vec::new();
    for service_id in [ROUTING_SERVICE_A, ROUTING_SERVICE_B] {
        let offering = runtime
            .offer(service_id, recentip::InstanceId::Id(0x0001))
            .version(1, 0)
            .udp()
            .start()
            .await
            .unwrap();
        for eventgroup in 1..=eventgroups {
            let event = offering
                .event(recentip::EventId::new(routing_event(service_id, eventgroup).0).unwrap())
                .eventgroup(recentip::EventgroupId::new(eventgroup).unwrap())
                .create()
                .await
                .unwrap();
            events.push((service_id, eventgroup, event));
        }
        offerings.push((service_id, offering));
    }

    for (service_id, offering) in &mut offerings {
        let service_id = *service_id;
        while (1..=eventgroups).any(|eventgroup| {
            !subscribers
                .lock()
                .unwrap()
                .contains_key(&(service_id, eventgroup))
        }) {
            let (eventgroup, endpoint) =
                tokio::time::timeout(Duration::from_secs(5), next_subscriber(offering))
                    .await
                    .expect("timed out waiting for every eventgroup subscription")
                    .expect("offering closed before every eventgroup was subscribed");
            subscribers
                .lock()
                .unwrap()
                .insert((service_id, eventgroup), endpoint);
        }
    }
    tokio::time::sleep(Duration::from_millis(200)).await;

    if stop_service_b {
        // Dropping the offering sends StopOfferService.
        offerings.retain(|(service_id, _)| *service_id != ROUTING_SERVICE_B);
        events.retain(|(service_id, _, _)| *service_id != ROUTING_SERVICE_B);
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    for (service_id, eventgroup, event) in &events {
        event
            .notify(&routing_event(*service_id, *eventgroup).1)
            .await
            .unwrap();
    }

    tokio::time::sleep(Duration::from_secs(3)).await;
    Ok(())
}

/// Collect every event `subscription` delivers within `window` as (event ID, payload).
async fn collect_events(
    subscription: &mut recentip::Subscription,
    window: Duration,
) -> Vec<(u16, Vec<u8>)> {
    collect_until_end(subscription, window).await.0
}

/// Collect the events `subscription` delivers within `window` as (event ID, payload),
/// and whether it ended (`next()` returned `None`) within `window`.
async fn collect_until_end(
    subscription: &mut recentip::Subscription,
    window: Duration,
) -> (Vec<(u16, Vec<u8>)>, bool) {
    let mut received = Vec::new();
    let ended = tokio::time::timeout(window, async {
        while let Some(event) = subscription.next().await {
            received.push((event.event_id.value(), event.payload.to_vec()));
        }
    })
    .await
    .is_ok();
    (received, ended)
}

/// A subscription sharing another service's dedicated UDP socket must end
/// (`next()` returns `None`) when its service stops offering, like any other
/// subscription; the socket keeps routing the owner's events.
///
/// Same layout as [`udp_reused_dedicated_socket_routes_events_by_service`]:
/// B/EG2 shares A/EG2's dedicated socket. Then service B stops offering.
#[test_log::test]
fn udp_shared_dedicated_socket_subscription_ends_when_service_stops_offering() {
    let subscribers = SubscriberEndpoints::default();
    let server_subscribers = Arc::clone(&subscribers);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", move || {
        run_routing_server(2, Arc::clone(&server_subscribers), true)
    });

    sim.client("client", async {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let eventgroup = |id| recentip::EventgroupId::new(id).unwrap();

        let proxy_a = tokio::time::timeout(
            Duration::from_secs(5),
            runtime
                .find(ROUTING_SERVICE_A)
                .instance(recentip::InstanceId::Id(0x0001)),
        )
        .await
        .expect("discovery of service A timed out")
        .expect("service A available");
        let mut a_eg1 = proxy_a.subscribe(eventgroup(1)).await.unwrap();
        // Second eventgroup of A → dedicated UDP socket.
        let mut a_eg2 = proxy_a.subscribe(eventgroup(2)).await.unwrap();

        let proxy_b = tokio::time::timeout(
            Duration::from_secs(5),
            runtime
                .find(ROUTING_SERVICE_B)
                .instance(recentip::InstanceId::Id(0x0001)),
        )
        .await
        .expect("discovery of service B timed out")
        .expect("service B available");
        let mut b_eg1 = proxy_b.subscribe(eventgroup(1)).await.unwrap();
        // Second eventgroup of B → shares A/EG2's dedicated socket.
        let mut b_eg2 = proxy_b.subscribe(eventgroup(2)).await.unwrap();

        let window = Duration::from_secs(4);
        let (a1, a2, b1, b2) = tokio::join!(
            collect_events(&mut a_eg1, window),
            collect_events(&mut a_eg2, window),
            collect_until_end(&mut b_eg1, window),
            collect_until_end(&mut b_eg2, window),
        );

        assert_eq!(
            [("B/EG1", b1), ("B/EG2", b2)],
            [("B/EG1", (vec![], true)), ("B/EG2", (vec![], true))],
            "(events, ended) per subscription of the service that stopped offering"
        );
        assert_eq!(
            [("A/EG1", a1), ("A/EG2", a2)],
            [
                ("A/EG1", vec![routing_event(ROUTING_SERVICE_A, 1)]),
                ("A/EG2", vec![routing_event(ROUTING_SERVICE_A, 2)]),
            ],
            "events per subscription of the service still offering"
        );

        Ok(())
    });

    sim.run().unwrap();

    // Premise: B/EG2 shared A/EG2's dedicated socket.
    let subscribers = subscribers.lock().unwrap();
    assert_eq!(
        subscribers[&(ROUTING_SERVICE_B, 2)],
        subscribers[&(ROUTING_SERVICE_A, 2)],
        "premise: B/EG2 must share A/EG2's dedicated socket"
    );
}

/// A dedicated UDP subscription socket reused by another service must deliver
/// that service's events to the reusing subscription, not to the socket owner.
///
/// - A/EG1, B/EG1: first subscription of each service → shared client RPC endpoint
/// - A/EG2: second eventgroup of service A → dedicated UDP socket
/// - B/EG2: second eventgroup of service B → reuses A/EG2's dedicated socket
///
/// The server notifies one event per (service, eventgroup); every subscription
/// must receive exactly the event of its own service and eventgroup.
#[test_log::test]
fn udp_reused_dedicated_socket_routes_events_by_service() {
    let subscribers = SubscriberEndpoints::default();
    let server_subscribers = Arc::clone(&subscribers);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", move || {
        run_routing_server(2, Arc::clone(&server_subscribers), false)
    });

    sim.client("client", async {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let eventgroup = |id| recentip::EventgroupId::new(id).unwrap();

        let proxy_a = tokio::time::timeout(
            Duration::from_secs(5),
            runtime
                .find(ROUTING_SERVICE_A)
                .instance(recentip::InstanceId::Id(0x0001)),
        )
        .await
        .expect("discovery of service A timed out")
        .expect("service A available");
        // First subscription of A → shared client RPC endpoint.
        let mut a_eg1 = proxy_a.subscribe(eventgroup(1)).await.unwrap();
        // Second eventgroup of A → dedicated UDP socket.
        let mut a_eg2 = proxy_a.subscribe(eventgroup(2)).await.unwrap();

        let proxy_b = tokio::time::timeout(
            Duration::from_secs(5),
            runtime
                .find(ROUTING_SERVICE_B)
                .instance(recentip::InstanceId::Id(0x0001)),
        )
        .await
        .expect("discovery of service B timed out")
        .expect("service B available");
        // First subscription of B → shared client RPC endpoint.
        let mut b_eg1 = proxy_b.subscribe(eventgroup(1)).await.unwrap();
        // Second eventgroup of B → reuses A/EG2's dedicated socket.
        let mut b_eg2 = proxy_b.subscribe(eventgroup(2)).await.unwrap();

        let window = Duration::from_secs(3);
        let (a1, a2, b1, b2) = tokio::join!(
            collect_events(&mut a_eg1, window),
            collect_events(&mut a_eg2, window),
            collect_events(&mut b_eg1, window),
            collect_events(&mut b_eg2, window),
        );

        // Every subscription receives exactly the event of its own service and eventgroup.
        assert_eq!(
            [("A/EG1", a1), ("A/EG2", a2), ("B/EG1", b1), ("B/EG2", b2)],
            [
                ("A/EG1", vec![routing_event(ROUTING_SERVICE_A, 1)]),
                ("A/EG2", vec![routing_event(ROUTING_SERVICE_A, 2)]),
                ("B/EG1", vec![routing_event(ROUTING_SERVICE_B, 1)]),
                ("B/EG2", vec![routing_event(ROUTING_SERVICE_B, 2)]),
            ],
            "events per subscription (event ID, payload = service ID ++ eventgroup ID)"
        );

        Ok(())
    });

    sim.run().unwrap();

    // Premise: B/EG2 shared A/EG2's dedicated socket, apart from the RPC endpoint.
    let subscribers = subscribers.lock().unwrap();
    let a_eg2 = subscribers[&(ROUTING_SERVICE_A, 2)];
    assert_eq!(
        subscribers[&(ROUTING_SERVICE_B, 2)],
        a_eg2,
        "premise: B/EG2 must reuse A/EG2's dedicated socket"
    );
    assert_ne!(
        subscribers[&(ROUTING_SERVICE_A, 1)],
        a_eg2,
        "premise: A/EG2 must use a dedicated socket, not the shared RPC endpoint"
    );
}

/// A first subscription whose fixed local port is already bound by another
/// service's dedicated UDP socket shares that socket; its events must reach
/// its own subscription, not the socket owner.
#[test_log::test]
fn udp_fixed_port_shared_with_other_service_routes_events_by_service() {
    const SHARED_PORT: u16 = 49_650;

    let subscribers = SubscriberEndpoints::default();
    let server_subscribers = Arc::clone(&subscribers);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", move || {
        run_routing_server(1, Arc::clone(&server_subscribers), false)
    });

    sim.client("client", async {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let policy = recentip::TransportPolicy::new(vec![
            recentip::config::TransportPreference::udp().with_port(SHARED_PORT),
        ]);
        let eventgroup = recentip::EventgroupId::new(1).unwrap();

        let proxy_a = tokio::time::timeout(
            Duration::from_secs(5),
            runtime
                .find(ROUTING_SERVICE_A)
                .instance(recentip::InstanceId::Id(0x0001)),
        )
        .await
        .expect("discovery of service A timed out")
        .expect("service A available")
        .with_transport_policy(policy.clone());
        // Binds the dedicated UDP socket on SHARED_PORT.
        let mut sub_a = proxy_a.subscribe(eventgroup).await.unwrap();

        let proxy_b = tokio::time::timeout(
            Duration::from_secs(5),
            runtime
                .find(ROUTING_SERVICE_B)
                .instance(recentip::InstanceId::Id(0x0001)),
        )
        .await
        .expect("discovery of service B timed out")
        .expect("service B available")
        .with_transport_policy(policy);
        // SHARED_PORT is already bound by A's socket → shares it.
        let mut sub_b = proxy_b.subscribe(eventgroup).await.unwrap();

        let window = Duration::from_secs(3);
        let (a, b) = tokio::join!(
            collect_events(&mut sub_a, window),
            collect_events(&mut sub_b, window),
        );

        // Each subscription receives exactly its own service's event.
        assert_eq!(
            [("A", a), ("B", b)],
            [
                ("A", vec![routing_event(ROUTING_SERVICE_A, 1)]),
                ("B", vec![routing_event(ROUTING_SERVICE_B, 1)]),
            ],
            "events per subscription (event ID, payload = service ID ++ eventgroup ID)"
        );

        Ok(())
    });

    sim.run().unwrap();

    // Premise: both subscriptions used the requested fixed port.
    let subscribers = subscribers.lock().unwrap();
    for service_id in [ROUTING_SERVICE_A, ROUTING_SERVICE_B] {
        assert_eq!(
            subscribers[&(service_id, 1)].port(),
            SHARED_PORT,
            "premise: service {service_id:04x} must subscribe from port {SHARED_PORT}"
        );
    }
}

/// Two major versions of one service instance share a fixed-port dedicated UDP
/// socket (subscription endpoint usage does not distinguish major versions).
/// After the v1 subscription is dropped, the v2 subscription must still end
/// (`next()` returns `None`) when v2 stops offering.
#[test_log::test]
fn udp_fixed_port_major_version_subscription_ends_after_other_version_left() {
    const SERVICE_ID: u16 = 0x3333;
    const SHARED_PORT: u16 = 49_651;

    let subscriber_ports = Arc::new(Mutex::new(Vec::new()));
    let server_subscriber_ports = Arc::clone(&subscriber_ports);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", move || {
        let subscriber_ports = Arc::clone(&server_subscriber_ports);
        async move {
            let runtime = crate::helpers::start_turmoil_runtime("server").await;

            let mut offerings = Vec::new();
            for major_version in [1, 2] {
                offerings.push(
                    runtime
                        .offer(SERVICE_ID, recentip::InstanceId::Id(0x0001))
                        .version(major_version, 0)
                        .udp()
                        .start()
                        .await
                        .unwrap(),
                );
            }
            let [mut v1, mut v2] = <[_; 2]>::try_from(offerings).ok().unwrap();

            for offering in [&mut v1, &mut v2] {
                let (_, endpoint) =
                    tokio::time::timeout(Duration::from_secs(5), next_subscriber(offering))
                        .await
                        .expect("timed out waiting for the subscription")
                        .expect("offering closed before the subscription");
                subscriber_ports.lock().unwrap().push(endpoint.port());
            }

            // Wait for the client to drop its v1 subscription.
            tokio::time::timeout(Duration::from_secs(5), async {
                while !matches!(
                    v1.next().await.expect("v1 offering closed"),
                    recentip::handle::ServiceEvent::Unsubscribe { .. }
                ) {}
            })
            .await
            .expect("timed out waiting for the v1 unsubscribe");

            // Dropping the offering sends StopOfferService for v2.
            drop(v2);
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok(())
        }
    });

    sim.client("client", async {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let policy = recentip::TransportPolicy::new(vec![
            recentip::config::TransportPreference::udp().with_port(SHARED_PORT),
        ]);
        let mut subscriptions = Vec::new();
        for major_version in [1u8, 2] {
            let proxy = tokio::time::timeout(
                Duration::from_secs(5),
                runtime
                    .find(SERVICE_ID)
                    .instance(recentip::InstanceId::Id(0x0001))
                    .major_version(major_version),
            )
            .await
            .expect("discovery timed out")
            .expect("service available")
            .with_transport_policy(policy.clone());
            subscriptions.push(
                proxy
                    .subscribe(recentip::EventgroupId::new(1).unwrap())
                    .await
                    .unwrap(),
            );
        }
        let mut v2 = subscriptions.pop().unwrap();
        // Drop the v1 subscription: unsubscribes and unregisters the shared port.
        drop(subscriptions);

        assert_eq!(
            collect_until_end(&mut v2, Duration::from_secs(4)).await,
            (vec![], true),
            "v2 subscription (events, ended) after v2 stopped offering"
        );

        Ok(())
    });

    sim.run().unwrap();

    assert_eq!(
        *subscriber_ports.lock().unwrap(),
        [SHARED_PORT, SHARED_PORT],
        "premise: v1 and v2 must share the fixed port"
    );
}

/// A server may announce a new UDP endpoint in an Offer refresh while the
/// client's subscriptions stay alive (they are renewed, not ended). Events sent
/// from the new endpoint must still reach the subscription on the dedicated
/// UDP socket, as they reach the one on the shared client RPC endpoint.
///
/// Wire-level server: offers the service at `OLD_PORT`, ACKs EG1 (shared RPC
/// endpoint) and EG2 (dedicated socket), then refreshes the Offer with
/// `NEW_PORT` and notifies both eventgroups from `NEW_PORT`.
#[test_log::test]
fn udp_dedicated_socket_follows_offered_endpoint_change() {
    const SERVICE_ID: u16 = 0x4444;
    const OLD_PORT: u16 = 30491;
    const NEW_PORT: u16 = 30492;

    let subscribers: Arc<Mutex<HashMap<u16, SocketAddr>>> = Arc::default();
    let server_subscribers = Arc::clone(&subscribers);

    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    sim.host("server", move || {
        let subscribers = Arc::clone(&server_subscribers);
        async move {
            let sd_socket = turmoil::net::UdpSocket::bind("0.0.0.0:30490").await?;
            sd_socket
                .join_multicast_v4("239.255.0.1".parse().unwrap(), "0.0.0.0".parse().unwrap())?;
            let event_socket = turmoil::net::UdpSocket::bind(("0.0.0.0", NEW_PORT)).await?;
            let server_ip = crate::helpers::ipv4(turmoil::lookup("server"));

            let mut session_id = 1u16;
            let offer = |port: u16, session_id: u16| {
                build_sd_offer(
                    SERVICE_ID, 0x0001, 1, 0, server_ip, port, 0x11, 0xFFFFFF, session_id, true,
                    false,
                )
            };
            let mut moved = false;
            let mut buf = vec![0u8; 65535];
            loop {
                let Ok(Ok((len, from))) =
                    tokio::time::timeout(Duration::from_secs(3), sd_socket.recv_from(&mut buf))
                        .await
                else {
                    break;
                };
                let data = &buf[..len];
                if data.len() < 40 || data[..4] != [0xFF, 0xFF, 0x81, 0x00] {
                    continue;
                }
                match data[24] {
                    0x00 => {
                        let port = if moved { NEW_PORT } else { OLD_PORT };
                        sd_socket.send_to(&offer(port, session_id), from).await?;
                        session_id += 1;
                    }
                    0x06 => {
                        let eventgroup = u16::from_be_bytes([data[38], data[39]]);
                        if let Some(endpoint) = extract_ipv4_endpoint(data) {
                            subscribers
                                .lock()
                                .unwrap()
                                .entry(eventgroup)
                                .or_insert(endpoint);
                        }
                        let ack = build_sd_subscribe_ack(
                            SERVICE_ID, 0x0001, 1, eventgroup, 0xFFFFFF, session_id, true,
                        );
                        sd_socket.send_to(&ack, from).await?;
                        session_id += 1;
                    }
                    _ => {}
                }

                let endpoints = subscribers.lock().unwrap().clone();
                if !moved && endpoints.len() == 2 {
                    moved = true;
                    // Offer refresh announcing the new UDP endpoint.
                    sd_socket
                        .send_to(&offer(NEW_PORT, session_id), from)
                        .await?;
                    session_id += 1;
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    for (eventgroup, endpoint) in endpoints {
                        let notification = crate::helpers::SomeIpPacketBuilder::notification(
                            SERVICE_ID,
                            0x8000 | eventgroup,
                        )
                        .payload(&eventgroup.to_be_bytes())
                        .build();
                        event_socket.send_to(&notification, endpoint).await?;
                    }
                }
            }
            Ok(())
        }
    });

    sim.client("client", async {
        tokio::time::sleep(Duration::from_millis(100)).await;

        let runtime = crate::helpers::start_turmoil_runtime("client").await;

        let proxy = tokio::time::timeout(
            Duration::from_secs(5),
            runtime
                .find(SERVICE_ID)
                .instance(recentip::InstanceId::Id(0x0001)),
        )
        .await
        .expect("discovery timed out")
        .expect("service available");
        // First subscription → shared client RPC endpoint.
        let mut eg1 = proxy
            .subscribe(recentip::EventgroupId::new(1).unwrap())
            .await
            .unwrap();
        // Second eventgroup of the same service → dedicated UDP socket.
        let mut eg2 = proxy
            .subscribe(recentip::EventgroupId::new(2).unwrap())
            .await
            .unwrap();

        let window = Duration::from_secs(3);
        let (eg1_events, eg2_events) = tokio::join!(
            collect_events(&mut eg1, window),
            collect_events(&mut eg2, window),
        );
        assert_eq!(
            [("EG1", eg1_events), ("EG2", eg2_events)],
            [
                ("EG1", vec![(0x8001, vec![0, 1])]),
                ("EG2", vec![(0x8002, vec![0, 2])]),
            ],
            "events per subscription after the offered UDP endpoint changed"
        );

        Ok(())
    });

    sim.run().unwrap();

    let subscribers = subscribers.lock().unwrap();
    assert_ne!(
        subscribers[&1], subscribers[&2],
        "premise: EG2 must use a dedicated socket, not the shared RPC endpoint"
    );
}
