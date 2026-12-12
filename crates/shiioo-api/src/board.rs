//! The board: every piece of work by where it stands, derived from the
//! record on each request (`docs/design/board.md`).
//!
//! Columns follow run state, so a card moves by itself when its run's log
//! moves; there is nothing to drag. A follow-up chain is one card showing
//! its newest run. Where a run came from (an issue, a plan, a routine, a
//! follow-up) is read from its log and the office's own books
//! (`plans.json`, `routines-state.json`); whether finished work still
//! awaits review is the same check as the morning report's (a `shiioo/*`
//! branch with commits HEAD lacks). Nothing here calls GitHub.

use crate::plans::{Plan, PlanStatus};
use crate::{ApiError, ApiState, RunView, lock, run_spec, view_of};
use axum::Json;
use axum::extract::{Query, State};
use serde::{Deserialize, Serialize};
use shiioo_core::{EventStore, Payload, RunId, Seq};
use shiioo_runtime::{RunStatus, Runtime};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

/// Done and Stopped show this much history; older cards are only counted.
pub const RECENT_MS: u64 = 7 * 24 * 3600 * 1000;

/// A column, in the order the desk lays them out left to right.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnId {
    /// Approved plan items whose issue no run has taken up yet.
    Backlog,
    /// Created, no worker has picked it up yet (capacity, a machine).
    Queued,
    Working,
    /// An approval, a question, a parked run, a plan to approve.
    NeedsYou,
    /// Finished, with a branch that has commits HEAD does not.
    Review,
    /// Finished and merged, or nothing to merge.
    Done,
    /// Failed or cancelled.
    Stopped,
}

impl ColumnId {
    pub const ALL: [ColumnId; 7] = [
        ColumnId::Backlog,
        ColumnId::Queued,
        ColumnId::Working,
        ColumnId::NeedsYou,
        ColumnId::Review,
        ColumnId::Done,
        ColumnId::Stopped,
    ];

    pub fn title(self) -> &'static str {
        match self {
            ColumnId::Backlog => "Backlog",
            ColumnId::Queued => "Queued",
            ColumnId::Working => "Working",
            ColumnId::NeedsYou => "Needs you",
            ColumnId::Review => "Review",
            ColumnId::Done => "Done",
            ColumnId::Stopped => "Stopped",
        }
    }

    /// Columns that keep only recent cards.
    fn recent_only(self) -> bool {
        matches!(self, ColumnId::Done | ColumnId::Stopped)
    }

    /// Oldest first where order means "next in line", newest first where
    /// it means "what just happened".
    fn oldest_first(self) -> bool {
        matches!(
            self,
            ColumnId::Backlog | ColumnId::Queued | ColumnId::NeedsYou | ColumnId::Review
        )
    }
}

/// Where a card's work came from.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Origin {
    /// `direct` (a task you gave: Telegram, the desk, the CLI), `issue`
    /// (the intake), `plan` (a planning run, or an issue a plan created),
    /// `routine`.
    pub kind: String,
    /// The chip's text: `issue #12`, `plan 1a2b3c4d · #12`, `routine nightly`.
    pub label: String,
    /// The plan's id (its planning run), for `plan` cards.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub routine: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Card {
    /// The newest run's id, or `plan:<plan>:<item>` for a backlog item.
    pub id: String,
    /// The run a click opens: the newest of the chain. None in the backlog.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<RunId>,
    pub column: ColumnId,
    /// The first line of the task (the issue's or plan's title where
    /// there is one).
    pub title: String,
    /// The newest run's state (`open`, `waiting_approval`, …), `backlog`
    /// for a plan item, `proposed` for a plan awaiting approval.
    pub state: String,
    /// What it waits for, why it stopped, where it queues.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    /// The node it is addressed to; None on the office's own machine.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub origin: Origin,
    /// Every run of a follow-up chain, oldest first (one for most cards).
    pub runs: Vec<RunId>,
    pub created_at: u64,
    pub updated_at: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Column {
    pub id: ColumnId,
    pub title: &'static str,
    pub cards: Vec<Card>,
    /// Cards left out for being older than a week (Done and Stopped).
    pub older: usize,
}

