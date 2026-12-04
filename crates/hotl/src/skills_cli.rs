//! `hotl skills` — inspect and register skill marketplaces.
//!
//! `list` shows every discovered skill with its source (`hotl`,
//! `<marketplace>`, `claude`, `claude:<plugin>`) plus a warning per
//! registered git marketplace whose checkout is missing. Registration
//! management (`add` / `update` / `remove`) lives here too; git runs only
//! on those explicit commands — discovery never touches the network.

use crate::cli_common::{report, usage};
use hotl_platform::PrivateFs;
use std::path::Path;

pub fn skills_main(args: &[String]) -> i32 {
    let config_dir = crate::agent::config_dir();
    if let Some(code) = extra_words(args) {
        return code;
    }
    match args.get(1).map(String::as_str) {
        None | Some("list") => {
            print!(
                "{}",
                render_list(
                    &config_dir,
                    &crate::agent::data_dir(),
                    &std::env::current_dir().unwrap_or_default()
                )
            );
            0
        }
        Some("add") => match (args.get(2), args.get(3)) {
            (Some(name), Some(source)) => report("skills", add(&config_dir, name, source)),
            _ => usage(USAGE),
        },
        Some("update") => report(
            "skills",
            update(&config_dir, args.get(2).map(String::as_str)),
        ),
        Some("remove") => match args.get(2) {
            Some(name) => report("skills", remove(&config_dir, name)),
            None => usage(USAGE),
        },
        _ => usage(USAGE),
    }
}

fn extra_words(args: &[String]) -> Option<i32> {
    let takes = match args.get(1).map(String::as_str) {
        None | Some("list") => 2,
        Some("add") => 4,
        Some("update" | "remove") => 3,
        _ => return None,
    };
    crate::checked_words(args, takes, true, "skills", USAGE)
}

/// Register a marketplace: validate the name, clone first when the source
/// is a git URL (config is written only after a successful clone), then
/// write the entry into config.toml preserving the document's text.
fn add(config_dir: &Path, name: &str, source: &str) -> Result<String, String> {
    let name = hotl_tools::skills::normalize_marketplace_name(name).ok_or_else(|| {
        format!(
            "`{name}` is not a valid marketplace name (letters, digits, \
             `.`/`_`/`-`, alphanumeric first char, ≤ 64 chars)"
        )
    })?;
    let path = config_dir.join("config.toml");
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e| format!("config.toml is not valid TOML: {e}"))?;
    let registered = doc
        .get("skills")
        .and_then(|s| s.get("marketplaces"))
        .and_then(|m| m.get(&name))
        .is_some();
    if registered {
        return Err(format!("marketplace `{name}` is already registered"));
    }
    let mut note = String::new();
    if crate::config::is_git_url(source) {
        let dest = config_dir.join("marketplaces").join(&name);
        if dest.exists() {
            return Err(format!("{} already exists", dest.display()));
        }
        hotl_platform::PRIVATE_FS
            .create_dir_all(&config_dir.join("marketplaces"))
            .map_err(|e| format!("cannot create marketplaces dir: {e}"))?;
        git(&["clone", "--", source, &dest.to_string_lossy()])?;
        note = format!(" (cloned to {})", dest.display());
    }
    let skills = doc.entry("skills").or_insert(toml_edit::table());
    let skills = skills
        .as_table_mut()
        .ok_or("[skills] in config.toml is not a table")?;
    skills.set_implicit(true);
    let mkts = skills.entry("marketplaces").or_insert(toml_edit::table());
    let mkts = mkts
        .as_table_mut()
        .ok_or("[skills.marketplaces] in config.toml is not a table")?;
    mkts.insert(&name, toml_edit::value(source));
    hotl_platform::PRIVATE_FS
        .create_dir_all(config_dir)
        .map_err(|e| format!("cannot create config dir: {e}"))?;
    crate::settings_write::write_atomic(&path, &doc.to_string())
        .map_err(|e| format!("cannot write config.toml: {e}"))?;
    Ok(format!("registered marketplace `{name}`{note}"))
}

