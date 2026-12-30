# ADR-0044 — Skill host dependencies (doctor coverage + stdlib-only policy)

Status: accepted, 2026-07-03. Bundled skills declare the host executables they need
in their `SKILL.md` frontmatter (`requires-executables: [python3, git]`); at build
time the app folds each resolved skill's declared executables into the owning
service's `Vec<HostRequirement>`, so `doctor` (ADR-0014) probes them alongside the
worker's own declarations. Skills are fixed as **stdlib-only** Python — no pip, no
venv — and that stance is **enforced** by a test over the compiled-in bundled
sources. The pip/venv escape hatch is designed here but **not built**.

Scope: one new frontmatter field on bundled `SKILL.md` files, a read-only frontmatter
reader in `afkd-engine`, a build-time collection loop in `afkd-app`'s `build_service`
(reusing the existing `SkillPrep` resolution), and an enforcement `#[test]`. No new
`HostRequirement` variant, no provisioning subsystem, no change to skill
resolution/staging semantics (ADR-0017/0019/0020/0021) or the confinement probe path.

---

## Context

The sh→Python skill reshape silently **widened afkd's runtime host-dependency
surface**: every bundled skill now runs under `python3`, and the three forge write-back
skills (`gitea/open_pr.py`, `github/open_pr.py`, `gitlab/open_mr.py`) additionally
shell out to `git` (`git rev-parse`, `git push`). Nothing declares these needs.

`doctor` exists precisely to certify "this host can run this config" ahead of time
(ADR-0014). It works by having each construct *declare* what it needs from the host
through the standalone `DeclaresHostNeeds` port; the builder stores the resulting
`Vec<HostRequirement>` as data on each service node, and a probe runner verifies every
requirement against the machine. Today only `ClaudeWorker` declares one
(`HostRequirement::Executable { program: "claude", … }`); bwrap is probed separately.
**Skills declare nothing** — they are bundled files wired to an agent via a `skills`
list, outside the `DeclaresHostNeeds` path. So `doctor` green-lights a host on which
the skill then dies at runtime with `command not found` / `FileNotFoundError` — exactly
the class of failure `doctor` is meant to pre-empt.

The reshape also forces an open policy question it had deferred: **are skills allowed
pip-installed third-party dependencies at all?** The answer shapes both the enforcement
and the escape-hatch design below.

## Decision Drivers

- **Honest diagnosis.** A declared host need must flow through the *existing*
  `HostRequirement` / `doctor` machinery, so the "can this host run this config?"
  verdict is truthful again — no parallel mechanism.
- **Zero-provisioning, sandbox-safe skills.** afkd stages skills read-only into a
  confined run with no network and no write access outside scratch. A dependency model
  that needs a provisioning step (pip install, a venv) breaks that stance and
  reintroduces the `.venv` coupling the reshape removed.
- **Drift cannot silently recur.** Whatever policy is chosen, it must be *enforced* by
  something that runs in CI, or the next skill quietly reopens the gap.
- **Co-location.** A skill's declared needs should live next to the skill, not in a
  hardcoded app-side table that drifts as skills come and go.
- **No gold-plating.** Solve the executable-declaration gap and the policy question;
  do not build machinery for a third-party need that does not yet exist.

## Considered options

**1. Dependency policy.**

- **Stdlib-only, enforced (chosen).** Skills import only the Python standard library.
  Keeps skills zero-provisioning and trivially sandbox-safe, and matches the reshape's
  intent. A genuine future third-party need goes through the escape hatch (item 4),
  which is a deliberate, ADR-amending step.
- *Allow pip by default (rejected).* Reintroduces a provisioning step (network + write,
  outside confinement), breaks the sandbox-safe stance, and re-couples skills to a
  `.venv`. The high bar is the point — a per-skill third-party dep should be rare and
  reviewed, not the default.

**2. Declaration mechanism.**

- **A `SKILL.md` frontmatter field, `requires-executables: [..]` (chosen).** The
  declared need lives next to the skill, in the manifest afkd already reads to resolve
  it. An inline flow-list of program names, matching the one-line style of the existing
  `allowed-tools:` field.
- *A separate manifest file, or a hardcoded app-side table (rejected).* Not co-located
  with the skill; drifts as skills are added or removed.

**3. Doctor coverage.**

