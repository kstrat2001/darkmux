//! Plain git on a paired app's workspace from a short list of verbs with fixed argument shapes: no free-form git. Why: #3681, #3597.
//! A token reaches git only through `GIT_ASKPASS` for `https://github.com`, no helper runs, and it is never stored or logged.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;

use crate::client_git::{self, WorkCopy};
use crate::client_pairing::{self as cp, ClientPath, ClientServerState};
use crate::client_wire::{ClientError, GitBusy, GitMerged, GitNewTask, GitPushed, GitReply, GitReverted, GitStatus, GitUpstream};
use darkmux_types::client_code::ClientCode;

/// This binary, started as git's `GIT_ASKPASS`, answers the prompt instead of running as darkmux.
pub const ASKPASS_ENV: &str = "DARKMUX_GIT_ASKPASS";
/// On that one git child only.
const TOKEN_ENV: &str = "DARKMUX_GIT_TOKEN";
const NET_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug)]
pub struct GitNet {
    askpass: PathBuf,
    /// Tests allow a `file://` remote and point `https://github.com/` at one.
    extra: Mutex<Vec<String>>,
}

impl GitNet {
    pub fn production(exe: PathBuf) -> Self {
        GitNet { askpass: exe, extra: Mutex::new(Vec::new()) }
    }

    pub fn for_tests() -> Self {
        GitNet { askpass: PathBuf::from("/nonexistent/darkmux-askpass"), extra: Mutex::new(vec!["protocol.file.allow=always".to_string()]) }
    }

    pub fn add_setting(&self, setting: &str) {
        self.extra.lock().unwrap().push(setting.to_string());
    }

    fn extra(&self) -> Vec<String> {
        self.extra.lock().unwrap().iter().flat_map(|s| ["-c".to_string(), s.clone()]).collect()
    }
}

/// Never shown (`Debug` redacts it), never serialized.
#[derive(Deserialize, Clone)]
#[serde(transparent)]
pub struct GitToken(String);

impl std::fmt::Debug for GitToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GitToken(<redacted>)")
    }
}

/// The route's body: a verb and its arguments.
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct GitBody {
    verb: GitVerb,
    /// The verb's arguments (`{}` or left out when it takes none).
    #[serde(default)]
    #[schemars(with = "Option<GitArgsDoc>")]
    args: serde_json::Value,
}

/// The verbs, by their one wire spelling. Any other is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GitVerb {
    Status,
    Fetch,
    Push,
    MergeMain,
    Revert,
    Diff,
    NewTask,
}

impl GitVerb {
    fn word(self) -> &'static str {
        match self {
            GitVerb::Status => "status",
            GitVerb::Fetch => "fetch",
            GitVerb::Push => "push",
            GitVerb::MergeMain => "merge_main",
            GitVerb::Revert => "revert",
            GitVerb::NewTask => "new_task",
            GitVerb::Diff => "diff",
        }
    }
}

/// Every verb's arguments, for the schema only.
#[derive(schemars::JsonSchema)]
#[allow(dead_code)]
#[serde(untagged)]
enum GitArgsDoc {
    Fetch(FetchArgs),
    Push(PushArgs),
    Revert(RevertArgs),
    Diff(DiffArgs),
    NewTask(NewTaskArgs),
}

#[derive(Deserialize, schemars::JsonSchema, Default)]
#[serde(deny_unknown_fields)]
struct NoArgs {}

/// `fetch`: GitHub's token, for a private repository.
#[derive(Deserialize, schemars::JsonSchema, Default)]
#[serde(deny_unknown_fields)]
struct FetchArgs {
    #[serde(default)]
    #[schemars(with = "Option<String>")]
    token: Option<GitToken>,
}

/// `push`: GitHub's token, and for a project made from a template, the
/// empty repository (`owner/name`) its first push goes to.
#[derive(Deserialize, schemars::JsonSchema, Default)]
#[serde(deny_unknown_fields)]
struct PushArgs {
    #[serde(default)]
    #[schemars(with = "Option<String>")]
    token: Option<GitToken>,
    #[serde(default)]
    repo: Option<String>,
}

/// `revert`: one of the branch's own commits (7 to 40 hex digits).
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct RevertArgs {
    commit: String,
}

/// `new_task` (#3684): the review GitHub merged, by the head it merged
/// (`merged_head`) and GitHub's merge commit (`merge_sha`), both full ids.
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct NewTaskArgs {
    merged_head: String,
    merge_sha: String,
}

/// `diff`: against the branch's base (what `/changes` answers) or its
/// upstream (what the remote's branch lacks).
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct DiffArgs {
    against: Against,
}

#[derive(Deserialize, schemars::JsonSchema, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Against {
    Base,
    Upstream,
}

/// Read strictly: `null` (left out) is `{}`.
fn args_of<T: serde::de::DeserializeOwned>(verb: GitVerb, args: &serde_json::Value) -> Result<T, Refused> {
    let v = match args {
        serde_json::Value::Null => serde_json::json!({}),
        other => other.clone(),
    };
    serde_json::from_value(v).map_err(|e| {
        Box::new(cp::err(StatusCode::BAD_REQUEST, ClientCode::BadRequest, format!("`{}` arguments: {e}", verb.word())))
    })
}

enum Asked {
    Status,
    Diff(Against),
    Fetch(FetchArgs),
    Push(PushArgs),
    MergeMain,
    Revert(String),
    NewTask(NewTaskArgs),
}

impl Asked {
    /// Read before anything is held, so a malformed call never holds the copy.
    fn of(req: &GitBody) -> Result<Asked, Refused> {
        let (verb, args) = (req.verb, &req.args);
        match verb {
            GitVerb::Status => args_of::<NoArgs>(verb, args).map(|_| Asked::Status),
            GitVerb::MergeMain => args_of::<NoArgs>(verb, args).map(|_| Asked::MergeMain),
            GitVerb::Diff => args_of::<DiffArgs>(verb, args).map(|a| Asked::Diff(a.against)),
            GitVerb::Fetch => args_of(verb, args).map(Asked::Fetch),
            GitVerb::Push => args_of(verb, args).map(Asked::Push),
            GitVerb::Revert => args_of::<RevertArgs>(verb, args).map(|a| Asked::Revert(a.commit)),
            GitVerb::NewTask => args_of(verb, args).map(Asked::NewTask),
        }
    }
}

