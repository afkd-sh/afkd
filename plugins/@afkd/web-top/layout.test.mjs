// The layout's own suite: `node --test plugins/@afkd/web-top/layout.test.mjs`.
//
// Every board here is **folded from a recorded capture** under `fixtures/` at a fixed
// synthetic clock — the rule `fixtures/README.md` states, and the reason a re-capture cannot
// quietly make an assertion vacuous. Nothing hand-writes a wire frame.
//
// The screens are diffed against committed goldens under `goldens/`. The suite never writes
// one: a mismatch fails with the whole screen in the message, and regenerating is a
// deliberate act (`node layout.test.mjs --write-goldens`), so a drift has to be looked at
// before it is accepted.

import assert from "node:assert/strict";
import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import test from "node:test";

import { fold, seed } from "./fold.mjs";
import { ROLES, TREND_LADDER, formatElapsed, layout, textWidth } from "./layout.mjs";

const HERE = import.meta.dirname;
const REPO = join(HERE, "..", "..", "..");
/// `node layout.test.mjs --write-goldens` rewrites them; `node --test` never does.
const WRITING = process.argv.includes("--write-goldens");

// --- the fixtures ------------------------------------------------------------------

/// A synthetic clock, so every anchor the fold computes and every age the layout renders is
/// pure arithmetic and identical across runs. The base is far from zero so a `now` before the
/// first frame is still a positive instant.
const BASE = 1_000_000;
/// The step between two frames of a capture, in milliseconds.
const STEP = 10;

/**
 * Fold `file`'s frames into a board, stopping at `until` (a predicate on the frame) when one
 * is given. Returns the board and the instant the last folded frame landed at, so a test
 * renders against a clock that really is "just after the capture".
 */
function foldCapture(file, until) {
  let board = seed({ logLines: 2000 });
  let at = BASE;
  for (const line of readFileSync(join(HERE, "fixtures", file), "utf8").split("\n")) {
    if (line === "") continue;
    const frame = JSON.parse(line);
    if (until !== undefined && until(frame)) break;
    board = fold(board, frame, (at += STEP));
  }
  return { board, at };
}

/// The capture's **live** board: every frame up to the `SIGINT` the recorder stayed attached
/// through. Each of the five files ends with that drain, so a board folded whole is a board
/// of stopped services — true, and the subject of its own screen below, but not the board a
/// dashboard spends its life showing.
function liveBoard(file = "snapshot.jsonl") {
  return foldCapture(file, (f) => f.type === "meta" && f.meta === "quitting");
}

/// The same capture folded **whole**, drain included: the `Quitting` header, the suppressed
/// reconcile markers and the shelf of `Stopped` rows.
function drainedBoard(file = "snapshot.jsonl") {
  return foldCapture(file);
}

/// One screen rendered to text, one row per line — the first of a golden's three planes.
function screenText(rows) {
  return rows.map((row) => row.map((c) => c.text).join("")).join("\n");
}

/// The palette role each cell wears, one letter per **cell** — so the plane a golden holds
/// lines up under the text plane in any terminal, a wide glyph's two columns over its two
/// letters.
const ROLE_LETTER = {
  ink: "n",
  bright: "b",
  legend: "l",
  recede: "r",
  accent: "a",
  "accent-dim": "e",
  caution: "c",
  alarm: "x",
  ok: "k",
  idle: "i",
  muted: "m",
};
/// Every foreground role the layout can emit has a letter, so a new tone cannot slip into a
/// golden as a `?` nobody reads — the same equality the stylesheet's scan holds, one file
/// over. `selection` is the one background role and is spelled by the weight plane instead.
/// It is checked here rather than inside a test because `--write-goldens` writes before any
/// test the runner would have ordered after it, and a `?` must never reach a golden.
const FG_ROLES = ROLES.filter((r) => r !== "selection");
assert.deepEqual(Object.keys(ROLE_LETTER).sort(), [...FG_ROLES].sort(), "every foreground role has a plane letter");
assert.equal(new Set(Object.values(ROLE_LETTER)).size, FG_ROLES.length, "…and no two roles share one");

const ROLE_RULE = "── fg · n ink · b bright · l legend · r recede · a accent · e accent-dim · c caution · x alarm · k ok · i idle · m muted";
const WEIGHT_RULE = "── weight · . plain · d dim · b bold · s selection band · D band, dim · B band, bold";

