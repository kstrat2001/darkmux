//! A branch's files its base lacks, read only through [`crate::client_git`]. Why: #3531.

use crate::client_git::WorkCopy;
use crate::client_wire::BranchFile;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ChangesError {
    Listing,
    Unreadable(String),
    TooLarge,
}

/// Two git calls whatever the branch holds; a submodule or a non-UTF-8 changed name is Unreadable. Why: #3531.
pub(crate) fn branch_files(wc: &WorkCopy, base: &str, head: &str, cap: usize) -> Result<Vec<BranchFile>, ChangesError> {
    let listing = crate::client_git::run(wc, None, &["diff", "--no-renames", "--raw", "--no-abbrev", "-z", base, head])
        .ok_or(ChangesError::Listing)?;
    let changes = parse_raw(&listing.stdout);
    // Read up to the first unreadable file, so a cap passed before it still answers TooLarge.
    let wanted: Vec<&Change> = changes.iter().take_while(|c| c.readable()).filter(|c| !c.deleted).collect();
    let mut blobs = read_blobs(wc, &wanted, cap)?.into_iter();
    let mut files = Vec::with_capacity(changes.len());
    for change in &changes {
        let path = String::from_utf8_lossy(&change.path).into_owned();
        if change.deleted {
            files.push(BranchFile { path, deleted: Some(true), mode: None, content: None });
            continue;
        }
        let Some(blob) = blobs.next() else {
            return Err(ChangesError::Unreadable(path));
        };
        files.push(BranchFile {
            path,
            deleted: None,
            mode: Some(change.mode.clone()),
            content: Some(crate::client_workspace::base64_encode(&blob)),
        });
    }
    Ok(files)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Change {
    path: Vec<u8>,
    deleted: bool,
    mode: String,
    oid: String,
}

impl Change {
    /// A submodule is refused later, when its "blob" turns out not to be one.
    fn readable(&self) -> bool {
        self.deleted || std::str::from_utf8(&self.path).is_ok()
    }
}

/// `git diff --raw -z --no-abbrev` with no renames: `:<old mode> <new mode>
/// <old id> <new id> <status>` NUL `<path>` NUL, per file.
fn parse_raw(raw: &[u8]) -> Vec<Change> {
    let mut fields = raw.split(|b| *b == 0).filter(|f| !f.is_empty());
    let mut out = Vec::new();
    while let (Some(meta), Some(path)) = (fields.next(), fields.next()) {
        let meta = String::from_utf8_lossy(meta);
        let parts: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
        let [_, mode, _, oid, status] = parts.as_slice() else { continue };
        out.push(Change {
            path: path.to_vec(),
            deleted: status.starts_with('D'),
            mode: mode.to_string(),
            oid: oid.to_string(),
        });
    }
    out
}

fn read_blobs(wc: &WorkCopy, wanted: &[&Change], cap: usize) -> Result<Vec<Vec<u8>>, ChangesError> {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::process::Stdio;
    let Some(first) = wanted.first() else {
        return Ok(Vec::new());
    };
    let unreadable = |c: &Change| ChangesError::Unreadable(String::from_utf8_lossy(&c.path).into_owned());
    let mut child = crate::client_git::command(wc, None, &["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| unreadable(first))?;
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(unreadable(first));
    };
    let ids: String = wanted.iter().map(|c| format!("{}\n", c.oid)).collect();
    std::thread::scope(|s| {
        // Own thread: git answers as it reads, so a full pipe each way would stall both.
        s.spawn(move || {
            let _ = stdin.write_all(ids.as_bytes());
        });
        let mut out = BufReader::new(stdout);
        let mut blobs = Vec::with_capacity(wanted.len());
        let mut total = 0usize;
        let mut read = || -> Result<(), ChangesError> {
            for change in wanted {
                let mut header = String::new();
                out.read_line(&mut header).map_err(|_| unreadable(change))?;
                let size = blob_size(&header).ok_or_else(|| unreadable(change))?;
                total += size;
                if total > cap {
                    return Err(ChangesError::TooLarge);
                }
                let mut blob = vec![0u8; size + 1];
                out.read_exact(&mut blob).map_err(|_| unreadable(change))?;
                blob.pop();
                blobs.push(blob);
            }
            Ok(())
        };
        let result = read();
        // Killed, not drained: git stops at once and the writer fails on the closed pipe.
        let _ = child.kill();
        let _ = child.wait();
        result.map(|()| blobs)
    })
}

/// `None` for anything but `<oid> blob <size>` (`<oid> missing`, a submodule's commit).
fn blob_size(header: &str) -> Option<usize> {
    let mut parts = header.trim_end_matches('\n').split(' ').skip(1);
    match (parts.next(), parts.next()) {
        (Some("blob"), Some(size)) => size.parse().ok(),
        _ => None,
    }
}

#[cfg(test)]
#[path = "client_changes_tests.rs"]
mod tests;
