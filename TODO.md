# TODO

This file tracks active work items organized by granularity. Completed tasks should be removed.

---

## Final Goal

**Production-Ready SOME/IP Implementation**: A fully spec-compliant RECENT/IP library with 100% requirement coverage, comprehensive test suite, and traceability matrix proving compliance.

---

## Epics

### 2. SOME/IP-TP Implementation
Transport Protocol for segmentation/reassembly of large messages. Currently **NOT implemented** - the 9 TP tests are empty stubs with only `covers!()` macros. The TP header parsing utilities exist, but actual segmentation/reassembly in runtime is missing.

### 3. Full Spec Compliance Testing
Comprehensive test coverage with traceability matrix documenting which requirements are tested and why untested ones are excluded. Currently 354/354 tests pass, 19 ignored.

### 4. Multi-Homed Host Support
True network isolation testing infrastructure needed:
- Two separate networks with different SD multicast groups
- Host with two network interfaces (one per network)
- Services with identical service+instance IDs on both networks
- Verify Runtime instances only discover services on their network
- Requires `SO_BINDTODEVICE` (Linux) or `IP_PKTINFO` (others)

### 5. Data Plane Bypass (Performance)
Currently all RPC traffic flows through the central event loop. For high-throughput scenarios, separate control plane from data plane:
- **Control plane (event loop)**: SD messages, commands, state mutations, periodic tasks
- **Data plane (direct)**: RPC requests/responses bypass event loop, dispatch directly to handlers

Benefits:
- Event loop handles ~100 SD msgs/sec instead of potentially thousands of RPC msgs/sec
- Lower latency for RPC (no channel hop through event loop)
- Better scalability for many concurrent services

Implementation approach:
- Server socket readers dispatch directly to service handler (already know `ServiceKey`)
- Client responses: use `Arc<DashMap>` for `pending_calls` lookup from reader task
- Events already have direct channels to subscription handles

---

## Tasks

### Implement SOME/IP-TP (Epic 2)
- [ ] Implement TP segmentation for outgoing messages exceeding MTU
- [ ] Implement TP reassembly for incoming segmented messages
- [ ] Integrate TP with runtime event loop
- [ ] Update 9 stub tests with real assertions
- [ ] Document TP configuration options

### Fix Failing Ignored Tests
| Test | Notes |
|------|-------|
| `subscribe_to_unknown_eventgroup_should_nack` | NACK for unknown eventgroups not sent |
| `udp_events_real_network` | Real network event delivery failing |

### Session Handling Edge Cases
- [ ] Add test for event session ID handling (`feat_req_someip_667`)
- [ ] Investigate `feat_req_someip_700` - do we support disabled session handling?
- [ ] Test: StopSubscribe session regression triggers reboot detection

---

## Next Steps

1. **Fix `subscribe_to_unknown_eventgroup_should_nack`** - Server should NACK subscriptions to non-offered eventgroups
2. **Fix `udp_events_real_network`** - Debug real network UDP event delivery
3. **Start TP segmentation** - Begin with outgoing message segmentation logic
4. **Create fast session wraparound test** - Mock-based test for 0xFFFF→1 wrap (current takes 256s)
5. **Test: StopSubscribe session regression triggers reboot detection** - complete coverage
6. **Add test for event session ID handling** - `feat_req_someip_667`
7. **Investigate `feat_req_someip_700`** - does the implementation support disabled session handling?

---

## Backlog

Items not yet scheduled:

