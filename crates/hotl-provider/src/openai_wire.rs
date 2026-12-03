use std::borrow::Cow;
use std::fmt;

use hotl_types::{ToolResultItem, UserImage};
use serde::ser::{Serialize, SerializeMap, Serializer};

use crate::SamplingRequest;

pub const TOOL_ERROR_PREFIX: &str = "[tool_error] ";

pub fn tool_result_text(r: &ToolResultItem) -> Cow<'_, str> {
    if r.is_error && !r.content.starts_with(TOOL_ERROR_PREFIX) {
        Cow::Owned(format!("{TOOL_ERROR_PREFIX}{}", r.content))
    } else {
        Cow::Borrowed(&r.content)
    }
}

pub struct DataUrl<'a>(pub &'a UserImage);

impl fmt::Display for DataUrl<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "data:{};base64,{}", self.0.media_type, self.0.data)
    }
}

impl Serialize for DataUrl<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

pub struct ExplicitMode;

impl Serialize for ExplicitMode {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(Some(1))?;
        map.serialize_entry("mode", "explicit")?;
        map.end()
    }
}

pub struct MarkedText<'a> {
    pub kind: &'static str,
    pub text: &'a str,
    pub mark: bool,
}

impl Serialize for MarkedText<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(None)?;
        if self.mark {
            map.serialize_entry("prompt_cache_breakpoint", &ExplicitMode)?;
        }
        map.serialize_entry("text", self.text)?;
        map.serialize_entry("type", self.kind)?;
        map.end()
    }
}

pub struct PlainMessage<'a> {
    pub role: &'static str,
    pub content: &'a str,
}

impl Serialize for PlainMessage<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(Some(2))?;
        map.serialize_entry("content", self.content)?;
        map.serialize_entry("role", self.role)?;
        map.end()
    }
}

pub fn explicit_wanted(req: &SamplingRequest, forced: Option<bool>, rejected: bool) -> bool {
    req.cache.marks_breakpoints()
        && !rejected
        && forced.unwrap_or_else(|| crate::openai_cache::breakpoints_supported(&req.model))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CachePolicy, CacheTtl, ToolDef};
    use std::sync::Arc;

    fn req(model: &str, cache: CachePolicy) -> SamplingRequest {
        SamplingRequest {
            model: model.into(),
            max_tokens: 16,
            system: "".into(),
            items: Arc::new(Vec::new()),
            ephemeral_tail: Arc::new(Vec::new()),
            tools: Arc::from(Vec::<ToolDef>::new()),
            thinking: false,
            effort: None,
            cache,
            turn_context: None,
            cache_key: None,
            output_format: None,
        }
    }

    #[test]
    fn a_data_url_is_written_as_one_json_string() {
        let img = UserImage {
            media_type: "image/png".into(),
            data: "aW1n".into(),
        };
        assert_eq!(
            serde_json::to_string(&DataUrl(&img)).unwrap(),
            "\"data:image/png;base64,aW1n\""
        );
    }

    #[test]
    fn a_failed_result_gets_the_prefix_once() {
        let mut r = ToolResultItem {
            tool_use_id: "a".into(),
            content: "boom".into(),
            is_error: true,
        };
        assert_eq!(tool_result_text(&r), "[tool_error] boom");
        r.content = "[tool_error] boom".into();
        assert!(matches!(
            tool_result_text(&r),
            Cow::Borrowed("[tool_error] boom")
        ));
        r.is_error = false;
        r.content = "fine".into();
        assert!(matches!(tool_result_text(&r), Cow::Borrowed("fine")));
    }

    #[test]
    fn a_marked_text_part_keeps_its_keys_in_ascii_order() {
        let part = MarkedText {
            kind: "text",
            text: "hi",
            mark: true,
        };
        assert_eq!(
            serde_json::to_string(&part).unwrap(),
            r#"{"prompt_cache_breakpoint":{"mode":"explicit"},"text":"hi","type":"text"}"#
        );
    }

    #[test]
    fn markers_need_the_policy_no_refusal_and_a_model_that_takes_them() {
        let on = CachePolicy::Static {
            prefix_ttl: CacheTtl::FiveMinutes,
        };
        assert!(explicit_wanted(&req("gpt-5.6", on), None, false));
        assert!(!explicit_wanted(&req("gpt-5.6", on), None, true));
        assert!(!explicit_wanted(
            &req("gpt-5.6", CachePolicy::Off),
            Some(true),
            false
        ));
        assert!(!explicit_wanted(&req("gpt-5.5", on), None, false));
        assert!(explicit_wanted(&req("sol-fast", on), Some(true), false));
        assert!(!explicit_wanted(&req("gpt-5.6", on), Some(false), false));
    }
}