/// A plan in the filter list, and with its progress when filtered.
#[derive(Clone, Debug, Default, Serialize)]
pub struct PlanSummary {
    pub id: String,
    pub short: String,
    pub repo: String,
    pub goal: String,
    /// `planning`, `proposed`, `approved`, `failed`.
    pub status: String,
    pub items: usize,
    /// Per column, how many of the plan's items are there (all history,
    /// not only the recent week).
    pub progress: BTreeMap<ColumnId, usize>,
    /// Items finished: in Done or Review.
    pub done: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct Board {
    pub generated_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// The plan the board is filtered to, with its progress.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<PlanSummary>,
    pub columns: Vec<Column>,
    /// Every repository with work on the board, for the filter.
    pub repos: Vec<String>,
    /// Every plan, newest first, for the filter.
    pub plans: Vec<PlanSummary>,
}

impl Board {
    pub fn column(&self, id: ColumnId) -> Option<&Column> {
        self.columns.iter().find(|c| c.id == id)
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct BoardQuery {
    /// A repository label.
    #[serde(default)]
    pub repo: Option<String>,
    /// A plan id or a prefix of 4+ characters.
    #[serde(default)]
    pub plan: Option<String>,
}

/// One run as the board reads it.
struct Entry {
    view: RunView,
    /// The run whose worktree and branch the chain shares.
    workspace: RunId,
    /// The repository's path on the office machine, for the review check.
    repo_path: Option<PathBuf>,
    /// A worker has held its lease at least once.
    picked_up: bool,
}

/// `Work on GitHub issue #12: title` (the intake's task, first line).
fn intake_issue(task: &str) -> Option<(u64, String)> {
    let line = task.lines().next()?;
    let rest = line.strip_prefix("Work on GitHub issue #")?;
    let (number, title) = rest.split_once(':')?;
    Some((number.trim().parse().ok()?, title.trim().to_owned()))
}

/// The issue number at the end of an issue URL.
fn issue_number(url: &str) -> Option<u64> {
    url.trim_end_matches('/').rsplit('/').next()?.parse().ok()
}

fn first_line(task: &str) -> String {
    let line = task
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    match line.char_indices().nth(140) {
        Some((i, _)) => format!("{}…", &line[..i]),
        None => line.to_owned(),
    }
}

fn short(id: &str) -> &str {
    &id[..8.min(id.len())]
}

fn plan_status(plan: &Plan) -> &'static str {
    match plan.status {
        PlanStatus::Planning => "planning",
        PlanStatus::Proposed => "proposed",
        PlanStatus::Approved { .. } => "approved",
        PlanStatus::Failed { .. } => "failed",
    }
}

fn summary(plan: &Plan) -> PlanSummary {
    PlanSummary {
        id: plan.run_id.clone(),
        short: short(&plan.run_id).to_owned(),
        repo: plan.repo.clone(),
        goal: plan.goal.clone(),
        status: plan_status(plan).to_owned(),
        items: plan.items.len(),
        ..PlanSummary::default()
    }
}

/// The column a finished-or-not run belongs in, and why, before the
/// review check (`Completed` comes back as Done).
fn column_of(entry: &Entry, plan: Option<&Plan>) -> (ColumnId, Option<String>) {
    match &entry.view.status {
        RunStatus::Open if !entry.picked_up => (
            ColumnId::Queued,
            Some(match &entry.view.machine {
                Some(m) => format!("waiting for {m}"),
                None => "waiting for a worker".to_owned(),
            }),
        ),
        RunStatus::Open => (ColumnId::Working, None),
        RunStatus::TakenOver { .. } => (
            ColumnId::Working,
            Some("you are at the keyboard".to_owned()),
        ),
        RunStatus::WaitingApproval { summary, .. } => (ColumnId::NeedsYou, Some(summary.clone())),
        RunStatus::NeedsAttention { reason } => (ColumnId::NeedsYou, Some(reason.clone())),
        RunStatus::Parked { waiting_for } => (
            ColumnId::NeedsYou,
            Some(if waiting_for == "input" {
                "waiting for your reply".to_owned()
            } else {
                format!("waiting for {waiting_for}")
            }),
        ),
        RunStatus::Completed { .. } => match plan.map(|p| &p.status) {
            Some(PlanStatus::Proposed) => (
                ColumnId::NeedsYou,
                Some(format!(
                    "plan awaiting your approval: {} item(s)",
                    plan.map_or(0, |p| p.items.len())
                )),
            ),
            Some(PlanStatus::Failed { reason }) => (ColumnId::Stopped, Some(reason.clone())),
            _ => (ColumnId::Done, None),
        },
        RunStatus::Failed { reason } | RunStatus::Cancelled { reason } => {
            (ColumnId::Stopped, Some(reason.clone()))
        }
    }
}

impl<S: EventStore + 'static> ApiState<S> {
    /// The board, filtered by repository label and plan (id or prefix).
    pub async fn board(&self, query: &BoardQuery) -> Result<Board, ApiError> {
        let now = crate::routines::now_ms();
        let plans: Vec<Plan> = self.plans_list();
        let plan_filter = match query.plan.as_deref().map(str::trim) {
            Some(p) if !p.is_empty() => Some(
                lock(&self.plans)
                    .find(p)
                    .map(|plan| plan.run_id.clone())
                    .map_err(ApiError::NotFound)?,
            ),
            _ => None,
        };
        let repo_filter = query
            .repo
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty());

