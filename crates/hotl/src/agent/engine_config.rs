use crate::agent::provider_select::auth_mode;
use crate::agent::provider_select::parse_switch;
use crate::agent::provider_select::resolve_dialect;
use crate::agent::provider_select::selected_model;
use crate::agent::provider_select::Dialect;
use hotl_engine::EngineConfig;
use hotl_platform::EnvSecrets;
use hotl_platform::SecretStore;
use hotl_provider::effort::EFFORT_LEVELS;
use hotl_provider::Effort;
use std::sync::Arc;

/// What a model name decides (0067): the window, the tokenizer profile and
/// the output cap. Startup (`engine_config`) and a `/model` switch
/// (`resolve_switch`) share this so the two can never derive differently.
pub(crate) fn model_profile(
    model: &str,
    secrets: &dyn SecretStore,
    cfg: &crate::config::Config,
) -> (hotl_engine::ModelProfile, Vec<String>) {
    let mut warnings = Vec::new();
    // Env > `[context] window` > the model catalog > the fallback. Before
    // this call site existed every uncatalogued *and* catalogued model got
    // the 200_000 default, so 1M models compacted at 160K (A1).
    let env_window = secrets.get("HOTL_CONTEXT_WINDOW");
    let (context_window, window_warning) = cfg.context.resolve_window(model, env_window.as_deref());
    warnings.extend(window_warning);
    let mut max_tokens = env_number(secrets, "HOTL_MAX_TOKENS", &mut warnings)
        .or(cfg.provider.max_tokens)
        .unwrap_or(EngineConfig::default().max_tokens);
    // Never ask a model for more output than its catalog says it can emit.
    if let Some(cap) = hotl_provider::catalog::max_output_tokens(model) {
        max_tokens = max_tokens.min(cap);
    }
    (
        hotl_engine::ModelProfile {
            context_window,
            max_tokens,
            // The same catalog row's chars-per-token ratio (tracker #63).
            // One ruler for the compaction trigger, the clear trigger, the
            // spill threshold and `/context`.
            token_profile: cfg.context.token_profile(model),
        },
        warnings,
    )
}

/// `/model <raw>` → a switch the engine can install (0067). `default` is the
/// configured spec; a bare name is Anthropic (`selected_model`'s rule). The
/// provider half is validated and its key source checked the way startup
/// does, so a missing key is this error, not a 401 on the next turn. The
/// provider is rebuilt only when the dialect differs from the configured
/// one; a same-dialect switch keeps the running provider.
pub(crate) fn resolve_switch(
    cfg: &crate::config::Config,
    secrets: &dyn SecretStore,
    raw: &str,
) -> Result<(hotl_engine::ModelSwitch, Vec<String>), String> {
    let (configured_provider, configured_model) = selected_model(cfg, secrets);
    let raw = raw.trim();
    let (provider_name, model) = if raw.is_empty() || raw == "default" {
        (configured_provider.clone(), configured_model.clone())
    } else {
        match raw.split_once('/') {
            Some((p, m)) if !m.is_empty() => (p.to_ascii_lowercase(), m.to_string()),
            _ => ("anthropic".to_string(), raw.to_string()),
        }
    };
    let Some(dialect) = Dialect::parse(&provider_name) else {
        let other = provider_name;
        return Err(format!(
            "unknown provider `{other}`. Supported: anthropic/<model>, openai/<model>, \
             openai-responses/<model>"
        ));
    };
    let provider_name = dialect.name();
    let auth = auth_mode(cfg, secrets)?;
    let provider = if Some(dialect) == Dialect::parse(&configured_provider) {
        None
    } else {
        let (provider, _source, provider_warnings) =
            resolve_dialect(dialect, cfg, secrets, auth, &model)?;
        Some((provider, provider_warnings))
    };
    let (provider, provider_warnings) = provider.unzip();
    let (profile, mut warnings) = model_profile(&model, secrets, cfg);
    warnings.extend(provider_warnings.into_iter().flatten());
    if hotl_provider::catalog::lookup(&configured_model).is_some()
        && hotl_provider::catalog::lookup(&model).is_none()
    {
        warnings.push(format!(
            "`{model}` is not in the catalog: no price, and compaction uses the \
             {}-token window unless [context] window says otherwise",
            profile.context_window
        ));
    }
    Ok((
        hotl_engine::ModelSwitch {
            spec: format!("{provider_name}/{model}"),
            model,
            provider,
            profile,
        },
        warnings,
    ))
}

