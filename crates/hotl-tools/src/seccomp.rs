use std::collections::BTreeMap;
use std::sync::OnceLock;

use seccompiler::{
    sock_filter, BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition,
    SeccompFilter, SeccompRule, TargetArch,
};

const RET_EPERM: u32 = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;
const LOAD_WORD: u16 = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
const JUMP_GE: u16 = (libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K) as u16;
const RETURN: u16 = (libc::BPF_RET | libc::BPF_K) as u16;
const X32_SYSCALL_BIT: u32 = 0x4000_0000;
const SOCK_TYPE_MASK: u64 = 0xf;

pub(crate) struct NetFilter {
    programs: [BpfProgram; 2],
}

impl NetFilter {
    pub(crate) fn build() -> Result<Self, String> {
        let arch = TargetArch::try_from(std::env::consts::ARCH)
            .map_err(|_| format!("no system call filter for {}", std::env::consts::ARCH))?;
        let sockets = program(
            BTreeMap::from([(libc::SYS_socket, socket_rules()?)]),
            SeccompAction::Errno(libc::EACCES as u32),
            arch,
        )?;
        let io_uring = program(
            BTreeMap::from([(libc::SYS_io_uring_setup, Vec::new())]),
            SeccompAction::Errno(libc::EPERM as u32),
            arch,
        )?;
        Ok(Self {
            programs: [sockets, io_uring],
        })
    }

    pub(crate) fn install(&self) -> std::io::Result<()> {
        for program in &self.programs {
            let fprog = libc::sock_fprog {
                len: program.len() as u16,
                filter: program.as_ptr() as *mut libc::sock_filter,
            };
            let rc = unsafe {
                libc::syscall(
                    libc::SYS_seccomp,
                    libc::SECCOMP_SET_MODE_FILTER,
                    0,
                    &fprog as *const libc::sock_fprog,
                )
            };
            if rc != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(())
    }

    #[cfg(test)]
    fn programs(&self) -> &[BpfProgram; 2] {
        &self.programs
    }
}

fn condition(arg: u8, op: SeccompCmpOp, value: u64) -> Result<SeccompCondition, String> {
    SeccompCondition::new(arg, SeccompCmpArgLen::Dword, op, value).map_err(|e| e.to_string())
}

const ALLOWED_FAMILIES: [i32; 4] = [
    libc::AF_UNIX,
    libc::AF_NETLINK,
    libc::AF_INET,
    libc::AF_INET6,
];

fn socket_rules() -> Result<Vec<SeccompRule>, String> {
    let mut rules = vec![rule(
        ALLOWED_FAMILIES
            .iter()
            .map(|family| condition(0, SeccompCmpOp::Ne, *family as u64))
            .collect::<Result<_, _>>()?,
    )?];
    for domain in [libc::AF_INET, libc::AF_INET6] {
        let family = || condition(0, SeccompCmpOp::Eq, domain as u64);
        let not_stream = [(0x2, 0x2), (0x4, 0x4), (0x8, 0x8), (SOCK_TYPE_MASK, 0)];
        for (mask, value) in not_stream {
            rules.push(rule(vec![
                family()?,
                condition(1, SeccompCmpOp::MaskedEq(mask), value)?,
            ])?);
        }
        rules.push(rule(vec![
            family()?,
            condition(2, SeccompCmpOp::Ne, 0)?,
            condition(2, SeccompCmpOp::Ne, libc::IPPROTO_TCP as u64)?,
        ])?);
    }
    Ok(rules)
}

fn rule(conditions: Vec<SeccompCondition>) -> Result<SeccompRule, String> {
    SeccompRule::new(conditions).map_err(|e| e.to_string())
}

fn program(
    rules: BTreeMap<i64, Vec<SeccompRule>>,
    on_match: SeccompAction,
    arch: TargetArch,
) -> Result<BpfProgram, String> {
    let filter = SeccompFilter::new(rules, SeccompAction::Allow, on_match, arch)
        .map_err(|e| e.to_string())?;
    let mut program: BpfProgram = filter
        .try_into()
        .map_err(|e: seccompiler::BackendError| e.to_string())?;
    let arch_refusal = program
        .get_mut(2)
        .filter(|i| i.code == RETURN && i.k == libc::SECCOMP_RET_KILL_PROCESS)
        .ok_or("the compiled filter does not start with the architecture check")?;
    arch_refusal.k = RET_EPERM;
    if arch == TargetArch::x86_64 {
        program.splice(
            3..3,
            [
                sock_filter {
                    code: LOAD_WORD,
                    jt: 0,
                    jf: 0,
                    k: 0,
                },
                sock_filter {
                    code: JUMP_GE,
                    jt: 0,
                    jf: 1,
                    k: X32_SYSCALL_BIT,
                },
                sock_filter {
                    code: RETURN,
                    jt: 0,
                    jf: 0,
                    k: RET_EPERM,
                },
            ],
        );
    }
    Ok(program)
}

pub(crate) fn net_filter() -> Option<&'static NetFilter> {
    status().as_ref().ok()
}

