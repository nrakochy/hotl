use std::io::Write;
use std::path::{Path, PathBuf};

use hotl_store::retention::{delete_session, DeleteError};
use hotl_store::SessionSummary;

use crate::run_status::RunStatus;

pub(crate) const USAGE: &str = "usage: hotl sessions [--json] [--here] [-n N | --all]\n       hotl sessions rm <session> [--yes] [--dry-run] [--with-descendants]\n  list saved sessions, newest first, 20 unless -n N or --all; --here keeps the\n  ones started in this folder; --json prints one JSON object per line.\n  rm deletes one session (an id prefix, a name or @last) with its saved files.\n  --dry-run lists what would go; --yes skips the question on a terminal and is\n  needed off one; --with-descendants also deletes sessions resumed or forked\n  from it.";

const DEFAULT_ROWS: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ListArgs {
    pub json: bool,
    pub here: bool,
    pub limit: Option<usize>,
}

impl Default for ListArgs {
    fn default() -> Self {
        Self {
            json: false,
            here: false,
            limit: Some(DEFAULT_ROWS),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RmArgs {
    pub session: String,
    pub yes: bool,
    pub dry_run: bool,
    pub with_descendants: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Command {
    List(ListArgs),
    Rm(RmArgs),
}

pub(crate) fn parse(args: &[String]) -> Result<Command, String> {
    if args.first().map(String::as_str) == Some("rm") {
        return parse_rm(&args[1..]).map(Command::Rm);
    }
    let mut list = ListArgs::default();
    let mut counted = false;
    let mut all = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--json" => list.json = true,
            "--here" => list.here = true,
            "--all" => all = true,
            "-n" => {
                list.limit = Some(
                    it.next()
                        .and_then(|v| v.parse::<usize>().ok())
                        .ok_or("-n needs a whole number of sessions")?,
                );
                counted = true;
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    if all && counted {
        return Err("-n and --all do not go together".into());
    }
    if all {
        list.limit = None;
    }
    Ok(Command::List(list))
}

fn parse_rm(args: &[String]) -> Result<RmArgs, String> {
    let mut rm = RmArgs::default();
    let mut session = None;
    for a in args {
        match a.as_str() {
            "--yes" | "-y" => rm.yes = true,
            "--dry-run" => rm.dry_run = true,
            "--with-descendants" => rm.with_descendants = true,
            flag if flag.starts_with('-') && flag != "-" => {
                return Err(format!("unknown argument `{flag}`"))
            }
            word if session.is_none() => session = Some(word.to_string()),
            extra => return Err(format!("unknown argument `{extra}`")),
        }
    }
    rm.session = session.ok_or("rm needs a session: an id prefix, a name or @last")?;
    Ok(rm)
}

pub(crate) fn sessions_main(args: &[String]) -> i32 {
    let command = match parse(args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("hotl sessions: {e}\n{USAGE}");
            return 2;
        }
    };
    let data_dir = crate::agent::paths::data_dir();
    let live = crate::run_status::read_live();
    match command {
        Command::List(list_args) => {
            let here = if list_args.here {
                std::env::current_dir().ok()
            } else {
                None
            };
            list(
                &data_dir.join("sessions"),
                &list_args,
                &live,
                here.as_deref(),
                &mut std::io::stdout(),
            )
        }
        Command::Rm(rm_args) => {
            let tty = {
                use std::io::IsTerminal;
                std::io::stdin().is_terminal()
            };
            let mut ask = |question: &str| -> bool {
                eprint!("{question}");
                let mut line = String::new();
                if std::io::stdin().read_line(&mut line).is_err() {
                    return false;
                }
                matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
            };
            rm(
                &data_dir,
                &rm_args,
                &live,
                tty,
                &mut ask,
                &mut std::io::stdout(),
                &mut std::io::stderr(),
            )
        }
    }
}

fn run_of<'a>(live: &'a [RunStatus], id: &str) -> Option<&'a RunStatus> {
    live.iter().find(|r| r.session_id == id)
}

fn folder(cwd: Option<&str>) -> String {
    cwd.and_then(|c| Path::new(c).file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "-".to_string())
}

fn same_folder(recorded: &str, here: &Path) -> bool {
    let recorded = Path::new(recorded);
    if recorded == here {
        return true;
    }
    let canon = |p: &Path| dunce::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    canon(recorded) == canon(here)
}

fn modified_ms(s: &SessionSummary) -> u64 {
    s.modified
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub(crate) fn list(
    sessions_dir: &Path,
    args: &ListArgs,
    live: &[RunStatus],
    here: Option<&Path>,
    out: &mut dyn Write,
) -> i32 {
    let all = crate::agent::session::lineage::sessions_newest_first(sessions_dir);
    if all.is_empty() {
        let _ = writeln!(out, "no sessions yet.");
        return 0;
    }
    let shown: Vec<&SessionSummary> = all
        .iter()
        .filter(|s| match here {
            Some(dir) => s.cwd.as_deref().is_some_and(|c| same_folder(c, dir)),
            None => true,
        })
        .take(args.limit.unwrap_or(usize::MAX))
        .collect();
    if args.json {
        for s in shown {
            let line = serde_json::json!({
                "id": s.id,
                "name": s.name,
                "title": s.title,
                "cwd": s.cwd,
                "branch": s.worktree.as_ref().map(|(_, b)| b),
                "modified_ms": modified_ms(s),
                "parent": s.parent,
                "running": run_of(live, &s.id).is_some(),
            });
            let _ = writeln!(out, "{line}");
        }
        return 0;
    }
    if shown.is_empty() {
        let _ = writeln!(out, "no sessions were started in this folder.");
        return 0;
    }
    let rows: Vec<[String; 6]> = shown
        .iter()
        .map(|s| {
            [
                s.id.clone(),
                crate::tui::picker_label(s.name.clone(), s.title.clone())
                    .unwrap_or_else(|| "-".to_string()),
                folder(s.cwd.as_deref()),
                s.worktree
                    .as_ref()
                    .map(|(_, b)| b.clone())
                    .unwrap_or_else(|| "-".to_string()),
                crate::tui::age(s.modified),
                if run_of(live, &s.id).is_some() {
                    "running".to_string()
                } else {
                    String::new()
                },
            ]
        })
        .collect();
    let mut widths = [0usize; 6];
    for row in &rows {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.chars().count());
        }
    }
    for row in &rows {
        let mut line = String::new();
        for (i, cell) in row.iter().enumerate() {
            if i > 0 {
                line.push_str("  ");
            }
            line.push_str(cell);
            if i + 1 < row.len() {
                line.push_str(&" ".repeat(widths[i] - cell.chars().count()));
            }
        }
        let _ = writeln!(out, "{}", line.trim_end());
    }
    0
}

fn descendants(all: &[SessionSummary], id: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut at = 0;
    let mut frontier = vec![id.to_string()];
    while let Some(current) = frontier.get(at).cloned() {
        for s in all {
            if s.parent.as_deref() == Some(current.as_str()) && s.id != id && !found.contains(&s.id)
            {
                found.push(s.id.clone());
                frontier.push(s.id.clone());
            }
        }
        at += 1;
    }
    found
}

fn display_path(path: &Path, data_dir: &Path) -> PathBuf {
    path.strip_prefix(data_dir)
        .map(Path::to_path_buf)
        .unwrap_or_else(|_| path.to_path_buf())
}

pub(crate) fn rm(
    data_dir: &Path,
    args: &RmArgs,
    live: &[RunStatus],
    tty: bool,
    ask: &mut dyn FnMut(&str) -> bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let all = crate::agent::session::lineage::sessions_newest_first(&data_dir.join("sessions"));
    let id = match crate::agent::session::lineage::resolve_session_ref(&args.session, &all) {
        Ok(id) => id,
        Err(e) => {
            let _ = writeln!(err, "hotl sessions rm: {e}");
            return 2;
        }
    };
    let later = descendants(&all, &id);
    let mut doomed = vec![id.clone()];
    if args.with_descendants {
        doomed.extend(later.iter().cloned());
    }
    if let Some(run) = doomed.iter().find_map(|d| run_of(live, d)) {
        let _ = writeln!(
            err,
            "hotl sessions rm: {} is running as {} — stop it first",
            run.session_id, run.run_id
        );
        return 1;
    }
    if !later.is_empty() && !args.with_descendants {
        let _ = writeln!(
            err,
            "hotl sessions rm: {} session(s) continue from {id}: {}. Add --with-descendants to delete them too.",
            later.len(),
            later.join(", ")
        );
        return 1;
    }
    let preview = match delete_session(data_dir, &id, args.with_descendants, true) {
        Ok(p) => p,
        Err(e) => return refused(err, &id, &e),
    };
    let size = hotl_types::text::human_bytes(preview.bytes());
    for (path, bytes) in &preview.paths {
        let _ = writeln!(
            out,
            "  {} ({})",
            display_path(path, data_dir).display(),
            hotl_types::text::human_bytes(*bytes)
        );
    }
    let _ = writeln!(out, "{} file(s), {size}", preview.paths.len());
    if args.dry_run {
        let _ = writeln!(out, "(dry run — nothing was deleted)");
        return 0;
    }
    if !args.yes {
        if !tty {
            let _ = writeln!(
                err,
                "hotl sessions rm: not a terminal — pass --yes to delete"
            );
            return 2;
        }
        let _ = out.flush();
        if !ask("delete? [y/N] ") {
            let _ = writeln!(out, "nothing was deleted.");
            return 0;
        }
    }
    match delete_session(data_dir, &id, args.with_descendants, false) {
        Ok(done) => {
            let _ = writeln!(
                out,
                "deleted {id} ({} files, {})",
                done.paths.len(),
                hotl_types::text::human_bytes(done.bytes())
            );
            0
        }
        Err(e) => refused(err, &id, &e),
    }
}

fn refused(err: &mut dyn Write, id: &str, e: &DeleteError) -> i32 {
    let text = match e {
        DeleteError::InUse => {
            format!("{id} is open in another hotl process — close it first")
        }
        other => other.to_string(),
    };
    let _ = writeln!(err, "hotl sessions rm: {text}");
    1
}

#[cfg(test)]
mod tests {
    use super::*;
    use hotl_store::{Masker, ParentRef, SessionLog};
    use hotl_types::EntryPayload;

