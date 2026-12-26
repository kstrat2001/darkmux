//! Lessons recorded before the per-repo store moved to the main checkout, in a store no command reads now.
//! Each is named with the command that copies it, and none is moved here. Why: #3800.

use crate::lessons::{self, Lesson};
use std::path::{Path, PathBuf};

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
    let read = [canonical(&in_use), canonical(&global)];
    let mut stores = older_store_paths(&here);
    stores.retain(|p| p.is_file() && !read.contains(&canonical(p)));
    let known = lessons::load_entries(&in_use).unwrap_or_default();
    stores.into_iter().filter_map(|path| stranded(path, &known)).collect()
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
    dirs.into_iter().map(|d| d.join(".darkmux").join("lessons.db")).collect()
}

fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// `None` once every lesson is in the store in use, so copying them ends the notice.
fn stranded(path: PathBuf, known: &[Lesson]) -> Option<StrandedStore> {
    let found = match lessons::load_entries(&path) {
        Ok(theirs) => {
            StrandedLessons::Missing(theirs.iter().filter(|t| !known.iter().any(|k| lessons::same_lesson(k, t))).count())
        }
        Err(e) => StrandedLessons::Unreadable(format!("{e:#}")),
    };
    (found != StrandedLessons::Missing(0)).then_some(StrandedStore { path, found })
}

#[cfg(test)]
#[path = "lessons_stranded_tests.rs"]
mod tests;
