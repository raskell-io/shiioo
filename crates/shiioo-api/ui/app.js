// The desk: a no-build dashboard served by the office, split into plain
// native ES modules. The address says what the focused pane shows: ""
// (home), "#run=<id>" (a run, opened as a tab), "#board" (every piece of
// work by where it stands, `&repo=` and `&plan=` filter it), "#kit" (every
// component in both themes). Tabs, panes and their sizes live in `desk.js`.

import { chrome, hasToken, renderToken, setRoute, takeTokenFromHash } from "./core.js";
import * as desk from "./desk.js";
import { installKeys } from "./keys.js";
import { startOffice } from "./office.js";
import { createBoard } from "./views/board.js";
import { createKit } from "./views/kit.js";
import { openNewTask } from "./views/runs.js";
import { renderRail, renderSide } from "./views/side.js";

let started = false;
let paged = false;

function route() {
  // A fresh link with a token in an open tab: use it, from a clean start.
  if (takeTokenFromHash() && started) { location.reload(); return; }
  if (!hasToken()) { renderToken(); return; }
  chrome(true);
  const first = !started;
  if (!started) {
    started = true;
    startOffice();
    renderSide();
    renderRail();
    installKeys();
  }
  // Read the address before the desk mounts: mounting puts the focused
  // run's address in place, which would lose a fresh "#board" or "#kit".
  const params = new URLSearchParams(location.hash.replace(/^#/, ""));
  desk.mountDesk();
  if (params.has("kit")) { paged = true; desk.showPage(createKit()); return; }
  if (params.has("board")) { paged = true; desk.showPage(createBoard(params)); return; }
  const fromPage = paged;
  if (paged) { paged = false; desk.showPage(null); }
  const run = params.get("run");
  // A bare address on load (or back from a page) keeps the saved layout;
  // later it means home in the focused pane.
  if (run) desk.show(run);
  else if (!first && !fromPage) desk.show(null);
  if (params.has("new")) { history.replaceState(null, "", location.pathname); openNewTask(); }
}

setRoute(route);
window.addEventListener("hashchange", route);
route();
