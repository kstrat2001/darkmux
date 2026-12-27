//! Lessons recorded before the per-repo store moved to the main checkout, in a store no command reads now.
//! Each is named with the command that copies it, and none is moved here. Why: #3800.

use crate::lessons::{self, real_path, KnownLessons, NewerStore, RepoStore, Standing};
use anyhow::Result;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrandedStore {
    pub path: PathBuf,
    pub found: StrandedLessons,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StrandedLessons {
    /// The titles that the store in use has no lesson for, and of those it has with other words.
    Unsettled { absent: Vec<String>, differs: Vec<String> },
    Unreadable { why: String, cause: Cause },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    Newer,
    InUse,
    NoAccess,
    /// Damaged, or anything else that will not pass by itself.
    Broken,
}

/// Empty when one store serves both tiers: `$DARKMUX_HOME` names it. An error when the store in use cannot be read.
pub fn stranded_stores() -> Result<Vec<StrandedStore>> {
    look_around(&RepoStore::here()?, lessons::WRITER_WAIT)
}

/// Runs no git of its own: work that loads lessons does this each time. Why: #3801.
fn look_around(store: &RepoStore, wait: Duration) -> Result<Vec<StrandedStore>> {
    let paths = older_store_paths(store);
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let known = lessons::read_store_within(&store.path, wait, KnownLessons::of)?;
    Ok(paths.into_iter().filter_map(|path| stranded(path, wait, &known)).collect())
}

static SAID_AT_LAUNCH: AtomicBool = AtomicBool::new(false);

/// For work that loads lessons from `store`: one line, once a process, only when some are left out. A store another
/// process has locked is not waited for, and not named. Why: #3800, #3801.
pub fn launch_notice(store: &RepoStore) -> Option<String> {
    if SAID_AT_LAUNCH.swap(true, Ordering::Relaxed) {
        return None;
    }
    let mut stores = look_around(store, Duration::ZERO).unwrap_or_default();
    stores.retain(|s| !matches!(s.found, StrandedLessons::Unreadable { cause: Cause::InUse, .. }));
    launch_line(&stores)
}

fn launch_line(stores: &[StrandedStore]) -> Option<String> {
    let (first, rest) = stores.split_first()?;
    let more = if rest.is_empty() { String::new() } else { format!(" (and {} more like it)", rest.len()) };
    Some(format!(
        "{} is a lessons store darkmux no longer reads{more}, so this work goes without it: `darkmux memory lesson list` says what it holds and what to do",
        first.path.display()
    ))
}

impl StrandedStore {
    /// A shell line that copies the lessons that are not in the store in use, run from anywhere in the repository;
    /// `None` for a store that cannot be read.
    pub fn copy_command(&self) -> Option<String> {
        let home = self.path.parent().filter(|_| matches!(self.found, StrandedLessons::Unsettled { .. }))?;
        Some(format!(
            "DARKMUX_HOME={} darkmux memory lesson export | darkmux memory lesson import --as-new",
            darkmux_types::shell::quote(&home.to_string_lossy())
        ))
    }

    /// What [`Self::copy_command`] is for; `None` with none.
    pub fn copy_purpose(&self) -> Option<&'static str> {
        match &self.found {
            StrandedLessons::Unsettled { absent, .. } if absent.is_empty() => Some("to keep yours and end this notice"),
            StrandedLessons::Unsettled { .. } => Some("to copy them here"),
            StrandedLessons::Unreadable { .. } => None,
        }
    }

    /// To say before the command. An older darkmux kept no record of what it removed. Why: #3801.
    pub fn caution(&self) -> Option<&'static str> {
        let asks = matches!(&self.found, StrandedLessons::Unsettled { absent, .. } if !absent.is_empty());
        asks.then_some("you may have removed a lesson that is not here, and copying brings it back")
    }

    /// The way out that copies nothing. Deleting is only for a store whose lessons were read and named. Why: #3801.
    pub fn otherwise(&self) -> String {
        let path = self.path.display();
        match &self.found {
            StrandedLessons::Unsettled { .. } => format!("to end this notice without copying, rename or delete {path}"),
            StrandedLessons::Unreadable { cause, .. } => match cause {
                Cause::Newer => "to see what it holds, upgrade darkmux".to_string(),
                Cause::InUse => "another process is using it: look again when that has ended".to_string(),
                Cause::NoAccess => format!("to see what it holds, give yourself read and write access to {path} and its folder"),
                Cause::Broken => format!("to end this notice and keep the file, rename it: {path}"),
            },
        }
    }

    pub fn describe(&self) -> String {
        let path = self.path.display();
        match &self.found {
            StrandedLessons::Unsettled { absent, differs } => {
                let absent = counted(absent, "is not in this repository's store", "are not in this repository's store");
                let differs = counted(differs, "differs from yours", "differ from yours");
                let parts: Vec<String> = [absent, differs].into_iter().flatten().collect();
                format!("{path} holds lessons darkmux no longer reads: {}", parts.join("; "))
            }
            StrandedLessons::Unreadable { why, .. } => {
                format!("{path} is a lessons store darkmux no longer reads, and it could not be read ({why})")
            }
        }
    }
}

