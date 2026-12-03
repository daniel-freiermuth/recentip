// Test: the lint against the real `recentip::SomeIp` handle (path dev-dependency),
// so renaming or reshaping the handle fails this test instead of silencing the lint.

async fn dropped() -> Result<(), Box<dyn std::error::Error>> {
    let someip = recentip::configure()
        .sd_multicast_group("239.255.0.1".parse()?)
        .sd_unicast("127.0.0.1".parse()?)
        .start()
        .await?;
    let _ = &someip;
    Ok(())
}

async fn shut_down() -> Result<(), Box<dyn std::error::Error>> {
    let someip = recentip::configure()
        .sd_multicast_group("239.255.0.1".parse()?)
        .sd_unicast("127.0.0.1".parse()?)
        .start()
        .await?;
    someip.shutdown().await;
    Ok(())
}

fn main() {
    drop(dropped());
    drop(shut_down());
}
