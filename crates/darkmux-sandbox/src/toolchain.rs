//! (#3112) The host toolchain a sandbox on the host runs with. A container
//! has an image; a sandbox on the host ([`crate::BackendKind::on_host`]) runs
//! this machine's own programs, and reads only what it is granted. So the
//! programs a trusted command line runs are found on a PATH, and only their
//! own folders are granted read-only.
//!
//! **What is granted.** For each program found, the folder it is in, and
//! the folder its links lead to. Wider only for a layout known by its shape:
//! a version manager's version folder (`.nvm/versions/node/<v>`,
//! `.pyenv/versions/<v>`, `.asdf/installs/<tool>/<v>`,
//! `.volta/tools/image/<tool>/<v>`, fnm's `node-versions/<v>/installation`)
//! or a Homebrew keg (`Cellar/<name>/<v>`). Never a folder the sandbox
//! already reads, the home, a folder above it, a top-level dot-folder of the
//! home (`~/.cargo`, `~/.lmstudio`) or a git repository's root, judged both
//! as PATH spells the folder and where its links and `..` lead (a sandbox
//! is granted where a mount resolves, so `~/bin -> ~` is the home): where
//! the program's folder is one of those, only the program's file is granted,
//! and the folder stays on PATH so the program still runs by name (a PATH
//! search runs the file and lists nothing).
//! A granted folder that is itself a link (`~/.local/bin -> ~/dotfiles/bin`)
//! is reached through it: the sandbox may read the link, never beside it.
//!
//! **What is refused.** A program not on PATH (named, with where it was
//! looked for). A version manager's shim (a `shims` folder, Volta's
//! `volta-shim`): a shim finds its version through the manager's files and
//! the home, which a sandbox on the host cannot read; put the real
//! install's `bin` on PATH instead.
//!
//! **Untrusted scripts.** Nothing a workspace file names is granted: the
//! workspace is written by a run, and a `#!` path in it can be a link to any
//! host file. A command naming a workspace script
//! (`./node_modules/.bin/vite`) has only its interpreter's NAME taken (the
//! last part of the `#!` path, or the name `env` is given), only when it is
//! a known runtime ([`RUNTIMES`]), and that name is found on PATH exactly as
//! a recipe program is.
//!
//! **One seam for managed toolchains (#3561).** A toolchain darkmux fetched
//! and verified itself (a pinned Node.js under `~/.darkmux/toolchains/`) is
//! a [`Managed`]: its whole release folder is granted read-only and its
//! `bin` is searched first. A preview's recipe is resolved with it ahead of
//! the host's PATH ([`Ask::managed`]), so its `npm` and `node` are darkmux's
//! and a host install they shadow is granted nothing; a sandbox with no
//! recipe (a dispatch, a contained command) gets it over its backend's own
//! PATH ([`with_managed`]).

use std::path::{Path, PathBuf};

/// What a sandbox on the host runs with in place of an image.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Toolchain {
    /// `PATH` inside the sandbox; `None` keeps an image's own.
    pub path: Option<String>,
    /// Host paths granted read-only, beyond what the sandbox already reads:
    /// folders, or a single program file.
    pub read_only: Vec<PathBuf>,
    /// Each program and where it really is, for a fingerprint that changes
    /// when the toolchain does.
    pub identity: String,
    /// (#3561) What darkmux's own toolchains add to the sandbox's
    /// environment, each value appended to the variable the policy already
    /// carries, never replacing it ([`Toolchain::append_env`]).
    pub env: Vec<(String, String)>,
    /// (#3834) One of darkmux's toolchains runs a server of its own
    /// (PostgreSQL): the policy's [`crate::SandboxPolicy::local_server`].
    pub local_server: bool,
}