/// The weight-and-band letter for one cell. `dim` and `bold` are the terminal's two weight
/// attributes and never co-occur here (`assertGrid` holds them to that), and the selection
/// bar is the only background the page paints — so one letter spells all three: the weight
/// in lower case off the band, in upper case on it.
function weightLetter(c) {
  const band = c.bg === "selection";
  if (c.dim) return band ? "D" : "d";
  if (c.bold) return band ? "B" : "b";
  return band ? "s" : ".";
}

/// One plane: `letter(cell)` repeated across each cell's own width, one line per row.
function plane(rows, letter) {
  return rows.map((row) => row.map((c) => letter(c).repeat(c.width)).join("")).join("\n");
}

/**
 * The three planes a golden holds — what the screen **says**, what colour it says it in, and
 * what weight. The text plane alone would leave four of a cell's six fields unasserted: the
 * footer's gated hints, the trend lanes' recession, the column header's weight and the
 * selection bar's position are all look and no text, and a golden blind to them is a golden
 * that passes over a page painted flat.
 */
function goldenOf(rows) {
  return `${screenText(rows)}\n\n${ROLE_RULE}\n${plane(rows, (c) => ROLE_LETTER[c.fg] ?? "?")}\n\n${WEIGHT_RULE}\n${plane(rows, weightLetter)}\n`;
}

/// Diff a rendered screen against its committed golden, failing with the whole screen rather
/// than a character offset — a grid is only readable whole.
function assertGolden(name, rows) {
  const path = join(HERE, "goldens", name);
  const got = goldenOf(rows);
  if (WRITING) {
    writeFileSync(path, got);
    return;
  }
  let want;
  try {
    want = readFileSync(path, "utf8");
  } catch {
    assert.fail(`no golden ${name}; the screen it would hold is:\n${got}`);
  }
  assert.equal(got, want, `${name} drifted. The screen now reads:\n${got}\nthe golden holds:\n${want}`);
}

/// The two structural invariants every screen holds by construction, asserted on every screen
/// this suite renders: each row sums to exactly `cols` (so nothing wraps into a broken row and
/// nothing overruns), and each cell reports the width its own text measures (so a painter that
/// trusts `width` paints what the layout planned).
function assertGrid(rows, cols, height) {
  assert.equal(rows.length, height, "the screen is exactly as tall as the viewport");
  rows.forEach((row, i) => {
    let width = 0;
    for (const cell of row) {
      assert.equal(cell.width, textWidth(cell.text), `row ${i}: cell ${JSON.stringify(cell.text)} misreports its width`);
      assert.ok(!cell.text.includes("\n"), `row ${i} carries a newline`);
      // …and that the look is one the planes above can spell: an unknown role or a second
      // background would go into a golden as a `?`, and a cell both dim and bold would lose
      // its weight silently.
      assert.ok(ROLE_LETTER[cell.fg] !== undefined, `row ${i}: ${JSON.stringify(cell.text)} wears the unknown role ${cell.fg}`);
      assert.ok(cell.bg === null || cell.bg === "selection", `row ${i}: the only band is the selection bar, not ${cell.bg}`);
      assert.ok(!(cell.dim && cell.bold), `row ${i}: ${JSON.stringify(cell.text)} is both dim and bold`);
      width += cell.width;
    }
    assert.equal(width, cols, `row ${i} is ${width} cells, not ${cols}: ${JSON.stringify(row.map((c) => c.text).join(""))}`);
  });
}

// --- the whole overview ------------------------------------------------------------

