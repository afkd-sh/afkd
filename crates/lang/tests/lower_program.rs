//! A checked program lowered onto the runtime model (ADR-0083 step 11):
//! its declarative half lands in the model's fields under the names the lowering gives it, and its
//! code lands whole in the slots it was written in.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use afkd_lang::ir::{Arg, Callee, Expr, SettingValue, Stmt, StmtKind};
use afkd_lang::schema::{
    hook_params, run_params, CallSchema, HandleSchema, Key, KindSchema, ParamSchema, ParamType,
    PluginSchema, Schema, Schemas, SlotSig, Timing, ValueType,
};
use afkd_lang::types::Type;
use afkd_lang::{
    lower, CheckOptions, Config, Copies, Evaluation, InstalledPlugin, LoadOptions, PluginConfig,
    PluginShape, PoolSpec, QueuePriority, ResolveOptions, SettingsEntry, SettingsTree,
    SettingsValue, StripSpans,
};

use crate::support;

/// Whether `a` and `b` are the same once their spans are stripped.
fn semantically_eq(a: &Config, b: &Config) -> bool {
    a.clone().stripped() == b.clone().stripped()
}

/// §20.5's program, the fixture `tests/fixtures.rs` type-checks: one copy of it.
const ROADMAP: &str = include_str!("fixtures/roadmap.afk");
const WIDE: &str = include_str!("fixtures/wide.afk");

/// The plugins these tests install: `@test/kanban`, a tracker whose main trigger kind
/// `card` claims a `kanban.Card`, with a worker kind `fast` and the actions
/// `comment(card, text)` and `move_to(card, list, ~at)`. `card` declares a hook the daemon runs
/// at no moment, `on_merged`, beside two it does. `@acme/webui` is a companion with a
/// config schema, and `@acme/tracker` a provider with one, for the tests that install them.
struct TestSchemas {
    plugins: BTreeMap<String, PluginSchema>,
}

impl TestSchemas {
    fn new() -> Self {
        let item = || {
            Some(Type::Handle {
                install: "@test/kanban".into(),
                name: "Card".into(),
            })
        };
        let hook = |timing| ValueType::Slot(SlotSig::new(timing, hook_params(timing, item())));
        let card = KindSchema {
            settings: Schema::new(vec![
                Key::new("board", ValueType::string()).required(),
                Key::new("pick_from", ValueType::string()).required(),
                Key::new("on_claim", hook(Timing::PreRun)),
                Key::new("on_done", hook(Timing::PostRun)),
                Key::new("on_merged", hook(Timing::PostRun)),
            ]),
            on_run: run_params(item()),
            claims: true,
            ..KindSchema::default()
        };
        let fast = KindSchema {
            settings: Schema::new(vec![Key::new(
                "tier",
                ValueType::words(&["Small", "Large"]),
            )]),
            claims: false,
            ..KindSchema::default()
        };
        let param = |name: &str, ty: ParamType, named_only: bool| ParamSchema {
            name: name.into(),
            ty,
            named_only,
            required: !named_only,
            default: None,
        };
        let card_param = || {
            param(
                "card",
                ParamType::Handle(item().expect("a card type")),
                false,
            )
        };
        let text = |name: &str| param(name, ParamType::Value(ValueType::string()), false);
        let at = param(
            "at",
            ParamType::Value(ValueType::words(&["Top", "Bottom"])),
            true,
        );
        let kanban = PluginSchema {
            main: Some("card".into()),
            triggers: BTreeMap::from([("card".into(), card)]),
            workers: BTreeMap::from([("fast".into(), fast)]),
            actions: BTreeMap::from([
                (
                    "comment".into(),
                    CallSchema {
                        params: vec![card_param(), text("text")],
                        returns: None,
                    },
                ),
                (
                    "move_to".into(),
                    CallSchema {
                        params: vec![card_param(), text("list"), at],
                        returns: None,
                    },
                ),
            ]),
            handles: BTreeMap::from([("Card".into(), HandleSchema::default())]),
            ..PluginSchema::default()
        };
        let webui = PluginSchema {
            config: Some(Schema::new(vec![
                Key::new(
                    "port",
                    ValueType::Int {
                        min: 1,
                        max: 65_535,
                    },
                )
                .required(),
                Key::new("refresh", ValueType::Duration),
                Key::new("allow", ValueType::list(ValueType::string())),
                Key::new("title", ValueType::string()),
                Key::new("theme", ValueType::words(&["Dark", "Light"])),
            ])),
            ..PluginSchema::default()
        };
        let tracker = PluginSchema {
            config: Some(Schema::new(vec![
                Key::new("token", ValueType::string()).required(),
                Key::new("boards", ValueType::list(ValueType::string())),
                Key::new("refresh", ValueType::Duration),
            ])),
            ..PluginSchema::default()
        };
        // The conformance cases' tracker, whose struct `Workspace` a setting may hold.
        let issues = afkd_lang::manifest::read(
            include_str!("conformance_plugins/@test/tracker/afkd-plugin.toml"),
            "@test/tracker",
            PluginShape::Provider,
        )
        .expect("the @test/tracker stand-in reads")
        .schema;
        Self {
            plugins: BTreeMap::from([
                ("@test/kanban".into(), kanban),
                ("@test/tracker".into(), issues),
                ("@acme/webui".into(), webui),
                ("@acme/tracker".into(), tracker),
            ]),
        }
    }
}

impl Schemas for TestSchemas {
    fn plugin(&self, install: &str) -> Option<&PluginSchema> {
        self.plugins.get(install)
    }

    fn has_skill(&self, _: &str) -> bool {
        true
    }

    fn agents(&self) -> &'static [afkd_lang::AgentDecl] {
        support::agents()
    }
}

fn installed(dir: &Path) -> Vec<InstalledPlugin> {
    vec![InstalledPlugin {
        name: "@test/kanban".into(),
        dir: dir.join("plugins/@test/kanban"),
        shape: PluginShape::Provider,
    }]
}

/// `src` as a `daemon.afk`, lowered by [`lower_dir`].
fn try_lower_src(src: &str, vars: &[(&str, &str)]) -> Result<Config, String> {
    let dir = tempfile::tempdir().expect("a temp dir");
    fs::write(dir.path().join("daemon.afk"), src).expect("write daemon.afk");
    lower_dir(dir.path(), vars)
}

/// `dir`'s `daemon.afk`, loaded, resolved, checked and built by `afkd_lang` under the
/// environment `vars`, then lowered: the lowering's errors, or the build's rendered.
fn lower_dir(dir: &Path, vars: &[(&str, &str)]) -> Result<Config, String> {
    lower_installed(dir, &installed(dir), vars)
}

/// [`lower_dir`] with `installed` in place of [`installed`]'s.
fn lower_installed(
    dir: &Path,
    installed: &[InstalledPlugin],
    vars: &[(&str, &str)],
) -> Result<Config, String> {
    lower_on(dir, installed, vars, "build-01")
}

