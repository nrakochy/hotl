fn expected_workers() -> usize {
    match std::env::var("HOTL_TEST_WORKERS") {
        Ok(value) => value.parse::<usize>().unwrap().max(1),
        Err(_) => 1,
    }
}

#[hotl_test_macros::test]
async fn the_test_runtime_matches_hotl_test_workers() {
    let workers = tokio::runtime::Handle::current().metrics().num_workers();
    assert_eq!(workers, expected_workers());
}

#[test]
fn the_testkit_runtime_matches_hotl_test_workers() {
    let runtime = hotl_testkit::test_runtime();
    assert_eq!(runtime.metrics().num_workers(), expected_workers());
}
