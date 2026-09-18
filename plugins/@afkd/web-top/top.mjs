// The placeholder client: it opens the relay's stream and writes what it is hearing.
//
// It is the thing the painting cards replace, and it is deliberately the smallest
// client the relay's contract admits: one `stream` event carrying this subscriber's
// id, one `welcome`, then a `data:` line per verbatim control-wire frame.

const status = document.getElementById("status");

let streamId = null;
let frames = 0;
let state = "connecting";

function render(next) {
  if (next !== undefined) state = next;
  status.textContent = [
    state,
    streamId ? `stream ${streamId}` : "no stream id yet",
    `${frames} frame${frames === 1 ? "" : "s"}`,
  ].join(" · ");
}

const stream = new EventSource("/stream");

stream.addEventListener("stream", (e) => {
  // The handle a POST /command names to reach this subscriber's own attach.
  streamId = JSON.parse(e.data).id;
  render("connecting");
});

stream.addEventListener("welcome", (e) => {
  render(`connected (afkd ${JSON.parse(e.data).daemon})`);
});

// Every unnamed event is one control-wire frame, forwarded verbatim.
stream.addEventListener("message", () => {
  frames += 1;
  render();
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