test("renders the whole overview at 100x30", () => {
  const { board, at } = liveBoard();
  const rows = layout(board, { cols: 100, rows: 30, now: at + 1000, version: "0.2.123" });
  assertGrid(rows, 100, 30);
  assertGolden("overview-100x30.txt", rows);

  // …and the golden really holds each part of the overview, so a golden regenerated over a
  // screen that lost half its bands cannot pass by agreeing with itself.
  const text = screenText(rows);
  const lines = text.split("\n");
  assert.match(lines[0], /^afkd 0\.2\.123 · ● Running \d+s · 8 up · 2 down/, "the title bar");
  assert.match(lines[1], /^CPU .*· Mem .*· Net ↓/, "the host-load strip, with its three segments");
  for (const label of ["Service", "State", "Trigger", "Last Activity", "Next Run"]) {
    assert.ok(lines[3].includes(label), `the column header carries ${label}`);
  }
  // Every one of the capture's ten services, each on exactly one row. The needle is the
  // **leaf**, because a member row drops the namespace its header already carries.
  assert.equal(Object.keys(board.services).length, 10, "the capture still holds its ten services");
  for (const name of Object.keys(board.services)) {
    const leaf = name.includes("::") ? name.slice(name.lastIndexOf("::") + 2) : name;
    assert.equal(lines.filter((l) => l.includes(leaf)).length, 1, `${name} has exactly one row`);
  }
  // The confined one wears its marker, hard against its name like a reconcile marker, and
  // nothing else does.
  assert.equal(lines.filter((l) => l.includes("🔒")).length, 1, "one confined service, one marker");
  assert.ok(lines.some((l) => l.includes("🔒archivist")), "…on the service whose snapshot entry is confined");
  // Both group headers, including the nested one — the two-level `ops::db` is what makes the
  // transitive rollup non-vacuous.
  assert.ok(lines.some((l) => l.includes("⊟ 📦 ops")), "the `ops` header");
  assert.ok(lines.some((l) => l.includes("⊟ 📦 db")), "the nested `db` header");
  // The nested header's own rollup: a crash in `ops::broken` surfaces on `ops`, and the
  // busiest member's activity reaches the header it hangs under.
  const opsRow = lines.find((l) => l.includes("⊟ 📦 ops"));
  assert.match(opsRow, /✕ Crashed/, "the crash three rows down surfaces on the header");
  // The `Queues` section and its one filled lane.
  const queueHeader = lines.findIndex((l) => l.startsWith("Queue "));
  assert.ok(queueHeader > 0, "the `Queues` section has a header");
  for (const label of ["Queue", "Slots", "Parallelism", "Held", "Waiting"]) {
    assert.ok(lines[queueHeader].includes(label), `the section's ${label} column`);
  }
  assert.match(lines[queueHeader + 1], /^🧵 heavy \(high\) +▮▮ ╎ ∙ +2 +2 +1/, "the `heavy` lane, held and waited on");
  // The footer, with a real hint on it.
  assert.ok(lines.slice(-3).some((l) => l.includes("? help")), "the footer legend");
});

test("the drain is its own screen", () => {
  // The same capture folded **whole**. Adversarial against the live screen in four ways at
  // once: the header reads `Quitting` off a different anchor with its own drain count, every
  // operator hint is gone (the input side refuses them, so they read as unbound), the rows are
  // a shelf of receding `Stopped` ones, and the lane is empty.
  const { board, at } = drainedBoard();
  const rows = layout(board, { cols: 100, rows: 30, now: at + 1000, version: "0.2.123" });
  assertGrid(rows, 100, 30);
  assertGolden("drain-100x30.txt", rows);
  const lines = screenText(rows).split("\n");
  assert.match(lines[0], /^afkd 0\.2\.123 · ■ Quitting \d+s/, "the drain owns the header, dot and all");
  const footer = lines.slice(-3).join("\n");
  for (const gone of ["s start", "x stop", "t trigger", "r restart", "Ctrl+R reload"]) {
    assert.ok(!footer.includes(gone), `${gone} is refused while draining, so it is not advertised`);
  }
  assert.ok(footer.includes("? help"), "the keys that still work are still there");
});

test("the reconcile markers ride the name", () => {
  // The other capture: a reload that leaves one service **orphaned** (its definition is gone,
  // the process is not) and one **stale** (the definition moved under a running process).
  // `snapshot.jsonl` folds to neither, so without this screen the two sigils are implemented
  // and never rendered. It carries an eleventh service too — `reports`, `Stopped` — so the row
  // sequence is not the one every other golden holds.
  const { board, at } = liveBoard("reload.jsonl");
  const rows = layout(board, { cols: 100, rows: 30, now: at + 1000, version: "0.2.123" });
  assertGrid(rows, 100, 30);
  assertGolden("reload-100x30.txt", rows);
  const lines = screenText(rows).split("\n");
  assert.ok(lines.some((l) => l.includes("🪦spare")), "the orphan wears its tombstone, hard against the name");
  assert.ok(lines.some((l) => l.includes("🕸️noisy")), "the stale one its cobweb");
  // One marker per row and no row wearing two: `reconcile_marker` resolves the tie, it does
  // not concatenate.
  const marked = lines.filter((l) => l.includes("🪦") || l.includes("🕸️"));
  assert.equal(marked.length, 2, "two marked rows, no more");
  for (const line of marked) {
    assert.ok(!(line.includes("🪦") && line.includes("🕸️")), "a row wears one marker at most");
  }
  // No fixture folds a **poisoned** card, so the footer's `✕` note and its `POISON_RECOVERY`
  // sentence are unreached by every golden here. They are reachable only from a wire the
  // recorder never captured; saying so is cheaper than a hand-written frame the fixtures'
  // own rule forbids.
  assert.ok(
    Object.values(board.services).every((svc) => !svc.poisoned),
    "no capture folds a poisoned card — the note arm is unrendered, deliberately",
  );
});