- Confirm first GitHub CI run after the Node 24 action bump (checkout/upload-artifact/setup-python@v7) is green and still publishes `coverage-report`, `requirement-coverage`, `mutants-diff` artifacts
- Mutation job: a test hung by a mutant turns it into TIMEOUT even when another test already failed, because nextest's fail-fast waits for running tests. Evaluate running the mutation tests with `--max-fail 1:immediate` (e.g. a nextest profile used via `additional_cargo_test_args` in `.cargo/mutants.toml`); if the failing test reliably gets a test thread before hung ones occupy all of them, the `ConnectionReceiver::recv` `exclude_re` entry could go
- `build.rs` emits `rerun-if-changed=.git/HEAD`; in a git worktree `.git` is a file, the path never exists and cargo reruns the build script and recompiles `recentip` on every invocation (also makes local `cargo mutants --timeout 60` report TIMEOUT). Resolve the real HEAD path (e.g. `git rev-parse --git-path HEAD`) or drop the line
- Investigate: a dedicated UDP subscription socket reused by another service (`find_reusable_subscription_endpoint`) forwards every notification to the socket owner's `events_tx` without checking `service_id` — the reusing service's subscription may never receive its events
- Dedicated UDP subscription sockets do not filter by `service_id` either: after any StopSubscribe (Unsubscribe, abandoned/NACKed/expired cleanup) a port rebound right away can still receive the old service's notifications that were in flight before the server processed the StopSubscribe. Filter notifications by the owning subscription's service (and instance) in `spawn_udp_subscription_socket`
- `handle_subscribe_nack` (`src/runtime/sd.rs`) ends with `subs.retain(|s| s.eventgroup_id != entry.eventgroup_id)`: a NACK for one subscription of an eventgroup also removes other, already ACKed subscriptions of that eventgroup, without StopSubscribe. Restrict it to the NACKed subscription ids
- A subscribe future cancelled before its ACK leaves its `ClientSubscription` entries (closed `events_tx`) in `state.subscriptions` until the next UDP subscribe (`unsubscribe_abandoned_udp_subscriptions` in `handle_subscribe_udp`); TCP entries are never cleaned up. Until then the service counts as "already subscribed" and offer-triggered renewals keep re-subscribing. Clean them up promptly (ACK handler / renewal path) for both transports
- Server-side StopOffer does not forget the service's subscribers (violates `feat_req_someipsd_830`): after drop + re-offer, the client's new Subscribe from the same endpoint is logged as "Renewed subscription" and no `ServiceEvent::Subscribe` reaches the new offering (seen in `udp_resubscribe_on_fixed_port_after_stop_offer_receives_events`). Worse, the re-offered service notifies the stale subscriber port, which the client freed per `feat_req_someipsd_831` and may have bound for another subscription. Delete `server_subscribers` of the service on StopOffer
- **Server-side static binding API** - Add `runtime.bind()` for server-side services without SD (parallel to client-side `OfferedService::new()`)
- Multi-homed host testing infrastructure (Vagrant/Docker/netns options)
- Port rotation tests
- Configuration validation tests
- vsomeip interoperability testing
- Conditional subscription acceptance (application-controlled ACK/NACK)
- **TCP receive-buffer bound** - `next_tcp_frame` (`src/tcp.rs`) waits indefinitely for a frame whose Length field is huge (up to `u32::MAX`); a peer can grow a per-connection `BytesMut` without limit. Needs a decided max message size (config option, interplay with SOME/IP-TP) before rejecting oversized frames
- **TCP handlers keep reading after `msg_tx` closes** - in `handle_client_tcp_connection` / `handle_tcp_connection`, a failed `msg_tx.send` only breaks the framing loop, not the connection loop, despite logging "stopping"
- TTL expiry vs reboot-triggered cancellation test
- FindService → OfferService session continuity test
- TCP eventgroup isolation when an RPC connection exists first: every subsequent TCP subscription to that server reuses the RPC connection (conn_key 0), so events of different eventgroups of the same service are delivered to all of those subscribers (subscribe-first order keeps per-eventgroup connections)
- `handle_unsubscribe`: `port_still_in_use` compares ports across transports; a UDP sub and a TCP sub of the same service on the same port number keep the UDP endpoint registration alive after the UDP sub is dropped. Filter by transport.
- SD send path has no datagram-size check: a clustered SD message (e.g. many initial offers in one flush, `src/runtime/event_loop.rs`) may exceed the UDP payload/MTU. Option-index overflow (>256 options) is already handled by splitting in `cluster_sd_actions`
- Sort out hardcoded timings
  - Set turmoils max_message_latency for all tests
  - Offer distance timing
  - SD unicast clustering timing
  - SD message slowdown in tests
  - Offer timing test (proptest and basic test)
  - Unsub timing test
- QNX follow-ups (see `.notes-to-the-agent/qnx.md`):
  - Add `*_qnx710_iosock` targets to `qnx-check` once socket2/libc/tokio compile for them
  - Add QNX SDP 8.0 (`aarch64-unknown-qnx`) to `qnx-check` once mio/socket2 support `target_os = "qnx"`
  - TCP keepalive `interval`/`retries` are ignored on QNX 7.x (socket2 only sets the idle time there)
  - Keep the `QNX_TOOLCHAIN` nightly pin in CI moving (currently same date as `someip-lints/rust-toolchain`)
