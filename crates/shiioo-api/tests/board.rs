//! The board, `GET /v1/board`: every column's mapping from the log, follow-up
//! chains as one card, where work came from, the plan backlog and the
//! filters. The runs are written straight into the store, so each one
//! stands exactly where the test puts it; no worker drives them.

use serde_json::{Value, json};
use shiioo_api::{ApiOptions, ApiState, Routine, router};
use shiioo_core::{CallId, EventStore, ManualClock, Payload, RunId, Seq, WorkerId};
use shiioo_runtime::{AgentSpec, LocalMachine, ScriptedProvider, Toolbox, Worker, branch_for};
use shiioo_store::{MemoryStore, Notifying};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

const TOKEN: &str = "test-token";
const DAY: u64 = 24 * 3600 * 1000;

type Store = Notifying<MemoryStore<ManualClock>>;

fn git(repo: &Path, args: &[&str]) {
    let ok = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
        .args(args)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    assert!(ok, "git {args:?}");
}

fn spec(task: &str, repo: &Path, label: &str) -> Value {
    json!({
        "task": task,
        "agent": { "model": "" },
        "runtime": { "kind": "harness", "harness": "claude-code", "repo": repo, "repo_label": label },
    })
}

/// A run with `payloads` after its lease; no lease when `payloads` is None.
async fn run(store: &Store, spec: Value, payloads: Option<Vec<Payload>>) -> RunId {
    let id = store
        .create_run(spec)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    if let Some(payloads) = payloads {
        let lease = store
            .acquire_lease(id, WorkerId("board-test".into()), 3_600_000)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        if !payloads.is_empty() {
            store
                .append(&lease, Seq(2), payloads)
                .await
                .unwrap_or_else(|e| panic!("{e}"));
        }
    }
    id
}

fn completed() -> Option<Vec<Payload>> {
    Some(vec![Payload::RunCompleted {
        output: json!("done"),
    }])
}

struct Office {
    base: String,
    ids: BTreeMap<&'static str, RunId>,
    _dir: tempfile::TempDir,
}

