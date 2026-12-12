//! Local brains over HTTP: context injected when a run starts, lookups and
//! captures through `/v1/brain/{op}` judged by the rules, the repository
//! always taken from the run.

use serde_json::{Value, json};
use shiioo_api::brains::{BrainAt, BrainError, CommandBrain, MarkdownBrain};
use shiioo_api::{ApiOptions, ApiState, BoxFuture, BrainOp, BrainSource, Brains, router};
use shiioo_core::SystemClock;
use shiioo_rules::{Decision, Rule, RuleSet};
use shiioo_runtime::{AgentSpec, LocalMachine, Toolbox, UnconfiguredProvider, Worker};
use shiioo_store::{MemoryStore, Notifying};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const TOKEN: &str = "test-token";
const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../shiioo-runtime/tests/fixtures/claude-code-read.jsonl"
);

/// A brain that fails or hangs, for checking that runs start without it.
struct Broken {
    hang: bool,
}

impl BrainSource for Broken {
    fn kind(&self) -> &'static str {
        "broken"
    }
    fn call<'a>(
        &'a self,
        _: &'a BrainOp,
        _: &'a BrainAt,
    ) -> BoxFuture<'a, Result<String, BrainError>> {
        Box::pin(async move {
            if self.hang {
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
            Err(BrainError::Failed("the brain is down".into()))
        })
    }
}

struct Office {
    base: String,
    http: reqwest::Client,
    /// The repository labelled `proj`, and one labelled `other`.
    repo: PathBuf,
    other: PathBuf,
    notes: PathBuf,
    dir: tempfile::TempDir,
}

async fn git(dir: &Path, args: &[&str]) {
    let status = tokio::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .status()
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(status.success(), "git {args:?}");
}

async fn init_repo(repo: &Path) {
    std::fs::create_dir_all(repo).unwrap_or_else(|e| panic!("{e}"));
    git(repo, &["init", "-q", "-b", "main"]).await;
    git(repo, &["config", "user.email", "t@example.com"]).await;
    git(repo, &["config", "user.name", "t"]).await;
    std::fs::write(repo.join("README.md"), "hello\n").unwrap_or_else(|e| panic!("{e}"));
    git(repo, &["add", "."]).await;
    git(repo, &["commit", "-q", "-m", "init"]).await;
}

