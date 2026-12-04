// edition:2021

// Test: the `self` binding that async-fn lowering creates inside
// `SomeIp::shutdown(self)` itself should NOT trigger a warning.

mod recentip {
    pub struct SomeIp;

    impl SomeIp {
        pub fn new() -> Self {
            SomeIp
        }

        pub async fn shutdown(self) {}
    }
}

fn main() {
    let runtime = recentip::SomeIp::new();
    drop(runtime.shutdown());
}
