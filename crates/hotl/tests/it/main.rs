//! Every hotl integration test but `tmux_smoke` and `update_offline`, one
//! module per former test binary. Those two keep their own binaries: nextest
//! schedules them specially by binary name (`.config/nextest.toml`).

#![allow(clippy::unwrap_used)]

mod acp_protocol;
mod acp_subagent;
mod agent_plugins_conformance;
mod asks;
mod blocking_guard;
mod docs_facts;
mod fail_closed;
mod git_helper_only;
mod json_stream_schema;
mod launch_flags;
mod runtime_workers;
mod tui_e2e;
mod watch_sees_tui_state;
mod wire_schema;
mod wire_stall;