/// [`lower_installed`] on the machine named `hostname`.
fn lower_on(
    dir: &Path,
    installed: &[InstalledPlugin],
    vars: &[(&str, &str)],
    hostname: &str,
) -> Result<Config, String> {
    let load = LoadOptions {
        installed,
        by_hand: false,
        agents: support::agents(),
        tests: afkd_lang::Tests::Skip,
    };
    let entry = dir.join("daemon.afk");
    let program = afkd_lang::load_from(afkd_lang::Tree::Disk, &entry, &load);
    let vars: BTreeMap<String, String> = vars
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let env = move |name: &str| vars.get(name).cloned();
    let schemas = TestSchemas::new();
    let resolved = afkd_lang::resolve(
        &program,
        &ResolveOptions {
            installed,
            schemas: &schemas,
            env: &env,
            hostname: &|| hostname.to_owned(),
            zone: None,
            evaluation: Evaluation::Load,
            tests: afkd_lang::Tests::Skip,
        },
    );
    let opts = CheckOptions {
        installed,
        schemas: &schemas,
        env: &env,
        evaluation: Evaluation::Load,
    };
    let checked = afkd_lang::check(&program, &resolved, &opts);
    let ir = afkd_lang::build(&program, &resolved, &checked, &opts).map_err(|errors| {
        errors
            .iter()
            .map(|d| d.diagnostic.render(program.source(d.file)))
            .collect::<String>()
    })?;
    lower(&ir).map_err(|errors| {
        errors.iter().fold(String::new(), |mut out, e| {
            let _ = writeln!(out, "{}", e.message);
            out
        })
    })
}

#[track_caller]
fn lower_src(src: &str, vars: &[(&str, &str)]) -> Config {
    try_lower_src(src, vars).unwrap_or_else(|errors| panic!("the program did not lower:\n{errors}"))
}

/// The declarative half of `config`, span-blind: its code (every workflow's statements
/// and every service slot) left out.
fn declarative(config: &Config) -> Config {
    let mut config = config.clone().stripped();
    for workflow in &mut config.workflows {
        let code = Arc::make_mut(&mut workflow.code);
        code.params.clear();
        code.body.stmts.clear();
    }
    for service in &mut config.services {
        service.init = None;
        service.on_trigger = None;
        service.cleanup = None;
    }
    config
}

/// A slot's code, which the slot must hold.
#[track_caller]
fn code(slot: Option<&Arc<afkd_lang::ir::Code>>) -> &afkd_lang::ir::Code {
    slot.expect("the slot holds code")
}

#[test]
fn a_jail_binds_the_dirs_a_proc_computes_at_load() {
    // reference §5.2: the proc a constant calls runs at load on the machine that loads the
    // config, and the sandbox binds what it returned, then the run's scratch dir (§8.1):
    // on `build-01` its `if` takes the fixed path, elsewhere the dir `REPO_DIR` names, or
    // one under `HOME`.
    let src = r##"import "std:env"
import "std:os"

HOME :: env.get("HOME") ?? "/root"

/// The repo and its cache, where this machine keeps them.
///
/// Returns the repo's dir and its cache's.
repo_dirs :: proc() -> list[str] {
  mut root := env.get("REPO_DIR") ?? "#{HOME}/src/app"
  if os.hostname() == "build-01" {
    root = "/srv/app"
  }
  [ root, "#{root}/.cache" ]
}

DIRS :: repo_dirs()

repo_jail :: jail {
  network    "localhost:*"
  read_write DIRS
  read_only  "/usr/", "/etc/ssl/"
}
"##;
    let dir = tempfile::tempdir().expect("a temp dir");
    fs::write(dir.path().join("daemon.afk"), src).expect("write daemon.afk");
    let read_write = |hostname: &str, vars: &[(&str, &str)]| {
        let config = lower_on(dir.path(), &[], vars, hostname).unwrap_or_else(|e| panic!("{e}"));
        let [jail] = config.sandboxes.as_slice() else {
            panic!("one sandbox: {:?}", config.sandboxes);
        };
        jail.policy.list("read_write")
    };
    let repo = [("REPO_DIR", "/home/dev/日本 ✓/app")];
    assert_eq!(
        read_write("build-01", &repo),
        ["/srv/app", "/srv/app/.cache", "@{run:scratch_dir}"]
    );
    assert_eq!(
        read_write("laptop", &repo),
        [
            "/home/dev/日本 ✓/app",
            "/home/dev/日本 ✓/app/.cache",
            "@{run:scratch_dir}"
        ]
    );
    assert_eq!(
        read_write("laptop", &[("HOME", "/home/dev")]),
        [
            "/home/dev/src/app",
            "/home/dev/src/app/.cache",
            "@{run:scratch_dir}"
        ]
    );
}

#[test]
fn a_setting_binds_what_a_proc_gives_on_each_load() {
    // reference §5.3: a setting calls a proc as a constant does, and it runs again on each
    // load, on the machine that loads the config. Two loads of one tree on two hosts bind
    // two answers: the sandbox's dirs, the service's work_dir and the queue's capacity.
    let src = r##"import "afkd"; import "svc:manual"
import "std:env"
import "std:os"

HOME  :: env.get("HOME") ?? "/root"
LANES :: [ "build", "test" ]

/// The repo and its cache, where this machine keeps them.
///
/// Returns the repo's dir and its cache's.
repo_dirs :: proc() -> list[str] {
  mut root := env.get("REPO_DIR") ?? "#{HOME}/src/app"
  if os.hostname() == "build-01" {
    root = "/srv/app"
  }
  [ root, "#{root}/.cache" ]
}

/// The repo itself.
///
/// Returns its dir.
app_dir :: proc() -> str {
  repo_dirs()[0] ?? ""
}

/// One lane per stage, and one more on the build host.
///
/// Parameters:
///   names : The stages.
///
/// Returns how many lanes to open.
lanes_here :: proc(names: list[str]) -> int {
  if os.hostname() == "build-01" {
    return len(names) + 1
  }
  len(names)
}

repo_jail :: jail {
  network    "localhost:*"
  read_write repo_dirs()
  read_only  "/usr/", "/etc/ssl/"
}

stages :: queue { capacity lanes_here(LANES) }

site :: service(manual) {
  work_dir app_dir()
  jail     repo_jail
  queue    stages
  on_run proc(run: afkd.Run) {
    $ touch .cache/stamp
  }
}
"##;
    let dir = tempfile::tempdir().expect("a temp dir");
    fs::write(dir.path().join("daemon.afk"), src).expect("write daemon.afk");
    let bound = |hostname: &str, vars: &[(&str, &str)]| {
        let config = lower_on(dir.path(), &[], vars, hostname).unwrap_or_else(|e| panic!("{e}"));
        let ([jail], [site], [stages]) = (
            config.sandboxes.as_slice(),
            config.services.as_slice(),
            config.queues.as_slice(),
        ) else {
            panic!("one sandbox, service and queue: {config:?}");
        };
        (
            jail.policy.list("read_write"),
            site.root.clone(),
            stages.capacity,
        )
    };
    let repo = [("REPO_DIR", "/home/dev/日本 ✓/app")];
    assert_eq!(
        bound("build-01", &repo),
        (
            vec![
                "/srv/app".to_owned(),
                "/srv/app/.cache".to_owned(),
                "@{run:scratch_dir}".to_owned()
            ],
            "/srv/app".into(),
            3
        )
    );
    assert_eq!(
        bound("laptop", &repo),
        (
            vec![
                "/home/dev/日本 ✓/app".to_owned(),
                "/home/dev/日本 ✓/app/.cache".to_owned(),
                "@{run:scratch_dir}".to_owned()
            ],
            "/home/dev/日本 ✓/app".into(),
            2
        )
    );
}

