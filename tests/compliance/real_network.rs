//! Real Network Integration Tests
//!
//! These tests use the actual tokio network stack instead of turmoil simulation.
//! They verify that the runtime works correctly with real sockets.
//!
//! **NOTE**: These tests require that all participants listen on the same multicast port (30490).
//! On Linux and recent macOS, this is supported via `SO_REUSEPORT`.
//!
//! To run these tests, you need either:
//! - A platform with `SO_REUSEPORT` support (Linux, recent macOS)
//! - Separate machines or containers with their own network stacks
//!
//! The turmoil-based tests provide comprehensive
//! network testing with simulated separate hosts.

use recentip::{EventId, EventgroupId, InstanceId, MethodId, ServiceEvent, Transport};
use socket2::{Domain, Protocol, Socket, Type};
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;
use tokio::sync::mpsc;

use crate::helpers::configure_tracing;

#[cfg(feature = "slow-tests")]
use std::net::SocketAddrV4;

// ============================================================================
// Test Service Definition
// ============================================================================

const ECHO_SERVICE_ID: u16 = 0x1234;
const ECHO_SERVICE_VERSION: (u8, u32) = (1, 0);

// ============================================================================
// UDP Double-Bind Pre-Study
// ============================================================================

/// Pre-study: What does the real Linux kernel do when two sockets bind the same
/// UDP port **without** any reuse socket options?
///
/// Expected: second `bind()` fails with `EADDRINUSE`.
#[tokio::test]
async fn udp_double_bind_without_reuse_options() {
    let addr: SocketAddr = "127.0.0.1:19876".parse().unwrap();

    let s1 = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
    s1.set_nonblocking(true).unwrap();
    s1.bind(&addr.into()).unwrap();
    let _s1 = tokio::net::UdpSocket::from_std(s1.into()).unwrap();

    let s2 = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
    s2.set_nonblocking(true).unwrap();
    let err = s2
        .bind(&addr.into())
        .expect_err("Expected EADDRINUSE for double bind without SO_REUSEPORT");
    assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
    tracing::info!("Second bind (no reuse options) failed as expected: {err}");
}

/// Pre-study: With `SO_REUSEPORT`, two sockets can share a port.  How are
/// incoming unicast datagrams distributed between them?
///
/// Strategy: 20 independent sender sockets (each with a distinct ephemeral
/// source port) each send one datagram.  Because the Linux kernel hashes the
/// full 4-tuple (src-IP, src-port, dst-IP, dst-port) for `SO_REUSEPORT`
/// load-balancing, distinct source ports produce varied hash inputs and are
/// expected to spread datagrams across both receivers.
///
/// Possible outcomes logged to tracing output:
///
/// - **Distribution**: kernel splits packets across both sockets (typical on Linux).
/// - **First-wins**: all packets go to socket1.
/// - **Last-wins**: all packets go to socket2.
///
/// The hard assertion is only that no packets are lost or duplicated.
#[tokio::test]
async fn udp_double_bind_with_reuseport_distribution() {
    const SENDERS: usize = 20;
    const PORT: u16 = 19877;

    let addr: SocketAddr = format!("127.0.0.1:{PORT}").parse().unwrap();

    let make_recv = |addr: SocketAddr| -> tokio::net::UdpSocket {
        let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
        s.set_reuse_port(true).unwrap();
        s.set_reuse_address(true).unwrap();
        s.set_nonblocking(true).unwrap();
        s.bind(&addr.into()).unwrap();
        tokio::net::UdpSocket::from_std(s.into()).unwrap()
    };

    let recv1 = make_recv(addr);
    let recv2 = make_recv(addr);

    // Each sender binds to an ephemeral port, giving the kernel's hash varied
    // src-port inputs and thus a chance to steer to different sockets.
    for i in 0..SENDERS {
        let sender = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        sender
            .send_to(format!("msg {i}").as_bytes(), addr)
            .await
            .unwrap();
    }

    // Brief yield so the kernel can deliver all queued datagrams.
    tokio::time::sleep(Duration::from_millis(10)).await;

    // Drain each socket's independent kernel receive queue.
    let drain = |socket: &tokio::net::UdpSocket| -> usize {
        let mut buf = [0u8; 64];
        let mut count = 0usize;
        loop {
            match socket.try_recv_from(&mut buf) {
                Ok((n, from)) => {
                    tracing::info!("received {n}B from {from}");
                    count += 1;
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("recv error: {e}"),
            }
        }
        count
    };

    let count1 = drain(&recv1);
    let count2 = drain(&recv2);
    let total = count1 + count2;

    tracing::info!("=== SO_REUSEPORT unicast distribution ===");
    tracing::info!("Socket1: {count1}  Socket2: {count2}  Total: {total}");

    if count1 > 0 && count2 > 0 {
        tracing::info!("OUTCOME: packets distributed across both sockets");
    } else if count1 == SENDERS {
        tracing::info!("OUTCOME: all packets went to socket1 (first-wins)");
    } else if count2 == SENDERS {
        tracing::info!("OUTCOME: all packets went to socket2 (last-wins)");
    }

    assert_eq!(total, SENDERS, "no packets should be lost or duplicated");
}

// ============================================================================
// UDP Tests
// ============================================================================

/// Test basic UDP request/response on real network
#[tokio::test]
async fn udp_request_response_real_network() {
    // Create server runtime and offer service
    let server_runtime = recentip::configure()
        .sd_multicast_group("239.255.255.250".parse().unwrap())
        .sd_unicast("127.0.0.1".parse().unwrap())
        .start()
        .await
        .expect("Server runtime");

    let mut offering = server_runtime
        .offer(ECHO_SERVICE_ID, InstanceId::Id(0x0001))
        .version(ECHO_SERVICE_VERSION.0, ECHO_SERVICE_VERSION.1)
        .udp()
        .start()
        .await
        .expect("Offer service");

    // Create client runtime
    let client_runtime = recentip::configure()
        .sd_multicast_group("239.255.255.250".parse().unwrap())
        .sd_unicast("127.0.0.1".parse().unwrap())
        .start()
        .await
        .expect("Client runtime");

    // Spawn server handler task
    let server_task = tokio::spawn(async move {
        if let Some(ServiceEvent::Call {
            responder, payload, ..
        }) = offering.next().await
        {
            let mut response = b"ECHO:".to_vec();
            response.extend_from_slice(&payload);
            responder.reply(&response).expect("Reply");
        }
    });

    // Small delay for SD messages to propagate
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Client discovers and calls service
    let proxy = crate::helpers::discover(
        client_runtime
            .find(ECHO_SERVICE_ID)
            .instance(InstanceId::Id(0x0001)),
    )
    .await;

    let method_id = MethodId::new(0x0001).unwrap();
    let response = tokio::time::timeout(Duration::from_secs(5), proxy.call(method_id, b"hello"))
        .await
        .expect("Call timeout")
        .expect("Call success");

    assert_eq!(response.payload.as_ref(), b"ECHO:hello");

    server_task.await.expect("Server task");

    // Shutdown runtimes and wait for cleanup
    client_runtime.shutdown().await;
    server_runtime.shutdown().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
}

/// Test UDP service discovery on real network
#[tokio::test]
async fn udp_service_discovery_real_network() {
    let (ready_tx, mut ready_rx) = mpsc::channel::<()>(1);
    let (done_tx, mut done_rx) = mpsc::channel::<()>(1);

    let server_handle = tokio::spawn(async move {
        let runtime = recentip::configure()
            .sd_multicast_group("239.255.255.250".parse().unwrap())
            .sd_unicast("127.0.0.1".parse().unwrap())
            .start()
            .await
            .expect("Server runtime");

        let _offering = runtime
            .offer(ECHO_SERVICE_ID, InstanceId::Id(0x0002))
            .version(ECHO_SERVICE_VERSION.0, ECHO_SERVICE_VERSION.1)
            .udp()
            .start()
            .await
            .expect("Offer service");

        ready_tx.send(()).await.ok();
        done_rx.recv().await;
    });

    ready_rx.recv().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let runtime = recentip::configure()
        .sd_multicast_group("239.255.255.250".parse().unwrap())
        .sd_unicast("127.0.0.1".parse().unwrap())
        .start()
        .await
        .expect("Client runtime");

    let proxy = runtime
        .find(ECHO_SERVICE_ID)
        .instance(InstanceId::Id(0x0002));

    let result = tokio::time::timeout(Duration::from_secs(5), proxy).await;
    assert!(result.is_ok(), "Should discover service");
    assert!(result.unwrap().is_ok(), "Service should be available");

    done_tx.send(()).await.ok();
    server_handle.await.expect("Server task");
}

// ============================================================================
// UDP RPC Port Exclusivity
// ============================================================================

/// Two runtimes on one host share `sd_unicast` and `sd_port`, and each offers
/// one auto-port UDP service. Both start the auto-port scan at `sd_port + 1`,
/// so the second runtime must get `AddrInUse` there and move on to the next
/// port. A client that discovers service A must then reach service A.
///
/// The SD sockets of all three runtimes share `127.0.0.1:SD_PORT`; only the
/// RPC sockets must be exclusive. If the RPC bind also shared the port, the
/// second runtime would take over `sd_port + 1` and answer requests for
/// service A with `E_UNKNOWN_SERVICE`.
#[tokio::test]
async fn udp_auto_port_skips_port_held_by_other_runtime_real_network() {
    // Below the Linux default ephemeral range (32768–60999); SD_PORT + 1 and
    // SD_PORT + 2 are the auto-assigned RPC ports.
    const SD_PORT: u16 = 19910;
    const SVC_A: u16 = 0x1240;
    const SVC_B: u16 = 0x1241;
    const SVC_VERSION: (u8, u32) = (1, 0);

    let start_runtime = || async {
        recentip::configure()
            .sd_multicast_group("239.255.255.250".parse().unwrap())
            .sd_unicast("127.0.0.1".parse().unwrap())
            .sd_port(SD_PORT)
            .start()
            .await
    };

    let runtime_a = start_runtime().await.expect("Runtime A");
    let mut offering_a = runtime_a
        .offer(SVC_A, InstanceId::Id(0x0001))
        .version(SVC_VERSION.0, SVC_VERSION.1)
        .udp()
        .start()
        .await
        .expect("Offer service A");

    let runtime_b = start_runtime().await.expect("Runtime B");
    let _offering_b = runtime_b
        .offer(SVC_B, InstanceId::Id(0x0001))
        .version(SVC_VERSION.0, SVC_VERSION.1)
        .udp()
        .start()
        .await
        .expect("Offer service B");

    let server_task = tokio::spawn(async move {
        if let Some(ServiceEvent::Call {
            responder, payload, ..
        }) = offering_a.next().await
        {
            let mut response = b"A:".to_vec();
            response.extend_from_slice(&payload);
            responder.reply(&response).expect("Reply");
        }
    });

    let client_runtime = start_runtime().await.expect("Client runtime");
    let proxy = tokio::time::timeout(
        Duration::from_secs(5),
        client_runtime.find(SVC_A).instance(InstanceId::Id(0x0001)),
    )
    .await
    .expect("Discovery timeout")
    .expect("Service A available");

    let method_id = MethodId::new(0x0001).unwrap();
    let response = tokio::time::timeout(Duration::from_secs(5), proxy.call(method_id, b"ping"))
        .await
        .expect("Call timeout")
        .expect("Call to service A must be answered by service A");

    assert_eq!(
        response.return_code,
        recentip::ReturnCode::Ok,
        "service A's port must not be taken over by runtime B"
    );
    assert_eq!(response.payload.as_ref(), b"A:ping");
    server_task.await.expect("Server task");

    client_runtime.shutdown().await;
    runtime_b.shutdown().await;
    runtime_a.shutdown().await;
}

/// Real-socket counterpart of the turmoil test
/// `server_fixed_port_same_service_id_different_instance_fails`.
///
/// The SOME/IP RPC header has no `instance_id`, so two instances of one
/// service_id cannot share a UDP port. The second `offer()` on the same fixed
/// port must fail with `AddrInUse` instead of binding the port a second time.
#[tokio::test]
async fn udp_fixed_port_same_service_id_different_instance_fails_real_network() {
    // Below the Linux default ephemeral range (32768–60999).
    const SD_PORT: u16 = 19913;
    const SERVER_UDP_PORT: u16 = 19915;
    const SVC_ID: u16 = 0x1242;
    const SVC_VERSION: (u8, u32) = (1, 0);

    let runtime = recentip::configure()
        .sd_multicast_group("239.255.255.250".parse().unwrap())
        .sd_unicast("127.0.0.1".parse().unwrap())
        .sd_port(SD_PORT)
        .start()
        .await
        .expect("Server runtime");

    let _offering1 = runtime
        .offer(SVC_ID, InstanceId::Id(0x0001))
        .version(SVC_VERSION.0, SVC_VERSION.1)
        .udp_port(SERVER_UDP_PORT)
        .start()
        .await
        .expect("First offer must succeed");

    let result = runtime
        .offer(SVC_ID, InstanceId::Id(0x0002))
        .version(SVC_VERSION.0, SVC_VERSION.1)
        .udp_port(SERVER_UDP_PORT)
        .start()
        .await;

    assert!(
        matches!(&result, Err(recentip::Error::Io(e)) if e.kind() == std::io::ErrorKind::AddrInUse),
        "second offer of the same service_id on the same port must fail with AddrInUse; got: {:?}",
        result.as_ref().err()
    );

    runtime.shutdown().await;
}

/// Receive one SOME/IP RESPONSE on `socket` and return its session ID,
/// return code and payload.
async fn recv_udp_response(socket: &tokio::net::UdpSocket) -> (u16, u8, Vec<u8>) {
    let mut buf = [0u8; 1500];
    let (len, _) = tokio::time::timeout(Duration::from_secs(5), socket.recv_from(&mut buf))
        .await
        .expect("Response timeout")
        .expect("recv_from");
    let data = buf.get(..len).expect("received length within buffer");
    let header = data.get(..16).expect("SOME/IP header");
    assert_eq!(
        header.get(14),
        Some(&0x80),
        "expected a RESPONSE: {data:02x?}"
    );
    let session_id = u16::from_be_bytes([header[10], header[11]]);
    (
        session_id,
        header[15],
        data.get(16..).unwrap_or_default().to_vec(),
    )
}

/// Service on another fixed UDP port, offered between the drop and the
/// re-offer in [`reoffer_fixed_port_while_response_pending`].
struct OtherService {
    service_id: u16,
    udp_port: u16,
}

/// Offer `service_id` on the fixed `udp_port`, receive a request, drop the
/// offering while the request is unanswered, optionally offer `other`, then
/// re-offer on `udp_port`.
///
/// The pending response keeps the old RPC socket open (its context holds the
/// socket's sender), so binding the port again would fail with `AddrInUse`
/// for as long as the response is outstanding. The new offering must take
/// over the still-open socket: the pending response is still delivered, and
/// new requests reach the new offering.
async fn reoffer_fixed_port_while_response_pending(
    sd_port: u16,
    udp_port: u16,
    service_id: u16,
    other: Option<OtherService>,
) {
    const METHOD_ID: u16 = 0x0001;
    let server_addr: SocketAddr = format!("127.0.0.1:{udp_port}").parse().unwrap();

    let runtime = recentip::configure()
        .sd_multicast_group("239.255.255.250".parse().unwrap())
        .sd_unicast("127.0.0.1".parse().unwrap())
        .sd_port(sd_port)
        .start()
        .await
        .expect("Server runtime");
    let offer = || {
        runtime
            .offer(service_id, InstanceId::Id(0x0001))
            .version(1, 0)
            .udp_port(udp_port)
            .start()
    };
    let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();

    let mut offering = offer().await.expect("First offer");
    let request = crate::helpers::SomeIpPacketBuilder::request(service_id, METHOD_ID).session_id(1);
    client.send_to(&request.build(), server_addr).await.unwrap();
    let Some(ServiceEvent::Call {
        responder: pending, ..
    }) = tokio::time::timeout(Duration::from_secs(5), offering.next())
        .await
        .expect("Call timeout")
    else {
        panic!("expected a Call on the first offering");
    };

    drop(offering);
    // Not a race: the old socket stays bound until `pending` is answered.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let _other_offering = match other {
        Some(other) => Some(
            runtime
                .offer(other.service_id, InstanceId::Id(0x0001))
                .version(1, 0)
                .udp_port(other.udp_port)
                .start()
                .await
                .expect("Offer of the other service"),
        ),
        None => None,
    };
    let mut offering = offer()
        .await
        .expect("re-offer on the same fixed port must succeed while a response is pending");

    pending.reply(b"old").expect("Reply");
    assert_eq!(recv_udp_response(&client).await, (1, 0x00, b"old".to_vec()));

    let request = crate::helpers::SomeIpPacketBuilder::request(service_id, METHOD_ID).session_id(2);
    client.send_to(&request.build(), server_addr).await.unwrap();
    let Some(ServiceEvent::Call { responder, .. }) =
        tokio::time::timeout(Duration::from_secs(5), offering.next())
            .await
            .expect("Call timeout")
    else {
        panic!("expected a Call on the re-offered service");
    };
    responder.reply(b"new").expect("Reply");
    assert_eq!(recv_udp_response(&client).await, (2, 0x00, b"new".to_vec()));

    runtime.shutdown().await;
}

