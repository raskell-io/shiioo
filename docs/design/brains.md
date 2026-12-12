# Local brains: the owner's knowledge on the office machine

Status: **built** (first cut). Context at run start, lookups and captures during a run through `shiioo brain`, the three kinds of brain, default rules, `BrainCaptured` on the record; open points in section 7. Decisions **D1**…**D9** are settled unless marked open.

Related: [governance.md](governance.md) (rules and approvals), [runtimes-and-providers.md](runtimes-and-providers.md) (how a harness receives its instructions), [security.md](security.md), [api.md](api.md); the code is `shiioo-api::brains`, the CLI `shiioo brain` (`crates/shiioo/src/brain.rs`), the container's `shiioo` script (`shiioo-runtime/src/sandbox/shiioo-shim.sh`).

## 1. The picture

An owner who delegates work to agents has usually written down a lot of what an agent should know: how a project is run, what was decided and why, which rules apply everywhere, what went wrong last time. That knowledge lives on the office machine in some shape: a personal knowledge base with its own command line, a folder of markdown notes, a wiki behind a tool. A human employee would be told where it is on day one. A Shiioo employee starts every run with nothing but the task.

A **brain** is Shiioo's name for such a knowledge base. Shiioo does not care how it is organised; it needs four operations, answered for a repository:

| Operation | What it gives | Used |
|---|---|---|
| `context` | a primer for working on this repository (rules, the relevant notes, where to look) | when a new run starts, appended to the agent's instructions |
| `find <words>` | matching entries | by the agent, during the run |
| `show <id>` | one entry | by the agent, during the run |
| `capture <text>` | writes an observation back (an inbox the owner or a nightly job consolidates) | by the agent, during the run |

The pattern is the one mail uses: the agent never touches the brain itself. It asks the office (`shiioo brain find …`), the office judges the call by the owner's rules as the tool `brain.find`, runs it in the right place and answers. The repository a call is about always comes from the run, never from the request.

## 2. Requirements

- **R1. Agnostic of shape.** Any knowledge base that can be driven from the command line or is a folder of markdown can be a brain, configured in `config.toml` without code.
- **R2. First-class support for the `brain` CLI**: a personal context model with `brain context [--hook]` (the session entrypoint for the current directory), `brain find <terms>…`, `brain show <id>`, `brain capture <text>…` and `brain who`. It resolves everything from the current working directory, so it must run in the repository's main checkout, not in the run's worktree (which lives under `.shiioo/worktrees` and resolves to nothing).
- **R3. Context at run start.** A new run on a repository a brain serves starts with that brain's context in its instructions, for Claude Code, Codex and native runs alike, without the agent having to ask.
- **R4. Never blocks a run.** A brain that fails, hangs or is missing costs at most its timeout; the run starts without it and the record says so.
- **R5. On the record.** What a run was given at start, every lookup and every capture are in the run's log.
- **R6. The owner's rules decide.** Lookups and captures are tool calls judged by `rules.toml`, with defaults that do not interrupt the owner for reads.
- **R7. Scope is the run's.** A run can only reach the brains that serve its repository, in its repository. Nothing in the request can point a brain at another directory or repository.
- **R8. Works in every isolation level** an agent can use `shiioo` from: worktree runs on the host and container runs.
- **R9. Bounded.** Every operation has a time limit and an output cap; a brain cannot flood a prompt or a log.

## 3. Configuration *(built)*

`[[brains]]` in `.shiioo/config.toml`, in the order they are asked:

```toml
[[brains]]
name = "me"
kind = "brain"                 # the `brain` CLI
# binary = "~/.cargo/bin/brain" # default: `brain` on PATH, then ~/.cargo/bin/brain
# repos = ["shiioo", "web"]    # labels from [repos]; default: every repository
# timeout_secs = 10

[[brains]]
name = "notes"
kind = "markdown"              # a folder of notes
dir = "~/notes"
# entry = "INDEX.md"           # the context; default INDEX.md, then README.md
# inbox = "inbox.md"           # where captures go
repos = ["web"]

[[brains]]
name = "wiki"
kind = "command"               # any tool, as argument lists (no shell)
context = ["wiki", "primer", "{repo}"]
find = ["wiki", "search", "--in", "{dir}", "{query}"]
show = ["wiki", "page", "{id}"]
# capture omitted: not supported
```

Common fields: `name` (letters, digits, `-`, `_`; unique), `kind`, `repos` (scope), `timeout_secs` (default 10). The office refuses to start with an entry that cannot work (a markdown brain without `dir`, a command brain without any operation, an unknown kind, a duplicate name) and prints the brains it has on start-up.

