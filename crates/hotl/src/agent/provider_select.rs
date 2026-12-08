use super::*;

/// Env-named secrets plus, when a helper minted this process's key, that
/// value too — it never appears as a process env var, so `Masker::from_env()`
/// alone would miss it.
pub(crate) fn masker_with_helper(initial_helper_key: Option<&str>) -> Masker {
    match initial_helper_key {
        Some(k) => Masker::from_env().with_value("HOTL_API_KEY_HELPER", k),
        None => Masker::from_env(),
    }
}

/// Helper-wins precedence: a configured api-key-helper (env > config.toml)
/// beats static key env vars. `fallback_key` is the provider's static env key.
pub(crate) fn key_source_for(
    cfg: &crate::config::Config,
    secrets: &dyn SecretStore,
    fallback_key: Option<String>,
) -> Arc<dyn hotl_provider::key::KeySource> {
    let cmd = secrets
        .get("HOTL_API_KEY_HELPER")
        .or_else(|| cfg.provider.api_key_helper.clone())
        .filter(|c| !c.trim().is_empty());
    match cmd {
        Some(cmd) => {
            let ttl = helper_ttl(cfg, secrets, &mut Vec::new());
            Arc::new(crate::keysource::HelperKey::new(cmd, ttl))
        }
        None if fallback_key.as_deref() == Some(PLACEHOLDER_KEY) => Arc::new(RefusingKey),
        None => Arc::new(hotl_provider::key::StaticKey(fallback_key)),
    }
}

pub(crate) fn helper_ttl(
    cfg: &crate::config::Config,
    secrets: &dyn SecretStore,
    warnings: &mut Vec<String>,
) -> Option<std::time::Duration> {
    env_number::<u64>(secrets, "HOTL_API_KEY_HELPER_TTL_SECS", warnings)
        .or(cfg.provider.api_key_helper_ttl_secs)
        .map(std::time::Duration::from_secs)
}

const PLACEHOLDER_KEY: &str = "hotl-no-key-placeholder";

struct RefusingKey;

impl hotl_provider::key::KeySource for RefusingKey {
    fn get(
        &self,
    ) -> futures_util::future::BoxFuture<'_, Result<Option<String>, hotl_provider::key::KeyError>>
    {
        Box::pin(async {
            Err(hotl_provider::key::KeyError(
                crate::acp::NO_KEY_MESSAGE.into(),
            ))
        })
    }
    fn refresh(
        &self,
    ) -> futures_util::future::BoxFuture<'_, Result<(), hotl_provider::key::KeyError>> {
        Box::pin(async {
            Err(hotl_provider::key::KeyError(
                crate::acp::NO_KEY_MESSAGE.into(),
            ))
        })
    }
    fn refreshable(&self) -> bool {
        false
    }
}

pub(crate) enum SelectError {
    MissingKey(String),
    Other(String),
}

impl From<String> for SelectError {
    fn from(msg: String) -> Self {
        SelectError::Other(msg)
    }
}

impl From<SelectError> for String {
    fn from(e: SelectError) -> Self {
        match e {
            SelectError::MissingKey(m) | SelectError::Other(m) => m,
        }
    }
}

pub(crate) struct PlaceholderKeys<'a>(pub(crate) &'a dyn SecretStore);

impl SecretStore for PlaceholderKeys<'_> {
    fn get(&self, name: &str) -> Option<String> {
        self.0.get(name).or_else(|| {
            matches!(name, "ANTHROPIC_API_KEY" | "OPENAI_API_KEY")
                .then(|| PLACEHOLDER_KEY.to_string())
        })
    }
}

type ProviderAndSource = (
    Arc<dyn hotl_provider::Provider>,
    Arc<dyn hotl_provider::key::KeySource>,
    Vec<String>,
);

type SelectedProvider = (
    Arc<dyn hotl_provider::Provider>,
    String,
    Arc<dyn hotl_provider::key::KeySource>,
    Vec<String>,
);

