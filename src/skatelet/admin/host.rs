//! The node as `admin setup` sees it: a filesystem root and a command runner, both
//! injectable so convergence can be tested against a temp dir.
//!
//! Every operation checks first and changes only on a difference. Each result is
//! recorded as unchanged, changed, planned (dry run) or a warning.

use crate::exec::ShellExec;
use anyhow::{Context, anyhow};
use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Unchanged,
    Changed,
    /// Dry run: would change.
    Planned,
    /// A best-effort change failed; setup carried on.
    Warning,
}

impl Outcome {
    fn label(self) -> &'static str {
        match self {
            Outcome::Unchanged => "unchanged",
            Outcome::Changed => "changed",
            Outcome::Planned => "planned",
            Outcome::Warning => "warning",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct StepResult {
    pub step: String,
    pub outcome: Outcome,
    pub detail: String,
}

/// Whether a failed restart fails setup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Restart {
    Required,
    BestEffort,
}

pub struct Host<'a> {
    root: PathBuf,
    exec: &'a dyn ShellExec,
    dry_run: bool,
    quiet: bool,
    results: Vec<StepResult>,
    /// Services whose configuration changed, to restart at the end.
    restarts: BTreeMap<String, Restart>,
}

impl<'a> Host<'a> {
    pub fn new(root: impl Into<PathBuf>, exec: &'a dyn ShellExec, dry_run: bool) -> Self {
        Host {
            root: root.into(),
            exec,
            dry_run,
            quiet: false,
            results: vec![],
            restarts: BTreeMap::new(),
        }
    }

    /// Don't print results as they happen.
    #[cfg(test)]
    pub fn quiet(mut self) -> Self {
        self.quiet = true;
        self
    }

    pub fn dry_run(&self) -> bool {
        self.dry_run
    }

    pub fn results(&self) -> &[StepResult] {
        &self.results
    }

    /// `abs` (an absolute node path) under the root.
    pub fn path(&self, abs: &str) -> PathBuf {
        self.root.join(abs.trim_start_matches('/'))
    }

    pub fn record(&mut self, step: &str, outcome: Outcome, detail: impl Into<String>) {
        let r = StepResult {
            step: step.to_string(),
            outcome,
            detail: detail.into(),
        };
        if !self.quiet {
            println!("{:<9} {}: {}", r.outcome.label(), r.step, r.detail);
        }
        self.results.push(r);
    }

    pub fn unchanged(&mut self, step: &str, detail: impl Into<String>) {
        self.record(step, Outcome::Unchanged, detail)
    }

    /// Runs `f` and records a change, or in a dry run records the plan only.
    pub fn change(
        &mut self,
        step: &str,
        detail: impl Into<String>,
        f: impl FnOnce(&Self) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let detail = detail.into();
        if self.dry_run {
            self.record(step, Outcome::Planned, detail);
            return Ok(());
        }
        f(self).with_context(|| format!("{}: {}", step, detail))?;
        self.record(step, Outcome::Changed, detail);
        Ok(())
    }

    /// Like `change`, but a failure is recorded as a warning instead of failing setup.
    pub fn change_best_effort(
        &mut self,
        step: &str,
        detail: impl Into<String>,
        f: impl FnOnce(&Self) -> anyhow::Result<()>,
    ) {
        let detail = detail.into();
        if self.dry_run {
            self.record(step, Outcome::Planned, detail);
            return;
        }
        match f(self) {
            Ok(()) => self.record(step, Outcome::Changed, detail),
            Err(e) => self.record(step, Outcome::Warning, format!("{}: {:#}", detail, e)),
        }
    }

    pub fn needs_restart(&mut self, unit: &str, how: Restart) {
        let entry = self.restarts.entry(unit.to_string()).or_insert(how);
        if how == Restart::Required {
            *entry = Restart::Required;
        }
    }

    /// Removes and returns whether `unit` was marked for restart.
    pub fn take_restart(&mut self, unit: &str) -> Option<Restart> {
        self.restarts.remove(unit)
    }

    pub fn take_restarts(&mut self) -> BTreeMap<String, Restart> {
        std::mem::take(&mut self.restarts)
    }

