//! Workspaces for paired apps: checkouts darkmux owns under the worktrees base, named, never addressed by path.
//! What a client can name is narrow on purpose (URL, ref and name forms). Why: #3447, #3536.

use darkmux_types::client_code::ClientCode;
use darkmux_types::host_git::HostGit;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const MAX_NAME_LEN: usize = 64;

pub const NAME_SUFFIX_LEN: usize = "-99".len();

pub fn valid_name(name: &str) -> bool {
    let len_ok = (1..=MAX_NAME_LEN).contains(&name.len());
    let first_ok = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    len_ok
        && first_ok
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
        && !name.contains("..")
}

/// Returns the normalized `host/owner/repo` (lowercase host, no `.git`).
pub fn normalize_repo_url(url: &str) -> Option<String> {
    let (host, path) = split_repo_url(url)?;
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let parts: Vec<&str> = path.split('/').collect();
    (valid_host(&host) && parts.len() == 2 && parts.iter().all(|p| valid_url_segment(p)))
        .then(|| format!("{host}/{}/{}", parts[0], parts[1]))
}

fn split_repo_url(url: &str) -> Option<(String, String)> {
    let (host, path) = if let Some(r) = url.strip_prefix("https://") {
        r.split_once('/')?
    } else {
        url.strip_prefix("git@")?.split_once(':')?
    };
    Some((host.to_ascii_lowercase(), path.to_string()))
}

fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && !host.starts_with('-')
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.'))
}

fn valid_url_segment(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && !s.starts_with('-')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Git's ref rules, minus anything that could be read as an option.
pub fn valid_ref(r: &str) -> bool {
    (1..=200).contains(&r.len())
        && !r.starts_with('-')
        && !r.starts_with('/')
        && !r.ends_with('/')
        && !r.ends_with(".lock")
        && !r.contains("..")
        && !r.contains("//")
        && !r.contains("@{")
        && r.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'))
}

/// Each cut short enough that a numbered fallback still fits.
pub fn name_for(normalized: &str, taken: impl Fn(&str) -> bool) -> Option<String> {
    name_candidates(normalized).into_iter().find(|n| valid_name(n) && !taken(n))
}

pub fn name_candidates(normalized: &str) -> Vec<String> {
    let mut parts = normalized.rsplit('/');
    let (Some(repo), Some(owner)) = (parts.next(), parts.next()) else {
        return Vec::new();
    };
    let cut = |s: String| -> String { s.chars().take(MAX_NAME_LEN - NAME_SUFFIX_LEN).collect() };
    let both = cut(format!("{}-{}", owner.to_ascii_lowercase(), repo.to_ascii_lowercase()));
    [cut(repo.to_ascii_lowercase()), both.clone()]
        .into_iter()
        .chain((2..100).map(|n| format!("{both}-{n}")))
        .collect()
}

fn git_out(wd: &Path, args: &[&str]) -> Option<String> {
    let out = darkmux_types::host_git::HostGit::trusted(wd)
        .command(args)
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub fn origin_of(wc: &crate::client_git::WorkCopy) -> Option<String> {
    crate::client_git::line(wc, &["remote", "get-url", "origin"]).and_then(|u| normalize_repo_url(&u))
}

/// Its own config, which no run writes.
pub fn checkout_origin(checkout: &Path) -> Option<String> {
    git_out(checkout, &["remote", "get-url", "origin"]).and_then(|u| normalize_repo_url(&u))
}

/// Plain directories only, never a symlink.
fn held_workspaces(base: &Path) -> Vec<(String, crate::client_git::WorkCopy)> {
    let Ok(entries) = std::fs::read_dir(base) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| valid_name(n))
        .collect();
    names.sort();
    names
        .into_iter()
        .filter_map(|n| crate::client_git::work_copy_of(base, &n, &base.join(&n)).map(|wc| (n, wc)))
        .collect()
}

/// Two bots whose names make one slug are told apart by the exact name. Why: #3513.
#[derive(Debug, Clone, Copy)]
pub struct BotName<'a> {
    pub slug: &'a str,
    pub exact: &'a str,
}

/// Read from the records beside each workspace, so no git runs in another bot's workspace. Why: #3683.
fn held_for(base: &Path, bot: BotName, _client: &str) -> Vec<(String, crate::client_git::WorkCopy)> {
    held_workspaces(base)
        .into_iter()
        .filter(|(n, _)| owner_of(base, n).is_some())
        .filter(|(n, _)| bot_of(base, n).is_none_or(|b| b == bot.exact))
        .collect()
}

/// A clone, never a worktree of a checkout, whose admin dir reads that checkout's `origin` too. Why: #3513.
pub fn find_by_origin(base: &Path, normalized: &str, bot: BotName, client: &str) -> Option<String> {
    held_for(base, bot, client)
        .into_iter()
        .find(|(_, wc)| {
            origin_of(wc).as_deref() == Some(normalized)
                && crate::client_git::common_of(&wc.git_dir).as_ref() == Some(&wc.git_dir)
                && status_of(wc).is_some_and(|(branch, _)| is_bot_branch(&branch, bot.slug))
        })
        .map(|(n, _)| n)
}

/// Head is empty while the branch has no commit yet, as in a clone of an empty repo.
pub fn status_of(wc: &crate::client_git::WorkCopy) -> Option<(String, String)> {
    let head = crate::client_git::line(wc, &["rev-parse", "--short", "HEAD"]);
    let branch = crate::client_git::line(wc, &["branch", "--show-current"]);
    (head.is_some() || branch.is_some()).then(|| (branch.unwrap_or_default(), head.unwrap_or_default()))
}

/// The one spawn in this file its lint allows: a fetch's checkout config may be run-written, so network
/// programs come from the GLOBAL config only and the rest are refused. Why: #3457, #3496.
fn git_bounded_with(
    config_dir: &Path,
    extra: &[&str],
    args: &[&std::ffi::OsStr],
    timeout: Duration,
) -> Result<(), String> {
    let net = global_network_config(&HostGit::trusted(config_dir))?;
    let out = git_network(&net, extra, args, &[], timeout)?;
    match out.status.success() {
        true => Ok(()),
        false => Err(format!("git exited with {}: {}", out.status, out.stderr.lines().last().unwrap_or("").trim())),
    }
}

#[derive(Debug)]
pub struct NetOutput {
    pub status: std::process::ExitStatus,
    pub stdout: String,
    pub stderr: String,
}

/// The one spawn a network operation goes through; `env` is set on this child only. Why: #3681.
pub fn git_network(
    net: &[String],
    extra: &[&str],
    args: &[&std::ffi::OsStr],
    env: &[(&str, &std::ffi::OsStr)],
    timeout: Duration,
) -> Result<NetOutput, String> {
    use std::io::Read;
    let mut cmd = darkmux_types::host_git::operator_git();
    cmd.args([
        "-c",
        "protocol.allow=never",
        "-c",
        "protocol.https.allow=always",
        "-c",
        "protocol.ssh.allow=always",
    ])
    .args(net)
    .args(extra)
    .args(args)
    .env("GIT_TERMINAL_PROMPT", "0")
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().map_err(|e| format!("running git: {e}"))?;
    let read = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut text = String::new();
            if let Some(mut p) = pipe {
                let mut bytes = Vec::new();
                let _ = p.read_to_end(&mut bytes);
                text = String::from_utf8_lossy(&bytes).into_owned();
            }
            text
        })
    };
    let out = read(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let err = read(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let status = wait_for(&mut child, timeout)?;
    Ok(NetOutput { status, stdout: out.join().unwrap_or_default(), stderr: err.join().unwrap_or_default() })
}

/// No credential helper at all: git hands a working credential to every helper to store. Why: #3681.
pub fn token_network_config() -> Vec<String> {
    ["core.hooksPath=/dev/null", "core.fsmonitor=false", "credential.helper=", "core.askPass=", "core.sshCommand=ssh"]
        .iter()
        .flat_map(|s| ["-c".to_string(), s.to_string()])
        .collect()
}

/// Read through the git dir darkmux holds, never the work tree a run may have changed. Why: #3681, #3717.
pub fn operator_network_config(wc: &crate::client_git::WorkCopy) -> Result<Vec<String>, String> {
    global_network_config(&HostGit::held_git_dir(&wc.git_dir))
}

/// Why: #3681.
pub fn refused_keys_of(wc: &crate::client_git::WorkCopy) -> Vec<String> {
    let Some(out) = darkmux_types::host_git::HostGit::held_git_dir(&wc.git_dir)
        .output(&["config", "-z", "--show-scope", "--list"])
        .ok()
        .filter(|o| o.status.success())
    else {
        return Vec::new();
    };
    let fields: Vec<&[u8]> = out.stdout.split(|b| *b == 0).collect();
    let local: Vec<String> = fields
        .chunks_exact(2)
        .filter(|p| p[0] == b"local" || p[0] == b"worktree")
        .map(|p| String::from_utf8_lossy(p[1].split(|b| *b == b'\n').next().unwrap_or_default()).to_lowercase())
        .collect();
    let mut refused = refused_network_keys(&local);
    refused.dedup();
    refused
}

/// Why: #3681.
pub fn refused_keys_words(what: &str, keys: &[String]) -> String {
    format!("not {what}: the repository's own git config sets {}. {NETWORK_FIX}.", keys.join(", "))
}

const GLOBAL_ONLY_KEYS: [&str; 5] =
    ["credential.helper", "core.sshcommand", "core.askpass", "core.hookspath", "core.fsmonitor"];

/// `at` is where its config is read (`/` before a clone exists), so an `includeIf "gitdir:"` applies. Why: #3496.
fn global_network_config(at: &HostGit) -> Result<Vec<String>, String> {
    let global = |key: &str| -> Vec<String> {
        darkmux_types::host_git::HostGit::trusted("/")
            .stdout(&["config", "--global", "--get-all", key])
            .map(|o| o.lines().map(str::to_string).collect())
            .unwrap_or_default()
    };
    let mut c: Vec<String> = ["core.hooksPath=/dev/null", "core.fsmonitor=false", "credential.helper="]
        .iter()
        .map(|s| s.to_string())
        .collect();
    c.extend(operator_credential_helpers(at, HELPER_READ_BOUND)?);
    c.push(format!("core.sshCommand={}", global("core.sshCommand").pop().unwrap_or_else(|| "ssh".to_string())));
    c.push(format!("core.askPass={}", global("core.askPass").pop().unwrap_or_default()));
    Ok(c.into_iter().flat_map(|s| ["-c".to_string(), s]).collect())
}

/// Never `local` or `worktree` (a run may have written them); `unknown` is Xcode's, with `osxkeychain`.
/// Why: #3496.
const OPERATOR_SCOPES: [&str; 3] = ["system", "global", "unknown"];

/// How long the read of the operator's helpers may take. Why: #3717.
const HELPER_READ_BOUND: Duration = Duration::from_secs(5);

/// In the order git read them, so git's URL matching builds the operator's own list minus the checkout's.
/// An entry whose key holds `=` cannot be given as `-c`. Why: #3496.
fn operator_credential_helpers(at: &HostGit, bound: Duration) -> Result<Vec<String>, String> {
    let mut cmd =
        at.command_with_drivers(&["config", "-z", "--show-scope", "--get-regexp", r"^credential\.(.+\.)?helper$"], &[]);
    cmd.env_remove("GIT_CONFIG_NOSYSTEM");
    // Not "no helpers", which the remote would then report as a refused sign-in: #3717.
    let out = darkmux_platform::output_within(cmd, bound)
        .ok_or_else(|| format!("reading the credential helpers in your git config did not finish within {bound:?}"))?;
    if !out.status.success() {
        return Ok(Vec::new());
    }
    Ok(out
        .stdout
        .split(|b| *b == 0)
        .collect::<Vec<_>>()
        .chunks_exact(2)
        .filter(|p| OPERATOR_SCOPES.iter().any(|s| p[0] == s.as_bytes()))
        .filter_map(|p| {
            let entry = String::from_utf8_lossy(p[1]);
            let (key, value) = entry.split_once('\n').unwrap_or((&entry, ""));
            (!key.contains('=')).then(|| format!("{key}={value}"))
        })
        .collect())
}

fn repo_local_keys(dir: &Path) -> Vec<String> {
    let Some(out) = darkmux_types::host_git::HostGit::trusted(dir)
        .output(&["config", "-z", "--show-scope", "--list"])
        .ok()
        .filter(|o| o.status.success())
    else {
        return Vec::new();
    };
    let fields: Vec<&[u8]> = out.stdout.split(|b| *b == 0).collect();
    fields
        .chunks_exact(2)
        .filter(|p| p[0] == b"local" || p[0] == b"worktree")
        .map(|p| String::from_utf8_lossy(p[1].split(|b| *b == b'\n').next().unwrap_or_default()).to_lowercase())
        .collect()
}

/// Settings no override can switch off, so a fetch refuses them. Why: #3496.
fn refused_network_keys(keys: &[String]) -> Vec<String> {
    keys.iter().filter(|k| is_refused_network_key(k)).cloned().collect()
}

/// An empty suffix is the whole section.
const REFUSED_NETWORK_KEYS: [(&str, &str); 11] = [
    ("http.", ""),
    // Why: #3681.
    ("remote.", ".pushurl"),
    ("remote.", ".receivepack"),
    ("protocol.", ""),
    ("url.", ".insteadof"),
    ("url.", ".pushinsteadof"),
    ("remote.", ".proxy"),
    ("remote.", ".vcs"),
    ("remote.", ".uploadpack"),
    ("core.gitproxy", ""),
    ("core.alternaterefscommand", ""),
];

fn is_refused_network_key(key: &str) -> bool {
    let per_url_helper = key.starts_with("credential.") && key.ends_with(".helper") && key != "credential.helper";
    per_url_helper || REFUSED_NETWORK_KEYS.iter().any(|(p, s)| key.starts_with(p) && key.ends_with(s))
}

const NETWORK_FIX: &str = "darkmux reads network settings from your global git config only (a run that \
    had the checkout mounted could have written its own config): set it there, or for this one \
    repository in a `[includeIf \"gitdir:<checkout>/\"]` section of your global config";

fn wait_bounded(mut child: std::process::Child, timeout: Duration) -> Result<(), String> {
    let status = wait_for(&mut child, timeout)?;
    match status.success() {
        true => Ok(()),
        false => Err(format!("git exited with {status}: {}", last_stderr_line(&mut child))),
    }
}

/// Shared by every git darkmux waits on here, so its deadline is one piece of code.
fn wait_for(child: &mut std::process::Child, timeout: Duration) -> Result<std::process::ExitStatus, String> {
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if start.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("git took longer than {}s", timeout.as_secs()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => return Err(format!("waiting for git: {e}")),
        }
    }
}