pub(crate) async fn git_handler(
    State(state): State<ClientServerState>,
    ClientPath(name): ClientPath<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let client = match cp::authenticate(&state, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let req: GitBody = match cp::json_body(body).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    let st = state.clone();
    tokio::task::spawn_blocking(move || match git_verb(&st, &client, &name, &req) {
        Ok(reply) => Json(reply).into_response(),
        Err(r) => *r,
    })
    .await
    .unwrap_or_else(|e| cp::internal(anyhow::anyhow!("git route panicked: {e}")))
}

type Refused = cp::Refused;

fn conflict(msg: impl Into<String>) -> Refused {
    Box::new(cp::err(StatusCode::CONFLICT, ClientCode::Conflict, msg))
}

fn coded(code: ClientCode, msg: impl Into<String>) -> Refused {
    let status = match code {
        ClientCode::BadRequest | ClientCode::TokenHostRefused => StatusCode::BAD_REQUEST,
        ClientCode::NotFound => StatusCode::NOT_FOUND,
        ClientCode::PushFailed | ClientCode::FetchFailed | ClientCode::AuthFailed => StatusCode::BAD_GATEWAY,
        _ => StatusCode::CONFLICT,
    };
    Box::new(cp::err(status, code, msg))
}

fn internal(e: impl std::fmt::Display) -> Refused {
    Box::new(cp::internal(anyhow::anyhow!("{e}")))
}

fn git_verb(st: &ClientServerState, client: &cp::ApprovedClient, name: &str, req: &GitBody) -> Result<GitReply, Refused> {
    let asked = Asked::of(req)?;
    let dir = cp::owned_workspace(st, client, name)?;
    let wc = cp::work_copy_for(st, &dir).ok_or_else(|| conflict("darkmux holds no repository for this workspace"))?;
    match asked {
        Asked::Status => Ok(GitReply::Status(status(st, name, &wc, &dir))),
        Asked::Diff(against) => diff(st, name, &wc, against).map(GitReply::Diff),
        changing => held_and_changed(st, name, (&wc, &dir), req.verb, changing),
    }
}

fn held_and_changed(st: &ClientServerState, name: &str, (wc, dir): (&WorkCopy, &Path), verb: GitVerb, asked: Asked) -> Result<GitReply, Refused> {
    let _name = cp::held_in_use(st, name)?;
    let _copy = cp::take_copy(st, dir, &format!("git:{}", verb.word()))?;
    changed(st, name, wc, dir, asked)
}

fn changed(st: &ClientServerState, name: &str, wc: &WorkCopy, dir: &Path, asked: Asked) -> Result<GitReply, Refused> {
    match asked {
        Asked::Fetch(a) => fetch(st, name, wc, dir, a).map(GitReply::Fetch),
        Asked::Push(a) => push(st, name, wc, a).map(GitReply::Push),
        Asked::MergeMain => merge_main(wc).map(GitReply::MergeMain),
        Asked::Revert(commit) => revert(st, name, wc, &commit).map(GitReply::Revert),
        Asked::NewTask(a) => new_task(st, name, wc, &a).map(GitReply::NewTask),
        Asked::Status | Asked::Diff(_) => unreachable!("read-only verbs are answered without the lock"),
    }
}


fn line(wc: &WorkCopy, args: &[&str]) -> Option<String> {
    client_git::line(wc, args).filter(|l| !l.is_empty())
}

fn count(wc: &WorkCopy, range: &str) -> Option<u64> {
    line(wc, &["rev-list", "--count", range]).and_then(|n| n.parse().ok())
}

/// The merge-base with `origin/<default>`, or a template project's own first commit (`changes_base`).
fn base_of(st: &ClientServerState, name: &str, wc: &WorkCopy) -> Option<(String, String)> {
    let (default, branch) = cp::changes_base(st, wc, name).ok()?;
    let base = match default.starts_with("origin/") {
        true => line(wc, &["merge-base", "HEAD", &default])?,
        false => default,
    };
    Some((base, branch))
}

/// No network: local refs only.
pub(crate) fn status(st: &ClientServerState, name: &str, wc: &WorkCopy, dir: &Path) -> GitStatus {
    let branch = line(wc, &["branch", "--show-current"]).unwrap_or_default();
    let head = line(wc, &["rev-parse", "--verify", "--quiet", "HEAD"]);
    let origin = crate::client_workspace::origin_of(wc);
    let based = head.as_ref().and_then(|_| base_of(st, name, wc));
    let default_branch = cp::changes_base(st, wc, name).ok().map(|(_, b)| b);
    let pending = based.as_ref().and_then(|(base, _)| count(wc, &format!("{base}..HEAD"))).unwrap_or(0);
    let upstream = (!branch.is_empty())
        .then(|| line(wc, &["rev-parse", "--verify", "--quiet", &format!("refs/remotes/origin/{branch}")]))
        .flatten()
        .map(|up| GitUpstream { reference: format!("origin/{branch}"), head: up });
    let (behind, ahead) = match (&upstream, &head) {
        (Some(up), Some(_)) => line(wc, &["rev-list", "--left-right", "--count", &format!("{}...HEAD", up.head)])
            .and_then(|l| {
                let mut n = l.split_whitespace().filter_map(|x| x.parse::<u64>().ok());
                Some((n.next()?, n.next()?))
            })
            .map(|(b, a)| (Some(b), Some(a)))
            .unwrap_or((None, None)),
        _ => (None, None),
    };
    let behind_main = match (crate::client_workspace::remote_default_of(wc), &head) {
        (Some(d), Some(_)) => count(wc, &format!("HEAD..{d}")),
        _ => None,
    };
    let dirty = is_dirty(wc).unwrap_or(true);
    let busy = cp::holder_of(&st.works.lock().unwrap(), &st.holds, dir).map(|(holder, work_id)| GitBusy { holder, work_id });
    GitStatus {
        branch,
        head,
        origin,
        default_branch,
        base: based.map(|(b, _)| b),
        pending,
        upstream,
        ahead,
        behind,
        behind_main,
        dirty,
        busy,
    }
}


/// git may repeat a URL or a prompt.
pub(crate) fn scrub(text: &str, token: Option<&GitToken>) -> String {
    match token {
        Some(t) if !t.0.is_empty() => text.replace(&t.0, "<token>"),
        _ => text.to_string(),
    }
}

fn network_failure(what: &str) -> ClientCode {
    if what == "pushed" { ClientCode::PushFailed } else { ClientCode::FetchFailed }
}

/// With a token: only `github.com`, through askpass, no helper; without: the operator's own helpers and ssh.
fn net_plan(wc: &WorkCopy, what: &str, token: Option<&GitToken>, remote: &str, to_url: bool) -> Result<(Vec<String>, bool), Refused> {
    use crate::client_workspace as ws;
    match token {
        Some(_) if !remote.starts_with("github.com/") => Err(coded(
            ClientCode::TokenHostRefused,
            format!("not {what}: {remote} is not on github.com, and darkmux hands a token only to GitHub"),
        )),
        Some(_) => Ok((ws::token_network_config(), true)),
        None => ws::operator_network_config(wc)
            .map(|net| (net, to_url))
            .map_err(|e| coded(network_failure(what), format!("not {what}: {e}"))),
    }
}

/// Refused before git runs when the repository's own config sets a network key no override switches off.
fn net_git(
    st: &ClientServerState,
    wc: &WorkCopy,
    what: &str,
    token: Option<&GitToken>,
    (remote, to_url): (&str, bool),
    args: &[&str],
) -> Result<crate::client_workspace::NetOutput, Refused> {
    use crate::client_workspace as ws;
    let refused = ws::refused_keys_of(wc);
    if !refused.is_empty() {
        return Err(coded(ClientCode::NetworkKeyInRepoConfig, ws::refused_keys_words(what, &refused)));
    }
    let (net, use_url) = net_plan(wc, what, token, remote, to_url)?;
    let url = format!("https://{remote}.git");
    let target = if use_url { url.as_str() } else { "origin" };
    let mut full: Vec<std::ffi::OsString> = vec![format!("--git-dir={}", wc.git_dir.display()).into()];
    full.extend(args.iter().map(|a| if *a == TARGET { target.into() } else { (*a).into() }));
    let full: Vec<&std::ffi::OsStr> = full.iter().map(|a| a.as_os_str()).collect();
    let extra_owned = st.git_net.extra();
    let extra: Vec<&str> = extra_owned.iter().map(String::as_str).collect();
    let askpass = st.git_net.askpass.clone();
    // git's messages in English, so an authentication failure is told apart ([`auth_failed`]).
    let mut env: Vec<(&str, &std::ffi::OsStr)> = vec![("LC_ALL", "C".as_ref())];
    if let Some(t) = token {
        env.extend([("GIT_ASKPASS", askpass.as_os_str()), (ASKPASS_ENV, "1".as_ref()), (TOKEN_ENV, t.0.as_ref())]);
    }
    ws::git_network(&net, &extra, &full, &env, NET_TIMEOUT).map_err(|e| coded(network_failure(what), format!("not {what}: {}", scrub(&e, token))))
}

/// Room for a ruleset's reason and its link, not for a log. Why: #3719.
const MAX_TOLD: usize = 1500;

const TARGET: &str = "\u{0}target";

/// The remote refused the credential: the app renews its sign-in and tries once more. Why: #3681.
fn auth_failed(out: &crate::client_workspace::NetOutput) -> bool {
    let err = out.stderr.to_ascii_lowercase();
    ["authentication failed", "could not read username", "could not read password", "invalid username or password",
     "the requested url returned error: 401", "the requested url returned error: 403", "terminal prompts disabled"]
        .iter()
        .any(|m| err.contains(m))
}

fn why(out: &crate::client_workspace::NetOutput, token: Option<&GitToken>) -> String {
    let lines: Vec<&str> = out.stderr.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let said = format!("git exited with {}", out.status);
    told(&std::iter::once(said.as_str()).chain(lines).collect::<Vec<_>>().join("; "), token)
}

/// Text git or the remote wrote, safe to show: one bounded line, with no control character and no credential. Why: #3719.
fn told(text: &str, token: Option<&GitToken>) -> String {
    let shown = darkmux_types::url_authority::redact_urls_in(&scrub(&darkmux_platform::display_safe(text), token));
    darkmux_fleet::truncate_chars(&shown, MAX_TOLD)
}

fn net_ok(
    st: &ClientServerState,
    wc: &WorkCopy,
    (what, code): (&str, ClientCode),
    token: Option<&GitToken>,
    remote: (&str, bool),
    args: &[&str],
) -> Result<crate::client_workspace::NetOutput, Refused> {
    let out = net_git(st, wc, what, token, remote, args)?;
    match out.status.success() {
        true => Ok(out),
        false if auth_failed(&out) => Err(coded(ClientCode::AuthFailed, format!("not {what}: GitHub refused the sign-in ({})", why(&out, token)))),
        false => Err(coded(code, format!("not {what}: {}", why(&out, token)))),
    }
}

fn fetch(st: &ClientServerState, name: &str, wc: &WorkCopy, dir: &Path, args: FetchArgs) -> Result<GitStatus, Refused> {
    let origin = crate::client_workspace::origin_of(wc)
        .ok_or_else(|| coded(ClientCode::NoOrigin, "this project has no remote yet: push it first"))?;
    let args_list = ["fetch", "--quiet", "--no-recurse-submodules", TARGET, "+refs/heads/*:refs/remotes/origin/*"];
    // Read before the fetch, which prunes when the owner's git config says so.
    let sent = sent_now(wc);
    net_ok(st, wc, ("fetched", ClientCode::FetchFailed), args.token.as_ref(), (&origin, false), &args_list)?;
    note_remote(&(st.worktrees_base)().map_err(internal)?, name, wc, sent);
    // The only hold on the copy is this verb's own, which ends with the reply. Why: #3721.
    Ok(GitStatus { busy: None, ..status(st, name, wc, dir) })
}

fn sent_head(wc: &WorkCopy, branch: &str) -> Option<String> {
    line(wc, &["rev-parse", "--verify", "--quiet", &format!("refs/remotes/origin/{branch}")])
}

fn sent_now(wc: &WorkCopy) -> Option<(String, String)> {
    let branch = line(wc, &["branch", "--show-current"])?;
    let head = sent_head(wc, &branch)?;
    Some((branch, head))
}

/// Pushed again, a branch the remote had dropped is there once more.
pub(crate) fn note_push(base: &Path, name: &str, branch: &str, head: &str) {
    use crate::client_workspace as ws;
    ws::record_sent(base, name, branch, head);
    let (at, gone) = (format!("{head} {branch}"), ws::gone_of(base, name));
    ws::record_gone(base, name, &gone.into_iter().filter(|g| *g != at).collect::<Vec<_>>());
}

/// The tracking ref of a branch the remote no longer has stays, looking current, so it is noted beside the workspace.
/// Why: #3720.
pub(crate) fn note_remote(base: &Path, name: &str, wc: &WorkCopy, sent: Option<(String, String)>) {
    use crate::client_workspace as ws;
    if let Some((branch, head)) = sent {
        ws::record_sent(base, name, &branch, &sent_head(wc, &branch).unwrap_or(head));
    }
    let fetched = std::fs::read_to_string(wc.git_dir.join("FETCH_HEAD")).unwrap_or_default();
    let there = branches_in(&fetched);
    let is_gone = |at: &String| at.split_once(' ').is_some_and(|(_, branch)| !there.contains(branch));
    // Nothing listed says nothing.
    if !there.is_empty() {
        ws::record_gone(base, name, &ws::tracked_refs(wc).into_iter().filter(is_gone).collect::<Vec<_>>());
    }
}

/// From git's `FETCH_HEAD`, one `<id>\t[not-for-merge]\tbranch '<name>' of <url>` for every branch the remote has.
fn branches_in(fetched: &str) -> std::collections::HashSet<&str> {
    fetched.lines().filter_map(|l| Some(l.split_once("\tbranch '")?.1.split_once("' of ")?.0)).collect()
}

fn repo_named(repo: &str) -> Option<String> {
    let url = match repo.contains("://") || repo.starts_with("git@") {
        true => repo.to_string(),
        false => format!("https://github.com/{repo}"),
    };
    crate::client_workspace::normalize_repo_url(&url)
}

/// `repo`, when sent, must name the work copy's own remote; a template project with no remote yet pushes to `repo`.
fn push_remote(st: &ClientServerState, name: &str, wc: &WorkCopy, repo: Option<&str>) -> Result<(String, bool), Refused> {
    let asked = repo
        .map(|r| repo_named(r).ok_or_else(|| coded(ClientCode::BadRequest, format!("{r:?} is not a repository (owner/name)"))))
        .transpose()?;
    match (crate::client_workspace::origin_of(wc), asked) {
        (Some(o), Some(a)) if o != a => Err(coded(ClientCode::BadRequest, format!("this work copy's remote is {o}, not {a}"))),
        (Some(o), _) => Ok((o, false)),
        (None, Some(a)) if is_template_project(st, name)? => Ok((a, true)),
        (None, Some(_)) => Err(coded(ClientCode::NoOrigin, "this work copy has no remote, and it is no project darkmux made from a template")),
        (None, None) => Err(coded(ClientCode::NoOrigin, "this project has no remote yet: send `repo`, an empty repository to push it to")),
    }
}

fn is_template_project(st: &ClientServerState, name: &str) -> Result<bool, Refused> {
    let base = (st.worktrees_base)().map_err(internal)?;
    Ok(crate::client_workspace::template_commit_of(&base, name).is_some())
}

/// A template project shares no history, so its first push goes only into a repository with no branches or tags.
fn check_empty_remote(st: &ClientServerState, wc: &WorkCopy, token: Option<&GitToken>, remote: &str) -> Result<(), Refused> {
    let out = net_ok(st, wc, ("pushed", ClientCode::PushFailed), token, (remote, true), &["ls-remote", TARGET])?;
    match out.stdout.trim().is_empty() {
        true => Ok(()),
        false => Err(coded(
            ClientCode::RemoteNotEmpty,
            format!("not pushed: {remote} already has branches, and a new project goes only into an empty repository"),
        )),
    }
}

/// What `git push --porcelain` says of the one ref it sent. Why: #3719.
#[derive(Debug, PartialEq, Eq)]
enum PushedRef<'a> {
    /// git found commits on the remote's branch that this copy lacks.
    Moved,
    /// The remote took the push and declined it, in its own words: a ruleset, a hook, a secret scan.
    Declined(&'a str),
    /// It never got that far, or git gave a reason of its own.
    Other,
}

/// From git's own words only, which it never translates here: `!<TAB><from>:<to><TAB><summary>`. What a remote says
/// comes after `[remote rejected]`, so it cannot pass for git's.
fn pushed_ref(stdout: &str) -> PushedRef<'_> {
    let summary = stdout.lines().find_map(|l| l.strip_prefix("!\t")?.split_once('\t').map(|(_, s)| s.trim_end())).unwrap_or_default();
    match summary {
        "[rejected] (fetch first)" | "[rejected] (non-fast-forward)" => PushedRef::Moved,
        _ => match summary.strip_prefix("[remote rejected]") {
            Some(reason) => {
                let reason = reason.trim();
                PushedRef::Declined(reason.strip_prefix('(').and_then(|r| r.strip_suffix(')')).unwrap_or(reason))
            }
            None => PushedRef::Other,
        },
    }
}