#[test]
fn settings_and_defaults_bind_what_std_calls_give_at_load() {
    // reference §5.3, §6.2: a setting and a parameter's default call the std functions that
    // compute as a constant does, at each load. Two loads under two environments bind two
    // answers: the sandbox's dirs and the queue's capacity, an `ok(…)` result's `Ok` value or,
    // for its `Err`, the right of its `??`. The work_dir and the default are the same in both.
    let src = r#"import "afkd"; import "svc:manual"
import "std:env"
import "std:int"
import "std:math"
import "std:path"
import "std:str"

HOME  :: env.get("HOME") ?? "/root"
USER  :: env.get("USER") ?? "afkd"
LANES :: [ "build", "test", "deploy" ]

/// Hello to `name`, upper case by default.
///
/// Parameters:
///   name : Whom to greet.
///
/// Returns the greeting.
greet :: proc(name := str.upper("ada — 日本")) -> str {
  "hello #{name}"
}

repo_jail :: jail {
  read_write path.join([ HOME, ".cache", str.lower(USER) ])
}

stages :: queue { capacity ok(int.from_str(env.get("STAGES") ?? "—")) ?? math.max([ len(LANES), 2 ]) }

site :: service(manual) {
  work_dir path.dir("/srv/app/日本 ✓/x")
  jail     repo_jail
  queue    stages
  on_run proc(run: afkd.Run) {
    $ echo #{greet()}
  }
}
"#;
    let dir = tempfile::tempdir().expect("a temp dir");
    fs::write(dir.path().join("daemon.afk"), src).expect("write daemon.afk");
    let bound = |vars: &[(&str, &str)]| {
        let config = lower_installed(dir.path(), &[], vars).unwrap_or_else(|e| panic!("{e}"));
        let ([jail], [site], [stages], [greet]) = (
            config.sandboxes.as_slice(),
            config.services.as_slice(),
            config.queues.as_slice(),
            config.workflows.as_slice(),
        ) else {
            panic!("one sandbox, service, queue and proc: {config:?}");
        };
        let default = greet.code.params.first().and_then(|p| p.default.clone());
        (
            jail.policy.list("read_write"),
            site.root.clone(),
            stages.capacity,
            default,
        )
    };
    let shouted = Some(afkd_lang::Value::Str("ADA — 日本".to_owned()));
    assert_eq!(
        bound(&[("HOME", "/home/dev"), ("USER", "Ada"), ("STAGES", "5")]),
        (
            vec![
                "/home/dev/.cache/ada".to_owned(),
                "@{run:scratch_dir}".to_owned()
            ],
            "/srv/app/日本 ✓".into(),
            5,
            shouted.clone()
        )
    );
    assert_eq!(
        bound(&[]),
        (
            vec![
                "/root/.cache/afkd".to_owned(),
                "@{run:scratch_dir}".to_owned()
            ],
            "/srv/app/日本 ✓".into(),
            3,
            shouted
        )
    );
}

#[test]
fn the_roadmap_program_lowers() {
    let after = lower_src(ROADMAP, &[]);

    // The declarative half: the constant reached the sandbox, which binds the run's
    // scratch dir after what was written (§10.1), and the agents' vendor keys are the
    // model's names.
    let [repo_only] = after.sandboxes.as_slice() else {
        panic!("one sandbox: {:?}", after.sandboxes);
    };
    assert_eq!(repo_only.policy.list("network"), ["localhost:*"]);
    assert_eq!(
        repo_only.policy.list("read_write"),
        ["/srv/widgets", "@{run:scratch_dir}"]
    );
    assert_eq!(
        repo_only.policy.list("read_only"),
        ["/usr", "/etc/ssl", "/etc/resolv.conf"]
    );
    let agents: Vec<(&str, Duration)> = after
        .agents
        .iter()
        .map(|a| (a.name.as_str(), a.timeout))
        .collect();
    assert_eq!(
        agents,
        [
            ("builder", Duration::from_mins(45)),
            ("critic", Duration::from_mins(20))
        ]
    );
    assert_eq!(
        after.agents[1].settings.list("deny"),
        ["Edit", "Write", "Bash(git push *)"]
    );

    // The code landed where it was written: the proc is its workflow's code, and
    // `on_run` is the service's per-run body.
    let [task] = after.workflows.as_slice() else {
        panic!("one workflow: {:?}", after.workflows);
    };
    assert_eq!(task.name, "task");
    let params: Vec<&str> = task.code.params.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(params, ["run"]);
    let roadmap = &after.services[0];
    let on_run = code(roadmap.on_trigger.as_ref());
    assert_eq!(on_run.slot_params, [Some("run".to_owned())]);
    assert_eq!(
        on_run
            .body
            .stmts
            .iter()
            .map(|s| &s.kind)
            .collect::<Vec<_>>(),
        [&StmtKind::Expr(Expr::Call {
            callee: Callee::Proc("task".into()),
            args: vec![Arg {
                name: None,
                mutable: false,
                value: Expr::Local("run".into()),
            }],
        })]
    );
    assert!(roadmap.init.is_none() && roadmap.cleanup.is_none());
}