    fn v(words: &[&str]) -> Vec<String> {
        words.iter().map(|s| s.to_string()).collect()
    }

    struct Made {
        id: String,
        path: PathBuf,
    }

    fn make(
        sessions: &Path,
        parent: Option<&str>,
        cwd: Option<&str>,
        name: Option<&str>,
        branch: Option<&str>,
        at_ms: u64,
    ) -> Made {
        let parent = parent.map(|p| ParentRef {
            session_id: p.to_string(),
            tip_entry_id: None,
            inherited_items: None,
        });
        let mut log = SessionLog::create(sessions, "m", parent, Masker::empty(), at_ms).unwrap();
        if let Some(path) = cwd {
            log.append(&EntryPayload::CwdSet { path: path.into() }, at_ms)
                .unwrap();
        }
        if let Some(name) = name {
            log.append(&EntryPayload::Rename { name: name.into() }, at_ms)
                .unwrap();
        }
        if let Some(branch) = branch {
            log.append(
                &EntryPayload::WorktreeSet {
                    path: Some("/wt".into()),
                    branch: Some(branch.into()),
                },
                at_ms,
            )
            .unwrap();
        }
        let made = Made {
            id: log.session_id.clone(),
            path: log.path().to_path_buf(),
        };
        drop(log);
        let when = std::time::UNIX_EPOCH + std::time::Duration::from_millis(at_ms);
        std::fs::File::options()
            .write(true)
            .open(&made.path)
            .unwrap()
            .set_modified(when)
            .unwrap();
        made
    }