/// Re-offering a service on its fixed `udp_port` while the stopped offering
/// still owes a response.
#[tokio::test]
async fn udp_reoffer_fixed_port_while_response_pending_real_network() {
    // Below the Linux default ephemeral range (32768–60999).
    reoffer_fixed_port_while_response_pending(19916, 19918, 0x1243, None).await;
}

/// As above, but a different service is offered on another fixed port between
/// the drop and the re-offer.
///
/// Offering that service binds a new RPC socket. The runtime must still track
/// the stopped offering's socket, and the service on the other port must not
/// count as a user of the re-offered port. Otherwise the re-offer binds the
/// port again and fails with `AddrInUse`.
#[tokio::test]
async fn udp_reoffer_fixed_port_while_response_pending_other_service_offered_real_network() {
    // Below the Linux default ephemeral range (32768–60999).
    let other = OtherService {
        service_id: 0x1247,
        udp_port: 19928,
    };
    reoffer_fixed_port_while_response_pending(19925, 19927, 0x1246, Some(other)).await;
}

/// Dropping an offering and re-offering it at once on the same fixed
/// `udp_port` must succeed every time: the runtime waits for the old socket
/// task to release the port instead of racing it.
#[tokio::test]
async fn udp_reoffer_fixed_port_right_after_drop_real_network() {
    // Below the Linux default ephemeral range (32768–60999).
    const SD_PORT: u16 = 19919;
    const SERVER_UDP_PORT: u16 = 19921;
    const SVC_ID: u16 = 0x1244;

    let runtime = recentip::configure()
        .sd_multicast_group("239.255.255.250".parse().unwrap())
        .sd_unicast("127.0.0.1".parse().unwrap())
        .sd_port(SD_PORT)
        .start()
        .await
        .expect("Server runtime");

    for cycle in 0..50 {
        let offering = runtime
            .offer(SVC_ID, InstanceId::Id(0x0001))
            .version(1, 0)
            .udp_port(SERVER_UDP_PORT)
            .start()
            .await
            .unwrap_or_else(|e| panic!("offer in cycle {cycle} must succeed: {e:?}"));
        drop(offering);
    }

    runtime.shutdown().await;
}

/// Once `shutdown().await` has returned, the fixed UDP RPC port is free: any
/// socket can bind it at once, without `SO_REUSEADDR`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn udp_fixed_port_free_after_runtime_shutdown_real_network() {
    // Below the Linux default ephemeral range (32768–60999).
    const SD_PORT: u16 = 19922;
    const SERVER_UDP_PORT: u16 = 19924;
    const SVC_ID: u16 = 0x1245;

    for cycle in 0..20 {
        let runtime = recentip::configure()
            .sd_multicast_group("239.255.255.250".parse().unwrap())
            .sd_unicast("127.0.0.1".parse().unwrap())
            .sd_port(SD_PORT)
            .start()
            .await
            .expect("Server runtime");
        let _offering = runtime
            .offer(SVC_ID, InstanceId::Id(0x0001))
            .version(1, 0)
            .udp_port(SERVER_UDP_PORT)
            .start()
            .await
            .expect("Offer service");
        runtime.shutdown().await;

        // Synchronous bind right after shutdown() returned. The 2 workers can still run a
        // socket task in parallel, so this end-to-end check only catches a shutdown that
        // does not wait for its socket tasks when the bind wins that race; the unit test
        // `close_udp_rpc_sockets_releases_offered_port_before_returning` checks it reliably.
        let port_free = std::net::UdpSocket::bind(("127.0.0.1", SERVER_UDP_PORT));
        assert!(
            port_free.is_ok(),
            "port {SERVER_UDP_PORT} must be free after shutdown (cycle {cycle}): {port_free:?}"
        );
    }
}

// ============================================================================
// TCP Tests
// ============================================================================

/// Test basic TCP request/response on real network
#[tokio::test]
async fn tcp_request_response_real_network() {
    let (ready_tx, mut ready_rx) = mpsc::channel::<()>(1);
    let (done_tx, mut done_rx) = mpsc::channel::<()>(1);

    let server_handle = tokio::spawn(async move {
        let runtime = recentip::configure()
            .sd_multicast_group("239.255.255.250".parse().unwrap())
            .preferred_transport(Transport::Tcp)
            .sd_unicast("127.0.0.1".parse().unwrap())
            .start()
            .await
            .expect("Server runtime");

        let mut offering = runtime
            .offer(ECHO_SERVICE_ID, InstanceId::Id(0x0001))
            .version(ECHO_SERVICE_VERSION.0, ECHO_SERVICE_VERSION.1)
            .tcp()
            .start()
            .await
            .expect("Offer service");

        ready_tx.send(()).await.ok();

        if let Some(ServiceEvent::Call {
            responder, payload, ..
        }) = offering.next().await
        {
            let mut response = b"TCP:".to_vec();
            response.extend_from_slice(&payload);
            responder.reply(&response).expect("Reply");
        }

        done_rx.recv().await;
    });

    ready_rx.recv().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let runtime = recentip::configure()
        .sd_multicast_group("239.255.255.250".parse().unwrap())
        .sd_unicast("127.0.0.1".parse().unwrap())
        .preferred_transport(Transport::Tcp)
        .start()
        .await
        .expect("Client runtime");

    let proxy = crate::helpers::discover(
        runtime
            .find(ECHO_SERVICE_ID)
            .instance(InstanceId::Id(0x0001)),
    )
    .await;

    let method_id = MethodId::new(0x0001).unwrap();
    let response = tokio::time::timeout(Duration::from_secs(5), proxy.call(method_id, b"world"))
        .await
        .expect("Call timeout")
        .expect("Call success");

    assert_eq!(response.payload.as_ref(), b"TCP:world");

    done_tx.send(()).await.ok();
    server_handle.await.expect("Server task");

    // Shutdown runtime and wait for cleanup
    runtime.shutdown().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
}

/// Test TCP with Magic Cookies on real network
#[tokio::test]
async fn tcp_magic_cookies_real_network() {
    let (ready_tx, mut ready_rx) = mpsc::channel::<()>(1);
    let (done_tx, mut done_rx) = mpsc::channel::<()>(1);

    let server_handle = tokio::spawn(async move {
        let runtime = recentip::configure()
            .sd_multicast_group("239.255.255.250".parse().unwrap())
            .preferred_transport(Transport::Tcp)
            .magic_cookies(true)
            .sd_unicast("127.0.0.1".parse().unwrap())
            .start()
            .await
            .expect("Server runtime");

        let mut offering = runtime
            .offer(ECHO_SERVICE_ID, InstanceId::Id(0x0001))
            .version(ECHO_SERVICE_VERSION.0, ECHO_SERVICE_VERSION.1)
            .tcp()
            .start()
            .await
            .expect("Offer service");

        ready_tx.send(()).await.ok();

        if let Some(ServiceEvent::Call {
            responder, payload, ..
        }) = offering.next().await
        {
            let mut response = b"MAGIC:".to_vec();
            response.extend_from_slice(&payload);
            responder.reply(&response).expect("Reply");
        }

        done_rx.recv().await;
    });

    ready_rx.recv().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let runtime = recentip::configure()
        .sd_multicast_group("239.255.255.250".parse().unwrap())
        .sd_unicast("127.0.0.1".parse().unwrap())
        .preferred_transport(Transport::Tcp)
        .magic_cookies(true)
        .start()
        .await
        .expect("Client runtime");

    let proxy = crate::helpers::discover(
        runtime
            .find(ECHO_SERVICE_ID)
            .instance(InstanceId::Id(0x0001)),
    )
    .await;

    let method_id = MethodId::new(0x0001).unwrap();
    let response = tokio::time::timeout(Duration::from_secs(5), proxy.call(method_id, b"cookie"))
        .await
        .expect("Call timeout")
        .expect("Call success");

    assert_eq!(response.payload.as_ref(), b"MAGIC:cookie");

    done_tx.send(()).await.ok();
    server_handle.await.expect("Server task");
}

/// Test multiple TCP requests on same connection
#[tokio::test]
async fn tcp_multiple_requests_real_network() {
    let (ready_tx, mut ready_rx) = mpsc::channel::<()>(1);
    let (done_tx, mut done_rx) = mpsc::channel::<()>(1);

    let server_handle = tokio::spawn(async move {
        let runtime = recentip::configure()
            .sd_multicast_group("239.255.255.250".parse().unwrap())
            .preferred_transport(Transport::Tcp)
            .sd_unicast("127.0.0.1".parse().unwrap())
            .start()
            .await
            .expect("Server runtime");

        let mut offering = runtime
            .offer(ECHO_SERVICE_ID, InstanceId::Id(0x0001))
            .version(ECHO_SERVICE_VERSION.0, ECHO_SERVICE_VERSION.1)
            .tcp()
            .start()
            .await
            .expect("Offer service");

        ready_tx.send(()).await.ok();

        for _ in 0..5 {
            if let Some(ServiceEvent::Call {
                responder, payload, ..
            }) = offering.next().await
            {
                let mut response = b"MULTI:".to_vec();
                response.extend_from_slice(&payload);
                responder.reply(&response).expect("Reply");
            }
        }

        done_rx.recv().await;
    });

    ready_rx.recv().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let runtime = recentip::configure()
        .sd_multicast_group("239.255.255.250".parse().unwrap())
        .sd_unicast("127.0.0.1".parse().unwrap())
        .preferred_transport(Transport::Tcp)
        .start()
        .await
        .expect("Client runtime");

    let proxy = crate::helpers::discover(
        runtime
            .find(ECHO_SERVICE_ID)
            .instance(InstanceId::Id(0x0001)),
    )
    .await;

    let method_id = MethodId::new(0x0001).unwrap();

    for i in 0..5 {
        let request = format!("req{}", i);
        let response = tokio::time::timeout(
            Duration::from_secs(5),
            proxy.call(method_id, request.as_bytes()),
        )
        .await
        .expect("Call timeout")
        .expect("Call success");

        let expected = format!("MULTI:req{}", i);
        assert_eq!(response.payload.as_ref(), expected.as_bytes());
    }

    done_tx.send(()).await.ok();
    server_handle.await.expect("Server task");
}

