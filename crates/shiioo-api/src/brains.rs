//! Local brains: the owner's knowledge bases on the office machine
//! (`docs/design/brains.md`).
//!
//! A brain is anything that can answer four operations for a repository:
//! `context` (a primer for a new run), `find`, `show` and `capture` (write
//! an observation back). Three adapters implement [`BrainSource`]: the
//! `brain` CLI ([`CliBrain`]), a plain folder of markdown notes
//! ([`MarkdownBrain`]) and any tool given as argument vectors
//! ([`CommandBrain`]). [`Brains`] holds the configured ones with their
//! repository scope.
//!
//! The office uses them in two places, like mail: when a new run starts,
//! each brain in the run's scope is asked for its context, which is
//! appended to the agent's instructions (and so recorded in `RunCreated`);
//! during a run, `shiioo brain …` asks the office (`POST /v1/brain/{op}`),
//! which judges the call as the tool `brain.<op>` and runs it in the
//! repository the run's spec names. The directory always comes from the
//! run, never from the request.

use crate::{ApiError, ApiState, BoxFuture, PermissionInput};
use serde::{Deserialize, Serialize};
use serde_json::json;
use shiioo_core::{EventStore, Payload, RunId, Seq};
use shiioo_runtime::{RunSpec, Runtime};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt;

/// How long one brain operation may take before the office gives up on it.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
/// The most a brain's context may add to a run's instructions.
pub const CONTEXT_CAP: usize = 16 * 1024;
/// The most any other operation returns.
pub const OUTPUT_CAP: usize = 64 * 1024;
/// The longest text a capture accepts.
pub const CAPTURE_MAX: usize = 8 * 1024;
/// Markdown search bounds.
const FIND_MAX_HITS: usize = 50;
const FIND_MAX_FILES: usize = 10_000;
const FIND_MAX_FILE_BYTES: u64 = 1024 * 1024;
const SNIPPET_MAX: usize = 200;

/// One `[[brains]]` entry of the office's `config.toml`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BrainConfig {
    pub name: String,
    /// `brain`, `markdown` or `command`.
    pub kind: String,
    /// Repository labels (from `[repos]`) this brain serves. None: all.
    pub repos: Option<Vec<String>>,
    /// Seconds an operation may take (default 10).
    pub timeout_secs: Option<u64>,
    /// `brain`: the executable (default `brain` on `PATH`, then
    /// `~/.cargo/bin/brain`).
    pub binary: Option<PathBuf>,
    /// `brain`: arguments placed before the CLI's own (tests run a fake
    /// as `/bin/sh <script>`).
    pub binary_args: Vec<String>,
    /// `markdown`: the folder of notes.
    pub dir: Option<PathBuf>,
    /// `markdown`: the file used as context, relative to `dir` (default:
    /// the first of `INDEX.md`, `README.md`).
    pub entry: Option<String>,
    /// `markdown`: the file captures are appended to, relative to `dir`
    /// (default `inbox.md`).
    pub inbox: Option<String>,
    /// `command`: argument vectors per operation, with placeholders
    /// `{dir}` `{repo}` `{run}` `{query}` `{id}` `{text}`. Empty: the
    /// operation is not supported.
    pub context: Vec<String>,
    pub find: Vec<String>,
    pub show: Vec<String>,
    pub capture: Vec<String>,
}

/// What a run (or the owner) asks a brain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BrainOp {
    Context,
    Find(String),
    Show(String),
    Capture(String),
}

impl BrainOp {
    pub fn name(&self) -> &'static str {
        match self {
            BrainOp::Context => "context",
            BrainOp::Find(_) => "find",
            BrainOp::Show(_) => "show",
            BrainOp::Capture(_) => "capture",
        }
    }

    /// The tool name the rules judge: `brain.find` and so on.
    pub fn tool(&self) -> String {
        format!("brain.{}", self.name())
    }

    fn cap(&self) -> usize {
        match self {
            BrainOp::Context => CONTEXT_CAP,
            _ => OUTPUT_CAP,
        }
    }

    /// Builds an operation from its name and its one argument, checking
    /// the argument.
    pub fn parse(
        op: &str,
        query: Option<String>,
        id: Option<String>,
        text: Option<String>,
    ) -> Result<Self, String> {
        let need = |v: Option<String>, what: &str| {
            v.map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("brain {op} needs {what}"))
        };
        match op {
            "context" => Ok(BrainOp::Context),
            "find" => Ok(BrainOp::Find(need(query, "a query")?)),
            "show" => Ok(BrainOp::Show(need(id, "an id")?)),
            "capture" => {
                let text = need(text, "a text")?;
                if text.len() > CAPTURE_MAX {
                    return Err(format!("a capture is at most {CAPTURE_MAX} bytes"));
                }
                Ok(BrainOp::Capture(text))
            }
            other => Err(format!(
                "unknown brain operation {other}: use context, find, show or capture"
            )),
        }
    }
}

/// Where an operation runs: the repository's label and main checkout, and
/// the run asking (None: the owner).
#[derive(Clone, Debug)]
pub struct BrainAt {
    pub repo: String,
    pub dir: PathBuf,
    pub run: Option<RunId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BrainError {
    /// The brain has no such operation.
    Unsupported(&'static str),
    /// The request itself is wrong (a path outside the notes, …).
    Refused(String),
    Timeout(Duration),
    Failed(String),
}

impl std::fmt::Display for BrainError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BrainError::Unsupported(op) => write!(f, "does not support {op}"),
            BrainError::Refused(d) | BrainError::Failed(d) => f.write_str(d),
            BrainError::Timeout(t) if t.as_millis() < 1000 => {
                write!(f, "no answer within {}ms", t.as_millis())
            }
            BrainError::Timeout(t) => write!(f, "no answer within {}s", t.as_secs()),
        }
    }
}

