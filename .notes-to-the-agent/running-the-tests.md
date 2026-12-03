Via `cargo nextest run`

Plain `cargo test --test compliance <filter>` can fail with a panic in
`tests/helpers.rs` `configure_tracing` ("Configure tracing") when a
`#[test_log::test]` test in the same process installed the global subscriber
first. nextest runs each test in its own process, so this does not occur there.

## Mutation test (CI "Mutation Test (diff)")

Reproduce locally with
`git diff origin/main...HEAD > /tmp/diff.patch && cargo mutants --in-diff /tmp/diff.patch`
(config in `.cargo/mutants.toml`). Keep the default `-j 1`: with `-j 3` the
parallel builds exceed the build timeout (3x baseline) and report TIMEOUT for
mutants that are actually caught.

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