/// `git pull --ff-only` each managed checkout (or just `only`); a
/// registered-but-missing checkout is cloned; local-path sources are
/// skipped with a note.
fn update(config_dir: &Path, only: Option<&str>) -> Result<String, String> {
    let cfg = crate::config::Config::load_or_refuse(config_dir);
    let mut lines = Vec::new();
    let mut matched = false;
    for (name, source) in &cfg.skills.marketplaces {
        if only.is_some_and(|o| o != name) {
            continue;
        }
        matched = true;
        if !crate::config::is_git_url(source) {
            lines.push(format!("{name}: local path — skipped"));
            continue;
        }
        let dest = config_dir.join("marketplaces").join(name);
        if dest.is_dir() {
            git(&["-C", &dest.to_string_lossy(), "pull", "--ff-only"])?;
            lines.push(format!("{name}: updated"));
        } else {
            hotl_platform::PRIVATE_FS
                .create_dir_all(&config_dir.join("marketplaces"))
                .map_err(|e| format!("cannot create marketplaces dir: {e}"))?;
            git(&["clone", "--", source, &dest.to_string_lossy()])?;
            lines.push(format!("{name}: cloned"));
        }
    }
    match (matched, only) {
        (false, Some(o)) => Err(format!("no marketplace named `{o}` is registered")),
        (false, None) => Ok("no marketplaces registered".into()),
        _ => Ok(lines.join("\n")),
    }
}

/// Unregister a marketplace. A managed checkout under
/// `<config_dir>/marketplaces/` is deleted (it is re-fetchable); a
/// local-path source is never touched.
fn remove(config_dir: &Path, name: &str) -> Result<String, String> {
    let path = config_dir.join("config.toml");
    let text = std::fs::read_to_string(&path)
        .map_err(|_| "no config.toml — nothing is registered".to_string())?;
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e| format!("config.toml is not valid TOML: {e}"))?;
    let source = doc
        .get("skills")
        .and_then(|s| s.get("marketplaces"))
        .and_then(|m| m.get(name))
        .and_then(|v| v.as_str())
        .map(String::from);
    let Some(source) = source else {
        return Err(format!("no marketplace named `{name}` is registered"));
    };
    doc["skills"]["marketplaces"]
        .as_table_mut()
        .ok_or("[skills.marketplaces] in config.toml is not a table")?
        .remove(name);
    crate::settings_write::write_atomic(&path, &doc.to_string())
        .map_err(|e| format!("cannot write config.toml: {e}"))?;
    let mut note = String::new();
    if crate::config::is_git_url(&source) {
        let dest = config_dir.join("marketplaces").join(name);
        if dest.is_dir() {
            std::fs::remove_dir_all(&dest).map_err(|e| format!("checkout not removed: {e}"))?;
            note = format!(" (checkout {} deleted)", dest.display());
        }
    }
    Ok(format!("removed marketplace `{name}`{note}"))
}

/// Run git with output passing through; actionable error when git itself
/// is missing from PATH.
#[allow(clippy::disallowed_methods)]
fn git(args: &[&str]) -> Result<(), String> {
    let status = hotl_platform::git::command(None)
        .args(args)
        .status()
        .map_err(|e| format!("cannot run git ({e}) — is git on your PATH?"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "`git {}` failed (see output above)",
            args.join(" ")
        ))
    }
}

pub const USAGE: &str =
    "usage: hotl skills [list] | add <name> <git-url|path> | update [name] | remove <name>";

