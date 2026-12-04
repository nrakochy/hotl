use std::fs::File;
use std::io;

#[cfg(unix)]
pub fn try_lock_exclusive(file: &File) -> io::Result<bool> {
    use std::os::unix::io::AsRawFd;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    if err.kind() == io::ErrorKind::WouldBlock {
        Ok(false)
    } else {
        Err(err)
    }
}

#[cfg(unix)]
pub fn unlock(file: &File) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(windows)]
const LOCK_OFFSET: u64 = 0x7FFF_FFFF_FFFF_0000;

#[cfg(windows)]
fn lock_region() -> windows_sys::Win32::System::IO::OVERLAPPED {
    let mut overlapped: windows_sys::Win32::System::IO::OVERLAPPED = unsafe { std::mem::zeroed() };
    overlapped.Anonymous.Anonymous.Offset = LOCK_OFFSET as u32;
    overlapped.Anonymous.Anonymous.OffsetHigh = (LOCK_OFFSET >> 32) as u32;
    overlapped
}

#[cfg(windows)]
pub fn try_lock_exclusive(file: &File) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{ERROR_IO_PENDING, ERROR_LOCK_VIOLATION};
    use windows_sys::Win32::Storage::FileSystem::{
        LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
    };
    let mut overlapped = lock_region();
    let ok = unsafe {
        LockFileEx(
            file.as_raw_handle() as _,
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut overlapped,
        )
    };
    if ok != 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(code) if code == ERROR_LOCK_VIOLATION as i32 || code == ERROR_IO_PENDING as i32 => {
            Ok(false)
        }
        _ => Err(err),
    }
}

#[cfg(windows)]
pub fn unlock(file: &File) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
    let mut overlapped = lock_region();
    let ok = unsafe { UnlockFileEx(file.as_raw_handle() as _, 0, 1, 0, &mut overlapped) };
    if ok != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(any(unix, windows)))]
pub fn try_lock_exclusive(_file: &File) -> io::Result<bool> {
    Err(crate::Unsupported::new("file locks", "this platform has no advisory file lock").into())
}

#[cfg(not(any(unix, windows)))]
pub fn unlock(_file: &File) -> io::Result<()> {
    Err(crate::Unsupported::new("file locks", "this platform has no advisory file lock").into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Clock as _;

    struct Scratch(std::path::PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn a_file(name: &str) -> (Scratch, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "hotl-filelock-{name}-{}-{:x}",
            std::process::id(),
            crate::SystemClock.now_ms()
        ));
        std::fs::write(&path, b"line\n").unwrap();
        (Scratch(path.clone()), path)
    }

    #[test]
    fn a_second_handle_cannot_take_a_held_lock() {
        let (_dir, path) = a_file("held");
        let first = File::open(&path).unwrap();
        let second = File::open(&path).unwrap();
        assert!(try_lock_exclusive(&first).unwrap());
        assert!(!try_lock_exclusive(&second).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), b"line\n");
    }

    const ALONE: &str = "HOTL_TEST_FILELOCK_ALONE";

    fn runs_alone(test: &str) -> bool {
        if std::env::var_os(ALONE).is_some() {
            return true;
        }
        let name = format!("filelock::tests::{test}");
        let mut rerun = std::process::Command::new(std::env::current_exe().unwrap());
        rerun
            .args(["--exact", &name, "--test-threads=1", "--nocapture"])
            .env(ALONE, "1");
        let run = crate::git::run_within(rerun, std::time::Duration::from_secs(60)).unwrap();
        let stdout = String::from_utf8_lossy(&run.stdout);
        assert!(
            run.status.success() && stdout.contains("test result: ok. 1 passed"),
            "{name} failed in its own process:\n{stdout}\n{}",
            String::from_utf8_lossy(&run.stderr)
        );
        false
    }

    #[test]
    fn the_lock_is_free_again_after_the_first_handle_closes() {
        if !runs_alone("the_lock_is_free_again_after_the_first_handle_closes") {
            return;
        }
        let (_dir, path) = a_file("free");
        let first = File::open(&path).unwrap();
        assert!(try_lock_exclusive(&first).unwrap());
        drop(first);
        let second = File::open(&path).unwrap();
        assert!(try_lock_exclusive(&second).unwrap());
        unlock(&second).unwrap();
        let third = File::open(&path).unwrap();
        assert!(try_lock_exclusive(&third).unwrap());
    }
}