/// Provider/model selection. `HOTL_MODEL` accepts `provider/model`:
///   anthropic/claude-…   needs ANTHROPIC_API_KEY (or [provider] api_key_helper)
///   openai/gpt-…         needs OPENAI_API_KEY (or api_key_helper), or
///                        HOTL_OPENAI_BASE_URL for keyless OpenAI-compatible
///                        endpoints (Ollama etc.)
///   openai-responses/gpt-… the same key/base sources, speaking the Responses
///                        API — the dialect OpenAI's reasoning models require
///                        for effort control next to function tools
/// A bare model string means Anthropic; unset means the Anthropic default.
/// Returns the provider, the selected model, and the key source that backs
/// it (so a caller can validate/refresh it once at startup).
pub(crate) fn select_provider_typed(
    cfg: &crate::config::Config,
    secrets: &dyn SecretStore,
) -> Result<SelectedProvider, SelectError> {
    // Precedence: env HOTL_MODEL > config.toml [provider].model > default.
    let (provider_name, model) = selected_model(cfg, secrets);
    let auth = auth_mode(cfg, secrets)?;
    trust_company_root(cfg, secrets)?;
    let (provider, source, warnings) = match provider_name.as_str() {
        "anthropic" => resolve_anthropic(cfg, secrets, auth, &model)?,
        "openai" | "oai" => resolve_openai(cfg, secrets, auth, &model)?,
        "openai-responses" => resolve_openai_responses(cfg, secrets, auth, &model)?,
        other => {
            return Err(SelectError::Other(format!(
                "unknown provider `{other}` in the model setting `{other}/{model}` (from \
                 HOTL_MODEL or [provider] model). Use anthropic/<model>, openai/<model> (any \
                 OpenAI-compatible endpoint; HOTL_PROVIDER_BASE_URL points it at a local one) \
                 or openai-responses/<model>."
            )));
        }
    };
    Ok((provider, model, source, warnings))
}

fn trust_company_root(
    cfg: &crate::config::Config,
    secrets: &dyn SecretStore,
) -> Result<(), String> {
    let Some(raw) = secrets
        .get("HOTL_CA_FILE")
        .or_else(|| cfg.network.ca_file.clone())
        .filter(|raw| !raw.trim().is_empty())
    else {
        return Ok(());
    };
    hotl_provider_http::trust_ca_file(&hotl_platform::paths::expand_home(raw.trim())).map_err(|e| {
        format!("HOTL_CA_FILE or [network] ca_file: {e}. Point it at a PEM file holding your company's root certificate, or unset it.")
    })
}

pub(crate) fn select_provider(
    cfg: &crate::config::Config,
    secrets: &dyn SecretStore,
) -> Result<SelectedProvider, String> {
    let selected = select_provider_typed(cfg, secrets).map_err(String::from);
    crate::timing::mark("provider");
    selected
}

/// How hotl authenticates to the selected provider. Orthogonal to *which*
/// provider is selected: both spellings read the same for `anthropic/…` and
/// `openai/…`, so the concept never names a vendor's plan or a proxy project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuthMode {
    /// hotl holds and transmits a credential. The default; unchanged behavior.
    ApiKey,
    /// hotl holds no credential; the endpoint authenticates upstream on its
    /// own. Requires `base_url`.
    Subscription,
}

pub(crate) fn auth_mode(
    cfg: &crate::config::Config,
    secrets: &dyn SecretStore,
) -> Result<AuthMode, String> {
    let raw = secrets
        .get("HOTL_PROVIDER_AUTH")
        .or_else(|| cfg.provider.auth.clone());
    match raw.as_deref() {
        None | Some("api_key") => Ok(AuthMode::ApiKey),
        Some("subscription") => Ok(AuthMode::Subscription),
        Some(other) => Err(format!(
            "unknown [provider] auth `{other}`. Valid values: \"api_key\" (default — hotl \
             holds the credential) or \"subscription\" (hotl holds no credential; the \
             endpoint authenticates upstream, and base_url is required)."
        )),
    }
}

/// Endpoint override for the active provider. Precedence, specific-beats-general:
///   HOTL_<VENDOR>_BASE_URL   (legacy alias — still honored, so nothing breaks)
///     → HOTL_PROVIDER_BASE_URL   (neutral; mirrors [provider].base_url and pairs
///                                 with HOTL_PROVIDER_AUTH)
///       → [provider].base_url
fn provider_base_url(
    cfg: &crate::config::Config,
    secrets: &dyn SecretStore,
    legacy_env: &str,
) -> Option<String> {
    secrets
        .get(legacy_env)
        .or_else(|| secrets.get("HOTL_PROVIDER_BASE_URL"))
        .or_else(|| cfg.provider.base_url.clone())
}

