//! The execute surface, headless: `-p` one-shot and `--json-schema`
//! structured runs. The interactive console is the TUI (crates/hotl-tui +
//! tui.rs); this module also hosts the engine scaffolding the TUI, ACP, and
//! the socket server share (`acp_factory`, config/session paths, providers).

pub(crate) mod engine_config;
pub(crate) mod headless;
pub(crate) mod paths;
pub(crate) mod provider_select;
pub(crate) mod rules_load;
pub(crate) mod scaffold;
pub(crate) mod serve;
pub(crate) mod session;
pub(crate) mod session_open;

#[cfg(test)]
mod tests;