/// Validates `[provider] fallback_models` against the session model: at most
/// two kept, all on the session's provider, bare names, no duplicates. Every
/// problem is a warning; the chain is trimmed, never refused.
pub(crate) fn fallback_chain(
    raw: &[String],
    session_provider: &str,
    session_model: &str,
    warnings: &mut Vec<String>,
) -> Vec<String> {
    let session_info = hotl_provider::catalog::lookup(session_model);
    let mut chain: Vec<String> = Vec::new();
    for entry in raw {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let bare = match entry.split_once('/') {
            Some((p, m)) => {
                let dialect = Dialect::parse(&p.to_ascii_lowercase());
                if dialect.is_none() || dialect != Dialect::parse(session_provider) {
                    warnings.push(format!(
                        "fallback `{entry}` is on another provider; fallbacks run on the \
                         session's provider"
                    ));
                    continue;
                }
                m
            }
            None => entry,
        };
        if bare == session_model || chain.iter().any(|m| m == bare) {
            continue;
        }
        if chain.len() == 2 {
            warnings.push(
                "fallback_models: keeping the first two (chains are ≤3 models, \
                 docs/RELIABILITY.md)"
                    .to_string(),
            );
            break;
        }
        if let Some(session) = session_info {
            match hotl_provider::catalog::lookup(bare) {
                None => warnings.push(format!(
                    "fallback `{bare}` is not in the catalog: no price, and the {}-token \
                     window fallback applies if it is reached",
                    hotl_provider::catalog::FALLBACK_CONTEXT_WINDOW
                )),
                Some(info) if info.context_window < session.context_window => {
                    warnings.push(format!(
                        "fallback `{bare}` has a {}-token window, narrower than the session \
                         model's {}; compaction is sized to the session model",
                        info.context_window, session.context_window
                    ))
                }
                Some(_) => {}
            }
        }
        chain.push(bare.to_string());
    }
    chain
}

pub(crate) fn model_resolver(cfg: Arc<crate::config::Config>) -> crate::acp::ModelResolver {
    Arc::new(move |raw: &str| resolve_switch(&cfg, &EnvSecrets, raw))
}

/// Session default when the user sets nothing (0030; revises 0029 decision 1).
/// `xhigh` is Claude Code's coding/agentic default; the server default is
/// already `high`, so wiring `high` would change bytes for zero behavior.
const DEFAULT_EFFORT: Effort = Effort::XHigh;

/// Digest summaries are mechanical; the main model at session effort is the
/// most expensive possible choice (0032). Catalogued effort-capable sessions
/// default their digests to Haiku; everything else keeps the main model.
pub(crate) const DEFAULT_FAST_MODEL: &str = "claude-haiku-4-5";

