# ADR-0004 — afkd-config separation of concerns

Status: accepted (Phase 1 — post-slice-1 restructure)

## Context
A review of the first slice found the crate graph and the CLI/app/worker boundaries
clean, but `crates/config/src/parser.rs` (≈916 lines) fuses five concerns: the pure
recursive-descent grammar, include filesystem-I/O orchestration, the token
cursor/scalar readers, a domain derivation (`derive_board_id`), and the semantic
checks the crate docs advertise as a "validation layer" that does not actually exist.
SoC is a high priority, and we are simultaneously *adding* semantic
validation (reject unknown block properties), so validation is growing — which
justifies a real validation seam rather than the minimal "make the docs honest"
option.

## Decision — target module structure for `crates/config/src`
A strict pipeline, each module one responsibility, I/O isolated at the ends:

```
lexer.rs    source text -> Vec<Token> (+ dedent). Pure, never fails.
cursor.rs   Cursor + expect_*/read_*/skip_*/describe + parse_duration.
            Generic token-stream machinery. Pure. No grammar knowledge.
grammar.rs  recursive-descent productions: &[Token] -> (file-local defs,
            unresolved include targets w/ source lines). PURE: no SourceLoader,
            no cross-file state, no semantic rejection beyond malformed syntax.
            `include` is recognized-but-deferred, never a recursive read.
resolve.rs  ConfigLoader/Builder + the include-walk driver: the ONLY caller of
            SourceLoader; owns include stack, cycle detection, include-depth
            bound, and splicing of file-local defs into one merged unvalidated
            Config.
validate.rs semantic validation over the merged Config: name uniqueness
            (duplicate = hard error), "service must have a trigger", and
            rejection of unknown block properties. (Referential checks —
            undefined workflow/agent refs, break-outside-repeat — get their home
            here but are deferred to Phase 2, see below.)
loader.rs   SourceLoader trait, FsLoader, MemoryLoader, normalize,
            resolve_include. Path mechanics + reads — the I/O seam.
model.rs    value types AND model-level derivations (gains derive_board_id as
            an associated constructor). No parsing, no I/O.
error.rs    ConfigError data + canonical Display (policy below); gains
            IncludeTooDeep.
lib.rs      crate doc + public re-export surface only.
```

Pipeline: `lexer -> grammar -> resolve (merge includes) -> validate`. Pure logic
in the middle; the only I/O is `loader` (driven solely by `resolve`).

## Decisions (recorded; not to be relitigated without new evidence)
1. **Split `parser.rs`** into `grammar.rs` (pure) + `resolve.rs` (I/O driver) +
   `cursor.rs` (token machinery). The grammar is a pure `tokens -> (defs,
   includes)` transform. [blocker fix]
2. **Real validation seam (`validate.rs`).** Semantic checks move out of the
   grammar into a validation pass over the merged config. The crate doc/Cargo
   description are updated to describe lexer→grammar→resolve→validate honestly.
3. **Reject unknown block properties.** A typo'd or unrecognized key inside any block
   (agent/service/trigger/workflow-step/lifecycle) is a hard validation fault naming
   the key and line — not silently defaulted. This is a deliberate DSL strictness
   improvement: silent typos are a footgun.
4. **`derive_board_id` moves to `model.rs`** as an associated constructor; the
   parser fills the address and asks the model to derive the id. URL knowledge
   lives only in the model. [should fix]
5. **Error phrasing policy:** `thiserror`'s `Display` owns the canonical one-line
   message; `render.rs` owns banner styling + remediation hints. Update the
   `error.rs` doc to state this honestly (drop the contradicting "data-only"
   wording). `render_cycle` stays in `error.rs` because `Display` needs it. [should fix]
6. **`IncludeTooDeep { path, limit }`** distinguished from `IncludeCycle`, mirroring
   `NestingTooDeep`. [should fix]
7. **`pub const CLAUDE_CLI` single source.** Correction: this const must live in
   **`afkd-config`** (the DAG root), not `afkd-worker` as first written here —
   `afkd-worker` depends on `afkd-config`, so siting it in worker and having
   config reference it would create a `config → worker` cycle, violating ADR-0001's
   one-way DAG. `afkd-config` hosts the const; `afkd-worker` reads it back. Same
   single-source goal, cycle-free. [nice fix; corrected during implementation]
8. **`afkd-app` keeps the worker dependency and façade role** (the single place
   the binary talks to the domain); documented as deliberate, with the worker edge
   reserved for the forthcoming supervisor slice. [nice — documented, not removed]
9. **`cli` crate root gains** `#![deny(clippy::unwrap_used, clippy::expect_used)]` to
   match the libraries and ADR-0001. [should fix]

## Constraint
Behavior-preserving: all existing 77 tests must still pass (update only import
paths for moved items). New tests required for: unknown-property rejection,
`IncludeTooDeep`, and string-escape coverage in the lexer.

## Deferred (Phase 2, recorded here so it is not lost)
- Referential validation in `validate.rs`: undefined workflow/agent references,
  `break` outside `repeat`.
- `[nice]` untested diagnostic corners.