/// A kind of brain. Implementations need not bound their time or output:
/// [`NamedBrain::call`] does.
pub trait BrainSource: Send + Sync {
    fn kind(&self) -> &'static str;
    fn call<'a>(
        &'a self,
        op: &'a BrainOp,
        at: &'a BrainAt,
    ) -> BoxFuture<'a, Result<String, BrainError>>;
}

/// A configured brain: a name, a scope and a source.
pub struct NamedBrain {
    pub name: String,
    /// Repository labels; None = every repository.
    pub repos: Option<Vec<String>>,
    pub timeout: Duration,
    pub source: Arc<dyn BrainSource>,
}

impl NamedBrain {
    pub fn serves(&self, repo: &str) -> bool {
        self.repos
            .as_ref()
            .is_none_or(|labels| labels.iter().any(|l| l == repo))
    }

    /// Runs `op`, bounded in time and output.
    pub async fn call(&self, op: &BrainOp, at: &BrainAt) -> Result<String, BrainError> {
        match tokio::time::timeout(self.timeout, self.source.call(op, at)).await {
            Ok(Ok(out)) => Ok(truncate(out, op.cap())),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(BrainError::Timeout(self.timeout)),
        }
    }
}

/// The office's brains, in configuration order.
#[derive(Clone, Default)]
pub struct Brains {
    list: Vec<Arc<NamedBrain>>,
}

impl Brains {
    /// Builds the brains of `[[brains]]`, refusing entries that cannot work.
    pub fn from_config(configs: &[BrainConfig]) -> Result<Self, String> {
        let mut brains = Brains::default();
        for c in configs {
            let source: Arc<dyn BrainSource> = match c.kind.as_str() {
                "brain" => Arc::new(CliBrain::new(c.binary.clone(), c.binary_args.clone())),
                "markdown" => Arc::new(MarkdownBrain::new(
                    c.dir
                        .clone()
                        .ok_or_else(|| format!("brain {}: kind markdown needs dir", c.name))?,
                    c.entry.clone(),
                    c.inbox.clone(),
                )),
                "command" => {
                    let b = CommandBrain {
                        context: c.context.clone(),
                        find: c.find.clone(),
                        show: c.show.clone(),
                        capture: c.capture.clone(),
                    };
                    if [&b.context, &b.find, &b.show, &b.capture]
                        .iter()
                        .all(|v| v.is_empty())
                    {
                        return Err(format!(
                            "brain {}: kind command needs at least one of context, find, show, capture",
                            c.name
                        ));
                    }
                    Arc::new(b)
                }
                other => {
                    return Err(format!(
                        "brain {}: unknown kind {other:?} (brain, markdown or command)",
                        c.name
                    ));
                }
            };
            brains.add(
                &c.name,
                c.repos.clone(),
                Duration::from_secs(c.timeout_secs.unwrap_or(DEFAULT_TIMEOUT.as_secs()).max(1)),
                source,
            )?;
        }
        Ok(brains)
    }

    /// Adds a brain (tests add their own sources this way).
    pub fn add(
        &mut self,
        name: &str,
        repos: Option<Vec<String>>,
        timeout: Duration,
        source: Arc<dyn BrainSource>,
    ) -> Result<(), String> {
        let valid = !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !valid {
            return Err(format!("brain name {name:?}: use letters, digits, - and _"));
        }
        if self.list.iter().any(|b| b.name == name) {
            return Err(format!("brain {name} is configured twice"));
        }
        self.list.push(Arc::new(NamedBrain {
            name: name.to_owned(),
            repos,
            timeout,
            source,
        }));
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    pub fn all(&self) -> &[Arc<NamedBrain>] {
        &self.list
    }

    /// The brains serving repository `repo`, in configuration order.
    pub fn serving(&self, repo: &str) -> Vec<Arc<NamedBrain>> {
        self.list
            .iter()
            .filter(|b| b.serves(repo))
            .cloned()
            .collect()
    }

    /// One line for the office's start-up output.
    pub fn summary(&self) -> String {
        self.list
            .iter()
            .map(|b| {
                let scope = match &b.repos {
                    None => "all repos".to_owned(),
                    Some(r) => r.join(", "),
                };
                format!("{} ({}, {scope})", b.name, b.source.kind())
            })
            .collect::<Vec<_>>()
            .join("; ")
    }
}

// ---------------------------------------------------------------------------
// Adapters

/// The `brain` CLI: `context --hook`, `find <terms>…`, `show <id>`,
/// `capture <text>`, run in the repository so it resolves its scope from
/// there.
pub struct CliBrain {
    binary: PathBuf,
    args: Vec<String>,
}

impl CliBrain {
    pub fn new(binary: Option<PathBuf>, args: Vec<String>) -> Self {
        Self {
            binary: binary.map_or_else(default_brain_binary, |b| expand_home(&b)),
            args,
        }
    }
}

/// `brain` on `PATH`, else `~/.cargo/bin/brain` (a login service's `PATH`
/// is short), else plain `brain`, which fails when used.
fn default_brain_binary() -> PathBuf {
    let on_path = std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|p| p.join("brain"))
            .find(|p| p.is_file())
    });
    on_path
        .or_else(|| {
            std::env::var_os("HOME")
                .map(|h| PathBuf::from(h).join(".cargo/bin/brain"))
                .filter(|p| p.is_file())
        })
        .unwrap_or_else(|| PathBuf::from("brain"))
}

