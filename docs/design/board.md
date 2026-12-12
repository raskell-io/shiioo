# The board: tasks and workflows by where they stand

Status: **built** (T1–T8 below), with the open items in section 6. The board answers one question at a glance: what is everyone doing, what waits for me, what is finished but not merged. It is one model served by `GET /v1/board` and drawn three ways: columns on the desk, sections on the phone, a text summary in Telegram (`/board`).

Related: [desk.md](desk.md) (the desk it lives in, U1 "quiet until it needs you"), [api.md](api.md), [`shiioo-api/docs/http.md`](../../crates/shiioo-api/docs/http.md#get-v1board--200-board), [`shiioo-api/docs/dashboard.md`](../../crates/shiioo-api/docs/dashboard.md#board), [telegram.md](telegram.md), [intake.md](intake.md), [governance.md](governance.md) (plans, routines, the report), [ADR-0001](../adr/0001-event-log-is-the-only-state.md) (the log is the only state).

## 1. Why not a kanban board

The owner asked for something like kanban. A free-form kanban has columns the owner defines and cards the owner drags; the board is a second source of truth that has to be kept in step with the work. In Shiioo the work already has a state, folded from the run's log, and the owner is not the one moving it: employees are. So the board keeps what makes kanban readable (columns left to right in the order work flows, one card per piece of work) and drops what would make it wrong:

- **Columns follow run state.** A card is in Working because its run holds a lease, in Needs you because its log has an open approval. Nothing is dragged, so nothing can be dragged to the wrong place.
- **Cards move by themselves.** Every change in any run arrives on the office stream; the board refetches and the card is in its new column within a second.
- **The record stays the only state.** The board stores nothing. It is computed from the log on every request, plus the office's existing books for where work came from (plans, routines).

What the owner does with a card is what they do with a run: open it, answer it, follow up, cancel. Those actions live in the run view, one click away.

## 2. Requirements

- **R1. Columns by state.** Queued, Working, Needs you, Review, Done, Stopped, plus Backlog when there is one, derived server-side from the log on each request.
- **R2. One model, three surfaces.** `GET /v1/board` returns columns and cards as JSON; the desk, the phone layout and Telegram's `/board` read the same model, so they never disagree.
- **R3. Workflows are visible.** A card names where its work came from: an issue, a plan (and which item), a routine, or a task given directly. A follow-up chain is one card. Filtered to a plan, the board shows the plan's progress.
- **R4. Filters.** By repository and by plan, in the API (`?repo=`, `?plan=`) and on every surface.
- **R5. U1 applies.** Only Needs you carries the attention colour; working cards are calm, finished cards fade (muted text, not lower contrast). AA contrast in both themes.
- **R6. Cheap and honest.** No GitHub calls per request; numbers the board cannot know locally are not shown as if it did.
- **R7. The desk's conventions.** A route (`#board`), a key (B), the ⌘K palette, the sidebar and the rail; columns side by side, each scrolling on its own; live from the office stream.
- **R8. The phone.** Not horizontal columns: the same data as sections in one column, ordered Needs you, Working, Queued, Review, Backlog, then Done and Stopped folded.

## 3. The mapping (as built)

Per follow-up chain (the runs that share a workspace, `RunSpec::workspace_run`), the newest run decides the column:

| Column | Rule | Card detail |
|---|---|---|
| **Backlog** | An item of an approved plan whose issue no run has taken up yet: no run on that repository has the intake's task for that issue number (`Work on GitHub issue #n: …`) | `issue #n, not started yet` |
| **Queued** | `Open` and no `LeaseAcquired` in its log yet: waiting for a worker, capacity or a node | `waiting for a worker`, or `waiting for <machine>` |
| **Working** | `Open` with a lease taken at least once; `TakenOver` (you are at the keyboard) | `you are at the keyboard` for a takeover |
| **Needs you** | `WaitingApproval`, `NeedsAttention`, `Parked` (waiting for your reply), and a planning run whose plan is `Proposed` | the approval's summary, the reason, `waiting for your reply`, `plan awaiting your approval: n item(s)` |
| **Review** | `Completed`, and its branch is one of the repository's `shiioo/*` branches with commits HEAD does not have (`git for-each-ref --no-merged=HEAD`, the morning report's check) | |
| **Done** | `Completed` otherwise: merged, branch gone, no branch (no repository), or a planning run. Last 7 days; older ones are counted in `older` | |
| **Stopped** | `Failed`, `Cancelled`, a planning run whose plan failed. Last 7 days, older counted | the reason |

Order within a column: oldest first where order means "next in line" (Backlog, Queued, Needs you, Review), newest first where it means "what just happened" (Working, Done, Stopped).

**Where work came from** (`origin`), checked in this order on the chain's first run:

1. `plan`: the run is a plan's planning run (`plans.json`); its card is titled `Plan: <goal>`.
2. `plan` with an issue: the run's task is the intake's for issue #n, and an approved plan of the same repository created issue #n. The card carries the item's title and `plan <id> · #n`.
3. `issue`: the intake's task for an issue no plan created.
4. `routine`: a routine started it (`routines-state.json` keeps the newest 500 run ids per office), or, for runs from before that was recorded, the task and repository equal a configured routine's.
5. `direct`: everything else, a task given on Telegram, in the desk or with `curl`. The log does not say which of those it was (section 6).

