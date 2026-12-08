use crate::agent::headless::args::launch_flags;
use crate::agent::headless::args::sandbox_request;
use hotl_platform::EnvSecrets;
use hotl_platform::SecretStore;
use hotl_tools::sandbox;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ContainerSandboxRequest {
    Off,
    On,
    Ignored(String),
    Refused(String),
}

pub(crate) struct ContainerSandboxFacts {
    pub(crate) mode: hotl_tools::rules::PermissionMode,
    pub(crate) enforced_build: bool,
    pub(crate) admin_rules: bool,
    pub(crate) egress_open: bool,
}

pub(crate) fn container_sandbox_request(
    value: Option<&str>,
    facts: &ContainerSandboxFacts,
) -> ContainerSandboxRequest {
    use ContainerSandboxRequest::*;
    if value != Some(hotl_tools::sandbox::CONTAINER_SANDBOX_VALUE) {
        return Off;
    }
    if facts.mode != hotl_tools::rules::PermissionMode::Bypass {
        return Ignored(
            "HOTL_SANDBOX=container-sandbox only applies with permissions.mode=bypass — \
             ignored, the kernel sandbox stays in charge"
                .into(),
        );
    }
    if facts.enforced_build {
        return Refused(
            "HOTL_SANDBOX=container-sandbox is not available in a security-enforced build".into(),
        );
    }
    if facts.admin_rules {
        return Refused(
            "HOTL_SANDBOX=container-sandbox is refused while an administrator's preapproved \
             rules file is present"
                .into(),
        );
    }
    if !facts.egress_open {
        return Refused(
            "HOTL_SANDBOX=container-sandbox cannot enforce a [network] egress restriction — \
             remove one of the two"
                .into(),
        );
    }
    On
}

static SANDBOX_PROBE_WARMED: std::sync::OnceLock<()> = std::sync::OnceLock::new();

pub(crate) fn warm_sandbox_probe(cfg: &crate::config::Config) {
    if sandbox_off_by_config(
        cfg.behavior.sandbox,
        sandbox_request(launch_flags().sandbox, EnvSecrets.get("HOTL_SANDBOX")).as_deref(),
    ) {
        return;
    }
    if SANDBOX_PROBE_WARMED.set(()).is_err() {
        return;
    }
    std::thread::spawn(|| {
        if !matches!(
            sandbox::probe(),
            sandbox::SandboxStatus::Disabled | sandbox::SandboxStatus::ContainerSandbox
        ) {
            crate::timing::add(crate::timing::Count::Subprocesses, 1);
        }
    });
}

#[cfg(test)]
pub(crate) fn sandbox_probe_warmed() -> bool {
    SANDBOX_PROBE_WARMED.get().is_some()
}

pub(crate) fn sandbox_off_by_config(cfg_value: Option<bool>, env_value: Option<&str>) -> bool {
    cfg_value == Some(false) && env_value.is_none()
}

pub(crate) fn sandbox_off_after_start(active: bool, wanted: bool) -> Option<String> {
    (active != wanted).then(|| {
        "WARNING — [behavior] sandbox is read when hotl starts — restart to apply the change."
            .to_string()
    })
}

pub(crate) fn container_sandbox_after_start(
    active: bool,
    request: &ContainerSandboxRequest,
) -> Option<String> {
    let wanted = *request == ContainerSandboxRequest::On;
    match (active, wanted) {
        (true, false) => Some(
            "WARNING — container-sandbox was turned on when hotl started and stays on until it \
             exits: no kernel sandbox is applied. Outside bypass mode every shell command asks \
             first."
                .into(),
        ),
        (false, true) => Some(
            "WARNING — HOTL_SANDBOX=container-sandbox is decided when hotl starts — restart to \
             turn it on. The kernel sandbox stays in charge."
                .into(),
        ),
        _ => None,
    }
}

pub(crate) fn container_sandbox_warnings(
    exists: impl Fn(&std::path::Path) -> bool + Copy,
    cgroup: &str,
) -> Vec<String> {
    let mut out = vec![
        "WARNING — container-sandbox: no kernel sandbox is applied and shell commands have no \
         write limit. Use this only inside a disposable container."
            .to_string(),
    ];
    if let Some(socket) = hotl_tools::sandbox::container_daemon_socket(exists) {
        out.push(format!(
            "WARNING — container-sandbox: {socket} is reachable, so a command can use it to \
             leave the container"
        ));
    }
    if !hotl_tools::sandbox::container_signs(exists, cgroup) {
        out.push(
            "WARNING — container-sandbox: nothing here looks like a container. If this is your \
             own machine, unset HOTL_SANDBOX."
                .to_string(),
        );
    }
    out
}