impl Toolchain {
    /// (#3561) `env` with this toolchain's additions: each value appended
    /// (after a space) to the variable's last setting in `env`, or set when
    /// `env` has none.
    pub fn append_env(&self, env: &mut Vec<(String, String)>) {
        for (key, value) in &self.env {
            match env.iter_mut().rev().find(|(k, _)| k == key) {
                Some((_, v)) if !v.trim().is_empty() => *v = format!("{v} {value}"),
                Some((_, v)) => *v = value.clone(),
                None => env.push((key.clone(), value.clone())),
            }
        }
    }
}

/// The interpreters a workspace script's `#!` may have resolved.
pub const RUNTIMES: &[&str] = &["node", "python3", "python", "bun", "deno"];

/// Shell words that are not programs on PATH.
const SHELL_WORDS: &[&str] = &[
    "cd", "export", "set", "unset", ".", "source", "exit", "wait", "trap", "read", "eval", "shift", "return", "local",
    ":", "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done", "case", "esac", "in", "{", "}", "!",
];

/// Words that run the next word as the program.
const PREFIX_WORDS: &[&str] = &["exec", "env", "command", "nohup"];

/// How many interpreters deep a `#!/usr/bin/env` is followed.
const SHEBANG_DEPTH: usize = 3;

/// (#3561) A toolchain darkmux installed and verified itself: its release
/// folder (granted read-only, whole) and the `bin` folder in it (searched
/// first).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Managed {
    pub root: PathBuf,
    pub bin: PathBuf,
    /// What it adds to a sandbox's environment, appended to each variable
    /// (Node's `NODE_OPTIONS=--require "<preload>"`).
    pub env: Vec<(String, String)>,
    /// (#3834) It runs a server of its own (PostgreSQL), so a sandbox that
    /// gets it is a [`crate::SandboxPolicy::local_server`].
    pub local_server: bool,
}

/// (#3561) `managed` over `base_path` (a backend's own PATH): each `bin`
/// first, each release folder granted read-only.
pub fn with_managed(managed: &[Managed], base_path: &str) -> Toolchain {
    let bins: Vec<PathBuf> = managed.iter().map(|m| m.bin.clone()).collect();
    Toolchain {
        path: Some(search_path(&bins, base_path)),
        read_only: managed.iter().map(|m| m.root.clone()).collect(),
        identity: managed.iter().map(|m| format!("managed={}", m.root.display())).collect::<Vec<_>>().join(";"),
        env: managed.iter().flat_map(|m| m.env.iter().cloned()).collect(),
        local_server: managed.iter().any(|m| m.local_server),
    }
}

/// The PATH programs are looked up on: `managed` folders first (darkmux's
/// own toolchains), then `host_path`.
pub fn search_path(managed: &[PathBuf], host_path: &str) -> String {
    managed
        .iter()
        .map(|d| d.display().to_string())
        .chain(std::iter::once(host_path.to_string()))
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(":")
}

/// A shell command line split into simple commands, each a list of words
/// with quotes removed: `;`, `&`, `|`, a newline and parentheses separate
/// commands only outside quotes, and whitespace separates words only there.
/// `>&` and `<&` stay in their redirection word.
pub fn simple_commands(command: &str) -> Vec<Vec<String>> {
    let mut lexer = Lexer::default();
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        lexer.take(c, &mut chars);
    }
    lexer.finish()
}

#[derive(Default)]
struct Lexer {
    commands: Vec<Vec<String>>,
    words: Vec<String>,
    word: String,
    started: bool,
    quote: Option<char>,
}

impl Lexer {
    fn take(&mut self, c: char, rest: &mut std::str::Chars) {
        match self.quote {
            Some(q) => self.take_quoted(q, c, rest),
            None => self.take_plain(c, rest),
        }
    }

    /// Inside quotes `q`: only the closing quote (and, in double quotes, a
    /// backslash) is special.
    fn take_quoted(&mut self, q: char, c: char, rest: &mut std::str::Chars) {
        match c {
            c if c == q => self.quote = None,
            '\\' if q == '"' => self.word.extend(rest.next()),
            c => self.word.push(c),
        }
    }