test("a board left alone recedes what has gone quiet", () => {
  // The same live board twenty minutes on — the tab nobody closed. Every age crosses the
  // five-minute freshness window, so the `Last Activity` column recedes as a column rather
  // than a cell, the countdowns walk down, and the host-load strip ages out of its own window
  // and leaves the band empty. All of it is clock, none of it is wire: the fixture is the one
  // the overview renders, read at a later instant.
  const { board, at } = liveBoard();
  const fresh = layout(board, { cols: 100, rows: 30, now: at + 1000, version: "0.2.123" });
  const aged = layout(board, { cols: 100, rows: 30, now: at + 20 * 60 * 1000, version: "0.2.123" });
  assertGrid(aged, 100, 30);
  assertGolden("aged-100x30.txt", aged);
  // The activity ages carry the recession the fresh screen's do not — the one bit
  // `liveness_cell` mints beside the number, asserted as the difference between two clocks
  // over one board rather than as a tone written down.
  const ages = (rows) =>
    rows.flatMap((row) => row.filter((c) => /^\d+[smhd]( \d+[smhd])?$/.test(c.text)).map((c) => [c.text, c.fg]));
  assert.ok(ages(fresh).some(([, fg]) => fg !== "recede"), "the fresh screen keeps its ages at full weight");
  assert.ok(
    ages(aged).filter(([text]) => text.startsWith("20m")).every(([, fg]) => fg === "recede"),
    "…and every age past the fresh window recedes",
  );
  assert.equal(screenText(aged).split("\n")[1].trim(), "", "the load strip ages out of its own window with them");
});

// --- narrowing re-lays out ---------------------------------------------------------

/// The column labels the header row carries at `cols` — read off the rendered screen, so the
/// shed ladder is observed rather than restated.
function columnsAt(board, at, cols) {
  const header = screenText(layout(board, { cols, rows: 30, now: at + 1000, version: "0.2.123" })).split("\n")[3];
  return ["Service", "State", "Trigger", "Last Activity", "Next Run"].filter((l) => header.includes(l));
}

test("sheds right to left as the width falls", () => {
  const { board, at } = liveBoard();
  // The ladder's own rungs, **derived** by walking the width down and watching the header
  // rather than written down: a column widening in the Rust moves these with it.
  const rungs = [];
  let previous = null;
  for (let cols = 140; cols >= 30; cols -= 1) {
    const set = columnsAt(board, at, cols).join(",");
    if (previous !== null && set !== previous) rungs.push({ cols: cols + 1, set: previous });
    previous = set;
  }
  rungs.push({ cols: 30, set: previous });
  assert.deepEqual(
    rungs.map((r) => r.set.split(",")),
    [
      ["Service", "State", "Trigger", "Last Activity", "Next Run"],
      ["Service", "State", "Last Activity", "Next Run"],
      ["Service", "State", "Last Activity"],
      ["Service", "State"],
    ],
    "the ladder sheds Trigger, then Next Run, then Last Activity — static configuration before the live clocks",
  );
  assert.deepEqual(rungs.map((r) => r.cols), [90, 71, 60, 30], "at the rungs the reserves derive");

  // One golden per rung, each a width the ladder really changes shape at.
  let right = null;
  for (const cols of [100, 80, 60, 40]) {
    const rows = layout(board, { cols, rows: 30, now: at + 1000, version: "0.2.123" });
    assertGrid(rows, cols, 30);
    assertGolden(`overview-${cols}x30.txt`, rows);
    const lines = screenText(rows).split("\n");

    // The header sheds **right to left**: the telemetry cluster at each narrower width is a
    // suffix of the one before it, never a resliced set of segments. It is read off the
    // header row's **last cell** — the one `planHeader` composed it as — rather than scraped
    // back out of the rendered line, so an empty cluster reads as empty instead of as
    // whatever the left cluster's tail happens to look like.
    const tail = rows[0][rows[0].length - 1].text;
    const cluster = tail.trim() === "" ? "" : tail;
    if (right !== null) {
      assert.ok(right.endsWith(cluster), `the header sheds right-to-left at ${cols}: ${JSON.stringify(cluster)} is not a suffix of ${JSON.stringify(right)}`);
    }
    right = cluster;

    // Nothing clips a service name to nothing: every service still spells at least its first
    // grapheme, at every width the ladder walks.
    for (const name of Object.keys(board.services)) {
      const leaf = name.includes("::") ? name.slice(name.lastIndexOf("::") + 2) : name;
      assert.ok(lines.some((l) => l.includes(leaf)), `${name} still reads whole at ${cols}`);
    }
  }
});

