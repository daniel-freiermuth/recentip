// Test: creating a `recentip::SomeIp` runtime without calling shutdown() should trigger a warning.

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
    let _ = &runtime;
}