/// Another push landed first: the remote found the branch elsewhere than this push did. GitHub says so as the reason;
/// git's own server says `failed to update ref`, and why beside it. Why: #3719.
fn lost_a_race(reason: &str, stderr: &str) -> bool {
    let moved = |said: &str| {
        said.strip_prefix("cannot lock ref '").and_then(|rest| rest.split_once("': ")).is_some_and(|(_, how)| {
            how.trim_end() == "reference already exists" || (how.starts_with("is at ") && how.contains(" but expected "))
        })
    };
    let beside = || stderr.split(['\n', '\r']).filter_map(|l| l.strip_prefix("remote: error: ")).any(moved);
    moved(reason) || (reason == "failed to update ref" && beside())
}

/// The remote's reason, then the lines it sent with it (`remote: ...`), where GitHub names the rule.
fn declined_words(reason: &str, stderr: &str) -> String {
    let lines = stderr.split(['\n', '\r']).filter_map(|l| l.strip_prefix("remote:")).map(str::trim);
    let lines = lines.filter(|l| !l.is_empty() && !l.starts_with("Resolving deltas"));
    std::iter::once(reason).filter(|r| !r.is_empty()).chain(lines).collect::<Vec<_>>().join("; ")
}

fn push_refusal(out: &crate::client_workspace::NetOutput, token: Option<&GitToken>, branch: &str, remote: &str) -> Refused {
    let moved = || {
        coded(
            ClientCode::RemoteMoved,
            format!(
                "not pushed: {branch} on {remote} has commits this work copy doesn't. Once its review is merged, fetch \
                 and new_task carry this copy's own changes on; before that, they are joined by hand with git"
            ),
        )
    };
    match pushed_ref(&out.stdout) {
        PushedRef::Moved => moved(),
        PushedRef::Declined(reason) if lost_a_race(reason, &out.stderr) => moved(),
        PushedRef::Declined(reason) => {
            coded(ClientCode::PushFailed, format!("not pushed: {remote} declined it: {}", told(&declined_words(reason, &out.stderr), token)))
        }
        PushedRef::Other if auth_failed(out) => {
            coded(ClientCode::AuthFailed, format!("not pushed: GitHub refused the sign-in ({})", why(out, token)))
        }
        PushedRef::Other => coded(ClientCode::PushFailed, format!("not pushed: {}", why(out, token))),
    }
}