A plan's **progress** counts its items over all history (not only the last week): per column, and `done` = Done + Review. The planning run's own card is not an item.

## 4. Decisions

| | Question | Decision |
|---|---|---|
| D1 | Free-form kanban or state columns | *Settled, built:* columns follow run state; no manual moves (section 1) |
| D2 | Where the mapping lives | *Settled, built:* in the office (`shiioo-api/src/board.rs`), served as JSON; clients only draw it (R2), as with `RunView` |
| D3 | Follow-up chains | *Settled, built:* one card per chain, the newest run's state and id, the first run's title and origin, `runs` lists the chain |
| D4 | Review without GitHub | *Settled, built:* the report's local check, a `shiioo/*` branch with commits HEAD lacks. A pull request merged on GitHub shows as Review until the office's clone has the merge in HEAD (section 6) |
| D5 | Backlog without GitHub | *Settled, built:* only what the office made itself: issues of approved plans, matched against the runs' intake tasks. Issues the owner labels by hand are not known until the intake starts them (it does so within a minute), so they never sit in Backlog |
| D6 | How much history | *Settled, built:* Done and Stopped show the last 7 days and count the rest (`older`); the API has no paging yet |
| D7 | Recording a run's routine | *Settled, built:* `routines-state.json` remembers the run ids a routine started, next to what it already keeps (when each fired). The run spec is not changed, so every other creator of runs is untouched |
| D8 | Live updates | *Settled, built:* the desk refetches `/v1/board` once per burst of office-stream frames (350 ms), and every 30 s while visible (ages, and merges the log cannot see) |
| D9 | Where the board sits in the desk | *Settled, built:* a full-width page like the kit (`#board`, B), so its columns get the whole width; opening a card returns to the panes with the run as a tab |

## 5. Surfaces

**Desk.** `#board` (with `&repo=` and `&plan=`), the B key, *Board* in the palette, the sidebar under *New task*, and the rail. A header with a one-line summary, the two filters and *Back to the desk*; a plan strip ("2 of 5 done", a bar by column) when filtered to a plan; the columns side by side, each with its own scroll. Backlog shows only when it has cards or a plan is in view. A card: the state mark, the title, its age (exact time on hover), the detail, `repo · Claude Code · on <machine>`, chips for the origin, the chain length and the branch (Working and Review). Click opens the run as a tab.

**Phone.** The same page below 760 px: the filters full width, sections in the order of R8, Done and Stopped folded behind a tap, 44 px targets. *Board* sits next to *New task* on the run list.

**Telegram.** `/board [<repo or plan>]`: a line of counts per column, then the items in Needs you (with what they wait for), Working and Review with their run ids, eight per section. A known repository label filters by repository; anything else is taken as a plan id or prefix.

## 6. Open items

- **Telegram, the desk or the CLI?** A `direct` run's log does not say which surface created it. Recording the source in the run spec (`RunSpec`) would let the chip say *Telegram*; it touches every place that builds a spec, so it waits for a change that needs the spec anyway.
- **Merged on GitHub.** Review is decided against the office clone's HEAD. An optional periodic `git fetch` per repository (or reading the intake's `shiioo:done` labels) would move cards to Done when a PR is merged upstream.
- **Hand-labelled issues in Backlog.** Showing them before the intake starts them needs a cached `gh issue list`; the intake's poll already runs it and could keep the result for the board.
- **Runs on nodes.** A branch that lives only in a node's clone is not visible to the office's check; such runs show as Done once finished.
- **A board on the native client.** The JSON is the contract; `shiioo-client` (desk.md T38) should expose it typed.
- **UX review screenshots.** The desk's review script and `docs/design/desk-reviews/` (desk.md T36) do not exist yet; the board was checked by hand in light, dark, desk and phone widths.

## 7. Tasks

| | Task | Where | Status |
|---|---|---|---|
| T1 | The mapping and `GET /v1/board` with `repo` and `plan` filters | `shiioo-api/src/board.rs` | built |
| T2 | Routines remember the runs they start | `shiioo-api/src/routines.rs` | built |
| T3 | The report's branch check in one `git` call, shared with the board | `shiioo-api/src/report.rs` | built |
| T4 | API tests: every column, origins, chains, backlog, the week window, both filters, 404 for an unknown plan | `shiioo-api/tests/board.rs` | built |
| T5 | `/board` in Telegram, the help text, parse and dispatch tests; the text format tested in `board.rs` | `shiioo-telegram`, `shiioo/src/main.rs` | built |
| T6 | The desk view: route, key, palette, sidebar, rail, columns, plan strip, live refresh | `ui/views/board.js`, `ui/app.js`, `ui/commands.js`, `ui/views/side.js`, `ui/app.css` | built |
| T7 | The phone layout: sections, folded finished work | `ui/views/board.js`, `ui/app.css` | built |
| T8 | Board cards in the kit, AA pairs checked (`attn-ink` on `bg` added), dashboard test for the wiring | `ui/views/kit.js`, `tests/dashboard.rs` | built |
| T9 | Source of a direct run (Telegram, desk, CLI) on the chip | `shiioo-runtime/src/spec.rs` and the run creators | open |
| T10 | Upstream merges move cards to Done | `board.rs`, the intake | open |
