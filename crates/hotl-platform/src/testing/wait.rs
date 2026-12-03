use std::time::{Duration, Instant};

pub const LIMIT: Duration = Duration::from_secs(30);

const STEP: Duration = Duration::from_millis(10);

pub async fn value<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + LIMIT;
    loop {
        if let Some(found) = probe() {
            return found;
        }
        assert!(
            Instant::now() < deadline,
            "waited {LIMIT:?} and {what} never happened"
        );
        tokio::time::sleep(STEP).await;
    }
}

pub async fn until(what: &str, mut done: impl FnMut() -> bool) {
    value(what, || done().then_some(())).await
}

pub fn value_blocking<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + LIMIT;
    loop {
        if let Some(found) = probe() {
            return found;
        }
        assert!(
            Instant::now() < deadline,
            "waited {LIMIT:?} and {what} never happened"
        );
        std::thread::sleep(STEP);
    }
}

pub fn until_blocking(what: &str, mut done: impl FnMut() -> bool) {
    value_blocking(what, || done().then_some(()))
}

pub fn pid_in(file: &std::path::Path) -> Option<i32> {
    std::fs::read_to_string(file)
        .ok()?
        .trim()
        .parse()
        .ok()
        .filter(|pid: &i32| *pid > 0)
}

#[cfg(all(unix, not(target_os = "linux")))]
pub fn group_is_gone(pgid: i32) -> bool {
    unsafe { libc::kill(-pgid, 0) != 0 }
}

#[cfg(target_os = "linux")]
pub fn group_is_gone(pgid: i32) -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return unsafe { libc::kill(-pgid, 0) != 0 };
    };
    !entries.filter_map(Result::ok).any(|entry| {
        std::fs::read_to_string(entry.path().join("stat"))
            .is_ok_and(|stat| live_member_of(&stat, pgid))
    })
}

#[cfg(any(test, target_os = "linux"))]
fn live_member_of(stat: &str, pgid: i32) -> bool {
    let Some((_, after_name)) = stat.rsplit_once(')') else {
        return false;
    };
    let mut fields = after_name.split_whitespace();
    let state = fields.next();
    let group = fields.nth(1).and_then(|g| g.parse::<i32>().ok());
    group == Some(pgid) && !matches!(state, Some("Z" | "X" | "x"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn value_returns_the_first_answer() {
        let mut calls = 0;
        let got = value("the third call", || {
            calls += 1;
            (calls == 3).then_some(calls)
        })
        .await;
        assert_eq!(got, 3);
    }

    #[test]
    fn until_blocking_returns_once_the_condition_holds() {
        let mut calls = 0;
        until_blocking("the second call", || {
            calls += 1;
            calls == 2
        });
        assert_eq!(calls, 2);
    }

    #[test]
    fn pid_in_reads_a_written_pid_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pid");
        assert_eq!(pid_in(&file), None);
        std::fs::write(&file, "").unwrap();
        assert_eq!(pid_in(&file), None);
        std::fs::write(&file, "4242\n").unwrap();
        assert_eq!(pid_in(&file), Some(4242));
    }

    #[cfg(unix)]
    #[test]
    fn a_group_with_a_live_member_is_not_gone() {
        let me = unsafe { libc::getpgrp() };
        assert!(!group_is_gone(me));
    }

    #[test]
    fn a_stat_line_counts_only_a_living_member_of_the_group() {
        assert!(live_member_of("41 (sh) S 1 77 77 0 -1", 77));
        assert!(live_member_of("41 (a (b) c) R 1 77 77 0 -1", 77));
        assert!(!live_member_of("41 (sh) Z 1 77 77 0 -1", 77));
        assert!(!live_member_of("41 (sh) S 1 78 78 0 -1", 77));
        assert!(!live_member_of("garbage", 77));
    }

    #[cfg(unix)]
    #[test]
    fn a_group_holding_only_an_unreaped_zombie_is_gone() {
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .process_group(0)
            .spawn()
            .unwrap();
        let pgid = child.id() as i32;
        until_blocking("a group holding only a zombie to read as gone", || {
            group_is_gone(pgid)
        });
        child.wait().unwrap();
    }
}