#[test]
fn a_wide_program_lowers() {
    let after = lower_src(WIDE, &[]);

    // The cosmetic field, unstripped: an explicit description, and the empty one of a
    // service that writes none.
    let nightly = &after.services[0];
    assert_eq!(
        nightly.description,
        "Nightly rebuild · 夜間ビルド — ünïcödé"
    );
    assert_eq!(after.services[1].name, "watch.0");
    assert_eq!(after.services[1].description, "");

    // The service settings onto the model's fields.
    assert!(!nightly.persist_runs, "keep_runs On_Fail");
    assert!(nightly.stop_on_error, "stop_on_fail true");
    assert!(!nightly.autostart);
    assert_eq!(nightly.sandbox.as_deref(), Some("work_jail"));
    let lane = nightly.queue.as_ref().expect("a lane");
    assert_eq!(
        (lane.name.as_str(), lane.priority, lane.weight.get()),
        ("heavy", QueuePriority::High, 99)
    );
    // A bare lane is a place at `Normal` and weight 1, each copy's alike.
    let lane = after.services[1].queue.as_ref().expect("a lane");
    assert_eq!(
        (lane.name.as_str(), lane.priority, lane.weight.get()),
        ("light", QueuePriority::Normal, 1)
    );
    let env: Vec<(&str, &str)> = nightly
        .env
        .iter()
        .map(|b| (b.name.as_str(), b.value.as_str()))
        .collect();
    assert_eq!(
        env,
        [
            ("LANG", "ja_JP.UTF-8"),
            ("OUT", "/srv/runs/nightly/出力"),
            ("STAMP", "run-nightly · 夜")
        ]
    );
    let queues: Vec<(&str, usize)> = after
        .queues
        .iter()
        .map(|q| (q.name.as_str(), q.capacity))
        .collect();
    assert_eq!(queues, [("heavy", 2), ("light", 1)]);
    assert_eq!(
        after.runs_dir.as_ref().map(|r| r.value.as_str()),
        Some("/var/lib/afkd/runs")
    );

    // The vendor spellings §20.2 renames: every claude `permission_mode` word, and the
    // tool lists' keys.
    let modes: Vec<Option<&str>> = after
        .agents
        .iter()
        .map(|a| a.settings.opt_scalar("permission_mode"))
        .collect();
    assert_eq!(
        modes,
        [
            Some("acceptEdits"),
            Some("bypassPermissions"),
            Some("dontAsk"),
            Some("auto"),
            Some("manual"),
            Some("plan"),
            None
        ]
    );
    assert_eq!(
        after.agents[0].settings.list("allow"),
        ["Read", "Bash", "Edit", "Grep"]
    );
    assert_eq!(after.agents[0].skills, ["code/review", "git/commit"]);
    // The trigger keys §20.2 renames, and a jitter range as `lo..hi`.
    let setting = |name: &str, key: &str| {
        let service = after.services.iter().find(|s| s.name == name).expect(name);
        service.trigger.settings.opt_scalar(key).map(str::to_owned)
    };
    assert_eq!(setting("watch.0", "glob").as_deref(), Some("*.rs"));
    assert_eq!(
        setting("hook.0", "id").as_deref(),
        Some("0123456789abcdef0123456789abcdef-hook")
    );
    assert_eq!(setting("poll", "every").as_deref(), Some("2m~3m"));
    assert_eq!(
        after.services[0].trigger.settings.entries()[0].value,
        Some(SettingsValue::List(vec![
            "1".into(),
            "First_Mon".into(),
            "Last".into()
        ]))
    );
    let names: Vec<&str> = after.services.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["nightly", "watch.0", "hook.0", "poll", "by_hand"]);
    let bind = after.bind.as_ref().expect("a bind");
    assert!(bind.password_none);
    assert_eq!(bind.settings.opt_scalar("password"), None);
}

#[test]
fn a_quoted_none_password_lowers_to_the_literal() {
    let after = lower_src(
        "\n\ndaemon {\n  listen   \"127.0.0.1:8787\"\n  password \"none\"\n}\n",
        &[],
    );
    let bind = after.bind.as_ref().expect("a bind");
    assert!(!bind.password_none);
    assert_eq!(bind.settings.opt_scalar("password"), Some("none"));
    assert_eq!(bind.settings.opt_scalar("listen"), Some("127.0.0.1:8787"));
}

#[test]
fn password_is_open_only_for_the_literal_nil() {
    let bind = |password: &str, vars: &[(&str, &str)]| {
        let src = format!(
            "import \"std:env\"\n\nPW :: \"none\"\n\ndaemon {{\n  listen   \"127.0.0.1:8787\"\n  password {password}\n}}\n"
        );
        lower_src(&src, vars).bind.expect("a bind")
    };
    for written in ["nil", "(nil)"] {
        let open = bind(written, &[]);
        assert!(open.password_none, "password {written}");
        assert_eq!(open.settings.opt_scalar("password"), None);
        assert_eq!(open.settings.opt_scalar("listen"), Some("127.0.0.1:8787"));
    }
    for (written, vars) in [
        ("\"none\"", &[][..]),
        (
            "env.get(\"AFKD_PASSWORD\") ?? \"x\"",
            &[("AFKD_PASSWORD", "none")][..],
        ),
        ("PW", &[][..]),
    ] {
        let closed = bind(written, vars);
        assert!(!closed.password_none, "password {written}");
        assert_eq!(
            closed.settings.opt_scalar("password"),
            Some("none"),
            "password {written}"
        );
    }
}

#[test]
fn package_identities_name_the_model() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let write = |path: &str, text: &str| {
        let path = dir.path().join(path);
        fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
        fs::write(path, text).expect("write");
    };
    write("daemon.afk", "\n\nimport \"apps\"\n");
    write("shared/queues.afk", "\n\ndevelop :: queue { capacity 3 }\n");
    write(
        "apps/develop.afk",
        "import \"afkd\"; import \"svc:manual\"\n\nimport \"shared\"\n\ndevelop :: service(manual) {\n  queue shared.develop\n  on_run proc(run: afkd.Run) {\n    $ make\n  }\n}\n\nbuild :: proc() {\n  $ make\n}\n",
    );
    let config = lower_dir(dir.path(), &[])
        .unwrap_or_else(|errors| panic!("the program did not lower:\n{errors}"));
    let develop = &config.services[0];
    assert_eq!(develop.name, "apps.develop");
    assert_eq!(develop.group, "apps");
    assert_eq!(
        develop.queue.as_ref().map(|q| q.name.as_str()),
        Some("shared.develop")
    );
    assert_eq!(config.queues[0].name, "shared.develop");
    assert_eq!(config.queues[0].namespace, "shared");
    assert_eq!(config.queues[0].capacity, 3);
    assert_eq!(config.workflows[0].name, "apps.build");
    assert_eq!(config.workflows[0].namespace, "apps");
}

#[test]
fn local_definitions_lower_under_their_hidden_identities() {
    // A local agent, sandbox and proc (reference §5.4) are ordinary items of the model,
    // named `<owner>::<name>` in the owner's namespace; the daemon's services are only
    // the top-level one.
    let dir = tempfile::tempdir().expect("a temp dir");
    let write = |path: &str, text: &str| {
        let path = dir.path().join(path);
        fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
        fs::write(path, text).expect("write");
    };
    write("daemon.afk", "\n\nimport \"apps\"\n");
    write(
        "apps/review.afk",
        r#"import "afkd"; import "std:bool"; import "svc:interval"; import "ai:claude"

review :: proc(run: afkd.Run, diff: str) -> bool {
  critic :: agent(claude) {
    model  "opus"
    effort High
  }
  work_jail :: jail {
    network []
    read_only "/srv/日本"
  }
  helper :: proc(text: str) {
    jailed work_jail {
      $ echo #{text}
    }
  }
  MAX_TRIES :: 3

  for _ in 0..<MAX_TRIES {
    r := ok(ask critic("is this diff safe to ship? #{diff}")) ?? ""
    if r == "yes" { return true }
  }
  helper(diff)
  return false
}

site :: service(interval) {
  every 30m
  jail  unconfined
  on_run proc(run: afkd.Run) {
    safe := review(run, "rename ünï — 日本")
    $ echo #{bool.to_str(safe)}
  }
}
"#,
    );
    let config = lower_dir(dir.path(), &[])
        .unwrap_or_else(|errors| panic!("the program did not lower:\n{errors}"));
    let agents: Vec<(&str, &str)> = config
        .agents
        .iter()
        .map(|a| (a.name.as_str(), a.namespace.as_str()))
        .collect();
    assert_eq!(agents, [("apps.review::critic", "apps")]);
    let sandboxes: Vec<(&str, &str)> = config
        .sandboxes
        .iter()
        .map(|s| (s.name.as_str(), s.namespace.as_str()))
        .collect();
    assert_eq!(sandboxes, [("apps.review::work_jail", "apps")]);
    let workflows: Vec<(&str, &str)> = config
        .workflows
        .iter()
        .map(|w| (w.name.as_str(), w.namespace.as_str()))
        .collect();
    assert_eq!(
        workflows,
        [("apps.review::helper", "apps"), ("apps.review", "apps")]
    );
    let services: Vec<&str> = config.services.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(services, ["apps.site"]);
}

