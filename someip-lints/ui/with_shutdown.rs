// Test: creating a `recentip::SomeIp` runtime and calling shutdown() should NOT trigger a warning.

mod recentip {
    pub struct SomeIp;

    impl SomeIp {
        pub fn new() -> Self {
            SomeIp
        }

        pub fn shutdown(self) {}
    }
}

fn main() {
    let runtime = recentip::SomeIp::new();
    runtime.shutdown();
}