// ============================================================================
// Event/Subscription Tests
// ============================================================================

/// Test event subscription on real UDP network with dual-socket SD.
///
/// This test verifies unicast event delivery on a real network with two runtimes
/// sharing the loopback interface.  Each runtime uses a distinct loopback IP as
/// its `advertised_ip`:
///
/// - Server: `127.0.0.2` (unicast SD socket bound to `127.0.0.2:0`)
/// - Client: `127.0.0.1` (unicast SD socket bound to `127.0.0.1:0`)
///
/// Both multicast sockets bind to `0.0.0.0:30490` (SO_REUSEPORT) and receive
/// multicast SD (Offer, FindService).  Unicast SD responses such as
/// `SubscribeEventgroupAck` are sent from and received on the per-runtime
/// unicast socket at a unique ephemeral port, so SO_REUSEPORT load-balancing
/// on port 30490 can never misdirect them.
#[tokio::test]
async fn udp_events_real_network() {
    configure_tracing();
    let (ready_tx, mut ready_rx) = mpsc::channel::<()>(1);
    let (subscribed_tx, mut subscribed_rx) = mpsc::channel::<()>(1);
    let (done_tx, mut done_rx) = mpsc::channel::<()>(1);

    let server_handle = tokio::spawn(async move {
        let runtime = recentip::configure()
            .sd_multicast_group("239.255.255.250".parse().unwrap())
            .sd_unicast("127.0.0.2".parse().unwrap())
            .start()
            .await
            .expect("Server runtime");

        let mut offering = runtime
            .offer(ECHO_SERVICE_ID, InstanceId::Id(0x0001))
            .version(ECHO_SERVICE_VERSION.0, ECHO_SERVICE_VERSION.1)
            .udp()
            .start()
            .await
            .expect("Offer service");

        ready_tx.send(()).await.ok();

        loop {
            match offering.next().await {
                Some(ServiceEvent::Subscribe { eventgroup, .. }) => {
                    let event_id = EventId::new(0x8001).unwrap();
                    let event_handle = offering
                        .event(event_id)
                        .eventgroup(eventgroup)
                        .create()
                        .await
                        .unwrap();
                    for i in 0..3 {
                        let event_data = format!("event{}", i);
                        event_handle
                            .notify(event_data.as_bytes())
                            .await
                            .expect("Notify");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    subscribed_tx.send(()).await.ok();
                    break;
                }
                Some(_) => continue,
                None => break,
            }
        }

        // Wait for client to finish collecting events BEFORE shutting down.
        // If we shut down first, the StopOffer multicast arrives at the client
        // and removes the subscription state before events are delivered.
        done_rx.recv().await;
        runtime.shutdown().await;
    });

    ready_rx.recv().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let runtime = recentip::configure()
        .sd_multicast_group("239.255.255.250".parse().unwrap())
        .sd_unicast("127.0.0.1".parse().unwrap())
        .start()
        .await
        .expect("Client runtime");

    let proxy = crate::helpers::discover(
        runtime
            .find(ECHO_SERVICE_ID)
            .instance(InstanceId::Id(0x0001)),
    )
    .await;

    let eventgroup_id = EventgroupId::new(0x0001).unwrap();
    let mut subscription =
        tokio::time::timeout(Duration::from_secs(1), proxy.subscribe(eventgroup_id))
            .await
            .expect("Sub in time")
            .expect("Subscribe success");

    subscribed_rx.recv().await;

    let mut received = Vec::new();
    for _ in 0..3 {
        if let Ok(Some(event)) =
            tokio::time::timeout(Duration::from_secs(2), subscription.next()).await
        {
            received.push(event.payload.to_vec());
        }
    }
    runtime.shutdown().await;

    assert_eq!(received.len(), 3);
    assert_eq!(received[0], b"event0");
    assert_eq!(received[1], b"event1");
    assert_eq!(received[2], b"event2");

    done_tx.send(()).await.ok();
    server_handle.await.expect("Server task");
}

// ============================================================================
// SO_REUSEPORT Tests
// ============================================================================

/// Test two runtimes binding to the same SD port (SO_REUSEPORT)
#[tokio::test]
async fn udp_two_runtimes_same_sd_port() {
    let _sd_port = 30490;

    // Both runtimes bind to INADDR_ANY on the SD multicast port
    // This tests SO_REUSEPORT functionality
    let server_runtime = recentip::configure()
        .sd_multicast_group("239.255.255.250".parse().unwrap())
        .sd_unicast("127.0.0.1".parse().unwrap())
        .start()
        .await
        .expect("Server runtime");

    let mut offering = server_runtime
        .offer(ECHO_SERVICE_ID, InstanceId::Id(0x0003))
        .version(ECHO_SERVICE_VERSION.0, ECHO_SERVICE_VERSION.1)
        .udp()
        .start()
        .await
        .expect("Offer service");

    let client_runtime = recentip::configure()
        .sd_multicast_group("239.255.255.250".parse().unwrap())
        .sd_unicast("127.0.0.1".parse().unwrap())
        .start()
        .await
        .expect("Client runtime");

    let server_task = tokio::spawn(async move {
        if let Some(ServiceEvent::Call {
            responder, payload, ..
        }) = offering.next().await
        {
            let mut response = b"REUSEPORT:".to_vec();
            response.extend_from_slice(&payload);
            responder.reply(&response).expect("Reply");
        }
    });

    tokio::time::sleep(Duration::from_millis(100)).await;

    let proxy = crate::helpers::discover(
        client_runtime
            .find(ECHO_SERVICE_ID)
            .instance(InstanceId::Id(0x0003)),
    )
    .await;

    let method_id = MethodId::new(0x0001).unwrap();
    let response =
        tokio::time::timeout(Duration::from_secs(5), proxy.call(method_id, b"reuseport"))
            .await
            .expect("Call timeout")
            .expect("Call success");

    assert_eq!(response.payload.as_ref(), b"REUSEPORT:reuseport");
    server_task.await.expect("Server task");
}

// ============================================================================
// Non-Interference Tests
// ============================================================================

/// Non-interference test: an observer socket bound to `0.0.0.0:SD_PORT` receives
/// **all** unicast traffic destined for `127.0.0.3:SD_PORT` even when two SOME/IP
/// runtimes are running on the same host.
///
/// ## Setup
///
/// - **Runtime A** (server): `advertised_ip = 127.0.0.2`, offers an eventgroup.
/// - **Runtime B** (client): `advertised_ip = 127.0.0.1`, subscribes to events.
/// - **Observer socket**: bound to `0.0.0.0:30490` with `SO_REUSEPORT`.
///
/// ## Why this test passes
///
/// Each runtime's mc_socket is bound to the SD **multicast group address**
/// (`239.255.255.250:30490`) rather than `0.0.0.0:30490`.  A socket bound to a
/// multicast group address only receives datagrams whose destination IP matches
/// that group — unicast packets to `127.0.0.3:30490` never reach it.  Crucially,
/// multicast-address sockets are also **not** part of the `SO_REUSEPORT`
/// load-balancing pool for wildcard sockets, so the runtime mc_sockets do not
/// compete with the observer for packets.
///
/// The runtime uc_sockets (`127.0.0.1:30490` / `127.0.0.2:30490`) are
/// specific-IP binds and only match packets destined for their exact IP, so they
/// also do not intercept traffic for `127.0.0.3`.
///
/// Result: the observer is the sole recipient of all unicast to `127.0.0.3:30490`.
#[tokio::test]
async fn sd_port_non_interference_wildcard_observer() {
    const SD_PORT: u16 = 30490;
    const OBSERVER_IP: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 3);
    const SENDERS: usize = 30;

    // ── Start two runtimes on loopback IPs so their sockets are open ──────
    let server_runtime = recentip::configure()
        .sd_multicast_group("239.255.255.250".parse().unwrap())
        .sd_unicast("127.0.0.2".parse().unwrap())
        .start()
        .await
        .expect("Server runtime");

    let client_runtime = recentip::configure()
        .sd_multicast_group("239.255.255.250".parse().unwrap())
        .sd_unicast("127.0.0.1".parse().unwrap())
        .start()
        .await
        .expect("Client runtime");

    // ── Observer: bind 0.0.0.0:SD_PORT with SO_REUSEPORT (same as runtimes) ─
    let observer = {
        let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
        s.set_reuse_port(true).unwrap();
        s.set_reuse_address(true).unwrap();
        s.set_nonblocking(true).unwrap();
        let bind_addr: SocketAddr = SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), SD_PORT);
        s.bind(&bind_addr.into()).unwrap();
        tokio::net::UdpSocket::from_std(s.into()).unwrap()
    };

    // ── Send SENDERS datagrams from distinct ephemeral ports to OBSERVER_IP ─
    // Using distinct source ports forces varied 4-tuple hashes, which distributes
    // packets across all SO_REUSEPORT sockets (instead of all going to one).
    let dst: SocketAddr = SocketAddr::new(OBSERVER_IP.into(), SD_PORT);
    for i in 0..SENDERS {
        let sender = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        sender
            .send_to(format!("pkt{i}").as_bytes(), dst)
            .await
            .unwrap();
    }

    // Brief pause for the kernel to deliver all queued datagrams.
    tokio::time::sleep(Duration::from_millis(30)).await;

    // ── Drain the observer socket ──────────────────────────────────────────
    let mut buf = [0u8; 64];
    let mut observer_count = 0usize;
    loop {
        match observer.try_recv_from(&mut buf) {
            Ok((_, from)) => {
                tracing::info!("observer received packet from {from}");
                observer_count += 1;
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(e) => panic!("observer recv error: {e}"),
        }
    }

    tracing::info!(
        "Observer received {observer_count}/{SENDERS} packets \
         (expected ~{} with 3-way SO_REUSEPORT split)",
        SENDERS / 3
    );

    server_runtime.shutdown().await;
    client_runtime.shutdown().await;

    assert_eq!(
        observer_count,
        SENDERS,
        "Non-interference broken: observer only received {observer_count}/{SENDERS} packets. \
         The SOME/IP runtimes consumed {consumed} packets that were destined for \
         127.0.0.3:{SD_PORT}. This means the runtime mc_socket is back in the \
         wildcard SO_REUSEPORT pool — check that it binds to the multicast group \
         address when advertised_ip is set.",
        consumed = SENDERS - observer_count,
    );
}

// ============================================================================
// TCP fixed client-port via TransportPolicy — real_network
// ============================================================================

/// A client subscribes to a TCP service with an explicit local TCP port set via
/// [`TransportPolicy`].  The tokio implementation uses `TcpSocket::bind` before
/// connecting, so the server-observed Subscribe endpoint should carry exactly
/// the requested port.
///
/// This test requires real sockets because turmoil's simulated
/// [`TcpStream::connect_from`](recentip::net::TcpStream::connect_from) ignores
/// the bind address and lets turmoil assign the source port.
#[tokio::test]
async fn tcp_fixed_client_port_real_network() {
    use recentip::config::{TransportPolicy, TransportPreference};

    const SVC_ID: u16 = 0x1236;
    const SVC_VERSION: (u8, u32) = (1, 0);
    // Port 19879 is below the Linux default ephemeral range (32768–60999) so
    // the OS will never assign it to another socket as an ephemeral port.
    const CLIENT_TCP_PORT: u16 = 19879;

    let (ready_tx, mut ready_rx) = mpsc::channel::<()>(1);
    let (port_tx, mut port_rx) = mpsc::channel::<u16>(1);
    let (done_tx, mut done_rx) = mpsc::channel::<()>(1);

    let server_handle = tokio::spawn(async move {
        let runtime = recentip::configure()
            .sd_multicast_group("239.255.255.250".parse().unwrap())
            .sd_unicast("127.0.0.2".parse().unwrap())
            .start()
            .await
            .expect("Server runtime");

        let mut offering = runtime
            .offer(SVC_ID, InstanceId::Id(0x0001))
            .version(SVC_VERSION.0, SVC_VERSION.1)
            .tcp()
            .start()
            .await
            .expect("Offer service");

        ready_tx.send(()).await.ok();

        if let Some(ServiceEvent::Subscribe { client, .. }) = offering.next().await {
            port_tx.send(client.address.port()).await.ok();
        }

        done_rx.recv().await;
    });

    ready_rx.recv().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let runtime = recentip::configure()
        .sd_multicast_group("239.255.255.250".parse().unwrap())
        .sd_unicast("127.0.0.1".parse().unwrap())
        .start()
        .await
        .expect("Client runtime");

    let policy = TransportPolicy::new(vec![TransportPreference::tcp().with_port(CLIENT_TCP_PORT)]);

    let proxy = crate::helpers::discover(runtime.find(SVC_ID).instance(InstanceId::Id(0x0001)))
        .await
        .with_transport_policy(policy);

    let _sub = tokio::time::timeout(
        Duration::from_secs(5),
        proxy.subscribe(EventgroupId::new(1).unwrap()),
    )
    .await
    .expect("Subscribe timeout")
    .expect("Subscribe success");

    let observed_port = tokio::time::timeout(Duration::from_secs(5), port_rx.recv())
        .await
        .expect("port observation timeout")
        .expect("server must observe Subscribe");

    assert_eq!(
        observed_port, CLIENT_TCP_PORT,
        "server must see fixed TCP client port {CLIENT_TCP_PORT}, got {observed_port}"
    );

    done_tx.send(()).await.ok();
    server_handle.await.expect("Server task");

    runtime.shutdown().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
}

