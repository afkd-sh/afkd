# ADR-0066 — Service groups and the collapsible tree view in `afkd top`

Status: accepted, **superseded in part by
[ADR-0072](0072-namespaced-top-level-names.md)** (the `group` key, the
`.conf`-basename default and the `group none` sentinel are retired — a service's
**namespace** becomes its bucket; the tree render, the `#`-numbering invariant,
the keys and group-as-identity all stand). 2026-07-13. A **service group** — a
render-time bucket every
service belongs to exactly once — and a **collapsible tree** replacing the flat
dashboard list in `afkd top`. The default group is the basename of the `.conf`
file a service was defined in (`lunchbox.conf`); an optional `group "<name>"`
property overrides it. This is a **design-only** record (like
[ADR-0063](0063-log-lines-on-the-control-wire.md)): it fixes the design every
sibling change in this family builds against, so a change can land the DSL key, the
row kind, or the wire field without re-deciding the shape. No code, config, or
test ships with this ADR.

Scope: one new `Service.group` field filled at load, one optional interpolable
`group` DSL property, one additive `ServiceState.group` on the wire (behind
`#[serde(default)]`, **no `PROTO_VERSION` bump** —
[ADR-0060](0060-client-server-split-and-afkd-top.md) §3), a render-time
bucketing pass in `afkd top`, and a key rebind moving the log view off `l`. It
reuses the service-property shape of
[ADR-0043](0043-service-autostart-property.md), the interpolation of
[ADR-0056](0056-env-var-references-in-config-values.md) /
[ADR-0061](0061-config-dsl-map-foreach.md), and the list/tree render of
[ADR-0024](0024-interactive-tui-dashboard.md) /
[ADR-0025](0025-tui-list-view.md). No new state machine, no headless path, no
flat-list degrade mode.

---

## Context

The `afkd top` dashboard renders every service as a flat list
([ADR-0024](0024-interactive-tui-dashboard.md) /
[ADR-0025](0025-tui-list-view.md)). An operator running afkd against many
projects spreads their services across many `.conf` files (one per project,
pulled together with `include`), and wants them bucketed on the dashboard the
same way they are bucketed on disk — a collapsible section per project — rather
than one long undifferentiated column.

Nothing in the model records which bucket a service belongs to. `Service`
(`crates/config/src/model.rs:594`) carries no source-file provenance at all
(only `Sandbox`, `crates/config/src/semantic.rs:221`, records a `file`), and the
wire's `ServiceState` (`crates/app/src/proto.rs:379`) carries no grouping. This
ADR adds the grouping and the tree that renders it.

## Decision — grouping

Every service belongs to **exactly one** group. (Relaxed to **at most one** by the
2026-07-15 amendment below — `group none` opts a service out of every bucket.)

- **Default group = the basename of the defining `.conf`, extension included.**
  A service defined in `lunchbox.conf` groups as `lunchbox.conf` (not
  `lunchbox`); a service written directly in the root `afkd.conf` groups as
  `afkd.conf`. The suffix is kept deliberately — see the merge rule below.
- **Optional `group "<name>"` override.** A service-level scalar property, the
  same value class as any scalar property
  ([ADR-0043](0043-service-autostart-property.md) shape). It is **interpolable**:
  `@CONST`, `@{MAP:key}`, `@{env:VAR}` all resolve, and a `foreach` loop var
  substitutes into it, all through the existing const/map/env resolve pass
  ([ADR-0056](0056-env-var-references-in-config-values.md) /
  [ADR-0061](0061-config-dsl-map-foreach.md) §5). The **resolved** group string
  is what lands on the service; a raw path never does.
- **Collision merges.** A custom `group` whose resolved value equals a
  file-derived name is folded into that same group — not a fault, not a warning.
  Keeping the `.conf` suffix on defaults makes such a collision vanishingly
  unlikely (a custom name would have to end in `.conf`), which is *why* the
  suffix is kept.