impl BrainSource for CliBrain {
    fn kind(&self) -> &'static str {
        "brain"
    }

    fn call<'a>(
        &'a self,
        op: &'a BrainOp,
        at: &'a BrainAt,
    ) -> BoxFuture<'a, Result<String, BrainError>> {
        Box::pin(async move {
            let mut argv = vec![self.binary.to_string_lossy().into_owned()];
            argv.extend(self.args.iter().cloned());
            match op {
                BrainOp::Context => argv.extend(["context".into(), "--hook".into()]),
                BrainOp::Find(q) => {
                    argv.push("find".into());
                    argv.extend(q.split_whitespace().map(str::to_owned));
                }
                BrainOp::Show(id) => argv.extend(["show".into(), id.clone()]),
                BrainOp::Capture(text) => argv.extend(["capture".into(), text.clone()]),
            }
            run_capped(&argv, &at.dir, op.cap()).await
        })
    }
}

/// Any tool, as argument vectors per operation (no shell).
pub struct CommandBrain {
    pub context: Vec<String>,
    pub find: Vec<String>,
    pub show: Vec<String>,
    pub capture: Vec<String>,
}

impl BrainSource for CommandBrain {
    fn kind(&self) -> &'static str {
        "command"
    }

    fn call<'a>(
        &'a self,
        op: &'a BrainOp,
        at: &'a BrainAt,
    ) -> BoxFuture<'a, Result<String, BrainError>> {
        Box::pin(async move {
            let template = match op {
                BrainOp::Context => &self.context,
                BrainOp::Find(_) => &self.find,
                BrainOp::Show(_) => &self.show,
                BrainOp::Capture(_) => &self.capture,
            };
            if template.is_empty() {
                return Err(BrainError::Unsupported(op.name()));
            }
            let values = placeholders(op, at);
            let argv: Vec<String> = template.iter().map(|a| substitute(a, &values)).collect();
            run_capped(&argv, &at.dir, op.cap()).await
        })
    }
}

/// The values `{name}` placeholders stand for in a command brain.
fn placeholders(op: &BrainOp, at: &BrainAt) -> BTreeMap<&'static str, String> {
    let mut v = BTreeMap::new();
    v.insert("dir", at.dir.to_string_lossy().into_owned());
    v.insert("repo", at.repo.clone());
    v.insert("run", at.run.map(|r| r.to_string()).unwrap_or_default());
    let (key, value) = match op {
        BrainOp::Context => ("", String::new()),
        BrainOp::Find(q) => ("query", q.clone()),
        BrainOp::Show(id) => ("id", id.clone()),
        BrainOp::Capture(t) => ("text", t.clone()),
    };
    for k in ["query", "id", "text"] {
        v.insert(
            k,
            if k == key {
                value.clone()
            } else {
                String::new()
            },
        );
    }
    v
}

/// Replaces `{name}` with its value in one pass: a value that itself
/// contains `{…}` is not expanded again. Unknown names stay as they are.
pub fn substitute(arg: &str, values: &BTreeMap<&'static str, String>) -> String {
    let mut out = String::with_capacity(arg.len());
    let mut rest = arg;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        match after.find('}') {
            Some(close) if values.contains_key(&after[..close]) => {
                out.push_str(&values[&after[..close]]);
                rest = &after[close + 1..];
            }
            _ => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// A folder of markdown notes: the entry file as context, a bounded
/// case-insensitive search, a note by relative path, captures appended to
/// an inbox file.
pub struct MarkdownBrain {
    dir: PathBuf,
    entry: Option<String>,
    inbox: String,
}

impl MarkdownBrain {
    pub fn new(dir: PathBuf, entry: Option<String>, inbox: Option<String>) -> Self {
        Self {
            dir: expand_home(&dir),
            entry,
            inbox: inbox.unwrap_or_else(|| "inbox.md".into()),
        }
    }

    fn context(&self) -> Result<String, BrainError> {
        let candidates: Vec<String> = match &self.entry {
            Some(e) => vec![e.clone()],
            None => vec!["INDEX.md".into(), "README.md".into()],
        };
        for name in &candidates {
            let path = inside(&self.dir, name)?;
            if path.is_file() {
                return read_capped(&path, CONTEXT_CAP);
            }
        }
        Err(BrainError::Failed(format!(
            "no {} in {}",
            candidates.join(" or "),
            self.dir.display()
        )))
    }

    fn show(&self, id: &str) -> Result<String, BrainError> {
        let mut path = inside(&self.dir, id)?;
        if !path.is_file() && Path::new(id).extension().is_none() {
            path = inside(&self.dir, &format!("{id}.md"))?;
        }
        if !path.is_file() {
            return Err(BrainError::Failed(format!("no note {id}")));
        }
        read_capped(&path, OUTPUT_CAP)
    }

    fn find(&self, query: &str) -> Result<String, BrainError> {
        let terms: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        let mut files = Vec::new();
        collect_markdown(&self.dir, &self.dir, &mut files);
        files.sort();
        let mut hits = Vec::new();
        'files: for rel in &files {
            let path = self.dir.join(rel);
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            for (n, line) in text.lines().enumerate() {
                let lower = line.to_lowercase();
                if terms.iter().all(|t| lower.contains(t.as_str())) {
                    hits.push(format!("{rel}:{}: {}", n + 1, snippet(line)));
                    if hits.len() >= FIND_MAX_HITS {
                        hits.push(format!("… stopped after {FIND_MAX_HITS} matches"));
                        break 'files;
                    }
                }
            }
        }
        Ok(if hits.is_empty() {
            format!("nothing found for {query}")
        } else {
            hits.join("\n")
        })
    }

    fn capture(&self, text: &str, at: &BrainAt) -> Result<String, BrainError> {
        use std::io::Write;
        let path = inside(&self.dir, &self.inbox)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| BrainError::Failed(e.to_string()))?;
        }
        // The inbox may be created now; check where it really lands.
        let parent = path
            .parent()
            .and_then(|p| p.canonicalize().ok())
            .ok_or_else(|| BrainError::Failed("the inbox has no directory".into()))?;
        let root = self
            .dir
            .canonicalize()
            .map_err(|e| BrainError::Failed(format!("{}: {e}", self.dir.display())))?;
        if !parent.starts_with(&root) || path.read_link().is_ok() {
            return Err(BrainError::Refused("the inbox is outside the notes".into()));
        }
        let who = match at.run {
            Some(run) => format!("run {run}"),
            None => "owner".into(),
        };
        let line = format!(
            "- {} ({who}, {}): {}\n",
            chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ"),
            at.repo,
            text.split_whitespace().collect::<Vec<_>>().join(" ")
        );
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| BrainError::Failed(format!("{}: {e}", self.inbox)))?;
        file.write_all(line.as_bytes())
            .map_err(|e| BrainError::Failed(format!("{}: {e}", self.inbox)))?;
        Ok(format!("captured in {}", self.inbox))
    }
}

