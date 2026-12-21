//! (#3561) Installs a pinned build under `~/.darkmux/toolchains/` atomically (staged, hashed, marked, one `rename`),
//! keeps darkmux's extras current, and removes unpinned installs only after [`UNUSED_FOR`] of disuse.

use super::pins::Pin;
use super::{Runtime, Source};
use crate::bounded_command::{run_bounded, Bounded};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

/// One line naming the build and its pinned SHA-256.
pub const MARKER: &str = ".darkmux-verified";

/// About 50 MB.
pub const DOWNLOAD_BOUND: Duration = Duration::from_secs(900);

/// (#3561) Tried twice: a dead or blackholed host costs a sandbox start about 21 s.
pub const CONNECT_BOUND: Duration = Duration::from_secs(10);

const UNPACK_BOUND: Duration = Duration::from_secs(300);

const DOWNLOAD_GRACE: Duration = Duration::from_secs(30);

pub(super) const DOWNLOAD_STEP: Duration = Duration::from_secs(DOWNLOAD_BOUND.as_secs() + DOWNLOAD_GRACE.as_secs());

pub(super) const UNPACK_STEP: Duration = UNPACK_BOUND;

pub const INSTALL_BOUND: Duration = Duration::from_secs(DOWNLOAD_STEP.as_secs() + UNPACK_STEP.as_secs());

/// A live install ends within [`INSTALL_BOUND`], so an older staging folder is a crashed install's.
pub const STALE_PARTIAL: Duration = Duration::from_secs(24 * 3600);

/// Its modified time is the install's last use.
pub const USED: &str = ".darkmux-used";

/// A sandbox start writes it at most once a day.
pub const USE_STAMP_EVERY: Duration = Duration::from_secs(24 * 3600);

pub const UNUSED_FOR: Duration = Duration::from_secs(7 * 24 * 3600);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    pub pin: Pin,
    pub dir: PathBuf,
    /// Each value appended to the variable's own (Node's `NODE_OPTIONS=--require "<preload>"`).
    pub env: Vec<(String, String)>,
}

impl Installed {
    pub fn bin(&self) -> PathBuf {
        self.dir.join("bin")
    }

    pub fn managed(&self) -> darkmux_sandbox::toolchain::Managed {
        darkmux_sandbox::toolchain::Managed {
            root: self.dir.clone(),
            bin: self.bin(),
            env: self.env.clone(),
            local_server: super::declared::runtime_named(self.pin.runtime).is_some_and(|r| r.local_server),
        }
    }
}

/// Only a fetch reports: a verified install already there says nothing.
#[derive(Debug, Clone, Copy)]
pub enum Note<'a> {
    Fetching { runtime: &'a Runtime, pin: &'a Pin },
    Ready {
        runtime: &'a Runtime,
        pin: &'a Pin,
        elapsed: Duration,
    },
    Failed {
        runtime: &'a Runtime,
        pin: &'a Pin,
        elapsed: Duration,
        reason: &'a str,
    },
    /// (#3561) `required`: the project declares it and the sandbox is refused. `pin` is `None` when no build was chosen.
    Unavailable {
        runtime: &'a Runtime,
        pin: Option<&'a Pin>,
        platform: &'a str,
        reason: &'a str,
        required: bool,
    },
    /// (#3561) A `package.json` darkmux could not read, which declares nothing.
    Notice { runtime: &'a Runtime, text: &'a str },
}

fn marker_text(pin: &Pin) -> String {
    format!(
        "{} {} {} sha256 {}\n",
        pin.runtime, pin.version, pin.platform, pin.sha256
    )
}

/// A folder (not a link) holding the marker for exactly this build and `bin/<program>`.
pub(super) fn verified(dir: &Path, pin: &Pin) -> bool {
    std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir())
        && std::fs::read_to_string(dir.join(MARKER)).is_ok_and(|t| t == marker_text(pin))
        && dir.join("bin").join(pin.program).is_file()
}

