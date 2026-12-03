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

#[cfg(unix)]
pub fn group_is_gone(pgid: i32) -> bool {
    unsafe { libc::kill(-pgid, 0) != 0 }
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
}