impl BrainSource for MarkdownBrain {
    fn kind(&self) -> &'static str {
        "markdown"
    }

    fn call<'a>(
        &'a self,
        op: &'a BrainOp,
        at: &'a BrainAt,
    ) -> BoxFuture<'a, Result<String, BrainError>> {
        Box::pin(async move {
            // File work is small but synchronous; keep it off the runtime.
            let me = MarkdownBrain {
                dir: self.dir.clone(),
                entry: self.entry.clone(),
                inbox: self.inbox.clone(),
            };
            let op = op.clone();
            let at = at.clone();
            tokio::task::spawn_blocking(move || match &op {
                BrainOp::Context => me.context(),
                BrainOp::Find(q) => me.find(q),
                BrainOp::Show(id) => me.show(id),
                BrainOp::Capture(t) => me.capture(t, &at),
            })
            .await
            .map_err(|e| BrainError::Failed(e.to_string()))?
        })
    }
}

/// `~/x` → `$HOME/x`.
fn expand_home(path: &Path) -> PathBuf {
    match (path.strip_prefix("~"), std::env::var_os("HOME")) {
        (Ok(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => path.to_path_buf(),
    }
}

/// `rel` joined to `root`, refusing absolute paths, `..`, and (for paths
/// that exist) symbolic links that lead outside `root`.
pub fn inside(root: &Path, rel: &str) -> Result<PathBuf, BrainError> {
    let p = Path::new(rel);
    if rel.trim().is_empty() {
        return Err(BrainError::Refused("an empty path".into()));
    }
    for c in p.components() {
        match c {
            Component::Normal(_) | Component::CurDir => {}
            _ => {
                return Err(BrainError::Refused(format!(
                    "{rel}: give a path inside the notes, without .. or a leading /"
                )));
            }
        }
    }
    let joined = root.join(p);
    if let (Ok(real), Ok(real_root)) = (joined.canonicalize(), root.canonicalize())
        && !real.starts_with(&real_root)
    {
        return Err(BrainError::Refused(format!(
            "{rel} leads outside the notes"
        )));
    }
    Ok(joined)
}

fn read_capped(path: &Path, cap: usize) -> Result<String, BrainError> {
    use std::io::Read;
    let file = std::fs::File::open(path)
        .map_err(|e| BrainError::Failed(format!("{}: {e}", path.display())))?;
    let mut buf = Vec::new();
    file.take(cap as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| BrainError::Failed(e.to_string()))?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Relative paths of the `*.md` files below `dir`, skipping hidden
/// directories and symbolic links, at most [`FIND_MAX_FILES`].
fn collect_markdown(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= FIND_MAX_FILES {
            return;
        }
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            collect_markdown(root, &path, out);
        } else if kind.is_file()
            && path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("md"))
            && entry
                .metadata()
                .is_ok_and(|m| m.len() <= FIND_MAX_FILE_BYTES)
            && let Ok(rel) = path.strip_prefix(root)
        {
            out.push(
                rel.components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/"),
            );
        }
    }
}

fn snippet(line: &str) -> String {
    let line = line.trim();
    match line.char_indices().nth(SNIPPET_MAX) {
        Some((i, _)) => format!("{}…", &line[..i]),
        None => line.to_owned(),
    }
}

/// Cuts `text` to `cap` bytes at a character boundary, saying so.
pub fn truncate(mut text: String, cap: usize) -> String {
    if text.len() > cap {
        let mut end = cap;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str("\n… (truncated)\n");
    }
    text
}

/// Runs `argv` in `cwd` without a shell, keeping at most `cap` bytes of
/// its output (the rest is read and dropped, so the process never blocks
/// on a full pipe). A non-zero exit is an error carrying its stderr.
/// Callers bound the time ([`NamedBrain::call`]); dropping the future
/// kills the process.
pub async fn run_capped(argv: &[String], cwd: &Path, cap: usize) -> Result<String, BrainError> {
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| BrainError::Failed("empty command".into()))?;
    let mut child = tokio::process::Command::new(program)
        .args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| BrainError::Failed(format!("{program}: {e}")))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let read = |pipe: Option<_>, keep: usize| async move {
        let mut buf = Vec::new();
        if let Some(mut pipe) = pipe {
            let pipe: &mut (dyn tokio::io::AsyncRead + Unpin + Send) = &mut pipe;
            (&mut *pipe)
                .take(keep as u64 + 1)
                .read_to_end(&mut buf)
                .await
                .ok();
            tokio::io::copy(pipe, &mut tokio::io::sink()).await.ok();
        }
        buf
    };
    let (out, err) = tokio::join!(
        read(
            stdout.map(|p| Box::new(p) as Box<dyn tokio::io::AsyncRead + Unpin + Send>),
            cap
        ),
        read(
            stderr.map(|p| Box::new(p) as Box<dyn tokio::io::AsyncRead + Unpin + Send>),
            4096
        )
    );
    let status = child
        .wait()
        .await
        .map_err(|e| BrainError::Failed(format!("{program}: {e}")))?;
    if !status.success() {
        let err = String::from_utf8_lossy(&err);
        let err = err.trim();
        return Err(BrainError::Failed(if err.is_empty() {
            format!("{program} exited with {status}")
        } else {
            format!("{program} exited with {status}: {}", snippet(err))
        }));
    }
    Ok(truncate(String::from_utf8_lossy(&out).into_owned(), cap))
}