**The load seam.** The resolved group string lands as a new `Service.group`
field. Where an explicit `group` is absent, the default is filled from the
parser's current-file provenance — the same provenance
`Sandbox.file` already captures at
`crates/config/src/semantic.rs:221` — at the lower/resolve stage that knows the
file it is currently reading. `Service` gains a group where it records no source
file today.

## Decision — the tree

The dashboard **always** draws the tree, through a single render path — even
when every service is in one group. There is no flat-list degrade mode to
maintain or test.

- **Order.** Groups appear in the order their **first member** appears in config
  order. No sorting of groups or members.
- **Icon.** 📜 for a file-derived group, 📦 for a custom `group` name. A
  file-derived group's name is a `.conf` file, which *is* a declaration — a
  script, not a directory — so 📜 ("the document that declared them") fits better
  than a folder 📁. Per-group icon customization is future work; this ADR fixes
  only the two defaults.
- **State badge.** A group row shows **no** state badge in the resting case.
  The one exception: if a member is `Crashed`, the group row shows the error
  badge. Health is surfaced; ordinary running/stopped state is not.
- **Rollups.** A group row carries member count, summed runs and errors, and the
  longest in-flight elapsed of any member. Its Activity cell is left **blank**,
  and the member count is no longer drawn on the row (see the two amendments
  below).
- **Numbering.** The `#` quick-select stays **global 1..N over services**,
  skipping group rows — a group row is never a `#` target, and inserting groups
  never renumbers the services.

**Amendment (2026-07-14) — group rows drop the aggregate sparkline.** The
original decision above put an aggregate sparkline on the group row. It is
removed: a group row now leaves its Activity cell blank. The aggregate line was
mean-scaled across members, so a spike in one member and flat lines in the rest
read as a small bump in "the group" — a shape that belongs to no member and
traces back to none. It is **lossy** in a way the other group cells are not: the
summed runs/errors are exact sums, the longest in-flight elapsed is an exact max,
and the `✕` crash badge is an exact any. A mean-scaled waveform is neither a sum
nor a max, and the per-service lines directly below already say everything true
about each member's activity. A **collapsed** busy group therefore shows no
waveform; that signal is carried instead by the crash badge (State cell) and the
longest in-flight Elapsed cell, both of which survive a collapse. This is the
accepted trade.

**Amendment (2026-08-05) — the group row drops its `(N)` member count.** The
original decision above put the member count on the group row, spelled as a
parenthesized suffix after the name (`📦 webshop (2)`). It is removed, from every
header at every depth, expanded **and** collapsed. The reason is the sparkline
one directly above, arrived at from the other side: since
[ADR-0073](0073-n-level-namespaces.md) the tree is n-level and the count is
*transitive*, so a nested tree spends a parenthesis pair per level restating what
the rows directly beneath already show — `ops (1)` → `db (1)` → `backup (1)` over
one leaf. It also costs Service-column width on every header, that column being
content-fit to the fully expanded tree. On the **footer** it was worse than
redundant: the group arm printed `📦 acme::webshop (2) · 2 services · `, two
spellings of one number three cells apart.

The surviving count is the footer's **worded** one. It is the one place the
number still earns its cell: it is recomputed from `selected_targets()`, so it
describes the `/`-filtered, subtree-folded set an operator key would actually fan
over, and a word carries singular/plural on a prose line. A **collapsed** header
therefore says what it hides through its rollup cells (the crash badge and the
longest in-flight elapsed, both of which survive a collapse — see the amendment
above) plus that footer word while it is selected; the count itself stays
transitive in the model, in the rollup and in the fan-out. This is the accepted
trade.

**Amendment (2026-08-11) — the footer's worded count goes too.** The list footer
no longer names its selection at all: both selection arms are hotkeys only, the
selection being carried by the row's own highlight bar. So the paragraph above
loses its surviving count with the rest of the group arm's prefix. The count is
still stated where it decides something — the confirm modal titles a group
operation with its blast radius (`Start 4 services?`) — and an expanded group
shows its members as rows. Nothing in the list draws a number; the model's
`members`, the rollup and the fan-out are unchanged.