/// The skill tool loaded the way `build_registry` loads it — same roots,
/// same budget, same warnings — for `hotl skills list` and `hotl doctor`.
/// The one other "loads it the way the session does" site; keep them equal.
/// The third value is the number of roots walked.
pub(crate) fn discover_for_cli(
    config_dir: &Path,
    data_dir: &Path,
    cwd: &Path,
) -> (Option<hotl_tools::skills::SkillTool>, Vec<String>, usize) {
    let cfg = crate::config::Config::load(config_dir).unwrap_or_default();
    let (marketplaces, mut warnings) = cfg.skills.marketplace_roots(config_dir);
    let (plugins, plugin_warnings) = cfg.plugins.load(config_dir, data_dir);
    warnings.extend(plugin_warnings);
    let plugin_skills: Vec<(String, Vec<std::path::PathBuf>)> = plugins
        .iter()
        .map(|p| (p.name.clone(), p.skill_dirs.clone()))
        .collect();
    // The same budget the session gets: the configured model's window and
    // tokenizer profile, read as `scaffold` reads them.
    let secrets = hotl_platform::EnvSecrets;
    let (_, model) = crate::agent::selected_model(&cfg, &secrets);
    let (profile, _) = crate::agent::model_profile(&model, &secrets, &cfg);
    let budget = crate::agent::skill_catalog_budget_bytes(
        &cfg,
        profile.context_window,
        &profile.token_profile,
    );
    let roots = hotl_tools::skills::SkillRoots {
        catalog_budget_bytes: Some(budget),
        ..hotl_tools::skills::SkillRoots::new(
            config_dir,
            cwd,
            cfg.skills.project.unwrap_or(true),
            cfg.skills.agents.unwrap_or(true),
            cfg.skills.claude.unwrap_or(true),
            marketplaces,
            plugin_skills,
        )
    };
    let (tool, skill_warnings) = hotl_tools::skills::SkillTool::with_roots(&roots);
    warnings.extend(skill_warnings);
    let walked = roots.project_dirs.len()
        + roots.marketplaces.len()
        + roots.plugins.len()
        + [
            &roots.flat,
            &roots.agents_user,
            &roots.claude_user,
            &roots.plugin_cache,
        ]
        .iter()
        .filter(|r| r.is_some())
        .count();
    (tool, warnings, walked)
}

