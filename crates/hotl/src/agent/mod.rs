//! The execute surface, headless: `-p` one-shot and `--json-schema`
//! structured runs. The interactive console is the TUI (crates/hotl-tui +
//! tui.rs); this module also hosts the engine scaffolding the TUI, ACP, and
//! the socket server share (`acp_factory`, config/session paths, providers).

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use hotl_context::{load_memory, load_system_prompt, project_instructions};
use hotl_engine::{EngineConfig, EngineEvent, Outcome, SessionDeps, SessionHandle};
use hotl_platform::KnownPaths as _;
use hotl_platform::{Clock, EnvSecrets, SecretStore, SystemClock};
use hotl_provider::effort::EFFORT_LEVELS;
use hotl_provider::{CacheTtl, Effort};
use hotl_provider_anthropic::{AnthropicProvider, DEFAULT_MODEL};
use hotl_store::{Masker, SessionLog};
use hotl_tools::{rules::Rules, sandbox, Registry};

use crate::exit_codes::{
    exit_code, EXIT_BRAKE, EXIT_CAP, EXIT_OUTPUT_CLOSED, EXIT_PLAN_CHANGED, EXIT_TERMINATED,
};

mod paths;
mod session_open;
pub(crate) use paths::*;
mod provider_select;
pub(crate) use provider_select::*;
mod headless;
pub(crate) use headless::*;
mod engine_config;
pub(crate) use engine_config::*;
mod rules_load;
pub(crate) use rules_load::*;
mod scaffold;
pub(crate) use scaffold::*;
mod session;
pub(crate) use session::*;
mod serve;
pub(crate) use serve::*;

use crate::acp::KeepSpec;
#[cfg(test)]
use crate::testsupport::{own_process_output, runs_in_its_own_process, test_child_builder};

#[cfg(test)]
mod tests;
