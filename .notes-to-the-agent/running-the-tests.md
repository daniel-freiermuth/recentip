Via `cargo nextest run --features turmoil` (`turmoil` is opt-in; without it the
compliance/API simulation suites are silently skipped).

Plain `cargo test --features turmoil --test compliance <filter>` can fail with a panic in
`tests/helpers.rs` `configure_tracing` ("Configure tracing") when a
`#[test_log::test]` test in the same process installed the global subscriber
first. nextest runs each test in its own process, so this does not occur there.