/// A push to a URL does not move the remote-tracking ref, so it is set here for `status` on every device.
fn record_push(wc: &WorkCopy, branch: &str, head: &str, remote: &str, first: bool) -> Result<(), Refused> {
    if first {
        client_git::quiet(wc, &["remote", "add", "origin", &format!("https://{remote}.git")])
            .map_err(|e| internal(format!("pushed, but adding the remote failed: {e}")))?;
    }
    let tracking = format!("refs/remotes/origin/{branch}");
    client_git::quiet(wc, &["update-ref", &tracking, head]).map_err(|e| internal(format!("pushed, but recording it failed: {e}")))?;
    if first {
        let _ = client_git::quiet(wc, &["symbolic-ref", "refs/remotes/origin/HEAD", &tracking]);
    }
    Ok(())
}

fn push_head(wc: &WorkCopy) -> Result<(String, String), Refused> {
    let branch = line(wc, &["branch", "--show-current"]).ok_or_else(|| conflict("the work copy isn't on a branch"))?;
    let head = line(wc, &["rev-parse", "--verify", "--quiet", "HEAD"]).ok_or_else(|| conflict("there is nothing to push yet"))?;
    Ok((branch, head))
}

/// Any push but a template's first goes only from a branch of the work copy's own.
fn check_push(st: &ClientServerState, name: &str, wc: &WorkCopy, token: Option<&GitToken>, (remote, first): (&str, bool), branch: &str) -> Result<(), Refused> {
    match first {
        true => check_empty_remote(st, wc, token, remote),
        false => cp::own_branch(name, branch, &cp::changes_base(st, wc, name)?.0),
    }
}

