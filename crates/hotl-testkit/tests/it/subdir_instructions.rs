use hotl_engine::Outcome;
use hotl_provider::ScriptedProvider;
use hotl_testkit::Harness;
use hotl_types::{Item, SyntheticReason};
use serde_json::json;

use crate::engine_support::cfg;

#[hotl_test_macros::test]
async fn subdir_agents_md_injected_on_first_touch() {
    let mut h = Harness::new(vec![], cfg());
    let sub = h.dir().join("web");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join("AGENTS.md"), "web subproject rules").unwrap();
    std::fs::write(sub.join("page.txt"), "content").unwrap();
    let path = sub.join("page.txt");
    h.provider.push_script(ScriptedProvider::tool_call(
        "t1",
        "read",
        json!({"path": path.to_str().unwrap()}),
    ));
    h.provider
        .push_script(ScriptedProvider::text_reply("read it"));
    let outcome = h.prompt_and_wait("read the page").await;
    assert!(matches!(outcome, Outcome::Done { .. }));
    drop(h.provider.requests());
    let hint_items: Vec<_> = h
        .items()
        .into_iter()
        .filter(|i| {
            matches!(
                i,
                Item::User {
                    synthetic: Some(SyntheticReason::SubdirInstructions),
                    ..
                }
            )
        })
        .collect();
    assert_eq!(hint_items.len(), 1, "items: {:#?}", h.items());
    let Item::User { text, .. } = &hint_items[0] else {
        unreachable!()
    };
    assert!(text.contains("web subproject rules") && text.contains("trust=\"untrusted\""));
    // The second sample's request saw the hint.
    let requests = h.provider.requests();
    let flat = format!("{:?}", requests[1].items);
    assert!(flat.contains("web subproject rules"));
}