/// Engine knobs from the environment: HOTL_CONTEXT_WINDOW (tokens) and
/// HOTL_FAST_MODEL (housekeeping model for compaction summaries).
/// Build the engine config from `config.toml` (`[context]`, plus `[behavior]
/// max_turns`) with env overrides (env > config.toml > default).
/// Build the engine config for `model`, plus any startup warnings it
/// produced (today: an uncatalogued model whose context window had to be
/// guessed). `scaffold()` folds those into its own warnings channel.
pub(crate) fn engine_config(
    model: &str,
    secrets: &dyn SecretStore,
    cfg: &crate::config::Config,
) -> Result<(EngineConfig, Vec<String>), String> {
    let mut warnings: Vec<String> = Vec::new();
    let mut config = EngineConfig {
        model: model.to_string(),
        ..Default::default()
    };
    let max_turns = match secrets.get_even_empty("HOTL_MAX_TURNS") {
        Some(raw) => Some(raw.parse::<i64>().map_err(|_| {
            format!(
                "HOTL_MAX_TURNS=`{raw}` is not a whole number (-1 removes the cap), so hotl \
                 did not start: the step cap would be off."
            )
        })?),
        None => cfg.behavior.max_turns,
    };
    let max_tool_calls = match secrets.get_even_empty("HOTL_MAX_TOOL_CALLS") {
        Some(raw) => Some(raw.parse::<u64>().map_err(|_| {
            format!(
                "HOTL_MAX_TOOL_CALLS=`{raw}` is not a whole number, so hotl did not start: \
                 the tool-call cap would be off."
            )
        })?),
        None => cfg.behavior.max_tool_calls,
    };
    let max_cost_usd = spend_cap(secrets, cfg)?;
    config.prices = std::sync::Arc::new(price_book(cfg)?);
    // Everything the model name decides, derived once here and again on a
    // `/model` switch through the same function (0067).
    let (profile, profile_warnings) = model_profile(model, secrets, cfg);
    config.context_window = profile.context_window;
    config.token_profile = profile.token_profile;
    config.max_tokens = profile.max_tokens;
    warnings.extend(profile_warnings);
    if let Some(turns) = max_turns {
        config.max_turns = turns;
    }
    config.fast_model = secrets
        .get("HOTL_FAST_MODEL")
        .or_else(|| cfg.provider.fast_model.clone());
    // Same catalog gate as the effort default below: exactly the big
    // catalogued Anthropic models. Haiku keeps Haiku; an uncatalogued or
    // OpenAI-compat session is untouched (its gateway may not serve the id).
    if config.fast_model.is_none()
        && hotl_provider::catalog::lookup(model).is_some_and(|m| m.caps.effort)
    {
        config.fast_model = Some(DEFAULT_FAST_MODEL.into());
    }
    // The one-off-call role (0059 T2). Left unset when nothing named it, so
    // `EngineConfig::utility` can fall back through `fast_model` and `/cost`
    // can still tell a configured role from an inherited one.
    config.utility_model = secrets
        .get("HOTL_UTILITY_MODEL")
        .or_else(|| cfg.provider.utility_model.clone());
    // `[provider] fallback_models` (0067 T7): validated, never refused. Config
    // only — the owner declined an env twin.
    if let Some(raw) = &cfg.provider.fallback_models {
        let (session_provider, _) = selected_model(cfg, secrets);
        config.fallback_models = fallback_chain(raw, &session_provider, model, &mut warnings);
    }
    if max_cost_usd > 0.0 {
        let unpriced = std::iter::once(model)
            .chain(config.fallback_models.iter().map(String::as_str))
            .find(|m| config.prices.prices(m).is_none());
        if let Some(m) = unpriced {
            return Err(format!(
                "hotl: [behavior] max_cost_usd is set, but hotl has no price for `{m}`, so the \
                 cap could not stop anything. Add a [[provider.prices]] entry for it, or remove \
                 max_cost_usd ([behavior] max_tool_calls still caps a session)."
            ));
        }
    }
    if let Some(t) =
        env_number(secrets, "HOTL_EVICT_TOKENS", &mut warnings).or(cfg.context.evict_tokens)
    {
        config.evict_threshold_tokens = t;
    }
    config.instructions_max_bytes = cfg.context.instructions_cap();
    // The two stream watchdogs (0071 T2): the idle one reaches the dialect
    // in `select_provider`; the thinking one is engine-side. Both warn here.
    let (stall, stall_warning) = cfg.provider.thinking_stall();
    config.thinking_stall = stall;
    warnings.extend(stall_warning);
    warnings.extend(cfg.provider.stream_idle().1);
    if let Some(k) = cfg.context.keep_results {
        config.keep_results_turns = k;
    }
    // Merged, not replaced: an owner naming `bash` keeps the `grep` default.
    for (tool, threshold) in &cfg.context.evict_tokens_per_tool {
        match config.evict_overrides.iter_mut().find(|(n, _)| n == tool) {
            Some(entry) => entry.1 = *threshold,
            None => config.evict_overrides.push((tool.clone(), *threshold)),
        }
    }
    config.compaction_reset = match secrets.get("HOTL_COMPACTION_RESET").as_deref() {
        Some(v) => v == "1",
        None => cfg.context.compaction_reset.unwrap_or(false),
    };
    config.show_context_pct = match secrets.get("HOTL_HIDE_CONTEXT_PCT").as_deref() {
        Some(v) => v != "1",
        None => cfg.context.show_used_pct.unwrap_or(false),
    };
    // Extended thinking is billed whether or not anything renders it, so the
    // off switch matters. Env-only until R4 adds `[behavior] thinking` — see
    // specs/exec-plans/active/0020-remediation-surface.md RQ-1.
    if secrets.get("HOTL_THINKING").as_deref() == Some("0") {
        config.thinking = false;
    }
    // `[provider] effort` is one rung or a per-phase table; `HOTL_EFFORT` stays
    // scalar (0059 T1). The table contributes no session scalar, so the catalog
    // default below still fills the base every inheriting phase reads.
    let (cfg_effort, schedule, schedule_warnings) = match cfg.provider.effort.as_ref() {
        Some(setting) => setting.split(),
        None => (None, hotl_provider::EffortSchedule::default(), Vec::new()),
    };
    warnings.extend(schedule_warnings);
    config.effort_schedule = (!schedule.is_empty()).then_some(schedule);
    config.verify_commands = cfg.behavior.verify_commands.clone().unwrap_or_default();
    // Session spend caps (0059 T5). Env beats config, like every scalar here.
    config.max_tool_calls = max_tool_calls.unwrap_or(0);
    config.max_cost_usd = max_cost_usd;
    // The cache keep-alive switch (0073 D5): env beats config, on by default.
    config.cache_warming = secrets
        .get("HOTL_CACHE_WARMING")
        .and_then(|v| parse_switch(&v))
        .or(cfg.provider.cache_warming)
        .unwrap_or(true);
    // Env beats config, like every other scalar here. A typo warns and is
    // ignored rather than refusing to start — same posture as `parse_isolation`.
    config.effort = secrets.get("HOTL_EFFORT").or(cfg_effort).and_then(|raw| {
        match raw.trim().parse::<Effort>() {
            Ok(e) => Some(e),
            Err(_) => {
                warnings.push(format!(
                    "effort `{raw}` is not a known level ({EFFORT_LEVELS}) — ignoring."
                ));
                None
            }
        }
    });
    // Catalogued Anthropic models with effort support get the agentic default;
    // Haiku (caps.effort=false) and every uncatalogued model (the whole
    // OpenAI-compat family, gateway aliases) keep the provider's own default.
    if config.effort.is_none()
        && hotl_provider::catalog::lookup(model).is_some_and(|m| m.caps.effort)
    {
        config.effort = Some(DEFAULT_EFFORT);
    }
    Ok((config, warnings))
}

