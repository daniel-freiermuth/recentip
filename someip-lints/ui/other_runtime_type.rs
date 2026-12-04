// Test: unrelated types named `Runtime` (e.g. `tokio::runtime::Runtime`, which
// has no `shutdown()`) should NOT trigger a warning.

mod tokio {
    pub mod runtime {
        pub struct Runtime;

        impl Runtime {
            pub fn new() -> Self {
                Runtime
            }
        }
    }
}

fn main() {
    let runtime = tokio::runtime::Runtime::new();
    let _ = &runtime;
}