async fn office() -> Office {
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
    let repo = dir.path().join("myproject");
    let other = dir.path().join("website");
    for r in [&repo, &other] {
        std::fs::create_dir_all(r).unwrap_or_else(|e| panic!("{e}"));
        git(r, &["init", "-q", "-b", "main"]);
        std::fs::write(r.join("README.md"), "demo\n").unwrap_or_else(|e| panic!("{e}"));
        git(r, &["add", "."]);
        git(r, &["commit", "-q", "-m", "init"]);
    }

    let now = u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0);
    let clock = ManualClock::at(now - 30 * DAY);
    let store = Arc::new(Notifying::new(MemoryStore::new(clock.clone())));
    let mut ids = BTreeMap::new();

    // A month ago: finished, so only counted.
    ids.insert(
        "old",
        run(
            &store,
            spec("An old chore", &repo, "myproject"),
            completed(),
        )
        .await,
    );
    clock.advance_ms(30 * DAY);

    ids.insert(
        "queued",
        run(&store, spec("Queued task", &repo, "myproject"), None).await,
    );
    let mut on_node = spec("Train the model", &repo, "myproject");
    on_node["machine"] = json!("spark");
    ids.insert("on_node", run(&store, on_node, None).await);
    ids.insert(
        "working",
        run(
            &store,
            spec("Fix the flaky test\nin tests/net.rs", &repo, "myproject"),
            Some(vec![]),
        )
        .await,
    );
    ids.insert(
        "approval",
        run(
            &store,
            spec("Release notes", &repo, "myproject"),
            Some(vec![Payload::ApprovalRequested {
                approval_id: "a1".into(),
                call_id: None,
                tool: "Bash".into(),
                input: json!({}),
                summary: "Bash: git push origin main".into(),
                expires_at: None,
            }]),
        )
        .await,
    );
    ids.insert(
        "parked",
        run(
            &store,
            spec("Ask me first", &repo, "myproject"),
            Some(vec![Payload::RunParked {
                waiting_for: "input".into(),
                wake_at: None,
            }]),
        )
        .await,
    );
    ids.insert(
        "attention",
        run(
            &store,
            spec("Send the mail", &repo, "myproject"),
            Some(vec![Payload::ToolOutcomeUnknown {
                call_id: CallId("c1".into()),
            }]),
        )
        .await,
    );
    ids.insert(
        "review",
        run(
            &store,
            spec("Bump dependencies", &repo, "myproject"),
            completed(),
        )
        .await,
    );
    ids.insert(
        "merged",
        run(&store, spec("Docs pass", &repo, "myproject"), completed()).await,
    );
    ids.insert(
        "failed",
        run(
            &store,
            spec("Broken build", &repo, "myproject"),
            Some(vec![Payload::RunFailed {
                reason: "tests failed".into(),
            }]),
        )
        .await,
    );
    ids.insert(
        "cancelled",
        run(
            &store,
            spec("Never mind", &repo, "myproject"),
            Some(vec![Payload::RunCancelled {
                reason: "by owner".into(),
            }]),
        )
        .await,
    );
    // A follow-up chain: the first run finished, its follow-up works.
    let first = run(
        &store,
        spec("Add the export button", &repo, "myproject"),
        completed(),
    )
    .await;
    let mut follow = spec("Also add a test", &repo, "myproject");
    follow["origin"] = json!({ "run": first, "seq": 2, "workspace": first });
    ids.insert("chain_first", first);
    ids.insert("chain_next", run(&store, follow, Some(vec![])).await);
    // Plans: one approved (its first issue taken up by the intake, the
    // second not yet), one waiting for approval.
    ids.insert(
        "planner",
        run(
            &store,
            spec("You are the chief of staff…", &repo, "myproject"),
            completed(),
        )
        .await,
    );
    ids.insert(
        "intake",
        run(
            &store,
            spec(
                "Work on GitHub issue #1: Add the CLI flag\nhttps://example.com/myproject/issues/1",
                &repo,
                "myproject",
            ),
            Some(vec![]),
        )
        .await,
    );
    ids.insert(
        "proposer",
        run(
            &store,
            spec("You are the chief of staff…", &repo, "myproject"),
            completed(),
        )
        .await,
    );
    ids.insert(
        "lone_issue",
        run(
            &store,
            spec("Work on GitHub issue #9: Typo in the README\nhttps://example.com/myproject/issues/9", &repo, "myproject"),
            Some(vec![]),
        )
        .await,
    );
    ids.insert(
        "routine",
        run(
            &store,
            spec("Write the nightly note.", &repo, "myproject"),
            Some(vec![]),
        )
        .await,
    );
    ids.insert(
        "elsewhere",
        run(
            &store,
            spec("Restyle the landing page", &other, "website"),
            Some(vec![]),
        )
        .await,
    );

    // The review run's branch has a commit HEAD lacks; the merged one's
    // branch is part of HEAD.
    git(&repo, &["branch", &branch_for(ids["review"])]);
    git(&repo, &["checkout", "-q", &branch_for(ids["review"])]);
    std::fs::write(repo.join("deps.txt"), "bumped\n").unwrap_or_else(|e| panic!("{e}"));
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "bump"]);
    git(&repo, &["checkout", "-q", "main"]);
    git(&repo, &["branch", &branch_for(ids["merged"])]);

    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).unwrap_or_else(|e| panic!("{e}"));
    let planner = ids["planner"].to_string();
    let proposer = ids["proposer"].to_string();
    let plans = json!({ "plans": {
        planner.clone(): {
            "run_id": planner, "repo": "myproject", "goal": "Ship v0.3", "created_at": now - DAY,
            "items": [{ "title": "Add the CLI flag" }, { "title": "Document it" }],
            "status": { "status": "approved", "issues": [
                "https://example.com/myproject/issues/1", "https://example.com/myproject/issues/2"] },
        },
        proposer.clone(): {
            "run_id": proposer, "repo": "myproject", "goal": "Faster builds", "created_at": now,
            "items": [{ "title": "Cache the toolchain" }],
            "status": { "status": "proposed" },
        },
    }});
    std::fs::write(data.join("plans.json"), plans.to_string()).unwrap_or_else(|e| panic!("{e}"));
    let routines = json!({ "runs": [{ "run": ids["routine"].to_string(), "routine": "nightly" }] });
    std::fs::write(data.join("routines-state.json"), routines.to_string())
        .unwrap_or_else(|e| panic!("{e}"));

    let machine = Arc::new(LocalMachine::in_memory(
        dir.path().join("ws"),
        Toolbox::builtin(),
    ));
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let factory_store = Arc::clone(&store);
    let mut repos = BTreeMap::new();
    repos.insert("myproject".to_owned(), repo);
    repos.insert("website".to_owned(), other);
    let state = ApiState::with_options(
        store,
        Arc::new(move || {
            Worker::new(
                Arc::clone(&factory_store),
                Arc::clone(&provider) as _,
                Arc::clone(&machine),
                "board-test",
            )
        }),
        TOKEN,
        AgentSpec {
            model: "scripted".into(),
            system: String::new(),
            tools: vec![],
            max_turns: 3,
        },
        ApiOptions {
            repos,
            routines: vec![Routine {
                name: "nightly".into(),
                schedule: "daily 02:00".into(),
                repo: Some("myproject".into()),
                role: None,
                employee: "auto".into(),
                machine: None,
                task: "Write the nightly note.".into(),
                enabled: true,
            }],
            data_dir: Some(data),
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
        ids,
        _dir: dir,
    }
}

