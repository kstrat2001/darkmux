//! Read and write paths must resolve inside the workspace root after symlinks are
//! resolved; Bash is bounded by the sandbox instead: #905.

use anyhow::{anyhow, Context, Result};
use std::path::{Path, PathBuf};

pub const DEFAULT_WORKSPACE: &str = "/workspace";

/// Set by the host when its sandbox cannot place the workspace at `/workspace`: #3112.
pub const WORKSPACE_ENV: &str = "DARKMUX_RUNTIME_WORKSPACE";

pub fn root() -> PathBuf {
    match std::env::var_os(WORKSPACE_ENV) {
        Some(dir) if !dir.is_empty() => dir.into(),
        _ => DEFAULT_WORKSPACE.into(),
    }
}

/// The workspace's name in model-facing text when the root moved; a host path never
/// reaches a model: #3654.
pub const CURRENT_DIR: &str = ".";

fn moved(root: &Path) -> bool {
    root.as_os_str() != DEFAULT_WORKSPACE
}

/// The runtime's own sentences that name `/workspace`, said for a workspace that is the
/// current directory: #3654.
const HOST_PHRASES: &[(&str, &str)] = &[
    ("(cwd = /workspace)", "(the workspace is its current directory)"),
    ("Path may be absolute (/workspace/...) or relative.", "Path is relative to the current directory, which is the workspace."),
    ("Absolute /workspace/... or workspace-relative.", "Relative to the current directory, which is the workspace."),
    ("Runs with cwd=/workspace.", "Runs with the workspace as its current directory."),
    ("with cwd=/workspace", "with the workspace as its current directory"),
    ("inside /workspace", "inside the workspace"),
    ("outside /workspace", "outside the workspace"),
];

/// Byte-identical under the default root (contract 6); under a moved root `/workspace`
/// at a path boundary becomes [`CURRENT_DIR`]: #3654.
pub fn naming_root(text: &str) -> String {
    if !moved(&root()) {
        return text.to_string();
    }
    naming(text, CURRENT_DIR)
}

/// [`naming_root`] after [`HOST_PHRASES`]; byte-identical under the default root.
pub fn describing_root(text: &str) -> String {
    if !moved(&root()) {
        return text.to_string();
    }
    let phrased = HOST_PHRASES.iter().fold(text.to_string(), |t, (from, to)| t.replace(from, to));
    naming(&phrased, CURRENT_DIR)
}

/// Only where `/workspace` is the path itself; `/workspace2` and `/data/workspace` are
/// other paths: #3112.
fn naming(text: &str, name: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut from = 0;
    while let Some(found) = text[from..].find(DEFAULT_WORKSPACE) {
        let at = from + found;
        let end = at + DEFAULT_WORKSPACE.len();
        // The boundary is read from the whole text, never the slice after the last match.
        let before_ok = text[..at].chars().next_back().is_none_or(|c| !is_path_char(c));
        let after_ok = text[end..].chars().next().is_none_or(|c| c == '/' || !is_name_char(c));
        out.push_str(&text[from..at]);
        out.push_str(if before_ok && after_ok { name } else { DEFAULT_WORKSPACE });
        from = end;
    }
    out.push_str(&text[from..]);
    out
}

/// The path itself under the default root; under a moved root, relative to the
/// workspace or only "outside", never the host path: #3654.
#[derive(PartialEq, Eq)]
pub enum Shown {
    Path(PathBuf),
    Relative(PathBuf),
    Outside,
}

pub fn shown(path: &Path) -> Shown {
    shown_under(path, &root())
}

pub fn shown_under(path: &Path, root: &Path) -> Shown {
    if !moved(root) {
        return Shown::Path(path.to_path_buf());
    }
    let canonical = root.canonicalize().ok();
    let inside = [Some(root), canonical.as_deref()].into_iter().flatten().find_map(|r| path.strip_prefix(r).ok());
    match inside {
        Some(rel) if rel.as_os_str().is_empty() => Shown::Relative(CURRENT_DIR.into()),
        Some(rel) => Shown::Relative(rel.to_path_buf()),
        None => Shown::Outside,
    }
}

const OUTSIDE: &str = "a path outside the workspace";

impl std::fmt::Display for Shown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Shown::Path(p) | Shown::Relative(p) => write!(f, "{}", p.display()),
            Shown::Outside => f.write_str(OUTSIDE),
        }
    }
}

/// A path's own quoted `Debug`, so a container's messages are unchanged.
impl std::fmt::Debug for Shown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Shown::Path(p) | Shown::Relative(p) => write!(f, "{p:?}"),
            Shown::Outside => f.write_str(OUTSIDE),
        }
    }
}

fn is_name_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-'
}

/// A character that can come before `/workspace` inside a longer path.
fn is_path_char(c: char) -> bool {
    is_name_char(c) || c == '/' || c == '.' || c == '~'
}

