use std::path::Path;
use std::sync::OnceLock;

use crate::net::EgressPolicy;
use crate::sandbox::{Automation, SandboxStatus, UnixSockets};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Posture {
    pub sandbox_request: Option<String>,
    pub unix_sockets: UnixSockets,
    pub automation: Automation,
    pub proxy_auth: bool,
    pub allow_metadata: bool,
    pub scrub_extra: Option<String>,
    pub scrub_strict: bool,
    pub force_descend: bool,
}

impl Default for Posture {
    fn default() -> Self {
        Self::from_lookup(|_| None)
    }
}

impl Posture {
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let is = |name: &str, value: &str| lookup(name).is_some_and(|v| v == value);
        Self {
            sandbox_request: lookup("HOTL_SANDBOX").filter(|v| !v.is_empty()),
            unix_sockets: if is("HOTL_UNIX_SOCKETS", "open") {
                UnixSockets::Open
            } else {
                UnixSockets::DenyDaemons
            },
            automation: if is("HOTL_MACOS_AUTOMATION", "allow") {
                Automation::Allow
            } else {
                Automation::Deny
            },
            proxy_auth: !is("HOTL_PROXY_AUTH", "off"),
            allow_metadata: is("HOTL_WEB_ALLOW_METADATA", "1"),
            scrub_extra: lookup("HOTL_SCRUB_ENV").filter(|v| !v.is_empty()),
            scrub_strict: lookup("HOTL_SCRUB_ENV_STRICT").as_deref() != Some("0"),
            force_descend: lookup("HOTL_FSGUARD_FORCE_DESCEND")
                .is_some_and(|v| !v.is_empty() && v != "0"),
        }
    }

    pub fn from_env() -> Self {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    pub fn sandbox_off(&self) -> bool {
        self.sandbox_request.as_deref() == Some("off")
    }

    pub fn best_effort(&self) -> bool {
        self.sandbox_request.as_deref() == Some("best-effort")
    }

    pub fn start_warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        if !self.scrub_strict {
            out.push(
                "WARNING — HOTL_SCRUB_ENV_STRICT=0: secret-looking variables reach shell \
                 commands, hooks and MCP servers."
                    .to_string(),
            );
        }
        if !self.proxy_auth {
            out.push(
                "WARNING — HOTL_PROXY_AUTH=off: any local program can use the egress proxy \
                 without its password."
                    .to_string(),
            );
        }
        if self.allow_metadata {
            out.push(
                "WARNING — HOTL_WEB_ALLOW_METADATA=1: web_fetch may reach the cloud metadata \
                 address."
                    .to_string(),
            );
        }
        out
    }

    pub fn rows(&self, pass_env: &[String]) -> Vec<String> {
        let list = |items: &[String]| {
            if items.is_empty() {
                "none".to_string()
            } else {
                items.join(", ")
            }
        };
        let extra: Vec<String> = self
            .scrub_extra
            .as_deref()
            .unwrap_or("")
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        vec![
            format!(
                "sandbox request: {}",
                match &self.sandbox_request {
                    Some(v) => format!("HOTL_SANDBOX={v}"),
                    None => "not set".to_string(),
                }
            ),
            format!(
                "container and other unix sockets: {}",
                match self.unix_sockets {
                    UnixSockets::DenyDaemons => "daemon sockets blocked",
                    UnixSockets::Open => "open (HOTL_UNIX_SOCKETS=open)",
                }
            ),
            format!(
                "macOS automation: {}",
                match self.automation {
                    Automation::Deny => "blocked",
                    Automation::Allow => "allowed (HOTL_MACOS_AUTOMATION=allow)",
                }
            ),
            format!(
                "network proxy password: {}",
                if self.proxy_auth {
                    "required"
                } else {
                    "off (HOTL_PROXY_AUTH=off)"
                }
            ),
            format!(
                "web_fetch of cloud metadata addresses: {}",
                if self.allow_metadata {
                    "allowed (HOTL_WEB_ALLOW_METADATA=1)"
                } else {
                    "refused"
                }
            ),
            format!(
                "secret-looking variables: {}",
                if self.scrub_strict {
                    "hidden from shell commands"
                } else {
                    "passed (HOTL_SCRUB_ENV_STRICT=0)"
                }
            ),
            format!("also hidden by HOTL_SCRUB_ENV: {}", list(&extra)),
            format!("passed by [sandbox] pass_env: {}", list(pass_env)),
            format!(
                "file guard: {}",
                if self.force_descend {
                    "step-by-step walk forced (HOTL_FSGUARD_FORCE_DESCEND)"
                } else {
                    "normal"
                }
            ),
        ]
    }
}

static POSTURE: OnceLock<Posture> = OnceLock::new();