fn push(st: &ClientServerState, name: &str, wc: &WorkCopy, args: PushArgs) -> Result<GitPushed, Refused> {
    let token = args.token.as_ref();
    let (branch, head) = push_head(wc)?;
    let (remote, first) = push_remote(st, name, wc, args.repo.as_deref())?;
    check_push(st, name, wc, token, (&remote, first), &branch)?;
    let refspec = format!("HEAD:refs/heads/{branch}");
    let out = net_git(st, wc, "pushed", token, (&remote, first), &["push", "--porcelain", TARGET, &refspec])?;
    if !out.status.success() {
        return Err(push_refusal(&out, token, &branch, &remote));
    }
    record_push(wc, &branch, &head, &remote, first)?;
    let base = (st.worktrees_base)().map_err(internal)?;
    note_push(&base, name, &branch, &head);
    Ok(GitPushed { branch, head, remote, added_origin: first })
}


/// Whether tracked files have uncommitted changes; `Err` when git cannot say, never "clean". Why: #3718.
fn is_dirty(wc: &WorkCopy) -> Result<bool, String> {
    client_git::run_or_why(wc, None, &["status", "--porcelain", "--untracked-files=no"]).map(|o| !o.stdout.is_empty())
}

fn check_clean(wc: &WorkCopy, so: &str) -> Result<(), Refused> {
    match is_dirty(wc) {
        Ok(false) => Ok(()),
        Ok(true) => Err(coded(ClientCode::Dirty, format!("the work copy has uncommitted changes, so {so}"))),
        Err(e) => Err(conflict(format!("couldn't read whether the work copy has uncommitted changes, so {so}: {e}"))),
    }
}

/// Refused for a copy with no remote, no fetched main, no branch, or uncommitted changes.
fn mergeable_main(wc: &WorkCopy) -> Result<(String, String), Refused> {
    if crate::client_workspace::origin_of(wc).is_none() {
        return Err(coded(ClientCode::NoOrigin, "this project has no remote, so there is no main version to bring in"));
    }
    let main = crate::client_workspace::remote_default_of(wc)
        .ok_or_else(|| coded(ClientCode::NoUpstream, "the remote's main branch hasn't been fetched yet: fetch first"))?;
    line(wc, &["branch", "--show-current"]).ok_or_else(|| conflict("the work copy isn't on a branch"))?;
    check_clean(wc, "nothing was brought in")?;
    let tip = line(wc, &["rev-parse", &main]).ok_or_else(|| conflict(format!("couldn't read {main}")))?;
    Ok((main, tip))
}

/// Aborted, so the tree is as it was; refused naming the conflicting files.
fn merge_refusal(wc: &WorkCopy, main: &str, e: &str) -> Refused {
    let paths = conflicted(wc);
    let _ = client_git::quiet(wc, &["merge", "--abort"]);
    if paths.is_empty() {
        return conflict(format!("couldn't bring in {main}: {e}"));
    }
    Box::new(cp::err_with(
        StatusCode::CONFLICT,
        ClientError {
            error: format!("bringing in {main} conflicts in {} file(s), so nothing changed", paths.len()),
            code: ClientCode::MergeConflict,
            holder: None,
            work_id: None,
            paths: Some(paths),
        },
    ))
}

fn merge_main(wc: &WorkCopy) -> Result<GitMerged, Refused> {
    let (main, tip) = mergeable_main(wc)?;
    let before = line(wc, &["rev-parse", "HEAD"]).ok_or_else(|| conflict("the work copy has no commits"))?;
    if client_git::run(wc, None, &["merge-base", "--is-ancestor", &tip, "HEAD"]).is_some() {
        return Ok(GitMerged { head: before, up_to_date: true, fast_forward: false });
    }
    cp::ensure_identity(wc).map_err(internal)?;
    client_git::run_or_why(wc, None, &["merge", "--no-edit", &main]).map_err(|e| merge_refusal(wc, &main, &e))?;
    let head = line(wc, &["rev-parse", "HEAD"]).unwrap_or_default();
    Ok(GitMerged { fast_forward: head == tip, head, up_to_date: false })
}


fn valid_commit(c: &str) -> bool {
    (7..=40).contains(&c.len()) && c.chars().all(|ch| ch.is_ascii_digit() || ('a'..='f').contains(&ch))
}

/// The commit `message` undoes, as git words it. A squash or a person may quote that line under another subject.
/// Why: #3721.
fn undone_in(message: &str) -> Option<String> {
    let subject = message.trim_start();
    if !subject.starts_with("Revert \"") && !subject.starts_with("Reapply \"") {
        return None;
    }
    message.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("This reverts commit ")?;
        let id: String = rest.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
        (id.len() >= 7).then_some(id)
    })
}

fn reverts_in(wc: &WorkCopy, range: &str) -> Vec<(String, String)> {
    let Some(log) = client_git::run(wc, None, &["log", "--format=%H%x1f%B%x1e", range]) else { return Vec::new() };
    String::from_utf8_lossy(&log.stdout)
        .split('\u{1e}')
        .filter_map(|rec| {
            let (sha, body) = rec.trim_start().split_once('\u{1f}')?;
            Some((sha.trim().to_string(), undone_in(body)?))
        })
        .collect()
}

/// Only this branch's own non-merge commits (first-parent, since it left the main version).
fn own_commit(st: &ClientServerState, name: &str, wc: &WorkCopy, commit: &str) -> Result<String, Refused> {
    if !valid_commit(commit) {
        return Err(coded(ClientCode::BadRequest, format!("{commit:?} is not a commit id")));
    }
    let full = line(wc, &["rev-parse", "--verify", "--quiet", &format!("{commit}^{{commit}}")])
        .ok_or_else(|| coded(ClientCode::NotFound, format!("no commit {commit} in this work copy")))?;
    let (base, _) = base_of(st, name, wc).ok_or_else(|| conflict("couldn't find where this branch left the main version"))?;
    let own = line(wc, &["rev-list", "--first-parent", &format!("{base}..HEAD")]).unwrap_or_default();
    if !own.lines().any(|l| l == full) {
        return Err(conflict(format!("commit {commit} isn't one of this branch's own changes")));
    }
    let parents = line(wc, &["rev-list", "--parents", "-n", "1", &full]).unwrap_or_default();
    match parents.split_whitespace().count() {
        2 => Ok(full),
        _ => Err(conflict(format!("commit {commit} merged other work in, so it can't be undone here"))),
    }
}

fn names(id: &str, sha: &str) -> bool {
    sha.starts_with(id) || id.starts_with(sha)
}

/// The undos after `full`, and which of them still stand: an undo that was itself undone does not. Why: #3721.
struct Undos {
    reverts: Vec<(String, String)>,
    undone: Vec<String>,
}

impl Undos {
    fn since(wc: &WorkCopy, full: &str) -> Self {
        let reverts = reverts_in(wc, &format!("{full}..HEAD"));
        let mut undone: Vec<String> = Vec::new();
        // Newest first, so whether an undo stands is known before what it undid is read.
        for (revert, of) in &reverts {
            if !undone.iter().any(|x| names(x, revert)) {
                undone.push(of.clone());
            }
        }
        Self { reverts, undone }
    }

    fn undid(&self, sha: &str) -> bool {
        self.undone.iter().any(|x| names(x, sha))
    }

    /// An undo, or a change one undid: together they leave the files as they were.
    fn settled(&self, sha: &str) -> bool {
        self.undid(sha) || self.reverts.iter().any(|(r, _)| r == sha)
    }
}