        // Every run, read once.
        let mut entries = Vec::new();
        for run_id in self.store.list_runs().await? {
            let Ok(log) = self.store.read(run_id, Seq(0)).await else {
                continue;
            };
            let spec = run_spec(&log);
            let repo_path = spec.as_ref().and_then(|s| match &s.runtime {
                Runtime::Harness(h) => h.repo.clone(),
                Runtime::Native => None,
            });
            entries.push(Entry {
                view: view_of(run_id, &log),
                workspace: spec.as_ref().map_or(run_id, |s| s.workspace_run(run_id)),
                repo_path,
                picked_up: log
                    .iter()
                    .any(|e| matches!(*e.payload, Payload::LeaseAcquired { .. })),
            });
        }

        // Plans by their planning run, and by the issues they created.
        let by_plan_run: HashMap<String, &Plan> =
            plans.iter().map(|p| (p.run_id.clone(), p)).collect();
        let mut by_issue: HashMap<(String, u64), (&Plan, usize)> = HashMap::new();
        for plan in &plans {
            if let PlanStatus::Approved { issues } = &plan.status {
                for (i, url) in issues.iter().enumerate() {
                    if let Some(n) = issue_number(url) {
                        by_issue.insert((plan.repo.clone(), n), (plan, i));
                    }
                }
            }
        }
        let routine_state = lock(&self.routine_state).clone();

        // Follow-up chains: grouped by the run whose workspace they share.
        let mut chains: BTreeMap<RunId, Vec<Entry>> = BTreeMap::new();
        for e in entries {
            chains.entry(e.workspace).or_default().push(e);
        }

