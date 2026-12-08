use hotl_platform::KnownPaths as _;
use std::path::PathBuf;

/// `<xdg-config>/hotl`, or `%LOCALAPPDATA%\hotl\config` where there is no XDG.
///
/// Through the platform seam, not a hand-rolled `HOME` lookup: Windows does not
/// set `HOME`, so the old fallback chain landed on `"."` and put hotl's config
/// **in the current working directory**. The `"."` last resort survives for the
/// genuinely home-less case (a daemon with a scrubbed env) because a config in
/// the cwd still beats a panic.
pub(crate) fn config_dir() -> PathBuf {
    hotl_platform::KNOWN_PATHS
        .config()
        .unwrap_or_else(|| PathBuf::from(".").join("hotl"))
}

/// `<xdg-data>/hotl` — the state/data root (sessions, shadows, history) —
/// falling back to `~/.local/share/hotl` or `%LOCALAPPDATA%\hotl\data`.
///
/// The same seam, and it matters more here than for the config: this is where
/// session logs go, and the old `HOME`-only chain put them in the **cwd** on
/// Windows — inside the workspace, inside the sandbox write root, and readable
/// by the agent whose transcripts they are.
pub(crate) fn data_dir() -> PathBuf {
    hotl_platform::KNOWN_PATHS
        .data()
        .unwrap_or_else(|| PathBuf::from(".").join("hotl"))
}

pub(crate) fn sessions_dir() -> PathBuf {
    data_dir().join("sessions")
}