/// The first later commit that changed `files` and still counts.
pub(crate) fn changed_later(wc: &WorkCopy, full: &str, files: &[String]) -> Option<String> {
    if files.is_empty() {
        return None;
    }
    let (undos, later) = (Undos::since(wc, full), format!("{full}..HEAD"));
    let mut log = vec!["--literal-pathspecs", "log", "--format=%H", later.as_str(), "--"];
    log.extend(files.iter().map(String::as_str));
    line(wc, &log)?.lines().rfind(|sha| !undos.settled(sha)).map(str::to_string)
}

fn check_undoable(wc: &WorkCopy, full: &str, files: &[String]) -> Result<(), Refused> {
    if Undos::since(wc, full).undid(full) {
        return Err(conflict("already undone"));
    }
    match changed_later(wc, full, files) {
        Some(by) => Err(conflict(format!("commit {} changed the same files later; undo that first", &by[..by.len().min(7)]))),
        None => Ok(()),
    }
}

fn revert(st: &ClientServerState, name: &str, wc: &WorkCopy, commit: &str) -> Result<GitReverted, Refused> {
    let full = own_commit(st, name, wc, commit)?;
    let files: Vec<String> = line(wc, &["diff-tree", "--no-commit-id", "--name-only", "--no-renames", "-r", &full])
        .map(|l| l.lines().map(str::to_string).collect())
        .unwrap_or_default();
    check_undoable(wc, &full, &files)?;
    cp::ensure_identity(wc).map_err(internal)?;
    let revert = revert_commit(st, wc, &full)?;
    Ok(GitReverted { commit: full, revert, files })
}


/// The new commit's id. On a conflict everything is as it was.
pub(crate) fn revert_commit(st: &ClientServerState, wc: &WorkCopy, full: &str) -> Result<String, Refused> {
    if let Err(e) = client_git::run_or_why(wc, None, &["revert", "--no-edit", full]) {
        let why = match conflicted(wc) {
            files if files.is_empty() => e,
            files => format!("it conflicts with later changes in {}, so nothing changed", files.join(", ")),
        };
        let _ = client_git::quiet(wc, &["revert", "--abort"]);
        return Err(conflict(format!("couldn't undo it: {why}")));
    }
    let revert = line(wc, &["rev-parse", "HEAD"]).unwrap_or_default();
    note_reverted(st, wc, full, &revert);
    Ok(revert)
}

fn conflicted(wc: &WorkCopy) -> Vec<String> {
    line(wc, &["diff", "--name-only", "--diff-filter=U"]).map(|l| l.lines().map(str::to_string).collect()).unwrap_or_default()
}

/// `revert` just undid `full`, which puts back what `full` had undone, and so on: each run reads as its turn leaves it.
/// Why: #3721.
fn note_reverted(st: &ClientServerState, wc: &WorkCopy, full: &str, revert: &str) {
    let mut chain = vec![revert.to_string()];
    chain.extend(undone_in_turn(wc, full));
    for e in st.works.lock().unwrap().values_mut().filter(|e| is_of(e, wc)) {
        if let Some(at) = chain.iter().position(|c| e.commit.as_ref() == Some(c)) {
            e.decided = (at % 2 == 1).then(|| format!("undone by {}", chain[at - 1]));
        }
    }
}

/// `full`, the commit it undid, the one that undid, and so on.
fn undone_in_turn(wc: &WorkCopy, full: &str) -> Vec<String> {
    let of = |at: &String| {
        let id = undone_in(&line(wc, &["log", "-1", "--format=%B", at])?)?;
        line(wc, &["rev-parse", "--verify", "--quiet", &format!("{id}^{{commit}}")])
    };
    std::iter::successors(Some(full.to_string()), of).collect()
}

fn is_of(e: &cp::WorkEntry, wc: &WorkCopy) -> bool {
    e.git.as_ref().is_some_and(|g| g.git_dir == wc.git_dir)
}

fn full_id(c: &str) -> bool {
    c.len() == 40 && valid_commit(c)
}

fn is_ancestor(wc: &WorkCopy, commit: &str, of: &str) -> bool {
    client_git::run(wc, None, &["merge-base", "--is-ancestor", commit, of]).is_some()
}

fn is_here(wc: &WorkCopy, commit: &str) -> bool {
    line(wc, &["rev-parse", "--verify", "--quiet", &format!("{commit}^{{commit}}")]).is_some()
}

/// The branch the work copy is on, as the remote last had it.
struct Task {
    branch: String,
    /// `None` when it was never sent.
    sent: Option<String>,
    /// The last fetch no longer found it on the remote, or a prune took its tracking ref.
    gone: bool,
}

fn task_of(st: &ClientServerState, name: &str, wc: &WorkCopy) -> Result<Option<Task>, Refused> {
    let Some(branch) = line(wc, &["branch", "--show-current"]) else { return Ok(None) };
    let base = (st.worktrees_base)().map_err(internal)?;
    let (tracked, recorded) = (sent_head(wc, &branch), crate::client_workspace::sent_of(&base, name, &branch));
    let gone = match &tracked {
        Some(at) => crate::client_workspace::gone_of(&base, name).contains(&format!("{at} {branch}")),
        None => recorded.is_some(),
    };
    Ok(Some(Task { branch, sent: tracked.or(recorded), gone }))
}

/// Which task the branch holds, for the review `new_task` names. Why: #3720.
#[derive(Debug, PartialEq, Eq)]
enum Standing {
    Merged,
    /// It starts from a main that holds the merge.
    MovedOn,
    Unclear,
}

fn standing(wc: &WorkCopy, task: &Task, a: &NewTaskArgs, main: &str) -> Standing {
    let sent = task.sent.as_deref();
    // In the remote's branch alone when it went on there, after the merge too. Why: #3720.
    let holds_it = is_ancestor(wc, &a.merged_head, "HEAD") || sent.is_some_and(|s| is_ancestor(wc, &a.merged_head, s));
    if sent == Some(a.merged_head.as_str()) || (holds_it && !is_ancestor(wc, &a.merged_head, main)) {
        return Standing::Merged;
    }
    if is_ancestor(wc, &a.merge_sha, sent.unwrap_or("HEAD")) {
        return Standing::MovedOn;
    }
    match holds_it || task.gone {
        true => Standing::Merged,
        false => Standing::Unclear,
    }
}

fn unclear(task: &Task, merged_head: &str) -> Refused {
    let short = |id: &str| id.chars().take(7).collect::<String>();
    conflict(format!(
        "not moved: {} (last seen on the remote at {}) isn't known here to be the branch merged as {}; fetch, then ask \
         again. If it is another task's branch, it stays as it is",
        task.branch,
        short(task.sent.as_deref().unwrap_or_default()),
        short(merged_head)
    ))
}