    /// A read-only check. `Some(stdout)` if the command succeeded.
    pub fn query(&self, cmd: &str, args: &[&str]) -> Option<String> {
        self.exec
            .exec(cmd, args, None)
            .ok()
            .map(|s| s.trim().to_string())
    }

    /// A command that changes the node. Fixed argv, never a shell.
    pub fn run(&self, cmd: &str, args: &[&str]) -> anyhow::Result<()> {
        self.exec
            .exec_stdout(cmd, args, None)
            .map_err(|e| anyhow!("{} {} failed: {}", cmd, args.join(" "), e))
    }

    fn lookup_id(&self, file: &str, name: &str) -> Option<u32> {
        let contents = fs::read_to_string(self.path(file)).ok()?;
        contents.lines().find_map(|l| {
            let mut f = l.split(':');
            if f.next()? != name {
                return None;
            }
            f.nth(1)?.parse().ok()
        })
    }

    pub fn uid(&self, user: &str) -> Option<u32> {
        self.lookup_id("/etc/passwd", user)
    }

    pub fn gid(&self, group: &str) -> Option<u32> {
        self.lookup_id("/etc/group", group)
    }

    pub fn home_dir(&self, user: &str) -> Option<String> {
        let contents = fs::read_to_string(self.path("/etc/passwd")).ok()?;
        contents.lines().find_map(|l| {
            let mut f = l.split(':');
            if f.next()? != user {
                return None;
            }
            let home = f.nth(4)?;
            if home.is_empty() {
                None
            } else {
                Some(home.to_string())
            }
        })
    }

    fn ids(&self, owner: (&str, &str)) -> anyhow::Result<(u32, u32)> {
        let uid = self
            .uid(owner.0)
            .ok_or_else(|| anyhow!("no such user {:?}", owner.0))?;
        let gid = self
            .gid(owner.1)
            .ok_or_else(|| anyhow!("no such group {:?}", owner.1))?;
        Ok((uid, gid))
    }

    fn owner_differs(&self, meta: &fs::Metadata, owner: (&str, &str)) -> bool {
        match (self.uid(owner.0), self.gid(owner.1)) {
            (Some(u), Some(g)) => meta.uid() != u || meta.gid() != g,
            _ => true,
        }
    }

    /// Ensures a regular file at `path` with exactly this content, mode and owner.
    /// Returns whether it changed (or would, in a dry run).
    pub fn ensure_file(
        &mut self,
        step: &str,
        path: &str,
        content: &[u8],
        mode: u32,
        owner: (&str, &str),
    ) -> anyhow::Result<bool> {
        let p = self.path(path);
        let mut diffs = vec![];
        match fs::symlink_metadata(&p) {
            Ok(meta) if meta.file_type().is_file() => {
                if fs::read(&p)? != content {
                    diffs.push("content");
                }
                if meta.mode() & 0o7777 != mode {
                    diffs.push("mode");
                }
                if self.owner_differs(&meta, owner) {
                    diffs.push("owner");
                }
            }
            Ok(_) => diffs.push("not a regular file"),
            Err(e) if e.kind() == ErrorKind::NotFound => diffs.push("missing"),
            Err(e) => return Err(anyhow!(e).context(format!("failed to inspect {}", path))),
        }
        if diffs.is_empty() {
            self.unchanged(step, path);
            return Ok(false);
        }
        self.change(
            step,
            format!("write {} ({})", path, diffs.join(", ")),
            |h| {
                let ids = h.ids(owner)?;
                write_atomic(&p, content, mode, ids)
            },
        )?;
        Ok(true)
    }

