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

### 6. IPv6 SD Options (spec Release 26-11_v12)
Release 26-11_v12 made 27 IPv6 SD-option items normative (IPv6 Endpoint 0x06, IPv6 Multicast 0x16, IPv6 SD Endpoint 0x26). The stack is IPv4-only end to end (`SdOption`, `net` traits, config, runtime state). Plan, affected APIs and alternatives (incl. documented non-goal): `docs/MODERNIZATION-ipv6-sd-options.md`. Needs a scope decision; full migration is a breaking 0.5 release.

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

### Validated newtypes in runtime state keys
- [ ] `ServiceKey`/`SubscriberKey`/`PendingSubscriptionKey`/`MultiEventgroupSubscriptionKey`/`CallKey` (src/runtime/state.rs) store raw `u16`; SD builders take `ServiceKey`/`wire::ServiceInstanceIds` (named raw fields), so validation is not carried past the API edge
- [ ] Decide first: what happens to inbound SD entries carrying IDs the validated newtypes reject (service 0x0000/0xFFFF, eventgroup 0x0000/0xFFFF, instance 0x0000) — drop, NACK, or keep a raw wire type

### TCP Connection Lifetime (`feat_req_someip_678` / `_679`)
- [ ] Decide whether dropping the last TCP subscription closes its dedicated pooled connection (`client::handle_unsubscribe` never touches `TcpConnectionPool`; the connection and its reader task stay open until StopOffer, peer reboot or shutdown, and the slot's next subscriber reuses it). Closing on drop was tried: `drop(sub); subscribe(same fixed TCP port)` then fails 5/5 with `AddrNotAvailable` on loopback (old 4-tuple still in FIN_WAIT until the server closes), BSD-derived stacks (QNX) may hold the 4-tuple in TIME_WAIT for 2*MSL, and `subscribe_tcp_reuses_endpoint_port_after_resubscribe` documents the reuse as desired. Options: graceful close + await the peer's FIN before reconnecting from the same port, deferred close that a same-port re-subscribe can revive, or accept the failure
- [ ] `sd::handle_subscribe_nack` removes `ClientSubscription`s but leaves their dedicated TCP connection open, like a drop
- [ ] Unused subscription connections accumulate until StopOffer/reboot/shutdown: a fixed-port Subscribe never takes over a slot whose connection is bound to another port (it may still carry method calls), so each distinct fixed port dropped and re-subscribed from leaves one open connection (in turmoil every fixed-port Subscribe opens a new one, as the port is ignored). Resolve together with the close-on-drop decision above

### IPv6 SD Options (Epic 6)
- [ ] Decide: full IPv6 migration vs. documented non-goal (`not_tested!` for the 27 IDs)
- [ ] Step 1: parse/serialize `SdOption` IPv6 Endpoint/Multicast/SD Endpoint (+ IPv4 SD Endpoint 0x24), round-trip + proptests
- [ ] Step 2: `net` traits to `SocketAddr`, v6 multicast join; re-run QNX check
- [ ] Step 3: config/public handles to `IpAddr`/`SocketAddr`
- [ ] Step 4: runtime state and SD logic per family; step 5: turmoil `IpVersion::V6` test runs

---

## Next Steps

1. **Decide IPv6 scope (Epic 6)** - full migration or documented non-goal; then implement `SdOption` IPv6 parsing (step 1)
2. **Fix `subscribe_to_unknown_eventgroup_should_nack`** - Server should NACK subscriptions to non-offered eventgroups
3. **Fix `udp_events_real_network`** - Debug real network UDP event delivery
4. **Start TP segmentation** - Begin with outgoing message segmentation logic
5. **Create fast session wraparound test** - Mock-based test for 0xFFFF→1 wrap (current takes 256s)
6. **Test: StopSubscribe session regression triggers reboot detection** - complete coverage
7. **Add test for event session ID handling** - `feat_req_someip_667`
8. **Investigate `feat_req_someip_700`** - does the implementation support disabled session handling?
9. **Decide TCP connection lifetime on subscription drop** - `feat_req_someip_678` vs. same-fixed-port re-subscribe (see Tasks)

---

## Backlog

Items not yet scheduled:

- Next release must be a minor bump (0.5.0): public `Error` variants `ServiceUnavailable`, `NotSubscribed`, `ChannelFull` were removed (never constructed); downstream matches naming them stop compiling
- Confirm first GitHub CI run after the Node 24 action bump (checkout/upload-artifact/setup-python@v7) is green and still publishes `coverage-report`, `requirement-coverage`, `mutants-diff` artifacts
- Mutation job: cargo-mutants now runs nextest with the `mutants` profile (`.config/nextest.toml`: hung tests terminated after 2 × 20 s, run stops at the first failure), so a mutant that hangs tests counts as caught. Check with `cargo mutants` whether the `ConnectionReceiver::recv` `exclude_re` entry in `.cargo/mutants.toml` (its comment still assumes nextest waits for running tests) can go
- `build.rs` emits `rerun-if-changed=.git/HEAD`; in a git worktree `.git` is a file, the path never exists and cargo reruns the build script and recompiles `recentip` on every invocation (also makes local `cargo mutants --timeout 60` report TIMEOUT). Resolve the real HEAD path (e.g. `git rev-parse --git-path HEAD`) or drop the line
- `handle_subscribe_nack` (`src/runtime/sd.rs`) ends with `subs.retain(|s| s.eventgroup_id != entry.eventgroup_id)`: a NACK for one subscription of an eventgroup also removes other, already ACKed subscriptions of that eventgroup, without StopSubscribe. Restrict it to the NACKed subscription ids
- A subscribe future cancelled before its ACK leaves its `ClientSubscription` entries (closed `events_tx`) in `state.subscriptions` until the next UDP subscribe (`unsubscribe_abandoned_udp_subscriptions` in `handle_subscribe_udp`); TCP entries are never cleaned up. Until then the service counts as "already subscribed" and offer-triggered renewals keep re-subscribing. Clean them up promptly (ACK handler / renewal path) for both transports
- Server-side StopOffer does not forget the service's subscribers (violates `feat_req_someipsd_830`): after drop + re-offer, the client's new Subscribe from the same endpoint is logged as "Renewed subscription" and no `ServiceEvent::Subscribe` reaches the new offering (seen in `udp_resubscribe_on_fixed_port_after_stop_offer_receives_events`). Worse, the re-offered service notifies the stale subscriber port, which the client freed per `feat_req_someipsd_831` and may have bound for another subscription. Delete `server_subscribers` of the service on StopOffer
- `expire_client_subscriptions_to_rebooted_peer` (`src/runtime/event_loop.rs`) never removes anything: `handle_peer_reboot` calls it after `expire_services_from_rebooted_peer`, which already removed every subscription it would select (same SD-source-IP and pending-ACK predicate), so replacing its body with `()` survives the full suite (cargo-mutants). Delete it, or merge it into `expire_services_from_rebooted_peer`; if it ever removes subscriptions, it must call `prune_udp_subscription_routes` afterwards
- **Server-side static binding API** - Add `runtime.bind()` for server-side services without SD (parallel to client-side `OfferedService::new()`)
- Multi-homed host testing infrastructure (Vagrant/Docker/netns options)
- Port rotation tests
- Configuration validation tests
- vsomeip interoperability testing
- Conditional subscription acceptance (application-controlled ACK/NACK)
- **Configurable TCP max message size** - TCP messages are capped at the fixed `MAX_TCP_MESSAGE_SIZE` of 10 MiB (vsomeip's default) in both directions (`src/tcp.rs`): `next_tcp_frame` closes the connection on a larger Length; on send, `Proxy::call`/`fire_and_forget` fail, oversized events are dropped and oversized replies become `E_NOT_OK`. Expose it as a `SomeIpBuilder` option for deployments that send larger messages over TCP
- **TCP handlers keep reading after `msg_tx` closes** - in `handle_client_tcp_connection` / `handle_tcp_connection`, a failed `msg_tx.send` only breaks the framing loop, not the connection loop, despite logging "stopping"
- **Pending calls outlive their TCP connection** - when a TCP connection closes (`TcpConnectionPool::handle_cleanup`, `src/tcp.rs`), `pending_calls` (`src/runtime/client.rs`) for it are never failed and `Proxy::call` has no timeout, so the caller waits forever
- TTL expiry vs reboot-triggered cancellation test
- FindService → OfferService session continuity test
- `handle_unsubscribe`: `port_still_in_use` compares ports across transports; a UDP sub and a TCP sub of the same service on the same port number keep the UDP endpoint registration alive after the UDP sub is dropped. Filter by transport.
- `send_stop_offers` (`src/runtime/event_loop.rs`) puts one StopOffer entry per offered service into a single SD message without going through `cluster_sd_actions`: 12 + 16 * N bytes exceeds the 1400-byte UDP payload limit at N = 87 services. Split it like `cluster_sd_actions` does (which now honours the limit); `execute_action` also sends SD messages without a size check
- Back-to-back multicast SD datagrams (a clustered burst split at the 1400-byte payload limit) that arrive reordered trigger "session regression with reboot flag" reboot detection on the receiver (`src/runtime/state.rs` `check_and_update`), which expires the sender's services. Seen in turmoil with random latency (`monitor_sd_survives_full_channel` now pins latency to 0); decide whether to tolerate small regressions within a short window
- SD timing domain types: `SomeIpBuilder`/`RuntimeConfig` still carry TTLs as `u32` seconds and `cyclic_offer_delay` as `u64` ms (validated in `validate_sd_timing`, `src/builder.rs`). Introduce a 24-bit `SdTtl` newtype (fallible ctor, `SdTtl::INFINITE`) / `Duration`, and type `wire::SdEntry::ttl` (currently public `u32`, masked to 24 bits in `serialize`)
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
- `tests/api_tests.rs` host-only turmoil sims (`sim.run()` returns before any node runs; asserting node must be `sim.client`): `test_event_subscription`, `test_runtime_creation`, `test_find_service`, `test_offer_service`, `test_service_discovery_offer_find`, `test_multiple_services`, `test_specific_instance_id`, `test_offering_handle_drop`, `test_method_call_rpc`
- Reboot-detection tests in `tests/compliance/server_behavior/sd_session.rs` (`detect_peer_reboot_flag_transition_0_to_1`, `detect_peer_reboot_session_regression`, `detect_peer_reboot_session_regression_multi_peer`) now run but keep their expiry assertions commented out ("until feat_req_someipsd_871 is implemented"); enable them and fix whatever they expose
- `tests/compliance/sd_pubsub.rs` WIP block (`/* WIP: To be reviewed */`, lines 1004–1603) is never compiled; its runtime starts (:1289, :1303) predate `crate::helpers::turmoil_builder` and lack `.sd_multicast_group`, and the `"server"` host at :1289 looks up `"client"`. On revival, switch both to `turmoil_builder(<own host>)`
- `real_network::*` compliance tests share fixed localhost ports and fail when run in parallel (12 failures with default threads, all pass with `--test-threads=1`); serialize them
- Flaky (8/300 stress iterations on the stalled-peer branch, 10/300 on main `db99e87`): `tcp_binding::server_detects_client_reboot_clears_subscriptions_port_reuse` — turmoil can deliver the wire client's post-reboot SD Subscribes (session 1, then 2) out of order; the server sees session 2 → 1, detects a reboot after the fresh connections exist and closes SERVICE3's new TCP connection ("SERVICE3 TCP connection closed unexpectedly!"). When it hits the unmutated baseline of CI's "Mutation Test (diff)", the job fails before testing any mutant. Fix ordering in the test (await SERVICE2's ACK before subscribing SERVICE3, or one SD message with both entries)
- Dropping a `ServiceOffering` and re-offering at once on the same fixed `tcp_port` fails with `AddrInUse` about every other time (measured 100/200 on real sockets): `StopOffer` only drops the sender of the TCP server task, which releases the listener later. Do for TCP what `reclaim_udp_rpc_socket` (`src/runtime/server.rs`) does for UDP: take over a listener that a pending response keeps open, or await its task; check whether pending responses keep the TCP listener open as they do the UDP socket
- `ConnectionSender` (`src/tcp.rs`) waits up to `STALLED_CONNECTION_TIMEOUT` (1 s) without progress once per stall of a TCP peer before dropping its notifications/requests; K peers stalling at once delay every connection on a server port (and, once the 100-slot send queue is full, the event loop) by about K seconds. A peer that reads slowly but steadily still holds up the server port's routing task as long as its queue stays full (lossless backpressure, as before); a per-connection overflow policy for slow readers would need a decision on how much to buffer
- Stall-detection granularity: `TcpStream::limit_unsent_data` (`TCP_NOTSENT_LOWAT` 128 KiB) only exists on Linux/Android; on QNX and other targets a slow but steady TCP reader is detected by the kernel's own send-buffer wakeup step and can be counted as stalled while reading. Check what QNX io-sock offers (and whether `SO_SNDBUF` limits would be acceptable there); the 64 KiB/s bound on Linux is also a fixed choice
- The library has no call timeout: a TCP response never sent by a server (or a UDP response lost) leaves `proxy.call()` waiting forever. TCP requests that cannot be sent now fail their call (`client::fail_unsent_call`); UDP send failures still only log
- After a TCP connection to a subscriber closes (reboot-triggered close, peer FIN/RST), nothing re-establishes the subscription: the client does not resubscribe, and the server accepts offer-triggered renewals for the old endpoint without checking that a TCP connection exists (`src/runtime/sd.rs` renew path), so the subscription never expires, never gets an event again, and every notify logs `No TCP connection for peer` (`src/tcp.rs`) at warn level. Spec path: NACK such a Subscribe, client restarts the TCP connection on NACK (feat_req_someipsd_869)
- Two concurrent `find()` calls with the same criteria: `handle_find` (`src/runtime/client.rs`) inserts into `find_requests` keyed by the search key, so the second insert drops the first request's `notify` sender and the first `find()` returns `NotAvailable`. Keep a list of waiters per key and notify all of them
- `runtime_shutdown_required` lint (`someip-lints/src/lib.rs`): `visit_local` never walks the `let` initializer, so a `.shutdown()` inside one (e.g. `let _ = runtime.shutdown();`) is not seen and the binding is reported
- Confirm the first `custom-lints` CI run (GitHub + GitLab) is green. When moving the `someip-lints/rust-toolchain` nightly pin or `dylint_linting`, bump `DYLINT_VERSION` (cargo-dylint/dylint-link) in both CI files with it. The `ensure_toolchain_library` workaround in `someip-lints/src/lib.rs` is only needed with an old dylint-link (6.0.4 lacks the `build/<pkg>/<hash>/out` handling that 6.4.0 and 6.7.0 have); CI installs 6.7.0, so it can go once contributors upgrade
- `sd::handle_offer` (`src/runtime/sd.rs`) still records OfferService entries carrying reserved instance 0xFFFF / major 0xFF in `state.discovered`; since `ServiceKey::matches` is one-sided they no longer satisfy specific finds, but a wildcard `find()` still returns a proxy for instance 0xFFFF. Ignore such offers at ingress (and reject `runtime.offer(svc, InstanceId::Any)` server-side)
- CI follow-ups:
  - `mutation-full.yml` shard count (16) is sized from local timings; check the first weekly run's per-shard durations against `timeout-minutes: 350` and adjust
  - The `docs` job builds with `--features turmoil` like docs.rs. Without it (`default = []`), rustdoc reports broken links to `start_turmoil` at `src/builder.rs:71` and `:510`; gate those links on the feature (`#[cfg_attr(feature = "turmoil", doc = ...)]`) or leave `cargo doc` without the feature unsupported
- Requirement-citation audit: SD header tests (`sd_offer_wire_format`, `sd_offer_discovery_works`, `service_discovery_finds_offered_service`) cite `feat_req_someipsd_141` (IPv4 Endpoint Option figure) for "Service ID 0xFFFF" and `feat_req_someipsd_144` (Configuration Option figure) for Client ID / versions; both belong to `feat_req_someipsd_26`. Same pattern (pre-open-spec numbering) likely elsewhere
- IPv4 SD Endpoint Option (0x24) is not modelled in `SdOption` either; fold into Epic 6 step 1
- `tools/extract_requirements.py` truncates requirement text to 500 chars; e.g. `feat_req_someipsd_210` loses its "shall allow receiving unsorted entries" sentence in the traceability report

---

## Test Status Summary

| Category | Status |
|----------|--------|
| **Total tests** | 693 (incl. flaky `server_detects_client_reboot_clears_subscriptions_port_reuse`), 11 skipped (nextest) |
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