#[test]
fn a_plugin_kind_lowers_to_its_install_and_manifest_name() {
    let config = lower_src(
        r#"import "afkd"

import "@test/kanban"

groomer :: agent(kanban.fast) {
  timeout 5m
  tier    Large
}

groom :: service(kanban) {
  board     "https://kanban.example/b/42/看板"
  pick_from "Discussion"
  every     1m~3m

  on_run proc(run: afkd.Run, card: kanban.Card) {
    $ true
  }
}
"#,
        &[],
    );
    // Routed as a trigger kind is, so two plugins may share a kind name.
    assert_eq!(config.agents[0].worker_kind, "@test/kanban.fast");
    assert_eq!(config.agents[0].settings.opt_scalar("tier"), Some("Large"));
    // The plugin's own keys, typed, for its worker to send; afkd's `timeout` is not one.
    assert_eq!(
        config.agents[0].plugin_settings,
        [("tier".to_owned(), SettingValue::Word("Large".into()))]
    );
    assert_eq!(config.agents[0].timeout, Duration::from_secs(300));
    let trigger = &config.services[0].trigger;
    assert_eq!(trigger.kind, "@test/kanban.card");
    assert_eq!(
        trigger.settings.opt_scalar("board"),
        Some("https://kanban.example/b/42/看板")
    );
    assert_eq!(trigger.settings.opt_scalar("every"), Some("1m~3m"));
}

#[test]
fn a_plugin_struct_setting_lowers_to_a_block_of_every_field_and_a_list_of_them_to_one_each() {
    // A setting of a plugin's struct (reference §13.3) lowers as the block of its fields, each
    // left out its default, as `hello` sends it; a list of them is one block per struct
    // under the one key, a member of its enum a bare word, and an optional field or setting
    // `nil` a `nil` entry. The secret a constant holds is one the config's runs mask.
    let dir = tempfile::tempdir().expect("a temp dir");
    let tracker = InstalledPlugin {
        name: "@test/tracker".into(),
        dir: dir.path().join("plugins/@test/tracker"),
        shape: PluginShape::Provider,
    };
    fs::write(
        dir.path().join("daemon.afk"),
        r#"import "afkd"; import "std:env"

import "@test/tracker"

WS :: tracker.Workspace{ api_key: env.get("TRACKER_KEY") ?? "", watch: [ Urgent, High ] }

triage :: service(tracker) {
  team         "ENG — エンジニア"
  min_priority High
  assignee     nil
  workspace    WS
  mirrors      [ tracker.Workspace{ api_key: "lin_api_eu", base_url: "https://eu.example.com" }, WS ]

  on_run proc(run, workspace, issue) {
    $ true
  }
}
"#,
    )
    .expect("write daemon.afk");
    let config = lower_installed(
        dir.path(),
        &[tracker],
        &[("TRACKER_KEY", "lin_api_秘密0123")],
    )
    .unwrap_or_else(|errors| panic!("it did not lower:\n{errors}"));
    let settings = &config.services[0].trigger.settings;
    let block = |entry: &SettingsEntry| -> Vec<(String, String)> {
        let tree = entry.block.as_ref().expect("a struct is a block");
        tree.entries()
            .iter()
            .map(|field| {
                let value = match &field.value {
                    Some(SettingsValue::Scalar(atom)) => atom.clone(),
                    Some(SettingsValue::List(atoms)) => format!("[{}]", atoms.join(", ")),
                    Some(SettingsValue::Nil) => "nil".to_owned(),
                    None => String::new(),
                };
                (field.key.clone(), value)
            })
            .collect()
    };
    let entries = |key: &str| -> Vec<&SettingsEntry> {
        settings
            .entries()
            .iter()
            .filter(|entry| entry.key == key)
            .collect()
    };
    let pair = |key: &str, value: &str| (key.to_owned(), value.to_owned());
    let ws = vec![
        pair("api_key", "lin_api_秘密0123"),
        pair("base_url", "https://tracker.example.com"),
        pair("team", "nil"),
        pair("watch", "[Urgent, High]"),
    ];
    assert_eq!(settings.opt_scalar("min_priority"), Some("High"));
    assert_eq!(
        entries("assignee")
            .iter()
            .map(|entry| &entry.value)
            .collect::<Vec<_>>(),
        [&Some(SettingsValue::Nil)]
    );
    let blocks = |key: &str| entries(key).into_iter().map(block).collect::<Vec<_>>();
    assert_eq!(blocks("workspace"), std::slice::from_ref(&ws));
    assert_eq!(
        blocks("mirrors"),
        [
            vec![
                pair("api_key", "lin_api_eu"),
                pair("base_url", "https://eu.example.com"),
                pair("team", "nil"),
                pair("watch", "Urgent"),
            ],
            ws,
        ]
    );
    let secrets: Vec<&str> = config.secrets.iter().collect();
    assert_eq!(secrets, ["lin_api_eu", "lin_api_秘密0123"]);
}