fn last_stderr_line(child: &mut std::process::Child) -> String {
    let mut err = String::new();
    if let Some(mut s) = child.stderr.take() {
        use std::io::Read;
        let _ = s.read_to_string(&mut err);
    }
    err.lines().last().unwrap_or("").trim().to_string()
}

/// The repository lives in `git_dir`, outside the work tree a run is given.
pub fn clone_with_git(url: &str, git_ref: Option<&str>, dest: &Path, git_dir: &Path) -> Result<(), String> {
    clone_at(url, git_ref, dest, git_dir, &[])
}

fn clone_at(url: &str, git_ref: Option<&str>, dest: &Path, git_dir: &Path, extra: &[&str]) -> Result<(), String> {
    // A commit SHA (what a pinned template sends) is no branch: clone, then check that commit out, detached.
    // Why: #3464.
    let sha = git_ref.filter(|r| is_commit_sha(r));
    let mut args: Vec<&std::ffi::OsStr> = vec![
        "clone".as_ref(),
        "--quiet".as_ref(),
        "--separate-git-dir".as_ref(),
        git_dir.as_os_str(),
    ];
    match (git_ref, sha) {
        (_, Some(_)) => args.push("--no-checkout".as_ref()),
        (Some(r), None) => {
            args.push("--branch".as_ref());
            args.push(r.as_ref());
        }
        (None, None) => {}
    }
    args.push("--".as_ref());
    args.push(url.as_ref());
    args.push(dest.as_os_str());
    git_bounded_with(Path::new("/"), extra, &args, Duration::from_secs(600))?;
    let Some(sha) = sha else { return Ok(()) };
    fn in_dest<'a>(dest: &'a Path, rest: &[&'a str]) -> Vec<&'a std::ffi::OsStr> {
        let mut a: Vec<&std::ffi::OsStr> = vec!["-C".as_ref(), dest.as_os_str()];
        a.extend(rest.iter().map(|s| std::ffi::OsStr::new(*s)));
        a
    }
    let object = format!("{sha}^{{commit}}");
    if git_bounded_with(dest, extra, &in_dest(dest, &["cat-file", "-e", &object]), Duration::from_secs(30)).is_err() {
        let fetch = ["fetch", "--quiet", "--no-recurse-submodules", "origin", sha];
        git_bounded_with(dest, extra, &in_dest(dest, &fetch), Duration::from_secs(600))?;
    }
    git_bounded_with(dest, extra, &in_dest(dest, &["checkout", "--quiet", "--detach", sha]), Duration::from_secs(120))
}

/// `git clone --branch` cannot take one; a short one is ambiguous, so it stays a branch or tag name.
/// Why: #3464.
pub fn is_commit_sha(r: &str) -> bool {
    matches!(r.len(), 40 | 64) && r.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// Why: #3468.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Coded {
    pub code: ClientCode,
    pub message: String,
}

impl Coded {
    pub fn new(code: ClientCode, message: impl Into<String>) -> Self {
        Coded { code, message: message.into() }
    }
    pub fn code(&self) -> ClientCode {
        self.code
    }
}

impl std::fmt::Display for Coded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Submodules are never fetched: a child fetch reads the submodule's own config, which the key check misses.
/// Why: #3496.
pub fn fetch_with_git(dir: &Path) -> Result<(), Coded> {
    fetch_at(dir, &[])
}

/// Tests allow a local `file://` remote through `extra`.
fn fetch_at(dir: &Path, extra: &[&str]) -> Result<(), Coded> {
    let local = repo_local_keys(dir);
    let mut refused = refused_network_keys(&local);
    refused.dedup();
    if !refused.is_empty() {
        return Err(Coded::new(
            ClientCode::NetworkKeyInRepoConfig,
            format!("not fetched: {}'s own git config sets {}. {NETWORK_FIX}.", dir.display(), refused.join(", ")),
        ));
    }
    let mut ignored: Vec<&str> = GLOBAL_ONLY_KEYS.iter().copied().filter(|k| local.iter().any(|l| l == k)).collect();
    ignored.dedup();
    let args: Vec<&std::ffi::OsStr> = vec![
        "-C".as_ref(),
        dir.as_os_str(),
        "fetch".as_ref(),
        "--quiet".as_ref(),
        "--no-recurse-submodules".as_ref(),
        "origin".as_ref(),
    ];
    git_bounded_with(dir, extra, &args, Duration::from_secs(120)).map_err(|e| {
        Coded::new(
            ClientCode::FetchFailed,
            match ignored.is_empty() {
                true => e,
                false => format!(
                    "{e} (darkmux ignored {} from {}'s own git config: {NETWORK_FIX})",
                    ignored.iter().map(|k| spelled(k)).collect::<Vec<_>>().join(", "),
                    dir.display()
                ),
            },
        )
    })
}

fn spelled(key: &str) -> &str {
    match key {
        "core.sshcommand" => "core.sshCommand",
        "core.askpass" => "core.askPass",
        "core.hookspath" => "core.hooksPath",
        other => other,
    }
}

pub fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let out: String = out.trim_matches('-').chars().take(32).collect();
    out.trim_end_matches('-').to_string()
}

/// Returns the canonical top-level path.
pub fn check_source(path: &Path, canon_base: &Path) -> Result<PathBuf, String> {
    check_plain_dir(path)?;
    let canon = path
        .canonicalize()
        .map_err(|e| format!("resolving {}: {e}", path.display()))?;
    if canon.starts_with(canon_base) {
        return Err("source_path is already inside the worktrees base".into());
    }
    check_owned_by_me(&canon)?;
    check_git_top(&canon)?;
    Ok(canon)
}

fn check_plain_dir(path: &Path) -> Result<(), String> {
    if !path.is_absolute() {
        return Err("source_path must be absolute".into());
    }
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => {
            Err(format!("{} is a symlink; refusing", path.display()))
        }
        Ok(m) if !m.is_dir() => Err(format!("{} is not a folder", path.display())),
        Ok(_) => Ok(()),
        Err(_) => Err(format!("{} does not exist", path.display())),
    }
}

/// Unix; elsewhere there is no owner to compare.
fn check_owned_by_me(canon: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let me = unsafe { libc::geteuid() };
        let owner = std::fs::metadata(canon).map_err(|e| e.to_string())?.uid();
        if owner != me {
            return Err(format!("{} is not owned by you", canon.display()));
        }
    }
    #[cfg(not(unix))]
    let _ = canon;
    Ok(())
}

fn check_git_top(canon: &Path) -> Result<(), String> {
    let top = git_out(canon, &["rev-parse", "--show-toplevel"])
        .ok_or_else(|| format!("{} is not a git repository", canon.display()))?;
    let top = PathBuf::from(top)
        .canonicalize()
        .map_err(|e| e.to_string())?;
    if top != canon {
        return Err(format!(
            "{} is inside a git repository; pick its top folder, {}",
            canon.display(),
            top.display()
        ));
    }
    Ok(())
}

