use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::builtins::{collect_merged_into, kill_tree, Reaper, BASH_MAX_OUTPUT, BASH_OUTPUT_SLACK};

const KILLED_DRAIN_GRACE: Duration = Duration::from_millis(500);

const CAPTURE_CAP: usize = BASH_MAX_OUTPUT + BASH_OUTPUT_SLACK;

#[derive(Debug)]
pub(crate) enum RunEnd {
    Exited(std::process::ExitStatus),
    TimedOut,
    Cancelled,
    WaitFailed(String),
}

#[derive(Debug)]
pub(crate) struct MergedRun {
    pub bytes: Vec<u8>,
    pub end: RunEnd,
}

pub(crate) async fn run_merged(
    child: tokio::process::Child,
    pipe: std::io::PipeReader,
    reaper: &Reaper,
    limit: Duration,
    cancel: &CancellationToken,
    progress: Option<(crate::ProgressSink, Arc<AtomicBool>)>,
) -> MergedRun {
    let buf = Arc::new(Mutex::new(Vec::new()));
    let wait = collect_merged_into(child, pipe, CAPTURE_CAP, progress, buf.clone());
    tokio::pin!(wait);
    let end = tokio::select! {
        result = &mut wait => {
            let end = match result {
                Ok(status) => RunEnd::Exited(status),
                Err(e) => RunEnd::WaitFailed(e.to_string()),
            };
            return MergedRun { bytes: take(&buf), end };
        }
        _ = tokio::time::sleep(limit) => RunEnd::TimedOut,
        _ = cancel.cancelled() => RunEnd::Cancelled,
    };
    kill_tree(reaper);
    let _ = tokio::time::timeout(KILLED_DRAIN_GRACE, &mut wait).await;
    MergedRun {
        bytes: take(&buf),
        end,
    }
}

fn take(buf: &Mutex<Vec<u8>>) -> Vec<u8> {
    std::mem::take(&mut *buf.lock().unwrap_or_else(PoisonError::into_inner))
}
