// The board (#board): every piece of work by where it stands, from
// `GET /v1/board`. The columns follow run state, so cards move by
// themselves as the office stream reports changes; there is nothing to
// drag. On a desk the columns stand side by side, each scrolling on its
// own; on a phone they are sections in one column, what needs you first,
// finished work folded away. Only "Needs you" carries the attention colour.

import { age, api, el, esc, exact, mark, narrow, showError, trunc, who } from "../core.js";
import { watch } from "../office.js";

/** Desk order, left to right. */
const DESK = ["backlog", "queued", "working", "needs_you", "review", "done", "stopped"];
/** Phone order, top to bottom; the folded ones last. */
const PHONE = ["needs_you", "working", "queued", "review", "backlog", "done", "stopped"];
const FOLDED = new Set(["done", "stopped"]);
const HINT = {
  backlog: "Plan items whose issue no run has taken up yet.",
  queued: "Waiting for a worker, capacity or a machine.",
  working: "An employee is on it.",
  needs_you: "An approval, a question, a plan to approve.",
  review: "Finished, with a branch HEAD does not have yet.",
  done: "Finished in the last week: merged, or nothing to merge.",
  stopped: "Failed or cancelled in the last week.",
};

/** A card's mark: the run's own state mark, or an open ring for backlog. */
const cardMark = (c) => (c.state === "backlog" ? `<span class="mk queued" aria-hidden="true"></span>`
  : c.state === "proposed" ? mark("waiting_approval") : mark(c.state));

/** One card. Exported for the kit. */
export function renderCard(c) {
  const tag = c.run ? "a" : "div";
  const href = c.run ? ` href="#run=${esc(c.run)}"` : "";
  const cls = ["bcard", `col-${c.column}`, c.column === "done" || c.column === "stopped" ? "fade" : ""].filter(Boolean).join(" ");
  const meta = [c.repo, c.runtime ? who(c.runtime) : null, c.machine ? `on ${c.machine}` : null].filter(Boolean);
  const chips = [];
  if (c.origin && c.origin.kind !== "direct") chips.push(`<span class="chip">${esc(c.origin.label)}</span>`);
  if (c.runs && c.runs.length > 1) chips.push(`<span class="chip" title="A follow-up chain; the card shows its newest run">${c.runs.length} runs</span>`);
  if (c.branch && (c.column === "review" || c.column === "working")) chips.push(`<span class="chip mono">${esc(c.branch)}</span>`);
  const detail = c.detail && c.column !== "done" ? `<span class="b-detail">${esc(trunc(c.detail, 140))}</span>` : "";
  return `<${tag} class="${cls}"${href} data-card="${esc(c.id)}" title="${esc(c.title)}">
    <span class="b-top">${cardMark(c)}<span class="b-t">${esc(c.title || "(no task)")}</span>
      <span class="b-age" title="${esc(exact(c.updated_at))}">${esc(age(c.updated_at))}</span></span>
    ${detail}
    ${meta.length ? `<span class="b-meta">${esc(meta.join(" · "))}</span>` : ""}
    ${chips.length ? `<span class="b-chips">${chips.join("")}</span>` : ""}
  </${tag}>`;
}

const columnsOf = (b) => new Map((b.columns || []).map((c) => [c.id, c]));

/** The plan's progress: "2 of 5 done", a bar by column. */
function planStrip(p) {
  if (!p) return "";
  const total = Math.max(p.items, 1);
  const seg = ["done", "review", "working", "needs_you", "queued", "backlog", "stopped"]
    .map((k) => [k, p.progress?.[k] || 0]).filter(([, n]) => n > 0)
    .map(([k, n]) => `<i class="seg-${k}" style="width:${(100 * n) / total}%" title="${esc(k.replace("_", " "))}: ${n}"></i>`).join("");
  const review = p.progress?.review || 0;
  return `<div class="plan-strip">
    <div class="ps-t"><b>Plan ${esc(p.short)}</b> · ${esc(p.repo)} · ${esc(trunc(p.goal, 120))}</div>
    <div class="ps-n">${p.done} of ${p.items} done${review ? ` · ${review} awaiting review` : ""}${p.status === "proposed" ? " · awaiting your approval" : ""}</div>
    <div class="ps-bar" role="img" aria-label="${p.done} of ${p.items} done">${seg}</div></div>`;
}

function filters(b, state) {
  const repos = (b.repos || []).map((r) => `<option value="${esc(r)}"${r === state.repo ? " selected" : ""}>${esc(r)}</option>`).join("");
  const plans = (b.plans || []).map((p) => `<option value="${esc(p.id)}"${p.id === state.planId ? " selected" : ""}>${esc(p.short)} · ${esc(trunc(p.goal, 48))}</option>`).join("");
  return `<label class="b-filter"><span class="sr">Repository</span><select data-filter="repo"><option value="">All repositories</option>${repos}</select></label>
    ${plans ? `<label class="b-filter"><span class="sr">Plan</span><select data-filter="plan"><option value="">All work</option>${plans}</select></label>` : ""}`;
}