    fn now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }

    fn listed(sessions: &Path, args: &ListArgs, live: &[RunStatus], here: Option<&Path>) -> String {
        let mut out = Vec::new();
        assert_eq!(list(sessions, args, live, here, &mut out), 0);
        String::from_utf8(out).unwrap()
    }

    fn live_run(session_id: &str, run_id: &str) -> RunStatus {
        RunStatus {
            run_id: run_id.into(),
            session_id: session_id.into(),
            pid: 1,
            cwd: PathBuf::from("/x"),
            name: None,
            version: "0".into(),
            started_at_ms: 0,
            state: crate::run_status::RunState::Running,
        }
    }

    struct Rm {
        code: i32,
        out: String,
        err: String,
        questions: Vec<String>,
    }

    fn run_rm(data: &Path, args: RmArgs, live: &[RunStatus], tty: bool, answer: bool) -> Rm {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut questions = Vec::new();
        let code = rm(
            data,
            &args,
            live,
            tty,
            &mut |q: &str| {
                questions.push(q.to_string());
                answer
            },
            &mut out,
            &mut err,
        );
        Rm {
            code,
            out: String::from_utf8(out).unwrap(),
            err: String::from_utf8(err).unwrap(),
            questions,
        }
    }

    fn rm_args(session: &str) -> RmArgs {
        RmArgs {
            session: session.into(),
            ..RmArgs::default()
        }
    }