        // Which branches still await review, one git call per repository.
        let mut unmerged: HashMap<PathBuf, HashSet<String>> = HashMap::new();
        let mut cards = Vec::new();
        let mut started_issues: HashSet<(String, u64)> = HashSet::new();
        for (_, mut chain) in chains {
            // Each follow-up after the run it continues: by how many
            // follow-ups deep it is, then by time.
            let parent: HashMap<RunId, RunId> = chain
                .iter()
                .filter_map(|e| Some((e.view.id, e.view.origin?)))
                .collect();
            let depth = |mut id: RunId| {
                let mut d = 0usize;
                while let Some(&p) = parent.get(&id) {
                    d += 1;
                    id = p;
                    if d > parent.len() {
                        break;
                    }
                }
                d
            };
            chain.sort_by_key(|e| (depth(e.view.id), e.view.created_at));
            let Some(root) = chain.first() else { continue };
            let Some(latest) = chain.last() else { continue };
            let root_id = root.view.id.to_string();
            let issue = intake_issue(&root.view.task);
            let repo = latest.view.repo.clone().or_else(|| root.view.repo.clone());
            if let (Some((n, _)), Some(r)) = (&issue, &repo) {
                started_issues.insert((r.clone(), *n));
            }
            let planning = by_plan_run.get(&root_id).copied();
            let plan_item = match (&issue, &repo) {
                (Some((n, _)), Some(r)) => by_issue.get(&(r.clone(), *n)).copied(),
                _ => None,
            };
            let routine = routine_state
                .routine_of(&root_id)
                .map(str::to_owned)
                .or_else(|| {
                    self.options
                        .routines
                        .iter()
                        .find(|r| r.task == root.view.task && r.repo == root.view.repo)
                        .map(|r| r.name.clone())
                });
            let (title, origin) = if let Some(plan) = planning {
                (
                    format!("Plan: {}", first_line(&plan.goal)),
                    Origin {
                        kind: "plan".into(),
                        label: format!("plan {}", short(&plan.run_id)),
                        plan: Some(plan.run_id.clone()),
                        ..Origin::default()
                    },
                )
            } else if let Some((n, title)) = &issue {
                let origin = match plan_item {
                    Some((plan, _)) => Origin {
                        kind: "plan".into(),
                        label: format!("plan {} · #{n}", short(&plan.run_id)),
                        plan: Some(plan.run_id.clone()),
                        issue: Some(*n),
                        ..Origin::default()
                    },
                    None => Origin {
                        kind: "issue".into(),
                        label: format!("issue #{n}"),
                        issue: Some(*n),
                        ..Origin::default()
                    },
                };
                (title.clone(), origin)
            } else if let Some(name) = routine {
                (
                    first_line(&root.view.task),
                    Origin {
                        kind: "routine".into(),
                        label: format!("routine {name}"),
                        routine: Some(name),
                        ..Origin::default()
                    },
                )
            } else {
                (
                    first_line(&root.view.task),
                    Origin {
                        kind: "direct".into(),
                        label: "direct".into(),
                        ..Origin::default()
                    },
                )
            };

            let (mut column, detail) = column_of(latest, planning);
            if column == ColumnId::Done
                && planning.is_none()
                && let (Some(branch), Some(path)) = (&latest.view.branch, &latest.repo_path)
            {
                if !unmerged.contains_key(path) {
                    let names = crate::report::unmerged_branches(path).await;
                    unmerged.insert(path.clone(), names.into_iter().collect());
                }
                if unmerged.get(path).is_some_and(|set| set.contains(branch)) {
                    column = ColumnId::Review;
                }
            }
            cards.push(Card {
                id: latest.view.id.to_string(),
                run: Some(latest.view.id),
                column,
                title,
                state: if planning.is_some_and(|p| p.status == PlanStatus::Proposed) {
                    "proposed".to_owned()
                } else {
                    serde_json::to_value(&latest.view.status)
                        .ok()
                        .and_then(|v| v["state"].as_str().map(str::to_owned))
                        .unwrap_or_default()
                },
                detail: detail.filter(|d| !d.trim().is_empty()),
                repo,
                runtime: latest.view.runtime.clone(),
                machine: latest.view.machine.clone(),
                branch: latest.view.branch.clone(),
                origin,
                runs: chain.iter().map(|e| e.view.id).collect(),
                created_at: root.view.created_at,
                updated_at: chain.iter().map(|e| e.view.updated_at).max().unwrap_or(0),
            });
        }

