# The code-quality bar

This is a Rust codebase that holds a **high** bar: soundness, correctness, clear separation of
concerns, and idiomatic Rust. Match the style, naming and comment density of the code around a
change, where that code follows these rules. *No hacks* in
[`00-conventions.md`](00-conventions.md) comes before all of them, and the tests have
[a page of their own](20-tests.md).

Each topic below opens with the official sources afkd follows, says what the gate checks, and
states as afkd's own only what those sources leave open. A departure from a source is either
fixed or kept on purpose, with its reason here, under the source it departs from.

One rule the sources leave open applies to every topic. The API guidelines are written for a
published crate's public API, and nothing here is published, so afkd reads them this way:

- Every `pub` item is held to every guideline, since each crate is an API to the others.
- Crate-private code is held to the guidelines a lint or a scan reads mechanically, where one
  rule costs nothing to apply everywhere: the clippy lints, `()` as an error, and a reader or
  writer taken by `&mut`.
- A `pub(crate)` type that is an error only to its own module, read by one `match` and never
  boxed into a `dyn Error` chain, needs no `Error` impl. An afk-language error **value**, such
  as `engine::eval::value::CallError`, is not a Rust error at all.

## One job each

No official source covers this. A reader holds it.

- Each function, type, module and crate has one job and one reason to change. Its doc comment
  says that job in one sentence. If the sentence needs an "and", split it.
- Two decisions that do not depend on each other are two functions.
- Deciding is apart from doing. Logic takes values and returns values, and its caller reads the
  file, the clock or the process and carries out the result.
- A general part names nothing of the part that uses it. The dependencies between modules go one
  way, as those between the crates do ([`CONTRIBUTING.md`](../../CONTRIBUTING.md)).
- Look for a part that exists before you write one. A calculation, a list or a text that is in
  two places and must agree is one named item that both read.
- A number or a text that has a meaning is a named constant.
- Start with concrete types. Add a generic when several types use it, a trait when it has several
  implementations or is the seam to something outside the process, and `dyn` when the type is
  known only as the program runs. Add none of them for a need that may come.
- Remove a layer that only passes calls on, and delete code that nothing calls.

## State

No official source covers this. A reader holds it.

- A value that changes has one owner, and every other part gets it as an argument or a field.
- No global value changes: there is no `static` behind a lock, a cell or an atomic, and no
  `thread_local!`. A `static` table that is built once and never changes is a constant. The tree
  still has some that do change. No change adds one, and a change that reworks the module of one
  gives the value an owner.
- New code takes the program's arguments, environment and working directory as values. It does
  not read them from the process.
- States that exclude each other are one enum, and a variant holds what only that state has.

## Naming