#[test]
fn an_agent_a_call_makes_lowers_to_the_model_its_arguments_write() {
    // §9.1, §9.2: each argument is the setting its name is, a member the word it names and a
    // list its items, a constant's value read at load; the agent holds no reply type, a call
    // names its own. The model is written out by hand.
    let config = lower_src(
        r#"import "ai:claude"

GIT_WRITES :: [ "Bash(git push:*)", "Bash(git commit:*)" ]

counter :: agent(claude) {
  model           "opus — 日本"
  timeout         20m
  effort          High
  permission_mode Bypass_Permissions
  session         Shared
  allow           "Read", "Grep"
  deny            GIT_WRITES
  skills          "review"
}
"#,
        &[],
    );
    let [counter] = config.agents.as_slice() else {
        panic!("one agent: {:?}", config.agents);
    };
    let scalar = |key: &str, line: usize, value: &str| SettingsEntry {
        key: key.to_owned(),
        line,
        value: Some(SettingsValue::Scalar(value.to_owned())),
        block: None,
    };
    let list = |key: &str, line: usize, items: &[&str]| SettingsEntry {
        key: key.to_owned(),
        line,
        value: Some(SettingsValue::List(
            items.iter().map(ToString::to_string).collect(),
        )),
        block: None,
    };
    assert_eq!(
        (
            counter.name.as_str(),
            counter.line,
            counter.worker_kind.as_str()
        ),
        ("counter", 5, "claude")
    );
    assert_eq!(counter.timeout, Duration::from_mins(20));
    assert_eq!(counter.skills, ["review"]);
    assert_eq!(
        counter.settings,
        SettingsTree::from_entries(vec![
            scalar("model", 6, "opus — 日本"),
            scalar("effort", 8, "high"),
            scalar("permission_mode", 9, "bypassPermissions"),
            scalar("session", 10, "shared"),
            list("allow", 11, &["Read", "Grep"]),
            list("deny", 12, &["Bash(git push:*)", "Bash(git commit:*)"]),
        ])
    );
    assert_eq!(
        counter.plugin_settings,
        Vec::new(),
        "a compiled-in kind sends the plugin none"
    );
    assert_eq!(
        counter.reply, None,
        "an agent takes no reply type: each call names its own"
    );
}

#[test]
fn a_jitter_range_lowers_the_same_with_or_without_spaces() {
    // The range it lowers to is the one the engine samples from, so both spellings jitter
    // alike.
    let src = |every: &str| {
        format!(
            "import \"afkd\"; import \"svc:interval\"\n\nbrownout :: service(interval) {{\n  every {every}\n  on_run proc(run: afkd.Run) {{\n    $ echo \"降格 — #{{run.id}}\"\n  }}\n}}\n"
        )
    };
    let tilde = lower_src(&src("4m~7m"), &[]);
    let spaced = lower_src(&src("4m ~ 7m"), &[]);
    for config in [&tilde, &spaced] {
        assert_eq!(
            config.services[0].trigger.settings.opt_scalar("every"),
            Some("4m~7m")
        );
    }
    assert_eq!(declarative(&tilde), declarative(&spaced));
}

#[test]
fn keep_runs_lowers_to_whether_a_clean_run_is_kept() {
    // A service with no `keep_runs` keeps only its failed runs, and the default the schema
    // declares is the one lowering seeds, so the metadata cannot drift from what runs.
    let persists = |keep_runs: &str| {
        let src = format!(
            "import \"afkd\"; import \"svc:interval\"\n\nnightly :: service(interval) {{\n  every 1h\n{keep_runs}  on_run proc(run: afkd.Run) {{\n    $ echo \"夜間 — #{{run.id}}\"\n  }}\n}}\n"
        );
        lower_src(&src, &[]).services[0].persist_runs
    };
    assert!(!persists(""), "no keep_runs keeps only failed runs");
    assert!(
        persists("  keep_runs Always\n"),
        "keep_runs Always keeps every run"
    );
    assert!(
        !persists("  keep_runs On_Fail\n"),
        "keep_runs On_Fail keeps only failed runs"
    );

    let reserved = afkd_lang::schema::service_reserved();
    let Some(afkd_lang::Value::Str(declared)) = reserved
        .key("keep_runs")
        .and_then(|key| key.default.as_ref())
    else {
        panic!("keep_runs declares a word as its default");
    };
    assert_eq!(
        declared, "On_Fail",
        "the schema declares On_Fail as the default"
    );
    assert_eq!(
        persists(&format!("  keep_runs {declared}\n")),
        persists(""),
        "the declared default lowers as an unset key does"
    );
}

#[test]
fn each_instances_form_lowers_to_its_copies() {
    // An `n` count is a pool's ceiling, so a service is its copy 0 alone (§12.5): a count of
    // 1 keeps the plain name, one above it is `.0` with its index and the pool, and no count
    // is injected. An `on` keeps its patterns for placement, and is `.0` when its largest
    // entry is above one copy, the pool its largest `n`. An `each` is one service per
    // string, named by its place in the list, with the string and no pool.
    let service = |name: &str, instances: &str| {
        format!(
            "{name} :: service(manual) {{\n{instances}  on_run proc(run: afkd.Run) {{\n    $ echo \"写し — {name}\"\n  }}\n}}\n"
        )
    };
    let src = [
        "import \"afkd\"; import \"svc:manual\"\n".to_owned(),
        service("a", ""),
        service("b", "  instances n(1)\n"),
        service("c", "  instances n(3)\n"),
        service("d", "  instances on({\"*\": n(1)})\n"),
        service("e", "  instances on({\"*\": n(2), \"delta-*\": n(1)})\n"),
        service("f", "  instances each([\"a\", \"a\", \"b\"])\n"),
        service("g", "  instances each([\"solo\"])\n"),
        service(
            "h",
            "  instances on({\"alpha-*\": each([\"a\", \"b\"]), \"*\": n(1)})\n",
        ),
    ]
    .join("\n");
    let config = lower_src(&src, &[]);
    let copies: Vec<_> = config
        .services
        .iter()
        .map(|svc| {
            let var = |name: &str| {
                svc.env
                    .iter()
                    .find(|binding| binding.name == name)
                    .map(|binding| binding.value.as_str())
            };
            let patterns: Vec<_> = svc
                .on
                .iter()
                .map(|entry| (entry.pattern.as_str(), entry.copies.clone()))
                .collect();
            (
                svc.name.as_str(),
                var("AFKD_INSTANCE"),
                var("AFKD_INSTANCE_COUNT"),
                svc.pool,
                patterns,
            )
        })
        .collect();
    assert_eq!(
        copies,
        [
            ("a", None, None, None, vec![]),
            ("b", None, None, None, vec![]),
            ("c.0", Some("0"), None, Some(PoolSpec::PerConfig(3)), vec![]),
            ("d", None, None, None, vec![("*", Copies::N(1))]),
            (
                "e.0",
                Some("0"),
                None,
                Some(PoolSpec::PerMachine(2)),
                vec![("*", Copies::N(2)), ("delta-*", Copies::N(1))]
            ),
            ("f.0", Some("a"), None, None, vec![]),
            ("f.1", Some("a"), None, None, vec![]),
            ("f.2", Some("b"), None, None, vec![]),
            ("g", Some("solo"), None, None, vec![]),
            (
                "h.0",
                Some("0"),
                None,
                None,
                vec![
                    (
                        "alpha-*",
                        Copies::Each(vec!["a".to_owned(), "b".to_owned()])
                    ),
                    ("*", Copies::N(1)),
                ]
            ),
        ]
    );
}