// ============================================================================
// TCP two-service same-server-port + fixed client port — real_network
// ============================================================================

/// Server (127.0.0.2) offers **two different service IDs** on the same TCP port.
/// Client (127.0.0.1) subscribes to both using a `TransportPolicy` that pins
/// the local TCP source port to an explicit value.
///
/// Because both services share the same server TCP endpoint the runtime's
/// connection pool returns the same pooled connection for both subscriptions.
/// As a result both Subscribe SD messages carry the **same** client TCP port —
/// the one specified in the `TransportPolicy`.
///
/// Assertions:
/// - both subscriptions succeed,
/// - server-observed Subscribe A port == `CLIENT_TCP_PORT`,
/// - server-observed Subscribe B port == `CLIENT_TCP_PORT` (shared connection).
#[tokio::test]
async fn tcp_two_services_same_server_port_fixed_client_port_real_network() {
    use recentip::config::{TransportPolicy, TransportPreference};

    const SVC_A: u16 = 0x1237;
    const SVC_B: u16 = 0x1238;
    const SVC_VERSION: (u8, u32) = (1, 0);
    const SERVER_TCP_PORT: u16 = 19881;
    // Below the Linux default ephemeral range (32768–60999).
    const CLIENT_TCP_PORT: u16 = 19882;

    let (ready_tx, mut ready_rx) = mpsc::channel::<()>(1);
    let (port_a_tx, mut port_a_rx) = mpsc::channel::<u16>(1);
    let (port_b_tx, mut port_b_rx) = mpsc::channel::<u16>(1);
    let (done_tx, mut done_rx) = mpsc::channel::<()>(1);

    let server_handle = tokio::spawn(async move {
        let runtime = recentip::configure()
            .sd_multicast_group("239.255.255.250".parse().unwrap())
            .sd_unicast("127.0.0.2".parse().unwrap())
            .start()
            .await
            .expect("Server runtime");

        let mut offering_a = runtime
            .offer(SVC_A, InstanceId::Id(0x0001))
            .version(SVC_VERSION.0, SVC_VERSION.1)
            .tcp_port(SERVER_TCP_PORT)
            .start()
            .await
            .expect("Offer service A");

        let mut offering_b = runtime
            .offer(SVC_B, InstanceId::Id(0x0001))
            .version(SVC_VERSION.0, SVC_VERSION.1)
            .tcp_port(SERVER_TCP_PORT)
            .start()
            .await
            .expect("Offer service B on shared TCP port");

        ready_tx.send(()).await.ok();

        if let Some(ServiceEvent::Subscribe { client, .. }) = offering_a.next().await {
            port_a_tx.send(client.address.port()).await.ok();
        }
        if let Some(ServiceEvent::Subscribe { client, .. }) = offering_b.next().await {
            port_b_tx.send(client.address.port()).await.ok();
        }

        done_rx.recv().await;
    });

    ready_rx.recv().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let runtime = recentip::configure()
        .sd_multicast_group("239.255.255.250".parse().unwrap())
        .sd_unicast("127.0.0.1".parse().unwrap())
        .start()
        .await
        .expect("Client runtime");

    let policy = TransportPolicy::new(vec![TransportPreference::tcp().with_port(CLIENT_TCP_PORT)]);

    let proxy_a = tokio::time::timeout(
        Duration::from_secs(5),
        runtime.find(SVC_A).instance(InstanceId::Id(0x0001)),
    )
    .await
    .expect("Discovery A timeout")
    .expect("Service A available")
    .with_transport_policy(policy.clone());

    let proxy_b = tokio::time::timeout(
        Duration::from_secs(5),
        runtime.find(SVC_B).instance(InstanceId::Id(0x0001)),
    )
    .await
    .expect("Discovery B timeout")
    .expect("Service B available")
    .with_transport_policy(policy);

    let _sub_a = tokio::time::timeout(
        Duration::from_secs(5),
        proxy_a.subscribe(EventgroupId::new(1).unwrap()),
    )
    .await
    .expect("Subscribe A timeout")
    .expect("Subscribe A success");

    let _sub_b = tokio::time::timeout(
        Duration::from_secs(5),
        proxy_b.subscribe(EventgroupId::new(1).unwrap()),
    )
    .await
    .expect("Subscribe B timeout")
    .expect("Subscribe B success");

    let port_a = tokio::time::timeout(Duration::from_secs(5), port_a_rx.recv())
        .await
        .expect("port A observation timeout")
        .expect("server must observe Subscribe A");
    let port_b = tokio::time::timeout(Duration::from_secs(5), port_b_rx.recv())
        .await
        .expect("port B observation timeout")
        .expect("server must observe Subscribe B");

    assert_eq!(
        port_a, CLIENT_TCP_PORT,
        "service A Subscribe must carry fixed client port {CLIENT_TCP_PORT}, got {port_a}"
    );
    assert_eq!(
        port_b, CLIENT_TCP_PORT,
        "service B Subscribe must carry fixed client port {CLIENT_TCP_PORT}, got {port_b}"
    );

    done_tx.send(()).await.ok();
    server_handle.await.expect("Server task");

    runtime.shutdown().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
}

/// Like `tcp_two_services_same_server_port_fixed_client_port_real_network`,
/// but both services are subscribed concurrently: the second Subscribe is
/// handled while the first one's connection is still being established.
/// Both must share that connection (connecting a second time from the same
/// client port to the same server fails with `AddrNotAvailable`).
#[tokio::test]
async fn tcp_two_services_concurrent_subscribe_same_fixed_client_port_real_network() {
    use recentip::config::{TransportPolicy, TransportPreference};

    const SVC_A: u16 = 0x1242;
    const SVC_B: u16 = 0x1243;
    const SVC_VERSION: (u8, u32) = (1, 0);
    const SERVER_TCP_PORT: u16 = 19915;
    // Below the Linux default ephemeral range (32768–60999).
    const CLIENT_TCP_PORT: u16 = 19916;

    let (ready_tx, mut ready_rx) = mpsc::channel::<()>(1);
    let (port_a_tx, mut port_a_rx) = mpsc::channel::<u16>(1);
    let (port_b_tx, mut port_b_rx) = mpsc::channel::<u16>(1);
    let (done_tx, mut done_rx) = mpsc::channel::<()>(1);

    let server_handle = tokio::spawn(async move {
        let runtime = recentip::configure()
            .sd_multicast_group("239.255.255.250".parse().unwrap())
            .sd_unicast("127.0.0.2".parse().unwrap())
            .start()
            .await
            .expect("Server runtime");

        let mut offering_a = runtime
            .offer(SVC_A, InstanceId::Id(0x0001))
            .version(SVC_VERSION.0, SVC_VERSION.1)
            .tcp_port(SERVER_TCP_PORT)
            .start()
            .await
            .expect("Offer service A");
        let mut offering_b = runtime
            .offer(SVC_B, InstanceId::Id(0x0001))
            .version(SVC_VERSION.0, SVC_VERSION.1)
            .tcp_port(SERVER_TCP_PORT)
            .start()
            .await
            .expect("Offer service B on shared TCP port");

        ready_tx.send(()).await.ok();

        let observe_a = async {
            if let Some(ServiceEvent::Subscribe { client, .. }) = offering_a.next().await {
                port_a_tx.send(client.address.port()).await.ok();
            }
        };
        let observe_b = async {
            if let Some(ServiceEvent::Subscribe { client, .. }) = offering_b.next().await {
                port_b_tx.send(client.address.port()).await.ok();
            }
        };
        tokio::join!(observe_a, observe_b);

        done_rx.recv().await;
    });

    ready_rx.recv().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let runtime = recentip::configure()
        .sd_multicast_group("239.255.255.250".parse().unwrap())
        .sd_unicast("127.0.0.1".parse().unwrap())
        .start()
        .await
        .expect("Client runtime");

    let policy = TransportPolicy::new(vec![TransportPreference::tcp().with_port(CLIENT_TCP_PORT)]);
    let find = |service_id| {
        let policy = policy.clone();
        let runtime = &runtime;
        async move {
            tokio::time::timeout(
                Duration::from_secs(5),
                runtime.find(service_id).instance(InstanceId::Id(0x0001)),
            )
            .await
            .expect("Discovery timeout")
            .expect("Service available")
            .with_transport_policy(policy)
        }
    };
    let proxy_a = find(SVC_A).await;
    let proxy_b = find(SVC_B).await;

    let eventgroup = EventgroupId::new(1).unwrap();
    let (sub_a, sub_b) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(proxy_a.subscribe(eventgroup), proxy_b.subscribe(eventgroup))
    })
    .await
    .expect("Subscribe timeout");
    let _sub_a = sub_a.expect("Subscribe A success");
    let _sub_b = sub_b.expect("Subscribe B success: must share A's connection from the same port");

    let port_a = tokio::time::timeout(Duration::from_secs(5), port_a_rx.recv())
        .await
        .expect("port A observation timeout")
        .expect("server must observe Subscribe A");
    let port_b = tokio::time::timeout(Duration::from_secs(5), port_b_rx.recv())
        .await
        .expect("port B observation timeout")
        .expect("server must observe Subscribe B");
    assert_eq!(port_a, CLIENT_TCP_PORT);
    assert_eq!(port_b, CLIENT_TCP_PORT);

    done_tx.send(()).await.ok();
    server_handle.await.expect("Server task");

    runtime.shutdown().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
}

// ============================================================================
// TCP same-service-id different major version: shared-port fails, diff ports +
// fixed client port succeeds — real_network
// ============================================================================