pub fn common_dir(dir: &Path) -> Option<PathBuf> {
    git_out(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .and_then(|d| PathBuf::from(d).canonicalize().ok())
}

/// Judged by the repository darkmux recorded for it, never its own `.git`. Why: #3513.
pub fn find_worktree_of(base: &Path, common: &Path, bot: BotName, client: &str) -> Option<String> {
    held_for(base, bot, client)
        .into_iter()
        .find(|(_, wc)| {
            crate::client_git::common_of(&wc.git_dir).as_deref() == Some(common)
                && status_of(wc).is_some_and(|(branch, _)| is_bot_branch(&branch, bot.slug))
        })
        .map(|(n, _)| n)
}

pub const BOT_BRANCH_SUFFIX_LEN: usize = 6;

pub fn bot_branch(bot: &str, suffix: &str) -> String {
    format!("mux/{bot}-{suffix}")
}

/// Exactly a suffix's worth of hex, so bot `bot` never claims bot `bot-a`'s `mux/bot-a-1f2e3d`. Why: #3513.
pub fn is_bot_branch(branch: &str, bot: &str) -> bool {
    branch
        .strip_prefix(&format!("mux/{bot}-"))
        .is_some_and(|s| s.len() == BOT_BRANCH_SUFFIX_LEN && s.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')))
}

/// `origin/HEAD`, else `origin/main`, else `origin/master`.
pub fn remote_default(dir: &Path) -> Option<String> {
    remote_default_with(|args| git_out(dir, args))
}

pub fn remote_default_of(wc: &crate::client_git::WorkCopy) -> Option<String> {
    remote_default_with(|args| crate::client_git::line(wc, args))
}

fn remote_default_with(git: impl Fn(&[&str]) -> Option<String>) -> Option<String> {
    if let Some(r) = git(&["rev-parse", "--abbrev-ref", "origin/HEAD"]) {
        if r.starts_with("origin/") && r != "origin/HEAD" {
            return Some(r);
        }
    }
    ["origin/main", "origin/master"].into_iter().find_map(|r| {
        git(&["rev-parse", "--verify", "--quiet", &format!("refs/remotes/{r}")]).map(|_| r.to_string())
    })
}

/// Hooks off and no network, so the checkout's own config cannot run a program at checkout. Why: #3457.
pub fn add_worktree(source: &Path, branch: &str, dest: &Path, commit: &str) -> Result<(), Coded> {
    // A filter the checkout's own config defines never runs here, so it is refused. Why: #3457.
    let drivers = darkmux_types::host_git::HostGit::trusted(source).repo_filter_drivers();
    if !drivers.is_empty() {
        return Err(Coded::new(
            ClientCode::FilterInRepoConfig,
            crate::client_git::repo_filter_refusal(&drivers, "adding a worktree"),
        ));
    }
    add_worktree_unfiltered(source, branch, dest, commit).map_err(|e| Coded::new(ClientCode::Unprocessable, e))
}

fn add_worktree_unfiltered(source: &Path, branch: &str, dest: &Path, commit: &str) -> Result<(), String> {
    let dest = dest.to_string_lossy();
    let child = darkmux_types::host_git::HostGit::trusted(source)
        .command(&["worktree", "add", "--quiet", "-b", branch, &dest, commit])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("running git: {e}"))?;
    wait_bounded(child, Duration::from_secs(120))
}

/// Beside the workspace, never inside it, so nothing a run does there can change it. Why: #3447.
fn source_record(base: &Path, name: &str) -> PathBuf {
    base.join(format!(".{name}.source"))
}

/// Replaces any earlier record, never through a link.
pub fn record_source(base: &Path, name: &str, checkout: &Path) -> Result<(), String> {
    use std::io::Write;
    // Why: #3571.
    crate::client_unsaved::forget_copied(base, name);
    forget_template_commit(base, name);
    forget_cloned(base, name);
    forget_approved_roles(base, name);
    let path = source_record(base, name);
    let _ = std::fs::remove_file(&path);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .and_then(|mut f| writeln!(f, "{}", checkout.display()))
        .map_err(|e| format!("recording {}'s checkout: {e}", path.display()))
}

pub fn forget_source(base: &Path, name: &str) {
    crate::client_unsaved::forget_copied(base, name);
    let _ = std::fs::remove_file(source_record(base, name));
    let _ = std::fs::remove_file(template_record(base, name));
    forget_cloned(base, name);
    let _ = std::fs::remove_file(install_record(base, name));
}

/// Why: #3484.
fn install_record(base: &Path, name: &str) -> PathBuf {
    base.join(format!(".{name}.install"))
}

/// Replaces any earlier record, never through a link.
pub fn record_install(base: &Path, name: &str, fingerprint: &str) -> Result<(), String> {
    use std::io::Write;
    if !valid_name(name) {
        return Err(format!("{name:?} is not a workspace name"));
    }
    let path = install_record(base, name);
    let _ = std::fs::remove_file(&path);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .and_then(|mut f| writeln!(f, "{fingerprint}"))
        .map_err(|e| format!("recording {}'s install: {e}", path.display()))
}

pub fn forget_install(base: &Path, name: &str) {
    let _ = std::fs::remove_file(install_record(base, name));
}

/// A link is no record.
pub fn install_fingerprint_of(base: &Path, name: &str) -> Option<String> {
    let path = install_record(base, name);
    if !valid_name(name) || !std::fs::symlink_metadata(&path).ok()?.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(&path).ok()?;
    Some(text.trim_end_matches('\n').to_string()).filter(|t| !t.is_empty())
}

/// Why: #3460.
fn template_record(base: &Path, name: &str) -> PathBuf {
    base.join(format!(".{name}.template"))
}

/// Replaces any earlier record, never through a link.
pub fn record_template_commit(base: &Path, name: &str, commit: &str) -> Result<(), String> {
    use std::io::Write;
    if !is_commit_sha(commit) {
        return Err(format!("{commit:?} is not a full commit SHA"));
    }
    let path = template_record(base, name);
    let _ = std::fs::remove_file(&path);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .and_then(|mut f| writeln!(f, "{commit}"))
        .map_err(|e| format!("recording {}'s first commit: {e}", path.display()))
}

pub fn forget_template_commit(base: &Path, name: &str) {
    let _ = std::fs::remove_file(template_record(base, name));
}

/// Why: #3571.
fn cloned_record(base: &Path, name: &str) -> PathBuf {
    base.join(format!(".{name}.cloned"))
}

/// Its preview's recipe is read at this commit, never from the work tree. Why: #3571.
pub fn record_cloned_commit(base: &Path, name: &str, commit: &str) -> Result<(), String> {
    use std::io::Write;
    if !is_commit_sha(commit) {
        return Err(format!("{commit:?} is not a full commit SHA"));
    }
    let path = cloned_record(base, name);
    let _ = std::fs::remove_file(&path);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .and_then(|mut f| writeln!(f, "{commit}"))
        .map_err(|e| format!("recording the commit {} was cloned at: {e}", path.display()))
}

/// A link is no record.
pub fn cloned_commit_of(base: &Path, name: &str) -> Option<String> {
    let path = cloned_record(base, name);
    if !std::fs::symlink_metadata(&path).ok()?.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(&path).ok()?;
    let commit = text.trim_end_matches('\n');
    is_commit_sha(commit).then(|| commit.to_string())
}

pub fn forget_cloned(base: &Path, name: &str) {
    let _ = std::fs::remove_file(cloned_record(base, name));
    let _ = std::fs::remove_file(approved_recipe_record(base, name));
}

/// Why: #3571.
fn approved_recipe_record(base: &Path, name: &str) -> PathBuf {
    base.join(format!(".{name}.recipe"))
}

/// Written beside it and renamed over it, so a starting preview reads the old or the new one. Why: #3571.
pub fn record_approved_recipe(base: &Path, name: &str, text: &str) -> Result<(), String> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static WRITES: AtomicU64 = AtomicU64::new(0);
    let path = approved_recipe_record(base, name);
    let n = WRITES.fetch_add(1, Ordering::Relaxed);
    let next = base.join(format!(".{name}.recipe.next-{}-{n}", std::process::id()));
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&next)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .and_then(|()| std::fs::rename(&next, &path))
        .map_err(|e| {
            let _ = std::fs::remove_file(&next);
            format!("keeping the approved recipe {}: {e}", path.display())
        })
}

/// A link is none.
pub fn approved_recipe_of(base: &Path, name: &str) -> Option<String> {
    let path = approved_recipe_record(base, name);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > crate::client_preview::MAX_RECIPE_BYTES {
        return None;
    }
    std::fs::read_to_string(&path).ok()
}

/// A link is no record.
pub fn template_commit_of(base: &Path, name: &str) -> Option<String> {
    let path = template_record(base, name);
    if !std::fs::symlink_metadata(&path).ok()?.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(&path).ok()?;
    let commit = text.trim_end_matches('\n');
    is_commit_sha(commit).then(|| commit.to_string())
}

/// Why: #4056.
fn approved_roles_record(base: &Path, name: &str) -> PathBuf {
    base.join(format!(".{name}.roles"))
}

/// One line per approved version: `<sha256> <path>`. Why: #4056.
pub fn record_approved_role_file(base: &Path, name: &str, path: &str, sha256: &str) {
    let line = format!("{sha256} {path}");
    let mut lines = recorded_lines(&approved_roles_record(base, name));
    if !lines.contains(&line) {
        lines.push(line);
        record_lines(&approved_roles_record(base, name), &lines);
    }
}

pub fn is_approved_role_file(base: &Path, name: &str, path: &str, sha256: &str) -> bool {
    recorded_lines(&approved_roles_record(base, name)).contains(&format!("{sha256} {path}"))
}

pub fn forget_approved_roles(base: &Path, name: &str) {
    let _ = std::fs::remove_file(approved_roles_record(base, name));
}

fn bot_record(base: &Path, name: &str) -> PathBuf {
    base.join(format!(".{name}.bot"))
}

/// Replaces any earlier record, never through a link.
pub fn record_bot(base: &Path, name: &str, bot: &str) -> Result<(), String> {
    use std::io::Write;
    if !valid_name(name) {
        return Err(format!("{name:?} is not a workspace name"));
    }
    let path = bot_record(base, name);
    let _ = std::fs::remove_file(&path);
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .and_then(|mut f| writeln!(f, "{bot}"))
        .map_err(|e| format!("recording {}'s bot: {e}", path.display()))
}

pub fn forget_bot(base: &Path, name: &str) {
    let _ = std::fs::remove_file(bot_record(base, name));
}

/// A link is no record; `None` for a workspace made before the name was recorded.
pub fn bot_of(base: &Path, name: &str) -> Option<String> {
    let path = bot_record(base, name);
    if !valid_name(name) || !std::fs::symlink_metadata(&path).ok()?.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(&path).ok()?;
    Some(text.strip_suffix('\n').unwrap_or(&text).to_string())
}