/// Else the app fetches first (`stale_main`), so a task never starts from the main before the merge.
fn merged_main(wc: &WorkCopy, merge_sha: &str) -> Result<String, Refused> {
    let main = crate::client_workspace::remote_default_of(wc)
        .ok_or_else(|| coded(ClientCode::NoOrigin, "this project has no remote main version to start from"))?;
    match is_ancestor(wc, merge_sha, &main) {
        true => Ok(main),
        false => Err(coded(ClientCode::StaleMain, "the project's main version here doesn't have the merge yet: fetch first")),
    }
}

fn back_to(wc: &WorkCopy, old: &str, new: &str) {
    let _ = client_git::quiet(wc, &["cherry-pick", "--abort"]);
    let _ = client_git::quiet(wc, &["switch", "--quiet", "--discard-changes", old]);
    let _ = client_git::quiet(wc, &["branch", "-D", new]);
}

/// `moved: false` only when there is nothing to do: the branch starts from the merge already (a second device asks), or
/// was never sent. Why: #3684, #3720.
fn new_task(st: &ClientServerState, name: &str, wc: &WorkCopy, a: &NewTaskArgs) -> Result<GitNewTask, Refused> {
    check_new_task_args(a)?;
    let Some(task) = task_of(st, name, wc)?.filter(|t| t.sent.is_some() || is_ancestor(wc, &a.merged_head, "HEAD")) else {
        return Ok(not_moved(wc));
    };
    let main = merged_main(wc, &a.merge_sha)?;
    match standing(wc, &task, a, &main) {
        Standing::Merged => move_on(st, name, wc, a, (&task, &main)),
        Standing::MovedOn => Ok(not_moved(wc)),
        Standing::Unclear => Err(unclear(&task, &a.merged_head)),
    }
}

fn not_moved(wc: &WorkCopy) -> GitNewTask {
    GitNewTask { moved: false, branch: line(wc, &["branch", "--show-current"]).unwrap_or_default(), head: line(wc, &["rev-parse", "HEAD"]), carried: 0 }
}

fn move_on(st: &ClientServerState, name: &str, wc: &WorkCopy, a: &NewTaskArgs, (task, main): (&Task, &str)) -> Result<GitNewTask, Refused> {
    check_clean(wc, "it wasn't moved")?;
    let (later, all) = to_carry(wc, &a.merged_head, main)?;
    let left = line(wc, &["rev-parse", "HEAD"]).filter(|_| all && was_reviewed(wc, task, &a.merged_head));
    let new = start_next(st, name, wc, main)?;
    let copies = carry(wc, &later, &task.branch, &new)?;
    note_carried(&mut st.works.lock().unwrap(), wc, (&new, &copies));
    let carried = copies.len() as u64;
    // An empty pick is no proof that main holds the change: a merge driver can empty one too. Why: #3718.
    note_left(st, name, left.filter(|_| carried == later.len() as u64))?;
    Ok(GitNewTask { moved: true, branch: new, head: line(wc, &["rev-parse", "HEAD"]), carried })
}

/// Switches to a new branch from `main`; its name.
fn start_next(st: &ClientServerState, name: &str, wc: &WorkCopy, main: &str) -> Result<String, Refused> {
    cp::ensure_identity(wc).map_err(internal)?;
    let new = next_branch(st, name)?;
    client_git::quiet(wc, &["switch", "--quiet", "--no-track", "-c", &new, main]).map_err(|e| conflict(format!("couldn't start the next task: {e}")))?;
    Ok(new)
}

fn note_left(st: &ClientServerState, name: &str, tip: Option<String>) -> Result<(), Refused> {
    let Some(tip) = tip else { return Ok(()) };
    crate::client_workspace::record_left(&(st.worktrees_base)().map_err(internal)?, name, &tip);
    Ok(())
}

/// Whether every commit [`to_carry`] left out for being in the review was on the remote.
fn was_reviewed(wc: &WorkCopy, task: &Task, merged_head: &str) -> bool {
    !is_here(wc, merged_head) || task.sent.as_deref().is_some_and(|sent| is_ancestor(wc, merged_head, sent))
}

fn check_new_task_args(a: &NewTaskArgs) -> Result<(), Refused> {
    if !full_id(&a.merged_head) || !full_id(&a.merge_sha) {
        return Err(coded(ClientCode::BadRequest, "`merged_head` and `merge_sha` must be full commit ids"));
    }
    Ok(())
}

/// The branch's own commits, oldest first, neither in the review nor in main; and whether those are all of them. Only
/// equal files prove there is nothing to carry: a merge that would change nothing also hides an undo. Why: #3718.
fn to_carry(wc: &WorkCopy, merged: &str, main: &str) -> Result<(Vec<String>, bool), Refused> {
    let (merges, own) = (own_commits(wc, "--merges", merged, main)?, own_commits(wc, "--no-merges", merged, main)?);
    if same_files(wc, main) || (merges.is_empty() && same_files(wc, merged)) {
        return Ok((Vec::new(), own.is_empty()));
    }
    merges.iter().try_for_each(|m| check_only_joins(wc, m))?;
    Ok((own, true))
}

fn same_files(wc: &WorkCopy, there: &str) -> bool {
    client_git::run(wc, None, &["diff", "--quiet", there, "HEAD"]).is_some()
}

/// A review's head that never came here leaves main alone to say what is merged.
fn own_commits(wc: &WorkCopy, which: &str, merged: &str, main: &str) -> Result<Vec<String>, Refused> {
    let (not_main, not_merged) = (format!("^{main}"), format!("^{merged}"));
    let mut args = vec!["rev-list", "--topo-order", "--reverse", which, "HEAD", &not_main];
    args.extend(is_here(wc, merged).then_some(not_merged.as_str()));
    let out = client_git::run_or_why(wc, None, &args).map_err(|e| conflict(format!("couldn't read the changes made after the merge: {e}")))?;
    Ok(String::from_utf8_lossy(&out.stdout).lines().map(str::to_string).collect())
}

/// A merge is not carried, so one that is more than git's own join of its two sides would be lost. Why: #3718.
fn check_only_joins(wc: &WorkCopy, merge: &str) -> Result<(), Refused> {
    let short = &merge[..merge.len().min(7)];
    match only_joins(wc, merge) {
        Ok(true) => Ok(()),
        Ok(false) => Err(conflict(format!(
            "not moved: merge {short} holds changes of its own, which would be lost; push this branch and merge it first"
        ))),
        Err(e) => Err(conflict(format!(
            "not moved: couldn't check that merge {short} holds no changes of its own, which would be lost: {e}"
        ))),
    }
}

/// A join git cannot make alone (it exits 1) was settled by hand.
fn only_joins(wc: &WorkCopy, merge: &str) -> Result<bool, String> {
    let sides = line(wc, &["rev-list", "--parents", "-n", "1", merge]).unwrap_or_default();
    let [_, ours, theirs] = sides.split_whitespace().collect::<Vec<_>>()[..] else {
        return Err("it joins more than two branches".to_string());
    };
    let joined = client_git::command(wc, None, &["merge-tree", "--write-tree", ours, theirs]).output();
    let joined = joined.map_err(|e| format!("running git: {e}"))?;
    match joined.status.code() {
        Some(0) => Ok(line(wc, &["rev-parse", &format!("{merge}^{{tree}}")]).as_deref() == Some(String::from_utf8_lossy(&joined.stdout).trim())),
        Some(1) => Ok(false),
        _ => Err(format!("{} (it needs git 2.38 or newer)", String::from_utf8_lossy(&joined.stderr).lines().next().unwrap_or("git failed"))),
    }
}