/// The path must exist; its canonical form is checked against the root.
pub fn resolve_read(input: &str, workspace_root: &Path) -> Result<PathBuf> {
    if input.is_empty() {
        return Err(anyhow!("path is empty"));
    }

    let initial = if Path::new(input).is_absolute() {
        PathBuf::from(input)
    } else {
        workspace_root.join(input)
    };

    let canonical = initial
        .canonicalize()
        .with_context(|| format!("resolving path: {input}"))?;

    let canonical_root = workspace_root
        .canonicalize()
        .with_context(|| format!("workspace root unavailable: {:?}", shown(workspace_root)))?;

    if !canonical.starts_with(&canonical_root) {
        return Err(anyhow!(
            "path escapes workspace: {input} → {:?}", shown(&canonical)
        ));
    }

    Ok(canonical)
}

/// The parent must exist and is canonicalized and checked; the file may not exist yet.
pub fn resolve_write(input: &str, workspace_root: &Path) -> Result<PathBuf> {
    if input.is_empty() {
        return Err(anyhow!("path is empty"));
    }

    let initial = if Path::new(input).is_absolute() {
        PathBuf::from(input)
    } else {
        workspace_root.join(input)
    };

    let filename = initial
        .file_name()
        .ok_or_else(|| anyhow!("path has no filename component: {input}"))?
        .to_owned();

    let parent = initial
        .parent()
        .ok_or_else(|| anyhow!("path has no parent component: {input}"))?;

    let canonical_parent = parent
        .canonicalize()
        .with_context(|| format!("resolving parent of {input}: {:?}", shown(parent)))?;

    let canonical_root = workspace_root
        .canonicalize()
        .with_context(|| format!("workspace root unavailable: {:?}", shown(workspace_root)))?;

    if !canonical_parent.starts_with(&canonical_root) {
        return Err(anyhow!(
            "write parent escapes workspace: {input} → {:?}", shown(&canonical_parent)
        ));
    }

    let target = canonical_parent.join(filename);

    // The final component is joined raw, so refuse an existing symlink there: #883.
    if let Ok(meta) = std::fs::symlink_metadata(&target) {
        if meta.file_type().is_symlink() {
            return Err(anyhow!(
                "refusing to write through a symlink: {input} → {:?}", shown(&target)
            ));
        }
    }

    Ok(target)
}

/// Not a regular file. Why every file tool opens with `O_NONBLOCK` and refuses one:
/// #3643.
#[derive(Debug)]
pub struct NotRegular {
    pub path: PathBuf,
    pub kind: &'static str,
}

impl std::fmt::Display for NotRegular {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?} is {}, not a regular file; read, edit, write and search work only on regular files", shown(&self.path), self.kind)
    }
}

impl std::error::Error for NotRegular {}

#[derive(Debug)]
pub struct TooLarge {
    pub path: PathBuf,
    pub size: u64,
    pub cap: u64,
}

impl std::fmt::Display for TooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:?} is {} bytes, over the {}-byte limit of a tool that takes a whole file; work on it with `bash` instead",
            shown(&self.path), self.size, self.cap
        )
    }
}

impl std::error::Error for TooLarge {}

#[cfg(unix)]
fn irregular_kind(file_type: std::fs::FileType) -> Option<&'static str> {
    use std::os::unix::fs::FileTypeExt;
    let kinds = [
        (file_type.is_file(), ""),
        (file_type.is_dir(), "a directory"),
        (file_type.is_fifo(), "a named pipe (FIFO)"),
        (file_type.is_socket(), "a socket"),
        (file_type.is_char_device(), "a character device"),
        (file_type.is_block_device(), "a block device"),
    ];
    match kinds.iter().find(|(is, _)| *is) {
        Some((_, "")) => None,
        Some((_, kind)) => Some(kind),
        None => Some("not a regular file"),
    }
}

#[cfg(not(unix))]
fn irregular_kind(file_type: std::fs::FileType) -> Option<&'static str> {
    (!file_type.is_file()).then_some(if file_type.is_dir() { "a directory" } else { "not a regular file" })
}

fn regular(path: &Path, meta: &std::fs::Metadata) -> Result<()> {
    match irregular_kind(meta.file_type()) {
        Some(kind) => Err(NotRegular { path: path.to_path_buf(), kind }.into()),
        None => Ok(()),
    }
}

/// `O_NOFOLLOW` refuses a symlink raced in at the final component: #3074. `O_NONBLOCK`
/// keeps a pipe swapped in from blocking the open: #3643.
fn no_follow_no_block(options: &mut std::fs::OpenOptions) -> &mut std::fs::OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
    }
    #[cfg(not(unix))]
    {
        options
    }
}