fn owner_record(base: &Path, name: &str) -> PathBuf {
    base.join(format!(".{name}.client"))
}

/// One rename, so a reader meanwhile sees the old owner or the new, never none. Why: #3498.
pub fn record_owner(base: &Path, name: &str, client: &str) -> Result<(), String> {
    use std::io::Write;
    if !valid_name(name) {
        return Err(format!("{name:?} is not a workspace name"));
    }
    if owner_of(base, name).as_deref() == Some(client) {
        return Ok(());
    }
    let path = owner_record(base, name);
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = base.join(format!(".{name}.client.{}-{n}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .and_then(|mut f| writeln!(f, "{client}"))
        .and_then(|()| std::fs::rename(&tmp, &path));
    written.map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("recording {}'s app: {e}", path.display())
    })
}

pub fn forget_owner(base: &Path, name: &str) {
    let _ = std::fs::remove_file(owner_record(base, name));
}

/// A link is no record; a folder no client asked darkmux for has none.
pub fn owner_of(base: &Path, name: &str) -> Option<String> {
    let path = owner_record(base, name);
    if !valid_name(name) || !std::fs::symlink_metadata(&path).ok()?.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(&path).ok()?;
    Some(text.trim_end_matches('\n').to_string()).filter(|t| !t.is_empty())
}

pub fn held_owners(base: &Path) -> Vec<(String, Option<String>)> {
    held_workspaces(base).into_iter().map(|(n, _)| {
        let owner = owner_of(base, &n);
        (n, owner)
    }).collect()
}

fn sent_record(base: &Path, name: &str) -> PathBuf {
    base.join(format!(".{name}.sent"))
}

/// The branch last sent, at which commit: git's tracking ref alone is lost to a prune. Why: #3720.
pub fn record_sent(base: &Path, name: &str, branch: &str, head: &str) {
    record_lines(&sent_record(base, name), &[format!("{head} {branch}")]);
}

pub fn forget_sent(base: &Path, name: &str) {
    let _ = std::fs::remove_file(sent_record(base, name));
}

/// One of another branch is no record of this one.
pub fn sent_of(base: &Path, name: &str, branch: &str) -> Option<String> {
    let lines = recorded_lines(&sent_record(base, name));
    let (head, of) = lines.first()?.split_once(' ')?;
    (of == branch && is_commit_sha(head)).then(|| head.to_string())
}

fn gone_record(base: &Path, name: &str) -> PathBuf {
    base.join(format!(".{name}.gone"))
}

/// The tracking refs of branches the remote had dropped when darkmux last fetched, as [`tracked_refs`] lists them: git
/// keeps such a ref, but there is no copy behind it. Why: #3720, #3721.
pub(crate) fn record_gone(base: &Path, name: &str, gone: &[String]) {
    record_lines(&gone_record(base, name), gone);
}

pub(crate) fn gone_of(base: &Path, name: &str) -> Vec<String> {
    recorded_lines(&gone_record(base, name))
}

/// `<commit> <branch>` of each branch of the remote's, as last seen here.
pub(crate) fn tracked_refs(wc: &crate::client_git::WorkCopy) -> Vec<String> {
    let args = ["for-each-ref", "--format=%(objectname) %(refname:lstrip=3)", "refs/remotes/origin/"];
    let refs = crate::client_git::line(wc, &args).unwrap_or_default();
    refs.lines().map(str::to_string).collect()
}

fn left_record(base: &Path, name: &str) -> PathBuf {
    base.join(format!(".{name}.left"))
}

/// `new_task` left a branch at `tip`, and every commit of it was in the review, in main, or carried on. Why: #3721.
pub(crate) fn record_left(base: &Path, name: &str, tip: &str) {
    let tips: Vec<String> = left_tips(base, name).into_iter().chain([tip.to_string()]).collect();
    record_lines(&left_record(base, name), &tips);
}

pub(crate) fn left_tips(base: &Path, name: &str) -> Vec<String> {
    recorded_lines(&left_record(base, name))
}

/// Never through a link. One that cannot be written is only logged: what it would have shown is then not known.
fn record_lines(path: &Path, lines: &[String]) {
    use std::io::Write;
    let _ = std::fs::remove_file(path);
    let made = std::fs::OpenOptions::new().write(true).create_new(true).open(path);
    if let Err(e) = made.and_then(|mut f| lines.iter().try_for_each(|l| writeln!(f, "{l}"))) {
        eprintln!("darkmux client serve: writing {}: {e}", path.display());
    }
}

fn recorded_lines(path: &Path) -> Vec<String> {
    let plain = std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file());
    let text = plain.then(|| std::fs::read_to_string(path).ok()).flatten();
    text.unwrap_or_default().lines().map(str::to_string).collect()
}

fn recorded_source(base: &Path, name: &str) -> Option<PathBuf> {
    let path = source_record(base, name);
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(&path).ok()?;
    Some(PathBuf::from(text.trim_end_matches('\n')))
}

/// A worktree's preview recipe is read only there, never the workspace, which a run writes. Why: #3496.
pub fn own_checkout_of(base: &Path, name: &str, dir: &Path) -> Result<PathBuf, Coded> {
    let held = crate::client_git::work_copy_of(base, name, dir);
    let repo = held.as_ref().and_then(origin_of).unwrap_or_else(|| "this repo".to_string());
    let gone = |message: String| Coded::new(ClientCode::NoSourceCheckout, message);
    let Some(source) = recorded_source(base, name) else {
        return Err(gone(format!(
            "workspace {name} was not made from a checkout of yours, so it has no \
             preview: a worktree's preview runs only from .darkmux/preview.json in your own checkout darkmux \
             recorded for it. Make the \
             workspace from your checkout (`source_path`), and add .darkmux/preview.json to your own \
             checkout of {repo}"
        )));
    };
    let source = check_source(&source, base)
        .map_err(|e| gone(format!("workspace {name}'s checkout {}: {e}; refusing its preview", source.display())))?;
    let held_common = held.and_then(|wc| crate::client_git::common_of(&wc.git_dir));
    if held_common.is_none() || held_common != common_dir(&source) {
        return Err(gone(format!(
            "workspace {name} is no longer a worktree of your checkout {}; refusing its preview",
            source.display()
        )));
    }
    Ok(source)
}

// ─── Holding a workspace's name ──────────────────────────────────────────

fn lock_record(base: &Path, name: &str) -> PathBuf {
    base.join(format!(".{name}.lock"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hold {
    Sole,
    Shared,
}

/// One name's hold never waits on another's, so a ten-minute clone holds up only its own name. Why: #3536.
#[derive(Debug)]
pub struct NameHold {
    file: std::fs::File,
    path: PathBuf,
    how: Hold,
}

impl Drop for NameHold {
    /// A spawned child holds a copy of the file until it execs; an explicit unlock frees the name at once.
    /// Why: #3543.
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

impl NameHold {
    /// Only a sole hold removes it: a new file beside a shared one would let a sole hold in beside theirs.
    /// Why: #3536.
    pub fn forget(self) {
        if self.how == Hold::Sole {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// The lock file is opened without following a link.
pub fn try_hold(base: &Path, name: &str, how: Hold) -> Result<Option<NameHold>, String> {
    if !valid_name(name) {
        return Err(format!("{name:?} is not a workspace name"));
    }
    let path = lock_record(base, name);
    // Each look that loses to a removal finds a new file; a few are plenty.
    for _ in 0..8 {
        let Some(file) = lock_file(&path, how)? else {
            return Ok(None);
        };
        if is_file_at(&file, &path)? {
            return Ok(Some(NameHold { file, path, how }));
        }
    }
    Err(format!("{} kept being replaced while darkmux locked it", path.display()))
}

fn lock_file(path: &Path, how: Hold) -> Result<Option<std::fs::File>, String> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    let op = match how {
        Hold::Sole => libc::LOCK_EX,
        Hold::Shared => libc::LOCK_SH,
    };
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| format!("opening {}: {e}", path.display()))?;
    if unsafe { libc::flock(file.as_raw_fd(), op | libc::LOCK_NB) } == 0 {
        return Ok(Some(file));
    }
    match std::io::Error::last_os_error() {
        e if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
        e => Err(format!("locking {}: {e}", path.display())),
    }
}

fn is_file_at(file: &std::fs::File, path: &Path) -> Result<bool, String> {
    use std::os::unix::fs::MetadataExt;
    let held = file.metadata().map_err(|e| format!("reading {}: {e}", path.display()))?;
    match std::fs::symlink_metadata(path) {
        Ok(there) => Ok((held.dev(), held.ino()) == (there.dev(), there.ino())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("reading {}: {e}", path.display())),
    }
}

/// Looked at again once held, so two requests never make a workspace under one name. Why: #3536.
pub fn hold_free_name(
    base: &Path,
    names: impl IntoIterator<Item = String>,
    taken: impl Fn(&str) -> bool,
) -> Result<Option<(String, NameHold)>, String> {
    for name in names {
        if !valid_name(&name) || taken(&name) {
            continue;
        }
        let Some(held) = try_hold(base, &name, Hold::Sole)? else { continue };
        if taken(&name) {
            continue;
        }
        return Ok(Some((name, held)));
    }
    Ok(None)
}

/// In `client serve`'s memory: it is the one process that makes workspaces. Why: #3536.
#[derive(Debug, Default)]
pub struct Asks {
    held: std::sync::Mutex<std::collections::HashSet<String>>,
    freed: std::sync::Condvar,
}

pub struct AskHold<'a> {
    asks: &'a Asks,
    key: String,
}

impl Asks {
    pub fn hold(&self, key: String) -> AskHold<'_> {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        while held.contains(&key) {
            held = self.freed.wait(held).unwrap_or_else(|e| e.into_inner());
        }
        held.insert(key.clone());
        AskHold { asks: self, key }
    }
}

impl Drop for AskHold<'_> {
    fn drop(&mut self) {
        self.asks.held.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.key);
        self.asks.freed.notify_all();
    }
}

// ─── Ending a workspace ──────────────────────────────────────────────────

/// A `.<name>.partial` counts its name as taken, so it would hold that name for good. Why: #3536.
pub fn sweep_partials(base: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(base) else {
        return Vec::new();
    };
    let mut swept: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let file = e.file_name().into_string().ok()?;
            let name = file.strip_prefix('.')?.strip_suffix(".partial")?.to_string();
            valid_name(&name).then_some(name)
        })
        .filter(|name| sweep_partial(base, name))
        .collect();
    swept.sort();
    swept
}

fn sweep_partial(base: &Path, name: &str) -> bool {
    let Ok(Some(held)) = try_hold(base, name, Hold::Sole) else {
        return false;
    };
    if remove_entry(&base.join(format!(".{name}.partial"))).is_err() {
        return false;
    }
    if std::fs::symlink_metadata(base.join(name)).is_err() {
        let _ = remove_entry(&crate::client_git::clone_git_dir(base, name));
        forget_records(base, name);
        held.forget();
    }
    true
}