- **Fold skill-declared executables into the existing `Vec<HostRequirement>` via the
  existing `Executable` variant, deduped by program (chosen).** `Executable { program,
  probe_args }` already models "must resolve on PATH, probe with these args" — enough
  for `python3` / `git` (probe `["--version"]`). The shared `python3` collapses to one
  requirement.
- *A new `HostRequirement` variant (rejected).* The executable case is fully served by
  the existing variant; a new variant would be dead weight.

**4. Pip/venv escape hatch.**

- **Documented-but-deferred (chosen).** If a skill ever truly needs a third-party
  library, the path is: a per-skill requirements manifest; an afkd-managed venv
  provisioned at a bootstrap step **outside** confinement (it needs network + write);
  the venv mounted **read-only** into the sandbox; and a new
  `HostRequirement::PythonImport { module }` variant that `doctor` checks via
  `python3 -c "import <module>"`. This reintroduces the `.venv` coupling the reshape
  removed, so the bar is high. Recorded here as **considered / future**, **not built**.
- *Build it now (rejected).* No skill needs it today; building the provisioning
  subsystem speculatively is scope the trigger does not justify.

## Decision

All four items resolve as the chosen options above:

1. **Skills are stdlib-only Python**, and this is enforced (see Consequences).
2. **A skill declares its host executables** in `SKILL.md` frontmatter under
   `requires-executables:`, an inline flow-list of program names:

   ```
   requires-executables: [python3]          # trello, telegram
   requires-executables: [python3, git]     # gitea, github, gitlab
   ```

   An **absent** field means the skill declares no executables (silence by omission,
   mirroring `DeclaresHostNeeds`). A **present but unparseable** value (missing
   brackets, an empty program token) is a **build-time error** surfaced as a
   `ConfigError::InvalidSetting { kind: "skill", … }`, consistent with the DSL's
   strict-prop stance — a malformed bundled manifest fails `validate`/`doctor` cleanly
   rather than silently mis-declaring.

3. **Doctor coverage.** At build time — where the app already computes each service's
   `SkillPrep` — the app resolves each agent's skills, reads the declared executables
   from each resolved skill's frontmatter, and folds them into that service's
   `Vec<HostRequirement>` as `HostRequirement::Executable { program, probe_args:
   ["--version"] }`, **deduped by program**. `doctor` then probes them through the
   existing runner, alongside the worker's own declarations. The probe is
   **resolve-and-runs** only — `python3 --version` / `git --version`, no version floor.

4. **The pip/venv escape hatch is designed above but not implemented.** No
   provisioning code, no venv, no `HostRequirement::PythonImport` variant exists in the
   tree; item 4 is ADR text only.

The `git` executable is declared by exactly the three forge skills whose helper shells
out to it (`gitea`, `github`, `gitlab`); `python3` by all five.

## Consequences

- **`doctor` is honest again.** A host missing `python3` or `git` is reported
  not-ready (non-zero exit, ADR-0014 §6/§8) before a run dies on it.
- **Enforcement lives as a test over the compiled-in bundled sources.** A `#[test]`
  scans every bundled `*.py` and fails on any non-stdlib top-level import, against an
  allowlist seeded from what the skills actually import today (`argparse`, `datetime`,
  `http`, `json`, `os`, `subprocess`, `sys`, `time`, `urllib`). It runs on the normal
  `cargo test --locked` CI path with no on-disk dependency. A future skill importing a
  new *stdlib* module fails the test until the allowlist is extended — the intended,
  conscious gate. This class of drift cannot silently recur.
- **`validate`/`doctor` now read skill manifests at build time.** This is **read-only**
  (resolve + read; no spawn, no network, no staging, no mutation), and config load
  already reads the tree, so the ADR-0010 hermeticity contract holds.
- **Over-attribution is harmless.** Collection attributes all agents' skill executables
  to each service; since `doctor` unions and dedupes requirements across every service,
  the config-wide verdict is identical, and no per-service reachability walk is needed.
- **A genuine future third-party need is a deliberate step** through the documented
  escape hatch — an ADR-amending decision, not a silent build. If review ever flips the
  policy to "pip allowed by default," the venv subsystem comes into scope and this
  slice's stdlib-only enforcement is wrong; that is a signal to stop and revisit it.

The judgment calls here (the stdlib-only stance, the exact field name/shape, the
allowlist seed) are recorded as revisable: a change goes through an amending ADR, not a
silent edit.