- `cargo test` (shared test process) fails ~26 tests at `tests/helpers.rs:248` `.expect("Configure tracing")` — global tracing subscriber init races between tests; `cargo nextest run` (process-per-test) is unaffected. Make init idempotent (`try_init`/`Once`)
- Backpressure on shared/TCP event paths: `handle_incoming_notification` (`src/runtime/client.rs`, `let _ = sub.events_tx.try_send(..)` and static listeners) drops events on a full channel without any log; align with the dedicated UDP socket path (warn on drop, rate-limited)
- `tests/api_tests.rs` host-only turmoil sims (`sim.run()` returns before any node runs; asserting node must be `sim.client`): `test_event_subscription`, `test_runtime_creation`, `test_find_service`, `test_offer_service`, `test_service_discovery_offer_find`, `test_multiple_services`, `test_specific_instance_id`, `test_offering_handle_drop`, `test_method_call_rpc`
- Reboot-detection tests in `tests/compliance/server_behavior/sd_session.rs` (`detect_peer_reboot_flag_transition_0_to_1`, `detect_peer_reboot_session_regression`, `detect_peer_reboot_session_regression_multi_peer`) now run but keep their expiry assertions commented out ("until feat_req_someipsd_871 is implemented"); enable them and fix whatever they expose
- `tests/compliance/sd_pubsub.rs` WIP block (`/* WIP: To be reviewed */`, lines 1004–1603) is never compiled; its runtime starts (:1289, :1303) predate `crate::helpers::turmoil_builder` and lack `.sd_multicast_group`, and the `"server"` host at :1289 looks up `"client"`. On revival, switch both to `turmoil_builder(<own host>)`
- `real_network::*` compliance tests share fixed localhost ports and fail when run in parallel (12 failures with default threads, all pass with `--test-threads=1`); serialize them
- Flaky (8/300 stress iterations on the stalled-peer branch, 10/300 on main `db99e87`): `tcp_binding::server_detects_client_reboot_clears_subscriptions_port_reuse` — turmoil can deliver the wire client's post-reboot SD Subscribes (session 1, then 2) out of order; the server sees session 2 → 1, detects a reboot after the fresh connections exist and closes SERVICE3's new TCP connection ("SERVICE3 TCP connection closed unexpectedly!"). When it hits the unmutated baseline of CI's "Mutation Test (diff)", the job fails before testing any mutant. Fix ordering in the test (await SERVICE2's ACK before subscribing SERVICE3, or one SD message with both entries)
- `OfferedService::drop` (`StopFind`, `src/handles/client/proxy.rs`) and `ServiceOffering::drop` (`StopOffer`, `src/handles/server/offering.rs`) still `try_send` on the bounded 64-slot command channel and only log on `Full`; on a current-thread runtime, dropping more than 64 handles at once loses the command (a lost `StopOffer` keeps the service offered). `Subscription::drop` was moved to the unbounded `unsubscribe_tx` channel for the same reason
- Dropping a `ServiceOffering` and re-offering at once on the same fixed `tcp_port` fails with `AddrInUse` about every other time (measured 100/200 on real sockets): `StopOffer` only drops the sender of the TCP server task, which releases the listener later. Do for TCP what `reclaim_udp_rpc_socket` (`src/runtime/server.rs`) does for UDP: take over a listener that a pending response keeps open, or await its task; check whether pending responses keep the TCP listener open as they do the UDP socket
- `ConnectionSender` (`src/tcp.rs`) waits up to `STALLED_CONNECTION_TIMEOUT` (1 s) without progress once per stall of a TCP peer before dropping its notifications/requests; K peers stalling at once delay every connection on a server port (and, once the 100-slot send queue is full, the event loop) by about K seconds. A peer that reads slowly but steadily still holds up the server port's routing task as long as its queue stays full (lossless backpressure, as before); a per-connection overflow policy for slow readers would need a decision on how much to buffer
- Stall-detection granularity: `TcpStream::limit_unsent_data` (`TCP_NOTSENT_LOWAT` 128 KiB) only exists on Linux/Android; on QNX and other targets a slow but steady TCP reader is detected by the kernel's own send-buffer wakeup step and can be counted as stalled while reading. Check what QNX io-sock offers (and whether `SO_SNDBUF` limits would be acceptable there); the 64 KiB/s bound on Linux is also a fixed choice
- The library has no call timeout: a TCP response never sent by a server (or a UDP response lost) leaves `proxy.call()` waiting forever. TCP requests that cannot be sent now fail their call (`client::fail_unsent_call`); UDP send failures still only log
- After a TCP connection to a subscriber closes (reboot-triggered close, peer FIN/RST), nothing re-establishes the subscription: the client does not resubscribe, and the server accepts offer-triggered renewals for the old endpoint without checking that a TCP connection exists (`src/runtime/sd.rs` renew path), so the subscription never expires, never gets an event again, and every notify logs `No TCP connection for peer` (`src/tcp.rs`) at warn level. Spec path: NACK such a Subscribe, client restarts the TCP connection on NACK (feat_req_someipsd_869)

---

## Test Status Summary

| Category | Status |
|----------|--------|
| **Total tests** | 603 (incl. flaky `server_detects_client_reboot_clears_subscriptions_port_reuse`), 11 skipped (nextest) |
| **Ignored (stubs)** | 9 TP tests, needs implementation |
| **Ignored (design choice)** | 1 test (`subscribe_to_unknown_eventgroup_should_nack`) |
| **Ignored (network)** | 1 test (`udp_events_real_network`) |

---

## Notes

- Session ID & Reboot Flag compliance is **complete** - all core detection working
- Subscribe clustering implemented with 50ms batching window
- `turmoil` feature is opt-in (`default = []`): run the simulation suites with `cargo nextest run --features turmoil`; CI's `no-default-features` job guards the production build
- Reboot detection uses threshold of 100 to tolerate out-of-order delivery
- **Session zero rejection** implemented (`sd_session_zero_rejected` passing)
- **Server-side client reboot detection** implemented (server expires subscriptions on client reboot/session regression)
- **8 previously-ignored tests** now passing: `sd_session_zero_rejected`, `server_expires_subscriptions_on_client_reboot`, `server_expires_subscriptions_on_client_session_regression`, `normal_session_wraparound_does_not_trigger_reboot`, `multicast_session_wraparound_does_not_affect_subscriptions`, `client_tracks_session_ids_per_server_independently`, `client_tracks_reboot_flags_per_server_independently`, `server_detects_client_reboot_clears_subscriptions_port_reuse`