fn next_branch(st: &ClientServerState, name: &str) -> Result<String, Refused> {
    let base = (st.worktrees_base)().map_err(internal)?;
    cp::new_bot_branch(&cp::bot_slug(crate::client_workspace::bot_of(&base, name).as_deref()))
}

/// A run's commit, and the undo of one, is its carried copy from then on. Why: #3721.
fn note_carried(works: &mut HashMap<String, cp::WorkEntry>, wc: &WorkCopy, (branch, copies): (&str, &[(String, String)])) {
    for e in works.values_mut().filter(|e| is_of(e, wc)) {
        for (old, copy) in copies {
            if e.commit.as_ref() == Some(old) {
                (e.commit, e.branch) = (Some(copy.clone()), Some(branch.to_string()));
            }
            if undone_by(e) == Some(old) {
                e.decided = Some(format!("undone by {copy}"));
            }
        }
    }
}

fn undone_by(e: &cp::WorkEntry) -> Option<&str> {
    e.decided.as_deref()?.strip_prefix("undone by ")
}

/// Each commit that landed, with its copy's id. On the first that does not apply, everything is put back ([`back_to`]).
fn carry(wc: &WorkCopy, later: &[String], old: &str, new: &str) -> Result<Vec<(String, String)>, Refused> {
    let mut landed = Vec::new();
    for commit in later {
        match pick(wc, commit, &landed) {
            Ok(true) => landed.extend(line(wc, &["rev-parse", "HEAD"]).map(|copy| (commit.clone(), copy))),
            Ok(false) => {}
            Err(e) => {
                let paths = conflicted(wc);
                back_to(wc, old, new);
                return Err(carry_refusal(e, paths));
            }
        }
    }
    Ok(landed)
}

/// A carried undo still names the commit it undid on the old branch; from now on, that one's copy. Why: #3721.
fn name_the_copy(wc: &WorkCopy, landed: &[(String, String)]) -> Result<(), String> {
    let message = line(wc, &["log", "-1", "--format=%B"]).unwrap_or_default();
    let Some(id) = undone_in(&message) else { return Ok(()) };
    let Some((_, copy)) = landed.iter().find(|(old, _)| names(&id, old)) else { return Ok(()) };
    let message = message.replace(&id, copy);
    client_git::quiet(wc, &["commit", "--amend", "--quiet", "--no-verify", "--allow-empty", "--cleanup=verbatim", "-m", &message])
}

/// `false` when the merged main already holds the change: nothing is left to commit, so it is skipped. Why: #3718.
fn pick(wc: &WorkCopy, commit: &str, landed: &[(String, String)]) -> Result<bool, String> {
    match client_git::run_or_why(wc, None, &["cherry-pick", "--allow-empty", commit]) {
        Ok(_) => name_the_copy(wc, landed).map(|()| true),
        Err(_) if held_already(wc, commit) => client_git::quiet(wc, &["cherry-pick", "--skip"]).map(|()| false),
        Err(e) => Err(e),
    }
}

/// git stopped at this very commit with neither the index nor a file changed.
fn held_already(wc: &WorkCopy, commit: &str) -> bool {
    line(wc, &["rev-parse", "--verify", "--quiet", "CHERRY_PICK_HEAD"]).as_deref() == Some(commit)
        && client_git::run(wc, None, &["diff", "--quiet", "HEAD"]).is_some()
}

fn carry_refusal(e: String, paths: Vec<String>) -> Refused {
    if paths.is_empty() {
        return conflict(format!("couldn't carry the changes made after the merge: {e}"));
    }
    Box::new(cp::err_with(
        StatusCode::CONFLICT,
        ClientError {
            error: format!(
                "commits on this branch that the merged project does not have conflict with it in {} file(s), so nothing \
                 moved. If GitHub rebased the branch and nothing was changed here since, merge_main and then new_task work",
                paths.len()
            ),
            code: ClientCode::MergeConflict,
            holder: None,
            work_id: None,
            paths: Some(paths),
        },
    ))
}


fn diff(st: &ClientServerState, name: &str, wc: &WorkCopy, against: Against) -> Result<crate::client_wire::BranchChanges, Refused> {
    match against {
        Against::Base => cp::branch_changes_of(st, name, wc),
        Against::Upstream => upstream_diff(wc),
    }
}

fn upstream_diff(wc: &WorkCopy) -> Result<crate::client_wire::BranchChanges, Refused> {
    let branch = line(wc, &["branch", "--show-current"]).ok_or_else(|| conflict("the work copy isn't on a branch"))?;
    let upstream = line(wc, &["rev-parse", "--verify", "--quiet", &format!("refs/remotes/origin/{branch}")])
        .ok_or_else(|| coded(ClientCode::NoUpstream, format!("{branch} has never been pushed or fetched")))?;
    let head = line(wc, &["rev-parse", "HEAD"]).ok_or_else(|| conflict("the work copy has no commits"))?;
    let files = crate::client_changes::branch_files(wc, &upstream, &head, cp::MAX_CHANGES_BYTES).map_err(|e| Box::new(cp::changes_refusal(e)))?;
    Ok(crate::client_wire::BranchChanges { base: upstream, base_branch: branch.clone(), head, branch, files })
}


/// For any host but GitHub, nothing.
pub fn askpass_answer(prompt: &str, token: &str) -> Option<String> {
    let (kind, host) = prompt_kind_and_host(prompt)?;
    if !host.eq_ignore_ascii_case("github.com") {
        return None;
    }
    match kind.trim() {
        "Username" => Some("x-access-token".to_string()),
        "Password" if !token.is_empty() => Some(token.to_string()),
        _ => None,
    }
}

fn prompt_kind_and_host(prompt: &str) -> Option<(&str, &str)> {
    let (kind, rest) = prompt.split_once(" for '")?;
    let url = rest.rsplit_once('\'')?.0;
    // Read by hand: this is no endpoint, only a check of git's prompt.
    const HTTPS: &str = "https://";
    let host = url.starts_with(HTTPS).then(|| &url[HTTPS.len()..])?;
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    Some((kind, host.split('/').next()?))
}

pub fn askpass_main() -> std::process::ExitCode {
    askpass_reply(std::env::args().nth(1), std::env::var(TOKEN_ENV).ok(), &mut std::io::stdout())
}

fn askpass_reply(prompt: Option<String>, token: Option<String>, out: &mut impl std::io::Write) -> std::process::ExitCode {
    let answer = askpass_answer(&prompt.unwrap_or_default(), &token.unwrap_or_default());
    match answer.map(|a| writeln!(out, "{a}")) {
        Some(Ok(())) => std::process::ExitCode::SUCCESS,
        _ => std::process::ExitCode::FAILURE,
    }
}

#[cfg(test)]
#[path = "client_git_route_tests.rs"]
mod tests;