/// The roster with a source and flags column, the `paths:` globs, the
/// catalog budget line, then every warning (collisions, bad frontmatter,
/// config), then a warning per registered git marketplace whose managed
/// checkout is missing.
fn render_list(config_dir: &Path, data_dir: &Path, cwd: &Path) -> String {
    let cfg = crate::config::Config::load_or_refuse(config_dir);
    let (tool, warnings, _) = discover_for_cli(config_dir, data_dir, cwd);
    let mut out = String::new();
    if let Some(tool) = &tool {
        let width = tool
            .roster()
            .map(|r| r.name.chars().count())
            .max()
            .unwrap_or(0);
        for r in tool.roster() {
            let flags = if r.flags.is_empty() {
                String::new()
            } else {
                format!("  [{}]", r.flags.join(", "))
            };
            out.push_str(&format!(
                "{:<width$}  {:<12}  {}{flags}\n",
                r.name,
                r.source,
                hotl_types::text::ellipsize(r.description, 80)
            ));
            if !r.paths.is_empty() {
                out.push_str(&format!("{:<width$}  paths: {}\n", "", r.paths.join(", ")));
            }
        }
    }
    if out.is_empty() {
        out.push_str("no skills discovered\n");
    }
    if let Some(tool) = &tool {
        let r = tool.catalog_report();
        out.push_str(&format!(
            "catalog: {} bytes of {} ({} step{})\n",
            r.bytes,
            r.budget_bytes.unwrap_or(0),
            r.steps.len(),
            if r.steps.len() == 1 { "" } else { "s" }
        ));
        for s in &r.steps {
            out.push_str(&format!("  {s}\n"));
        }
    }
    for w in &warnings {
        out.push_str(&format!("warning: {w}\n"));
    }
    for (name, source) in &cfg.skills.marketplaces {
        if crate::config::is_git_url(source) && !config_dir.join("marketplaces").join(name).is_dir()
        {
            out.push_str(&format!(
                "warning: marketplace `{name}` is registered but not fetched — \
                 run: hotl skills update {name}\n"
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use hotl_platform::testing::git as fixture;

    #[cfg(unix)]
    #[test]
    fn add_creates_a_private_config_dir_and_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("hotl");
        let mkt = dir.path().join("mkt");
        std::fs::create_dir_all(&mkt).unwrap();
        add(&cfg, "acme", &mkt.to_string_lossy()).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&cfg), 0o700);
        assert_eq!(mode(&cfg.join("config.toml")), 0o600);
    }

    #[test]
    fn render_list_shows_sources_and_missing_checkout_warning() {
        let dir = tempfile::tempdir().unwrap();
        let mkt = dir.path().join("mkt");
        std::fs::create_dir_all(mkt.join("release")).unwrap();
        std::fs::write(
            mkt.join("release/SKILL.md"),
            "---\nname: release\ndescription: cut a release\n---\nbody\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            format!(
                "[skills]\nclaude = false\n\n[skills.marketplaces]\n\
                 acme = {}\nghost = \"https://example.com/ghost.git\"\n",
                crate::config::toml_path(mkt.as_path())
            ),
        )
        .unwrap();
        let out = render_list(dir.path(), dir.path(), dir.path());
        assert!(out.contains("release") && out.contains("acme"), "{out}");
        assert!(
            out.contains("`ghost` is registered but not fetched"),
            "{out}"
        );
        assert!(out.contains("hotl skills update ghost"), "{out}");
    }

    #[test]
    fn unknown_subcommand_is_usage() {
        let args: Vec<String> = vec!["skills".into(), "frobnicate".into()];
        assert_eq!(skills_main(&args), 2);
    }

    #[allow(clippy::disallowed_methods)]
    fn git_available() -> bool {
        std::process::Command::new("git")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    fn init_origin(origin: &Path) {
        fixture::git(origin, &["init", "-q"]);
        for (key, value) in [
            ("user.name", "t"),
            ("user.email", "t@t"),
            ("commit.gpgsign", "false"),
        ] {
            fixture::git(origin, &["config", key, value]);
        }
        fixture::commit_all(origin, "init");
    }

    /// A local origin repo at a path ending in `.git`, so `add` treats it
    /// as a managed (cloned) source.
    fn make_origin(root: &Path) -> std::path::PathBuf {
        let origin = root.join("origin.git");
        std::fs::create_dir_all(origin.join("fixture")).unwrap();
        std::fs::write(
            origin.join("fixture/SKILL.md"),
            "---\nname: fixture\ndescription: fixture skill\n---\nbody\n",
        )
        .unwrap();
        init_origin(&origin);
        origin
    }

    #[test]
    fn add_local_path_writes_config_without_cloning() {
        let dir = tempfile::tempdir().unwrap();
        add(dir.path(), "team", "/abs/team-skills").unwrap();
        let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert!(text.contains("[skills.marketplaces]"), "{text}");
        assert!(text.contains("team = \"/abs/team-skills\""), "{text}");
        assert!(!dir.path().join("marketplaces").exists());
        // Duplicate registration and invalid names error.
        assert!(add(dir.path(), "team", "/elsewhere").is_err());
        assert!(add(dir.path(), "bad:name", "/x").is_err());
    }

    #[test]
    fn add_preserves_existing_config_text() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "# my config\n[skills]\nclaude = false   # keep\n",
        )
        .unwrap();
        add(dir.path(), "team", "/abs/x").unwrap();
        let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert!(
            text.contains("# my config") && text.contains("claude = false   # keep"),
            "{text}"
        );
        assert!(text.contains("team = \"/abs/x\""), "{text}");
    }

    #[test]
    fn remove_never_touches_a_local_path_source() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("team-skills");
        std::fs::create_dir_all(&src).unwrap();
        add(dir.path(), "team", &src.to_string_lossy()).unwrap();
        remove(dir.path(), "team").unwrap();
        assert!(src.is_dir());
        assert!(remove(dir.path(), "team").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_write_leaves_the_old_config_intact() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let old = "# mine\n[skills]\nclaude = false\n";
        std::fs::write(dir.path().join("config.toml"), old).unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let shut = std::fs::write(dir.path().join("probe"), "").is_err();
        let result = add(dir.path(), "team", "/abs/x");
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        if !shut {
            eprintln!("skipping: this user can write into a read-only folder");
            return;
        }
        let err = result.unwrap_err();
        assert!(err.contains("cannot write config.toml"), "{err}");
        let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert_eq!(text, old);
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["config.toml".to_string()]);
    }

    #[test]
    fn a_source_that_starts_with_a_dash_is_not_read_as_a_git_flag() {
        if !git_available() {
            eprintln!("skipping: git not available");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let source = format!("--upload-pack=touch {} #.git", marker.display());
        let err = add(dir.path(), "acme", &source).unwrap_err();
        assert!(err.contains(&format!("clone -- {source}")), "{err}");
        assert!(!marker.exists());
        std::fs::write(
            dir.path().join("config.toml"),
            format!(
                "[skills.marketplaces]\nacme = {}\n",
                toml_edit::value(source.as_str())
            ),
        )
        .unwrap();
        let err = update(dir.path(), Some("acme")).unwrap_err();
        assert!(err.contains(&format!("clone -- {source}")), "{err}");
        assert!(!marker.exists());
    }

    #[test]
    fn add_update_and_remove_print_these_exact_lines_for_a_local_path() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            remove(dir.path(), "team"),
            Err("no config.toml — nothing is registered".to_string())
        );
        assert_eq!(
            add(dir.path(), "team", "/abs/team-skills"),
            Ok("registered marketplace `team`".to_string())
        );
        assert_eq!(
            add(dir.path(), "team", "/elsewhere"),
            Err("marketplace `team` is already registered".to_string())
        );
        assert_eq!(
            add(dir.path(), "bad:name", "/x"),
            Err(
                "`bad:name` is not a valid marketplace name (letters, digits, \
                 `.`/`_`/`-`, alphanumeric first char, ≤ 64 chars)"
                    .to_string()
            )
        );
        assert_eq!(
            update(dir.path(), None),
            Ok("team: local path — skipped".to_string())
        );
        assert_eq!(
            update(dir.path(), Some("nope")),
            Err("no marketplace named `nope` is registered".to_string())
        );
        assert_eq!(
            remove(dir.path(), "team"),
            Ok("removed marketplace `team`".to_string())
        );
        assert_eq!(
            remove(dir.path(), "team"),
            Err("no marketplace named `team` is registered".to_string())
        );
        assert_eq!(
            update(dir.path(), None),
            Ok("no marketplaces registered".to_string())
        );
    }

    #[test]
    fn add_update_and_remove_print_these_exact_lines_for_a_git_checkout() {
        if !git_available() {
            eprintln!("skipping: git not available");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let origin = make_origin(dir.path());
        let source = origin.to_string_lossy().to_string();
        let checkout = dir.path().join("marketplaces").join("acme");
        assert_eq!(
            add(dir.path(), "acme", &source),
            Ok(format!(
                "registered marketplace `acme` (cloned to {})",
                checkout.display()
            ))
        );
        assert_eq!(
            add(dir.path(), "other", &source),
            Ok(format!(
                "registered marketplace `other` (cloned to {})",
                dir.path().join("marketplaces").join("other").display()
            ))
        );
        assert_eq!(
            update(dir.path(), Some("acme")),
            Ok("acme: updated".to_string())
        );
        std::fs::remove_dir_all(&checkout).unwrap();
        assert_eq!(
            update(dir.path(), None),
            Ok("acme: cloned\nother: updated".to_string())
        );
        assert_eq!(
            remove(dir.path(), "acme"),
            Ok(format!(
                "removed marketplace `acme` (checkout {} deleted)",
                checkout.display()
            ))
        );
        std::fs::create_dir_all(&checkout).unwrap();
        assert_eq!(
            add(dir.path(), "acme", &source),
            Err(format!("{} already exists", checkout.display()))
        );
    }

    #[test]
    fn add_update_remove_manage_a_git_checkout() {
        if !git_available() {
            eprintln!("skipping: git not available");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let origin = make_origin(dir.path());
        let source = origin.to_string_lossy().to_string();

        add(dir.path(), "acme", &source).unwrap();
        let checkout = dir.path().join("marketplaces/acme");
        assert!(checkout.join("fixture/SKILL.md").is_file());

        // A new skill lands in origin; update fast-forwards the checkout.
        std::fs::create_dir_all(origin.join("second")).unwrap();
        std::fs::write(
            origin.join("second/SKILL.md"),
            "---\nname: second\ndescription: second skill\n---\nbody\n",
        )
        .unwrap();
        fixture::commit_all(&origin, "second");
        update(dir.path(), Some("acme")).unwrap();
        assert!(checkout.join("second/SKILL.md").is_file());

        // Unknown name errors; remove deletes the managed checkout.
        assert!(update(dir.path(), Some("nope")).is_err());
        remove(dir.path(), "acme").unwrap();
        assert!(!checkout.exists());
        let text = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert!(!text.contains("acme"), "{text}");
    }
}