/// `(provider_name, model)` from `HOTL_MODEL` / config / default. A bare
/// model string means Anthropic.
pub(crate) fn selected_model(
    cfg: &crate::config::Config,
    secrets: &dyn SecretStore,
) -> (String, String) {
    let raw = secrets
        .get("HOTL_MODEL")
        .or_else(|| cfg.provider.model.clone())
        .unwrap_or_else(|| DEFAULT_MODEL.to_string());
    match raw.split_once('/') {
        Some((p, m)) => (p.to_ascii_lowercase(), m.to_string()),
        None => ("anthropic".to_string(), raw),
    }
}

/// The endpoint the active provider will actually use, when it is not the
/// vendor's own. `None` means a direct connection. `hotl doctor` probes this.
pub(crate) fn active_endpoint(
    cfg: &crate::config::Config,
    secrets: &dyn SecretStore,
) -> Option<String> {
    match selected_model(cfg, secrets).0.as_str() {
        // Both OpenAI dialects share the base (and DEFAULT_BASE_URL compares
        // equal for both crates), so `hotl doctor`'s v1_base probe works
        // unchanged for openai-responses.
        "openai" | "oai" | "openai-responses" => {
            provider_base_url(cfg, secrets, "HOTL_OPENAI_BASE_URL")
                .filter(|b| b != hotl_provider_openai::DEFAULT_BASE_URL)
        }
        _ => provider_base_url(cfg, secrets, "HOTL_ANTHROPIC_BASE_URL"),
    }
}

fn subscription_needs_base_url() -> String {
    "[provider] auth = \"subscription\" requires base_url — hotl holds no credential in \
     this mode, so it needs an endpoint that authenticates on its own. Set [provider] \
     base_url (or HOTL_PROVIDER_BASE_URL) to that endpoint, or use auth = \"api_key\"."
        .to_string()
}

/// Warn when traffic crosses the network in the clear. Which exposure matters
/// depends on the mode: under `api_key` a bearer credential is at stake, under
/// `subscription` there is no credential but prompts and session content still
/// travel unencrypted. One predicate, two messages — loopback http is the
/// normal local-endpoint case and is never warned on.
fn warn_cleartext(base: &str, auth: AuthMode, credential_present: bool) -> Vec<String> {
    cleartext_warning_once(base, auth, credential_present)
        .map(str::to_string)
        .into_iter()
        .collect()
}

pub(crate) fn cleartext_warning_once(
    base: &str,
    auth: AuthMode,
    credential_present: bool,
) -> Option<&'static str> {
    if !cleartext_nonloopback(base) {
        return None;
    }
    let text = match auth {
        AuthMode::Subscription => {
            "WARNING — [provider] base_url is a non-loopback http:// URL; prompts and session \
             content will cross the network unencrypted. Use https:// or an SSH tunnel."
        }
        AuthMode::ApiKey if credential_present => {
            "WARNING — [provider] base_url is a non-loopback http:// URL and an API key is set; \
             the key will cross the network unencrypted. Use https:// or an SSH tunnel."
        }
        AuthMode::ApiKey => return None,
    };
    static SHOWN: std::sync::Mutex<Vec<(String, &'static str)>> = std::sync::Mutex::new(Vec::new());
    let mut shown = SHOWN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = (base.to_string(), text);
    if shown.contains(&key) {
        return None;
    }
    shown.push(key);
    Some(text)
}

pub(crate) fn resolve_anthropic(
    cfg: &crate::config::Config,
    secrets: &dyn SecretStore,
    auth: AuthMode,
    model: &str,
) -> Result<ProviderAndSource, SelectError> {
    let base = provider_base_url(cfg, secrets, "HOTL_ANTHROPIC_BASE_URL");
    if auth == AuthMode::Subscription {
        let base = base.ok_or_else(subscription_needs_base_url)?;
        let warnings = warn_cleartext(&base, auth, false);
        // A keyless source, deliberately: selection refuses to hand the
        // provider a credential, and the provider refuses to consult one.
        // Either half alone would suffice; both means no wiring mistake in
        // one layer can leak an environment key to a bridge.
        let source: Arc<dyn hotl_provider::key::KeySource> =
            Arc::new(hotl_provider::key::StaticKey(None));
        let provider = AnthropicProvider::new(source.clone())
            .with_timeouts(
                hotl_provider::timeouts::CONNECT,
                cfg.provider.headers().0,
                cfg.provider.stream_idle().0,
            )
            .with_base_url(&base)
            .subscription();
        return Ok((Arc::new(provider), source, warnings));
    }
    let key = secrets.get("ANTHROPIC_API_KEY");
    let source = key_source_for(cfg, secrets, key.clone());
    if !source.refreshable() && key.is_none() {
        return Err(SelectError::MissingKey(missing_key_text(
            "anthropic",
            model,
        )));
    }
    let mut provider = AnthropicProvider::new(source.clone()).with_timeouts(
        hotl_provider::timeouts::CONNECT,
        cfg.provider.headers().0,
        cfg.provider.stream_idle().0,
    );
    let mut warnings = Vec::new();
    if let Some(base) = &base {
        warnings = warn_cleartext(base, auth, key.is_some() || source.refreshable());
        provider = provider.with_base_url(base);
    }
    Ok((Arc::new(provider), source, warnings))
}