// ---------------------------------------------------------------------------
// The office side

/// `POST /v1/brain/{op}`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct BrainBody {
    /// The run asking: its rules apply and its repository is the scope.
    #[serde(default)]
    pub run: Option<RunId>,
    /// The owner's request only: a label from `[repos]`.
    #[serde(default)]
    pub repo: Option<String>,
    /// One brain by name; default: every brain serving the repository for
    /// `context` and `find`, the first that serves it for `show` and
    /// `capture`.
    #[serde(default)]
    pub brain: Option<String>,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BrainAnswer {
    /// The brains that answered (or were asked, for a combined answer).
    pub brains: Vec<String>,
    pub output: String,
}

/// The label a repository directory goes by: the `[repos]` label whose
/// path it is, else its directory name (as for repo-scoped rules).
fn label_for(repos: &BTreeMap<String, PathBuf>, dir: &Path) -> String {
    repos
        .iter()
        .find(|(_, p)| p.as_path() == dir)
        .map(|(l, _)| l.clone())
        .or_else(|| dir.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default()
}

impl<S: EventStore + 'static> ApiState<S> {
    /// The instructions a new run gets from the brains serving its
    /// repository, or None (a follow-up, a run without a repository, no
    /// brain in scope). A brain that fails or is slow is left out and the
    /// text says so; it never stops the run.
    pub(crate) async fn brain_preamble(&self, spec: &RunSpec) -> Option<String> {
        if spec.origin.is_some() || self.options.brains.is_empty() {
            return None;
        }
        let Runtime::Harness(h) = &spec.runtime else {
            return None;
        };
        let dir = h.repo.clone()?;
        let repo = label_for(&self.options.repos, &dir);
        let brains = self.options.brains.serving(&repo);
        if brains.is_empty() {
            return None;
        }
        let at = BrainAt {
            repo: repo.clone(),
            dir,
            run: None,
        };
        let answers =
            futures_util::future::join_all(brains.iter().map(|b| b.call(&BrainOp::Context, &at)))
                .await;
        let mut text = String::from(
            "# Context from the office's brains\n\n\
             The owner keeps knowledge bases on this machine. Before this run started, the \
             office asked the ones serving this repository for their context:\n",
        );
        for (b, answer) in brains.iter().zip(answers) {
            text.push_str(&format!("\n## Brain: {}\n\n", b.name));
            match answer {
                Ok(out) if out.trim().is_empty() => {
                    text.push_str("(no context for this repository)\n")
                }
                Ok(out) => {
                    text.push_str(out.trim_end());
                    text.push('\n');
                }
                Err(BrainError::Unsupported(_)) => {
                    text.push_str("(this brain gives no context; look things up instead)\n")
                }
                Err(e) => {
                    eprintln!("brain {}: context for {repo}: {e}", b.name);
                    text.push_str(&format!(
                        "(unavailable when the run started: {e}; the run started without it)\n"
                    ));
                }
            }
        }
        let names: Vec<&str> = brains.iter().map(|b| b.name.as_str()).collect();
        text.push_str(&format!(
            "\n## Using the brains during this run\n\n\
             Run these through the shell; the office answers them for this repository and its \
             rules apply:\n\n\
             - `shiioo brain find <words>`: search\n\
             - `shiioo brain show <id>`: one entry\n\
             - `shiioo brain context`: the context above, fresh\n\
             - `shiioo brain capture \"<what you learned>\"`: write a durable observation back\n\n\
             Add `--brain <name>` to ask one brain ({}). Use these rather than a brain's own \
             command line: in your worktree it would not know which repository you work on.\n",
            names.join(", ")
        ));
        Some(text)
    }

    /// Answers `POST /v1/brain/{op}`: for a run, its repository is the
    /// scope and the rules judge `brain.<op>`; for the owner, `repo` names
    /// a configured repository.
    pub async fn brain(
        self: &Arc<Self>,
        op: &str,
        body: BrainBody,
    ) -> Result<BrainAnswer, ApiError> {
        let op = BrainOp::parse(op, body.query.clone(), body.id.clone(), body.text.clone())
            .map_err(ApiError::BadRequest)?;
        if self.options.brains.is_empty() {
            return Err(ApiError::Conflict(
                "this office has no brains ([[brains]] in config.toml)".into(),
            ));
        }
        let (repo, dir) = match body.run {
            Some(run_id) => {
                if body.repo.is_some() {
                    return Err(ApiError::BadRequest(
                        "a run's repository comes from the run; leave out repo".into(),
                    ));
                }
                let log = self.store.read(run_id, Seq(0)).await?;
                let dir = crate::run_spec(&log)
                    .and_then(|s| match s.runtime {
                        Runtime::Harness(h) => h.repo,
                        Runtime::Native => None,
                    })
                    .ok_or_else(|| {
                        ApiError::BadRequest(
                            "this run has no repository, so no brain serves it".into(),
                        )
                    })?;
                (label_for(&self.options.repos, &dir), dir)
            }
            None => {
                let label = body.repo.clone().ok_or_else(|| {
                    ApiError::BadRequest("name the repository (--repo <label>)".into())
                })?;
                let dir = self.options.repos.get(&label).cloned().ok_or_else(|| {
                    ApiError::NotFound(format!("no repository {label} in [repos]"))
                })?;
                (label, dir)
            }
        };
        let mut chosen = self.options.brains.serving(&repo);
        if let Some(name) = &body.brain {
            if !self.options.brains.all().iter().any(|b| &b.name == name) {
                return Err(ApiError::NotFound(format!("no brain {name}")));
            }
            chosen.retain(|b| &b.name == name);
            if chosen.is_empty() {
                return Err(ApiError::Forbidden(format!(
                    "brain {name} does not serve {repo}"
                )));
            }
        }
        if chosen.is_empty() {
            return Err(ApiError::NotFound(format!("no brain serves {repo}")));
        }

        if let Some(run_id) = body.run {
            let (key, value) = match &op {
                BrainOp::Context => ("description", "context".to_owned()),
                BrainOp::Find(q) => ("query", q.clone()),
                BrainOp::Show(id) => ("description", id.clone()),
                BrainOp::Capture(t) => ("description", t.clone()),
            };
            let outcome = self
                .permission(
                    run_id,
                    PermissionInput {
                        tool_name: op.tool(),
                        tool_input: json!({ "brain": body.brain, "repo": repo, key: value }),
                        tool_use_id: None,
                        session_id: None,
                        cwd: None,
                    },
                )
                .await?;
            if outcome.decision != "allow" {
                return Err(ApiError::Forbidden(outcome.reason));
            }
        }

        let at = BrainAt {
            repo: repo.clone(),
            dir,
            run: body.run,
        };
        // `show` and `capture` go to one brain; the others ask all.
        let single = matches!(op, BrainOp::Show(_) | BrainOp::Capture(_));
        if single {
            let mut last = None;
            for b in &chosen {
                match b.call(&op, &at).await {
                    Err(BrainError::Unsupported(_)) => continue,
                    Ok(output) => {
                        if let (BrainOp::Capture(text), Some(run_id)) = (&op, body.run) {
                            self.store
                                .append_external(
                                    run_id,
                                    vec![Payload::BrainCaptured {
                                        brain: b.name.clone(),
                                        text: text.clone(),
                                    }],
                                )
                                .await
                                .ok();
                        }
                        return Ok(BrainAnswer {
                            brains: vec![b.name.clone()],
                            output,
                        });
                    }
                    Err(e) => {
                        last = Some(brain_error(&b.name, &op, e));
                        break;
                    }
                }
            }
            return Err(last.unwrap_or_else(|| {
                ApiError::BadRequest(format!("no brain serving {repo} supports {}", op.name()))
            }));
        }
        let answers = futures_util::future::join_all(chosen.iter().map(|b| b.call(&op, &at))).await;
        let mut parts = Vec::new();
        let mut errors = Vec::new();
        for (b, answer) in chosen.iter().zip(answers) {
            match answer {
                Ok(out) => parts.push((b.name.clone(), out)),
                Err(BrainError::Unsupported(_)) => {}
                Err(e) => errors.push((b.name.clone(), e)),
            }
        }
        if parts.is_empty() {
            return Err(match errors.into_iter().next() {
                Some((name, e)) => brain_error(&name, &op, e),
                None => {
                    ApiError::BadRequest(format!("no brain serving {repo} supports {}", op.name()))
                }
            });
        }
        let brains: Vec<String> = parts.iter().map(|(n, _)| n.clone()).collect();
        let output = if parts.len() == 1 && errors.is_empty() {
            parts.remove(0).1
        } else {
            let mut out = String::new();
            for (name, text) in &parts {
                out.push_str(&format!("## {name}\n\n{}\n\n", text.trim_end()));
            }
            for (name, e) in &errors {
                out.push_str(&format!("## {name}\n\n(unavailable: {e})\n\n"));
            }
            out
        };
        Ok(BrainAnswer { brains, output })
    }
}