pub(super) fn extras_env(runtime: &Runtime, dir: &Path) -> Vec<(String, String)> {
    runtime
        .extras
        .iter()
        .filter_map(|x| {
            x.env.map(|(var, flag)| {
                (
                    var.to_string(),
                    format!("{flag} \"{}\"", dir.join(x.path).display()),
                )
            })
        })
        .collect()
}

/// Each written beside its path and renamed over it, read-only.
fn write_extras(runtime: &Runtime, dir: &Path) -> Result<(), String> {
    for x in runtime.extras {
        let path = dir.join(x.path);
        if std::fs::read_to_string(&path).is_ok_and(|t| t == x.content) {
            continue;
        }
        let parent = path.parent().unwrap_or(dir);
        std::fs::create_dir_all(parent).map_err(|e| format!("making {}: {e}", parent.display()))?;
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let temp = parent.join(format!(".{name}.{}-{n}.new", std::process::id()));
        std::fs::write(&temp, x.content).map_err(|e| format!("writing {}: {e}", temp.display()))?;
        read_only(&temp)?;
        std::fs::rename(&temp, &path).map_err(|e| format!("writing {}: {e}", path.display()))?;
    }
    Ok(())
}

#[cfg(unix)]
fn read_only(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o444))
        .map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(not(unix))]
fn read_only(_path: &Path) -> Result<(), String> {
    Ok(())
}

/// A stat and a few small reads: the cost every sandbox start pays once the runtime is there.
pub fn installed(runtime: &Runtime, pin: &Pin, root: &Path) -> Result<Option<Installed>, String> {
    let dir = root.join(pin.dir_name());
    if !verified(&dir, pin) {
        return Ok(None);
    }
    in_use(runtime, pin, dir).map(Some)
}

fn in_use(runtime: &Runtime, pin: &Pin, dir: PathBuf) -> Result<Installed, String> {
    write_extras(runtime, &dir)?;
    stamp_use(&dir, SystemTime::now());
    Ok(Installed {
        pin: *pin,
        env: extras_env(runtime, &dir),
        dir,
    })
}

/// Best effort: a stamp that cannot be written leaves the install looking unused sooner, nothing worse.
fn stamp_use(dir: &Path, now: SystemTime) {
    let path = dir.join(USED);
    let fresh = std::fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|at| now.duration_since(at).ok())
        .is_some_and(|age| age < USE_STAMP_EVERY);
    if !fresh {
        let _ = std::fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .and_then(|f| f.set_modified(now));
    }
}

/// Falls back to the [`MARKER`]'s time for an install no use has stamped yet.
fn last_use(dir: &Path) -> Option<SystemTime> {
    [USED, MARKER].iter().find_map(|f| {
        std::fs::metadata(dir.join(f))
            .and_then(|m| m.modified())
            .ok()
    })
}

pub fn ensure(
    runtime: &Runtime,
    pin: &Pin,
    root: &Path,
    source: &Source,
    note: &mut dyn FnMut(&Note),
) -> Result<Installed, String> {
    let dir = root.join(pin.dir_name());
    // (#3561) Whether anything is there first, then whether it is verified: an install a concurrent first use renames
    // into place between the two is seen whole, never refused as half made.
    if std::fs::symlink_metadata(&dir).is_ok() {
        if verified(&dir, pin) {
            return in_use(runtime, pin, dir);
        }
        return Err(format!(
            "{} is there but is not a {} install darkmux verified (it has no `{MARKER}` naming this build's pinned \
             SHA-256), so darkmux neither uses nor deletes it. Remove it (`rm -rf {}`) and run again: darkmux \
             fetches and verifies {} {} itself",
            dir.display(),
            runtime.display,
            dir.display(),
            runtime.display,
            pin.version
        ));
    }
    std::fs::create_dir_all(root).map_err(|e| format!("making {}: {e}", root.display()))?;
    note(&Note::Fetching { runtime, pin });
    let started = Instant::now();
    let result = staging_dir(root, pin).and_then(|temp| {
        let landed = fetch_into(runtime, pin, &temp).and_then(|inner| land(pin, &inner, &dir));
        let _ = std::fs::remove_dir_all(&temp);
        landed
    });
    let elapsed = started.elapsed();
    match result {
        Ok(()) => {
            note(&Note::Ready {
                runtime,
                pin,
                elapsed,
            });
            remove_unpinned(root, &source.pins, SystemTime::now());
            in_use(runtime, pin, dir)
        }
        Err(reason) => {
            note(&Note::Failed {
                runtime,
                pin,
                elapsed,
                reason: &reason,
            });
            Err(reason)
        }
    }
}