#[test]
fn trigger_hook_slots_lower_to_the_services_hooks() {
    let config = lower_src(
        r#"import "afkd"; import "std:duration"

import "@test/kanban"

groom :: service(kanban) {
  on_done proc(run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {
    _ = kanban.comment(card, "landed — 着地 ✓ #{duration.to_str(outcome.duration)}")
  }
  board     "https://kanban.example/b/42/看板"
  on_claim proc(card: kanban.Card) {
    _ = kanban.move_to(card, "In Progress — 進行中", at=Top)
    $ echo "claimed #{card.key}"
  }
  pick_from "Discussion"
  on_run proc(run: afkd.Run, card: kanban.Card) {
    $ true
  }
}
"#,
        &[],
    );
    let service = &config.services[0];
    assert_eq!(service.trigger.kind, "@test/kanban.card");
    let names: Vec<&str> = service.hooks.iter().map(|h| h.name.as_str()).collect();
    assert_eq!(names, ["on_done", "on_claim"], "in source order");
    for hook in &service.hooks {
        let Some(code) = hook.body.as_deref() else {
            panic!("{} holds code: {:?}", hook.name, hook.body);
        };
        let StmtKind::Discard(Expr::Call { callee, .. }) = &code.body.stmts[0].kind else {
            panic!("{} opens with a call: {:?}", hook.name, code.body.stmts[0]);
        };
        let Callee::Plugin { install, action } = callee else {
            panic!("{} calls a plugin action: {callee:?}", hook.name);
        };
        assert_eq!(install, "@test/kanban");
        let (want, statements) = if hook.name == "on_done" {
            ("comment", 1)
        } else {
            ("move_to", 2)
        };
        assert_eq!((action.as_str(), code.body.stmts.len()), (want, statements));
        // `on_claim` runs before the run, so it is passed the card alone.
        let passed = (code.slot_params.len(), code.passed_run);
        assert_eq!(
            passed,
            if hook.name == "on_done" {
                (3, true)
            } else {
                (1, false)
            }
        );
    }
    let keys: Vec<&str> = service
        .trigger
        .settings
        .entries()
        .iter()
        .map(|e| e.key.as_str())
        .collect();
    assert_eq!(keys, ["board", "pick_from"], "no hook is a trigger setting");
    assert!(service.on_trigger.is_some());
    assert_eq!(
        service.bodies().count(),
        3,
        "run and two hooks; init and cleanup are not written"
    );
}

#[test]
fn an_interval_services_on_fail_lowers_to_a_hook_passed_the_run_and_the_outcome() {
    let config = lower_src(
        r##"import "afkd"; import "svc:interval"

nightly :: service(interval) {
  every 1h
  on_run proc(_run: afkd.Run) {
    $ true
  }
  on_fail proc(run: afkd.Run, outcome: afkd.Outcome) {
    if outcome.error != nil {
      $ echo "#{run.id} failed: #{outcome.error.message}"
    }
  }
}
"##,
        &[],
    );
    let service = &config.services[0];
    let names: Vec<&str> = service.hooks.iter().map(|h| h.name.as_str()).collect();
    assert_eq!(names, ["on_fail"]);
    let Some(code) = service.hooks[0].body.as_deref() else {
        panic!("on_fail holds code: {:?}", service.hooks[0].body);
    };
    assert!(code.passed_run);
    assert_eq!(code.slot_params.len(), 2);
    assert!(service
        .trigger
        .settings
        .entries()
        .iter()
        .all(|e| e.key != "on_fail"));
}

#[test]
fn an_empty_slot_lowers_to_no_code() {
    // A slot with no statements lowers to no code, so nothing
    // downstream mints or sandboxes a run for it; a comment is not a statement. A hook
    // keeps its place with no code, and the slot with code beside them and an empty
    // proc, which a call needs, keep their code.
    let config = lower_src(
        r#"import "afkd"

import "@test/kanban"

tidy :: proc() {
}

groom :: service(kanban) {
  board     "https://kanban.example/b/42/看板"
  pick_from "Discussion"
  on_start proc() {
  }
  on_claim proc(card: kanban.Card) {
  }
  on_run proc(run: afkd.Run, card: kanban.Card) {
    $ echo "grooming #{card.key} — 整理 ✓"
  }
  on_stop proc() {
    // 夜間 — nothing to tidy ✓
    // a second line, still no statement
  }
}
"#,
        &[],
    );
    let service = &config.services[0];
    assert!(service.init.is_none(), "on_start: {:?}", service.init);
    assert!(service.cleanup.is_none(), "on_stop: {:?}", service.cleanup);
    let hooks: Vec<_> = service
        .hooks
        .iter()
        .map(|h| (h.name.as_str(), h.body.is_some()))
        .collect();
    assert_eq!(hooks, [("on_claim", false)]);
    assert_eq!(code(service.on_trigger.as_ref()).body.stmts.len(), 1);
    assert_eq!(config.workflows[0].code.body.stmts, Vec::<Stmt>::new());
}

#[test]
fn a_hook_slot_afkd_runs_at_no_moment_is_an_error() {
    let errors = try_lower_src(
        r#"import "afkd"

import "@test/kanban"

groom :: service(kanban) {
  board     "b"
  pick_from "Discussion"
  on_merged proc(run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {
    $ true
  }
  on_run proc(run: afkd.Run, card: kanban.Card) {
    $ true
  }
}
"#,
        &[],
    )
    .expect_err("an on_merged slot");
    assert_eq!(
        errors,
        "trigger hook `on_merged` has no moment the daemon runs; the daemon runs on_claim, on_done, on_park and on_fail (reference §11.9)\n"
    );
}

#[test]
fn text_the_late_binder_would_misread_is_an_error() {
    // An operator over `run.*` would be one too, but the checker admits none in a
    // setting: `lower.rs`'s unit tests hold that half over hand-built IR.
    let errors = try_lower_src(
        r#"import "afkd"; import "svc:manual"

odd :: service(manual) {
  env { NOTE: "keep @{run:name} literal" }
  on_run proc(run: afkd.Run) {
    $ true
  }
}
"#,
        &[],
    )
    .expect_err("a value the model cannot hold");
    assert_eq!(
        errors,
        "NOTE: the text \"keep @{run:name} literal\" holds @{run:, which the runtime would read as a run reference\n"
    );
}

#[test]
fn a_comment_or_reflow_in_code_does_not_restart_a_service() {
    let body = "import \"afkd\"; import \"std:fs\"; import \"svc:manual\"\n\ns :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ make all\n    _ = fs.remove_file(\"out.log\", force=true)\n  }\n}\n";
    let base = lower_src(body, &[]);
    let commented = lower_src(&body.replace('\n', "\n// a comment\n\n"), &[]);
    assert_ne!(base, commented, "the lines moved");
    assert!(semantically_eq(&base, &commented));

    let edited = lower_src(&body.replace("make all", "make check"), &[]);
    assert!(!semantically_eq(&base, &edited));
}

#[test]
fn a_comment_or_reflow_inside_a_value_branch_does_not_restart_a_service() {
    let body = "import \"afkd\"; import \"std:fs\"; import \"svc:manual\"\n\ns :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    word := if fs.exists(\"Makefile\") {\n      $ make all\n      \"built — 日本\"\n    } else {\n      \"skipped\"\n    }\n    $ echo #{word}\n  }\n}\n";
    let base = lower_src(body, &[]);
    let commented = lower_src(&body.replace('\n', "\n// a comment\n\n"), &[]);
    assert_ne!(base, commented, "the lines moved");
    assert!(semantically_eq(&base, &commented));

    let edited = lower_src(&body.replace("make all", "make check"), &[]);
    assert!(!semantically_eq(&base, &edited));
}

/// A config tree whose `plugins/@acme/webui.afk` is `webui`, lowered with `@acme/webui`
/// and a schema-less, fileless `@local/bare` installed as companions.
#[track_caller]
fn with_companions(webui: &str) -> Config {
    let dir = tempfile::tempdir().expect("a temp dir");
    fs::write(dir.path().join("daemon.afk"), "\n").expect("write daemon.afk");
    fs::create_dir_all(dir.path().join("plugins/@acme")).expect("mkdir plugins/@acme");
    fs::write(dir.path().join("plugins/@acme/webui.afk"), webui).expect("write webui.afk");
    let companion = |name: &str| InstalledPlugin {
        name: name.into(),
        dir: dir.path().join("plugins").join(name),
        shape: PluginShape::Companion,
    };
    let mut installed = installed(dir.path());
    installed.extend([companion("@local/bare"), companion("@acme/webui")]);
    lower_installed(
        dir.path(),
        &installed,
        &[("WEBUI_TITLE", "監視サービス — afkd")],
    )
    .unwrap_or_else(|errors| panic!("the program did not lower:\n{errors}"))
}

/// A config tree whose `plugins/@acme/tracker.afk` is `tracker`, lowered with the
/// provider `@acme/tracker` installed beside [`installed`]'s schema-less `@test/kanban`.
#[track_caller]
fn with_provider(tracker: &str) -> Config {
    let dir = tempfile::tempdir().expect("a temp dir");
    fs::write(dir.path().join("daemon.afk"), "\n").expect("write daemon.afk");
    fs::create_dir_all(dir.path().join("plugins/@acme")).expect("mkdir plugins/@acme");
    fs::write(dir.path().join("plugins/@acme/tracker.afk"), tracker).expect("write tracker");
    let mut installed = installed(dir.path());
    installed.push(InstalledPlugin {
        name: "@acme/tracker".into(),
        dir: dir.path().join("plugins/@acme/tracker"),
        shape: PluginShape::Provider,
    });
    lower_installed(
        dir.path(),
        &installed,
        &[("TRACKER_TOKEN", "tok \"q\" — トークン")],
    )
    .unwrap_or_else(|errors| panic!("the program did not lower:\n{errors}"))
}

#[test]
fn a_providers_file_lowers_by_value_and_is_part_of_the_config() {
    let file = "token   env.get(\"TRACKER_TOKEN\") ?? \"REPLACE_ME\"\nboards  [ \"看板 one\", \"two words\" ]\nrefresh 1m\n";
    let config = with_provider(file);
    let text = |t: &str| afkd_lang::Value::Str(t.into());
    assert_eq!(
        config.provider_configs,
        [PluginConfig {
            install: "@acme/tracker".into(),
            settings: vec![
                (
                    "token".into(),
                    SettingValue::Value(text("tok \"q\" — トークン"))
                ),
                (
                    "boards".into(),
                    SettingValue::Value(afkd_lang::Value::List(vec![
                        text("看板 one"),
                        text("two words")
                    ]))
                ),
                (
                    "refresh".into(),
                    SettingValue::Value(afkd_lang::Value::Duration(60_000))
                ),
            ],
        }],
        "`@test/kanban` declares no config schema, so it has no entry"
    );
    assert_eq!(config.companions, Vec::<PluginConfig>::new());

    // A comment and a respelled duration move nothing; a changed value does, so a reload
    // that only edits the file is applied rather than taken for a no-op.
    let commented = with_provider(
        &format!("// plugins/@acme/tracker.afk\n\n{file}").replace("refresh 1m", "refresh 60s"),
    );
    assert_eq!(config, commented);
    assert!(semantically_eq(&config, &commented));
    let edited = with_provider(&file.replace("two words", "three words"));
    assert!(!semantically_eq(&config, &edited));
}

#[test]
fn every_installed_companion_lowers_with_its_file_by_value() {
    let file = "port    8771\nrefresh 1m\nallow   [ \"10.0.0.1\", \"::1\" ]\ntitle   env.get(\"WEBUI_TITLE\") ?? \"afkd\"\ntheme   Light\n";
    let config = with_companions(file);
    let text = |t: &str| afkd_lang::Value::Str(t.into());
    assert_eq!(
        config.companions,
        [
            PluginConfig {
                install: "@acme/webui".into(),
                settings: vec![
                    (
                        "port".into(),
                        SettingValue::Value(afkd_lang::Value::Int(8771))
                    ),
                    (
                        "refresh".into(),
                        SettingValue::Value(afkd_lang::Value::Duration(60_000))
                    ),
                    (
                        "allow".into(),
                        SettingValue::Value(afkd_lang::Value::List(vec![
                            text("10.0.0.1"),
                            text("::1")
                        ]))
                    ),
                    (
                        "title".into(),
                        SettingValue::Value(text("監視サービス — afkd"))
                    ),
                    ("theme".into(), SettingValue::Word("Light".into())),
                ],
            },
            PluginConfig {
                install: "@local/bare".into(),
                settings: Vec::new(),
            },
        ]
    );

    // A comment and a respelled duration move nothing; a changed value does.
    let commented = with_companions(
        &format!("// plugins/@acme/webui.afk\n\n{file}").replace("refresh 1m", "refresh 60s"),
    );
    assert_eq!(config, commented);
    assert!(semantically_eq(&config, &commented));
    let edited = with_companions(&file.replace("8771", "8772"));
    assert!(!semantically_eq(&config, &edited));
}

#[test]
fn a_scripts_main_lowers_as_a_run_slot() {
    // §3.7: `main` stays a workflow like any proc, and is also the run's slot, whose
    // parameter, when it declares one, the run fills with the arguments, and never the run.
    let no_args = lower_src("main :: proc() {\n  $ echo 日本\n}\n", &[]);
    let main = code(no_args.main.as_ref());
    assert!(
        main.slot_params.is_empty(),
        "main without arguments has no slot parameter"
    );
    assert!(!main.passed_run);
    assert_eq!(main.name, "main");
    assert!(main.params.is_empty(), "a slot takes no proc parameters");
    assert_eq!(main.body.stmts.len(), 1);
    assert_eq!(no_args.workflows[0].name, "main~daemon");

    let with_args = lower_src("main :: proc(words: list[str]) {\n}\n", &[]);
    let main = code(with_args.main.as_ref());
    assert_eq!(main.slot_params, [Some("words".into())]);
    assert!(!main.passed_run);

    // A daemon config has no `main` slot, even beside a proc of another name.
    let config = lower_src(
        "import \"afkd\"; import \"svc:manual\"\n\nhelper :: proc(args: list[str]) {\n}\n\nhello :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    helper([\"a\"])\n  }\n}\n",
        &[],
    );
    assert_eq!(config.main, None);
}