pub(crate) fn env_number<T: std::str::FromStr>(
    secrets: &dyn SecretStore,
    name: &str,
    warnings: &mut Vec<String>,
) -> Option<T> {
    let raw = secrets.get(name)?;
    match raw.parse() {
        Ok(n) => Some(n),
        Err(_) => {
            warnings.push(format!("{name}=`{raw}` is not a number — ignored"));
            None
        }
    }
}

fn spend_cap(secrets: &dyn SecretStore, cfg: &crate::config::Config) -> Result<f64, String> {
    const RULE: &str = "is not an amount in dollars (write 5 or 2.50), so hotl did not start: \
                        the spend cap would be off.";
    let usable = |n: f64| n.is_finite() && n >= 0.0;
    if let Some(raw) = secrets.get_even_empty("HOTL_MAX_COST_USD") {
        return match raw.parse::<f64>() {
            Ok(n) if usable(n) => Ok(n),
            _ => Err(format!("HOTL_MAX_COST_USD=`{raw}` {RULE}")),
        };
    }
    match cfg.behavior.max_cost_usd {
        Some(n) if !usable(n) => Err(format!("[behavior] max_cost_usd = {n} {RULE}")),
        Some(n) => Ok(n),
        None => Ok(0.0),
    }
}

fn price_book(cfg: &crate::config::Config) -> Result<hotl_provider::catalog::PriceBook, String> {
    const RULE: &str = "is not an amount in dollars (write 5 or 2.50), so hotl did not start: \
                        the spend cap would be off.";
    let mut user = Vec::new();
    for p in cfg.provider.prices.iter().flatten() {
        let rates = [
            ("input", Some(p.input)),
            ("output", Some(p.output)),
            ("cache_read", p.cache_read),
            ("cache_write", p.cache_write),
        ];
        for (key, value) in rates {
            if let Some(n) = value.filter(|n| !(n.is_finite() && *n >= 0.0)) {
                return Err(format!(
                    "[[provider.prices]] `{}` {key} = {n} {RULE}",
                    p.model
                ));
            }
        }
        user.push((
            p.model.clone(),
            hotl_provider::catalog::Prices::from_user(
                p.input,
                p.output,
                p.cache_read,
                p.cache_write,
            ),
        ));
    }
    Ok(hotl_provider::catalog::PriceBook::new(user))
}