test("a viewport too short for its chrome still composes a whole screen", () => {
  // The degenerate end of the height clip. At 100×6 the pinned bands and the footer take
  // everything, so the body is empty — and the screen is still exactly six whole rows rather
  // than a fault.
  const { board, at } = liveBoard();
  for (const height of [1, 4, 6, 12]) {
    const rows = layout(board, { cols: 100, rows: height, now: at + 1000, version: "0.2.123" });
    assertGrid(rows, 100, height);
  }
});

// --- a wide glyph costs the cells it costs -----------------------------------------

/// The board with one service renamed — the fixture-derived board, one field moved. This is a
/// width property, not a wire behaviour, so it needs no fabricated frame.
function renamed(board, from, to) {
  const svc = { ...board.services[from], name: to };
  const services = { ...board.services, [to]: svc };
  delete services[from];
  return { ...board, services, order: board.order.map((n) => (n === from ? to : n)) };
}

/// The cumulative cell offsets a row's cells start at — the row's geometry, independent of
/// what any of them says.
function boundaries(row) {
  const out = [];
  let at = 0;
  for (const cell of row) {
    out.push(at);
    at += cell.width;
  }
  return out;
}

test("a wide name costs its cells and moves nothing", () => {
  const { board, at } = liveBoard();
  const opts = { cols: 100, rows: 30, now: at + 1000, version: "0.2.123" };
  // Two names of the **same twelve cells**: one all-ASCII, one all-wide. If the wide one were
  // measured by `length` it would cost six and the row would run short; if a cluster were
  // taken for four cells it would cost twenty-four and the row would overrun.
  assert.equal(textWidth("監視サービス"), 12);
  assert.equal(textWidth("abcdefghijkl"), 12);
  const wide = layout(renamed(board, "ops::nightly", "ops::監視サービス"), opts);
  const ascii = layout(renamed(board, "ops::nightly", "ops::abcdefghijkl"), opts);
  assertGrid(wide, 100, 30);
  assertGrid(ascii, 100, 30);

  const wideRow = wide.find((r) => r.map((c) => c.text).join("").includes("監視"));
  const asciiRow = ascii.find((r) => r.map((c) => c.text).join("").includes("abcdefghijkl"));
  assert.ok(wideRow !== undefined && asciiRow !== undefined, "both rows render");
  // The strongest form of "the row's total cell count is unchanged by the glyph": with the two
  // names cut out, the two rows are the **same string**. Every pad, every column origin and
  // every following cell is where it was.
  const strip = (row) =>
    row.map((c) => c.text).join("").replace("監視サービス", "").replace("abcdefghijkl", "");
  assert.equal(strip(wideRow), strip(asciiRow), "the wide name costs exactly the cells the ASCII one does");
  // …and the geometry itself, cell by cell: the `State` column starts on the same cell.
  const stateAt = (row) => boundaries(row)[row.findIndex((c) => c.text.startsWith("▷ Queued"))];
  assert.equal(stateAt(wideRow), stateAt(asciiRow), "the `State` column is where it always is");
  // The whole screen holds too, not just the one row: the two boards differ in one name, so
  // every other row is byte-identical.
  const others = (rows) => screenText(rows).split("\n").filter((l) => !l.includes("監視") && !l.includes("abcdefghijkl"));
  assert.deepEqual(others(wide), others(ascii), "no other row moved");

  // A VS16 sequence in a name is the other half of the class: two cells by emoji presentation
  // rather than by its base scalar, which is *one* (Ambiguous).
  const vs16 = layout(renamed(board, "ops::nightly", "ops::▪️probe"), opts);
  assertGrid(vs16, 100, 30);
});