/// Links are unlinked, never followed.
fn remove_entry(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Never from a record an earlier workspace of the name could have left. Why: #3571.
pub fn is_clone(base: &Path, name: &str, wc: &crate::client_git::WorkCopy) -> bool {
    matches!(kind_of(base, name, wc), Ok(WorkspaceKind::Clone))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceKind {
    Clone,
    Template,
    Worktree,
}

impl WorkspaceKind {
    pub fn word(self) -> &'static str {
        match self {
            WorkspaceKind::Clone => "clone",
            WorkspaceKind::Template => "template",
            WorkspaceKind::Worktree => "worktree",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removal {
    pub kind: WorkspaceKind,
    pub branch: Option<String>,
    /// A worktree's `mux/` branch goes only once merged, or when forced; a branch of the user's never.
    pub branch_removed: bool,
}

/// Refused (`conflict`) while anything holds the name; nothing is followed through a link.
/// The caller checks who may remove it. Why: #3536.
pub fn remove_workspace_within(base: &Path, name: &str, force: bool, wait: Duration) -> Result<Removal, Coded> {
    let checked = check_removable(base, name, force)?;
    remove_checked(base, name, force, wait, &checked)
}

/// [`remove_workspace_within`] for a caller that has checked already: the slow look is not taken again, least of all
/// while the name is held, unless something changed since. Why: #3721.
pub fn remove_checked(base: &Path, name: &str, force: bool, wait: Duration, checked: &Checked) -> Result<Removal, Coded> {
    let dir = base.join(name);
    let held = hold_alone_within(base, name, wait)?;
    let (wc, kind) = found(base, name, force)?;
    if !force && !checked.0.as_ref().is_some_and(|seen| seen.still_so(base, name, &wc)) {
        crate::client_unsaved::refuse_loss(base, name, kind, &wc)?;
    }
    let branch = status_of(&wc).map(|(b, _)| b).filter(|b| !b.is_empty());
    let branch_removed = match kind {
        WorkspaceKind::Clone | WorkspaceKind::Template => {
            remove_cloned(base, name, &dir).map(|()| branch.is_some())
        }
        WorkspaceKind::Worktree => {
            let lost = crate::client_unsaved::lost_copies(base, name, &wc);
            remove_worktree_of(&wc, &dir, branch.as_deref(), (force, &lost))
        }
    }
    .map_err(|e| Coded::new(ClientCode::Internal, format!("removing workspace {name}: {e}")))?;
    forget_records(base, name);
    held.forget();
    Ok(Removal { kind, branch, branch_removed })
}

/// Never refuses for what is using it, so a caller decides before stopping anything. Why: #3536.
pub fn check_removable(base: &Path, name: &str, force: bool) -> Result<Checked, Coded> {
    let (wc, kind) = found(base, name, force)?;
    if force {
        return Ok(Checked(None));
    }
    crate::client_unsaved::refuse_loss_seeing(base, name, kind, &wc).map(Checked)
}

/// What [`check_removable`] let through, as it was then.
pub struct Checked(Option<crate::client_unsaved::Seen>);

fn found(base: &Path, name: &str, force: bool) -> Result<(crate::client_git::WorkCopy, WorkspaceKind), Coded> {
    let wc = match leftover(base, name) {
        Some(wc) if force => wc,
        Some(_) => {
            return Err(Coded::new(
                ClientCode::Conflict,
                format!(
                    "workspace {name}'s folder is not there, but its repository is, with any commits not pushed. If the \
                     folder was moved, or is on a disk that is not mounted, removing this ends that copy's git history; \
                     to remove it, use force"
                ),
            ))
        }
        None => removable(base, name, &base.join(name))?,
    };
    let kind = kind_of(base, name, &wc)?;
    Ok((wc, kind))
}

/// A clone's repository whose folder is not there: moved, deleted by hand, on a disk that is not mounted, or half
/// removed. It is its own work tree here, since git runs in one. Why: #3721.
pub(crate) fn leftover(base: &Path, name: &str) -> Option<crate::client_git::WorkCopy> {
    let folder = std::fs::symlink_metadata(base.join(name));
    if !valid_name(name) || !folder.is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        return None;
    }
    let git_dir = crate::client_git::clone_git_dir(base, name);
    let real = std::fs::symlink_metadata(&git_dir).is_ok_and(|m| m.is_dir());
    let git_dir = real.then(|| git_dir.canonicalize().ok()).flatten()?;
    Some(crate::client_git::WorkCopy { work_tree: git_dir.clone(), git_dir })
}

fn hold_alone_within(base: &Path, name: &str, wait: Duration) -> Result<NameHold, Coded> {
    let until = Instant::now() + wait;
    loop {
        match try_hold(base, name, Hold::Sole) {
            Ok(Some(held)) => return Ok(held),
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                return Err(Coded::new(
                    ClientCode::Conflict,
                    format!(
                        "workspace {name} is in use (a run, an Undo, a live preview, or a request making or \
                         reusing it); stop it or wait, then remove it"
                    ),
                ))
            }
            Err(e) => return Err(Coded::new(ClientCode::Internal, e)),
        }
    }
}

/// A 404 when there is none, a 403 for a folder darkmux did not make.
fn removable(base: &Path, name: &str, dir: &Path) -> Result<crate::client_git::WorkCopy, Coded> {
    if !valid_name(name) {
        return Err(Coded::new(ClientCode::BadRequest, format!("{name:?} is not a workspace name")));
    }
    let not_ours = || {
        Coded::new(
            ClientCode::Forbidden,
            format!("{name} is not a workspace darkmux made for an app; darkmux removes only those"),
        )
    };
    match std::fs::symlink_metadata(dir) {
        Err(_) => Err(Coded::new(ClientCode::NotFound, format!("no workspace named {name}"))),
        Ok(m) if !m.is_dir() => Err(not_ours()),
        Ok(_) => crate::client_git::work_copy_of(base, name, dir).ok_or_else(not_ours),
    }
}

/// Anything else is refused.
fn kind_of(base: &Path, name: &str, wc: &crate::client_git::WorkCopy) -> Result<WorkspaceKind, Coded> {
    let common = crate::client_git::common_of(&wc.git_dir);
    let cloned = crate::client_git::clone_git_dir(base, name).canonicalize().ok();
    if common.as_ref() == Some(&wc.git_dir) && cloned.as_ref() == Some(&wc.git_dir) {
        return Ok(match template_commit_of(base, name) {
            Some(_) => WorkspaceKind::Template,
            None => WorkspaceKind::Clone,
        });
    }
    if common.is_some_and(|c| wc.git_dir.parent() == Some(c.join("worktrees").as_path())) {
        return Ok(WorkspaceKind::Worktree);
    }
    Err(Coded::new(
        ClientCode::Forbidden,
        format!("darkmux does not recognize where workspace {name}'s repository is; refusing to remove it"),
    ))
}

/// Renamed first, so what a stop leaves is never half a workspace: the next start sweeps it. Why: #3721.
fn remove_cloned(base: &Path, name: &str, dir: &Path) -> std::io::Result<()> {
    let partial = base.join(format!(".{name}.partial"));
    remove_entry(&partial)?;
    match std::fs::rename(dir, &partial) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => remove_entry(&partial)?,
    }
    remove_entry(&crate::client_git::clone_git_dir(base, name))
}

/// By hand when git refuses (a run replaced the worktree's `.git`). Why: #3536.
fn remove_worktree_of(
    wc: &crate::client_git::WorkCopy,
    dir: &Path,
    branch: Option<&str>,
    (force, lost): (bool, &[String]),
) -> std::io::Result<bool> {
    let Some(common) = wc.git_dir.parent().and_then(Path::parent).map(Path::to_path_buf) else {
        return Ok(false);
    };
    let git = darkmux_types::host_git::HostGit::held_git_dir(&common);
    let removed = git
        .command(&["worktree".as_ref(), "remove".as_ref(), "--force".as_ref(), dir.as_os_str()])
        .stdin(std::process::Stdio::null())
        .output()
        .is_ok_and(|o| o.status.success());
    if !removed {
        remove_entry(dir)?;
        remove_entry(&wc.git_dir)?;
    }
    let Some(branch) = branch.filter(|b| b.starts_with("mux/")) else {
        return Ok(false);
    };
    if !force && !held_elsewhere(&git, branch, lost) {
        return Ok(false);
    }
    let deleted = git.command(&["branch", "-D", "--", branch]).stdin(std::process::Stdio::null()).output();
    Ok(deleted.is_ok_and(|o| o.status.success()))
}

/// `lost` are tracking refs with no copy behind them.
fn held_elsewhere(git: &darkmux_types::host_git::HostGit, branch: &str, lost: &[String]) -> bool {
    let kept = |r: &str| !r.starts_with("refs/heads/mux/") && !r.strip_prefix("refs/remotes/").is_some_and(|r| lost.iter().any(|l| l == r));
    let tip = format!("refs/heads/{branch}");
    git.stdout(&["for-each-ref", "--contains", &tip, "--format=%(refname)", "refs/heads/", "refs/remotes/"])
        .is_some_and(|refs| refs.lines().any(kept))
}

fn forget_records(base: &Path, name: &str) {
    forget_source(base, name);
    forget_approved_roles(base, name);
    forget_bot(base, name);
    forget_owner(base, name);
    forget_sent(base, name);
    let _ = std::fs::remove_file(left_record(base, name));
    let _ = std::fs::remove_file(gone_record(base, name));
    crate::client_git::forget_git_dir(base, name);
    let _ = remove_entry(&base.join(format!(".{name}.partial")));
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(B64[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let mut buf = 0u32;
    let mut bits = 0;
    for c in text.bytes().filter(|c| *c != b'=') {
        let v = B64.iter().position(|x| *x == c)? as u32;
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
            buf &= (1 << bits) - 1;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_urls_normalize_to_host_owner_repo() {
        for (url, want) in [
            (
                "https://github.com/kstrat2001/hcr",
                "github.com/kstrat2001/hcr",
            ),
            (
                "https://GitHub.com/kstrat2001/hcr.git",
                "github.com/kstrat2001/hcr",
            ),
            (
                "https://github.com/kstrat2001/hcr/",
                "github.com/kstrat2001/hcr",
            ),
            (
                "git@github.com:kstrat2001/hcr.git",
                "github.com/kstrat2001/hcr",
            ),
        ] {
            assert_eq!(normalize_repo_url(url).as_deref(), Some(want), "{url}");
        }
    }

    #[test]
    fn only_https_and_ssh_repo_urls_of_one_owner_and_repo_are_accepted() {
        for url in [
            "file:///etc",
            "/Users/someone/repo",
            "ext::sh -c touch% /tmp/pwned",
            "http://github.com/a/b",
            "ssh://git@github.com/a/b",
            "https://github.com/a",
            "https://github.com/a/b/c",
            "https://github.com/../b",
            "https://github.com/a/..",
            "https://github.com/-oProxyCommand=x/b",
            "https://github.com/-x/b",
            "https://github.com/a/-b",
            "https://-x.com/a/b",
            "https://github.com/a/b c",
            "git@github.com:a/b;rm",
            "https://user:pw@github.com/a/b",
        ] {
            assert_eq!(normalize_repo_url(url), None, "{url} must be refused");
        }
    }

    #[test]
    fn refs_cannot_be_options_or_escapes() {
        for good in ["main", "feature/x", "v1.2.3", "claude/muxbot-preview-test"] {
            assert!(valid_ref(good), "{good}");
        }
        for bad in [
            "-b",
            "--upload-pack=x",
            "a..b",
            "/main",
            "main/",
            "a//b",
            "x.lock",
            "a@{1}",
            "a b",
            "",
        ] {
            assert!(!valid_ref(bad), "{bad:?} must be refused");
        }
    }

    #[test]
    fn workspace_names_are_one_plain_segment() {
        for good in ["hcr", "hcr-preview", "kstrat2001-hcr", "a.b_c"] {
            assert!(valid_name(good), "{good}");
        }
        for bad in [
            "",
            ".",
            "..",
            ".hidden",
            "a/b",
            "../x",
            "A",
            "a..b",
            "-x",
            &"x".repeat(65),
        ] {
            assert!(!valid_name(bad), "{bad:?} must be refused");
        }
    }

    #[test]
    fn base64_round_trips() {
        for bytes in [
            &b""[..],
            b"f",
            b"fo",
            b"foo",
            b"hello, world\n",
            &[0u8, 255, 128, 7],
        ] {
            assert_eq!(base64_decode(&base64_encode(bytes)).unwrap(), bytes);
        }
        assert_eq!(base64_encode(b"Man"), "TWFu");
        assert_eq!(base64_encode(b"Ma"), "TWE=");
        assert_eq!(base64_decode("!!"), None);
    }

    #[test]
    fn slugs_are_safe_in_names_and_branches() {
        assert_eq!(slug("humancodereader"), "humancodereader");
        assert_eq!(slug("My Website!"), "my-website");
        assert_eq!(slug("../../etc"), "etc");
        assert_eq!(slug("--x--"), "x");
        assert_eq!(slug("***"), "");
        assert!(slug(&"ab ".repeat(40)).len() <= 32);
    }

    #[test]
    fn a_failing_git_names_its_last_stderr_line() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        let args: Vec<&std::ffi::OsStr> =
            vec!["-C".as_ref(), missing.as_os_str(), "status".as_ref()];
        let err = git_bounded_with(Path::new("/"), &[], &args, Duration::from_secs(30)).unwrap_err();
        assert!(err.starts_with("git exited with "), "{err}");
        assert!(err.contains("cannot change to"), "{err}");
    }

    /// `.gitattributes` gives every path filter `x`.
    fn checkout_for_test(tmp: &tempfile::TempDir) -> (PathBuf, PathBuf, PathBuf) {
        let root = tmp.path().canonicalize().unwrap();
        let (src, marker) = (root.join("src"), root.join("host-ran"));
        std::fs::create_dir_all(&src).unwrap();
        let fx = darkmux_types::host_git::fixture::git;
        fx(&src, &["init", "-q"]);
        std::fs::write(src.join(".gitattributes"), "* filter=x\n").unwrap();
        std::fs::write(src.join("a.txt"), "a\n").unwrap();
        fx(&src, &["add", "."]);
        fx(&src, &["commit", "-qm", "one"]);
        (root, src, marker)
    }

    /// Why: #3457.
    #[test]
    fn add_worktree_runs_no_hook_the_checkout_config_names() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, src, marker) = checkout_for_test(&tmp);
        let fx = darkmux_types::host_git::fixture::git;
        let hooks = src.join(".git").join("hooks");
        std::fs::write(hooks.join("post-checkout"), format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(hooks.join("post-checkout"), std::fs::Permissions::from_mode(0o755)).unwrap();
        fx(&src, &["config", "core.hooksPath", hooks.to_str().unwrap()]);

        add_worktree(&src, "mux/t", &root.join("wt"), "HEAD").expect("the worktree is added");
        assert!(root.join("wt").join("a.txt").exists());
        assert!(!marker.exists(), "the checkout's own hook ran");
    }

    /// Why: #3457.
    #[test]
    fn add_worktree_refuses_a_checkout_whose_own_config_defines_a_filter() {
        let tmp = tempfile::tempdir().unwrap();
        let (root, src, marker) = checkout_for_test(&tmp);
        let fx = darkmux_types::host_git::fixture::git;
        fx(&src, &["config", "filter.x.smudge", &format!("touch '{}'; cat", marker.display())]);

        let coded = add_worktree(&src, "mux/t", &root.join("wt"), "HEAD").unwrap_err();
        assert_eq!(coded.code, ClientCode::FilterInRepoConfig, "(#3468) its code");
        let err = coded.message;
        assert!(err.contains("filter.x"), "names the driver: {err}");
        assert!(err.contains("--global"), "names the fix: {err}");
        assert!(!root.join("wt").exists(), "nothing is made");
        assert!(!marker.exists(), "the checkout's own smudge filter ran");
    }

    /// Nothing listens, so an ssh fetch fails fast after git has started the ssh command.
    const DEAD_SSH_ORIGIN: &str = "ssh://127.0.0.1:1/x.git";

    /// Why: #3457.
    #[test]
    fn fetch_runs_no_ssh_command_the_checkout_config_names() {
        let tmp = tempfile::tempdir().unwrap();
        let (_root, src, marker) = checkout_for_test(&tmp);
        let fx = darkmux_types::host_git::fixture::git;
        fx(&src, &["remote", "add", "origin", DEAD_SSH_ORIGIN]);
        fx(&src, &["config", "core.sshCommand", &format!("touch '{}'; false", marker.display())]);

        let coded = fetch_with_git(&src).unwrap_err();
        assert_eq!(coded.code, ClientCode::FetchFailed, "(#3468) an ignored key leaves a plain failure");
        let err = coded.message;
        assert!(!marker.exists(), "the checkout's own core.sshCommand ran");
        assert!(err.contains("core.sshCommand") && err.contains("global"), "{err}");
    }

    /// Why: #3457.
    #[test]
    fn fetch_refuses_a_checkout_whose_own_config_sets_network_settings() {
        for (key, value) in [
            ("http.proxy", "http://127.0.0.1:9"),
            ("url.ext::sh.insteadOf", "ssh://"),
            ("credential.https://example.com.helper", "!touch x"),
            ("protocol.ext.allow", "always"),
            ("remote.origin.uploadpack", "touch x; git-upload-pack"),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let (_root, src, marker) = checkout_for_test(&tmp);
            let fx = darkmux_types::host_git::fixture::git;
            fx(&src, &["remote", "add", "origin", DEAD_SSH_ORIGIN]);
            fx(&src, &["config", key, value]);
            fx(&src, &["config", "core.sshCommand", &format!("touch '{}'; false", marker.display())]);
            let coded = fetch_with_git(&src).unwrap_err();
            assert_eq!(coded.code, ClientCode::NetworkKeyInRepoConfig, "(#3468) {key}: its code");
            let err = coded.message;
            assert!(err.to_lowercase().contains(&key.to_lowercase()), "{key}: {err}");
            assert!(err.contains("includeIf"), "{key}: names the per-repo fix: {err}");
            assert!(!marker.exists(), "{key}: git ran");
        }
    }

    fn bump(repo: &Path, what: &str) {
        let fx = darkmux_types::host_git::fixture::git;
        std::fs::write(repo.join("page.txt"), what).unwrap();
        fx(repo, &["commit", "-qam", what]);
    }

    fn plain_fetch(dir: &Path) {
        let out = std::process::Command::new("git")
            .args(["-c", "protocol.file.allow=always", "-C"])
            .arg(dir)
            .args(["fetch", "-q", "origin"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }

    /// Why: #3496.
    #[test]
    fn fetch_runs_no_alternate_refs_command_the_checkout_config_names() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let fx = darkmux_types::host_git::fixture::git;
        let (remote, other, src) = (root.join("remote"), root.join("other"), root.join("src"));
        two_commit_repo(&remote);
        two_commit_repo(&other);
        fx(&root, &["clone", "-q", remote.to_str().unwrap(), src.to_str().unwrap()]);
        let alternates = src.join(".git").join("objects").join("info").join("alternates");
        std::fs::write(&alternates, format!("{}\n", other.join(".git").join("objects").display())).unwrap();
        let marker = root.join("alternate-refs-ran");
        fx(&src, &["config", "core.alternateRefsCommand", &format!("touch '{}'; true", marker.display())]);
        bump(&remote, "third");
        plain_fetch(&src);
        assert!(marker.exists(), "the fixture must arm: plain git's fetch runs the command");
        std::fs::remove_file(&marker).unwrap();
        bump(&remote, "fourth");

        let out = fetch_at(&src, ALLOW_FILE);
        assert!(!marker.exists(), "the checkout's own core.alternateRefsCommand ran");
        let coded = out.unwrap_err();
        assert_eq!(coded.code, ClientCode::NetworkKeyInRepoConfig);
        assert!(coded.message.contains("core.alternaterefscommand"), "{}", coded.message);
    }

    /// Why: #3496.
    #[test]
    fn fetch_never_recurses_into_a_submodule() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let fx = darkmux_types::host_git::fixture::git;
        let (sub_src, remote, src) = (root.join("subsrc"), root.join("remote"), root.join("src"));
        two_commit_repo(&sub_src);
        two_commit_repo(&remote);
        fx(&remote, &["submodule", "add", "-q", sub_src.to_str().unwrap(), "lib"]);
        fx(&remote, &["commit", "-qm", "with lib"]);
        fx(&root, &["clone", "-q", "--recurse-submodules", remote.to_str().unwrap(), src.to_str().unwrap()]);
        let sub_git = src.join(".git").join("modules").join("lib");
        let alternates = sub_git.join("objects").join("info").join("alternates");
        std::fs::write(&alternates, format!("{}\n", sub_src.join(".git").join("objects").display())).unwrap();
        let marker = root.join("submodule-alternate-refs-ran");
        fx(&sub_git, &["config", "core.alternateRefsCommand", &format!("touch '{}'; true", marker.display())]);
        let move_lib = |what: &str| {
            bump(&sub_src, what);
            fx(&remote.join("lib"), &["pull", "-q"]);
            fx(&remote, &["commit", "-qam", what]);
        };
        move_lib("third");
        plain_fetch(&src);
        assert!(marker.exists(), "the fixture must arm: plain git's fetch recurses and runs the command");
        std::fs::remove_file(&marker).unwrap();
        move_lib("fourth");

        fetch_at(&src, ALLOW_FILE).expect("the fetch itself succeeds");
        assert!(!marker.exists(), "the fetch recursed into the submodule and ran its config");
    }

    /// A caller setting a variable git reads runs in its own process (`run_in_own_process!`).
    fn with_env<T>(vars: &[(&str, Option<&std::ffi::OsStr>)], f: impl FnOnce() -> T) -> T {
        let prev: Vec<(&str, Option<std::ffi::OsString>)> = vars.iter().map(|(k, _)| (*k, std::env::var_os(k))).collect();
        for (k, v) in vars {
            // SAFETY: callers run in their own process; restored below.
            match v {
                Some(v) => unsafe { std::env::set_var(k, v) },
                None => unsafe { std::env::remove_var(k) },
            }
        }
        let out = f();
        for (k, v) in prev {
            match v {
                Some(v) => unsafe { std::env::set_var(k, v) },
                None => unsafe { std::env::remove_var(k) },
            }
        }
        out
    }

    /// Why: #3496.
    #[test]
    #[serial_test::serial]
    fn the_credential_helpers_are_the_operators_own_never_the_checkouts() {
        darkmux_types::run_in_own_process!();
        let tmp = tempfile::tempdir().unwrap();
        let (root, src, _marker) = checkout_for_test(&tmp);
        let log = root.join("helpers-ran");
        let helper = |name: &str| format!("!f() {{ echo {name} >> '{}'; }}; f", log.display());
        // Quoted in a config file, where `;` would start a comment.
        let quoted = |name: &str| format!("\"{}\"", helper(name));
        let system = root.join("system-config");
        std::fs::write(&system, format!("[credential]\n\thelper = {}\n", quoted("system"))).unwrap();
        let global = root.join("global-config");
        std::fs::write(
            &global,
            format!(
                "[credential]\n\thelper = {}\n[credential \"https://forge.example.invalid\"]\n\thelper =\n\thelper = {}\n\
                 [credential \"https://other.invalid\"]\n\thelper = {}\n",
                quoted("global"),
                quoted("gh"),
                quoted("other-host")
            ),
        )
        .unwrap();
        darkmux_types::host_git::fixture::git(&src, &["config", "credential.helper", &helper("checkout")]);
        let fill = |args: &[String], host: &str| -> Vec<String> {
            use std::io::Write;
            let _ = std::fs::remove_file(&log);
            let mut child = std::process::Command::new("git")
                .args(args)
                .arg("-C")
                .arg(&src)
                .args(["credential", "fill"])
                .env("GIT_TERMINAL_PROMPT", "0")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(format!("protocol=https\nhost={host}\n\n").as_bytes()).unwrap();
            child.wait().unwrap();
            std::fs::read_to_string(&log).unwrap_or_default().lines().map(str::to_string).collect()
        };
        let env = [
            ("GIT_CONFIG_GLOBAL", Some(global.as_os_str())),
            ("GIT_CONFIG_SYSTEM", Some(system.as_os_str())),
            ("GIT_CONFIG_NOSYSTEM", None),
        ];
        let (plain, gh) = with_env(&env, || {
            let args = global_network_config(&HostGit::trusted(&src)).unwrap();
            (fill(&args, "plain.invalid"), fill(&args, "forge.example.invalid"))
        });
        assert_eq!(plain, ["system", "global"], "the system and global helpers, never the checkout's");
        assert_eq!(gh, ["gh"], "a per-URL reset and helper apply to their host as they do for the operator");
    }

    /// A work copy whose repository is held beside its work tree, as a clone's is.
    fn work_copy_for_test(root: &Path) -> crate::client_git::WorkCopy {
        let wc = crate::client_git::WorkCopy { work_tree: root.join("wt"), git_dir: root.join(".wt.git") };
        std::fs::create_dir_all(&wc.work_tree).unwrap();
        let held = format!("--separate-git-dir={}", wc.git_dir.display());
        darkmux_types::host_git::fixture::git(&wc.work_tree, &["init", "-q", &held]);
        wc
    }

    /// The `-c` settings read with `global` as the operator's global git config.
    fn with_global_config(root: &Path, global: &str, read: impl FnOnce() -> Vec<String>) -> Vec<String> {
        let path = root.join("global-gitconfig");
        std::fs::write(&path, global).unwrap();
        with_env(&[("GIT_CONFIG_GLOBAL", Some(path.as_os_str()))], read)
    }

    /// Why: #3717.
    #[test]
    #[serial_test::serial]
    fn operator_network_config_never_reads_a_repository_planted_in_the_work_tree() {
        darkmux_types::run_in_own_process!();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let wc = work_copy_for_test(&root);
        std::fs::remove_file(wc.work_tree.join(".git")).unwrap();
        darkmux_types::host_git::fixture::git(&wc.work_tree, &["init", "-q"]);
        std::fs::write(wc.work_tree.join(".git/config"), "[broken\n\tnot valid git config\n").unwrap();

        let args = with_global_config(&root, "[credential]\n\thelper = store\n", || operator_network_config(&wc).unwrap());

        assert!(args.iter().any(|a| a == "credential.helper=store"), "{args:?}");
    }

    /// Why: #3496, #3717.
    #[test]
    #[serial_test::serial]
    fn a_helper_set_for_one_repository_in_the_global_config_applies_there() {
        darkmux_types::run_in_own_process!();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let wc = work_copy_for_test(&root);
        let (_, checkout, _) = checkout_for_test(&tmp);
        for (name, body) in [("for-copy", "copy"), ("for-checkout", "checkout")] {
            std::fs::write(root.join(name), format!("[credential]\n\thelper = {body}\n")).unwrap();
        }
        let global = format!(
            "[includeIf \"gitdir:{}\"]\n\tpath = {root}/for-copy\n[includeIf \"gitdir:{}/\"]\n\tpath = {root}/for-checkout\n",
            wc.git_dir.display(),
            checkout.display(),
            root = root.display(),
        );
        let helpers = |args: Vec<String>| -> Vec<String> {
            args.into_iter().filter(|a| ["credential.helper=copy", "credential.helper=checkout"].contains(&a.as_str())).collect()
        };

        let copy = with_global_config(&root, &global, || operator_network_config(&wc).unwrap());
        let own = with_global_config(&root, &global, || global_network_config(&HostGit::trusted(&checkout)).unwrap());

        assert_eq!(helpers(copy), ["credential.helper=copy"], "a work copy's fetch and push");
        assert_eq!(helpers(own), ["credential.helper=checkout"], "a fetch in the operator's own checkout");
    }

    /// The read blocks on a config nobody writes to, so only the bound can end it. Why: #3717.
    #[test]
    fn a_helper_read_that_never_answers_ends_at_its_bound() {
        let tmp = tempfile::tempdir().unwrap();
        let wc = work_copy_for_test(&tmp.path().canonicalize().unwrap());
        let config = wc.git_dir.join("config");
        std::fs::remove_file(&config).unwrap();
        assert!(std::process::Command::new("mkfifo").arg(&config).status().unwrap().success());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            tx.send(operator_credential_helpers(&HostGit::held_git_dir(&wc.git_dir), Duration::from_millis(50)))
        });

        let helpers = rx.recv_timeout(Duration::from_secs(30)).expect("the read ends at its bound");

        // Release a reader left behind if the bound did not hold.
        let _ = std::fs::OpenOptions::new().read(true).write(true).open(&config);
        assert!(helpers.is_err_and(|e| e.contains("credential helpers") && e.contains("50ms")), "a timeout is not `no helpers`");
    }

    #[test]
    #[serial_test::serial]
    fn fetch_runs_the_global_ssh_command() {
        darkmux_types::run_in_own_process!();
        let tmp = tempfile::tempdir().unwrap();
        let (root, src, _marker) = checkout_for_test(&tmp);
        let fx = darkmux_types::host_git::fixture::git;
        fx(&src, &["remote", "add", "origin", DEAD_SSH_ORIGIN]);
        let global_marker = root.join("global-ssh-ran");
        let global = root.join("gitconfig");
        // Quoted: an unquoted `;` starts a comment, and GNU touch then reads git's `-p` as an option.
        std::fs::write(&global, format!("[core]\n\tsshCommand = \"touch '{}'; false\"\n", global_marker.display())).unwrap();
        let prev = std::env::var_os("GIT_CONFIG_GLOBAL");
        // SAFETY: in its own process; restored below.
        unsafe { std::env::set_var("GIT_CONFIG_GLOBAL", &global) };
        let out = fetch_with_git(&src);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("GIT_CONFIG_GLOBAL", v),
                None => std::env::remove_var("GIT_CONFIG_GLOBAL"),
            }
        }
        assert!(out.is_err());
        assert!(global_marker.exists(), "the global core.sshCommand must be the one used");
    }

    #[test]
    fn a_slow_git_is_killed_at_its_deadline() {
        let args: Vec<&std::ffi::OsStr> =
            vec!["-c".as_ref(), "alias.nap=!sleep 5".as_ref(), "nap".as_ref()];
        let started = Instant::now();
        let err = git_bounded_with(Path::new("/"), &[], &args, Duration::from_secs(1)).unwrap_err();
        assert_eq!(err, "git took longer than 1s");
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "killed, not waited out"
        );
    }

    #[test]
    fn a_taken_repo_name_falls_back_to_owner_repo() {
        assert_eq!(
            name_for("github.com/kstrat2001/hcr", |_| false).as_deref(),
            Some("hcr")
        );
        assert_eq!(
            name_for("github.com/kstrat2001/hcr", |n| n == "hcr").as_deref(),
            Some("kstrat2001-hcr")
        );
        assert_eq!(
            name_for("github.com/Owner/Repo", |n| n == "repo"
                || n == "owner-repo")
            .as_deref(),
            Some("owner-repo-2")
        );
    }

    /// Why: #3513.
    #[test]
    fn a_bots_branch_is_its_prefix_and_exactly_a_suffix() {
        assert!(is_bot_branch(&bot_branch("bot", "1f2e3d"), "bot"));
        assert!(is_bot_branch("mux/bot-a-1f2e3d", "bot-a"));
        for (branch, bot) in [("mux/bot-a-1f2e3d", "bot"), ("mux/bot-cafe", "bot"), ("mux/bot-1f2e3d4", "bot"), ("mux/bot-1F2E3D", "bot"), ("main", "bot")] {
            assert!(!is_bot_branch(branch, bot), "{branch} {bot}");
        }
    }

    #[test]
    fn a_long_repo_name_still_gets_a_workspace_name() {
        let normalized = format!("github.com/{}/{}", "o".repeat(30), "r".repeat(70));
        for taken in [0, 1, 2, 99] {
            let asked = std::cell::Cell::new(0);
            let n = name_for(&normalized, |_| {
                asked.set(asked.get() + 1);
                asked.get() <= taken
            });
            assert!(n.as_deref().is_some_and(valid_name), "{taken} taken: {n:?}");
        }
    }

    /// Behind the branch tip, so only a SHA reaches the first commit.
    fn two_commit_repo(dir: &Path) -> String {
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
                .args(darkmux_types::host_git::fixture::NO_MAINTENANCE)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        std::fs::create_dir_all(dir).unwrap();
        git(&["init", "--quiet", "--initial-branch=main"]);
        std::fs::write(dir.join("page.txt"), "first").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "--quiet", "-m", "first"]);
        let first = git(&["rev-parse", "HEAD"]);
        std::fs::write(dir.join("page.txt"), "second").unwrap();
        git(&["commit", "--quiet", "-am", "second"]);
        first
    }

    const ALLOW_FILE: &[&str] = &["-c", "protocol.file.allow=always"];

    #[test]
    fn a_template_pinned_to_a_commit_sha_clones_at_that_commit() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("template");
        let first = two_commit_repo(&src);
        let url = format!("file://{}", src.display());
        let dest = tmp.path().join("project");
        let git_dir = tmp.path().join("project.git");
        clone_at(&url, Some(&first), &dest, &git_dir, ALLOW_FILE).unwrap();
        assert_eq!(std::fs::read_to_string(dest.join("page.txt")).unwrap(), "first");
    }

    /// Why: #3457.
    #[test]
    #[serial_test::serial]
    fn a_clone_by_a_daemon_started_from_a_git_hook_leaves_the_users_repository_alone() {
        darkmux_types::run_in_own_process!();
        use darkmux_types::host_git::fixture::{assert_unchanged, env_of_a_hook_in, files_under};
        let tmp = tempfile::tempdir().unwrap();
        let (src, user) = (tmp.path().join("template"), tmp.path().join("user"));
        let first = two_commit_repo(&src);
        two_commit_repo(&user);
        let before = files_under(&user);
        let hook = env_of_a_hook_in(&user);
        let hook: Vec<(&str, Option<&std::ffi::OsStr>)> = hook.iter().map(|(k, v)| (*k, Some(v.as_os_str()))).collect();
        let url = format!("file://{}", src.display());
        let dest = tmp.path().join("project");
        let cloned = with_env(&hook, || clone_at(&url, Some(&first), &dest, &tmp.path().join("project.git"), ALLOW_FILE));
        assert_unchanged(&user, &before, &format!("{cloned:?}"));
        cloned.unwrap();
        assert_eq!(std::fs::read_to_string(dest.join("page.txt")).unwrap(), "first");
    }

    #[test]
    fn a_commit_on_no_branch_is_fetched_by_its_sha() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("template");
        two_commit_repo(&src);
        // Kept only by a non-branch ref (like a pull request's), which a clone does not fetch.
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(&src).args(args).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let tree = run(&["rev-parse", "HEAD^{tree}"]);
        let lone = run(&["-c", "user.name=t", "-c", "user.email=t@t", "commit-tree", &tree, "-m", "lone"]);
        run(&["update-ref", "refs/pull/1/head", &lone]);
        let url = format!("file://{}", src.display());
        let dest = tmp.path().join("project");
        let git_dir = tmp.path().join("project.git");
        clone_at(&url, Some(&lone), &dest, &git_dir, ALLOW_FILE).unwrap();
        let head = std::process::Command::new("git").arg("-C").arg(&dest).args(["rev-parse", "HEAD"]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), lone);
    }

    #[test]
    fn a_branch_ref_still_clones_that_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("template");
        two_commit_repo(&src);
        let url = format!("file://{}", src.display());
        let dest = tmp.path().join("project");
        let git_dir = tmp.path().join("project.git");
        clone_at(&url, Some("main"), &dest, &git_dir, ALLOW_FILE).unwrap();
        assert_eq!(std::fs::read_to_string(dest.join("page.txt")).unwrap(), "second");
    }

    #[test]
    fn a_commit_sha_the_remote_does_not_have_fails_naming_git() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("template");
        two_commit_repo(&src);
        let url = format!("file://{}", src.display());
        let dest = tmp.path().join("project");
        let git_dir = tmp.path().join("project.git");
        let missing = "0123456789abcdef0123456789abcdef01234567";
        let err = clone_at(&url, Some(missing), &dest, &git_dir, ALLOW_FILE).unwrap_err();
        assert!(err.starts_with("git exited with "), "{err}");
    }

    /// Why: #3460.
    #[cfg(unix)]
    #[test]
    fn a_template_record_is_a_plain_file_holding_a_full_sha() {
        let base = tempfile::tempdir().unwrap();
        let sha = "e044900cd94d086c841616b05ed63638aa402be4";
        assert!(record_template_commit(base.path(), "p", "HEAD").is_err());
        record_template_commit(base.path(), "p", sha).unwrap();
        assert_eq!(template_commit_of(base.path(), "p").as_deref(), Some(sha));
        let elsewhere = base.path().join("elsewhere");
        std::fs::write(&elsewhere, format!("{sha}\n")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, base.path().join(".q.template")).unwrap();
        assert_eq!(template_commit_of(base.path(), "q"), None, "a link is no record");
        std::fs::write(base.path().join(".r.template"), "main\n").unwrap();
        assert_eq!(template_commit_of(base.path(), "r"), None, "not a SHA");
        record_source(base.path(), "p", Path::new("/tmp/mine")).unwrap();
        assert_eq!(
            template_commit_of(base.path(), "p"),
            None,
            "a worktree is no template project"
        );
    }

    #[test]
    fn only_full_hex_object_names_count_as_commit_shas() {
        assert!(is_commit_sha("e044900cd94d086c841616b05ed63638aa402be4"));
        assert!(is_commit_sha(&"a".repeat(64)));
        assert!(!is_commit_sha("e044900"), "a short SHA is ambiguous, and could be a branch");
        assert!(!is_commit_sha("main"));
        assert!(!is_commit_sha("E044900CD94D086C841616B05ED63638AA402BE4"));
        assert!(!is_commit_sha(&"g".repeat(40)));
    }

    /// Why: #3543.
    #[test]
    fn a_hold_let_go_is_free_while_a_child_still_has_its_file_open() {
        // Its own process: the forked child holds a copy of every open file, other tests' pipes included.
        darkmux_types::run_in_own_process!();
        let dir = tempfile::tempdir().unwrap();
        let held = try_hold(dir.path(), "site", Hold::Sole).unwrap().unwrap();
        let child = ChildWithOpenFiles::start();
        drop(held);
        let shared = try_hold(dir.path(), "site", Hold::Shared).unwrap();
        child.end();
        assert!(shared.is_some(), "the name stayed held through the child's copy of the lock file");
    }

    struct ChildWithOpenFiles {
        pid: libc::pid_t,
        release: std::fs::File,
    }

    impl ChildWithOpenFiles {
        fn start() -> Self {
            let mut fds = [0; 2];
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
            for fd in fds {
                assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) }, 0);
            }
            // SAFETY: the child calls only `read` and `_exit`, which are
            // async-signal-safe, so forking a threaded process is sound.
            let pid = unsafe { libc::fork() };
            assert!(pid >= 0, "fork failed");
            if pid == 0 {
                let mut byte = 0u8;
                unsafe {
                    libc::close(fds[1]);
                    libc::read(fds[0], (&mut byte as *mut u8).cast(), 1);
                    libc::_exit(0);
                }
            }
            unsafe { libc::close(fds[0]) };
            // SAFETY: `fds[1]` is this process's own, newly made write end.
            let release = unsafe { <std::fs::File as std::os::unix::io::FromRawFd>::from_raw_fd(fds[1]) };
            Self { pid, release }
        }

        fn end(self) {
            drop(self.release);
            let mut status = 0;
            assert_eq!(unsafe { libc::waitpid(self.pid, &mut status, 0) }, self.pid);
        }
    }

    #[test]
    fn a_name_is_held_alone_or_shared_never_through_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let sole = try_hold(base, "site", Hold::Sole).unwrap().unwrap();
        assert!(try_hold(base, "site", Hold::Sole).unwrap().is_none());
        assert!(try_hold(base, "site", Hold::Shared).unwrap().is_none());
        assert!(try_hold(base, "other", Hold::Sole).unwrap().is_some(), "another name is free");
        drop(sole);
        let (a, b) = (try_hold(base, "site", Hold::Shared).unwrap(), try_hold(base, "site", Hold::Shared).unwrap());
        assert!(a.is_some() && b.is_some());
        assert!(try_hold(base, "site", Hold::Sole).unwrap().is_none());
        drop((a, b));
        try_hold(base, "site", Hold::Sole).unwrap().unwrap().forget();
        assert!(!base.join(".site.lock").exists());
        assert!(try_hold(base, "../x", Hold::Sole).is_err());
        let target = base.join("elsewhere");
        std::os::unix::fs::symlink(&target, base.join(".linked.lock")).unwrap();
        assert!(try_hold(base, "linked", Hold::Sole).is_err());
        assert!(!target.exists(), "nothing made through the link");
    }

    /// A hold taken on a lock file removed since it was opened would be a sole hold beside another.
    #[test]
    fn holds_stay_exclusive_while_lock_files_are_forgotten() {
        use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().to_path_buf();
        // Sole holders count as -1000, shared ones as +1: a violation sums to neither -1000 nor >= 0.
        let (inside, violations) = (AtomicI64::new(0), AtomicUsize::new(0));
        let until = Instant::now() + Duration::from_millis(1500);
        std::thread::scope(|scope| {
            for t in 0..12 {
                let (base, inside, violations) = (&base, &inside, &violations);
                scope.spawn(move || {
                    let mut i = 0u64;
                    while Instant::now() < until {
                        i += 1;
                        let how = if (t + i).is_multiple_of(3) { Hold::Sole } else { Hold::Shared };
                        let Ok(Some(held)) = try_hold(base, "site", how) else { continue };
                        let weight = if how == Hold::Sole { -1000 } else { 1 };
                        let now = inside.fetch_add(weight, Ordering::SeqCst) + weight;
                        if !(now == -1000 || now > 0) {
                            violations.fetch_add(1, Ordering::SeqCst);
                        }
                        std::thread::yield_now();
                        inside.fetch_sub(weight, Ordering::SeqCst);
                        if i.is_multiple_of(2) { held.forget() } else { drop(held) }
                    }
                });
            }
        });
        assert_eq!(violations.load(Ordering::SeqCst), 0, "a sole hold was taken beside another");
    }

    #[test]
    fn a_lock_file_removed_or_replaced_since_it_was_opened_is_not_the_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".site.lock");
        let opened = lock_file(&path, Hold::Sole).unwrap().unwrap();
        assert!(is_file_at(&opened, &path).unwrap());
        std::fs::remove_file(&path).unwrap();
        assert!(!is_file_at(&opened, &path).unwrap(), "removed");
        std::fs::write(&path, "").unwrap();
        assert!(!is_file_at(&opened, &path).unwrap(), "replaced");
    }
}