/// `[concurrency]` Layer-B budget: precedence is env (`HOTL_CONCURRENCY_*`),
/// then config.toml, then the fixed, deliberately small default
/// (`ConcurrencyLimits::default`). `0`/absent on any field falls back to the
/// default — `SessionConcurrency` clamps to at least 1 besides, so the
/// budget can never deadlock. Built once in `scaffold()` and cloned (shared
/// `Arc` semaphores) into every registry that needs it — exactly one
/// `SessionConcurrency` per process.
pub(crate) fn concurrency_limits(
    secrets: &dyn SecretStore,
    cfg: &crate::config::Config,
    warnings: &mut Vec<String>,
) -> hotl_tools::concurrency::ConcurrencyLimits {
    let d = hotl_tools::concurrency::ConcurrencyLimits::default();
    let mut pick = |env_key: &str, cfg_val: Option<usize>, default: usize| {
        env_number::<usize>(secrets, env_key, warnings)
            .or(cfg_val)
            .filter(|&n| n > 0)
            .unwrap_or(default)
    };
    hotl_tools::concurrency::ConcurrencyLimits {
        agents: pick("HOTL_CONCURRENCY_AGENTS", cfg.concurrency.agents, d.agents),
        requests: pick(
            "HOTL_CONCURRENCY_REQUESTS",
            cfg.concurrency.requests,
            d.requests,
        ),
        subprocs: pick(
            "HOTL_CONCURRENCY_SUBPROCS",
            cfg.concurrency.subprocs,
            d.subprocs,
        ),
    }
}

/// `[concurrency].worker_threads`/`.blocking_threads` resolved with the same
/// env-over-config precedence as `concurrency_limits` (`HOTL_CONCURRENCY_*` >
/// config.toml), so the index's full five-env-var surface
/// (`HOTL_CONCURRENCY_{AGENTS,REQUESTS,SUBPROCS,WORKER_THREADS,
/// BLOCKING_THREADS}`) is complete even though these two are inert today —
/// an owner setting only the env var (no config.toml entry) must still be
/// seen by `layer_c_warning` below, not silently ignored. Unlike the Layer-B
/// limits, `0` is a meaningful explicit value here (the index's documented
/// `worker_threads = 0` → tokio's `num_cpus` default), so it is never
/// coerced back to "absent" the way a zero semaphore limit would be.
pub(crate) fn layer_c_resolved(
    secrets: &dyn SecretStore,
    cfg: &crate::config::ConcurrencyCfg,
    warnings: &mut Vec<String>,
) -> (Option<usize>, Option<usize>) {
    let mut pick = |env_key: &str, cfg_val: Option<usize>| {
        env_number::<usize>(secrets, env_key, warnings).or(cfg_val)
    };
    (
        pick("HOTL_CONCURRENCY_WORKER_THREADS", cfg.worker_threads),
        pick("HOTL_CONCURRENCY_BLOCKING_THREADS", cfg.blocking_threads),
    )
}

pub(crate) fn layer_c_warning(worker_threads: Option<usize>) -> Option<String> {
    worker_threads.map(|_| {
        "[concurrency] worker_threads is set but not wired to a runtime — hotl deliberately \
         runs a single current_thread runtime (switching to multi_thread risks breaking !Send \
         futures across the TUI/actor code), so this has no effect. blocking_threads, however, \
         is wired (bounds main.rs's blocking-task pool)."
            .to_string()
    })
}