fn staging_dir(root: &Path, pin: &Pin) -> Result<PathBuf, String> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let temp = root.join(format!(
        ".{}.{}-{nanos:x}-{n}.partial",
        pin.dir_name(),
        std::process::id()
    ));
    std::fs::create_dir(&temp).map_err(|e| format!("making {}: {e}", temp.display()))?;
    Ok(temp)
}

fn fetch_into(runtime: &Runtime, pin: &Pin, temp: &Path) -> Result<PathBuf, String> {
    let archive = temp.join(pin.archive());
    download(pin.url, &archive)?;
    check_hash(runtime, pin, &archive)?;
    unpack(&archive, temp)?;
    let inner = temp.join(pin.top);
    let program = inner.join("bin").join(pin.program);
    if !std::fs::symlink_metadata(&program).is_ok_and(|m| m.is_file()) {
        return Err(format!(
            "{} from {} holds no `{}/bin/{}`; nothing was installed",
            pin.archive(),
            pin.url,
            pin.top,
            pin.program
        ));
    }
    write_extras(runtime, &inner)?;
    std::fs::write(inner.join(MARKER), marker_text(pin))
        .map_err(|e| format!("writing {}: {e}", inner.join(MARKER).display()))?;
    Ok(inner)
}

/// A concurrent install that got there first leaves its verified folder, which counts.
pub(super) fn land(pin: &Pin, inner: &Path, dir: &Path) -> Result<(), String> {
    match std::fs::rename(inner, dir) {
        Ok(()) => Ok(()),
        Err(_) if verified(dir, pin) => Ok(()),
        Err(e) => Err(format!(
            "installing {} {} at {}: {e}",
            pin.runtime,
            pin.version,
            dir.display()
        )),
    }
}

/// No `~/.curlrc` (`-q`), https only (redirects included) or a test build's `file:` URL; one retry on connect.
pub(super) fn download_command(url: &str, to: &Path) -> Command {
    let scheme = if url.starts_with("file:") {
        "file"
    } else {
        "https"
    };
    let mut cmd = Command::new("curl");
    cmd.arg("-q")
        .args([
            "-fsSL",
            "--proto",
            &format!("={scheme}"),
            "--proto-redir",
            &format!("={scheme}"),
        ])
        .args([
            "--connect-timeout",
            &CONNECT_BOUND.as_secs().to_string(),
            "--retry",
            "1",
        ])
        // A stall (under 1 KiB/s for 30 s) gives up rather than holding a sandbox start for the whole bound.
        .args(["--speed-limit", "1024", "--speed-time", "30"])
        .args(["--max-time", &DOWNLOAD_BOUND.as_secs().to_string(), "-o"])
        .arg(to)
        .arg(url);
    cmd
}