fn missing_key_text(provider: &str, model: &str) -> String {
    let anthropic = if provider == "anthropic" {
        "  Anthropic:  export ANTHROPIC_API_KEY=sk-ant-...\n"
    } else {
        ""
    };
    format!(
        "no API key for {provider}/{model}.\n\n{anthropic}  \
         OpenAI:     export HOTL_MODEL=openai/<model> OPENAI_API_KEY=sk-...\n  \
         Local:      export HOTL_MODEL=openai/<model> HOTL_PROVIDER_BASE_URL=http://localhost:11434/v1\n\n\
         Then run `hotl doctor`. A key helper command or a signed-in gateway also works: \
         https://nrakochy.github.io/hotl/gateway/"
    )
}

pub(crate) fn missing_key(
    cfg: &crate::config::Config,
    secrets: &dyn SecretStore,
) -> Option<String> {
    match select_provider_typed(cfg, secrets) {
        Err(SelectError::MissingKey(m)) => Some(m),
        _ => None,
    }
}

pub(crate) fn resolve_openai(
    cfg: &crate::config::Config,
    secrets: &dyn SecretStore,
    auth: AuthMode,
    model: &str,
) -> Result<ProviderAndSource, SelectError> {
    let configured = provider_base_url(cfg, secrets, "HOTL_OPENAI_BASE_URL");
    if auth == AuthMode::Subscription {
        let base = configured.ok_or_else(subscription_needs_base_url)?;
        let warnings = warn_cleartext(&base, auth, false);
        let source: Arc<dyn hotl_provider::key::KeySource> =
            Arc::new(hotl_provider::key::StaticKey(None));
        return Ok((
            Arc::new(openai_chat_provider(cfg, base, source.clone())),
            source,
            warnings,
        ));
    }
    let base = configured.unwrap_or_else(|| hotl_provider_openai::DEFAULT_BASE_URL.to_string());
    let key = secrets.get("OPENAI_API_KEY");
    let source = key_source_for(cfg, secrets, key.clone());
    if !source.refreshable() && key.is_none() && base == hotl_provider_openai::DEFAULT_BASE_URL {
        return Err(SelectError::MissingKey(missing_key_text("openai", model)));
    }
    // H-09: a bearer key over cleartext http:// to a non-loopback host
    // crosses the network unencrypted. Warn loudly (don't silently send
    // it); loopback http is the normal local-endpoint case. A helper-sourced
    // key (source.refreshable()) is just as real a bearer credential as the
    // static env key, so it must trip this warning too.
    let warnings = warn_cleartext(&base, auth, key.is_some() || source.refreshable());
    Ok((
        Arc::new(openai_chat_provider(cfg, base, source.clone())),
        source,
        warnings,
    ))
}

/// `0`/`false`/`off` → off, `1`/`true`/`on` → on, anything else → unset.
pub(crate) fn parse_switch(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "0" | "false" | "off" | "no" => Some(false),
        "1" | "true" | "on" | "yes" => Some(true),
        _ => None,
    }
}

/// The session's chat-completions provider. `[provider] cache_breakpoints`
/// overrides the GPT-5.6 name gate when set; the compaction `fast_model`
/// provider is built elsewhere and stays on the default (its one-shots run
/// under `CachePolicy::Off` anyway).
pub(crate) fn openai_chat_provider(
    cfg: &crate::config::Config,
    base: String,
    source: Arc<dyn hotl_provider::key::KeySource>,
) -> hotl_provider_openai::OpenAiCompatProvider {
    let provider = hotl_provider_openai::OpenAiCompatProvider::new(base, source).with_timeouts(
        hotl_provider::timeouts::CONNECT,
        cfg.provider.headers().0,
        cfg.provider.stream_idle().0,
    );
    match cfg.provider.cache_breakpoints {
        Some(on) => provider.cache_breakpoints(on),
        None => provider,
    }
}