    fn take_plain(&mut self, c: char, rest: &mut std::str::Chars) {
        match (self.quote, c) {
            (None, '\'' | '"') => {
                self.quote = Some(c);
                self.started = true;
            }
            (None, '\\') => {
                self.word.extend(rest.next());
                self.started = true;
            }
            (None, '&') if self.word.ends_with(['>', '<']) => self.word.push('&'),
            (None, ';' | '&' | '|' | '\n' | '(' | ')') => {
                self.end_word();
                self.end_command();
            }
            (None, c) if c.is_whitespace() => self.end_word(),
            (_, c) => {
                self.word.push(c);
                self.started = true;
            }
        }
    }

    fn end_word(&mut self) {
        if self.started || !self.word.is_empty() {
            self.words.push(std::mem::take(&mut self.word));
        }
        self.started = false;
    }

    fn end_command(&mut self) {
        if !self.words.is_empty() {
            self.commands.push(std::mem::take(&mut self.words));
        }
    }

    fn finish(mut self) -> Vec<Vec<String>> {
        self.end_word();
        self.end_command();
        self.commands
    }
}

/// What a simple command runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Program {
    /// A name looked up on PATH.
    OnPath(String),
    /// A path (`./node_modules/.bin/vite`, `/usr/bin/python3`).
    At(String),
}

/// The programs a command line runs, once each, in order: the first word
/// of each simple command past assignments, redirections and `exec`/`env`
/// (and its flags); `env` (or `nohup`) alone is the program. Shell words and
/// words naming a variable are not programs.
pub fn programs_of(command: &str) -> Vec<Program> {
    let mut out: Vec<Program> = Vec::new();
    for words in simple_commands(command) {
        let Some(word) = program_of(&words) else { continue };
        if SHELL_WORDS.contains(&word.as_str()) || word.contains('$') || word.contains('`') {
            continue;
        }
        let program = if word.contains('/') { Program::At(word) } else { Program::OnPath(word) };
        if !out.contains(&program) {
            out.push(program);
        }
    }
    out
}

/// The program one simple command runs, when it runs one.
fn program_of(words: &[String]) -> Option<String> {
    let mut words = words.iter();
    let mut prefix = None;
    while let Some(w) = words.next() {
        let op = w.trim_start_matches(|c: char| c.is_ascii_digit());
        if op.starts_with(['<', '>']) {
            // `> file` names its target in the next word; `>file` in this one.
            if op.trim_start_matches(['<', '>', '&']).is_empty() {
                words.next();
            }
            continue;
        }
        let assignment = w.contains('=') && !w.starts_with(['=', '-']) && w.split('=').next().is_some_and(is_name);
        if assignment || (prefix.is_some() && w.starts_with('-')) {
            continue;
        }
        if PREFIX_WORDS.contains(&w.as_str()) {
            prefix = prefix.or(Some(w.as_str()));
            continue;
        }
        return Some(w.clone()).filter(|w| !w.is_empty());
    }
    prefix.filter(|p| ["env", "nohup"].contains(p)).map(str::to_string)
}

/// A shell variable name.
fn is_name(s: &str) -> bool {
    !s.is_empty() && !s.starts_with(|c: char| c.is_ascii_digit()) && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The absolute folders of a `PATH` value, in order, once each. A relative
/// one (or an empty one, which means the current folder) is dropped: it
/// would be looked up against wherever the lookup happens to run.
pub(crate) fn path_dirs(path_var: &str) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for d in path_var.split(':').filter(|d| d.starts_with('/')).map(PathBuf::from) {
        if !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    dirs
}

/// The first executable file named `name` in `dirs`.
fn find_program(name: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    dirs.iter().map(|d| d.join(name)).find(|p| executable_file(p))
}

fn executable_file(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && executable(&m))
}

#[cfg(unix)]
fn executable(m: &std::fs::Metadata) -> bool {
    std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o111 != 0
}

#[cfg(not(unix))]
fn executable(_m: &std::fs::Metadata) -> bool {
    true
}