/// Same service_id, same instance, but **different major versions** on the server.
///
/// Phase 1 – verify the offer conflict:
/// Offering both major versions of the service on the **same** TCP port must
/// fail with `AddrInUse` (the runtime cannot route by version since the RPC
/// header carries no major version field).
///
/// Phase 2 – subscribe with a fixed client port to both:
/// After re-offering major v2 on a *different* port, the client subscribes to
/// **both versions** using a `TransportPolicy` that pins the local TCP source
/// port to an explicit value.  Because the two services sit on different server
/// TCP ports the connections have distinct 4-tuples
/// `(client_ip:CLIENT_TCP_PORT, server_ip:PORT_V1)` and
/// `(client_ip:CLIENT_TCP_PORT, server_ip:PORT_V2)`, so both `bind()` calls
/// succeed (Linux allows this with `SO_REUSEADDR`).
///
/// Assertions:
/// - second offer on same port → `AddrInUse`,
/// - both subscriptions succeed,
/// - server-observed Subscribe v1 port == `CLIENT_TCP_PORT`,
/// - server-observed Subscribe v2 port == `CLIENT_TCP_PORT`.
#[tokio::test]
async fn tcp_same_id_diff_major_same_client_port_real_network() {
    use recentip::Error;
    use recentip::config::{TransportPolicy, TransportPreference};

    const SVC_ID: u16 = 0x1239;
    const SERVER_TCP_PORT_V1: u16 = 19883;
    const SERVER_TCP_PORT_V2: u16 = 19884;
    // Below the Linux default ephemeral range (32768–60999).
    const CLIENT_TCP_PORT: u16 = 19885;

    let (ready_tx, mut ready_rx) = mpsc::channel::<()>(1);
    let (port_v1_tx, mut port_v1_rx) = mpsc::channel::<u16>(1);
    let (port_v2_tx, mut port_v2_rx) = mpsc::channel::<u16>(1);
    let (done_tx, mut done_rx) = mpsc::channel::<()>(1);

    let server_handle = tokio::spawn(async move {
        let runtime = recentip::configure()
            .sd_multicast_group("239.255.255.250".parse().unwrap())
            .sd_unicast("127.0.0.2".parse().unwrap())
            .start()
            .await
            .expect("Server runtime");

        // Phase 1: major v1 at PORT_V1 — must succeed.
        let mut offering_v1 = runtime
            .offer(SVC_ID, InstanceId::Id(0x0001))
            .version(1, 0)
            .tcp_port(SERVER_TCP_PORT_V1)
            .start()
            .await
            .expect("offering major v1 on its own port must succeed");

        // Phase 1: major v2 on the SAME port as v1 — must fail.
        let conflict = runtime
            .offer(SVC_ID, InstanceId::Id(0x0001))
            .version(2, 0)
            .tcp_port(SERVER_TCP_PORT_V1)
            .start()
            .await;
        assert!(
            matches!(&conflict, Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::AddrInUse),
            "offering same service_id/same port with different major version must fail AddrInUse; got: {:?}",
            conflict.as_ref().err()
        );

        // Phase 2: major v2 on a different port — must succeed.
        let mut offering_v2 = runtime
            .offer(SVC_ID, InstanceId::Id(0x0001))
            .version(2, 0)
            .tcp_port(SERVER_TCP_PORT_V2)
            .start()
            .await
            .expect("offering major v2 on a distinct port must succeed");

        ready_tx.send(()).await.ok();

        if let Some(ServiceEvent::Subscribe { client, .. }) = offering_v1.next().await {
            port_v1_tx.send(client.address.port()).await.ok();
        }
        if let Some(ServiceEvent::Subscribe { client, .. }) = offering_v2.next().await {
            port_v2_tx.send(client.address.port()).await.ok();
        }

        done_rx.recv().await;
    });

    ready_rx.recv().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let runtime = recentip::configure()
        .sd_multicast_group("239.255.255.250".parse().unwrap())
        .sd_unicast("127.0.0.1".parse().unwrap())
        .start()
        .await
        .expect("Client runtime");

    let policy = TransportPolicy::new(vec![TransportPreference::tcp().with_port(CLIENT_TCP_PORT)]);

    // Discover and subscribe to major v1.
    let proxy_v1 = tokio::time::timeout(
        Duration::from_secs(5),
        runtime
            .find(SVC_ID)
            .instance(InstanceId::Id(0x0001))
            .major_version(1u8),
    )
    .await
    .expect("Discovery v1 timeout")
    .expect("Service v1 available")
    .with_transport_policy(policy.clone());

    // Discover and subscribe to major v2.
    let proxy_v2 = tokio::time::timeout(
        Duration::from_secs(5),
        runtime
            .find(SVC_ID)
            .instance(InstanceId::Id(0x0001))
            .major_version(2u8),
    )
    .await
    .expect("Discovery v2 timeout")
    .expect("Service v2 available")
    .with_transport_policy(policy);

    // The two services live on different server ports → different 4-tuples →
    // the same local port can be reused for both connections.
    let _sub_v1 = tokio::time::timeout(
        Duration::from_secs(5),
        proxy_v1.subscribe(EventgroupId::new(1).unwrap()),
    )
    .await
    .expect("Subscribe v1 timeout")
    .expect("Subscribe v1 success");

    let _sub_v2 = tokio::time::timeout(
        Duration::from_secs(5),
        proxy_v2.subscribe(EventgroupId::new(1).unwrap()),
    )
    .await
    .expect("Subscribe v2 timeout")
    .expect("Subscribe v2 success");

    let port_v1 = tokio::time::timeout(Duration::from_secs(5), port_v1_rx.recv())
        .await
        .expect("port v1 observation timeout")
        .expect("server must observe Subscribe v1");
    let port_v2 = tokio::time::timeout(Duration::from_secs(5), port_v2_rx.recv())
        .await
        .expect("port v2 observation timeout")
        .expect("server must observe Subscribe v2");

    assert_eq!(
        port_v1, CLIENT_TCP_PORT,
        "service v1 Subscribe must carry fixed client port {CLIENT_TCP_PORT}, got {port_v1}"
    );
    assert_eq!(
        port_v2, CLIENT_TCP_PORT,
        "service v2 Subscribe must carry fixed client port {CLIENT_TCP_PORT}, got {port_v2}"
    );

    done_tx.send(()).await.ok();
    server_handle.await.expect("Server task");

    runtime.shutdown().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
}

// ============================================================================
// TCP one service, two subscriptions, same fixed client port — real_network
// ============================================================================

/// One server offers one service on one TCP port.  The client holds a
/// `TransportPolicy` that pins the local TCP source port to an explicit value
/// and subscribes to **two different eventgroups** sequentially.
///
/// The first subscription opens a TCP connection
/// `(client_ip:CLIENT_TCP_PORT → server_ip:SERVER_TCP_PORT)`.
/// The second subscription targets the same server endpoint and therefore needs
/// a second TCP connection with the **same** source port — which would produce
/// an identical 4-tuple.  The Linux TCP stack rejects this: even with
/// `SO_REUSEADDR`, two simultaneous connections cannot share the same 4-tuple.
///
/// Assertions:
/// - first subscription succeeds; server observes `CLIENT_TCP_PORT`,
/// - second subscription fails with an I/O error.
#[tokio::test]
async fn tcp_one_service_two_subs_same_client_port_second_fails_real_network() {
    use recentip::Error;
    use recentip::config::{TransportPolicy, TransportPreference};

    const SVC_ID: u16 = 0x123A;
    const SVC_VERSION: (u8, u32) = (1, 0);
    const SERVER_TCP_PORT: u16 = 19886;
    // Below the Linux default ephemeral range (32768–60999).
    const CLIENT_TCP_PORT: u16 = 19887;

    let (ready_tx, mut ready_rx) = mpsc::channel::<()>(1);
    let (port_tx, mut port_rx) = mpsc::channel::<u16>(1);
    let (done_tx, mut done_rx) = mpsc::channel::<()>(1);

    let server_handle = tokio::spawn(async move {
        let runtime = recentip::configure()
            .sd_multicast_group("239.255.255.250".parse().unwrap())
            .sd_unicast("127.0.0.2".parse().unwrap())
            .start()
            .await
            .expect("Server runtime");

        let mut offering = runtime
            .offer(SVC_ID, InstanceId::Id(0x0001))
            .version(SVC_VERSION.0, SVC_VERSION.1)
            .tcp_port(SERVER_TCP_PORT)
            .start()
            .await
            .expect("Offer service");

        ready_tx.send(()).await.ok();

        // Only the first subscribe arrives (second fails client-side).
        if let Some(ServiceEvent::Subscribe { client, .. }) = offering.next().await {
            port_tx.send(client.address.port()).await.ok();
        }

        done_rx.recv().await;
    });

    ready_rx.recv().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let runtime = recentip::configure()
        .sd_multicast_group("239.255.255.250".parse().unwrap())
        .sd_unicast("127.0.0.1".parse().unwrap())
        .start()
        .await
        .expect("Client runtime");

    let policy = TransportPolicy::new(vec![TransportPreference::tcp().with_port(CLIENT_TCP_PORT)]);

    let proxy = crate::helpers::discover(runtime.find(SVC_ID).instance(InstanceId::Id(0x0001)))
        .await
        .with_transport_policy(policy);

    // First subscription: must succeed and bind CLIENT_TCP_PORT.
    let _sub1 = tokio::time::timeout(
        Duration::from_secs(5),
        proxy.subscribe(EventgroupId::new(1).unwrap()),
    )
    .await
    .expect("Subscribe eg1 timeout")
    .expect("Subscribe eg1 must succeed");

    let observed_port = tokio::time::timeout(Duration::from_secs(5), port_rx.recv())
        .await
        .expect("port observation timeout")
        .expect("server must observe first Subscribe");
    assert_eq!(
        observed_port, CLIENT_TCP_PORT,
        "first Subscribe must carry fixed client port {CLIENT_TCP_PORT}, got {observed_port}"
    );

    // Second subscription: targets the same server endpoint → duplicate TCP
    // 4-tuple → OS rejects the connection attempt.
    let result2 = tokio::time::timeout(
        Duration::from_secs(5),
        proxy.subscribe(EventgroupId::new(2).unwrap()),
    )
    .await
    .expect("Subscribe eg2 timeout (should return Err fast, not hang)");

    assert!(
        matches!(result2, Err(Error::Io(_))),
        "second Subscribe to the same service with the same fixed TCP port must fail with an I/O \
         error (duplicate 4-tuple); got: {:?}",
        result2.as_ref().err()
    );

    done_tx.send(()).await.ok();
    server_handle.await.expect("Server task");

    runtime.shutdown().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
}

// ============================================================================
// TCP one service, two subscriptions, two-port policy — second port fallback
// real_network
// ============================================================================

/// Same setup as `tcp_one_service_two_subs_same_client_port_second_fails_real_network`,
/// but the `TransportPolicy` carries **two** TCP ports `[PORT_A, PORT_B]`.
///
/// The first subscription binds `PORT_A` and succeeds.  The second subscription
/// would duplicate the 4-tuple `(client:PORT_A → server:PORT)`, so the runtime
/// falls back to `PORT_B`, opens a fresh connection from that port, and succeeds.
///
/// Assertions:
/// - first subscription succeeds; server observes `PORT_A`,
/// - second subscription succeeds; server observes `PORT_B`.
#[tokio::test]
async fn tcp_one_service_two_subs_two_port_policy_fallback_real_network() {
    use recentip::config::{TransportPolicy, TransportPreference};

    const SVC_ID: u16 = 0x123B;
    const SVC_VERSION: (u8, u32) = (1, 0);
    const SERVER_TCP_PORT: u16 = 19888;
    // Both below the Linux default ephemeral range (32768–60999).
    const PORT_A: u16 = 19889;
    const PORT_B: u16 = 19890;

    let (ready_tx, mut ready_rx) = mpsc::channel::<()>(1);
    let (port1_tx, mut port1_rx) = mpsc::channel::<u16>(1);
    let (port2_tx, mut port2_rx) = mpsc::channel::<u16>(1);
    let (done_tx, mut done_rx) = mpsc::channel::<()>(1);

    let server_handle = tokio::spawn(async move {
        let runtime = recentip::configure()
            .sd_multicast_group("239.255.255.250".parse().unwrap())
            .sd_unicast("127.0.0.2".parse().unwrap())
            .start()
            .await
            .expect("Server runtime");

        let mut offering = runtime
            .offer(SVC_ID, InstanceId::Id(0x0001))
            .version(SVC_VERSION.0, SVC_VERSION.1)
            .tcp_port(SERVER_TCP_PORT)
            .start()
            .await
            .expect("Offer service");

        ready_tx.send(()).await.ok();

        if let Some(ServiceEvent::Subscribe { client, .. }) = offering.next().await {
            port1_tx.send(client.address.port()).await.ok();
        }
        if let Some(ServiceEvent::Subscribe { client, .. }) = offering.next().await {
            port2_tx.send(client.address.port()).await.ok();
        }

        done_rx.recv().await;
    });

    ready_rx.recv().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let runtime = recentip::configure()
        .sd_multicast_group("239.255.255.250".parse().unwrap())
        .sd_unicast("127.0.0.1".parse().unwrap())
        .start()
        .await
        .expect("Client runtime");

    let policy = TransportPolicy::new(vec![
        TransportPreference::tcp().with_port(PORT_A),
        TransportPreference::tcp().with_port(PORT_B),
    ]);

    let proxy = crate::helpers::discover(runtime.find(SVC_ID).instance(InstanceId::Id(0x0001)))
        .await
        .with_transport_policy(policy);

    let _sub1 = tokio::time::timeout(
        Duration::from_secs(5),
        proxy.subscribe(EventgroupId::new(1).unwrap()),
    )
    .await
    .expect("Subscribe eg1 timeout")
    .expect("Subscribe eg1 must succeed");

    let _sub2 = tokio::time::timeout(
        Duration::from_secs(5),
        proxy.subscribe(EventgroupId::new(2).unwrap()),
    )
    .await
    .expect("Subscribe eg2 timeout")
    .expect("Subscribe eg2 must succeed — runtime falls back to PORT_B");

    let observed1 = tokio::time::timeout(Duration::from_secs(5), port1_rx.recv())
        .await
        .expect("port1 observation timeout")
        .expect("server must observe first Subscribe");
    let observed2 = tokio::time::timeout(Duration::from_secs(5), port2_rx.recv())
        .await
        .expect("port2 observation timeout")
        .expect("server must observe second Subscribe");

    assert_eq!(
        observed1, PORT_A,
        "first Subscribe must use PORT_A ({PORT_A}), got {observed1}"
    );
    assert_eq!(
        observed2, PORT_B,
        "second Subscribe must fall back to PORT_B ({PORT_B}), got {observed2}"
    );

    done_tx.send(()).await.ok();
    server_handle.await.expect("Server task");

    runtime.shutdown().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
}

// ============================================================================
// TCP re-subscribe after drop with a fixed client port — real_network
// ============================================================================

/// Subscribe to eventgroup 1 with a policy pinning the local TCP port to
/// `port`; returns the subscription and the client port the server observed.
async fn subscribe_tcp_from_port(
    proxy: &recentip::OfferedService,
    port: u16,
    observed_ports: &mut mpsc::Receiver<u16>,
) -> (recentip::Subscription, u16) {
    use recentip::config::{TransportPolicy, TransportPreference};

    let proxy = proxy
        .clone()
        .with_transport_policy(TransportPolicy::new(vec![
            TransportPreference::tcp().with_port(port),
        ]));
    let subscription = tokio::time::timeout(
        Duration::from_secs(5),
        proxy.subscribe(EventgroupId::new(1).unwrap()),
    )
    .await
    .expect("Subscribe timeout")
    .unwrap_or_else(|e| panic!("Subscribe from port {port} must succeed: {e:?}"));
    let observed = tokio::time::timeout(Duration::from_secs(5), observed_ports.recv())
        .await
        .expect("port observation timeout")
        .expect("server must observe the Subscribe");
    (subscription, observed)
}