/// Refuses anything but a regular file before a byte is read.
fn open_regular(path: &Path) -> Result<(std::fs::File, u64)> {
    let file = no_follow_no_block(std::fs::OpenOptions::new().read(true))
        .open(path)
        .with_context(|| format!("opening {:?} with O_NOFOLLOW", shown(path)))?;
    let meta = file.metadata().with_context(|| format!("stat {:?}", shown(path)))?;
    regular(path, &meta)?;
    Ok((file, meta.len()))
}

/// Its size is what the file held when opened, or more if it grew while being read.
#[derive(Debug)]
pub struct FileStart {
    pub bytes: Vec<u8>,
    pub whole: bool,
    pub size: u64,
}

/// Never holds more than `cap` bytes, plus one to tell whether there is more.
pub fn read_regular(path: &Path, cap: u64) -> Result<FileStart> {
    let (file, size) = open_regular(path)?;
    read_capped(file, size, cap, path)
}

fn read_capped(file: std::fs::File, size: u64, cap: u64, path: &Path) -> Result<FileStart> {
    use std::io::Read;
    let mut bytes = Vec::with_capacity(size.min(cap) as usize);
    file.take(cap.saturating_add(1))
        .read_to_end(&mut bytes)
        .with_context(|| format!("reading {:?}", shown(path)))?;
    let whole = bytes.len() as u64 <= cap;
    let size = size.max(bytes.len() as u64);
    bytes.truncate(cap as usize);
    Ok(FileStart { bytes, whole, size })
}

/// Refused unread ([`TooLarge`]) when over `cap` bytes.
pub fn read_whole_regular_bytes(path: &Path, cap: u64) -> Result<Vec<u8>> {
    let (file, size) = open_regular(path)?;
    if size > cap {
        return Err(TooLarge { path: path.to_path_buf(), size, cap }.into());
    }
    let start = read_capped(file, size, cap, path)?;
    if !start.whole {
        return Err(TooLarge { path: path.to_path_buf(), size: start.size, cap }.into());
    }
    Ok(start.bytes)
}

pub fn read_whole_regular(path: &Path, cap: u64) -> Result<String> {
    String::from_utf8(read_whole_regular_bytes(path, cap)?).with_context(|| format!("reading {:?}: not UTF-8 text", shown(path)))
}

/// Never through a symlink at the final component, never to a pipe or device: #3643. A sibling temp file renamed
/// over the target, so a killed write or a full disk leaves the old content whole: #3985.
pub fn write_file_nofollow(path: &Path, content: &[u8]) -> Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if !meta.file_type().is_symlink() {
            regular(path, &meta)?;
        }
    }
    let written = match open_to_overwrite(path)? {
        Some((file, old)) => overwrite(path, file, &old, content),
        None => write_beside_then_rename(path, content, None),
    };
    written.with_context(|| format!("writing to {:?}", shown(path)))
}

/// Not truncated, so a target this process may not write is refused untouched; `None` when nothing is there: #3985.
fn open_to_overwrite(path: &Path) -> Result<Option<(std::fs::File, std::fs::Metadata)>> {
    let file = match no_follow_no_block(std::fs::OpenOptions::new().write(true)).open(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        opened => opened.with_context(|| format!("opening {:?} with O_NOFOLLOW", shown(path)))?,
    };
    // Again on the open file: one swapped in after the check before the open.
    let meta = file.metadata().with_context(|| format!("stat {:?}", shown(path)))?;
    regular(path, &meta)?;
    Ok(Some((file, meta)))
}

/// In place only for a file with another hard link, or where no sibling may replace it: #3985.
fn overwrite(path: &Path, mut file: std::fs::File, old: &std::fs::Metadata, content: &[u8]) -> std::io::Result<()> {
    if !has_another_name(old) {
        match write_beside_then_rename(path, content, Some(old)) {
            Err(e) if may_not_replace(e.kind()) => {}
            done => return done,
        }
    }
    file.set_len(0)?;
    std::io::Write::write_all(&mut file, content)
}

/// The folder takes no new file, or the target is a mount point. Never a full disk, where truncating loses it: #3985.
fn may_not_replace(kind: std::io::ErrorKind) -> bool {
    use std::io::ErrorKind::{PermissionDenied, ReadOnlyFilesystem, ResourceBusy};
    matches!(kind, PermissionDenied | ReadOnlyFilesystem | ResourceBusy)
}

fn write_beside_then_rename(path: &Path, content: &[u8], old: Option<&std::fs::Metadata>) -> std::io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let name = format!(".dm-tmp.{}.{nanos}.{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
    let tmp = path.with_file_name(name);
    let mut file = create_temp(&tmp, old)?;
    let put = std::io::Write::write_all(&mut file, content)
        .and_then(|()| old.map_or(Ok(()), |old| take_after(&file, old)))
        .and_then(|()| std::fs::rename(&tmp, path));
    if put.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    put
}