pub fn init(posture: Posture) {
    let _ = POSTURE.set(posture);
}

pub fn posture() -> &'static Posture {
    read_once(&POSTURE, |name| std::env::var(name).ok())
}

fn read_once(cell: &OnceLock<Posture>, lookup: impl Fn(&str) -> Option<String>) -> &Posture {
    cell.get_or_init(|| Posture::from_lookup(lookup))
}

pub const PROTECTED_NAMES: &[&str] = &[
    ".git/hooks",
    ".git/config",
    ".github/workflows",
    ".cargo",
    ".hotl",
    ".claude",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gap {
    pub name: &'static str,
    pub detail: String,
}

pub struct HostFacts<'a> {
    pub os: &'a str,
    pub status: &'a SandboxStatus,
    pub unix_sockets: UnixSockets,
    pub daemon_socket: Option<&'a Path>,
    pub egress: &'a EgressPolicy,
    pub udp: Result<(), String>,
}

pub fn not_covered(facts: &HostFacts) -> Vec<Gap> {
    let mut gaps = Vec::new();
    match facts.status {
        SandboxStatus::Enforced(_) => {}
        SandboxStatus::ContainerSandbox => {
            gaps.push(Gap {
                name: "kernel sandbox",
                detail: "none (container-sandbox): the container is the only limit on shell \
                         commands"
                    .into(),
            });
            return gaps;
        }
        _ => {
            gaps.push(Gap {
                name: "kernel sandbox",
                detail: "none on this system: each shell command is limited only by the ask".into(),
            });
            return gaps;
        }
    }
    let macos = facts.os == "macos";
    let linux = facts.os == "linux";
    if !macos {
        gaps.push(Gap {
            name: "protected sub-paths",
            detail: format!(
                "a shell command can write {}; only the ask guards them",
                PROTECTED_NAMES.join(", ")
            ),
        });
    }
    if facts.unix_sockets == UnixSockets::Open {
        gaps.push(Gap {
            name: "container sockets",
            detail: "HOTL_UNIX_SOCKETS=open lets a shell command reach the Docker or podman \
                     socket, and through it a container with no limits"
                .into(),
        });
    } else if let Some(socket) = facts.daemon_socket.filter(|_| linux) {
        gaps.push(Gap {
            name: "container sockets",
            detail: format!(
                "{} can be reached, and through it a container with no limits",
                socket.display()
            ),
        });
    }
    if linux && !matches!(facts.egress, EgressPolicy::Open) {
        if let Err(reason) = &facts.udp {
            gaps.push(Gap {
                name: "UDP",
                detail: format!("not blocked ({reason}); only TCP is limited"),
            });
        }
    }
    if linux && matches!(facts.egress, EgressPolicy::Allowlist(_)) {
        gaps.push(Gap {
            name: "proxy-port reach",
            detail: "a shell command can reach any host on the proxy's port, not only the \
                     allowed ones"
                .into(),
        });
    }
    if !macos && !linux {
        gaps.push(Gap {
            name: "hard links",
            detail: "not tested on this system; a hard link may reach a file the read block \
                     names"
                .into(),
        });
    }
    gaps
}

pub fn not_covered_line(gaps: &[Gap]) -> Option<String> {
    if gaps.is_empty() {
        return None;
    }
    let names: Vec<&str> = gaps.iter().map(|g| g.name).collect();
    Some(format!(
        "not covered by the sandbox here: {} (hotl doctor says more)",
        names.join(", ")
    ))
}