    #[test]
    fn parse_takes_the_list_and_rm_flags() {
        assert_eq!(parse(&[]).unwrap(), Command::List(ListArgs::default()));
        assert_eq!(
            parse(&v(&["--json", "--here", "-n", "5"])).unwrap(),
            Command::List(ListArgs {
                json: true,
                here: true,
                limit: Some(5),
            })
        );
        assert_eq!(
            parse(&v(&["--all"])).unwrap(),
            Command::List(ListArgs {
                limit: None,
                ..ListArgs::default()
            })
        );
        assert!(parse(&v(&["-n", "3", "--all"])).is_err());
        assert!(parse(&v(&["-n"])).is_err());
        assert!(parse(&v(&["--bogus"])).is_err());
        assert_eq!(
            parse(&v(&[
                "rm",
                "@last",
                "--yes",
                "--dry-run",
                "--with-descendants"
            ]))
            .unwrap(),
            Command::Rm(RmArgs {
                session: "@last".into(),
                yes: true,
                dry_run: true,
                with_descendants: true,
            })
        );
        assert!(parse(&v(&["rm"])).is_err());
        assert!(parse(&v(&["rm", "a", "b"])).is_err());
        assert!(parse(&v(&["rm", "a", "--force"])).is_err());
    }

    #[test]
    fn sessions_lists_newest_first_with_folder_and_branch() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        let now = now_ms();
        let old = make(
            &sessions,
            None,
            Some("/work/alpha"),
            Some("fix-auth"),
            None,
            now - 7_200_000,
        );
        let new = make(
            &sessions,
            None,
            None,
            None,
            Some("hotl/feature"),
            now - 60_000,
        );
        let text = listed(
            &sessions,
            &ListArgs::default(),
            &[live_run(&new.id, "bg-abc123")],
            None,
        );
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert!(lines[0].starts_with(&new.id), "{text}");
        assert!(lines[1].starts_with(&old.id), "{text}");
        let cells = |l: &str| l.split_whitespace().map(str::to_string).collect::<Vec<_>>();
        assert_eq!(
            cells(lines[1]),
            v(&[&old.id, "fix-auth", "alpha", "-", "2h", "ago"]),
            "{text}"
        );
        assert_eq!(
            cells(lines[0]),
            v(&[&new.id, "-", "-", "hotl/feature", "1m", "ago", "running"]),
            "{text}"
        );