/// TCP subscriptions with fixed client ports are dropped and re-made in turn:
/// `PORT_A`, drop, `PORT_B`, drop, `PORT_B`; then `PORT_A` while that last
/// subscription is still live, both dropped, and `PORT_A` once more.
///
/// The runtime keeps the connection of a dropped subscription open. A
/// subscription must never inherit such a connection bound to another port
/// (the `TransportPreference::with_port` contract), and must reuse the unused
/// connection already bound to its port, whichever slot it sits on:
/// connecting again from that port while the old connection still holds the
/// 4-tuple fails with `AddrNotAvailable`.
///
/// Assertions: the server observes every Subscribe from the requested port,
/// and every Subscribe succeeds.
#[tokio::test]
async fn tcp_resubscribe_after_drop_honours_fixed_port_real_network() {
    const SVC_ID: u16 = 0x1240;
    const SVC_VERSION: (u8, u32) = (1, 0);
    const SERVER_TCP_PORT: u16 = 19909;
    // Both below the Linux default ephemeral range (32768–60999).
    const PORT_A: u16 = 19910;
    const PORT_B: u16 = 19911;

    let (ready_tx, mut ready_rx) = mpsc::channel::<()>(1);
    let (port_tx, mut port_rx) = mpsc::channel::<u16>(5);
    let (done_tx, mut done_rx) = mpsc::channel::<()>(1);

    let server_handle = tokio::spawn(async move {
        let runtime = recentip::configure()
            .sd_multicast_group("239.255.255.250".parse().unwrap())
            .sd_unicast("127.0.0.2".parse().unwrap())
            .start()
            .await
            .expect("Server runtime");

        let mut offering = runtime
            .offer(SVC_ID, InstanceId::Id(0x0001))
            .version(SVC_VERSION.0, SVC_VERSION.1)
            .tcp_port(SERVER_TCP_PORT)
            .start()
            .await
            .expect("Offer service");

        ready_tx.send(()).await.ok();

        loop {
            tokio::select! {
                event = offering.next() => match event {
                    Some(ServiceEvent::Subscribe { client, .. }) => {
                        port_tx.send(client.address.port()).await.ok();
                    }
                    Some(_) => {}
                    None => break,
                },
                _ = done_rx.recv() => break,
            }
        }
    });

    ready_rx.recv().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let runtime = recentip::configure()
        .sd_multicast_group("239.255.255.250".parse().unwrap())
        .sd_unicast("127.0.0.1".parse().unwrap())
        .start()
        .await
        .expect("Client runtime");

    let proxy = tokio::time::timeout(
        Duration::from_secs(5),
        runtime.find(SVC_ID).instance(InstanceId::Id(0x0001)),
    )
    .await
    .expect("Discovery timeout")
    .expect("Service available");

    let (sub_a, observed_a) = subscribe_tcp_from_port(&proxy, PORT_A, &mut port_rx).await;
    assert_eq!(
        observed_a, PORT_A,
        "first Subscribe must use PORT_A ({PORT_A}), got {observed_a}"
    );
    drop(sub_a);

    let (sub_b, observed_b) = subscribe_tcp_from_port(&proxy, PORT_B, &mut port_rx).await;
    assert_eq!(
        observed_b, PORT_B,
        "Subscribe after dropping the PORT_A subscription must use its own fixed \
         PORT_B ({PORT_B}), got {observed_b}"
    );
    drop(sub_b);

    let (sub_c, observed_c) = subscribe_tcp_from_port(&proxy, PORT_B, &mut port_rx).await;
    assert_eq!(
        observed_c, PORT_B,
        "re-Subscribe from the same fixed PORT_B ({PORT_B}) must reuse its connection, \
         got {observed_c}"
    );

    // Two live subscriptions on two slots, then both dropped: the unused
    // connections stay, one bound to each port.
    let (sub_d, observed_d) = subscribe_tcp_from_port(&proxy, PORT_A, &mut port_rx).await;
    assert_eq!(
        observed_d, PORT_A,
        "second live Subscribe must use PORT_A ({PORT_A}), got {observed_d}"
    );
    drop(sub_c);
    drop(sub_d);

    let (_sub_e, observed_e) = subscribe_tcp_from_port(&proxy, PORT_A, &mut port_rx).await;
    assert_eq!(
        observed_e, PORT_A,
        "re-Subscribe from PORT_A ({PORT_A}) must reuse the unused connection bound to it, \
         got {observed_e}"
    );

    done_tx.send(()).await.ok();
    server_handle.await.expect("Server task");

    runtime.shutdown().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
}

// ============================================================================

/// Mixed-transport cross-protocol fallback test.
///
/// The server offers **both** TCP (port 19891) and UDP (port 19892).  The
/// client's `TransportPolicy` is `[tcp().with_port(PORT_A=19893),
/// udp().with_port(PORT_B=19894)]`.
///
/// - First subscription (`eg1`): policy selects TCP → connects from `PORT_A`.
///   Succeeds; server observes the Subscribe with client port `PORT_A` via TCP.
/// - Second subscription (`eg2`): policy again selects TCP first → same
///   4-tuple `(client:PORT_A → server:SERVER_TCP_PORT)` → `EADDRNOTAVAIL`.
///   Since all TCP ports in the policy are exhausted, the runtime falls back to
///   UDP → connects from `PORT_B`.  Succeeds; server observes the Subscribe
///   with client port `PORT_B` via UDP.
///
/// Assertions:
/// * `eg1` succeeds; server observes TCP subscribe from `PORT_A`.
/// * `eg2` succeeds; server observes UDP subscribe from `PORT_B`.
#[tokio::test]
async fn tcp_udp_mixed_policy_cross_transport_fallback_real_network() {
    use recentip::config::{TransportPolicy, TransportPreference};

    const SVC_ID: u16 = 0x123C;
    const SVC_VERSION: (u8, u32) = (1, 0);
    const SERVER_TCP_PORT: u16 = 19891;
    const SERVER_UDP_PORT: u16 = 19892;
    const PORT_A: u16 = 19893; // TCP, below ephemeral range
    const PORT_B: u16 = 19894; // UDP, below ephemeral range

    let (ready_tx, mut ready_rx) = mpsc::channel::<()>(1);
    let (sub1_tx, mut sub1_rx) = mpsc::channel::<(u16, recentip::config::Transport)>(1);
    let (sub2_tx, mut sub2_rx) = mpsc::channel::<(u16, recentip::config::Transport)>(1);
    let (done_tx, mut done_rx) = mpsc::channel::<()>(1);

    let server_handle = tokio::spawn(async move {
        let runtime = recentip::configure()
            .sd_multicast_group("239.255.255.250".parse().unwrap())
            .sd_unicast("127.0.0.2".parse().unwrap())
            .start()
            .await
            .expect("Server runtime");

        let mut offering = runtime
            .offer(SVC_ID, InstanceId::Id(0x0001))
            .version(SVC_VERSION.0, SVC_VERSION.1)
            .tcp_port(SERVER_TCP_PORT)
            .udp_port(SERVER_UDP_PORT)
            .start()
            .await
            .expect("Offer service");

        ready_tx.send(()).await.ok();

        if let Some(ServiceEvent::Subscribe { client, .. }) = offering.next().await {
            sub1_tx
                .send((client.address.port(), client.transport))
                .await
                .ok();
        }
        if let Some(ServiceEvent::Subscribe { client, .. }) = offering.next().await {
            sub2_tx
                .send((client.address.port(), client.transport))
                .await
                .ok();
        }

        done_rx.recv().await;
    });

    ready_rx.recv().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let runtime = recentip::configure()
        .sd_multicast_group("239.255.255.250".parse().unwrap())
        .sd_unicast("127.0.0.1".parse().unwrap())
        .start()
        .await
        .expect("Client runtime");

    // TCP first (PORT_A), then UDP (PORT_B) as cross-transport fallback.
    let policy = TransportPolicy::new(vec![
        TransportPreference::tcp().with_port(PORT_A),
        TransportPreference::udp().with_port(PORT_B),
    ]);

    let proxy = crate::helpers::discover(runtime.find(SVC_ID).instance(InstanceId::Id(0x0001)))
        .await
        .with_transport_policy(policy);

    let _sub1 = tokio::time::timeout(
        Duration::from_secs(5),
        proxy.subscribe(EventgroupId::new(1).unwrap()),
    )
    .await
    .expect("Subscribe eg1 timeout")
    .expect("Subscribe eg1 must succeed via TCP");

    let _sub2 = tokio::time::timeout(
        Duration::from_secs(5),
        proxy.subscribe(EventgroupId::new(2).unwrap()),
    )
    .await
    .expect("Subscribe eg2 timeout")
    .expect("Subscribe eg2 must succeed via UDP fallback");

    let (observed1_port, observed1_transport) =
        tokio::time::timeout(Duration::from_secs(5), sub1_rx.recv())
            .await
            .expect("sub1 observation timeout")
            .expect("server must observe first Subscribe");
    let (observed2_port, observed2_transport) =
        tokio::time::timeout(Duration::from_secs(5), sub2_rx.recv())
            .await
            .expect("sub2 observation timeout")
            .expect("server must observe second Subscribe");

    assert_eq!(
        observed1_port, PORT_A,
        "first Subscribe must use PORT_A ({PORT_A}) via TCP, got port {observed1_port}"
    );
    assert_eq!(
        observed1_transport,
        recentip::config::Transport::Tcp,
        "first Subscribe must use TCP, got {observed1_transport:?}"
    );
    assert_eq!(
        observed2_port, PORT_B,
        "second Subscribe must fall back to PORT_B ({PORT_B}) via UDP, got port {observed2_port}"
    );
    assert_eq!(
        observed2_transport,
        recentip::config::Transport::Udp,
        "second Subscribe must use UDP, got {observed2_transport:?}"
    );

    done_tx.send(()).await.ok();
    server_handle.await.expect("Server task");

    runtime.shutdown().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
}

// ============================================================================

/// Mirror of `tcp_udp_mixed_policy_cross_transport_fallback_real_network` with
/// the policy reversed: UDP first, TCP as cross-transport fallback.
///
/// The server offers **both** UDP (port 19895) and TCP (port 19896).  The
/// client's `TransportPolicy` is `[udp().with_port(PORT_A=19897),
/// tcp().with_port(PORT_B=19898)]`.
///
/// - First subscription (`eg1`): policy selects UDP → binds `PORT_A`. Succeeds.
/// - Second subscription (`eg2`): policy selects UDP first → same 4-tuple
///   `(client:PORT_A → server:SERVER_UDP_PORT)` → `EADDRINUSE`.
///   All UDP ports exhausted → runtime falls back to TCP/`PORT_B`. Succeeds.
///
/// Assertions:
/// * `eg1` succeeds; server observes UDP subscribe from `PORT_A`.
/// * `eg2` succeeds; server observes TCP subscribe from `PORT_B`.
#[tokio::test]
async fn udp_tcp_mixed_policy_cross_transport_fallback_real_network() {
    use recentip::config::{TransportPolicy, TransportPreference};

    const SVC_ID: u16 = 0x123D;
    const SVC_VERSION: (u8, u32) = (1, 0);
    const SERVER_UDP_PORT: u16 = 19895;
    const SERVER_TCP_PORT: u16 = 19896;
    const PORT_A: u16 = 19897; // UDP, below ephemeral range
    const PORT_B: u16 = 19898; // TCP, below ephemeral range

    let (ready_tx, mut ready_rx) = mpsc::channel::<()>(1);
    let (sub1_tx, mut sub1_rx) = mpsc::channel::<(u16, recentip::config::Transport)>(1);
    let (sub2_tx, mut sub2_rx) = mpsc::channel::<(u16, recentip::config::Transport)>(1);
    let (done_tx, mut done_rx) = mpsc::channel::<()>(1);

    let server_handle = tokio::spawn(async move {
        let runtime = recentip::configure()
            .sd_multicast_group("239.255.255.250".parse().unwrap())
            .sd_unicast("127.0.0.2".parse().unwrap())
            .start()
            .await
            .expect("Server runtime");

        let mut offering = runtime
            .offer(SVC_ID, InstanceId::Id(0x0001))
            .version(SVC_VERSION.0, SVC_VERSION.1)
            .udp_port(SERVER_UDP_PORT)
            .tcp_port(SERVER_TCP_PORT)
            .start()
            .await
            .expect("Offer service");

        ready_tx.send(()).await.ok();

        if let Some(ServiceEvent::Subscribe { client, .. }) = offering.next().await {
            sub1_tx
                .send((client.address.port(), client.transport))
                .await
                .ok();
        }
        if let Some(ServiceEvent::Subscribe { client, .. }) = offering.next().await {
            sub2_tx
                .send((client.address.port(), client.transport))
                .await
                .ok();
        }

        done_rx.recv().await;
    });

    ready_rx.recv().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let runtime = recentip::configure()
        .sd_multicast_group("239.255.255.250".parse().unwrap())
        .sd_unicast("127.0.0.1".parse().unwrap())
        .start()
        .await
        .expect("Client runtime");

    // UDP first (PORT_A), then TCP (PORT_B) as cross-transport fallback.
    let policy = TransportPolicy::new(vec![
        TransportPreference::udp().with_port(PORT_A),
        TransportPreference::tcp().with_port(PORT_B),
    ]);

    let proxy = crate::helpers::discover(runtime.find(SVC_ID).instance(InstanceId::Id(0x0001)))
        .await
        .with_transport_policy(policy);

    let _sub1 = tokio::time::timeout(
        Duration::from_secs(5),
        proxy.subscribe(EventgroupId::new(1).unwrap()),
    )
    .await
    .expect("Subscribe eg1 timeout")
    .expect("Subscribe eg1 must succeed via UDP");

    let _sub2 = tokio::time::timeout(
        Duration::from_secs(5),
        proxy.subscribe(EventgroupId::new(2).unwrap()),
    )
    .await
    .expect("Subscribe eg2 timeout")
    .expect("Subscribe eg2 must succeed via TCP fallback");

    let (observed1_port, observed1_transport) =
        tokio::time::timeout(Duration::from_secs(5), sub1_rx.recv())
            .await
            .expect("sub1 observation timeout")
            .expect("server must observe first Subscribe");
    let (observed2_port, observed2_transport) =
        tokio::time::timeout(Duration::from_secs(5), sub2_rx.recv())
            .await
            .expect("sub2 observation timeout")
            .expect("server must observe second Subscribe");

    assert_eq!(
        observed1_port, PORT_A,
        "first Subscribe must use PORT_A ({PORT_A}) via UDP, got port {observed1_port}"
    );
    assert_eq!(
        observed1_transport,
        recentip::config::Transport::Udp,
        "first Subscribe must use UDP, got {observed1_transport:?}"
    );
    assert_eq!(
        observed2_port, PORT_B,
        "second Subscribe must fall back to PORT_B ({PORT_B}) via TCP, got port {observed2_port}"
    );
    assert_eq!(
        observed2_transport,
        recentip::config::Transport::Tcp,
        "second Subscribe must use TCP, got {observed2_transport:?}"
    );

    done_tx.send(()).await.ok();
    server_handle.await.expect("Server task");

    runtime.shutdown().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
}