[The API guidelines on naming](https://rust-lang.github.io/api-guidelines/naming.html) and
[RFC 430](https://rust-lang.github.io/rfcs/0430-finalizing-naming-conventions.html).

The gate: rustc's case lints, and clippy's `upper_case_acronyms` and `wrong_self_convention`.
`clippy.toml` sets `upper-case-acronyms-aggressive`, since RFC 430 counts an acronym as one
word (`HttpClient`), and `avoid-breaking-exported-api = false`, so the naming lints read `pub`
items in a workspace that publishes nothing. A getter has no `get_` prefix, and an error type's
words run verb, object, error (`ReadTraceError`); no lint reads either, so a review does.

afkd's own:

- A thing has one word, the one [the glossary](../glossary.md) gives.
- A name says what the thing is, or what the function returns or does. It never says who calls
  it. `Manager`, `Helper`, `Util` and `Data` say nothing: name the job.
- A yes-or-no value or function reads as a statement: `is_open`, `has_tests`, `starts_word`.
- The last word says what kind of value it is where the type does not: `_path`, `_at`, `_count`.
- Two names in one scope differ by more than one letter or a plural.

Nothing is kept.

## Types, traits and errors

The API guidelines on
[interoperability](https://rust-lang.github.io/api-guidelines/interoperability.html),
[predictability](https://rust-lang.github.io/api-guidelines/predictability.html),
[flexibility](https://rust-lang.github.io/api-guidelines/flexibility.html),
[type safety](https://rust-lang.github.io/api-guidelines/type-safety.html),
[dependability](https://rust-lang.github.io/api-guidelines/dependability.html),
[debuggability](https://rust-lang.github.io/api-guidelines/debuggability.html),
[future proofing](https://rust-lang.github.io/api-guidelines/future-proofing.html) and
[necessities](https://rust-lang.github.io/api-guidelines/necessities.html).

The gate: `missing_debug_implementations` and `derive_partial_eq_without_eq` in the workspace
lints table, `iter_without_into_iter` with `into_iter_without_iter`, and
`fn_params_excessive_bools`, which come with clippy's pedantic group (§ Idioms), and two checks
of `crates/cli/tests/source_conventions.rs`: no function returns `()` as its error, and a
generic reader or writer is taken by value.

afkd's own, for errors:

- Nothing panics on a failure that can happen. `expect` is for an invariant, and its message
  names the invariant.
- No error is dropped. It is returned, or it is logged with what failed and why. A thread that
  fails tells its owner.
- There is no fallback for a case that cannot happen, and no default that hides a missing value.
- A message says what failed, on what, and what the reader can do about it.

afkd's own, for `Debug`: an impl never prints a secret's value. A type holding a password, a token,
a credential or a webhook route table is `Debug` by hand: it writes its other fields, leaves the
secret out and ends with `finish_non_exhaustive()`. A type holding an environment prints the
variables' names without their values (`RunContext`, `WorkerTask`).

Not gated, each because it needs a reader:

- An error type implements `std::error::Error` and `Display` (C-GOOD-ERR). No lint can tell a
  type is an error until it is used as one, and a name scan would miss the `Fault` and
  `Refusal` types and flag the afk-language error values.
- A collection implements `Extend`, and `FromIterator` where it can (C-COLLECT). No lint knows
  a type is a collection.
- An error type's word order (C-WORD-ORDER), and a smart pointer's lack of inherent methods
  (C-SMART-PTR): each needs a reader, and each had one site.
- A `Debug` impl that prints a secret. No lint knows a field is one.

Kept on purpose:

- **A `String` error** (C-GOOD-ERR). A `String` error is a finished one-line message. Its
  caller prints it, or hands it to an afk program as an error's `message` (`afkd.Daemon_Error`, a
  plugin action's or scope's error). No caller branches on it. afkd uses a typed error wherever
  a caller branches on the cause, and each `String`-error function's `# Errors` section says
  what the message reports.
- **A stream closed by the fn it is handed to** (C-CALLER-CONTROL, `needless_pass_by_value`, 1
  `#[expect]`). `system::webhook::lingering_close` takes the `TcpStream` it closes: the socket
  closes when the discard drops it, so the signature says the caller is done with it. Every
  other argument the body only borrows is taken by reference, a thread seam's too: the spawning
  `move` closure owns the value and lends it.
- **A `Drop` that joins a thread** (C-DTOR-BLOCK: `app::host::SocketHost`,
  `engine::watch::DebounceTimer`). Each `Drop` stops its thread before it joins, so the join is
  bounded.
- **`Ring`, `Entries` and `Secrets` have no `Extend`** (C-COLLECT). Only a test called it, and
  afkd ships no code only a test uses. Callers add one item at a time, or `collect` an
  `Entries`. `Secrets` has no `FromIterator` for the same reason. `Ring` has none because its
  capacity is a constructor argument, which `FromIterator` cannot take.
- **A free function over a type of its own crate** (C-METHOD, 30 `pub fn`s). Each takes the
  type as one input to an effect or a build that belongs to its own module, not as data the
  operation reads or changes on that type alone: a removal on disk, a check against installed
  plugins, a `Schema` built from a `KindSchema`, a trigger's config read off a settings tree. A
  method would move that concern into the type's module. afkd makes a method of an operation on
  a type's own state.
- **A `bool` argument** (C-CUSTOM-TYPE). `client::top::should_draw` is a predicate whose four bools
  are the facts it combines, and its production call passes each one by name. A single `bool`
  flag stays a judgement call. The gate catches the compounding case, more than three bools in
  one signature.
- **Public fields** (C-STRUCT-PRIVATE, C-NEWTYPE-HIDE). The workspace's crates are one product,
  and nothing is published. `pub`-field structs are plain data (the config model, wire frames,
  view models) built by struct literal across crate seams, and a field change is fixed in the
  same commit (ADR-0069). `SandboxStack` and the cgroup fake's `Steer` are meant to be built
  and read whole.
- **A settings tree prints its values** (afkd's own `Debug` rule). `afkd_lang::SettingsTree`,
  the lowered body of a `bind`, plugin or trigger block, is untyped: a `password`, a webhook
  `secret` or a token read with `env.get(…)` is one more string entry, and only the schema
  that checked the block knows it is a secret. The tree does not carry that schema, so
  redacting a secret would mean redacting every value, and a failing load test would print a
  config model with none of the values it differs in. The same holds for the settings in
  every other form they take: as parsed (`afkd_lang::ast::Body`), as checked
  (`afkd_lang::ir::Settings`, a plugin's `SettingValue` pairs) and as the JSON a plugin is
  sent (`app::companion::CompanionSpec`, and the `hello`, `call`, `run` and scope requests of
  `app::companion` and of `plugin_host`'s `plugintrigger`, `plugincall`, `pluginworker` and
  `pluginaction`). None of them carries the schema either. So does a value read at load,
  `afkd_lang::Value`, a plugin struct's `secret` field among its entries: the value carries no
  schema, so it prints the token it holds. What afkd shows a person is masked by value
  instead, through `afkd_engine::secret::Mask`, which every secret is registered with as it
  enters a field.
- **A test double prints what it recorded** (afkd's own `Debug` rule).
  `afkd_engine::testutil::ShellCall` records a mocked shell call's `extra_env` with its
  values, since a test asserts on them. It is built only for tests, and its values are a
  test's fixtures.
- **A webhook request prints its headers and body** (afkd's own `Debug` rule). Its `path`
  already redacts the capability id afkd authenticates the request by. The headers and body
  are the sender's, and a slot reads them whole as its `webhook.Request`.
- **No licence gate** (C-PERMISSIVE). `cargo metadata --locked` lists every dependency's
  licence as permissive: the two LGPL packages and the one MPL package are each `OR` MIT.
  Checking it as a gate needs `cargo-deny`, which the toolchain lacks.

## Documentation

[The API guidelines on documentation](https://rust-lang.github.io/api-guidelines/documentation.html)
and [RFC 1574](https://rust-lang.github.io/rfcs/1574-more-api-documentation-conventions.html).

The gate: `missing_docs` in the workspace lints table, and `missing_errors_doc`,
`missing_panics_doc` and `doc_markdown`, which come with clippy's pedantic group (§ Idioms;
`clippy.toml`'s `doc-valid-idents` names `TextMate`, a product); rustdoc
run with `-D warnings` and `--document-private-items` in `tools/bcx` and CI, so every
intra-doc link resolves and none spells a target rustdoc would infer; and the guard's check that
a `//!` line belongs to a file's opening block, so an inline `mod` is documented with `///`
above it, before its attributes.

afkd's own: a doc comment is in American English, as RFC 1574 asks. Most of the older ones are
British, and a change respells the ones that it edits
([*Language*](00-conventions.md#language)). No gate holds a spelling.

Kept on purpose:

- **No doc examples, metadata or release notes** (C-EXAMPLE, C-CRATE-DOC, C-METADATA,
  C-RELNOTES). No crate is published (`publish = false`). Behaviour is pinned by tests, not doc
  examples. A stable tag's release notes are its `CHANGELOG.md` section, and any other
  build's the commit line (`tools/release notes`, ADR-0049).
- **Links to private items** (rustdoc's `private_intra_doc_links`, allowed in the lints table).
  Docs are built with `--document-private-items`, and there these links resolve.
- **A summary longer than one source line** (RFC 1574's single-line summary). rustdoc shows an
  item's whole first paragraph as one line in item lists, however it wraps in source. afkd's
  summary is that paragraph, wrapped at the 100-column margin. Cutting the 5 402 longer ones to
  one source line is a rewording of the comments. `too_long_first_doc_paragraph` is not enabled:
  its 232 hits are the same rewording.
## Comments

afkd writes comments the way Rust's own sources do, and defers to these first:

- [RFC 1574, API documentation conventions](https://rust-lang.github.io/rfcs/1574-more-api-documentation-conventions.html):
  a doc comment's summary sentence is in the third person, `Returns`, not `Return`;
- [the Rust style guide on comments](https://doc.rust-lang.org/nightly/style-guide/#comments):
  line comments before block comments, in complete sentences;
- [the Rust API guidelines on documentation](https://rust-lang.github.io/api-guidelines/documentation.html).

They leave three things open, which afkd decides:

- **A line comment is in the imperative.** A comment over a function, proc or type,
  `//!` included, describes it in the third person. A comment over a line or a block
  inside a body says what that code does, as a command. The same holds in
  afk-language files, where a comment over a `proc`, a service or a hook is in the
  third person.

  ```rust
  /// Checks out the fetched `origin/main` and builds it.
  fn rebuild(repo: &Repo) -> Result<()> {
      // Make sure there is a clone before the build reads it.
      repo.ensure_clone()?;
  ```

  Not `// Makes sure there is a clone`. A sentence with a subject of its own that
  says why is still welcome.
- **A comment says what the code does and why, as it stands.** It never narrates how
  the code got there: no issue ids or `this issue`, no acceptance-criterion tags, no
  "used to", "no longer", "the old …", "today's …", "before this change" or "slice
  A/B". A reader who has never seen an earlier version must understand it. So
  `// ENG-412: the total no longer resets on reconnect` becomes `// Seed the
  total from the daemon, so a reconnect does not reset it to zero`. A comment about
  the running system's own past stays: "a service the config no longer names". A comment
  names no date unless the date is the code's own data, such as a pinned clock or a DST
  night in a test, and it names no person and no machine. It never only restates the line
  below it. No code is left commented out, except the commented-out examples in the seeded
  template `crates/app/assets/default-config.afk`, which a reader uncomments by design. A
  `TODO` or `FIXME` is a filed issue, not a comment. An ADR cited for a reason is written
  `ADR-NNNN` or `ADR-NNNN §N`, with no amendment date and no `as amended` or `Slice X`
  wording.
- **A comment is about the code it is on.** A general function's comment says nothing of who
  calls it, and a fact that belongs to another item is a comment on that item.

The gate refuses a comment that names a card or an issue
(`crates/cli/tests/no_card_names_in_comments.rs`): a card's shapes, an issue id,
`this issue` and an issue URL. The gate also refuses a comment or a Cargo `description`
that cites the design record for a rule
(`crates/cli/tests/no_record_citations_in_comments.rs`): a rule is cited at the section of
the language reference that states it, as `reference §N.M`. The rest of the second rule is
for a review. `crates/cli/tests/source_conventions.rs` holds every
full-line comment to the margin below.

Kept on purpose:

- **Comments wrap at 100 columns**, `rustfmt.toml`'s `max_width`, not the style guide's 80. One
  margin for code and comments.

## Style

[The Rust style guide](https://doc.rust-lang.org/nightly/style-guide/), which `cargo fmt`
applies under `rustfmt.toml`.

The gate: `cargo fmt --check`, and clippy's `arbitrary_source_item_ordering` for the item order
rustfmt does not enforce: `extern crate`, then imports, then module declarations, then every
other item, configured in `clippy.toml`. The lint does not place an item that itself carries
`#[cfg(test)]`, so a `#[cfg(test)] mod x;` or a test-only `const` is placed by hand, with the
`mod` declarations or after them.

The pin is `channel`, an exact release, in the root `rust-toolchain.toml`, so rustup runs that
release in the repo whatever the machine's default is. CI installs what the file names, and
`tools/bcx` refuses any other rustc or clippy, so the gate and CI run one clippy against
`clippy.toml`. A clippy that names a module item kind `clippy.toml` does not list refuses the
config, and one that lacks a kind the config lists refuses it too, so no one list serves two
releases. Moving the pin is the one line in `rust-toolchain.toml`, plus `clippy.toml`'s groupings
for any item kind the new clippy adds.

Kept on purpose:

- **The workspace's own crates are listed in tier order** in a manifest's dependencies, ahead of
  the version-sorted external ones (the style guide's `Cargo.toml` key order). The tier order
  shows the dependency direction.
- **A manifest's `description` is one line** (the style guide's 80-column wrap). It is a TOML
  single-line string. Wrapping it changes nothing a reader of `cargo metadata` sees.
- **Two `#[path]` attributes** (the style guide's advice against them). `cli/tests/adversarial.rs`
  and `system/tests/conformance_run.rs` both read `lang/tests/conformance_cases.rs` by path.
  That module is `afkd-lang`'s case reader and verdict, and it is test code: an integration test
  cannot import another package's `tests/`. Sharing it by path keeps it out of `afkd-lang`'s
  library API, where a `testutil` feature or a support crate would put it.
- **A braced multi-line `use`** (the style guide's one import per line). rustfmt writes the
  braced form, and the style guide's one-import-per-line is its own *default-off* option.

## Idioms

[The Edition Guide on the Rust 2018 idiom lints](https://doc.rust-lang.org/edition-guide/rust-2018/index.html),
[rustc's allowed-by-default lints](https://doc.rust-lang.org/rustc/lints/listing/allowed-by-default.html)
and [clippy's lint list](https://rust-lang.github.io/rust-clippy/master/index.html).

The gate: rustc's `rust_2018_idioms` group, so a path type shows its lifetime
(`Formatter<'_>`), and `unused_qualifications`, `trivial_numeric_casts`, `unused_import_braces`,
`unused_lifetimes` and `redundant_lifetimes` in the workspace lints table, and clippy's
`str_to_string`, so a `&str` becomes a `String` by `to_owned()`, `use_self`, so an impl
writes its own type as `Self`, `allow_attributes` and `allow_attributes_without_reason`, so a
lint is silenced by `#[expect]` with a `reason`, `clone_on_ref_ptr`, so an `Arc` is cloned as
`Arc::clone(&p)`, `dbg_macro`, `todo` and `unimplemented`, so none of them is left in,
`missing_assert_message`, so an assertion says what failed, `needless_pass_by_ref_mut`, so a
parameter the body only reads is `&`, `renamed_function_params`, so an impl keeps the trait's
parameter names, `rest_pat_in_fully_bound_structs` and `unneeded_field_pattern`, so a pattern
skips the fields it does not read with `..` alone, `try_err`, so an error is returned as
`Err(e)`, not raised by `Err(e)?`, `format_push_string` and `format_collect`, so text is written
into a `String` with `write!` or `writeln!`, not built by a `format!` it then pushes or collects,
and `assigning_clones`, so a clone assigned over a value is `clone_from` or `clone_into`, which
reuses its buffer. Clippy's `undocumented_unsafe_blocks` holds every `unsafe` block to a
`// SAFETY:` comment above it that says why it is sound, and `unwrap_used` keeps `unwrap` out of
code outside a test: `clippy.toml`'s `allow-unwrap-in-tests` lets a `#[test]` fn or a
`#[cfg(test)]` module unwrap, and a test helper outside both says what failed with `expect`.
Clippy's `must_use_candidate` and `return_self_not_must_use` mark a pure fn and a method
returning `Self` `#[must_use]`, so a call whose result is dropped warns.
Clippy's pedantic group is on whole, `pedantic = { level = "warn", priority = -1 }` in the lints
table, so a lint clippy adds to the group is on the day the toolchain brings it. The pedantic lints
this file names under other topics come with the group: `fn_params_excessive_bools` and the C-ITER
pair, `doc_markdown`, `missing_errors_doc` and `missing_panics_doc`, `format_push_string`,
`format_collect`, `assigning_clones`, `must_use_candidate` and `return_self_not_must_use`. The table
allows `too_many_lines`, the four cast lints and `module_name_repetitions`, each under its source
comment.

Writing to a `String` cannot fail, so its `fmt::Result` is dropped with `let _ =`, under
`use std::fmt::Write as _`.

An inner `#![allow]` stays `allow`, with a `reason`: clippy reads only outer attributes, and a
crate-wide expectation would go unfulfilled in a target that happens not to hit the lint, such
as a test binary that uses all of a shared test module.

afkd's own:

- A `match` on one of afkd's own enums names every variant, so a new one does not build until it
  is handled.
- A `clone` is there because two owners need the value, never to satisfy the borrow checker.

Kept on purpose:

- **An exhaustive destructure names an unread field `_`** (`unneeded_field_pattern`, 11
  `#[expect]`s). The staleness walker in `plugin_host::reach`, the `StripSpans` impls of
  `afkd_lang::semantic`, `engine::supervisor::build_retained` and the plugin child's `end` each
  name every field. A new field then does not build until it is handled, where `..` would let
  it through unseen.
- **A fail call's reason is an `Option` in an `Option`** (`option_option`, 1 `#[expect]`).
  `afkd_lang::ast::Expr::fail_call` returns `None` for no `fail` call and `Some(None)` for
  `fail()` without a reason, as its doc says. A three-case enum would carry the same facts under
  new names for every caller.
- **A pair's two sides are `a` and `b`** (`many_single_char_names`, 1 `#[expect]`).
  `afkd_lang::check::same_expr` compares two expressions arm by arm; each arm names the pair's
  sides `a` and `b`, after the parameters, and a duration's units `u` and `v`.
- **A suffix is matched case and all** (`case_sensitive_file_extension_comparisons`, 9
  `#[expect]`s). `afkd_lang::fence::tree_path_fault`, the conformance case reader, the comment
  gate's case-file test and `app::fmt`'s walk and its package-directory read take a config file
  whose name ends in `.afk` exactly. `system::cgroup`'s `own_unit` reads systemd's `.service`
  and `.scope`, case-sensitive unit types (the lint fires on its `.scope`).
  `app::selfuninstall` reads afkd's own `.json` state files, and `no_retired_words` the repo's
  own `.md`, `.afk` and `.rs` paths. `plugin_host::fetch::PluginSource::classify` reads `.git`
  off a word it has already lowercased. Clippy's fix goes through `Path::extension`, which
  would also take `.AFK` and miss a name that is only the suffix, such as `.afk` or `.git`: a
  change in behaviour.
- **A parse step passed as a closure** (`redundant_closure_for_method_calls`, 1 `#[expect]`).
  `afkd_lang::parse` hands `run` the closure `|parser| parser.file()`: `run` takes a step for a
  parser of any lifetime, and the path `Parser::file` names one, so it does not build.
- **`Never` joins before `Unknown`** (`match_same_arms`, 1 `#[expect]`).
  `afkd_lang::types::Type::join` keeps its `Never` and `Unknown` arms apart. Merged, they are
  one arm `unnested_or_patterns` would nest as `(Never | Unknown, other) | …`, which takes
  `(Unknown, Never)` by its first pattern and gives `Never`, where the join is `Unknown`.
- **Long fns, numeric casts and a name that repeats its module are not linted**
  (`too_many_lines`, `cast_possible_truncation`, `cast_possible_wrap`, `cast_precision_loss`,
  `cast_sign_loss` and `module_name_repetitions`, allowed in the lints table). A long fn is split by the
  change that edits it, not by a lint sweep. The cast lints read an `as` by
  its types alone, and the casts they flag convert to the type an API takes (a terminal cell
  count as `u16`, a pid as `i32`, sub-second millis as `u16`) from a value bounded by what it
  measures. An item may repeat its module's name (`config::ConfigError`); clippy files that lint
  under restriction, so the allow pins what the group would not turn on.
- **Flags that are facts of their own** (`struct_excessive_bools`, 8 `#[expect]`s).
  `tui::model`'s `CardModel` and `UiState`, `tui::shell::KeyContext` and
  `plugin_host::plugintrigger::Calls` hold flags that are set apart from one another, not
  states of one enum: a card's daemon facts, the board's toggles, the surfaces up at once, the
  optional calls a plugin listed. `wire::proto::ServiceState` is a wire frame, whose `bool`s
  are JSON fields the top client reads; an enum would change the wire format.
  `lang/tests/catalogue.rs`'s `Case` has flags (`by_hand`, `built`, `tests`, `linted`) that
  each set one way a case's tree is loaded or read, not states of one enum.
- **Hooks named for their slots** (`struct_field_names`, 1 `#[expect]`).
  `plugin_host::plugintrigger::Hooks` names its fields `on_claim`, `on_done`, `on_park` and
  `on_fail`, the afk language's slot names, so they share the prefix the lint reads.
- **A search ended by its first hit** (`maybe_infinite_iter`, 2 `#[expect]`s, both test code).
  `tui::shell`'s `stopped_row_width` and `adversarial`'s `crossing` walk an open range with
  `take_while` or `find` to the first value that holds. A bound written in would be an invented
  number.
- **A predicate serde calls by reference** (`trivially_copy_pass_by_ref`, 1 `#[expect]`).
  `wire::proto::is_false` takes `&bool`, since `skip_serializing_if` hands it a `&T`.
- **A field serde passes by reference** (`ref_option`, 1 `#[expect]`).
  `engine::eval::value::mono_age::serialize` takes `&Option<Instant>`, because `serde(with)`
  passes the field by reference.
- **A factory whose table fixes its type** (`unnecessary_wraps`, 1 `#[expect]`).
  `app::factories::manual_trigger_factory` cannot fail, but the trigger factory table holds
  every factory as one fn type, which returns a `Result`.

## Project layout

[The Cargo book on package layout](https://doc.rust-lang.org/cargo/guide/project-layout.html)
and [on workspaces](https://doc.rust-lang.org/cargo/reference/workspaces.html).

The gate: the root manifest's shared `[workspace.package]`, `[workspace.dependencies]` and
`[workspace.lints]`, and the guard's manifest check: each member manifest has
`[lints] workspace = true` and `publish.workspace = true`, names a dependency two or more members
share as `.workspace = true`, lists its external dependencies version-sorted, and has a
`description` that does not open with the package's name, and has no `[[bin]]` that sets only a
name and the path auto-discovery finds it at (`src/main.rs`, `src/bin/`).

afkd's own: the members are listed in tier order, from the vendor-blind core out to the binary,
with `xtask` outside the product; and a dependency two or more members use is declared once, in
`[workspace.dependencies]`.

Kept on purpose:

- **`expect` is denied in each library root, not in the lints table.** Cargo's lints table has
  no `cfg(test)` scope. An integration-test helper, outside any `#[test]` fn, says what failed
  with `expect`, and clippy's `allow-expect-in-tests` would not exempt it. The lints table's
  `unwrap_used` holds `unwrap`, under § Idioms.
- **Edition 2021.** The Cargo book does not require the newest edition, and edition 2024 changes
  the drop order of temporaries in tail expressions and what `impl Trait` captures.
- **One test program per crate** (the Cargo book's auto-discovered `tests/*.rs`, each a target
  of its own). Each member with integration tests sets `autotests = false` and names one
  `[[test]]`, `<crate dir>_tests` at `tests/main.rs`, whose `mod` lines take every other file in
  `tests/` as a module, so a test's name starts with its file's (`sweep::…`). A target per file
  links its own copy of every crate it uses. Measured on a clean `cargo test --workspace
  --no-run`, a target per file builds 127 test executables, 3.64 GB of a 4.39 GB target, nearly
  all of them relinked by a change to `afkd-lang`; one program per crate builds 23, 1.13 GB of
  1.88 GB. A test that needs a process of its own, because it changes the environment, the
  working directory or another process-wide state, is a `[[test]]` of its own with its reason
  beside it. None does.

## Modules, files and visibility

[The Rust book on packages, crates and modules](https://doc.rust-lang.org/book/ch07-00-managing-growing-projects-with-packages-crates-and-modules.html).

The gate: rustc's `unreachable_pub`, so a `pub` item no other crate can reach is `pub(crate)`,
and clippy's `mod_module_files`, so a module with children is `foo.rs` beside `foo/`; and
`crates/cli/tests/file_length.rs`, which holds the length of a file.

afkd's own, where the lines of a file's tests do not count:

- **A Rust file has at most 800 lines.** The files that were longer when the limit came are in
  `LONG_FILES`, each with its length. Such a file may only get shorter. A change that shortens
  one lowers its entry, and removes the entry once the file is within the limit. No entry is
  added, except for a listed file that moves.
- **Aim for at most 500 lines.** New code for a file that has more goes in a file of its own.
- **Split a file by its jobs**, each new file named for the one it holds, never for its place in
  the old file.

Nothing is kept.

## afkd's own rules

No Rust source covers these.

For a TUI render surface specifically (list/log/tree/info/footer/help/modal), the
casing, key-hint, terminology, formatting, glyph/color, layout, and footer-parity
rules live in one place — **[`docs/tui-style.md`](../tui-style.md)** — enforced by
colocated drift guards (`legend::assert_canonical_key_glyphs`,
`legend::assert_title_case_labels`). Read it before adding a surface; a new label
set or key hint copies the nearest guard.

Before 1.0, afkd carries **no backward-compatibility code**: a rename removes
the old spelling (it is not aliased), a changed on-disk format is not
read/migrated, and a removed keyword is not remembered — a break costs an edit to
the repo fixtures, in the same commit (per
[ADR-0069](../adr/0069-no-backward-compat-before-1.0.md)). So if you reach for a
compat shim, read that refusal first.
