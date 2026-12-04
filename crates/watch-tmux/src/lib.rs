#![forbid(unsafe_code)]
#![deny(clippy::print_stderr, clippy::print_stdout)]

pub mod nav;
pub mod panes;
pub mod procs;
pub mod status;
pub mod surface;

pub use nav::{select_pane, select_pane_argv};
pub use panes::{
    capture_pane, jump_argv, list_panes, parse_panes, run_jump, tmux_available, Pane, PANE_FORMAT,
};
pub use procs::{agent_for, parse_ps, read_proc_table, ProcTable};
pub use status::{
    classify, detector_for, extract_prompt, hotl_title_branch, hotl_title_color, hotl_title_name,
    ClaudeDetector, GenericDetector, Signals, StatusDetector,
};
pub use surface::{observations, TmuxSurface};