        // The backlog: issues an approved plan created that no run took up.
        for plan in &plans {
            let PlanStatus::Approved { issues } = &plan.status else {
                continue;
            };
            for (i, url) in issues.iter().enumerate() {
                let Some(n) = issue_number(url) else { continue };
                if started_issues.contains(&(plan.repo.clone(), n)) {
                    continue;
                }
                let title = plan
                    .items
                    .get(i)
                    .map_or_else(|| format!("Issue #{n}"), |it| first_line(&it.title));
                cards.push(Card {
                    id: format!("plan:{}:{i}", plan.run_id),
                    run: None,
                    column: ColumnId::Backlog,
                    title,
                    state: "backlog".into(),
                    detail: Some(format!("issue #{n}, not started yet")),
                    repo: Some(plan.repo.clone()),
                    runtime: None,
                    machine: None,
                    branch: None,
                    origin: Origin {
                        kind: "plan".into(),
                        label: format!("plan {} · #{n}", short(&plan.run_id)),
                        plan: Some(plan.run_id.clone()),
                        issue: Some(n),
                        ..Origin::default()
                    },
                    runs: Vec::new(),
                    created_at: plan.created_at,
                    // Keeps the plan's order within the backlog.
                    updated_at: plan.created_at + i as u64,
                });
            }
        }

        let mut repos: Vec<String> = cards
            .iter()
            .filter_map(|c| c.repo.clone())
            .chain(self.options.repos.keys().cloned())
            .collect();
        repos.sort();
        repos.dedup();

        // The plan's progress counts its items over all history; the
        // planning run's own card is not an item.
        let plan = plan_filter.as_ref().and_then(|id| {
            let p = plans.iter().find(|p| &p.run_id == id)?;
            let mut s = summary(p);
            for card in cards
                .iter()
                .filter(|c| c.origin.plan.as_ref() == Some(id) && c.origin.issue.is_some())
            {
                *s.progress.entry(card.column).or_default() += 1;
            }
            s.done = s.progress.get(&ColumnId::Done).copied().unwrap_or(0)
                + s.progress.get(&ColumnId::Review).copied().unwrap_or(0);
            Some(s)
        });

        let mut columns: Vec<Column> = ColumnId::ALL
            .iter()
            .map(|&id| Column {
                id,
                title: id.title(),
                cards: Vec::new(),
                older: 0,
            })
            .collect();
        for card in cards {
            if repo_filter.is_some_and(|r| card.repo.as_deref() != Some(r)) {
                continue;
            }
            if plan_filter
                .as_ref()
                .is_some_and(|p| card.origin.plan.as_ref() != Some(p))
            {
                continue;
            }
            let Some(col) = columns.iter_mut().find(|c| c.id == card.column) else {
                continue;
            };
            if col.id.recent_only() && card.updated_at + RECENT_MS < now {
                col.older += 1;
                continue;
            }
            col.cards.push(card);
        }
        for col in &mut columns {
            if col.id.oldest_first() {
                col.cards.sort_by_key(|c| c.updated_at);
            } else {
                col.cards.sort_by_key(|c| std::cmp::Reverse(c.updated_at));
            }
        }

        Ok(Board {
            generated_at: now,
            repo: repo_filter.map(str::to_owned),
            plan,
            columns,
            repos,
            plans: plans.iter().map(summary).collect(),
        })
    }

    /// `/board [<repo or plan>]` on the phone: a repository label filters
    /// by repository, anything else is taken as a plan id.
    pub async fn board_text(&self, filter: Option<&str>) -> Result<String, ApiError> {
        let filter = filter.map(str::trim).filter(|f| !f.is_empty());
        let query = match filter {
            None => BoardQuery::default(),
            Some(f) if self.options.repos.contains_key(f) => BoardQuery {
                repo: Some(f.to_owned()),
                plan: None,
            },
            Some(f) => BoardQuery {
                repo: None,
                plan: Some(f.to_owned()),
            },
        };
        Ok(board_text(&self.board(&query).await?))
    }
}