pub fn not_covered_here() -> &'static [Gap] {
    static GAPS: OnceLock<Vec<Gap>> = OnceLock::new();
    GAPS.get_or_init(|| {
        let status = crate::sandbox::probe();
        let egress = crate::net::policy();
        not_covered(&HostFacts {
            os: std::env::consts::OS,
            status: &status,
            unix_sockets: posture().unix_sockets,
            daemon_socket: crate::sandbox::reachable_daemon_socket(),
            egress,
            udp: if matches!(egress, EgressPolicy::Open) {
                Ok(())
            } else {
                crate::sandbox::udp_filter_status()
            },
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_switch_that_weakens_a_default_is_named_at_start() {
        let from = |pairs: &'static [(&'static str, &'static str)]| {
            Posture::from_lookup(|name| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| v.to_string())
            })
        };
        assert!(Posture::default().start_warnings().is_empty());
        let warnings = from(&[
            ("HOTL_SCRUB_ENV_STRICT", "0"),
            ("HOTL_PROXY_AUTH", "off"),
            ("HOTL_WEB_ALLOW_METADATA", "1"),
        ])
        .start_warnings();
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        for name in [
            "HOTL_SCRUB_ENV_STRICT=0",
            "HOTL_PROXY_AUTH=off",
            "HOTL_WEB_ALLOW_METADATA=1",
        ] {
            assert!(
                warnings
                    .iter()
                    .any(|w| w.starts_with("WARNING — ") && w.contains(name)),
                "{name}: {warnings:?}"
            );
        }
    }

    #[test]
    fn the_posture_is_read_once() {
        let source = std::sync::Mutex::new(vec![
            ("HOTL_UNIX_SOCKETS", "open"),
            ("HOTL_PROXY_AUTH", "off"),
            ("HOTL_SANDBOX", "best-effort"),
        ]);
        let lookup = |name: &str| {
            source
                .lock()
                .unwrap()
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v.to_string())
        };
        let cell = OnceLock::new();
        let first = read_once(&cell, lookup).clone();
        assert_eq!(first.unix_sockets, UnixSockets::Open);
        assert!(!first.proxy_auth);
        assert!(first.best_effort());
        *source.lock().unwrap() = vec![("HOTL_SANDBOX", "off")];
        assert_eq!(
            Posture::from_lookup(lookup).unix_sockets,
            UnixSockets::DenyDaemons
        );
        let second = read_once(&cell, lookup);
        assert_eq!(&first, second);
    }

    #[test]
    fn an_unset_environment_is_the_hardened_posture() {
        let p = Posture::default();
        assert_eq!(p.sandbox_request, None);
        assert_eq!(p.unix_sockets, UnixSockets::DenyDaemons);
        assert_eq!(p.automation, Automation::Deny);
        assert!(p.proxy_auth);
        assert!(!p.allow_metadata);
        assert!(p.scrub_strict);
        assert!(!p.force_descend);
    }

    fn facts<'a>(
        os: &'a str,
        status: &'a SandboxStatus,
        egress: &'a EgressPolicy,
        daemon_socket: Option<&'a Path>,
        udp: Result<(), String>,
    ) -> HostFacts<'a> {
        HostFacts {
            os,
            status,
            unix_sockets: UnixSockets::DenyDaemons,
            daemon_socket,
            egress,
            udp,
        }
    }

    fn names(gaps: &[Gap]) -> Vec<&'static str> {
        gaps.iter().map(|g| g.name).collect()
    }

    #[test]
    fn macos_with_seatbelt_has_nothing_to_list() {
        let status = SandboxStatus::Enforced("seatbelt");
        let gaps = not_covered(&facts(
            "macos",
            &status,
            &EgressPolicy::Off,
            None,
            Err("x".into()),
        ));
        assert!(gaps.is_empty(), "{gaps:?}");
        assert_eq!(not_covered_line(&gaps), None);
    }

    #[test]
    fn linux_lists_each_gap_it_has() {
        let status = SandboxStatus::Enforced("landlock");
        let socket = Path::new("/var/run/docker.sock");
        let allow = EgressPolicy::Allowlist(vec!["github.com".into()]);
        let gaps = not_covered(&facts(
            "linux",
            &status,
            &allow,
            Some(socket),
            Err("no seccomp".into()),
        ));
        assert_eq!(
            names(&gaps),
            [
                "protected sub-paths",
                "container sockets",
                "UDP",
                "proxy-port reach"
            ]
        );
        assert!(gaps[1]
            .detail
            .starts_with("/var/run/docker.sock can be reached"));
        assert_eq!(
            not_covered_line(&gaps).unwrap(),
            "not covered by the sandbox here: protected sub-paths, container sockets, UDP, \
             proxy-port reach (hotl doctor says more)"
        );
        let open = not_covered(&facts("linux", &status, &EgressPolicy::Open, None, Ok(())));
        assert_eq!(names(&open), ["protected sub-paths"]);
    }

    #[test]
    fn no_kernel_sandbox_is_one_gap() {
        for status in [
            SandboxStatus::Unavailable("none".into()),
            SandboxStatus::Disabled,
            SandboxStatus::ContainerSandbox,
        ] {
            let gaps = not_covered(&facts(
                "windows",
                &status,
                &EgressPolicy::Open,
                None,
                Ok(()),
            ));
            assert_eq!(names(&gaps), ["kernel sandbox"]);
        }
        let status = SandboxStatus::Enforced("appcontainer");
        let gaps = not_covered(&facts(
            "windows",
            &status,
            &EgressPolicy::Open,
            None,
            Ok(()),
        ));
        assert_eq!(names(&gaps), ["protected sub-paths", "hard links"]);
    }

    #[test]
    fn open_unix_sockets_are_a_gap_on_every_system() {
        let status = SandboxStatus::Enforced("seatbelt");
        let mut f = facts("macos", &status, &EgressPolicy::Open, None, Ok(()));
        f.unix_sockets = UnixSockets::Open;
        assert_eq!(names(&not_covered(&f)), ["container sockets"]);
    }
}