| Kind | context | find | show | capture |
|---|---|---|---|---|
| `brain` | `brain context --hook` | `brain find <word> <word>…` | `brain show <id>` | `brain capture <text>` |
| `markdown` | the `entry` file | case-insensitive search of every `*.md` below `dir` for lines containing all the words: `path:line: snippet`, at most 50 matches, hidden directories and symbolic links skipped, files over 1 MiB skipped | the file at a relative path (`.md` may be left out) | appends `- <UTC time> (run <id>, <repo>): <text>` (or `(owner, <repo>)`) to `inbox` |
| `command` | the `context` vector | the `find` vector | the `show` vector | the `capture` vector |

Every kind runs with the repository's main checkout (the path in `[repos]`, as recorded in the run's spec) as its working directory. Command vectors are argument lists, never shell strings; placeholders are replaced inside each argument in one pass (a value containing `{…}` is not expanded again): `{dir}` the repository's directory, `{repo}` its label, `{run}` the run id (empty for the owner), `{query}`, `{id}`, `{text}` the operation's argument (empty for the others). An empty vector means the operation is not supported.

`brain context --hook` never fails and prints nothing inside a nightly consolidation run, which makes it the right entrypoint for an unattended start. The `brain` CLI's `capture` text is passed as is; the inbox it writes is the owner's real one.

## 4. How it works *(built)*

### Context at run start

`ApiState::start_run` is the one place every run comes through (Telegram, the API, the intake, plans, routines). For a run that is **not** a follow-up (no `origin`), is a harness run with a repository, and has at least one brain serving the repository's label, the office asks those brains for `context` concurrently and appends one block to `agent.system`:

```
<the owner's or the role's instructions>

# Context from the office's brains

The owner keeps knowledge bases on this machine. Before this run started, …

## Brain: me

<the brain's context, at most 16 KiB>

## Brain: notes

(unavailable when the run started: no answer within 10s; the run started without it)

## Using the brains during this run

- `shiioo brain find <words>`: search
- `shiioo brain show <id>`: one entry
- `shiioo brain context`: the context above, fresh
- `shiioo brain capture "<what you learned>"`: write a durable observation back

Add `--brain <name>` to ask one brain (me, notes). Use these rather than a brain's own command line: in your worktree it would not know which repository you work on.
```

`agent.system` reaches Claude Code as `--append-system-prompt`, Codex as the `Instructions:` part of its prompt (it has no system-prompt flag; on resume the instructions ride along again), and the native loop as its system prompt. Because the spec is stored in `RunCreated`, exactly what the run was given is on the record, including which brain was unavailable. A follow-up inherits its origin's spec and is not asked again, so a chain of runs keeps the context it started with and does not grow.

### Lookups and captures during a run

```
agent ── Bash: shiioo brain find release ──▶ hook ──▶ rules: Bash "shiioo brain find *" → allow
       shiioo (CLI) ── POST /v1/brain/find {run, query} ──▶ office
                          office: repository ← run's spec; rules: brain.find → allow
                          brain: run in <repo dir>, 10 s, 64 KiB ──▶ answer
```

- `shiioo brain context|find|show|capture [--brain <name>] …` (`crates/shiioo/src/brain.rs`). Inside a run (`SHIIOO_SERVER_URL`, `SHIIOO_API_TOKEN`, `SHIIOO_RUN_ID` set by the worker) the request carries the run id. From a terminal it uses the owner's token from `.shiioo/api-token` and needs `--repo <label>`.
- `POST /v1/brain/{op}` with `{run?, repo?, brain?, query?|id?|text?}` → `{brains, output}`. With `run`: the repository is the run's (`HarnessSpec.repo`), `repo` in the request is refused, and the call goes through `ApiState::permission` as the tool `brain.<op>` (a `PolicyDecision` in the run's log; an `ask` waits for the owner like any tool call). Without `run`: the owner's request, `repo` must be a `[repos]` label, no rules.
- `context` and `find` ask every brain serving the repository (or the one named) and combine the answers under `## <name>` headings when there are several; `show` and `capture` go to the first brain that supports them.
- A capture from a run appends `BrainCaptured { brain, text }` to the run's log (an external event, written by the server without the lease, like `MailSent`); the dashboard shows it in the run's log.

### Reaching the office from the agent

- **Worktree runs.** The agent's `shiioo` is the office's own binary. The worker adds its directory to the end of the harness's `PATH` when it is not already there, so a login service with a short `PATH` still works. (This helps `shiioo mail send` too.)
- **Container runs.** The office's binary is built for the host and cannot run in the Linux container, so the worker mounts a small POSIX shell script read-only at `/usr/local/bin/shiioo` (`shiioo-shim.sh`, written to `.shiioo/sandboxes/<run>/bin/shiioo`). It understands `shiioo brain …` only and calls the same endpoint with `curl` and `jq` (both in the harness image), through the egress proxy that always allows the office's host, exactly as the permission hook does. Anything else prints a usage line and exits 2.
- **OpenShell runs** do not get the script yet (section 7).

### Rules *(built, defaults in `shiioo-rules`)*

