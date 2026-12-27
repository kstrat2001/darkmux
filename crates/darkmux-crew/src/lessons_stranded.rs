//! Lessons recorded before the per-repo store moved to the main checkout, in a store no command reads now.
//! Each is named with the command that copies it, and none is moved here. Why: #3800.

use crate::lessons::{self, real_path, KnownLessons};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrandedStore {
    pub path: PathBuf,
    pub found: StrandedLessons,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StrandedLessons {
    /// How many of its lessons the store in use does not hold.
    Missing(usize),
    Unreadable(String),
}

/// Empty when one store serves both tiers: `$DARKMUX_HOME` names it.
pub fn stranded_stores() -> Vec<StrandedStore> {
    let (Ok(here), Ok(in_use)) = (std::env::current_dir(), lessons::repo_db_path()) else { return Vec::new() };
    let global = lessons::global_db_path();
    if in_use == global {
        return Vec::new();
    }
    let read = [real_path(&in_use), real_path(&global)];
    let mut stores = older_store_paths(&here);
    stores.retain(|p| p.is_file() && !read.contains(&real_path(p)) && !read_from_its_folder(p));
    let known = lessons::read_store(&in_use, KnownLessons::of).unwrap_or_default();
    stores.into_iter().filter_map(|path| stranded(path, &known)).collect()
}

/// Whether work in its own folder still uses it: there each worktree of a bare repository keeps its own, and so does
/// each folder of a repository at `$HOME`. Why: #3800.
fn read_from_its_folder(store: &Path) -> bool {
    let folder = store.parent().and_then(Path::parent);
    folder.is_some_and(|f| lessons::repo_db_path_from(f).is_ok_and(|used| real_path(&used) == real_path(store)))
}

static SAID_AT_LAUNCH: AtomicBool = AtomicBool::new(false);

/// For work that loads lessons: one line, once a process, only when some are left out. Why: #3800.
pub fn launch_notice() -> Option<String> {
    if SAID_AT_LAUNCH.swap(true, Ordering::Relaxed) {
        return None;
    }
    launch_line(&stranded_stores())
}

fn launch_line(stores: &[StrandedStore]) -> Option<String> {
    let (first, rest) = stores.split_first()?;
    let more = if rest.is_empty() { String::new() } else { format!(" (and {} more like it)", rest.len()) };
    Some(format!("{}{more}, so this work goes without them: `darkmux memory lesson list` shows how to copy them", first.describe()))
}

impl StrandedStore {
    /// A shell line that copies the lessons into the store in use, run from anywhere in the repository; `None` for
    /// a store that cannot be read.
    pub fn copy_command(&self) -> Option<String> {
        let home = self.path.parent().filter(|_| matches!(self.found, StrandedLessons::Missing(_)))?;
        Some(format!(
            "DARKMUX_HOME={} darkmux memory lesson export | darkmux memory lesson import --as-new",
            darkmux_types::shell::quote(&home.to_string_lossy())
        ))
    }

    pub fn end_without_copying(&self) -> String {
        format!("to end this notice without copying, delete {}", self.path.display())
    }

    pub fn describe(&self) -> String {
        let path = self.path.display();
        match &self.found {
            StrandedLessons::Missing(n) => format!("{path} holds {n} lesson(s) that darkmux no longer reads"),
            StrandedLessons::Unreadable(why) => {
                format!("{path} is a lessons store darkmux no longer reads, and it could not be opened ({why})")
            }
        }
    }
}

/// `.darkmux/lessons.db` in the working directory and each folder above it up to its checkout's top, then in
/// each worktree: where a store could be before.
fn older_store_paths(here: &Path) -> Vec<PathBuf> {
    let Some(top) = darkmux_types::checkout::current_checkout(here) else { return Vec::new() };
    let mut dirs: Vec<PathBuf> =
        here.ancestors().take_while(|d| d.starts_with(&top)).map(Path::to_path_buf).collect();
    for checkout in darkmux_types::checkout::all_checkouts(here) {
        if !dirs.contains(&checkout) {
            dirs.push(checkout);
        }
    }
    dirs.into_iter().map(|d| lessons::store_in(&d)).collect()
}

/// `None` once the store in use has had every lesson, so copying them ends the notice for good.
fn stranded(path: PathBuf, known: &KnownLessons) -> Option<StrandedStore> {
    let found = match lessons::load_entries(&path) {
        Ok(theirs) => StrandedLessons::Missing(theirs.iter().filter(|t| !known.contains(t)).count()),
        Err(e) => StrandedLessons::Unreadable(format!("{e:#}")),
    };
    (found != StrandedLessons::Missing(0)).then_some(StrandedStore { path, found })
}

#[cfg(test)]
#[path = "lessons_stranded_tests.rs"]
mod tests;