/// Twin of [`openai_chat_provider`] for the Responses dialect.
pub(crate) fn openai_responses_provider(
    cfg: &crate::config::Config,
    base: String,
    source: Arc<dyn hotl_provider::key::KeySource>,
) -> hotl_provider_openai_responses::OpenAiResponsesProvider {
    let provider = hotl_provider_openai_responses::OpenAiResponsesProvider::new(base, source)
        .with_timeouts(
            hotl_provider::timeouts::CONNECT,
            cfg.provider.headers().0,
            cfg.provider.stream_idle().0,
        );
    match cfg.provider.cache_breakpoints {
        Some(on) => provider.cache_breakpoints(on),
        None => provider,
    }
}

/// Twin of [`resolve_openai`] for the Responses dialect: the same base-URL
/// precedence (`HOTL_OPENAI_BASE_URL` deliberately reused — a proxy that
/// serves `/v1/chat/completions` at a base serves `/v1/responses` at the
/// same base) and the same key sources, differing only in the provider
/// constructed.
pub(crate) fn resolve_openai_responses(
    cfg: &crate::config::Config,
    secrets: &dyn SecretStore,
    auth: AuthMode,
    model: &str,
) -> Result<ProviderAndSource, SelectError> {
    let configured = provider_base_url(cfg, secrets, "HOTL_OPENAI_BASE_URL");
    if auth == AuthMode::Subscription {
        let base = configured.ok_or_else(subscription_needs_base_url)?;
        let warnings = warn_cleartext(&base, auth, false);
        let source: Arc<dyn hotl_provider::key::KeySource> =
            Arc::new(hotl_provider::key::StaticKey(None));
        return Ok((
            Arc::new(openai_responses_provider(cfg, base, source.clone())),
            source,
            warnings,
        ));
    }
    let base =
        configured.unwrap_or_else(|| hotl_provider_openai_responses::DEFAULT_BASE_URL.to_string());
    let key = secrets.get("OPENAI_API_KEY");
    let source = key_source_for(cfg, secrets, key.clone());
    if !source.refreshable()
        && key.is_none()
        && base == hotl_provider_openai_responses::DEFAULT_BASE_URL
    {
        return Err(SelectError::MissingKey(missing_key_text(
            "openai-responses",
            model,
        )));
    }
    // H-09 twin: see resolve_openai for the cleartext-bearer rationale.
    let warnings = warn_cleartext(&base, auth, key.is_some() || source.refreshable());
    Ok((
        Arc::new(openai_responses_provider(cfg, base, source.clone())),
        source,
        warnings,
    ))
}

/// A cleartext base URL pointing somewhere other than the local machine.
///
/// Trims and lowercases first, so this is the single normalization point
/// shared by both provider paths. Neither `v1_base` nor the OpenAI provider
/// trims whitespace, and neither cares about scheme case — so a value with a
/// leading space (realistic from a `.env` or a systemd `EnvironmentFile`) or
/// an uppercase `HTTP://` used to skip the warning while the request still
/// went out in the clear.
///
/// Fails closed: anything not recognizably `https://` (always exempt) or
/// `http://` is still handed straight to the HTTP client, so a value we
/// cannot classify warns rather than silently passing as safe.
pub(crate) fn cleartext_nonloopback(base: &str) -> bool {
    let base = base.trim().to_ascii_lowercase();
    if base.is_empty() || base.starts_with("https://") {
        return false;
    }
    let Some(authority) = base.strip_prefix("http://") else {
        return true;
    };
    let host = host_of(authority);
    !matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]") && !host.is_empty()
}

/// The host out of a URL authority, keeping a bracketed IPv6 literal intact.
///
/// Splitting on `:` alone truncates `[::1]:3456` to `[`, which is why the
/// IPv6 loopback arms above never matched and a local endpoint drew a
/// network-exposure warning.
fn host_of(authority: &str) -> &str {
    let authority = authority.split('/').next().unwrap_or("");
    if authority.starts_with('[') {
        return match authority.find(']') {
            Some(close) => &authority[..=close],
            None => authority,
        };
    }
    authority.split(':').next().unwrap_or("")
}