/// A known layout's version folder, from the `bin` folder a program is in:
/// `<..>/versions/<v>/bin` (pyenv), `<..>/{versions,installs,image}/<tool>/<v>/bin`
/// (nvm, asdf, Volta), `<..>/node-versions/<v>/installation/bin` (fnm),
/// and `<..>/Cellar/<name>/<v>/bin` (Homebrew). darkmux's own toolchains
/// are not found by shape: they are [`Managed`], granted whole.
fn version_folder(bin: &Path) -> Option<PathBuf> {
    let name = |p: &Path| p.file_name().and_then(|n| n.to_str()).map(str::to_string);
    if name(bin).as_deref() != Some("bin") {
        return None;
    }
    let ver = bin.parent()?;
    let up1 = ver.parent()?;
    let up2 = up1.parent();
    let known = matches!(
        (name(ver).as_deref(), name(up1).as_deref(), up2.and_then(name).as_deref()),
        (Some("installation"), _, Some("node-versions"))
            | (_, Some("versions"), _)
            | (_, _, Some("versions" | "installs" | "image" | "Cellar"))
    );
    known.then(|| ver.to_path_buf())
}

/// What may be granted for program file `file`: its folder, a known
/// layout's version folder, or the file alone where its folder is too wide
/// (the root, the home or above it, a top-level dot-folder of the home, a
/// git repository's root), as it is spelled or where its links and `..`
/// lead (#3847 review: a sandbox is granted where a mount resolves to, so
/// `~/bin -> ~` or `~/bin/../.cargo` is the home or `~/.cargo`). A version
/// manager's shim is refused.
pub(crate) fn grant_for(file: &Path, home: Option<&Path>) -> Result<PathBuf, String> {
    let dir = file.parent().unwrap_or(Path::new("/"));
    let named = |p: &Path, n: &str| p.file_name().is_some_and(|x| x == n);
    if named(dir, "shims") || named(file, "volta-shim") {
        return Err(format!(
            "{} is a version manager's shim, which finds its version through the manager's files in your home; a \
             sandbox on the host cannot read them. Put the real install's `bin` folder on PATH first (nvm and \
             Homebrew installs work as they are)",
            file.display()
        ));
    }
    if let Some(version) = version_folder(dir).filter(|v| !too_wide_anywhere(v, home)) {
        return Ok(version);
    }
    Ok(if too_wide_anywhere(dir, home) { file.to_path_buf() } else { dir.to_path_buf() })
}

/// (#3847 review) [`too_wide`] as `dir` is spelled, or where it resolves
/// (its links and `..`, against the home's own resolved path).
fn too_wide_anywhere(dir: &Path, home: Option<&Path>) -> bool {
    let real_home = home.map(crate::seatbelt::canonical);
    too_wide(dir, home) || too_wide(&crate::seatbelt::canonical(dir), real_home.as_deref())
}

/// A folder never granted as a whole.
fn too_wide(dir: &Path, home: Option<&Path>) -> bool {
    let top_dot = |h: &Path| dir.parent() == Some(h) && dir.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.'));
    dir.parent().is_none() || home.is_some_and(|h| h.starts_with(dir) || top_dot(h)) || dir.join(".git").exists()
}

/// A script's interpreter: `#!/usr/bin/env [-S] name` names one to find on
/// PATH, `#!/abs/path` one at that path.
enum Interpreter {
    OnPath(String),
    At(PathBuf),
}

fn interpreter_of(script: &Path) -> Option<Interpreter> {
    use std::io::Read;
    // (#3112 review) Only a regular file (where its links lead) is opened: a
    // FIFO or a device in its place would hold the open forever. A run that
    // swaps one in between this look and the open can still stall this one
    // preview's start; it gains nothing else.
    if !std::fs::metadata(script).is_ok_and(|m| m.is_file()) {
        return None;
    }
    let mut head = [0u8; 256];
    let n = std::fs::File::open(script).and_then(|mut f| f.read(&mut head)).ok()?;
    let text = String::from_utf8_lossy(&head[..n]);
    let line = text.strip_prefix("#!")?.lines().next()?.trim();
    let mut words = line.split_whitespace();
    let first = words.next()?;
    if first.ends_with("/env") {
        return words.find(|w| !w.starts_with('-')).map(|w| Interpreter::OnPath(w.to_string()));
    }
    Some(Interpreter::At(PathBuf::from(first)))
}

