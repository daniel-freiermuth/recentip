Via `cargo nextest run --features turmoil` (`turmoil` is opt-in; without it the
compliance/API simulation suites are silently skipped).

Plain `cargo test --features turmoil --test compliance <filter>` can fail with a panic in
`tests/helpers.rs` `configure_tracing` ("Configure tracing") when a
`#[test_log::test]` test in the same process installed the global subscriber
first. nextest runs each test in its own process, so this does not occur there.

## Mutation test (CI "Mutation Test (diff)")

Reproduce locally with
`git diff origin/main...HEAD > /tmp/diff.patch && cargo mutants --in-diff /tmp/diff.patch`
(config in `.cargo/mutants.toml`). Keep the default `-j 1`: with `-j 3` the
parallel builds exceed the build timeout (3x baseline) and report TIMEOUT for
mutants that are actually caught.

In a git worktree `.git` is a file, so `build.rs`'s
`rerun-if-changed=.git/HEAD` names a missing path and cargo reruns the build
script, recompiling `recentip`, on every invocation. cargo-mutants' test
phase then starts with a ~1 min recompile, and `--timeout 60` (CI's value)
reports TIMEOUT for mutants that are caught. Locally use a larger
`--timeout` (and `--baseline skip` if the baseline hits a flake), then read
the nextest `Summary [..s]` line in `mutants.out/log/<mutant>.log`: that
run time is what must stay well below 60 s.

The event loop's `tokio::select!` is unbiased (random start branch, ~13
branches). A test for an ordering between two ready branches with only one
queued item detects a lost ordering in only ~1 of 13 runs, so cargo-mutants
reports such mutants as MISSED. Queue many items (e.g. a 200-eventgroup
`Subscription`) so that losing the ordering fails every run.

A real-socket check "port is free once `shutdown().await` returned" on a
multi-thread runtime races the workers: they close the socket in parallel, so a
mutant that drops the wait (`close_udp_rpc_sockets` → `()`) failed 5 of 9 local
runs and passed in CI. Catch such mutants with a unit test that keeps the
resource alive until the function under test releases it and checks
synchronously on a current-thread runtime
(`close_udp_rpc_sockets_releases_offered_port_before_returning`).

TIMEOUT fails the job like MISSED. nextest's fail-fast waits for tests that
are already running (`--max-fail 1:wait` is the default), so one test that a
mutant hangs turns the mutant into TIMEOUT even if another test failed at
once. Give every test that can wait on the mutated path an overall bound
(e.g. bound a whole flood, not each send), and keep it well below the
mutation test timeout (`minimum_test_timeout` = 60 s, measured for the whole
nextest run): a test that only fails at its own 60 s bound is reported as
TIMEOUT. A reader waiting for a last message that a mutant may drop should
stop once nothing arrived for a few seconds, see
`tcp::tests::slow_steady_reader_receives_every_notification`.
A mutant that makes a task spin
without awaiting anything (an async fn replaced by an immediately ready
value inside a `select!` loop) blocks every runtime it runs on, turmoil
included; it can only be excluded (`exclude_re` in `.cargo/mutants.toml`).

A search loop with no bound and no await (`while claimed(slot) { slot += 1 }`)
turns every mutant that makes the condition always true (`-> true`,
`&&`→`||`, `==`→`!=` in the predicate) or stops the counter (`+=`→`*=`) into
TIMEOUT: the test spins forever. Bound such searches by the data instead, e.g.
the smallest free slot among `1..=n + 1` for `n` claimed slots
(`runtime::state::smallest_free_tcp_slot`); its mutants then return a wrong
slot that the unit tests catch.

Conditions that only decide whether to log are MISSED unless a test counts
the events: install a `tracing_subscriber::Layer` that counts WARN events
with `tracing::subscriber::set_default` inside a current-thread (e.g.
`start_paused`) test, see
`tcp::tests::stalled_peer_is_reported_once_and_dropped_without_waiting`.
Constants written as `a * b` get `+`/`/` mutants that only change tuning;
write powers of two as shifts (`1 << 20`), whose only mutant is 0.

If `/tmp` is full (shared tmpfs), commit first and run with `--in-place`
(as CI does); `CARGO_TARGET_DIR` points outside the worktree, so write the
diff into a gitignored `mutants.out*/` directory.

## Stalled TCP peer (send backpressure)

turmoil TCP streams have no send-buffer backpressure: `write_all` always
completes, so a peer that stops reading cannot be simulated there. Use real
tokio sockets on loopback instead: a `tokio::net::TcpSocket` with
`set_recv_buffer_size(4096)` that never reads (see
`tcp::tests::stalled_peer_does_not_block_other_connections`). Linux loopback
still buffers ~2.8 MB (47 messages of 60 KB) before the server's `write_all`
blocks. End to end, a library client on its own current-thread runtime in a
`std::thread` that blocks the thread after subscribing over TCP is a stalled
subscriber.

## someip-lints

`cd someip-lints && cargo test` runs the dylint UI tests (`ui/*.rs`) and
`examples/real_someip.rs` against the real `recentip` (path dev-dependency; nightly
from `someip-lints/rust-toolchain`). If `/tmp` is full, set `TMPDIR` to a dir
on a disk with space (cc/rustc write temp files there).

`cargo-dylint` is not installed, but the driver is
(`~/.dylint_drivers/<toolchain>-x86_64-unknown-linux-gnu/dylint-driver`, where
`<toolchain>` is the channel in `someip-lints/rust-toolchain`). To run the lint
on real code: copy `$CARGO_TARGET_DIR/debug/libsomeip_lints.so` to
`<dir>/libsomeip_lints@<toolchain>-x86_64-unknown-linux-gnu.so`, then
`RUSTUP_TOOLCHAIN=<toolchain> CARGO_TARGET_DIR=<separate dir>
RUSTC_WORKSPACE_WRAPPER=~/.dylint_drivers/<toolchain>-x86_64-unknown-linux-gnu/dylint-driver
DYLINT_LIBS='["<dir>/libsomeip_lints@...so"]' cargo check --examples`.
Use a separate target dir: the wrapper changes rustc fingerprints.
