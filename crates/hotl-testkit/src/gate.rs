use std::sync::Arc;
use std::time::Duration;

use futures_util::stream::BoxStream;
use futures_util::StreamExt;
use hotl_provider::{Provider, ProviderError, SamplingRequest, StreamEvent};
use tokio::sync::watch;

const GATE_LIMIT: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct Gate {
    entered: Arc<watch::Sender<bool>>,
    released: Arc<watch::Sender<bool>>,
}

impl Default for Gate {
    fn default() -> Self {
        Self {
            entered: Arc::new(watch::channel(false).0),
            released: Arc::new(watch::channel(false).0),
        }
    }
}

impl Gate {
    pub fn release(&self) {
        self.released.send_replace(true);
    }

    pub async fn entered(&self) {
        let mut rx = self.entered.subscribe();
        tokio::time::timeout(GATE_LIMIT, rx.wait_for(|v| *v))
            .await
            .expect("the stream never reached the gate")
            .expect("the gate's sender lives as long as the gate");
    }

    async fn hold(&self) {
        self.entered.send_replace(true);
        let mut rx = self.released.subscribe();
        tokio::time::timeout(GATE_LIMIT, rx.wait_for(|v| *v))
            .await
            .expect("the test never released the gate")
            .expect("the gate's sender lives as long as the gate");
    }
}

pub struct GatedProvider {
    inner: Arc<dyn Provider>,
    hold_before: fn(&StreamEvent) -> bool,
    gate: Gate,
}

impl GatedProvider {
    pub fn new(inner: Arc<dyn Provider>, hold_before: fn(&StreamEvent) -> bool) -> Self {
        Self {
            inner,
            hold_before,
            gate: Gate::default(),
        }
    }

    pub fn before_completed(inner: Arc<dyn Provider>) -> Self {
        Self::new(inner, |event| {
            matches!(event, StreamEvent::Completed { .. })
        })
    }

    pub fn gate(&self) -> Gate {
        self.gate.clone()
    }
}

impl Provider for GatedProvider {
    fn stream(
        &self,
        req: SamplingRequest,
    ) -> BoxStream<'static, Result<StreamEvent, ProviderError>> {
        let gate = self.gate.clone();
        let hold_before = self.hold_before;
        Box::pin(self.inner.stream(req).then(move |event| {
            let gate = gate.clone();
            async move {
                if matches!(&event, Ok(e) if hold_before(e)) {
                    gate.hold().await;
                }
                event
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hotl_provider::ScriptedProvider;

    fn request() -> SamplingRequest {
        SamplingRequest {
            model: "m".into(),
            max_tokens: 16,
            system: "sys".into(),
            items: hotl_provider::arc_items(Vec::new()),
            ephemeral_tail: hotl_provider::arc_items(Vec::new()),
            tools: Arc::from(Vec::new()),
            thinking: false,
            effort: None,
            cache: hotl_provider::CachePolicy::Off,
            turn_context: None,
            cache_key: None,
            output_format: None,
        }
    }

    #[tokio::test]
    async fn the_stream_holds_before_completed_until_released() {
        let gated = GatedProvider::before_completed(Arc::new(ScriptedProvider::new(vec![
            ScriptedProvider::text_reply("hi"),
        ])));
        let gate = gated.gate();
        let mut stream = gated.stream(request());
        let reader = tokio::spawn(async move {
            let mut seen = Vec::new();
            while let Some(event) = stream.next().await {
                seen.push(matches!(event, Ok(StreamEvent::Completed { .. })));
            }
            seen
        });
        gate.entered().await;
        assert!(!reader.is_finished(), "the stream must wait at the gate");
        gate.release();
        let seen = tokio::time::timeout(GATE_LIMIT, reader)
            .await
            .expect("the stream ends once released")
            .expect("the reader task finishes");
        assert_eq!(
            seen.last(),
            Some(&true),
            "Completed comes after the release"
        );
        assert_eq!(seen.iter().filter(|c| **c).count(), 1);
    }
}
