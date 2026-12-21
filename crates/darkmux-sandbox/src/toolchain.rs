//! The host toolchain a sandbox on the host runs with: programs found on PATH, only their own folders granted
//! read-only. What is granted, refused, and never taken from a workspace script: #3563, #3847; managed: #3561.

use std::path::{Path, PathBuf};

/// What a sandbox on the host runs with in place of an image.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Toolchain {
    pub path: Option<String>,
    /// Beyond what the sandbox already reads: folders, or a single program file.
    pub read_only: Vec<PathBuf>,
    /// Each program and where it really is, for a fingerprint that changes when the toolchain does.
    pub identity: String,
    /// (#3561) Appended to the variable the policy already carries, never replacing it.
    pub env: Vec<(String, String)>,
    /// (#3834) The policy's [`crate::SandboxPolicy::local_server`].
    pub local_server: bool,
}

impl Toolchain {
    /// (#3561) Each value appended (after a space) to the variable's last setting in `env`, or set when it has none.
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

const SHELL_WORDS: &[&str] = &[
    "cd", "export", "set", "unset", ".", "source", "exit", "wait", "trap", "read", "eval", "shift", "return", "local",
    ":", "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done", "case", "esac", "in", "{", "}", "!",
];

const PREFIX_WORDS: &[&str] = &["exec", "env", "command", "nohup"];

const SHEBANG_DEPTH: usize = 3;

/// (#3561) A toolchain darkmux installed and verified itself: its release folder granted whole, its `bin` first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Managed {
    pub root: PathBuf,
    pub bin: PathBuf,
    /// Node's `NODE_OPTIONS=--require "<preload>"`.
    pub env: Vec<(String, String)>,
    /// (#3834) A sandbox that gets it is a [`crate::SandboxPolicy::local_server`].
    pub local_server: bool,
}

/// (#3561) Each `bin` first, each release folder granted read-only.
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

pub fn search_path(managed: &[PathBuf], host_path: &str) -> String {
    managed
        .iter()
        .map(|d| d.display().to_string())
        .chain(std::iter::once(host_path.to_string()))
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(":")
}

/// Separators split commands, and whitespace words, only outside quotes; `>&` and `<&` stay in their word.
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Program {
    OnPath(String),
    /// `./node_modules/.bin/vite`, `/usr/bin/python3`.
    At(String),
}

/// Once each, in order: the first word of each simple command past assignments, redirections and `exec`/`env`.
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

fn program_of(words: &[String]) -> Option<String> {
    let mut words = words.iter();
    let mut prefix = None;
    while let Some(w) = words.next() {
        let op = w.trim_start_matches(|c: char| c.is_ascii_digit());
        if op.starts_with(['<', '>']) {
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

fn is_name(s: &str) -> bool {
    !s.is_empty() && !s.starts_with(|c: char| c.is_ascii_digit()) && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A relative or empty folder is dropped: it would be looked up against wherever the lookup runs.
pub(crate) fn path_dirs(path_var: &str) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for d in path_var.split(':').filter(|d| d.starts_with('/')).map(PathBuf::from) {
        if !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    dirs
}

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

/// pyenv, nvm, asdf, Volta, fnm and Homebrew layouts. darkmux's own toolchains are [`Managed`], granted whole.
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

/// Its folder, a known layout's version folder, or the file alone where its folder is too wide, as spelled or
/// where its links and `..` lead (#3847). A version manager's shim is refused (#3563).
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

/// Why: #3847.
fn too_wide_anywhere(dir: &Path, home: Option<&Path>) -> bool {
    let real_home = home.map(crate::seatbelt::canonical);
    too_wide(dir, home) || too_wide(&crate::seatbelt::canonical(dir), real_home.as_deref())
}

fn too_wide(dir: &Path, home: Option<&Path>) -> bool {
    let top_dot = |h: &Path| dir.parent() == Some(h) && dir.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.'));
    dir.parent().is_none() || home.is_some_and(|h| h.starts_with(dir) || top_dot(h)) || dir.join(".git").exists()
}

enum Interpreter {
    OnPath(String),
    At(PathBuf),
}

fn interpreter_of(script: &Path) -> Option<Interpreter> {
    use std::io::Read;
    // Only a regular file is opened: a FIFO or a device in its place would hold the open forever (#3563).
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

pub struct Ask<'a> {
    pub commands: Vec<&'a str>,
    pub workdir: Option<&'a Path>,
    pub path_var: &'a str,
    pub home: Option<&'a Path>,
    pub reads: &'a dyn Fn(&Path) -> bool,
    /// (#3561) Searched before `path_var` and granted whole.
    pub managed: Vec<Managed>,
    /// As a message names it (`placed_in`).
    pub placed: String,
    /// `` `darkmux client serve` ``.
    pub runs_with: &'a str,
}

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
    /// Unless the sandbox already reads it or an earlier grant (a managed toolchain's folder among them) covers it.
    fn grant(&mut self, file: &Path) -> Result<(), Unresolved> {
        let target = grant_for(file, self.ask.home).map_err(Unresolved::Refused)?;
        if (self.ask.reads)(file) || self.read_only.iter().any(|g| file.starts_with(g)) {
            return Ok(());
        }
        self.read_only.retain(|g| !g.starts_with(&target));
        self.read_only.push(target);
        Ok(())
    }

    /// Where a link to it is, where it really is, and the interpreter its `#!` names, `depth` levels down.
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

    /// Nothing a workspace script names is granted; only its interpreter's NAME, when a known runtime: #3563.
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

/// (#3112) Each program found on PATH as a shell would, granted read-only where the sandbox cannot read it.
/// A program not on PATH, or a shim, is refused with the fix.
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

/// (#3847) A program granted alone because its folder is too wide still runs by name: a PATH search lists nothing.
fn on_path_through(dir: &Path, g: &Path) -> bool {
    dir.starts_with(g) || g.parent() == Some(dir)
}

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