pub(crate) fn udp_blocked() -> Result<(), String> {
    status().as_ref().map(|_| ()).map_err(Clone::clone)
}

fn status() -> &'static Result<NetFilter, String> {
    static STATUS: OnceLock<Result<NetFilter, String>> = OnceLock::new();
    STATUS.get_or_init(|| {
        let filter = NetFilter::build()?;
        probe(&filter)?;
        Ok(filter)
    })
}

fn probe(filter: &NetFilter) -> Result<(), String> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("the filter probe could not listen: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("the filter probe could not listen: {e}"))?
        .port();
    let addr = libc::sockaddr_in {
        sin_family: libc::AF_INET as libc::sa_family_t,
        sin_port: port.to_be(),
        sin_addr: libc::in_addr {
            s_addr: u32::from(std::net::Ipv4Addr::LOCALHOST).to_be(),
        },
        sin_zero: [0; 8],
    };
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(format!(
            "the filter probe could not start: {}",
            std::io::Error::last_os_error()
        ));
    }
    if pid == 0 {
        let code = probe_child(filter, &addr);
        unsafe { libc::_exit(code) };
    }
    let code = wait_for(pid);
    drop(listener);
    match code {
        Some(0) => Ok(()),
        Some(1) => Err("the system call filter could not be installed".into()),
        Some(2) => Err("the system call filter did not refuse a UDP socket".into()),
        Some(3) => Err("the system call filter refused a TCP connection".into()),
        Some(other) => Err(format!("the filter probe failed with code {other}")),
        None => Err("the filter probe did not finish".into()),
    }
}

fn probe_child(filter: &NetFilter, addr: &libc::sockaddr_in) -> i32 {
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return 1;
    }
    if filter.install().is_err() {
        return 1;
    }
    let udp = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
    if udp >= 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::EACCES) {
        return 2;
    }
    let tcp = unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) };
    if tcp < 0 {
        return 3;
    }
    let rc = unsafe {
        libc::connect(
            tcp,
            (addr as *const libc::sockaddr_in).cast(),
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        return 3;
    }
    0
}

#[allow(clippy::disallowed_methods)]
fn wait_for(pid: libc::pid_t) -> Option<i32> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let mut status = 0;
        let rc = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if rc == pid {
            return libc::WIFEXITED(status).then(|| libc::WEXITSTATUS(status));
        }
        if rc < 0 {
            return None;
        }
        if std::time::Instant::now() >= deadline {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, &mut status, 0);
            }
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_from_another_architecture_is_refused_not_killed() {
        let filter = NetFilter::build().expect("this architecture has a filter");
        for program in filter.programs() {
            assert_eq!(program[0].code, LOAD_WORD);
            assert_eq!(program[0].k, 4);
            assert_eq!(program[2].code, RETURN);
            assert_eq!(program[2].k, RET_EPERM);
            assert!(program
                .iter()
                .all(|i| !(i.code == RETURN && i.k == libc::SECCOMP_RET_KILL_PROCESS)));
        }
    }

    #[test]
    fn the_start_up_probe_passes_here() {
        assert_eq!(udp_blocked(), Ok(()));
        assert!(net_filter().is_some());
    }
}