/// An office with repositories `proj` and `other`, a markdown brain
/// `notes` serving `proj`, a command brain `here` serving every repository
/// (its context says where it ran), and whatever `extra` adds.
async fn office(rules: RuleSet, extra: impl FnOnce(&mut Brains)) -> Office {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let repo = dir.path().join("proj");
    let other = dir.path().join("other");
    init_repo(&repo).await;
    init_repo(&other).await;
    let notes = dir.path().join("notes");
    std::fs::create_dir_all(&notes).unwrap_or_else(|e| panic!("{e}"));
    std::fs::write(
        notes.join("INDEX.md"),
        "# Notes\nThe proj release needs a tag.\n",
    )
    .unwrap_or_else(|e| panic!("{e}"));
    std::fs::write(
        notes.join("deploy.md"),
        "# Deploy\nDeploys go through the staging release.\n",
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let here = dir.path().join("here.sh");
    std::fs::write(&here, "#!/bin/sh\nprintf 'ran in %s' \"$(pwd -P)\"\n")
        .unwrap_or_else(|e| panic!("{e}"));

    let mut brains = Brains::default();
    brains
        .add(
            "notes",
            Some(vec!["proj".into()]),
            Duration::from_secs(10),
            Arc::new(MarkdownBrain::new(notes.clone(), None, None)),
        )
        .unwrap_or_else(|e| panic!("{e}"));
    let sh = vec!["/bin/sh".to_owned(), here.to_string_lossy().into_owned()];
    brains
        .add(
            "here",
            None,
            Duration::from_secs(10),
            Arc::new(CommandBrain {
                context: sh.clone(),
                find: sh,
                show: Vec::new(),
                capture: Vec::new(),
            }),
        )
        .unwrap_or_else(|e| panic!("{e}"));
    extra(&mut brains);

    let store = Arc::new(Notifying::new(MemoryStore::new(SystemClock)));
    let worktrees = dir.path().join("worktrees");
    let machine = Arc::new(
        LocalMachine::in_memory(dir.path().join("ws"), Toolbox::builtin())
            .with_worktrees(&worktrees),
    );
    let factory_store = Arc::clone(&store);
    let state = ApiState::with_options(
        store,
        Arc::new(move || {
            Worker::new(
                Arc::clone(&factory_store),
                Arc::new(UnconfiguredProvider),
                Arc::clone(&machine),
                "brains-test",
            )
        }),
        TOKEN,
        AgentSpec {
            model: String::new(),
            system: String::new(),
            tools: vec![],
            max_turns: 5,
        },
        ApiOptions {
            rules,
            repos: BTreeMap::from([
                ("proj".to_owned(), repo.clone()),
                ("other".to_owned(), other.clone()),
            ]),
            worktrees: Some(worktrees),
            brains,
            ..ApiOptions::default()
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap_or_else(|e| panic!("bind: {e}"));
    let addr = listener.local_addr().unwrap_or_else(|e| panic!("{e}"));
    tokio::spawn(async move {
        axum::serve(listener, router(state)).await.ok();
    });
    Office {
        base: format!("http://{addr}"),
        http: reqwest::Client::new(),
        repo,
        other,
        notes,
        dir,
    }
}

impl Office {
    /// A fake Claude Code: the fixture's init line, `body`, a result line.
    fn harness(&self, body: &str) -> PathBuf {
        let script = self
            .dir
            .path()
            .join(format!("claude-{}", uuid::Uuid::new_v4()));
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nhead -n 1 '{FIXTURE}'\n{body}\n\
                 printf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\
                 \"result\":\"done\",\"session_id\":\"s1\",\"total_cost_usd\":0,\"usage\":{{}},\
                 \"permission_denials\":[]}}'\n"
            ),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        script
    }

    async fn start(&self, repo: &Path, system: &str, body: &str) -> String {
        let script = self.harness(body);
        let created: Value = self
            .http
            .post(format!("{}/v1/runs", self.base))
            .bearer_auth(TOKEN)
            .json(&json!({
                "task": "work",
                "agent": { "system": system },
                "runtime": { "kind": "harness", "harness": "claude-code", "repo": repo, "binary": "/bin/sh", "binary_args": [script] }
            }))
            .send()
            .await
            .unwrap_or_else(|e| panic!("{e}"))
            .json()
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        created["id"]
            .as_str()
            .unwrap_or_else(|| panic!("{created}"))
            .to_owned()
    }

    async fn events(&self, run: &str) -> Vec<Value> {
        self.http
            .get(format!("{}/v1/runs/{run}/events", self.base))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap_or_else(|e| panic!("{e}"))
            .json()
            .await
            .unwrap_or_else(|e| panic!("{e}"))
    }

    async fn system(&self, run: &str) -> String {
        let events = self.events(run).await;
        events[0]["payload"]["spec"]["agent"]["system"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    async fn brain(&self, op: &str, body: Value) -> (u16, Value) {
        let resp = self
            .http
            .post(format!("{}/v1/brain/{op}", self.base))
            .bearer_auth(TOKEN)
            .json(&body)
            .send()
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let status = resp.status().as_u16();
        (status, resp.json().await.unwrap_or(Value::Null))
    }

    async fn wait_state(&self, run: &str, want: &str) -> Value {
        let mut view = Value::Null;
        for _ in 0..200 {
            view = self
                .http
                .get(format!("{}/v1/runs/{run}", self.base))
                .bearer_auth(TOKEN)
                .send()
                .await
                .unwrap_or_else(|e| panic!("{e}"))
                .json()
                .await
                .unwrap_or_else(|e| panic!("{e}"));
            if view["status"]["state"] == want {
                return view;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("run {run} never reached {want}: {view}");
    }
}

fn real(p: &Path) -> String {
    p.canonicalize()
        .unwrap_or_else(|_| p.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

#[tokio::test]
async fn a_new_run_gets_the_brains_context_from_its_repository() {
    let office = office(RuleSet::defaults(), |_| {}).await;
    let run = office.start(&office.repo, "Be brief.", "sleep 0").await;
    let system = office.system(&run).await;
    // The owner's instructions first, then each brain under its heading.
    assert!(
        system.starts_with("Be brief.\n\n# Context from the office's brains"),
        "{system}"
    );
    assert!(
        system.contains("## Brain: notes\n\n# Notes\nThe proj release needs a tag."),
        "{system}"
    );
    // Run in the repository's main checkout, not the run's worktree.
    assert!(
        system.contains(&format!("## Brain: here\n\nran in {}", real(&office.repo))),
        "{system}"
    );
    assert!(system.contains("`shiioo brain find <words>`"), "{system}");
    assert!(system.contains("(notes, here)"), "{system}");

    // `notes` serves proj only.
    let run = office.start(&office.other, "", "sleep 0").await;
    let system = office.system(&run).await;
    assert!(
        system.starts_with("# Context from the office's brains"),
        "{system}"
    );
    assert!(!system.contains("## Brain: notes"), "{system}");
    assert!(
        system.contains(&format!("ran in {}", real(&office.other))),
        "{system}"
    );
}

#[tokio::test]
async fn a_failing_or_slow_brain_does_not_stop_the_run() {
    let office = office(RuleSet::defaults(), |b| {
        b.add(
            "down",
            None,
            Duration::from_secs(10),
            Arc::new(Broken { hang: false }),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        b.add(
            "slow",
            None,
            Duration::from_millis(300),
            Arc::new(Broken { hang: true }),
        )
        .unwrap_or_else(|e| panic!("{e}"));
    })
    .await;
    let started = std::time::Instant::now();
    let run = office.start(&office.repo, "", "sleep 0").await;
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    let system = office.system(&run).await;
    assert!(
        system.contains("## Brain: down\n\n(unavailable when the run started: the brain is down; the run started without it)"),
        "{system}"
    );
    assert!(
        system.contains(
            "## Brain: slow\n\n(unavailable when the run started: no answer within 300ms"
        ),
        "{system}"
    );
    assert!(system.contains("The proj release needs a tag."), "{system}");
    office.wait_state(&run, "completed").await;
}

#[tokio::test]
async fn follow_ups_do_not_fetch_the_context_again() {
    let office = office(RuleSet::defaults(), |_| {}).await;
    let run = office.start(&office.repo, "", "sleep 0").await;
    office.wait_state(&run, "completed").await;
    let first = office.system(&run).await;
    let created: Value = office
        .http
        .post(format!("{}/v1/runs/{run}/follow-up", office.base))
        .bearer_auth(TOKEN)
        .json(&json!({ "text": "and the docs" }))
        .send()
        .await
        .unwrap_or_else(|e| panic!("{e}"))
        .json()
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let follow = created["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{created}"));
    assert_eq!(office.system(follow).await, first);
}

#[tokio::test]
async fn lookups_and_captures_from_a_run_go_through_the_rules() {
    let office = office(RuleSet::defaults(), |_| {}).await;
    let run = office.start(&office.repo, "", "sleep 20").await;
    office.wait_state(&run, "open").await;

    // Both brains serve proj; find asks both.
    let (status, answer) = office
        .brain("find", json!({ "run": run, "query": "release" }))
        .await;
    assert_eq!(status, 200, "{answer}");
    let output = answer["output"].as_str().unwrap_or_default();
    assert!(output.contains("## notes\n\nINDEX.md:2: The proj release needs a tag.\ndeploy.md:2: Deploys go through the staging release."), "{output}");
    assert!(
        output.contains(&format!("## here\n\nran in {}", real(&office.repo))),
        "{output}"
    );

    let (status, answer) = office
        .brain(
            "find",
            json!({ "run": run, "brain": "notes", "query": "deploy staging" }),
        )
        .await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(
        answer["output"],
        "deploy.md:2: Deploys go through the staging release."
    );
    assert_eq!(answer["brains"], json!(["notes"]));

    let (status, answer) = office
        .brain("show", json!({ "run": run, "id": "deploy" }))
        .await;
    assert_eq!(status, 200, "{answer}");
    assert!(
        answer["output"]
            .as_str()
            .unwrap_or_default()
            .starts_with("# Deploy"),
        "{answer}"
    );
    let (status, answer) = office
        .brain("show", json!({ "run": run, "id": "../proj/README.md" }))
        .await;
    assert_eq!(status, 400, "{answer}");

    let (status, answer) = office
        .brain(
            "capture",
            json!({ "run": run, "text": "Releases need a tag first." }),
        )
        .await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["brains"], json!(["notes"]));
    let inbox = std::fs::read_to_string(office.notes.join("inbox.md")).unwrap_or_default();
    assert!(
        inbox.contains(&format!("(run {run}, proj): Releases need a tag first.")),
        "{inbox}"
    );

    let events = office.events(&run).await;
    let decisions: Vec<&str> = events
        .iter()
        .filter(|e| e["payload"]["type"] == "policy_decision")
        .filter_map(|e| e["payload"]["tool"].as_str())
        .collect();
    assert_eq!(
        decisions,
        vec![
            "brain.find",
            "brain.find",
            "brain.show",
            "brain.show",
            "brain.capture"
        ]
    );
    let captured = events
        .iter()
        .find(|e| e["payload"]["type"] == "brain_captured")
        .unwrap_or_else(|| panic!("{events:?}"));
    assert_eq!(captured["payload"]["brain"], "notes");
    assert_eq!(captured["payload"]["text"], "Releases need a tag first.");
}

#[tokio::test]
async fn the_repository_comes_from_the_run_never_the_request() {
    let office = office(RuleSet::defaults(), |_| {}).await;
    let run = office.start(&office.other, "", "sleep 20").await;
    office.wait_state(&run, "open").await;

    // A run on `other` cannot name `proj`, nor reach `notes`, which serves proj only.
    let (status, answer) = office
        .brain(
            "find",
            json!({ "run": run, "repo": "proj", "query": "release" }),
        )
        .await;
    assert_eq!(status, 400, "{answer}");
    let (status, answer) = office
        .brain(
            "find",
            json!({ "run": run, "brain": "notes", "query": "release" }),
        )
        .await;
    assert_eq!(status, 403, "{answer}");
    let (status, answer) = office
        .brain("find", json!({ "run": run, "query": "release" }))
        .await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["brains"], json!(["here"]));
    assert_eq!(answer["output"], format!("ran in {}", real(&office.other)));
    // `here` cannot capture, and nothing else serves `other`.
    let (status, answer) = office
        .brain("capture", json!({ "run": run, "text": "x" }))
        .await;
    assert_eq!(status, 400, "{answer}");
    let (status, _) = office
        .brain(
            "find",
            json!({ "run": run, "brain": "nobody", "query": "x" }),
        )
        .await;
    assert_eq!(status, 404);

    // The owner names a configured repository; nothing else.
    let (status, answer) = office
        .brain("context", json!({ "repo": "proj", "brain": "notes" }))
        .await;
    assert_eq!(status, 200, "{answer}");
    assert!(
        answer["output"]
            .as_str()
            .unwrap_or_default()
            .starts_with("# Notes"),
        "{answer}"
    );
    let (status, _) = office.brain("context", json!({})).await;
    assert_eq!(status, 400);
    let (status, _) = office.brain("context", json!({ "repo": "/etc" })).await;
    assert_eq!(status, 404);
    let (status, _) = office.brain("forget", json!({ "repo": "proj" })).await;
    assert_eq!(status, 400);
}

#[tokio::test]
async fn the_owners_rules_can_deny_or_ask() {
    let mut rules = RuleSet::defaults();
    let deny = |tool: &str, decision: Decision| Rule {
        tool: vec![tool.into()],
        command: None,
        path: None,
        repo: None,
        decision,
        reason: Some("owner's choice".into()),
    };
    rules.rules.insert(0, deny("brain.find", Decision::Deny));
    rules.rules.insert(0, deny("brain.capture", Decision::Ask));
    let office = office(rules, |_| {}).await;
    let run = office.start(&office.repo, "", "sleep 20").await;
    office.wait_state(&run, "open").await;

    let (status, answer) = office
        .brain("find", json!({ "run": run, "query": "release" }))
        .await;
    assert_eq!(status, 403, "{answer}");

    // An asked capture waits for the owner; denied, nothing is written.
    let base = office.base.clone();
    let run_for_capture = run.clone();
    let capture = tokio::spawn(async move {
        reqwest::Client::new()
            .post(format!("{base}/v1/brain/capture"))
            .bearer_auth(TOKEN)
            .json(&json!({ "run": run_for_capture, "text": "secret plan" }))
            .send()
            .await
            .unwrap_or_else(|e| panic!("{e}"))
            .status()
            .as_u16()
    });
    let view = office.wait_state(&run, "waiting_approval").await;
    let summary = view["status"]["summary"].as_str().unwrap_or_default();
    assert!(
        summary.starts_with("brain.capture: secret plan"),
        "{summary}"
    );
    let approval = view["status"]["approval_id"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    office
        .http
        .post(format!("{}/v1/approvals/{approval}", office.base))
        .bearer_auth(TOKEN)
        .json(&json!({ "decision": "deny" }))
        .send()
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(capture.await.unwrap_or_else(|e| panic!("{e}")), 403);
    assert!(!office.notes.join("inbox.md").exists());
}

/// The `shiioo` a container run gets: a shell script calling the API with
/// curl and jq. Runs it on this machine against the test office.
#[tokio::test]
async fn the_container_shim_speaks_the_same_api() {
    let have = |tool: &str| {
        std::process::Command::new(tool)
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    };
    if !have("curl") || !have("jq") {
        eprintln!("skipped: needs curl and jq");
        return;
    }
    let office = office(RuleSet::defaults(), |_| {}).await;
    let run = office.start(&office.repo, "", "sleep 20").await;
    office.wait_state(&run, "open").await;
    let shim = office.dir.path().join("shiioo-shim");
    std::fs::write(&shim, shiioo_runtime::sandbox::container::SHIIOO_SHIM)
        .unwrap_or_else(|e| panic!("{e}"));
    // Async: the office answers on this test's own runtime.
    let shiioo = async |args: &[&str]| {
        let out = tokio::process::Command::new("/bin/sh")
            .arg(&shim)
            .args(args)
            .env("SHIIOO_SERVER_URL", &office.base)
            .env("SHIIOO_API_TOKEN", TOKEN)
            .env("SHIIOO_RUN_ID", &run)
            .output()
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let (code, out, err) =
        shiioo(&["brain", "find", "--brain", "notes", "deploy", "staging"]).await;
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(
        out,
        "deploy.md:2: Deploys go through the staging release.\n"
    );
    let (code, out, err) = shiioo(&[
        "brain",
        "capture",
        "--brain=notes",
        "it's \"quoted\"; $(not run)",
    ])
    .await;
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(out, "captured in inbox.md\n");
    let inbox = std::fs::read_to_string(office.notes.join("inbox.md")).unwrap_or_default();
    assert!(
        inbox.ends_with("proj): it's \"quoted\"; $(not run)\n"),
        "{inbox}"
    );
    let (code, _, err) = shiioo(&["brain", "show", "../x"]).await;
    assert_eq!(code, Some(1));
    assert!(err.starts_with("shiioo brain show: brain notes:"), "{err}");
    let (code, _, _) = shiioo(&["mail", "send"]).await;
    assert_eq!(code, Some(2));
    let (code, _, _) = shiioo(&["brain", "find"]).await;
    assert_eq!(code, Some(2));
}