    /// Ensures a file exists without managing its content, like `touch`, and that it
    /// has this owner.
    pub fn ensure_file_exists(
        &mut self,
        step: &str,
        path: &str,
        owner: (&str, &str),
    ) -> anyhow::Result<bool> {
        let p = self.path(path);
        match fs::symlink_metadata(&p) {
            Ok(meta) if meta.file_type().is_file() => {
                if !self.owner_differs(&meta, owner) {
                    self.unchanged(step, path);
                    return Ok(false);
                }
                self.change(step, format!("chown {}", path), |h| {
                    let (u, g) = h.ids(owner)?;
                    std::os::unix::fs::chown(&p, Some(u), Some(g))?;
                    Ok(())
                })?;
            }
            Ok(_) => return Err(anyhow!("{} is not a regular file", path)),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                self.change(step, format!("create {}", path), |h| {
                    write_atomic(&p, b"", 0o644, h.ids(owner)?)
                })?;
            }
            Err(e) => return Err(anyhow!(e).context(format!("failed to inspect {}", path))),
        }
        Ok(true)
    }

    /// Ensures a directory exists, and if given, has this mode and owner.
    pub fn ensure_dir(
        &mut self,
        step: &str,
        path: &str,
        mode: Option<u32>,
        owner: Option<(&str, &str)>,
    ) -> anyhow::Result<bool> {
        let p = self.path(path);
        let mut diffs = vec![];
        match fs::symlink_metadata(&p) {
            Ok(meta) if meta.is_dir() => {
                if mode.is_some_and(|m| meta.mode() & 0o7777 != m) {
                    diffs.push("mode");
                }
                if owner.is_some_and(|o| self.owner_differs(&meta, o)) {
                    diffs.push("owner");
                }
            }
            Ok(_) => return Err(anyhow!("{} exists and is not a directory", path)),
            Err(e) if e.kind() == ErrorKind::NotFound => diffs.push("missing"),
            Err(e) => return Err(anyhow!(e).context(format!("failed to inspect {}", path))),
        }
        if diffs.is_empty() {
            self.unchanged(step, path);
            return Ok(false);
        }
        self.change(step, format!("dir {} ({})", path, diffs.join(", ")), |h| {
            fs::create_dir_all(&p)?;
            if let Some(m) = mode {
                fs::set_permissions(&p, fs::Permissions::from_mode(m))?;
            }
            if let Some(o) = owner {
                let (u, g) = h.ids(o)?;
                std::os::unix::fs::chown(&p, Some(u), Some(g))?;
            }
            Ok(())
        })?;
        Ok(true)
    }

    /// Edits a file in place: `edit` gets the current content (`None` if missing) and
    /// returns the new content, or `None` for no change. An existing file keeps its mode
    /// and owner; a new one is 0644 root:root.
    pub fn ensure_edit(
        &mut self,
        step: &str,
        path: &str,
        edit: impl FnOnce(Option<&str>) -> Option<String>,
    ) -> anyhow::Result<bool> {
        let p = self.path(path);
        let (current, meta) = match fs::read_to_string(&p) {
            Ok(c) => (Some(c), Some(fs::metadata(&p)?)),
            Err(e) if e.kind() == ErrorKind::NotFound => (None, None),
            Err(e) => return Err(anyhow!(e).context(format!("failed to read {}", path))),
        };
        let Some(new) = edit(current.as_deref()) else {
            self.unchanged(step, path);
            return Ok(false);
        };
        if current.as_deref() == Some(new.as_str()) {
            self.unchanged(step, path);
            return Ok(false);
        }
        self.change(step, format!("edit {}", path), |h| match &meta {
            Some(m) => write_atomic(&p, new.as_bytes(), m.mode() & 0o7777, (m.uid(), m.gid())),
            None => write_atomic(&p, new.as_bytes(), 0o644, h.ids(("root", "root"))?),
        })?;
        Ok(true)
    }
}

/// Writes `content` to a temp file next to `path`, sets mode and owner, then renames it
/// over `path`, so readers never see a partial file and a symlink at `path` is replaced
/// rather than followed.
fn write_atomic(
    path: &Path,
    content: &[u8],
    mode: u32,
    (uid, gid): (u32, u32),
) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("{} has no parent", path.display()))?;
    fs::create_dir_all(parent)?;
    let name = path
        .file_name()
        .ok_or_else(|| anyhow!("{} has no file name", path.display()))?
        .to_string_lossy();
    let tmp = parent.join(format!(".{}.skate-setup", name));
    let _ = fs::remove_file(&tmp);
    let result = (|| -> anyhow::Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(content)?;
        f.sync_all()?;
        std::os::unix::fs::fchown(&f, Some(uid), Some(gid))?;
        f.set_permissions(fs::Permissions::from_mode(mode))?;
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.with_context(|| format!("failed to write {}", path.display()))
}