async fn board(office: &Office, query: &str) -> (u16, Value) {
    let resp = reqwest::Client::new()
        .get(format!("{}/v1/board{query}", office.base))
        .bearer_auth(TOKEN)
        .send()
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let status = resp.status().as_u16();
    (status, resp.json().await.unwrap_or(Value::Null))
}

fn column<'a>(board: &'a Value, id: &str) -> &'a Value {
    board["columns"]
        .as_array()
        .and_then(|cols| cols.iter().find(|c| c["id"] == id))
        .unwrap_or_else(|| panic!("no column {id}: {board}"))
}

/// The card for `run`, wherever it is: (column, card).
fn find(board: &Value, run: RunId) -> Option<(&str, &Value)> {
    for col in board["columns"].as_array()? {
        for card in col["cards"].as_array()? {
            if card["run"] == run.to_string() {
                return Some((col["id"].as_str()?, card));
            }
        }
    }
    None
}

#[tokio::test]
async fn columns_follow_the_log() {
    let office = office().await;
    let (status, b) = board(&office, "").await;
    assert_eq!(status, 200, "{b}");
    let order: Vec<&str> = b["columns"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["id"].as_str())
        .collect();
    assert_eq!(
        order,
        [
            "backlog",
            "queued",
            "working",
            "needs_you",
            "review",
            "done",
            "stopped"
        ]
    );

    let at = |name: &str| {
        find(&b, office.ids[name]).unwrap_or_else(|| panic!("no card for {name}: {b}"))
    };
    let expect = [
        ("queued", "queued"),
        ("on_node", "queued"),
        ("working", "working"),
        ("approval", "needs_you"),
        ("parked", "needs_you"),
        ("attention", "needs_you"),
        ("review", "review"),
        ("merged", "done"),
        ("failed", "stopped"),
        ("cancelled", "stopped"),
        ("chain_next", "working"),
        ("planner", "done"),
        ("proposer", "needs_you"),
        ("intake", "working"),
        ("routine", "working"),
        ("elsewhere", "working"),
    ];
    for (name, col) in expect {
        assert_eq!(at(name).0, col, "{name}: {}", at(name).1);
    }

    // What each card says.
    assert_eq!(at("queued").1["detail"], "waiting for a worker");
    assert_eq!(at("on_node").1["detail"], "waiting for spark");
    assert_eq!(at("on_node").1["machine"], "spark");
    let working = at("working").1;
    assert_eq!(working["title"], "Fix the flaky test");
    assert_eq!(working["repo"], "myproject");
    assert_eq!(working["runtime"], "claude-code");
    assert_eq!(working["state"], "open");
    assert_eq!(working["branch"], branch_for(office.ids["working"]));
    assert_eq!(working["origin"]["kind"], "direct");
    assert_eq!(at("approval").1["detail"], "Bash: git push origin main");
    assert_eq!(at("approval").1["state"], "waiting_approval");
    assert_eq!(at("parked").1["detail"], "waiting for your reply");
    assert_eq!(at("failed").1["detail"], "tests failed");
    let proposer = at("proposer").1;
    assert_eq!(proposer["title"], "Plan: Faster builds");
    assert_eq!(proposer["state"], "proposed");
    assert_eq!(proposer["origin"]["kind"], "plan");
    assert!(
        proposer["detail"]
            .as_str()
            .is_some_and(|d| d.contains("approval")),
        "{proposer}"
    );

    // Where work came from.
    let intake = at("intake").1;
    assert_eq!(intake["title"], "Add the CLI flag");
    assert_eq!(intake["origin"]["kind"], "plan");
    assert_eq!(intake["origin"]["issue"], 1);
    assert_eq!(intake["origin"]["plan"], office.ids["planner"].to_string());
    let lone = at("lone_issue").1;
    assert_eq!(lone["origin"]["kind"], "issue");
    assert_eq!(lone["origin"]["label"], "issue #9");
    assert_eq!(at("routine").1["origin"]["label"], "routine nightly");

    // A follow-up chain is one card: the newest run, the first one's title.
    assert!(find(&b, office.ids["chain_first"]).is_none(), "{b}");
    let chain = at("chain_next").1;
    assert_eq!(chain["title"], "Add the export button");
    assert_eq!(
        chain["runs"],
        json!([office.ids["chain_first"], office.ids["chain_next"]])
    );

    // The backlog: the plan's second issue, which no run took up.
    let backlog = column(&b, "backlog")["cards"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(backlog.len(), 1, "{backlog:?}");
    assert_eq!(backlog[0]["title"], "Document it");
    assert_eq!(backlog[0]["origin"]["issue"], 2);
    assert!(backlog[0].get("run").is_none());

    // Done keeps a week; the rest is counted.
    assert!(find(&b, office.ids["old"]).is_none());
    assert_eq!(column(&b, "done")["older"], 1);
    assert_eq!(b["repos"], json!(["myproject", "website"]));
    assert_eq!(b["plans"].as_array().map(Vec::len), Some(2));
}

#[tokio::test]
async fn filters_by_repository_and_plan() {
    let office = office().await;

    let (status, b) = board(&office, "?repo=website").await;
    assert_eq!(status, 200);
    let cards: Vec<&Value> = b["columns"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|c| c["cards"].as_array().into_iter().flatten())
        .collect();
    assert_eq!(cards.len(), 1, "{b}");
    assert_eq!(cards[0]["run"], office.ids["elsewhere"].to_string());
    assert_eq!(b["repo"], "website");

    let planner = office.ids["planner"].to_string();
    let (status, b) = board(&office, &format!("?plan={}", &planner[..8])).await;
    assert_eq!(status, 200, "{b}");
    assert_eq!(b["plan"]["id"], planner);
    assert_eq!(b["plan"]["goal"], "Ship v0.3");
    assert_eq!(b["plan"]["items"], 2);
    assert_eq!(b["plan"]["done"], 0);
    assert_eq!(b["plan"]["progress"], json!({ "backlog": 1, "working": 1 }));
    let ids: Vec<String> = b["columns"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|c| c["cards"].as_array().into_iter().flatten())
        .filter_map(|c| c["id"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        ids.len(),
        3,
        "the plan run, its started item, its backlog: {ids:?}"
    );
    assert!(ids.contains(&planner));
    assert!(ids.contains(&office.ids["intake"].to_string()));
    assert!(ids.contains(&format!("plan:{planner}:1")));

    let (status, _) = board(&office, "?plan=zzzzzzzz").await;
    assert_eq!(status, 404);
    let (status, _) = board(&office, "?plan=ab").await;
    assert_eq!(status, 404);

    let resp = reqwest::Client::new()
        .get(format!("{}/v1/board", office.base))
        .send()
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(resp.status(), 401);
}