test("the glyph vocabulary measures as the tui measures it", () => {
  // Every glyph this file and the wire can put on a row, and the width `unicode-width` 0.2
  // gives it in the terminal. A future glyph outside the modelled classes fails here rather
  // than mismeasuring a row in silence.
  for (const glyph of ["🔹", "🔸", "🔷", "🔶", "▪️", "🪦", "🕸️", "📦", "📜", "🧵", "🔒", "🧹"]) {
    assert.equal(textWidth(glyph), 2, `${glyph} is two cells`);
  }
  for (const glyph of ["●", "▷", "◎", "▶", "■", "□", "✕", "◌", "⊟", "⊞", "▮", "▯", "∙", "╎", "│", "─", "↓", "↑", "·", "…", "▁", "█"]) {
    assert.equal(textWidth(glyph), 1, `${glyph} is one cell`);
  }
  assert.equal(textWidth("監視"), 4, "CJK is two cells a glyph");
  assert.equal(textWidth("ａｂ"), 4, "so are fullwidth forms");
  assert.equal(textWidth("é"), 1, "a combining mark rides its base");
  assert.equal(textWidth("a​b"), 2, "a zero-width space takes no cell");
  assert.equal(textWidth(""), 0);
});

// --- the palette --------------------------------------------------------------------