impl Interpreter {
    fn name(&self) -> String {
        match self {
            Interpreter::OnPath(n) => n.clone(),
            Interpreter::At(p) => p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        }
    }
}

/// What a resolution asks: the command lines it runs, the workspace its
/// relative scripts are in, the PATH, the home, and what the sandbox
/// already reads; and, for messages, where it runs and whose PATH it is.
pub struct Ask<'a> {
    pub commands: Vec<&'a str>,
    pub workdir: Option<&'a Path>,
    pub path_var: &'a str,
    pub home: Option<&'a Path>,
    pub reads: &'a dyn Fn(&Path) -> bool,
    /// (#3561) darkmux's own toolchains, searched before `path_var` and
    /// granted whole.
    pub managed: Vec<Managed>,
    /// Where it runs, as a message names it (`placed_in`).
    pub placed: String,
    /// Whose PATH it is (`` `darkmux client serve` ``).
    pub runs_with: &'a str,
}

/// Why a program did not resolve: not on PATH (its name), or refused (the
/// whole message).
enum Unresolved {
    Missing(String),
    Refused(String),
}

struct Found<'a> {
    ask: &'a Ask<'a>,
    dirs: Vec<PathBuf>,
    read_only: Vec<PathBuf>,
    identity: Vec<String>,
}

impl Found<'_> {
    /// Grants what [`grant_for`] allows for `file`, unless the sandbox
    /// already reads it or an earlier grant (a managed toolchain's folder
    /// among them) covers it.
    fn grant(&mut self, file: &Path) -> Result<(), Unresolved> {
        // A shim is refused wherever it is, granted or readable already.
        let target = grant_for(file, self.ask.home).map_err(Unresolved::Refused)?;
        if (self.ask.reads)(file) || self.read_only.iter().any(|g| file.starts_with(g)) {
            return Ok(());
        }
        self.read_only.retain(|g| !g.starts_with(&target));
        self.read_only.push(target);
        Ok(())
    }

    /// A program the recipe names (or one found on PATH): where a link to it
    /// is and where it really is, and the interpreter its `#!` names, `depth`
    /// levels down.
    fn program(&mut self, at: &Path, depth: usize) -> Result<(), Unresolved> {
        let real = at.canonicalize().unwrap_or_else(|_| at.to_path_buf());
        let line = format!("{}={}", at.file_name().map(|n| n.to_string_lossy()).unwrap_or_default(), real.display());
        if self.identity.contains(&line) {
            return Ok(());
        }
        self.identity.push(line);
        self.grant(at)?;
        if real != at {
            self.grant(&real)?;
        }
        match (interpreter_of(&real), depth < SHEBANG_DEPTH) {
            (Some(Interpreter::OnPath(name)), true) => self.on_path(&name, depth + 1),
            (Some(Interpreter::At(path)), true) => self.program(&path, depth + 1),
            _ => Ok(()),
        }
    }

    /// (#3112 review) A workspace script: nothing it names is granted. Only
    /// its interpreter's NAME counts (the last part of a `#!` path, or the
    /// name `env` is given), only when it is a known runtime ([`RUNTIMES`]),
    /// and that name is found on PATH like a recipe program: a `#!` path
    /// into the workspace, linked anywhere, grants nothing of its own.
    fn workspace_script(&mut self, script: &Path) -> Result<(), Unresolved> {
        let name = interpreter_of(script).map(|i| i.name());
        match name.as_deref().map(|n| n.rsplit('/').next().unwrap_or(n)) {
            Some(runtime) if RUNTIMES.contains(&runtime) => self.on_path(runtime, 1),
            _ => Ok(()),
        }
    }

    fn on_path(&mut self, name: &str, depth: usize) -> Result<(), Unresolved> {
        let at = find_program(name, &self.dirs).ok_or_else(|| Unresolved::Missing(name.to_string()))?;
        self.program(&at, depth)
    }

    /// A program a command line runs.
    fn run(&mut self, program: &Program) -> Result<(), Unresolved> {
        match program {
            Program::OnPath(name) => self.on_path(name, 0),
            Program::At(path) if path.starts_with('/') && executable_file(Path::new(path)) => self.program(Path::new(path), 0),
            Program::At(path) if path.starts_with('/') => Ok(()),
            Program::At(rel) => match self.ask.workdir.map(|w| w.join(rel)).filter(|s| s.exists()) {
                Some(script) => self.workspace_script(&script),
                None => Ok(()),
            },
        }
    }
}