/// Owner-only until it has the target's mode, so a private file's text is never readable beside it: #3985.
fn create_temp(tmp: &Path, old: Option<&std::fs::Metadata>) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    no_follow_no_block(options.write(true).create_new(true));
    #[cfg(unix)]
    if old.is_some() {
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    }
    #[cfg(not(unix))]
    let _ = old;
    options.open(tmp)
}

#[cfg(unix)]
fn has_another_name(meta: &std::fs::Metadata) -> bool {
    std::os::unix::fs::MetadataExt::nlink(meta) > 1
}

#[cfg(not(unix))]
fn has_another_name(_: &std::fs::Metadata) -> bool {
    false
}

/// `old`'s mode, less the setuid and setgid bits a write clears. A file of another owner or group is not replaced.
/// Why: #3985.
#[cfg(unix)]
fn take_after(file: &std::fs::File, old: &std::fs::Metadata) -> std::io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let new = file.metadata()?;
    if (new.uid(), new.gid()) != (old.uid(), old.gid()) {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    file.set_permissions(std::fs::Permissions::from_mode(old.mode() & 0o777))
}

#[cfg(not(unix))]
fn take_after(file: &std::fs::File, old: &std::fs::Metadata) -> std::io::Result<()> {
    file.set_permissions(old.permissions())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    /// Why: #3654.
    #[test]
    #[serial_test::serial(runtime_workspace_env)]
    fn model_facing_text_names_the_current_directory_only_when_the_root_moved() {
        let text = "runs with cwd=/workspace; paths inside /workspace/...";
        std::env::remove_var(WORKSPACE_ENV);
        assert_eq!(naming_root(text), text);
        assert_eq!(describing_root(text), text);
        std::env::set_var(WORKSPACE_ENV, "/Users/op/ws");
        let (named, described) = (naming_root(text), describing_root(text));
        // A sentence no phrase covers still names no path of the host's.
        let uncovered = describing_root("then read /workspace/a.rs");
        std::env::remove_var(WORKSPACE_ENV);
        assert_eq!(named, "runs with cwd=.; paths inside ./...");
        assert_eq!(described, "runs with the workspace as its current directory; paths inside the workspace/...");
        assert_eq!(uncovered, "then read ./a.rs");
    }

    /// Its names, and its inode by name.
    fn listing(dir: &Path) -> Vec<(String, u64)> {
        use std::os::unix::fs::MetadataExt;
        let mut all: Vec<(String, u64)> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap())
            .map(|e| (e.file_name().into_string().unwrap(), e.metadata().unwrap().ino()))
            .collect();
        all.sort();
        all
    }

    fn chmod(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    fn is_root() -> bool {
        unsafe { libc::geteuid() == 0 }
    }

    /// Replaced by a rename, so its old content is whole until the new one is. Why: #3985.
    #[test]
    fn an_overwrite_replaces_the_file_and_keeps_its_mode() {
        let ws = fresh_workspace();
        let target = ws.path().join("code.rs");
        fs::write(&target, "old\n").unwrap();
        chmod(&target, 0o640);
        let before = listing(ws.path());

        write_file_nofollow(&target, b"new\n").unwrap();
        assert_eq!((fs::read_to_string(&target).unwrap().as_str(), mode(&target)), ("new\n", 0o640));
        let after = listing(ws.path());
        assert_eq!(after.len(), 1, "no temp file is left: {after:?}");
        assert_ne!(after[0].1, before[0].1, "another file under the same name");
    }

    /// Why: #3985.
    #[test]
    fn a_file_of_another_group_keeps_it() {
        use std::os::unix::fs::{chown, MetadataExt};
        let ws = fresh_workspace();
        let target = ws.path().join("f");
        fs::write(&target, "a longer old text").unwrap();
        let own = fs::metadata(&target).unwrap().gid();
        let mut groups = [0 as libc::gid_t; 64];
        let n = unsafe { libc::getgroups(64, groups.as_mut_ptr()) }.max(0) as usize;
        let Some(other) = groups[..n].iter().copied().find(|g| *g != own && chown(&target, None, Some(*g)).is_ok()) else {
            return;
        };
        write_file_nofollow(&target, b"new").unwrap();
        assert_eq!((fs::read_to_string(&target).unwrap().as_str(), fs::metadata(&target).unwrap().gid()), ("new", other));
        assert_eq!(listing(ws.path()).len(), 1);
    }

    /// Why: #3985.
    #[test]
    fn only_a_refusal_to_replace_falls_back_to_a_write_in_place() {
        use std::io::ErrorKind::*;
        let falls: Vec<_> = [PermissionDenied, ReadOnlyFilesystem, ResourceBusy, StorageFull, QuotaExceeded, FileTooLarge, NotFound, Other]
            .into_iter()
            .filter(|k| may_not_replace(*k))
            .collect();
        assert_eq!(falls, [PermissionDenied, ReadOnlyFilesystem, ResourceBusy]);
    }

    /// Why: #3985.
    #[test]
    fn a_failed_rename_leaves_no_temp_file() {
        let ws = fresh_workspace();
        let folder = ws.path().join("folder");
        fs::create_dir(&folder).unwrap();
        assert!(write_beside_then_rename(&folder, b"x", None).is_err());
        assert_eq!(listing(ws.path()).len(), 1);
    }

    /// Why: #3985.
    #[test]
    fn the_temp_file_of_an_overwrite_is_owner_only_until_it_takes_the_targets_mode() {
        let ws = fresh_workspace();
        let (old, tmp) = (ws.path().join("old"), ws.path().join("tmp"));
        fs::write(&old, "x").unwrap();
        chmod(&old, 0o6750);
        let meta = fs::metadata(&old).unwrap();
        let file = create_temp(&tmp, Some(&meta)).unwrap();
        assert_eq!(mode(&tmp), 0o600);
        take_after(&file, &meta).unwrap();
        assert_eq!(mode(&tmp), 0o750, "the setuid and setgid bits go, as a write clears them");
    }

    /// Why: #3985.
    #[test]
    fn a_new_file_gets_the_mode_any_new_file_gets() {
        let ws = fresh_workspace();
        fs::File::create(ws.path().join("plain")).unwrap();
        write_file_nofollow(&ws.path().join("written"), b"x").unwrap();
        assert_eq!(mode(&ws.path().join("written")), mode(&ws.path().join("plain")));
        assert_eq!(listing(ws.path()).len(), 2);
    }

    /// Why: #3985.
    #[test]
    fn a_hard_linked_file_is_written_in_place_so_every_name_sees_it() {
        let ws = fresh_workspace();
        let (one, two) = (ws.path().join("one"), ws.path().join("two"));
        fs::write(&one, "a longer old text").unwrap();
        fs::hard_link(&one, &two).unwrap();
        write_file_nofollow(&one, b"new").unwrap();
        assert_eq!(fs::read_to_string(&two).unwrap(), "new");
        assert_eq!(listing(ws.path()).len(), 2);
    }

    /// Why: #3985.
    #[test]
    fn a_writable_file_in_a_folder_that_takes_no_sibling_is_written_in_place() {
        if is_root() {
            return;
        }
        let ws = fresh_workspace();
        let target = ws.path().join("f");
        fs::write(&target, "a longer old text").unwrap();
        chmod(ws.path(), 0o555);
        let written = write_file_nofollow(&target, b"new");
        chmod(ws.path(), 0o755);
        written.unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
    }

    /// Though the folder would let it be replaced; 0464 is writable to others only. Why: #3985.
    #[test]
    fn a_file_its_owner_may_not_write_is_refused_untouched() {
        if is_root() {
            return;
        }
        let ws = fresh_workspace();
        let target = ws.path().join("f");
        fs::write(&target, "old").unwrap();
        for unwritable in [0o444, 0o464] {
            chmod(&target, unwritable);
            let err = write_file_nofollow(&target, b"new").unwrap_err();
            assert_eq!(err.downcast_ref::<std::io::Error>().map(|e| e.kind()), Some(std::io::ErrorKind::PermissionDenied), "{err:#}");
            assert_eq!((fs::read_to_string(&target).unwrap().as_str(), listing(ws.path()).len()), ("old", 1));
        }
    }

    /// Why: #3985.
    #[test]
    fn write_file_nofollow_refuses_symlink_without_replacing_it() {
        let ws = fresh_workspace();
        let (outside, link) = (ws.path().join("outside.txt"), ws.path().join("link.txt"));
        fs::write(&outside, "secret\n").unwrap();
        symlink(&outside, &link).unwrap();
        let err = write_file_nofollow(&link, b"overwritten\n").unwrap_err();
        assert!(format!("{err:#}").contains("O_NOFOLLOW"), "{err:#}");
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "secret\n");
    }

    /// The user's message is renamed; `--system` is sent as passed, because the host
    /// hashed it: #3654.
    #[test]
    fn the_users_message_is_renamed_and_the_system_prompt_is_sent_as_passed() {
        let prompt = naming("the repository is mounted at `/workspace/<source>`, not /workspace2", CURRENT_DIR);
        assert_eq!(prompt, "the repository is mounted at `./<source>`, not /workspace2");
        let entry = include_str!("../lib.rs");
        assert!(entry.contains("let prompt = tools::workspace::naming_root(&prompt);"), "the entry renames the user's message");
        assert!(
            entry.contains("let system_prompt = args.system.take().unwrap_or_else(|| tools::workspace::describing_root(&default_system_prompt()));"),
            "the entry sends `--system` as passed and renames only its own default"
        );
    }

    #[test]
    fn workspace_is_renamed_only_at_a_path_boundary() {
        let renamed = |t: &str| naming(t, CURRENT_DIR);
        assert_eq!(renamed("/workspace"), ".");
        assert_eq!(renamed("at `/workspace/<source>`."), "at `./<source>`.");
        assert_eq!(renamed("cd /workspace && ls /workspace/src"), "cd . && ls ./src");
        assert_eq!(renamed("(/workspace), /workspace."), "(.), ..");
        for kept in ["/workspace2/x", "/workspaces", "/workspace_x", "/workspace-y", "/data/workspace/x", "a/workspace"] {
            assert_eq!(renamed(kept), kept, "{kept}");
        }
        // Only the root is renamed.
        assert_eq!(renamed("/workspace/workspace/x"), "./workspace/x");
        assert_eq!(renamed("/workspace2/workspace"), "/workspace2/workspace");
    }

    /// Every rewritten sentence is one the runtime itself says: #3654.
    #[test]
    fn every_host_phrase_matches_the_runtimes_own_text() {
        let mut own = vec![crate::default_system_prompt()];
        for tool in crate::tools::Tool::ALL {
            own.push(tool.description().to_string());
            own.push(tool.parameters_schema().to_string());
        }
        for (from, _) in HOST_PHRASES {
            assert!(own.iter().any(|t| t.contains(from)), "{from:?} matches none of the runtime's own text");
        }
    }

    /// Why: #3112, #3654.
    #[test]
    #[serial_test::serial(runtime_workspace_env)]
    fn the_root_and_the_tool_definitions_follow_the_env_override() {
        std::env::remove_var(WORKSPACE_ENV);
        assert_eq!(root(), Path::new(DEFAULT_WORKSPACE));
        let read = serde_json::to_string(&crate::tools::Tool::Read.to_tool_def()).unwrap();
        assert!(read.contains("/workspace/"), "{read}");
        std::env::set_var(WORKSPACE_ENV, "");
        assert_eq!(root(), Path::new(DEFAULT_WORKSPACE), "empty is unset");
        std::env::set_var(WORKSPACE_ENV, "/Users/op/ws");
        assert_eq!(root(), Path::new("/Users/op/ws"));
        let defs: Vec<String> = crate::tools::Tool::ALL.iter().map(|t| serde_json::to_string(&t.to_tool_def()).unwrap()).collect();
        let default_prompt = describing_root(&crate::default_system_prompt());
        std::env::remove_var(WORKSPACE_ENV);
        for text in defs.iter().chain([&default_prompt]) {
            assert!(!text.contains("/workspace") && !text.contains("/Users/op"), "{text}");
        }
        let bash = &defs[crate::tools::Tool::ALL.iter().position(|t| t.name() == "bash").unwrap()];
        assert!(bash.contains("Runs with the workspace as its current directory."), "{bash}");
    }

    /// Why: #3654.
    #[test]
    fn a_path_is_shown_relative_to_a_moved_root_and_as_itself_in_a_container() {
        let ws = fresh_workspace();
        let real = ws.path().canonicalize().unwrap();
        let container = shown_under(Path::new("/workspace/src/a.rs"), Path::new(DEFAULT_WORKSPACE));
        assert_eq!(format!("{container:?} {container}"), format!("{:?} /workspace/src/a.rs", Path::new("/workspace/src/a.rs")));
        for root in [ws.path(), real.as_path()] {
            for inside in [root.join("src/a.rs"), real.join("src/a.rs")] {
                let s = shown_under(&inside, root);
                assert_eq!(format!("{s:?} {s}"), "\"src/a.rs\" src/a.rs");
            }
            assert_eq!(format!("{}", shown_under(&real, root)), ".");
            let outside = shown_under(Path::new("/Users/op/.ssh/id"), root);
            assert_eq!(format!("{outside:?} {outside}"), "a path outside the workspace a path outside the workspace");
        }
    }

    /// Why: #3654.
    #[test]
    #[serial_test::serial(runtime_workspace_env)]
    fn a_refusal_under_a_moved_root_names_no_host_path() {
        let ws = fresh_workspace();
        let outside = fresh_workspace();
        fs::write(outside.path().join("secret"), "s").unwrap();
        symlink(outside.path().join("secret"), ws.path().join("link")).unwrap();
        fs::create_dir(ws.path().join("dir")).unwrap();
        fs::write(ws.path().join("big"), "0123456789").unwrap();
        std::env::set_var(WORKSPACE_ENV, ws.path());
        let errors = [
            resolve_read(&format!("../{}/secret", outside.path().file_name().unwrap().to_string_lossy()), ws.path()).unwrap_err(),
            resolve_read("link", ws.path()).unwrap_err(),
            resolve_write("missing/x", ws.path()).unwrap_err(),
            resolve_write("link", ws.path()).unwrap_err(),
            read_regular(&ws.path().canonicalize().unwrap().join("dir"), 4).unwrap_err(),
            read_whole_regular(&ws.path().canonicalize().unwrap().join("big"), 4).unwrap_err(),
        ]
        .map(|e| format!("{e:#}"));
        std::env::remove_var(WORKSPACE_ENV);
        let real = ws.path().canonicalize().unwrap();
        let tmp = std::env::temp_dir().canonicalize().unwrap();
        for text in errors {
            for private in [ws.path(), real.as_path(), outside.path(), tmp.as_path()] {
                assert!(!text.contains(&private.display().to_string()), "{text}");
            }
        }
    }

    fn fresh_workspace() -> tempfile::TempDir {
        tempfile::Builder::new().prefix("darkmux-runtime-workspace-test").tempdir()
            .expect("create tempdir")
    }

    #[test]
    fn read_accepts_existing_file_inside_workspace() {
        let ws = fresh_workspace();
        let file = ws.path().join("hello.txt");
        fs::write(&file, b"hi").unwrap();

        let result = resolve_read("hello.txt", ws.path()).unwrap();
        assert_eq!(result, file.canonicalize().unwrap());
    }

    #[test]
    fn read_accepts_nested_path() {
        let ws = fresh_workspace();
        let sub = ws.path().join("sub");
        fs::create_dir(&sub).unwrap();
        let file = sub.join("nested.txt");
        fs::write(&file, b"nested").unwrap();

        let result = resolve_read("sub/nested.txt", ws.path()).unwrap();
        assert_eq!(result, file.canonicalize().unwrap());
    }

    #[test]
    fn read_rejects_dotdot_escape() {
        let ws = fresh_workspace();
        let outside = ws.path().parent().unwrap().join("escape-target.txt");
        let _ = fs::write(&outside, b"shouldnt see this");

        let escape_attempt = format!("../{}", outside.file_name().unwrap().to_string_lossy());
        let err = resolve_read(&escape_attempt, ws.path()).unwrap_err();
        assert!(
            err.to_string().contains("escapes workspace"),
            "expected escape error, got: {err}"
        );

        let _ = fs::remove_file(&outside);
    }

    #[test]
    fn read_rejects_absolute_path_outside_workspace() {
        let ws = fresh_workspace();
        // /etc/hosts exists on macOS, Linux and Alpine; /etc/hostname is missing on macOS.
        let err = resolve_read("/etc/hosts", ws.path()).unwrap_err();
        assert!(
            err.to_string().contains("escapes workspace"),
            "expected escape error, got: {err}"
        );
    }

    #[test]
    fn read_rejects_symlink_target_outside_workspace() {
        let ws = fresh_workspace();
        let outside = ws.path().parent().unwrap().join("link-target.txt");
        fs::write(&outside, b"secret").unwrap();
        let link = ws.path().join("leak");
        symlink(&outside, &link).unwrap();

        let err = resolve_read("leak", ws.path()).unwrap_err();
        assert!(
            err.to_string().contains("escapes workspace"),
            "expected escape error, got: {err}"
        );

        let _ = fs::remove_file(&outside);
    }

    #[test]
    fn read_rejects_empty_path() {
        let ws = fresh_workspace();
        let err = resolve_read("", ws.path()).unwrap_err();
        assert!(err.to_string().contains("empty"));
    }

    #[test]
    fn read_rejects_nonexistent_file() {
        let ws = fresh_workspace();
        let err = resolve_read("nope.txt", ws.path()).unwrap_err();
        assert!(err.to_string().contains("resolving path"));
    }

    #[test]
    fn read_rejects_workspace2_lookalike_prefix() {
        // A sibling whose name starts with the workspace's: component-wise matching refuses it.
        let tmp = tempfile::Builder::new().prefix("darkmux-lookalike").tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        let workspace2 = tmp.path().join("workspace2");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir(&workspace2).unwrap();
        let target = workspace2.join("foo.txt");
        fs::write(&target, b"x").unwrap();

        let absolute = target.to_string_lossy().into_owned();
        let err = resolve_read(&absolute, &workspace).unwrap_err();
        assert!(
            err.to_string().contains("escapes workspace"),
            "expected escape error, got: {err}"
        );
    }

    #[test]
    fn write_accepts_new_file_inside_workspace() {
        let ws = fresh_workspace();
        let result = resolve_write("new-file.txt", ws.path()).unwrap();
        assert!(result.starts_with(ws.path().canonicalize().unwrap()));
        assert_eq!(result.file_name().unwrap(), "new-file.txt");
    }

    #[test]
    fn write_rejects_dotdot_escape() {
        let ws = fresh_workspace();
        let err = resolve_write("../escape.txt", ws.path()).unwrap_err();
        assert!(
            err.to_string().contains("escapes workspace"),
            "expected escape error, got: {err}"
        );
    }

    #[test]
    fn write_rejects_absolute_outside() {
        let ws = fresh_workspace();
        let err = resolve_write("/tmp/escape.txt", ws.path()).unwrap_err();
        assert!(
            err.to_string().contains("escapes workspace"),
            "expected escape error, got: {err}"
        );
    }

    #[test]
    fn write_rejects_path_through_symlink_escape() {
        let ws = fresh_workspace();
        let outside_dir = ws.path().parent().unwrap().join("outside-dir");
        fs::create_dir(&outside_dir).unwrap();
        let leak = ws.path().join("leak");
        symlink(&outside_dir, &leak).unwrap();

        let err = resolve_write("leak/sneak.txt", ws.path()).unwrap_err();
        assert!(
            err.to_string().contains("escapes workspace"),
            "expected escape error, got: {err}"
        );

        let _ = fs::remove_dir(&outside_dir);
    }

    #[test]
    fn write_rejects_symlink_at_final_component() {
        // #883: only an lstat on the final component catches this.
        let ws = fresh_workspace();
        let outside = ws.path().parent().unwrap().join("final-link-target.txt");
        fs::write(&outside, b"host secret").unwrap();
        let link = ws.path().join("leak");
        symlink(&outside, &link).unwrap();

        let err = resolve_write("leak", ws.path()).unwrap_err();
        assert!(
            err.to_string().contains("symlink"),
            "expected symlink refusal, got: {err}"
        );

        let _ = fs::remove_file(&outside);
    }

    #[test]
    fn write_rejects_when_parent_dir_doesnt_exist() {
        let ws = fresh_workspace();
        let err = resolve_write("does-not-exist/file.txt", ws.path()).unwrap_err();
        assert!(err.to_string().contains("resolving parent"));
    }

    #[test]
    fn write_accepts_nested_path_when_parent_exists() {
        let ws = fresh_workspace();
        fs::create_dir(ws.path().join("subdir")).unwrap();
        let result = resolve_write("subdir/file.txt", ws.path()).unwrap();
        assert!(result.starts_with(ws.path().canonicalize().unwrap()));
        assert_eq!(result.file_name().unwrap(), "file.txt");
    }

    #[test]
    fn write_file_nofollow_refuses_to_write_through_symlink() {
        let ws = fresh_workspace();
        let outside = ws.path().parent().unwrap().join("escaped-target.txt");
        fs::write(&outside, b"original").unwrap();
        let link = ws.path().join("link-to-outside.txt");
        symlink(&outside, &link).unwrap();

        let err = write_file_nofollow(&link, b"overwrite").unwrap_err();
        assert!(
            err.to_string().contains("O_NOFOLLOW")
                || format!("{err:?}").contains("Too many levels of symbolic links")
        );
        assert_eq!(fs::read_to_string(&outside).unwrap(), "original");
        let _ = fs::remove_file(&outside);
    }

    #[test]
    fn a_file_of_exactly_the_cap_is_whole_and_one_byte_more_is_not() {
        let ws = fresh_workspace();
        let (at, over) = (ws.path().join("at"), ws.path().join("over"));
        fs::write(&at, vec![b'a'; 64]).unwrap();
        fs::write(&over, vec![b'a'; 65]).unwrap();
        let exact = read_regular(&at, 64).unwrap();
        assert!(exact.whole && exact.bytes.len() == 64 && exact.size == 64);
        let more = read_regular(&over, 64).unwrap();
        assert!(!more.whole && more.bytes.len() == 64 && more.size == 65);
        assert_eq!(read_whole_regular_bytes(&at, 64).unwrap().len(), 64);
        let err = read_whole_regular_bytes(&over, 64).unwrap_err();
        assert!(err.downcast_ref::<TooLarge>().is_some(), "{err:#}");
    }

    /// The check after the open, not the one before it, refuses a pipe that has a reader.
    #[test]
    fn the_write_open_refuses_a_named_pipe_that_has_a_reader() {
        use std::os::unix::fs::OpenOptionsExt;
        let ws = fresh_workspace();
        let pipe = ws.path().join("p");
        let c = std::ffi::CString::new(pipe.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let _reader = fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&pipe).unwrap();
        let err = open_to_overwrite(&pipe).unwrap_err();
        assert!(err.downcast_ref::<NotRegular>().is_some(), "{err:#}");
        assert!(err.to_string().contains("named pipe"), "{err:#}");
    }

    #[test]
    fn read_regular_refuses_to_read_through_symlink() {
        let ws = fresh_workspace();
        let outside = ws.path().parent().unwrap().join("read-target.txt");
        fs::write(&outside, b"original").unwrap();
        let link = ws.path().join("link-to-read.txt");
        symlink(&outside, &link).unwrap();

        let err = read_regular(&link, 1024).unwrap_err();
        assert!(
            err.to_string().contains("O_NOFOLLOW")
                || format!("{err:?}").contains("Too many levels of symbolic links")
        );
        let _ = fs::remove_file(&outside);
    }
}