// ============================================================================

/// Three-entry policy with interleaved transports: `[udp(A), tcp(B), udp(C)]`.
///
/// The server offers **both** UDP (port 19899) and TCP (port 19900).  The
/// client's `TransportPolicy` is `[udp(PORT_A=19901), tcp(PORT_B=19902),
/// udp(PORT_C=19903)]`.
///
/// Policy entries are tried one-by-one in order; a port conflict on entry N
/// immediately advances to entry N+1 regardless of transport type:
///
/// - `eg1`: entry 0 — `udp/PORT_A` → succeeds.
/// - `eg2`: entry 0 — `udp/PORT_A` → conflict → entry 1 — `tcp/PORT_B` → succeeds.
///   Entry 2 (`udp/PORT_C`) is never reached.
///
/// Assertions:
/// * `eg1` uses UDP / `PORT_A`.
/// * `eg2` uses TCP / `PORT_B` (skips the second UDP entry).
#[tokio::test]
async fn three_port_policy_udp_tcp_udp_interleaved_fallback_real_network() {
    use recentip::config::{TransportPolicy, TransportPreference};

    const SVC_ID: u16 = 0x123E;
    const SVC_VERSION: (u8, u32) = (1, 0);
    const SERVER_UDP_PORT: u16 = 19899;
    const SERVER_TCP_PORT: u16 = 19900;
    const PORT_A: u16 = 19901; // entry 0: UDP
    const PORT_B: u16 = 19902; // entry 1: TCP
    const PORT_C: u16 = 19903; // entry 2: UDP (fallback that would be used for a 3rd sub)

    let (ready_tx, mut ready_rx) = mpsc::channel::<()>(1);
    let (sub1_tx, mut sub1_rx) = mpsc::channel::<(u16, recentip::config::Transport)>(1);
    let (sub2_tx, mut sub2_rx) = mpsc::channel::<(u16, recentip::config::Transport)>(1);
    let (done_tx, mut done_rx) = mpsc::channel::<()>(1);

    let server_handle = tokio::spawn(async move {
        let runtime = recentip::configure()
            .sd_multicast_group("239.255.255.250".parse().unwrap())
            .sd_unicast("127.0.0.2".parse().unwrap())
            .start()
            .await
            .expect("Server runtime");

        let mut offering = runtime
            .offer(SVC_ID, InstanceId::Id(0x0001))
            .version(SVC_VERSION.0, SVC_VERSION.1)
            .udp_port(SERVER_UDP_PORT)
            .tcp_port(SERVER_TCP_PORT)
            .start()
            .await
            .expect("Offer service");

        ready_tx.send(()).await.ok();

        if let Some(ServiceEvent::Subscribe { client, .. }) = offering.next().await {
            sub1_tx
                .send((client.address.port(), client.transport))
                .await
                .ok();
        }
        if let Some(ServiceEvent::Subscribe { client, .. }) = offering.next().await {
            sub2_tx
                .send((client.address.port(), client.transport))
                .await
                .ok();
        }

        done_rx.recv().await;
    });

    ready_rx.recv().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let runtime = recentip::configure()
        .sd_multicast_group("239.255.255.250".parse().unwrap())
        .sd_unicast("127.0.0.1".parse().unwrap())
        .start()
        .await
        .expect("Client runtime");

    // Three entries: udp/A, tcp/B, udp/C.  The second UDP entry (C) is present
    // to prove it is skipped in favour of the interleaved TCP entry (B).
    let policy = TransportPolicy::new(vec![
        TransportPreference::udp().with_port(PORT_A),
        TransportPreference::tcp().with_port(PORT_B),
        TransportPreference::udp().with_port(PORT_C),
    ]);

    let proxy = crate::helpers::discover(runtime.find(SVC_ID).instance(InstanceId::Id(0x0001)))
        .await
        .with_transport_policy(policy);

    let _sub1 = tokio::time::timeout(
        Duration::from_secs(5),
        proxy.subscribe(EventgroupId::new(1).unwrap()),
    )
    .await
    .expect("Subscribe eg1 timeout")
    .expect("Subscribe eg1 must succeed via UDP / PORT_A");

    let _sub2 = tokio::time::timeout(
        Duration::from_secs(5),
        proxy.subscribe(EventgroupId::new(2).unwrap()),
    )
    .await
    .expect("Subscribe eg2 timeout")
    .expect("Subscribe eg2 must skip UDP/PORT_A conflict and use TCP/PORT_B");

    let (observed1_port, observed1_transport) =
        tokio::time::timeout(Duration::from_secs(5), sub1_rx.recv())
            .await
            .expect("sub1 observation timeout")
            .expect("server must observe first Subscribe");
    let (observed2_port, observed2_transport) =
        tokio::time::timeout(Duration::from_secs(5), sub2_rx.recv())
            .await
            .expect("sub2 observation timeout")
            .expect("server must observe second Subscribe");

    assert_eq!(
        observed1_port, PORT_A,
        "eg1 must use PORT_A ({PORT_A}) via UDP, got port {observed1_port}"
    );
    assert_eq!(
        observed1_transport,
        recentip::config::Transport::Udp,
        "eg1 must use UDP, got {observed1_transport:?}"
    );
    assert_eq!(
        observed2_port, PORT_B,
        "eg2 must skip UDP/PORT_A conflict and use TCP/PORT_B ({PORT_B}), got port {observed2_port}"
    );
    assert_eq!(
        observed2_transport,
        recentip::config::Transport::Tcp,
        "eg2 must use TCP, got {observed2_transport:?}"
    );

    done_tx.send(()).await.ok();
    server_handle.await.expect("Server task");

    runtime.shutdown().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
}

// ============================================================================

/// Three-entry policy with interleaved transports, TCP-first: `[tcp(A), udp(B), tcp(C)]`.
///
/// The server offers **both** TCP (port 19904) and UDP (port 19905).  The
/// client's `TransportPolicy` is `[tcp(PORT_A=19906), udp(PORT_B=19907),
/// tcp(PORT_C=19908)]`.
///
/// Policy entries are tried one-by-one in order:
///
/// - `eg1`: entry 0 — `tcp/PORT_A` → succeeds.
/// - `eg2`: entry 0 — `tcp/PORT_A` → conflict → entry 1 — `udp/PORT_B` → succeeds.
///   Entry 2 (`tcp/PORT_C`) is never reached.
///
/// Assertions:
/// * `eg1` uses TCP / `PORT_A`.
/// * `eg2` uses UDP / `PORT_B` (skips the second TCP entry).
#[tokio::test]
async fn three_port_policy_tcp_udp_tcp_interleaved_fallback_real_network() {
    use recentip::config::{TransportPolicy, TransportPreference};

    const SVC_ID: u16 = 0x123F;
    const SVC_VERSION: (u8, u32) = (1, 0);
    const SERVER_TCP_PORT: u16 = 19904;
    const SERVER_UDP_PORT: u16 = 19905;
    const PORT_A: u16 = 19906; // entry 0: TCP
    const PORT_B: u16 = 19907; // entry 1: UDP
    const PORT_C: u16 = 19908; // entry 2: TCP (fallback that would be used for a 3rd sub)

    let (ready_tx, mut ready_rx) = mpsc::channel::<()>(1);
    let (sub1_tx, mut sub1_rx) = mpsc::channel::<(u16, recentip::config::Transport)>(1);
    let (sub2_tx, mut sub2_rx) = mpsc::channel::<(u16, recentip::config::Transport)>(1);
    let (done_tx, mut done_rx) = mpsc::channel::<()>(1);

    let server_handle = tokio::spawn(async move {
        let runtime = recentip::configure()
            .sd_multicast_group("239.255.255.250".parse().unwrap())
            .sd_unicast("127.0.0.2".parse().unwrap())
            .start()
            .await
            .expect("Server runtime");

        let mut offering = runtime
            .offer(SVC_ID, InstanceId::Id(0x0001))
            .version(SVC_VERSION.0, SVC_VERSION.1)
            .tcp_port(SERVER_TCP_PORT)
            .udp_port(SERVER_UDP_PORT)
            .start()
            .await
            .expect("Offer service");

        ready_tx.send(()).await.ok();

        if let Some(ServiceEvent::Subscribe { client, .. }) = offering.next().await {
            sub1_tx
                .send((client.address.port(), client.transport))
                .await
                .ok();
        }
        if let Some(ServiceEvent::Subscribe { client, .. }) = offering.next().await {
            sub2_tx
                .send((client.address.port(), client.transport))
                .await
                .ok();
        }

        done_rx.recv().await;
    });

    ready_rx.recv().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let runtime = recentip::configure()
        .sd_multicast_group("239.255.255.250".parse().unwrap())
        .sd_unicast("127.0.0.1".parse().unwrap())
        .start()
        .await
        .expect("Client runtime");

    // Three entries: tcp/A, udp/B, tcp/C.  The second TCP entry (C) is present
    // to prove it is skipped in favour of the interleaved UDP entry (B).
    let policy = TransportPolicy::new(vec![
        TransportPreference::tcp().with_port(PORT_A),
        TransportPreference::udp().with_port(PORT_B),
        TransportPreference::tcp().with_port(PORT_C),
    ]);

    let proxy = crate::helpers::discover(runtime.find(SVC_ID).instance(InstanceId::Id(0x0001)))
        .await
        .with_transport_policy(policy);

    let _sub1 = tokio::time::timeout(
        Duration::from_secs(5),
        proxy.subscribe(EventgroupId::new(1).unwrap()),
    )
    .await
    .expect("Subscribe eg1 timeout")
    .expect("Subscribe eg1 must succeed via TCP / PORT_A");

    let _sub2 = tokio::time::timeout(
        Duration::from_secs(5),
        proxy.subscribe(EventgroupId::new(2).unwrap()),
    )
    .await
    .expect("Subscribe eg2 timeout")
    .expect("Subscribe eg2 must skip TCP/PORT_A conflict and use UDP/PORT_B");

    let (observed1_port, observed1_transport) =
        tokio::time::timeout(Duration::from_secs(5), sub1_rx.recv())
            .await
            .expect("sub1 observation timeout")
            .expect("server must observe first Subscribe");
    let (observed2_port, observed2_transport) =
        tokio::time::timeout(Duration::from_secs(5), sub2_rx.recv())
            .await
            .expect("sub2 observation timeout")
            .expect("server must observe second Subscribe");

    assert_eq!(
        observed1_port, PORT_A,
        "eg1 must use PORT_A ({PORT_A}) via TCP, got port {observed1_port}"
    );
    assert_eq!(
        observed1_transport,
        recentip::config::Transport::Tcp,
        "eg1 must use TCP, got {observed1_transport:?}"
    );
    assert_eq!(
        observed2_port, PORT_B,
        "eg2 must skip TCP/PORT_A conflict and use UDP/PORT_B ({PORT_B}), got port {observed2_port}"
    );
    assert_eq!(
        observed2_transport,
        recentip::config::Transport::Udp,
        "eg2 must use UDP, got {observed2_transport:?}"
    );

    done_tx.send(()).await.ok();
    server_handle.await.expect("Server task");

    runtime.shutdown().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
}

