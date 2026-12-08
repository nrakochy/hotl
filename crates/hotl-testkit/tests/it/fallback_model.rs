use hotl_engine::{EngineConfig, Outcome};
use hotl_provider::{ProviderError, ScriptedProvider};
use hotl_testkit::Harness;

use crate::engine_support::cfg;

#[hotl_test_macros::test]
async fn fallback_model_on_availability_error() {
    let mut h = Harness::new(
        vec![
            vec![Err(ProviderError::Transport("connection reset".into()))],
            ScriptedProvider::text_reply("served by fallback"),
        ],
        EngineConfig {
            fallback_models: vec!["backup-model".into()],
            ..cfg()
        },
    );
    let outcome = h.prompt_and_wait("hi").await;
    assert_eq!(
        outcome,
        Outcome::Done {
            text: "served by fallback".into()
        }
    );
    assert!(h
        .seen
        .iter()
        .any(|e| e.contains("FallbackModel(backup-model)")));
    let reqs = h.provider.requests();
    assert_eq!(reqs[1].model, "backup-model");
}

#[hotl_test_macros::test]
async fn auth_error_does_not_fall_back() {
    let mut h = Harness::new(
        vec![vec![Err(ProviderError::Auth {
            status: Some(401),
            message: "bad key".into(),
            request_id: None,
        })]],
        EngineConfig {
            fallback_models: vec!["backup".into()],
            ..cfg()
        },
    );
    let outcome = h.prompt_and_wait("hi").await;
    assert!(matches!(outcome, Outcome::Error { .. }));
    assert!(!h.seen.iter().any(|e| e.contains("FallbackModel")));
}
