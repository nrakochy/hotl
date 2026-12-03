use std::process::Command;

const OWN_PROCESS: &str = "HOTL_TEST_OWN_PROCESS";

pub fn runs_in_its_own_process(module: &str, test: &str) -> bool {
    runs_in_its_own_process_with(module, test, |_| {})
}

pub fn runs_in_its_own_process_with(
    module: &str,
    test: &str,
    configure: impl FnOnce(&mut Command),
) -> bool {
    own_process_output_with(module, test, configure).is_none()
}

#[allow(clippy::disallowed_methods)]
pub fn own_process_output_with(
    module: &str,
    test: &str,
    configure: impl FnOnce(&mut Command),
) -> Option<std::process::Output> {
    if std::env::var_os(OWN_PROCESS).is_some() {
        return None;
    }
    let data = tempfile::tempdir().unwrap();
    let config = tempfile::tempdir().unwrap();
    let module = module.split_once("::").map_or(module, |(_, rest)| rest);
    let name = format!("{module}::{test}");
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", &name, "--test-threads=1", "--nocapture"])
        .env(OWN_PROCESS, "1")
        .env("XDG_DATA_HOME", data.path())
        .env("XDG_CONFIG_HOME", config.path());
    configure(&mut command);
    let run = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert!(
        run.status.success() && stdout.contains("test result: ok. 1 passed"),
        "{name} failed in its own process:\n{stdout}\n{}",
        String::from_utf8_lossy(&run.stderr)
    );
    Some(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_test_runs_again_alone_with_fresh_data_and_config_folders() {
        if !runs_in_its_own_process(
            module_path!(),
            "a_test_runs_again_alone_with_fresh_data_and_config_folders",
        ) {
            return;
        }
        assert_eq!(std::env::var(OWN_PROCESS).as_deref(), Ok("1"));
        let data = std::env::var_os("XDG_DATA_HOME").expect("data folder set");
        assert!(std::path::Path::new(&data).is_dir());
    }

    #[test]
    fn the_caller_adds_its_own_environment_to_the_rerun() {
        if !runs_in_its_own_process_with(
            module_path!(),
            "the_caller_adds_its_own_environment_to_the_rerun",
            |command| {
                command.env("HOTL_TEST_RERUN_PROBE", "set by the caller");
            },
        ) {
            return;
        }
        assert_eq!(
            std::env::var("HOTL_TEST_RERUN_PROBE").as_deref(),
            Ok("set by the caller")
        );
    }
}