        let one = listed(
            &sessions,
            &ListArgs {
                limit: Some(1),
                ..ListArgs::default()
            },
            &[],
            None,
        );
        assert_eq!(one.lines().count(), 1, "{one}");

        let empty = tempfile::tempdir().unwrap();
        assert_eq!(
            listed(
                &empty.path().join("sessions"),
                &ListArgs::default(),
                &[],
                None
            ),
            "no sessions yet.\n"
        );
    }

    #[test]
    fn sessions_here_keeps_only_this_folder() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        let here = dir.path().join("here");
        std::fs::create_dir_all(&here).unwrap();
        let now = now_ms();
        let mine = make(
            &sessions,
            None,
            Some(here.to_str().unwrap()),
            None,
            None,
            now - 3000,
        );
        make(
            &sessions,
            None,
            Some("/elsewhere/other"),
            None,
            None,
            now - 2000,
        );
        make(&sessions, None, None, None, None, now - 1000);
        let args = ListArgs {
            here: true,
            ..ListArgs::default()
        };
        let text = listed(&sessions, &args, &[], Some(&here));
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(text.starts_with(&mine.id), "{text}");
        let nowhere = dir.path().join("nowhere");
        assert_eq!(
            listed(&sessions, &args, &[], Some(&nowhere)),
            "no sessions were started in this folder.\n"
        );
    }

    #[test]
    fn sessions_json_is_one_object_per_line() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        let now = now_ms();
        let parent = make(
            &sessions,
            None,
            Some("/work/alpha"),
            Some("base"),
            None,
            now - 5000,
        );
        let child = make(
            &sessions,
            Some(&parent.id),
            None,
            None,
            Some("hotl/x"),
            now - 1000,
        );
        let args = ListArgs {
            json: true,
            ..ListArgs::default()
        };
        let text = listed(&sessions, &args, &[live_run(&child.id, "bg-r")], None);
        let rows: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows.len(), 2, "{text}");
        let keys = |v: &serde_json::Value| {
            let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
            k.sort();
            k
        };
        for row in &rows {
            assert_eq!(
                keys(row),
                v(&[
                    "branch",
                    "cwd",
                    "id",
                    "modified_ms",
                    "name",
                    "parent",
                    "running",
                    "title"
                ])
            );
        }
        assert_eq!(rows[0]["id"], child.id.as_str());
        assert_eq!(rows[0]["parent"], parent.id.as_str());
        assert_eq!(rows[0]["branch"], "hotl/x");
        assert_eq!(rows[0]["running"], true);
        assert_eq!(rows[0]["cwd"], serde_json::Value::Null);
        assert_eq!(rows[1]["name"], "base");
        assert_eq!(rows[1]["cwd"], "/work/alpha");
        assert_eq!(rows[1]["running"], false);
        assert_eq!(rows[1]["modified_ms"], now - 5000);
    }

    #[test]
    fn rm_refuses_a_running_session() {
        let dir = tempfile::tempdir().unwrap();
        let s = make(
            &dir.path().join("sessions"),
            None,
            None,
            None,
            None,
            now_ms(),
        );
        let mut args = rm_args(&s.id);
        args.yes = true;
        let r = run_rm(
            dir.path(),
            args,
            &[live_run(&s.id, "bg-k3j9x2")],
            true,
            true,
        );
        assert_eq!(r.code, 1);
        assert_eq!(
            r.err,
            format!(
                "hotl sessions rm: {} is running as bg-k3j9x2 — stop it first\n",
                s.id
            )
        );
        assert!(s.path.exists());
    }

    #[test]
    fn rm_refuses_a_session_others_continue_from() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        let now = now_ms();
        let root = make(&sessions, None, None, Some("root"), None, now - 3000);
        let child = make(&sessions, Some(&root.id), None, None, None, now - 2000);
        let grandchild = make(&sessions, Some(&child.id), None, None, None, now - 1000);
        let mut args = rm_args("root");
        args.yes = true;
        let r = run_rm(dir.path(), args.clone(), &[], true, true);
        assert_eq!(r.code, 1);
        assert_eq!(
            r.err,
            format!(
                "hotl sessions rm: 2 session(s) continue from {}: {}, {}. Add --with-descendants to delete them too.\n",
                root.id, child.id, grandchild.id
            )
        );
        assert!(root.path.exists());

        args.with_descendants = true;
        let r = run_rm(dir.path(), args, &[], true, true);
        assert_eq!(r.code, 0, "{}", r.err);
        assert!(
            r.out.contains(&format!("deleted {} (3 files, ", root.id)),
            "{}",
            r.out
        );
        assert!(!root.path.exists() && !child.path.exists() && !grandchild.path.exists());
    }

    #[test]
    fn rm_off_a_terminal_needs_yes() {
        let dir = tempfile::tempdir().unwrap();
        let s = make(
            &dir.path().join("sessions"),
            None,
            None,
            None,
            None,
            now_ms(),
        );
        let r = run_rm(dir.path(), rm_args("@last"), &[], false, true);
        assert_eq!(r.code, 2);
        assert_eq!(
            r.err,
            "hotl sessions rm: not a terminal — pass --yes to delete\n"
        );
        assert!(r.questions.is_empty());
        assert!(s.path.exists());

        let r = run_rm(dir.path(), rm_args("@last"), &[], true, false);
        assert_eq!(r.code, 0);
        assert_eq!(r.questions, v(&["delete? [y/N] "]));
        assert!(r.out.contains("nothing was deleted."), "{}", r.out);
        assert!(s.path.exists());

        let mut args = rm_args(&s.id[..20]);
        args.yes = true;
        let r = run_rm(dir.path(), args, &[], false, false);
        assert_eq!(r.code, 0, "{}", r.err);
        assert!(r.questions.is_empty());
        assert!(
            r.out
                .lines()
                .last()
                .unwrap()
                .starts_with(&format!("deleted {} (1 files, ", s.id)),
            "{}",
            r.out
        );
        assert!(!s.path.exists());
    }

    #[test]
    fn rm_dry_run_deletes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        let s = make(&sessions, None, None, None, None, now_ms());
        let blobs = sessions.join(format!("{}.blobs", s.id));
        std::fs::create_dir_all(&blobs).unwrap();
        std::fs::write(blobs.join("t.txt"), "saved output").unwrap();
        let mut args = rm_args(&s.id);
        args.dry_run = true;
        let r = run_rm(dir.path(), args, &[], false, true);
        assert_eq!(r.code, 0, "{}", r.err);
        assert!(r.questions.is_empty());
        assert!(r.out.contains(&format!("{}.jsonl", s.id)), "{}", r.out);
        assert!(r.out.contains(&format!("{}.blobs", s.id)), "{}", r.out);
        assert!(r.out.contains("2 file(s), "), "{}", r.out);
        assert!(
            r.out.contains("(dry run — nothing was deleted)"),
            "{}",
            r.out
        );
        assert!(s.path.exists() && blobs.join("t.txt").exists());
    }

    #[test]
    fn rm_names_a_session_it_cannot_find() {
        let dir = tempfile::tempdir().unwrap();
        make(
            &dir.path().join("sessions"),
            None,
            None,
            None,
            None,
            now_ms(),
        );
        let r = run_rm(dir.path(), rm_args("nope"), &[], true, true);
        assert_eq!(r.code, 2);
        assert_eq!(r.err, "hotl sessions rm: no session matches `nope`\n");
    }
}