/// (#3112) The toolchain `ask`'s command lines run: each program found on
/// its PATH as a shell would find it (and the interpreter a script asks
/// `env` for: npm's node), granted read-only where the sandbox cannot read
/// it ([`grant_for`]). The sandbox's PATH is the PATH's absolute folders,
/// in order, that it can read. A program not on PATH, or a shim, is
/// refused, saying what was looked for and the fix.
pub fn resolve(ask: &Ask) -> Result<Toolchain, String> {
    let bins: Vec<PathBuf> = ask.managed.iter().map(|m| m.bin.clone()).collect();
    let read_only = ask.managed.iter().map(|m| m.root.clone()).collect();
    let mut found = Found { ask, dirs: path_dirs(&search_path(&bins, ask.path_var)), read_only, identity: Vec::new() };
    for command in &ask.commands {
        for program in programs_of(command) {
            found.run(&program).map_err(|why| match why {
                Unresolved::Missing(name) => missing(ask, &name, &program, &found.dirs),
                Unresolved::Refused(message) => message,
            })?;
        }
    }
    let inside: Vec<String> = found
        .dirs
        .iter()
        .filter(|d| (ask.reads)(d) || found.read_only.iter().any(|g| on_path_through(d, g)))
        .map(|d| d.display().to_string())
        .collect();
    found.identity.sort();
    let env = ask.managed.iter().flat_map(|m| m.env.iter().cloned()).collect();
    let local_server = ask.managed.iter().any(|m| m.local_server);
    Ok(Toolchain { path: Some(inside.join(":")), read_only: found.read_only, identity: found.identity.join(";"), env, local_server })
}

/// Whether PATH folder `dir` stays on the sandbox's PATH for grant `g`: it
/// is in the grant, or (#3847 review) holds it, a program granted alone
/// because its folder is too wide. A PATH search only runs the program's
/// file, never lists the folder, so it still runs by name and nothing else
/// there is read.
fn on_path_through(dir: &Path, g: &Path) -> bool {
    dir.starts_with(g) || g.parent() == Some(dir)
}

/// Why `name` (which `program` runs, or is) could not be found.
fn missing(ask: &Ask, name: &str, program: &Program, dirs: &[PathBuf]) -> String {
    let looked: Vec<String> = dirs.iter().map(|d| d.display().to_string()).collect();
    let needed = match program {
        Program::OnPath(p) if p == name => String::new(),
        Program::OnPath(p) | Program::At(p) => format!(" (`{p}` runs it)"),
    };
    format!(
        "the command runs `{name}`{needed}, which is not on the PATH {} runs with (looked in: {}). In {} it runs \
         this machine's own toolchain: install `{name}` (Node.js through nvm or Homebrew, say), or start {} from a \
         shell where `{name}` is on PATH",
        ask.runs_with,
        if looked.is_empty() { "nothing".to_string() } else { looked.join(", ") },
        ask.placed,
        ask.runs_with,
    )
}

#[cfg(test)]
#[path = "toolchain_tests.rs"]
mod tests;