/// How many items a section of the text board lists.
const TEXT_ITEMS: usize = 8;

fn glyph(id: ColumnId) -> &'static str {
    match id {
        ColumnId::Backlog => "📥",
        ColumnId::Queued => "⏳",
        ColumnId::Working => "▶️",
        ColumnId::NeedsYou => "🔐",
        ColumnId::Review => "👀",
        ColumnId::Done => "✅",
        ColumnId::Stopped => "❌",
    }
}

/// The board as text for Telegram: a line of counts, then what needs you,
/// what is being worked on and what awaits review, with run ids.
pub fn board_text(board: &Board) -> String {
    let mut out = String::from("📌 Board");
    match (&board.plan, &board.repo) {
        (Some(p), _) => {
            out.push_str(&format!(" · plan {} for {}: {}", p.short, p.repo, p.goal));
            out.push_str(&format!("\n{} of {} done", p.done, p.items));
            let review = p.progress.get(&ColumnId::Review).copied().unwrap_or(0);
            if review > 0 {
                out.push_str(&format!(" ({review} awaiting review)"));
            }
        }
        (None, Some(r)) => out.push_str(&format!(" · {r}")),
        (None, None) => {}
    }
    out.push('\n');
    // Phone order: what needs you first.
    let order = [
        ColumnId::NeedsYou,
        ColumnId::Working,
        ColumnId::Queued,
        ColumnId::Review,
        ColumnId::Backlog,
        ColumnId::Done,
        ColumnId::Stopped,
    ];
    let counts: Vec<String> = order
        .iter()
        .filter_map(|&id| board.column(id))
        .filter(|c| !c.cards.is_empty() || c.id != ColumnId::Backlog)
        .map(|c| format!("{} {} {}", glyph(c.id), c.title, c.cards.len()))
        .collect();
    out.push_str(&counts.join(" · "));
    out.push('\n');
    let mut empty = true;
    for id in [ColumnId::NeedsYou, ColumnId::Working, ColumnId::Review] {
        let Some(col) = board.column(id) else {
            continue;
        };
        if col.cards.is_empty() {
            continue;
        }
        empty = false;
        out.push_str(&format!("\n{} {}\n", glyph(id), col.title));
        for card in col.cards.iter().take(TEXT_ITEMS) {
            let id = card.run.map(|r| r.to_string()).unwrap_or_default();
            let mut line = format!(
                "  {} {}",
                short(&id),
                card.title.chars().take(70).collect::<String>()
            );
            let mut tail = Vec::new();
            if let Some(r) = &card.repo {
                tail.push(r.clone());
            }
            if card.origin.kind != "direct" {
                tail.push(card.origin.label.clone());
            }
            if let Some(m) = &card.machine {
                tail.push(format!("on {m}"));
            }
            if card.column == ColumnId::Review
                && let Some(b) = &card.branch
            {
                tail.push(b.clone());
            }
            if !tail.is_empty() {
                line.push_str(&format!(" ({})", tail.join(", ")));
            }
            if card.column == ColumnId::NeedsYou
                && let Some(d) = &card.detail
            {
                line.push_str(&format!("\n    {}", d.chars().take(80).collect::<String>()));
            }
            out.push_str(&line);
            out.push('\n');
        }
        if col.cards.len() > TEXT_ITEMS {
            out.push_str(&format!("  … and {} more\n", col.cards.len() - TEXT_ITEMS));
        }
    }
    if empty {
        out.push_str("\nNothing needs you, nothing is being worked on, nothing awaits review.\n");
    }
    out.push_str("\n/log <id> for a run's steps, /board <repo or plan> to narrow it down.");
    out
}