| Rule | Decision | Why |
|---|---|---|
| Bash `shiioo brain find *`, `shiioo brain show *`, `shiioo brain context*`, `shiioo brain capture *` | allow | the office judges the call itself; asking twice would only interrupt the owner |
| `brain.context`, `brain.find`, `brain.show` | allow | reads the owner's own knowledge for this repository |
| `brain.capture` | allow | appends to an inbox, which a person or a nightly job reviews |

An owner who wants to see every capture first puts `tool = "brain.capture"`, `decision = "ask"` above the default (the phone then shows `brain.capture: <text>`); `deny` turns a brain off for runs while keeping it for the owner. The shell rules only cover a command that is just `shiioo brain …`: anything chained to it is judged on its own (`shiioo brain find x; git push` asks). Offices whose `rules.toml` predates brains have none of these rules; their calls fall to the default (`ask`) until the owner adds them.

## 5. Decisions

- **D1. The office runs the brain, not the agent.** The alternative, letting agents run `brain` themselves, fails three ways: in a worktree the CLI resolves the wrong scope (R2), in a container it does not exist, and nothing would be judged or recorded. Going through the office is the mail pattern and gets R5–R7 for free.
- **D2. Context goes into the instructions, once, at creation.** Not a tool the agent must remember to call, and not re-fetched on resume: the run works from what is in its `RunCreated`, which keeps resumes and replays faithful. The agent can ask for it fresh with `shiioo brain context`.
- **D3. Only new runs.** Follow-ups keep their origin's spec (which already carries the context); fetching again would double it.
- **D4. Failure is a line, not an event.** A brain that fails at start is noted in the injected text (so it is in `RunCreated`) and printed on the office's console. A separate event would need a run that does not exist yet.
- **D5. Captures are allowed by default.** A capture only appends to an inbox, it does not change notes; the knowledge base's own consolidation (or the owner) decides what stays. The owner can make it `ask` (section 4).
- **D6. Repositories, not directories, are the scope.** `repos` names `[repos]` labels; a run outside `[repos]` goes by its directory name, as for repo-scoped rules. Runs without a repository (native runs today, harness runs on the bare workspace) get no brain.
- **D7. Argument vectors, no shell.** A query or a capture is one argument whatever it contains; there is nothing to quote and nothing to inject.
- **D8. Bounds.** 10 s per operation (configurable per brain), 16 KiB of context per brain, 64 KiB for the other operations, 8 KiB per capture. Output beyond a cap is read and dropped, so the brain never blocks on a full pipe, and the answer says it was truncated.
- **D9. One adapter trait.** `BrainSource` (`kind`, `call(op, at)`) with three implementations; time and size limits sit in the wrapper (`NamedBrain::call`), so a new kind cannot forget them. Tests plug in their own sources.

## 6. Tasks

| | Task | Status |
|---|---|---|
| B1 | `BrainSource`, `Brains`, the `brain`, `markdown` and `command` adapters, bounds | built (`shiioo-api::brains`) |
| B2 | `[[brains]]` in `config.toml` and the template | built |
| B3 | Context in `start_run` for new runs, failure noted, follow-ups skipped | built |
| B4 | `POST /v1/brain/{op}` through the rules, scope from the run | built |
| B5 | `shiioo brain` CLI; `PATH` for worktree runs; the container script | built |
| B6 | Default rules for `brain.*` and the shell commands | built |
| B7 | `BrainCaptured` event, in the dashboard's log and `describe` | built |
| B8 | Tests: adapters, placeholders, traversal, timeouts and caps, API scope and rules, injection, a failing brain, the container script against a test office | built |
| B9 | Verified live: the real `brain` CLI through `shiioo brain` from a terminal (`context`, `find`, `show`; found under `~/.cargo/bin` with a short `PATH`), a run's context injected at start, `shiioo brain find` from inside a worktree run, and the container script in the harness image with a read-only root against a running office. `capture` against the real CLI deliberately not run (it writes the owner's real inbox) | done |
| B10 | OpenShell runs: the script uploaded into the sandbox | open |
| B11 | Brains for runs without a repository, and in the desk (a brain page, the context a run got) | open |

## 7. Open points

- **The run's token is the office's token.** A harness gets `SHIIOO_API_TOKEN`, which is the owner's API token; an agent that wanted to could call `/v1/brain/*` (or `/v1/mail/send`) without its run id, as the owner, naming any repository. The scope rule (R7) holds for every call that says which run it is, which is every call `shiioo` makes. A per-run token, which would close this for mail as well, is the proper fix and belongs to [security.md](security.md).
- **Remote nodes.** Brains run on the office machine, in the office's checkout of the repository, also for runs on a node. That is the right place for a personal knowledge base; a node-local brain would need the node to answer.
- **What a capture says.** The `brain` CLI gets the text as written; provenance (which run) is in the run's `BrainCaptured`, not in the brain's inbox. The markdown kind writes the run id into the line.
- **Size of the instructions.** Several brains with large contexts add up (16 KiB each). Codex repeats its instructions on every resumed turn.