fn brain_error(name: &str, op: &BrainOp, e: BrainError) -> ApiError {
    match e {
        BrainError::Refused(d) => ApiError::BadRequest(format!("brain {name}: {d}")),
        BrainError::Unsupported(_) => {
            ApiError::BadRequest(format!("brain {name} does not support {}", op.name()))
        }
        other => ApiError::Failed(format!("brain {name}: {}: {other}", op.name())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(dir: &Path) -> BrainAt {
        BrainAt {
            repo: "proj".into(),
            dir: dir.to_path_buf(),
            run: None,
        }
    }

    fn named(source: Arc<dyn BrainSource>, timeout: Duration) -> NamedBrain {
        NamedBrain {
            name: "b".into(),
            repos: None,
            timeout,
            source,
        }
    }

    fn notes() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let d = dir.path();
        std::fs::create_dir_all(d.join("projects")).unwrap_or_else(|e| panic!("{e}"));
        std::fs::create_dir_all(d.join(".git")).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(d.join("INDEX.md"), "# Index\n- [[projects/alpha]]\n")
            .unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(d.join("README.md"), "readme\n").unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(
            d.join("projects/alpha.md"),
            "# Alpha\nThe Alpha build uses Cargo.\nunrelated line\n",
        )
        .unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(d.join(".git/hidden.md"), "alpha cargo\n").unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(d.join("notes.txt"), "alpha cargo\n").unwrap_or_else(|e| panic!("{e}"));
        dir
    }

    #[tokio::test]
    async fn markdown_context_find_show_capture() {
        let dir = notes();
        let brain = named(
            Arc::new(MarkdownBrain::new(dir.path().into(), None, None)),
            DEFAULT_TIMEOUT,
        );
        let here = at(dir.path());

        let ctx = brain
            .call(&BrainOp::Context, &here)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(ctx.starts_with("# Index"), "{ctx}");

        let found = brain
            .call(&BrainOp::Find("alpha CARGO".into()), &here)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(found, "projects/alpha.md:2: The Alpha build uses Cargo.");
        let none = brain
            .call(&BrainOp::Find("zebra".into()), &here)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(none, "nothing found for zebra");

        let shown = brain
            .call(&BrainOp::Show("projects/alpha".into()), &here)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(shown.starts_with("# Alpha"), "{shown}");

        let run = RunId(uuid::Uuid::new_v4());
        let with_run = BrainAt {
            run: Some(run),
            ..here.clone()
        };
        brain
            .call(&BrainOp::Capture("Alpha\nneeds nightly".into()), &with_run)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        brain
            .call(&BrainOp::Capture("second".into()), &here)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let inbox = std::fs::read_to_string(dir.path().join("inbox.md")).unwrap_or_default();
        let lines: Vec<&str> = inbox.lines().collect();
        assert_eq!(lines.len(), 2, "{inbox}");
        assert!(lines[0].starts_with("- 20"), "{inbox}");
        assert!(
            lines[0].ends_with(&format!("(run {run}, proj): Alpha needs nightly")),
            "{inbox}"
        );
        assert!(lines[1].ends_with("(owner, proj): second"), "{inbox}");
    }

    #[tokio::test]
    async fn markdown_entry_and_inbox_are_configurable() {
        let dir = notes();
        let brain = named(
            Arc::new(MarkdownBrain::new(
                dir.path().into(),
                Some("README.md".into()),
                Some("captures/new.md".into()),
            )),
            DEFAULT_TIMEOUT,
        );
        let here = at(dir.path());
        let ctx = brain
            .call(&BrainOp::Context, &here)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(ctx, "readme\n");
        brain
            .call(&BrainOp::Capture("x".into()), &here)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(dir.path().join("captures/new.md").is_file());
    }

    #[tokio::test]
    async fn markdown_refuses_paths_outside_the_notes() {
        let dir = notes();
        let outside = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(outside.path().join("secret.md"), "secret")
            .unwrap_or_else(|e| panic!("{e}"));
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path().join("secret.md"), dir.path().join("link.md"))
            .unwrap_or_else(|e| panic!("{e}"));
        let brain = named(
            Arc::new(MarkdownBrain::new(dir.path().into(), None, None)),
            DEFAULT_TIMEOUT,
        );
        let here = at(dir.path());
        for id in [
            "../secret.md".to_owned(),
            "projects/../../secret.md".to_owned(),
            outside
                .path()
                .join("secret.md")
                .to_string_lossy()
                .into_owned(),
            "link.md".to_owned(),
            String::new(),
        ] {
            let r = brain.call(&BrainOp::Show(id.clone()), &here).await;
            assert!(matches!(r, Err(BrainError::Refused(_))), "{id}: {r:?}");
        }
        let escaping_inbox = named(
            Arc::new(MarkdownBrain::new(
                dir.path().into(),
                None,
                Some("../inbox.md".into()),
            )),
            DEFAULT_TIMEOUT,
        );
        let r = escaping_inbox
            .call(&BrainOp::Capture("x".into()), &here)
            .await;
        assert!(matches!(r, Err(BrainError::Refused(_))), "{r:?}");
        assert!(
            !dir.path()
                .parent()
                .unwrap_or(dir.path())
                .join("inbox.md")
                .exists()
        );
    }

    #[test]
    fn placeholders_are_substituted_once() {
        let run = RunId(uuid::Uuid::new_v4());
        let at = BrainAt {
            repo: "proj".into(),
            dir: "/path/to/proj".into(),
            run: Some(run),
        };
        let v = placeholders(&BrainOp::Find("{text} and {dir}".into()), &at);
        assert_eq!(substitute("--q={query}", &v), "--q={text} and {dir}");
        assert_eq!(
            substitute("{dir}/x {repo} {run}", &v),
            format!("/path/to/proj/x proj {run}")
        );
        assert_eq!(substitute("{id}{text}", &v), "");
        assert_eq!(substitute("{unknown} {", &v), "{unknown} {");
        assert_eq!(substitute("}{query", &v), "}{query");
    }

    /// A script run as `/bin/sh <script>` (macOS stalls on the first
    /// direct execution of a freshly written script).
    fn script(dir: &Path, name: &str, body: &str) -> String {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap_or_else(|e| panic!("{e}"));
        path.to_string_lossy().into_owned()
    }

    #[tokio::test]
    async fn command_brain_runs_argument_vectors_in_the_repository() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap_or_else(|e| panic!("{e}"));
        let echo = script(dir.path(), "echo.sh", "printf '%s|' \"$(pwd)\" \"$@\"");
        let sh = |rest: &[&str]| {
            let mut v = vec!["/bin/sh".to_owned(), echo.clone()];
            v.extend(rest.iter().map(|s| (*s).to_owned()));
            v
        };
        let brain = named(
            Arc::new(CommandBrain {
                context: sh(&["ctx", "{repo}"]),
                find: sh(&["find", "{query}"]),
                show: Vec::new(),
                capture: sh(&["cap", "{text}", "{run}"]),
            }),
            DEFAULT_TIMEOUT,
        );
        let here = at(&repo);
        let real = repo.canonicalize().unwrap_or(repo.clone());
        let out = brain
            .call(&BrainOp::Context, &here)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(out, format!("{}|ctx|proj|", real.display()));
        // A query with shell syntax is one argument, never interpreted.
        let out = brain
            .call(&BrainOp::Find("a b; rm -rf x $(id)".into()), &here)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(out, format!("{}|find|a b; rm -rf x $(id)|", real.display()));
        let out = brain
            .call(&BrainOp::Capture("hi".into()), &here)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(out, format!("{}|cap|hi||", real.display()));
        let r = brain.call(&BrainOp::Show("x".into()), &here).await;
        assert_eq!(r, Err(BrainError::Unsupported("show")));
    }

    #[tokio::test]
    async fn failures_timeouts_and_caps() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let fail = script(dir.path(), "fail.sh", "echo 'no scope here' >&2; exit 3");
        let slow = script(dir.path(), "slow.sh", "sleep 5; echo late");
        let big = script(
            dir.path(),
            "big.sh",
            "i=0; while [ $i -lt 4000 ]; do printf '0123456789abcdef0123456789abcdef'; i=$((i+1)); done",
        );
        let cmd = |s: &str| CommandBrain {
            context: vec!["/bin/sh".into(), s.to_owned()],
            find: vec!["/bin/sh".into(), s.to_owned()],
            show: Vec::new(),
            capture: Vec::new(),
        };
        let here = at(dir.path());

        let r = named(Arc::new(cmd(&fail)), DEFAULT_TIMEOUT)
            .call(&BrainOp::Context, &here)
            .await;
        match r {
            Err(BrainError::Failed(d)) => assert!(d.contains("no scope here"), "{d}"),
            other => panic!("{other:?}"),
        }

        let started = std::time::Instant::now();
        let r = named(Arc::new(cmd(&slow)), Duration::from_millis(300))
            .call(&BrainOp::Context, &here)
            .await;
        assert_eq!(r, Err(BrainError::Timeout(Duration::from_millis(300))));
        assert!(started.elapsed() < Duration::from_secs(3));

        // 128 000 bytes of output: context keeps 16 KiB, find 64 KiB.
        let b = named(Arc::new(cmd(&big)), DEFAULT_TIMEOUT);
        let ctx = b
            .call(&BrainOp::Context, &here)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(
            ctx.len() <= CONTEXT_CAP + 20 && ctx.ends_with("(truncated)\n"),
            "{}",
            ctx.len()
        );
        let found = b
            .call(&BrainOp::Find("x".into()), &here)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(
            found.len() > CONTEXT_CAP && found.len() <= OUTPUT_CAP + 20,
            "{}",
            found.len()
        );

        let missing = named(
            Arc::new(CliBrain::new(
                Some(dir.path().join("no-such-brain")),
                vec![],
            )),
            DEFAULT_TIMEOUT,
        )
        .call(&BrainOp::Context, &here)
        .await;
        assert!(matches!(missing, Err(BrainError::Failed(_))), "{missing:?}");
    }

    #[tokio::test]
    async fn the_brain_cli_gets_its_subcommands() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let fake = script(dir.path(), "brain.sh", "printf '%s,' \"$@\"");
        let brain = named(
            Arc::new(CliBrain::new(Some("/bin/sh".into()), vec![fake])),
            DEFAULT_TIMEOUT,
        );
        let here = at(dir.path());
        let call = |op: BrainOp| {
            let brain = &brain;
            let here = &here;
            async move {
                brain
                    .call(&op, here)
                    .await
                    .unwrap_or_else(|e| panic!("{e}"))
            }
        };
        assert_eq!(call(BrainOp::Context).await, "context,--hook,");
        assert_eq!(
            call(BrainOp::Find("two  words".into())).await,
            "find,two,words,"
        );
        assert_eq!(
            call(BrainOp::Show("project.x".into())).await,
            "show,project.x,"
        );
        assert_eq!(call(BrainOp::Capture("a b".into())).await, "capture,a b,");
    }

    #[test]
    fn config_is_checked() {
        let parse = |t: &str| -> Vec<BrainConfig> {
            #[derive(Deserialize)]
            struct C {
                brains: Vec<BrainConfig>,
            }
            toml::from_str::<C>(t)
                .unwrap_or_else(|e| panic!("{e}"))
                .brains
        };
        let ok = parse(
            r#"
            [[brains]]
            name = "me"
            kind = "brain"
            [[brains]]
            name = "notes"
            kind = "markdown"
            dir = "~/notes"
            repos = ["web"]
            [[brains]]
            name = "wiki"
            kind = "command"
            find = ["wiki", "search", "{query}"]
            "#,
        );
        let brains = Brains::from_config(&ok).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(brains.serving("web").len(), 3);
        assert_eq!(brains.serving("api").len(), 2);
        assert!(
            brains.summary().contains("notes (markdown, web)"),
            "{}",
            brains.summary()
        );

        for bad in [
            "[[brains]]\nname = \"x\"\nkind = \"markdown\"",
            "[[brains]]\nname = \"x\"\nkind = \"command\"",
            "[[brains]]\nname = \"x\"\nkind = \"oracle\"",
            "[[brains]]\nname = \"a b\"\nkind = \"brain\"",
            "[[brains]]\nname = \"x\"\nkind = \"brain\"\n[[brains]]\nname = \"x\"\nkind = \"brain\"",
        ] {
            assert!(Brains::from_config(&parse(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn operations_are_checked() {
        assert_eq!(
            BrainOp::parse("context", None, None, None),
            Ok(BrainOp::Context)
        );
        assert!(BrainOp::parse("find", Some("  ".into()), None, None).is_err());
        assert!(BrainOp::parse("show", None, None, None).is_err());
        assert!(BrainOp::parse("capture", None, None, Some("x".repeat(CAPTURE_MAX + 1))).is_err());
        assert!(BrainOp::parse("forget", None, None, None).is_err());
        assert_eq!(BrainOp::Find("x".into()).tool(), "brain.find");
    }
}