fn download(url: &str, to: &Path) -> Result<(), String> {
    let cmd = download_command(url, to);
    let fix = "Nothing was installed. Check that this machine reaches the download's host (behind a proxy, set \
               `https_proxy`) and run again";
    match run_bounded(cmd, DOWNLOAD_STEP) {
        Bounded::Finished { success: true, .. } => Ok(()),
        Bounded::Finished { stderr, .. } => Err(format!(
            "could not download {url}: {}. {fix}",
            String::from_utf8_lossy(&stderr).trim()
        )),
        Bounded::TimedOut { seconds } => Err(format!(
            "downloading {url} did not finish within {seconds} s. {fix}"
        )),
        Bounded::Interrupted => Err(format!(
            "downloading {url} was stopped. Nothing was installed"
        )),
        Bounded::SpawnFailed(e) => Err(format!(
            "darkmux downloads with `curl`, which did not start: {e}. Nothing was installed"
        )),
    }
}

fn check_hash(runtime: &Runtime, pin: &Pin, archive: &Path) -> Result<(), String> {
    let got = darkmux_types::sha256::file_hex(archive)
        .map_err(|e| format!("hashing {}: {e}", archive.display()))?;
    if got == pin.sha256 {
        return Ok(());
    }
    Err(format!(
        "{} from {} does not match the SHA-256 darkmux pins for {} {} on {}: it hashed to {got}, the pin is {}. \
         Nothing was installed: the download is not the official release (a corrupted download, a proxy that \
         rewrote it, or a tampered mirror). Run again; if it repeats, check what sits between this machine and \
         the download's host",
        pin.archive(),
        pin.url,
        runtime.display,
        pin.version,
        pin.platform,
        pin.sha256
    ))
}

/// bsdtar on a Mac, GNU tar on Linux.
fn unpack(archive: &Path, into: &Path) -> Result<(), String> {
    let mut cmd = Command::new("tar");
    cmd.arg("-xzf").arg(archive).arg("-C").arg(into);
    match run_bounded(cmd, UNPACK_STEP) {
        Bounded::Finished { success: true, .. } => Ok(()),
        Bounded::Finished { stderr, .. } => Err(format!(
            "unpacking {}: {}. Nothing was installed",
            archive.display(),
            String::from_utf8_lossy(&stderr).trim()
        )),
        other => Err(format!(
            "unpacking {} did not finish: {other:?}. Nothing was installed",
            archive.display()
        )),
    }
}

/// Only a real folder (never a link) directly in `root` is touched: an install only when it holds darkmux's [`MARKER`]
/// for the runtime its name starts with, a staging folder only by its own name.
pub fn remove_unpinned(root: &Path, pins: &[Pin], now: SystemTime) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut removed = Vec::new();
    for entry in entries.flatten() {
        let (path, name) = (
            entry.path(),
            entry.file_name().to_string_lossy().into_owned(),
        );
        let real_dir = std::fs::symlink_metadata(&path).ok().filter(|m| m.is_dir());
        let Some(meta) = real_dir else { continue };
        let gone = stale_partial(&name, &meta, now) || unused_unpinned(&path, &name, pins, now);
        if gone && std::fs::remove_dir_all(&path).is_ok() {
            removed.push(path);
        }
    }
    removed
}

fn stale_partial(name: &str, meta: &std::fs::Metadata, now: SystemTime) -> bool {
    let named = super::RUNTIMES
        .iter()
        .any(|r| name.starts_with(&format!(".{}-", r.name)))
        && name.ends_with(".partial");
    named
        && meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age >= STALE_PARTIAL)
}

fn unused_unpinned(path: &Path, name: &str, pins: &[Pin], now: SystemTime) -> bool {
    let ours = |runtime: &str| {
        name.starts_with(&format!("{runtime}-"))
            && std::fs::read_to_string(path.join(MARKER))
                .is_ok_and(|t| t.starts_with(&format!("{runtime} ")))
    };
    let unused = last_use(path)
        .and_then(|at| now.duration_since(at).ok())
        .is_some_and(|idle| idle >= UNUSED_FOR);
    // (#3831) A Node install passes only Node's pins, and must never take Python's builds for unpinned.
    !pins.iter().any(|p| p.dir_name() == name)
        && pins.iter().any(|p| ours(p.runtime))
        && unused
}
