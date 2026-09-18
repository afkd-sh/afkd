// The client: it opens the relay's stream, folds every frame into a board, and dumps the
// board as JSON.
//
// The fold is `fold.mjs` — pure, DOM-free and clock-free. This module is the shell around
// it: it owns the connection, the clock (`performance.now()`, the monotonic one every
// anchor on the board is measured against) and the one `<pre>` the board lands in.

import { fold, groups, queues, seed } from "./fold.mjs";

const status = document.getElementById("status");
const board = document.getElementById("board");

// How much of each service's ring the dump prints. The ring itself holds `log_lines` (2000
// by default) — megabytes in a `<pre>`, and unreadable. This is an observability dump, not
// a serializer, so it prints the tail and says how much it left out.
const DUMP_LINES = 5;
// A trailing throttle on the re-render, so an attach burst cannot melt the tab: the fold
// runs on every frame, the stringify does not.
const REPAINT_MS = 250;

let model = seed();
let streamId = null;
let state = "connecting";
let repaint = null;

function render(next) {
  if (next !== undefined) state = next;
  status.textContent = [
    state,
    streamId ? `stream ${streamId}` : "no stream id yet",
    `${model.frames.total} frame${model.frames.total === 1 ? "" : "s"}`,
    `${Object.keys(model.services).length} services`,
  ].join(" · ");
}

/** The board with each ring clipped to its tail, plus the two selectors a renderer reads. */
function dump() {
  const services = {};
  for (const [name, svc] of Object.entries(model.services)) {
    const kept = svc.log.lines.slice(-DUMP_LINES);
    services[name] = {
      ...svc,
      log: {
        ...svc.log,
        lines: kept,
        elided: svc.log.lines.length - kept.length,
        nodes: Object.keys(svc.tree.nodes).length,
      },
    };
  }
  return { ...model, services, groups: groups(model), queues: queues(model) };
}

function schedulePaint() {
  if (repaint !== null) return;
  repaint = setTimeout(() => {
    repaint = null;
    render();
    board.textContent = JSON.stringify(dump(), null, 2);
  }, REPAINT_MS);
}

const stream = new EventSource("/stream");

stream.addEventListener("stream", (e) => {
  // The handle a POST /command names to reach this subscriber's own attach, and the ring
  // bound the operator's `log_lines` settled — the fold itself is setting-blind, so the
  // number is handed to it here.
  const hello = JSON.parse(e.data);
  streamId = hello.id;
  model = seed({ logLines: hello.log_lines });
  render("connecting");
});

stream.addEventListener("welcome", (e) => {
  render(`connected (afkd ${JSON.parse(e.data).daemon})`);
});

// Every unnamed event is one control-wire frame, forwarded verbatim. An unparseable one is
// dropped rather than taking the page down: the fold's whole posture is that a frame it
// cannot use is not an error.
stream.addEventListener("message", (e) => {
  let frame;
  try {
    frame = JSON.parse(e.data);
  } catch {
    return;
  }
  model = fold(model, frame, performance.now());
  schedulePaint();
});

stream.addEventListener("refused", (e) => {
  render(`refused: ${JSON.parse(e.data).message ?? e.data}`);
  stream.close();
});

stream.addEventListener("closed", () => {
  render("the daemon closed this stream; reload to reconnect");
  stream.close();
});

stream.addEventListener("bye", () => {
  render("the daemon is shutting down");
  stream.close();
});

stream.addEventListener("error", (e) => {
  // Two different things arrive here: the relay's own named `error` event, which carries
  // a sentence, and the browser's transport error, which carries nothing.
  render(e.data ? `error: ${JSON.parse(e.data).message}` : "disconnected");
});

render("connecting");