/** The board as a page: `{ root, destroy }`. `params` is the address's. */
export function createBoard(params = new URLSearchParams()) {
  const state = { repo: params.get("repo") || "", plan: params.get("plan") || "", planId: "" };
  const root = el(`<div class="board"></div>`);
  let board = null;
  let error = null;
  let inflight = false;
  let again = false;
  let timer = null;
  let dead = false;

  const query = () => {
    const q = new URLSearchParams();
    if (state.repo) q.set("repo", state.repo);
    if (state.plan) q.set("plan", state.plan);
    return q.toString();
  };

  async function load() {
    if (inflight) { again = true; return; }
    inflight = true;
    try {
      const q = query();
      board = await api(`/v1/board${q ? `?${q}` : ""}`);
      state.planId = board.plan?.id || "";
      error = null;
    } catch (e) {
      // A plan that no longer exists: show everything instead.
      if (state.plan) { state.plan = ""; inflight = false; remember(); return load(); }
      error = e;
      showError(e);
    }
    inflight = false;
    if (dead) return;
    paint();
    if (again) { again = false; load(); }
  }
  // The office stream says something moved: refetch once per burst.
  const soon = () => { clearTimeout(timer); timer = setTimeout(load, 350); };
  const remember = () => {
    const q = query();
    history.replaceState(null, "", `#board${q ? `&${q}` : ""}`);
  };

  root.addEventListener("change", (e) => {
    const f = e.target.closest("[data-filter]");
    if (!f) return;
    state[f.dataset.filter] = f.value;
    remember();
    load();
  });
  root.addEventListener("click", (e) => {
    if (e.target.closest("[data-clear]")) { state.repo = ""; state.plan = ""; remember(); load(); }
  });

  function paint() {
    const phone = narrow();
    root.classList.toggle("phone-board", phone);
    if (!board) {
      root.innerHTML = error
        ? `<div class="empty"><h2>The board did not load</h2><p>${esc(error.message || String(error))}</p></div>`
        : `<div class="b-loading">${'<div class="sk" style="width:60%"></div>'.repeat(3)}</div>`;
      return;
    }
    const cols = columnsOf(board);
    const total = [...cols.values()].reduce((n, c) => n + c.cards.length, 0);
    const attn = cols.get("needs_you")?.cards.length || 0;
    const line = [attn ? `${attn} ${attn === 1 ? "needs" : "need"} you` : null,
      cols.get("working")?.cards.length ? `${cols.get("working").cards.length} working` : null,
      cols.get("review")?.cards.length ? `${cols.get("review").cards.length} to review` : null].filter(Boolean).join(" · ") || "All quiet";
    const head = `<header class="b-head">
      ${phone ? `<a class="back" href="#">‹ Runs</a>` : ""}
      <h1>Board</h1><span class="b-sum">${esc(line)}</span><span class="grow"></span>
      ${filters(board, state)}
      ${state.repo || state.plan ? `<button class="btn quiet" type="button" data-clear>Clear</button>` : ""}
      ${phone ? "" : `<a class="btn" href="#">Back to the desk</a>`}</header>`;
    const filtered = state.repo || state.plan;
    const empty = !total ? `<div class="empty"><h2>${filtered ? "Nothing here" : "No work yet"}</h2>
      <p>${filtered ? "Nothing matches this filter in the last week." : "Give the office a task with <kbd>N</kbd>, <code>/run</code> on Telegram, an issue labelled <code>shiioo</code> or a <code>/plan</code>. Cards move across the board by themselves as the work goes on."}</p></div>` : "";

    if (phone) {
      root.innerHTML = `${head}<div class="b-phone">${planStrip(board.plan)}${empty || PHONE.map((id) => {
        const c = cols.get(id);
        if (!c || (!c.cards.length && !c.older)) return "";
        const body = c.cards.map(renderCard).join("") + (c.older ? `<p class="b-older">${c.older} older than a week</p>` : "");
        const h = `${esc(c.title)} · ${c.cards.length}`;
        return FOLDED.has(id)
          ? `<details class="b-sec col-${id}"><summary><h2>${h}</h2></summary>${body}</details>`
          : `<section class="b-sec col-${id}"><h2>${h}</h2>${body}</section>`;
      }).join("")}</div>`;
      return;
    }
    // Backlog only when there is one (or a plan is in view).
    const shown = DESK.filter((id) => id !== "backlog" || cols.get(id)?.cards.length || state.plan);
    root.innerHTML = `${head}${planStrip(board.plan)}${empty || `<div class="b-cols" style="--cols:${shown.length}">${shown.map((id) => {
      const c = cols.get(id) || { id, title: id, cards: [], older: 0 };
      return `<section class="b-col col-${id}${c.cards.length ? " has" : ""}" aria-label="${esc(c.title)}">
        <h2 title="${esc(HINT[id] || "")}">${esc(c.title)}<span class="count">${c.cards.length}</span></h2>
        <div class="b-body">${c.cards.map(renderCard).join("") || `<p class="b-none">${esc(HINT[id] || "")}</p>`}
          ${c.older ? `<p class="b-older">${c.older} older than a week</p>` : ""}</div></section>`;
    }).join("")}</div>`}`;
  }

  let first = true;
  const unwatch = watch(() => { if (first) { first = false; return; } soon(); });
  // Ages, and merges the log can't see (a branch merged by hand).
  const tick = setInterval(() => { if (document.visibilityState === "visible") load(); }, 30000);
  const mq = matchMedia("(max-width: 760px)");
  const relayout = () => paint();
  mq.addEventListener("change", relayout);
  paint();
  load();
  return {
    root,
    destroy() { dead = true; unwatch(); clearInterval(tick); clearTimeout(timer); mq.removeEventListener("change", relayout); root.remove(); },
  };
}