## Decision — collapse state

Collapse/expand is **client-owned** and not persisted to disk; it lives in the
client's UI model, alongside the other view state
([ADR-0025](0025-tui-list-view.md)). (It does cross the wire, and it does survive
a reconnect — see the amendment below.)

Groups open **collapsed by default**. A freshly attached (or reconnect-reseeded)
`afkd top` shows only the group headers with their rollup cells — no member
rows — so a host with several projects no longer paints as one long wall. (The
headers carried a `(N)` member count when this was written; the 2026-08-05
amendment above removed it, leaving the crash badge, the Liveness rollup and the
selected header's footer word as what a collapsed group says.) The UI
model tracks the set of **expanded** group names (a group absent from it is
collapsed), so a fresh model is fully collapsed with no seeding, and a
reload-added group is collapsed automatically (it is simply not in the set). A
top-level (`group none`) service has no header to fold, so it stays a visible
row at boot. **Boot selection lands on the first group header** (row 0) rather
than a member — with the members hidden there is no member row to land on, and a
group header is itself actionable (a group hotkey fans to its members, `l`
expands it). A user's expand **persists within the session**: a reload fold
(added/changed) never touches the expanded set, so an opened group stays open
across a reload; a reconnect reseed builds a fresh model, which is then restored
from the daemon's held state (see the amendment below).

**Amendment (2026-07-21) — the fold state is daemon-held across a reconnect.**
The original decision above said the fold "never travels the wire", that two
clients "have independent trees", and that a reconnect reseed re-collapses. All
three are retracted. Every re-attach — a daemon restart is not the only trigger —
made the operator re-expand the groups and re-open the peeks they were watching,
which is the whole board on a host with several projects.

- **What crosses.** The expanded group **paths** and the open activity **peeks**
  (service names) — the fold, and nothing else (extended below). Selection, filter, view mode and
  the run-view sets stay per-session: the run-view sets are keyed by per-service
  node ids a restarted daemon re-mints and are cleared on every (re)enter by
  design, and a restored cursor on a row that has since moved is a surprise, not
  a convenience.
- **The wire.** A new inbound `Frame::View` the client pushes **on change** (not
  at detach, which a killed connection never gets to send), deduped against the
  last pushed value; and an additive `view` field on the attach `Meta::Snapshot`
  the daemon replays. Both additive, so an older daemon decodes the push to
  `Frame::Unknown` and an older client ignores a `view` it does not know — **no
  `PROTO_VERSION` bump**.
- **Whose state.** One shared, **last-writer-wins** blob. afkd has no client
  identity and is a single-operator daemon; every other daemon-held truth is
  already shared. Keying it would mean inventing a session id in the handshake
  plus an eviction policy for ids that never come back — a multi-operator case
  afkd does not have. Two attached dashboards therefore fold each other's boards:
  accepted, and the reason this paragraph exists.
- **In memory only.** The blob lives in the daemon's registry and dies with the
  process: a daemon **restart** legitimately loses it and the board boots fully
  collapsed. Nothing is written to disk, and the fold is never seeded from
  config.
- **Unknown names are inert.** The daemon stores the names opaquely and never
  validates them against its service set; the client restores them verbatim.
  Both sets are lookup-only, so a service the config dropped between attaches
  renders no row and faults nothing — the same rule a top-level service's inert
  collapse key already models — and if it comes back, its fold comes back with
  it.

**Amendment (2026-07-22) — the `f` flat toggle crosses with the fold.** The
"and nothing else" above is narrowed by one field: whether the overview renders
**flat** (`f`, every service a top-level qualified row, no group headers) joins
`expanded`/`peeked` in the same blob. Remembering which groups are open while
forgetting whether there are groups at all was incoherent — the flat choice is
the *coarser* of the two, and it was the one a re-attach dropped. It is an
additive `#[serde(default)]` bool that a grouped client does not even serialize,
so an older peer's blob still decodes (to grouped, the right default) and there
is still **no `PROTO_VERSION` bump**; the daemon still never interprets it; and
it inherits the last-writer-wins sharing above, so two attached dashboards now
flip each other's view mode as well as each other's folds. Restoring it never
touches `expanded` — a client that reconnects into flat view still carries the
folds it left, so toggling back to grouped lands on the board it left.

**Amendment (2026-07-28) — the flat overview is the default, the toggle moves to
`v`, and grouped view boots expanded.** Three linked reversals, all of the
*defaults* above; nothing about what either view renders changes — except the
top-level lead-in, in the trailing note below.

1. **The flat overview boots.** `UiState`'s view field starts on the flat list —
   every service a top-level, fully-qualified `depth: 0` row in config order,
   each still followed by its peek block — and the grouped tree is the opt-in
   half of the toggle. "Groups default to collapsed" plus an empty `expanded` set
   meant the first frame of a namespaced config was *nothing but folded headers*:
   not one service, not one badge, not one `Next`, and `selected_card()` `None`
   on a header until the operator pressed `L`. The dashboard's whole job is to
   answer "what is running" in frame one, so the board now boots on the view that
   answers it, and `select_initial` lands on the first **service**.
2. **The key is `v`, and the keymap action is `view`.** A mode key names the
   destination it would go to and toggles (the run view's `Tab tree`/`Tab log`,
   `f follow ●/○`, `docs/tui-style.md` §7), which is how this key already labels itself — `v
   grouped` while flat, `v flat` while grouped. Keeping it on `f` would leave a
   mnemonic pointing at the side you are already standing on half the time, so
   the binding moved from the (now free) `f` to the (previously unbound) `v` and
   the action was renamed `flat` → `view`. `f` is therefore **unbound in
   `overview`** and stays `follow` in `output.tree`/`output.log`, which is now the
   only `f` in the app. Per [ADR-0069](0069-no-backward-compat-before-1.0.md) the
   old spelling is not aliased: a `keys { overview { flat f } }` block is a
   `ConfigError::KeyUnknownAction`, and a stray `f` in the overview does nothing.
3. **Grouped view boots expanded.** `DashboardModel::seed` seeds `expanded` with
   every group path the cards imply (each non-empty `group` plus its `::`
   prefixes — the same set `build_rows`' `insert` find-or-creates), so the first
   `v` of a session lands on a board of services rather than the headers-only
   frame item 1 is about. A **seed, not a latch**: no new field and no second
   "have I been to grouped yet" state to keep honest. `expand_all_groups` could
   not be reused — it sources its paths from `expanded_rows`, which follows the
   view flag, so under a flat default it would find no group row and expand
   nothing. After the seed the set is the operator's: `H`/`h` fold, and the
   toggle still neither reads nor writes `expanded` (the 2026-07-22 invariant), so
   a flip out to flat and back finds it exactly as it was left.

**Note — the flat overview draws no chevron lead-in.** Not a fourth reversal (it
is not a default), but the one rendering difference the three above did carry
with them. The 2026-07-15 amendment's rendering rule — a top-level service indented by
the group header's chevron lead-in so its icon shares the group-icon column — is a
**grouped-tree** rule: it reserves a column for a glyph *another row* draws. The
flat overview renders no group header at all, so there is nothing to align
against, and every row's icon flushes to column 0, under the `Service` header's
own `S`. The decision is read from the view flag in one place
(`layout::top_level_lead`), which both the service row and its activity peek
consume, and it is keyed on the **view**, never the content: a grouped board whose
services all happen to be un-namespaced still spends the lead-in. The two views'
`Service` columns therefore sit at different widths — as they already did, and by
a wider margin, flat view spelling every name fully qualified where grouped view
spells the leaf under its header.

The wire field **inverted** with the default: `ViewState.flat` became
`ViewState.grouped`, same `#[serde(default, skip_serializing_if = "is_false")]`,
so absent still means *the default* — now flat. That keeps the skip's whole point
intact (the default board costs no bytes, and a peer that never knew the field
decodes to it), which flipping the default without renaming would have inverted.
Still **no `PROTO_VERSION` bump**: the daemon stores the blob opaquely and never
interprets it, so this is a client-side rename plus its `view_to_wire`/
`view_from_wire` seam. The 2026-07-22 amendment's "(to grouped, the right
default)" is **superseded, not edited** — that sentence records what was true
then.

Two lossy corners, accepted rather than worked around:

- A restored blob **wins over** the boot seed (`restore_view_state` replaces
  `expanded`), which is correct — it is the fold the operator left, and the daemon
  holds `None` until some client pushes, so a first attach keeps the seed. But a
  blob that says flat with an *empty* `expanded` (the operator collapsed
  everything, then flipped to flat, then reattached) is indistinguishable from
  "never entered grouped", and clears the seed: the next `v` lands collapsed.
  A "have I been to grouped" flag on the wire is exactly the second state the
  seed-at-boot design exists to avoid, and `L` is one key.
- A config **reload** adds cards without re-seeding, so a group that appears
  after boot is collapsed until `L`.

## Decision — keys

- **`enter` / `space`** toggle the selected group's collapse state.
- **`←` / `h`** collapse, **`→` / `l`** expand.

That claims `l`, which today opens the log view (list-mode `LogToggle` at
`crates/tui/src/shell.rs:1539`). **The log view moves `l → o`** ("output"). `o`
is confirmed unbound in the list keymap
(`translate_list_key`, `crates/tui/src/shell.rs:1523-1560`), it is a single
unshifted lowercase letter matching the existing operator-key convention
(`s`/`x`/`t`/`r`/`l`/`i` are all bare lowercase), and it reads mnemonically as
"output". **Rejected** `L` (a shifted key breaks the all-lowercase list-key
convention and reads as a distinct modifier binding) and `v` (no mnemonic tie to
logs). The rebind is symmetric — both the list-mode *open* and the log-view-mode
*toggle-back* move off `l`. The full corrected blast radius, so sibling changes
inherit an accurate site list:

- list-mode open `l → o`: `crates/tui/src/shell.rs:1539`
- log-view toggle-back `l → o`: `crates/tui/src/shell.rs:1495`
- footer `[l] log`: `crates/tui/src/layout.rs:429` and `:456`
- help legend `[l] log view`: `crates/tui/src/help.rs:31`; `[l/esc] back`: `:46`
- log-view footer `[l/esc] back`: `crates/tui/src/logview.rs:161`
- the e2e drive `b"l" → b"o"`:
  `crates/cli/tests/e2e_top.rs:876-923`
  (`top_log_view_opens_and_renders_the_service_log`, sends at 909 and 919)

**Operator keys on a group row.** `s` / `x` / `t` / `r` on a group **fan out**
to every member that can currently take the op, silently skipping those that
cannot — `t` on a group fires every idle member at once. `o` (log) and `i`
(info) on a group row are **inert** — there is no single log or info surface for
a bucket of services.

**Amended** (in-record): a fan-out that would act on **more than one** service
raises the [0026](0026-service-control-seam.md) confirm modal first — the verb,
the count, the target list, and an `N skipped` line — and acts only on `y`. The
original "no confirmation modal" reading held only while the per-member gating
was the whole safety story; it is not, for a keystroke that drains N live
pipelines at once. A fan-out over **one** eligible member (and every
individual-service row) still applies immediately, so the common case keeps its
single keystroke.

## Decision — reload identity (`group` is identity, not provenance)

`impl StripSpans for Service` (`crates/config/src/semantic.rs:171`) exhaustively
destructures every field and decides whether it survives into the cold-reload
drift comparison ([ADR-0028](0028-cold-reload.md)). The new `group` field is
**destructured and left intact** (like `name: _`) — **not** zeroed the way
`line` is, and **not** erased the way `Sandbox::strip_spans` erases `file`
(`*file = PathBuf::new()`, `crates/config/src/semantic.rs:233`). So a `group`
change **marks the running service stale** (`*`, "restart to adopt").

The reasoning, recorded because this is the one genuinely load-bearing call:
`Sandbox` erases `file` because "the same policy spliced through a different
`include` is the same policy" — provenance the operator never sees. `group` is
different: it is **rendered on the dashboard**. A service running under group A
while the config now says group B is genuinely out of sync, and `*` is exactly
the right signal. The default is file-basename-derived, but that value is stable
under re-`include` (the basename is of the *defining* file, not the includer),
so the only ways a group changes are an explicit `group` edit or moving the
definition to another file — both deliberate operator edits, so the stale mark
is never surprising.

**Rejected alternative:** treat `group` like `Sandbox.file` (strip it → a change
never marks stale). Rejected because it would hide a *visible* drift behind a
provenance analogy that breaks the moment the value is displayed. If group-as-provenance
is wanted later, it is a one-line flip in the `strip_spans`
implementation plus an ADR amendment — cheap to revise, which is why the
rejected alternative is recorded here.

## Decision — the empty group

**Superseded by the 2026-07-15 amendment below:** the synthetic `(ungrouped)`
bucket is removed, and an empty group now renders as a top-level row. The reason it
existed — a reload-added service arriving with no group — no longer occurs, because
`ServiceEvent::Added` now carries the service's real group.

`BroadcastReporter::emit` appends a reload-added service the seed never saw with
bare metadata — empty `trigger_label` (`crates/app/src/host.rs:573`), and now an
empty `group`. An empty group string is neither file-derived nor a real custom
name, so it renders under a synthetic group labelled **`(ungrouped)`**:

- ordered **after** every real group (it has no config-order first member to
  slot by),
- carrying the 📦 custom icon (it is not file-derived).

The parenthesized label follows the existing `(orphan)` footer convention and
cannot collide with a real group named `ungrouped`. This is a **transient**
bucket: the daemon's next full snapshot carries real metadata and the service
migrates to its true group.

## Amendment (2026-07-15) — `group none`: at most once, not exactly once

The **"exactly once"** invariant above (Status line, *Decision — grouping*) is
relaxed to **"at most once"**: a service may opt out of every bucket and render at
the **top level** of the tree. The opt-out is the bare word **`group none`**
(reusing the `none` keyword that is already a trigger kind).

- **Rendering.** In the grouped tree (the flat overview flushes every row to
  column 0 — see the 2026-07-28 amendment above), a top-level service is a **peer
  row** of the group headers: no header above it and no `├─`/`└─` connector, but
  indented by the group header's chevron lead-in (`⊟` + a space) so its icon
  shares the **group-icon column** —
  every top-of-hierarchy icon in one column, with grouped members a step further in
  at their 3-cell connector. It takes its own slot in the same first-appearance order (a
  `group none` service written between two grouped ones sits between their
  headers), is still `#`-numbered as a service, and — having no parent group —
  makes the collapse keys (`Enter`/`Space`/`h`/`l`) inert on it (the footer keys
  off the row kind, so it shows the **service** footer, never the group one).
- **Bare `none` is the sentinel; `group "none"` is a literal group named `none`.**
  The parser peeks the operand's token *kind*: an unquoted `none` (a `Word`) is the
  sentinel, a quoted `"none"` (a `Str`) is a value. This is the one DSL seam where
  quotedness is load-bearing, and it is deliberate: the sentinel is a **parse-time**
  decision, so **interpolation can never produce it** — `group "@{env:GRP}"` with
  `GRP=none`, or a `@CONST`/`foreach` value resolving to `none`, stays a literal
  group named `none`, and an env var can never silently hoist a service to the top
  level. A group *can* still be named `none` — via quotes. This was chosen over the
  simpler "any resolved value equal to `none` is the sentinel", which would ban any
  group from ever being named `none` and would let an env var hoist a service unseen.
- **The lowering.** The sentinel lowers `Service.group` to the empty string `""`,
  and `""` now means **top level** everywhere downstream — the single meaning left
  for it. This **replaces** the *Decision — the empty group* section above: there is
  no longer a synthetic **`(ungrouped)`** bucket. That bucket existed only to hold a
  reload-added service whose wire metadata arrived without a group; that hole has
  since been closed (`ServiceEvent::Added` carries the service's real group and
  icon), so the sole remaining producer of an empty group is the `group none`
  sentinel.
- **No wire change.** `Service.group` stays `String` and `ServiceState.group` stays
  its `#[serde(default)]` field — regrouping (including a hoist to the top level)
  remains a semantic-identity `Changed`, never an orphan+re-add, and **no
  `PROTO_VERSION` bump** is needed. Against a daemon old enough never to send
  `group`, every service now draws at the top level (previously all under one
  `(ungrouped)` header) — an accepted version-mismatch surface, since afkd carries
  no backward-compat before 1.0 ([ADR-0069](0069-no-backward-compat-before-1.0.md)).

## Relationships

- **[ADR-0043](0043-service-autostart-property.md) (service property shape).**
  `group` is a service-level property in the same mould as `autostart` — one key
  on the `service` block threaded onto the model. Unlike `autostart` it is a
  string, and it is interpolable.
- **[ADR-0060](0060-client-server-split-and-afkd-top.md) §3 (additive wire
  fields).** `ServiceState.group` rides `#[serde(default)]`, exactly as `busy_ms`
  does today (`crates/app/src/proto.rs:379`), so an older daemon's snapshot
  decodes to an empty group. **No `PROTO_VERSION` bump** — this is an additive
  field, the case §3 reserves the no-bump rule for.
- **[ADR-0028](0028-cold-reload.md) (cold reload).** `group` feeds the `stale`
  comparison, not just `changed`: it is left intact by `strip_spans` (above), so
  a running service whose config group changed is marked `*`.
- **[ADR-0024](0024-interactive-tui-dashboard.md) /
  [ADR-0025](0025-tui-list-view.md) (the dashboard render).** The tree replaces
  the flat list as the single render path; the log-view rekey touches
  [ADR-0027](0027-log-capture-seam.md)'s log surface only in its key binding.
- **[ADR-0056](0056-env-var-references-in-config-values.md) /
  [ADR-0061](0061-config-dsl-map-foreach.md) §5 (interpolation).** The `group`
  value reuses the existing `@CONST` / `@{MAP:key}` / `@{env:VAR}` / `foreach`
  substitution; no new syntax.

## Consequences

- The design is **additive**: one `Service` field, one optional DSL key, one
  wire field, a render-time bucketing pass, and a symmetric key rebind
  (`l → o`). No new state machine, control verb, or reload path.
- **The `#` numbering invariant holds across the tree** — quick-select stays
  1..N over services regardless of how they bucket, so an operator's muscle
  memory survives a config regrouping.
- **A transient `(ungrouped)` window** exists between a reload adding a service
  and the next full snapshot; the label is reserved, parenthesized, and
  self-correcting, so the risk is purely cosmetic.
- **Group-as-identity is the load-bearing bet.** It marks a regrouped running
  service stale, which is correct while the value is UI-visible; the reversal
  path (strip → never stale) is one line and an amendment, with its rationale
  already on record above.
- **Non-goals.** The implementation of any of the above; a flat-list degrade
  mode; per-group icon customization; a headless grouping path (`afkd status`
  stays flat and file-based). Each is future work, named here only so a sibling
  change does not read them into this ADR's scope.