/// Test cyclic UDP pub/sub on real network where **both** parties also offer a service.
///
/// - **host1** (`127.0.0.2`): offers service `0x1001` with a 10 s SD cyclic offer delay,
///   and sends one event per second as soon as a subscriber arrives.
/// - **host2** (`127.0.0.1`): offers an unrelated service `0x1002` with a 2 s SD cyclic
///   offer delay, sends no events.  It subscribes to host1's eventgroup and collects
///   events for 20 s.
///
/// We expect **at least 18 events** — allowing up to ~2 s for discovery and subscription
/// setup before the 20 s collection window starts.
#[cfg(feature = "slow-tests")]
#[test_log::test(tokio::test)]
async fn udp_pubsub_two_hosts_cyclic_real_network() {
    const HOST1_SERVICE_ID: u16 = 0x1001;
    const HOST2_SERVICE_ID: u16 = 0x1002;
    const SERVICE_VERSION: (u8, u32) = (1, 0);
    const EVENTGROUP_ID: u16 = 0x0001;
    const EVENT_ID: u16 = 0x8001;

    let (host1_ready_tx, mut host1_ready_rx) = mpsc::channel::<()>(1);
    let (done_tx, mut done_rx) = mpsc::channel::<()>(1);

    // ── host1: event provider ─────────────────────────────────────────────────
    let host1_handle = tokio::spawn(async move {
        let runtime = recentip::configure()
            .sd_multicast_group("239.255.255.250".parse().unwrap())
            .sd_unicast("127.0.0.2".parse().unwrap())
            .cyclic_offer_delay(10_000) // 10 s cyclic SD offer
            .start()
            .await
            .expect("host1 runtime");

        let mut offering = runtime
            .offer(HOST1_SERVICE_ID, InstanceId::Id(0x0001))
            .version(SERVICE_VERSION.0, SERVICE_VERSION.1)
            .udp()
            .start()
            .await
            .expect("host1 offer");

        host1_ready_tx.send(()).await.ok();

        // Wait for a subscriber, then send one event per second until signalled.
        loop {
            match offering.next().await {
                Some(ServiceEvent::Subscribe { eventgroup, .. }) => {
                    let event_id = EventId::new(EVENT_ID).unwrap();
                    let event_handle = offering
                        .event(event_id)
                        .eventgroup(eventgroup)
                        .create()
                        .await
                        .expect("create event handle");

                    let mut interval = tokio::time::interval(Duration::from_secs(1));
                    let mut seq: u32 = 0;
                    loop {
                        tokio::select! {
                            _ = interval.tick() => {
                                let payload = seq.to_be_bytes();
                                if event_handle.notify(&payload).await.is_err() {
                                    break;
                                }
                                seq += 1;
                            }
                            _ = done_rx.recv() => break,
                        }
                    }
                    break;
                }
                Some(_) => continue,
                None => break,
            }
        }

        runtime.shutdown().await;
    });

    host1_ready_rx.recv().await;
    // Allow host1's initial SD offer to propagate before host2 starts.
    tokio::time::sleep(Duration::from_millis(200)).await;

    // ── host2: subscriber, also offers its own service ─────────────────────────
    let host2_runtime = recentip::configure()
        .sd_multicast_group("239.255.255.250".parse().unwrap())
        .sd_unicast("127.0.0.1".parse().unwrap())
        .cyclic_offer_delay(2_000) // 2 s cyclic SD offer
        .start()
        .await
        .expect("host2 runtime");

    // Offer host2's own service (no events).
    let _host2_offering = host2_runtime
        .offer(HOST2_SERVICE_ID, InstanceId::Id(0x0001))
        .version(SERVICE_VERSION.0, SERVICE_VERSION.1)
        .udp()
        .start()
        .await
        .expect("host2 offer");

    // Discover host1's service and subscribe to its eventgroup.
    let proxy = host2_runtime
        .find(HOST1_SERVICE_ID)
        .instance(InstanceId::Id(0x0001));
    let proxy = tokio::time::timeout(Duration::from_secs(5), proxy)
        .await
        .expect("host1 discovery timeout")
        .expect("host1 service available");

    let eventgroup_id = EventgroupId::new(EVENTGROUP_ID).unwrap();
    let mut subscription =
        tokio::time::timeout(Duration::from_secs(5), proxy.subscribe(eventgroup_id))
            .await
            .expect("subscribe timeout")
            .expect("subscribe success");

    // Collect events for 20 s.
    let collect_deadline = tokio::time::sleep(Duration::from_secs(20));
    tokio::pin!(collect_deadline);
    let mut received: usize = 0;
    loop {
        tokio::select! {
            _ = &mut collect_deadline => break,
            event = subscription.next() => {
                if event.is_some() {
                    received += 1;
                } else {
                    break;
                }
            }
        }
    }

    done_tx.send(()).await.ok();
    host2_runtime.shutdown().await;
    host1_handle.await.expect("host1 task");

    assert!(
        received >= 18,
        "Expected at least 18 events in the 20 s collection window, got {received}"
    );
}

// ============================================================================
// TcpServer race-condition regression tests
// ============================================================================

/// Integration regression for **Bug [3] – blind removal on reconnect**.
///
/// `handle_tcp_connection` calls `client_senders.remove(&peer_addr)` unconditionally
/// when a server-side TCP connection closes.  On a multi-threaded runtime this races
/// with the accept loop inserting a *new* sender for a client that reconnects from
/// the **same** source `(IP, port)`, because `SO_LINGER = 0` bypasses `TIME_WAIT`:
///
/// ```text
/// [Thread A] old handler:  RST → break → client_senders.remove(addr)  ← arrives late
/// [Thread B] accept loop:  new SYN    → accept → client_senders.insert(addr, new_tx)
///                                                 ↑ wiped by Thread A
/// ```
///
/// ### Scenario
/// 1. Server offers a TCP service on a fixed port via the real `recentip` API.
/// 2. Client `v_n` connects from a fixed source port.  Server registers `sender_n`.
/// 3. `v_n` RSTs immediately (SO_LINGER=0), bypassing TIME_WAIT.
/// 4. Client `v_{n+1}` connects from the **same** source port.
///    Server registers `sender_{n+1}`.
/// 5. Old handler (for `v_n`) eventually runs `client_senders.remove(addr)`.
///    **With the bug** this wipes `sender_{n+1}`.
/// 6. `v_{n+1}` sends a SOME/IP request.  Server calls `responder.reply()`.
///    `reply()` routes through `client_senders[addr]` — which is `None` after
///    the wipe → response silently dropped.  `v_{n+1}` receives nothing.
///
/// ### Why the race does not appear in turmoil tests
/// Turmoil uses a cooperative single-threaded scheduler.  There is no `.await`
/// point between the loop `break` and `client_senders.remove()` in
/// `handle_tcp_connection`, so no other task can interleave in that window.
/// The bug only manifests on a real multi-threaded Tokio runtime where handler
/// tasks and the accept loop run on separate OS threads simultaneously.
///
/// ### Test design
/// This is a stress test: 50 iterations with 4 Tokio workers.  Each iteration
/// RSTs `v_n` and immediately reconnects `v_{n+1}` from the same source port in
/// one `spawn_blocking` call to minimise latency between RST and SYN.  On
/// machines where the RST and SYN land in the same epoll batch on the server,
/// the accept loop and old handler task race; when the accept wins, the bug fires.
/// **After the fix the test is unconditionally stable.**
#[cfg(feature = "slow-tests")]
#[test_log::test(tokio::test(flavor = "multi_thread", worker_threads = 4))]
async fn bug3_tcp_server_reconnect_same_port_loses_response_real_network() {
    use std::io::Write as _;
    use tokio::io::AsyncReadExt as _;

    const SVC_ID: u16 = 0x2001;
    const INSTANCE: u16 = 0x0001;
    const SERVER_TCP_PORT: u16 = 14_221;
    // Below the Linux ephemeral range (32768–60999) so the OS never picks it
    // as a source port for another connection and interferes with SO_REUSEADDR.
    const CLIENT_PORT: u16 = 14_222;
    const ITERATIONS: usize = 50;

    // Minimal 16-byte SOME/IP REQUEST with no payload (length = 8).
    // Service 0x2001, method 0x0001, client_id = session_id = 1.
    const SOMEIP_REQUEST: [u8; 16] = [
        0x20, 0x01, // Service ID
        0x00, 0x01, // Method ID
        0x00, 0x00, 0x00, 0x08, // Length = 8 (second header half only, no payload)
        0x00, 0x01, // Client ID
        0x00, 0x01, // Session ID
        0x01, // Protocol version
        0x01, // Interface version
        0x00, // Message type: REQUEST
        0x00, // Return code: E_OK
    ];

    let (ready_tx, mut ready_rx) = mpsc::channel::<()>(1);
    let (done_tx, mut done_rx) = mpsc::channel::<()>(1);

    // ── Server ────────────────────────────────────────────────────────────────
    // sd_unicast("127.0.0.2") causes the TCP listener to bind to 127.0.0.2,
    // isolating it from other tests running on 127.0.0.1.
    let server_handle = tokio::spawn(async move {
        let runtime = recentip::configure()
            .sd_multicast_group("239.255.255.250".parse().expect("multicast addr"))
            .sd_unicast("127.0.0.2".parse().expect("sd unicast"))
            .start()
            .await
            .expect("server runtime");

        let mut offering = runtime
            .offer(SVC_ID, InstanceId::Id(INSTANCE))
            .version(1, 0)
            .tcp_port(SERVER_TCP_PORT)
            .start()
            .await
            .expect("offer service");

        ready_tx.send(()).await.ok();

        // Echo all incoming calls until the test signals done.
        loop {
            tokio::select! {
                event = offering.next() => {
                    match event {
                        Some(ServiceEvent::Call { responder, .. }) => {
                            responder.reply(b"PONG").ok();
                        }
                        _ => break,
                    }
                }
                _ = done_rx.recv() => break,
            }
        }

        runtime.shutdown().await;
    });
    ready_rx.recv().await;

    // TCP server is on 127.0.0.2:SERVER_TCP_PORT (bound to the sd_unicast IP).
    let server_tcp_addr: SocketAddrV4 = format!("127.0.0.2:{SERVER_TCP_PORT}")
        .parse()
        .expect("server addr");
    // Raw client uses a fixed source (127.0.0.1:CLIENT_PORT).
    let client_addr: SocketAddrV4 = format!("127.0.0.1:{CLIENT_PORT}")
        .parse()
        .expect("client addr");

    // ── Connect helper ────────────────────────────────────────────────────────
    // Creates a socket2 socket with SO_REUSEADDR + SO_LINGER=0 (RST on drop),
    // performs a blocking connect from `client` to `server`, writes `request`
    // synchronously, then switches to non-blocking mode for tokio conversion.
    fn rst_connect_and_write(
        client: SocketAddrV4,
        server: SocketAddrV4,
        request: &[u8],
    ) -> std::io::Result<std::net::TcpStream> {
        let s = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
        s.set_reuse_address(true)?;
        s.set_linger(Some(Duration::ZERO))?; // drop() → RST, no TIME_WAIT
        s.set_nonblocking(false)?; // blocking for connect + write
        s.bind(&SocketAddr::V4(client).into())?;
        s.connect(&SocketAddr::V4(server).into())?;
        let mut stream: std::net::TcpStream = s.into();
        stream.write_all(request)?;
        stream.set_nonblocking(true)?; // non-blocking for tokio
        Ok(stream)
    }

    // ── Stress loop ───────────────────────────────────────────────────────────
    let mut lost = 0usize;

    for _ in 0..ITERATIONS {
        let (ca, sa) = (client_addr, server_tcp_addr);

        // Both RST and reconnect happen inside one spawn_blocking to minimise the
        // kernel-level gap between v_n's RST and v_{n+1}'s SYN.  A small gap
        // gives the server's epoll a chance to see both events in one batch,
        // making the accept-loop and handler-cleanup tasks race on separate workers.
        let std_v_next =
            tokio::task::spawn_blocking(move || -> std::io::Result<std::net::TcpStream> {
                // Connect v_n and immediately RST it (drop with SO_LINGER=0).
                let v_n = rst_connect_and_write(ca, sa, &[])?;
                drop(v_n); // → RST to server; no TIME_WAIT

                // Connect v_{n+1} from the same source port (TIME_WAIT bypassed).
                // Write the SOME/IP request synchronously before returning so the
                // server has bytes to process without an extra async round-trip.
                rst_connect_and_write(ca, sa, &SOMEIP_REQUEST)
            })
            .await
            .expect("spawn_blocking")
            .expect("connect");

        let mut v_next = tokio::net::TcpStream::from_std(std_v_next).expect("from_std");

        // Allow the server to:
        //   1. Accept v_{n+1} and register sender_{n+1}    (fast: accept loop)
        //   2. Process v_n's RST; handler_n removes addr   (may wipe sender_{n+1})
        //   3. Process v_{n+1}'s request; reply() routes through client_senders
        tokio::time::sleep(Duration::from_millis(30)).await;

        // v_{n+1} must receive the PONG.  With the bug, client_senders[addr] is
        // None after step 2 wipes it, so reply() discards the response silently.
        let mut buf = [0u8; 64];
        let n = tokio::time::timeout(Duration::from_millis(50), v_next.read(&mut buf))
            .await
            .unwrap_or(Ok(0)) // timeout  → 0 bytes
            .unwrap_or(0); // IO error → 0 bytes
        if n == 0 {
            lost += 1;
        }
    }

    assert_eq!(
        lost, 0,
        "Bug [3]: {lost}/{ITERATIONS} responses silently dropped after reconnect — \
         the old handler's blind client_senders.remove() wiped the new connection's sender"
    );

    done_tx.send(()).await.ok();
    server_handle.await.expect("server task");
}