fn counted(titles: &[String], one: &str, many: &str) -> Option<String> {
    let verb = if titles.len() == 1 { one } else { many };
    (!titles.is_empty()).then(|| format!("{} {verb}: {}", titles.len(), quoted_titles(titles)))
}

/// Quoted and escaped, since a title can come from a repository someone else wrote; the first few of many.
pub fn quoted_titles(titles: &[String]) -> String {
    const SHOWN: usize = 5;
    let mut shown: Vec<String> = titles.iter().take(SHOWN).map(|t| format!("{t:?}")).collect();
    if titles.len() > SHOWN {
        shown.push(format!("and {} more", titles.len() - SHOWN));
    }
    shown.join(", ")
}

/// `.darkmux/lessons.db` in the working directory and each folder above it up to its checkout's top, then in
/// each worktree: where a store could be before. Only those that are there and that nothing reads now.
fn older_store_paths(store: &RepoStore) -> Vec<PathBuf> {
    let global = lessons::global_db_path();
    if store.checkouts.is_none() || store.path == global {
        return Vec::new();
    }
    let read = [real_path(&store.path), real_path(&global)];
    let mut found: Vec<PathBuf> = Vec::new();
    for path in folders_with_a_past(store).map(|folder| lessons::store_in(&folder)) {
        if path.is_file() && !found.contains(&path) && !read.contains(&real_path(&path)) && !read_from_its_folder(store, &path) {
            found.push(path);
        }
    }
    found
}

fn folders_with_a_past(store: &RepoStore) -> impl Iterator<Item = PathBuf> + '_ {
    let depth = store.folder.ancestors().position(is_checkout_top).map_or(0, |top| top + 1);
    let above = store.folder.ancestors().take(depth).map(Path::to_path_buf);
    above.chain(store.checkouts.iter().flat_map(|c| c.all.iter().cloned()))
}

fn is_checkout_top(folder: &Path) -> bool {
    folder.join(".git").exists()
}

/// Whether work in its own folder still uses it: there each worktree of a bare repository keeps its own, and so does
/// each folder of a repository at `$HOME`. Why: #3800.
fn read_from_its_folder(store: &RepoStore, path: &Path) -> bool {
    let Some(folder) = path.parent().and_then(Path::parent) else { return false };
    let shared = store.checkouts.as_ref().and_then(|c| c.shared.as_deref());
    let checkout = shared.or_else(|| folder.ancestors().find(|d| is_checkout_top(d)));
    real_path(&lessons::store_for(folder, checkout)) == real_path(path)
}

/// `None` once every lesson is settled, so copying them ends the notice for good.
fn stranded(path: PathBuf, wait: Duration, known: &KnownLessons) -> Option<StrandedStore> {
    let found = match lessons::read_store_within(&path, wait, lessons::list) {
        Ok(theirs) => {
            let titles = |standing: Standing| {
                theirs.iter().filter(|l| known.standing(l) == standing).map(|l| l.title.clone()).collect::<Vec<_>>()
            };
            StrandedLessons::Unsettled { absent: titles(Standing::Absent), differs: titles(Standing::Differs) }
        }
        Err(e) => StrandedLessons::Unreadable { why: format!("{e:#}"), cause: cause_of(&e) },
    };
    let settled = matches!(&found, StrandedLessons::Unsettled { absent, differs } if absent.is_empty() && differs.is_empty());
    (!settled).then_some(StrandedStore { path, found })
}

fn cause_of(e: &anyhow::Error) -> Cause {
    use rusqlite::ErrorCode::{CannotOpen, DatabaseBusy, DatabaseLocked, PermissionDenied};
    if e.chain().any(|cause| cause.is::<NewerStore>()) {
        return Cause::Newer;
    }
    match e.chain().find_map(|cause| cause.downcast_ref::<rusqlite::Error>()?.sqlite_error_code()) {
        Some(DatabaseBusy | DatabaseLocked) => Cause::InUse,
        Some(CannotOpen | PermissionDenied) => Cause::NoAccess,
        _ => Cause::Broken,
    }
}

#[cfg(test)]
#[path = "lessons_stranded_tests.rs"]
mod tests;