pub(crate) async fn get_board<S: EventStore + 'static>(
    State(state): State<Arc<ApiState<S>>>,
    Query(query): Query<BoardQuery>,
) -> Result<Json<Board>, ApiError> {
    Ok(Json(state.board(&query).await?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_intake_tasks_and_issue_urls() {
        let task =
            "Work on GitHub issue #42: Fix the flaky test\nhttps://example.com/x/issues/42\n…";
        assert_eq!(
            intake_issue(task),
            Some((42, "Fix the flaky test".to_owned()))
        );
        assert_eq!(intake_issue("Fix the flaky test"), None);
        assert_eq!(issue_number("https://github.com/me/demo/issues/7"), Some(7));
        assert_eq!(
            issue_number("https://github.com/me/demo/issues/7/"),
            Some(7)
        );
        assert_eq!(issue_number("not a url"), None);
        assert_eq!(first_line("\n  Fix it\nand more"), "Fix it");
    }

    fn card(column: ColumnId, title: &str, detail: Option<&str>) -> Card {
        Card {
            id: "1a2b3c4d-0000-0000-0000-000000000000".into(),
            run: Some(RunId(uuid::Uuid::nil())),
            column,
            title: title.into(),
            state: "open".into(),
            detail: detail.map(str::to_owned),
            repo: Some("myproject".into()),
            runtime: Some("claude-code".into()),
            machine: None,
            branch: Some("shiioo/00000000".into()),
            origin: Origin {
                kind: "issue".into(),
                label: "issue #3".into(),
                issue: Some(3),
                ..Origin::default()
            },
            runs: Vec::new(),
            created_at: 0,
            updated_at: 0,
        }
    }

    fn board(cards: Vec<Card>) -> Board {
        let mut columns: Vec<Column> = ColumnId::ALL
            .iter()
            .map(|&id| Column {
                id,
                title: id.title(),
                cards: Vec::new(),
                older: 0,
            })
            .collect();
        for c in cards {
            if let Some(col) = columns.iter_mut().find(|col| col.id == c.column) {
                col.cards.push(c);
            }
        }
        Board {
            generated_at: 0,
            repo: None,
            plan: None,
            columns,
            repos: vec!["myproject".into()],
            plans: Vec::new(),
        }
    }

    #[test]
    fn text_lists_counts_and_what_matters() {
        let text = board_text(&board(vec![
            card(
                ColumnId::NeedsYou,
                "Release notes",
                Some("Bash: git push origin shiioo/00000000"),
            ),
            card(ColumnId::Working, "Fix the flaky test", None),
            card(ColumnId::Review, "Bump dependencies", None),
            card(ColumnId::Done, "Docs pass", None),
        ]));
        assert!(text.starts_with("📌 Board\n"), "{text}");
        assert!(
            text.contains("🔐 Needs you 1 · ▶️ Working 1 · ⏳ Queued 0 · 👀 Review 1 · ✅ Done 1 · ❌ Stopped 0"),
            "{text}"
        );
        // An empty backlog is not worth a word on the phone.
        assert!(!text.contains("Backlog"), "{text}");
        assert!(
            text.contains(
                "\n🔐 Needs you\n  00000000 Release notes (myproject, issue #3)\n    Bash: git push"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "\n👀 Review\n  00000000 Bump dependencies (myproject, issue #3, shiioo/00000000)"
            ),
            "{text}"
        );
        assert!(
            !text.contains("Docs pass"),
            "done work is only counted: {text}"
        );

        let quiet = board_text(&board(vec![]));
        assert!(quiet.contains("Nothing needs you"), "{quiet}");

        let many: Vec<Card> = (0..11)
            .map(|i| card(ColumnId::Working, &format!("Task {i}"), None))
            .collect();
        let text = board_text(&board(many));
        assert!(text.contains("… and 3 more"), "{text}");
    }
}
