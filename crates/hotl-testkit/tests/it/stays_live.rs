use std::time::Duration;

use hotl_testkit::stays_live;

#[test]
#[allow(clippy::disallowed_methods)]
fn stays_live_reports_a_blocking_future() {
    let gap = stays_live(async {
        std::thread::sleep(Duration::from_millis(300));
    });
    assert!(gap >= Duration::from_millis(250), "{gap:?}");
}

#[test]
fn stays_live_passes_an_async_future() {
    let gap = stays_live(async {
        tokio::time::sleep(Duration::from_millis(300)).await;
    });
    assert!(gap < Duration::from_millis(100), "{gap:?}");
}