test("the stylesheet spends only the product's palette", () => {
  const raw = readFileSync(join(HERE, "dashboard.css"), "utf8");
  const css = raw.replace(/\/\*[\s\S]*?\*\//g, "");
  const rust = readFileSync(join(REPO, "crates", "tui", "src", "palette.rs"), "utf8");
  const product = [...rust.matchAll(/Color::from_u32\(0x00([0-9a-f]{2})_([0-9a-f]{4})\)/g)].map(
    ([, hi, lo]) => `#${hi}${lo}`,
  );
  assert.equal(product.length, 9, "palette.rs's truecolor arm still spells nine hues");
  // …plus the screen they sit on and the three recession tones this page adds for the text
  // that is not a status.
  const own = ["#0d1117", "#c9d1d9", "#a0a6ae", "#777f8b"];
  const found = [...new Set([...css.matchAll(/#[0-9a-fA-F]{3,8}\b/g)].map(([hex]) => hex.toLowerCase()))].sort();
  assert.deepEqual(found, [...new Set([...product, ...own])].sort(), "the stylesheet's hexes are exactly the product's plus this page's four");

  // Every role the layout can emit is spelled, and nothing else is: a role the stylesheet
  // forgot would paint as unstyled text, and one it spells for nobody is dead weight.
  const roles = [...css.matchAll(/^\.fg-([a-z-]+) \{/gm)].map(([, role]) => role).sort();
  // Swept over **both** boards: the live one never reaches a `Starting`/`Stopping` badge, so a
  // sweep of it alone would leave `caution` looking like a rule nobody emits.
  const emitted = new Set();
  for (const { board, at } of [liveBoard(), drainedBoard()]) {
    for (const cols of [100, 80, 60, 40]) {
      for (const row of layout(board, { cols, rows: 30, now: at + 1000, version: "0.2.123" })) {
        for (const cell of row) emitted.add(cell.fg);
      }
    }
  }
  for (const role of emitted) assert.ok(roles.includes(role), `dashboard.css spells the ${role} role`);
  // …and equality the other way too, so a rule that stops being reachable is caught as much as
  // one that was never written. `selection` is a background, so it is checked as its own rule.
  assert.deepEqual([...emitted].sort(), roles, "every role the stylesheet spells is one the layout emits");
  assert.match(css, /^\.bg-selection \{/m, "the selection bar has its band");
});

// --- the layout is DOM-free ---------------------------------------------------------

test("the layout names neither document nor window", () => {
  // The scan is over **code**, not prose: the comments above `netScale` say the word "window"
  // about a window of readings, and a scan that tripped on that would be a scan nobody could
  // keep. Comments are stripped first, then the two globals are looked for as identifiers.
  const code = readFileSync(join(HERE, "layout.mjs"), "utf8")
    .replace(/\/\*[\s\S]*?\*\//g, "")
    .replace(/^\s*\/\/.*$/gm, "");
  for (const forbidden of ["document", "window"]) {
    const hit = code.match(new RegExp(`\\b${forbidden}\\b`));
    assert.equal(hit, null, `layout.mjs names \`${forbidden}\`: the split with paint.mjs is what makes the goldens possible`);
  }
  // …and the mechanical half of the same proof, which is the half a rename cannot dodge: it
  // really runs under node, where there is no DOM at all, and lays a real board out.
  const { board, at } = liveBoard();
  assert.equal(layout(board, { cols: 100, rows: 30, now: at }).length, 30);
  // Its partner is the one that does the DOM work, so the split is asserted from both sides.
  const painter = readFileSync(join(HERE, "paint.mjs"), "utf8");
  assert.match(painter, /document\.createElement/, "paint.mjs is where the DOM lives");
});

// --- the footer's own contract ------------------------------------------------------

/// The footer rows of a screen — everything below the last body row, which is the tail the
/// ladder painted.
function footerOf(rows, height) {
  return screenText(rows).split("\n").slice(-height);
}

test("the footer advertises no unpressable key", () => {
  const { board, at } = liveBoard();
  const rows = layout(board, { cols: 120, rows: 30, now: at + 1000, version: "0.2.123" });
  const footer = footerOf(rows, 3).join("\n");
  // A bound key the selection cannot take **holds its slot**: the first row is `janitor`,
  // which is `Stopped`, so `s start` is live and `x stop`/`t trigger` are there but gated.
  for (const cell of ["s start", "x stop", "t trigger", "r restart", "o output", "? help", "q quit"]) {
    assert.ok(footer.includes(cell), `the footer carries ${cell}`);
  }
  // …while an **unbound** action renders nothing at all. The drain is the reachable case: it
  // empties the chord list for every operator verb, and the cells vanish rather than dimming.
  const drained = drainedBoard();
  const quitFooter = footerOf(
    layout(drained.board, { cols: 120, rows: 30, now: drained.at + 1000, version: "0.2.123" }),
    3,
  ).join("\n");
  for (const cell of ["s start", "x stop", "t trigger", "r restart", "+ widen", "- narrow", "Ctrl+R reload"]) {
    assert.ok(!quitFooter.includes(cell), `${cell} is unbound while draining, so it is absent — not dim`);
  }
});

// --- the look: what is dim, what is bold, and where the band falls -------------------
//
// The goldens carry all three as planes, so every one of these is guarded there too. They are
// written out as well because a plane diff says *a* cell moved and these say **which** rule
// broke.

test("a gated hint is dim and a live one is not", () => {
  const { board, at } = liveBoard();
  const rows = layout(board, { cols: 120, rows: 30, now: at + 1000, version: "0.2.123" });
  // The `legend`-toned label cell of a footer hint, with the `bright` key glyph that precedes
  // it — the two cells `hintRowCells` mints from one hint, which must agree on the bit.
  const hint = (label) => {
    for (const row of rows) {
      const at = row.findIndex((c) => c.fg === "legend" && c.text === label);
      if (at === -1) continue;
      const key = row.slice(0, at).reverse().find((c) => c.fg === "bright");
      return { label: row[at], key };
    }
    return undefined;
  };
  // The cursor is on `janitor`, which is `Stopped`: `s` can act on it; `x` and `t` are bound
  // and cannot. That is the whole gated/unbound distinction in one row.
  for (const [label, dim] of [["start", false], ["stop", true], ["trigger", true]]) {
    const cells = hint(label);
    assert.ok(cells !== undefined, `the footer carries ${label}`);
    assert.equal(cells.label.dim, dim, `${label} is ${dim ? "gated, so dim" : "live, so lit"} against a Stopped row`);
    assert.equal(cells.key.dim, dim, `${label}'s key glyph carries the same weight its label does`);
  }
  // …and the shape is the point: gated or live, the cell is the same width in the same slot.
  assert.equal(hint("stop").label.width, textWidth("stop"));
});

test("the selection bar sits over the cursor's row and follows it", () => {
  const { board, at } = liveBoard();
  const banded = (selected) => {
    const rows = layout(board, { cols: 100, rows: 30, now: at + 1000, version: "0.2.123", selected });
    assertGrid(rows, 100, 30);
    const at_ = rows.findIndex((row) => row.some((c) => c.bg === "selection"));
    assert.notEqual(at_, -1, `some row carries the band at selected=${selected}`);
    assert.equal(
      rows.filter((row) => row.some((c) => c.bg === "selection")).length,
      1,
      "exactly one row is banded",
    );
    // The band is the **whole** row, edge to edge: a bar that stopped at the last glyph would
    // leave the cursor's row half-lit at every width.
    assert.ok(rows[at_].every((c) => c.bg === "selection"), "every cell of the banded row carries it");
    return at_;
  };
  const first = banded(0);
  // The first body row is the one below the pinned chrome — title, strip, spacer, columns.
  assert.equal(first, 4, "the cursor's row is the first body row");
  assert.equal(banded(2), first + 2, "the band moves with the cursor, row for row");
  // Out of range is a real arm, not a fault: no band at all, and the screen still composes.
  const none = layout(board, { cols: 100, rows: 30, now: at + 1000, version: "0.2.123", selected: 999 });
  assertGrid(none, 100, 30);
  assert.ok(none.every((row) => row.every((c) => c.bg === null)), "a cursor off the list bands nothing");
});

test("the load strip lights its newest reading and recedes the history", () => {
  const { board, at } = liveBoard();
  const rows = layout(board, { cols: 100, rows: 30, now: at + 1000, version: "0.2.123" });
  const strip = rows[1];
  const isLane = (c) => c.text !== "" && [...c.text].every((ch) => TREND_LADDER.includes(ch));
  const lit = strip.map((c, i) => [c, i]).filter(([c]) => isLane(c) && !c.dim);
  assert.equal(lit.length, 4, "four lanes — cpu, mem, net down, net up — each with one lit cell");
  for (const [c, i] of lit) {
    assert.equal(c.width, 1, "the lit cell is the newest reading alone");
    assert.ok(strip[i - 1].dim, "…and everything older than it recedes");
  }
  // The other half of the recession: the labels and connectors are dim, the values are not.
  const label = strip.find((c) => c.text === "CPU ");
  assert.ok(label !== undefined && label.dim, "the lane's label recedes");
  // The column header is the page's one bold band — the labels, nothing else on the row.
  const header = rows[3];
  for (const c of header) {
    assert.equal(c.bold, c.text.trim() !== "", `${JSON.stringify(c.text)} is bold exactly when it is a label`);
  }
});

test("the key glyphs are canonical", () => {
  // The javascript restatement of `legend::assert_canonical_key_glyphs`: named and modifier
  // keys take the help overlay's Title-case spelling, and no key cell wears a bracket — keys
  // whiten structurally, never with a `[…]` delimiter.
  const { board, at } = liveBoard();
  const seen = new Set();
  for (const cols of [120, 100, 80]) {
    for (const line of footerOf(layout(board, { cols, rows: 30, now: at + 1000, version: "0.2.123" }), 3)) {
      for (const word of line.split(/\s+/)) if (word !== "") seen.add(word);
    }
  }
  const text = [...seen].join(" ");
  for (const bad of ["ctrl-", "[", "]"]) {
    assert.ok(!text.includes(bad), `the footer spells no ${bad}: ${text}`);
  }
  for (const bad of ["enter", "esc", "pgup", "pgdn"]) {
    assert.ok(!seen.has(bad), `${bad} takes its Title-case form`);
  }
  assert.ok(seen.has("Enter"), "…which is what it takes: Enter");
  assert.ok(seen.has("Ctrl+R"), "and Ctrl+R");
});

// --- the `/` needle ------------------------------------------------------------------

test("a needle filters the board and says so in the footer", () => {
  const { board, at } = liveBoard();
  const rows = layout(board, { cols: 100, rows: 30, now: at + 1000, version: "0.2.123", filter: "ops" });
  assertGrid(rows, 100, 30);
  assertGolden("filtered-100x30.txt", rows);
  const text = screenText(rows);
  assert.ok(text.includes("⊟ 📦 ops"), "the surviving group keeps its header");
  assert.ok(!text.includes("janitor"), "a non-matching root row is gone");
  assert.ok(text.includes("/ops (esc)"), "and the footer carries the clear affordance at its own glyph");
});

// --- the shared formatter -------------------------------------------------------------

test("durations spell the two largest units", () => {
  // `layout::format_elapsed`'s own tiers, including the whole-unit case that drops its
  // trailing zero — the one formatter the header, a badge, an age and a countdown all read.
  assert.equal(formatElapsed(0), "0s");
  assert.equal(formatElapsed(45_000), "45s");
  assert.equal(formatElapsed(62_000), "1m 2s");
  assert.equal(formatElapsed(60_000), "1m");
  assert.equal(formatElapsed(14_580_000), "4h 3m");
  assert.equal(formatElapsed(3_600_000), "1h");
  assert.equal(formatElapsed(273_600_000), "3d 4h");
});
