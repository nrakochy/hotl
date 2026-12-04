use hotl_platform::PrivateFs;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub(crate) struct Kind {
    table: &'static str,
    key: &'static str,
    dir: &'static str,
    noun: &'static str,
    plural: &'static str,
    id: &'static str,
    config_id: &'static str,
}

pub(crate) const SKILLS: Kind = Kind {
    table: "skills",
    key: "marketplaces",
    dir: "marketplaces",
    noun: "marketplace",
    plural: "marketplaces",
    id: "name",
    config_id: "marketplace name",
};

pub(crate) const PLUGINS: Kind = Kind {
    table: "plugins",
    key: "sources",
    dir: "plugins",
    noun: "plugin",
    plural: "plugins",
    id: "handle",
    config_id: "handle",
};

const NAME_RULE: &str = "(letters, digits, `.`/`_`/`-`, alphanumeric first char, ≤ 64 chars)";

impl Kind {
    fn checkout(&self, config_dir: &Path, name: &str) -> PathBuf {
        config_dir.join(self.dir).join(name)
    }

    fn root(&self, config_dir: &Path, name: &str, source: &str) -> PathBuf {
        if crate::config::is_git_url(source) {
            self.checkout(config_dir, name)
        } else {
            hotl_platform::paths::expand_home(source)
        }
    }

    fn make_checkout_dir(&self, config_dir: &Path) -> Result<(), String> {
        hotl_platform::PRIVATE_FS
            .create_dir_all(&config_dir.join(self.dir))
            .map_err(|e| format!("cannot create {} dir: {e}", self.dir))
    }

    fn entries_error(&self) -> String {
        format!(
            "[{}.{}] in config.toml is not a table",
            self.table, self.key
        )
    }
}

pub(crate) fn roots(
    kind: &Kind,
    entries: &BTreeMap<String, String>,
    config_dir: &Path,
) -> (Vec<(String, PathBuf)>, Vec<String>) {
    let mut roots = Vec::new();
    let mut warnings = Vec::new();
    for (name, source) in entries {
        let Some(name) = hotl_tools::skills::normalize_marketplace_name(name) else {
            warnings.push(format!(
                "[{}.{}] `{name}` is not a valid {} {NAME_RULE} — entry skipped",
                kind.table, kind.key, kind.config_id
            ));
            continue;
        };
        let dir = kind.root(config_dir, &name, source);
        roots.push((name, dir));
    }
    (roots, warnings)
}

pub(crate) struct Added {
    pub(crate) name: String,
    pub(crate) root: PathBuf,
    pub(crate) message: String,
}

pub(crate) fn add(
    kind: &Kind,
    config_dir: &Path,
    name: &str,
    source: &str,
) -> Result<Added, String> {
    let name = hotl_tools::skills::normalize_marketplace_name(name).ok_or_else(|| {
        format!(
            "`{name}` is not a valid {} {} {NAME_RULE}",
            kind.noun, kind.id
        )
    })?;
    let path = config_dir.join("config.toml");
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e| format!("config.toml is not valid TOML: {e}"))?;
    let registered = doc
        .get(kind.table)
        .and_then(|t| t.get(kind.key))
        .and_then(|e| e.get(&name))
        .is_some();
    if registered {
        return Err(format!("{} `{name}` is already registered", kind.noun));
    }
    let mut note = String::new();
    if crate::config::is_git_url(source) {
        let dest = kind.checkout(config_dir, &name);
        if dest.exists() {
            return Err(format!("{} already exists", dest.display()));
        }
        kind.make_checkout_dir(config_dir)?;
        git(&["clone", "--", source, &dest.to_string_lossy()])?;
        note = format!(" (cloned to {})", dest.display());
    }
    let table = doc.entry(kind.table).or_insert(toml_edit::table());
    let table = table
        .as_table_mut()
        .ok_or_else(|| format!("[{}] in config.toml is not a table", kind.table))?;
    table.set_implicit(true);
    let entries = table.entry(kind.key).or_insert(toml_edit::table());
    let entries = entries.as_table_mut().ok_or_else(|| kind.entries_error())?;
    entries.insert(&name, toml_edit::value(source));
    hotl_platform::PRIVATE_FS
        .create_dir_all(config_dir)
        .map_err(|e| format!("cannot create config dir: {e}"))?;
    crate::settings_write::write_atomic(&path, &doc.to_string())
        .map_err(|e| format!("cannot write config.toml: {e}"))?;
    Ok(Added {
        root: kind.root(config_dir, &name, source),
        message: format!("registered {} `{name}`{note}", kind.noun),
        name,
    })
}

pub(crate) fn update(
    kind: &Kind,
    config_dir: &Path,
    entries: &BTreeMap<String, String>,
    only: Option<&str>,
) -> Result<String, String> {
    let mut lines = Vec::new();
    let mut matched = false;
    for (name, source) in entries {
        if only.is_some_and(|o| o != name) {
            continue;
        }
        matched = true;
        if !crate::config::is_git_url(source) {
            lines.push(format!("{name}: local path — skipped"));
            continue;
        }
        let dest = kind.checkout(config_dir, name);
        if dest.is_dir() {
            git(&["-C", &dest.to_string_lossy(), "pull", "--ff-only"])?;
            lines.push(format!("{name}: updated"));
        } else {
            kind.make_checkout_dir(config_dir)?;
            git(&["clone", "--", source, &dest.to_string_lossy()])?;
            lines.push(format!("{name}: cloned"));
        }
    }
    match (matched, only) {
        (false, Some(o)) => Err(format!("no {} named `{o}` is registered", kind.noun)),
        (false, None) => Ok(format!("no {} registered", kind.plural)),
        _ => Ok(lines.join("\n")),
    }
}

pub(crate) fn remove<T>(
    kind: &Kind,
    config_dir: &Path,
    name: &str,
    before: impl FnOnce(&Path) -> T,
) -> Result<(String, T), String> {
    let path = config_dir.join("config.toml");
    let text = std::fs::read_to_string(&path)
        .map_err(|_| "no config.toml — nothing is registered".to_string())?;
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e| format!("config.toml is not valid TOML: {e}"))?;
    let source = doc
        .get(kind.table)
        .and_then(|t| t.get(kind.key))
        .and_then(|e| e.get(name))
        .and_then(|v| v.as_str())
        .map(String::from);
    let Some(source) = source else {
        return Err(format!("no {} named `{name}` is registered", kind.noun));
    };
    let kept = before(&kind.root(config_dir, name, &source));
    doc[kind.table][kind.key]
        .as_table_mut()
        .ok_or_else(|| kind.entries_error())?
        .remove(name);
    crate::settings_write::write_atomic(&path, &doc.to_string())
        .map_err(|e| format!("cannot write config.toml: {e}"))?;
    let mut note = String::new();
    if crate::config::is_git_url(&source) {
        let dest = kind.checkout(config_dir, name);
        if dest.is_dir() {
            std::fs::remove_dir_all(&dest).map_err(|e| format!("checkout not removed: {e}"))?;
            note = format!(" (checkout {} deleted)", dest.display());
        }
    }
    Ok((format!("removed {} `{name}`{note}", kind.noun), kept))
}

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
