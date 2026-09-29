//! Settings against their schemas (lang-v2 §9-§17, §18.2, §18.3): every §18.2
//! "Settings", "Services", "Agents" and "Daemon and plugins" check and every §18.3
//! warning, each as the full §18.1 text a user reads, the loader's and resolver's
//! diagnostics first. Plugin kinds and config files are checked against the manifests
//! of [`support::TestSchemas`].
//!
//! The rest of those §18.2 rows is reported before the checker runs, and pinned where
//! it is: a missing kind by the parser (`syntax_errors.rs`); an unknown compiled-in kind,
//! a plugin not imported in the file, `as` without a leaf clash, and a plugin name equal
//! to an imported package or a std namespace by the resolver (`names.rs`); reply fields
//! a kind lacks by the type checker (`types.rs`); `daemon` outside main or repeated, a
//! plugin that is not installed, and the §18.3 warning for a package the scan found but
//! nothing imports by the loader (`packages.rs`).

mod support;

use std::fs;
use std::path::Path;

use afkd_lang::ir::{Setting, SettingValue as IrValue, Settings};
use afkd_lang::{
    check_top, parse_settings, top_settings, InstalledPlugin, PluginShape, SettingsFile,
    SourceFile, Value,
};
use support::{assert_text, assert_typecheck, config_dir, provider};

/// The main file of a tree whose package `afkd` holds the files under test.
const MAIN: (&str, &str) = ("afkd.conf", "package main\nimport \"afkd\"\n");

/// The environment §24's selfdev fixture reads.
const SELFDEV_ENV: [(&str, &str); 4] = [
    ("HOME", "/home/user"),
    ("KANBAN_API_KEY", "key"),
    ("KANBAN_TOKEN", "token"),
    ("GH_TOKEN", "ghp_x"),
];

/// Companion plugin `name` installed under `dir`'s `plugins/`.
fn companion(dir: &Path, name: &str) -> InstalledPlugin {
    InstalledPlugin {
        name: name.into(),
        dir: dir.join("plugins").join(name),
        shape: PluginShape::Companion,
    }
}

#[test]
fn the_complete_example_checks_clean_against_the_kanban_double() {
    // §24 as a tree, the tracker renamed `kanban`: every agent, sandbox, lane and
    // service setting, the plugin's main kind and hooks, `run.claim` in `session` of an
    // agent only claiming services use, and `run.duration`/`run.cost`/`run.turns` in
    // post-run hooks.
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/selfdev");
    let installed = [provider(&root, "@test/kanban")];
    assert_typecheck(&root, &installed, &SELFDEV_ENV, "");

    // The same tree with `board` dropped from `develop`: the pass above is not vacuous.
    let read = |path: &str| fs::read_to_string(root.join(path)).unwrap();
    let selfdev = read("afkd/selfdev.conf");
    let without_board = selfdev.replacen("  board         KANBAN_BOARD\n", "", 1);
    assert_ne!(selfdev, without_board);
    let dir = config_dir(&[
        ("afkd.conf", &read("afkd.conf")),
        ("shared/queues.conf", &read("shared/queues.conf")),
        ("afkd/selfdev.conf", &without_board),
    ]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_typecheck(
        dir.path(),
        &installed,
        &SELFDEV_ENV,
        r##"afkd/selfdev.conf:146:1: error: missing required setting "board" for service(kanban)
develop :: service(kanban) {
^^^^^^^
"##,
    );
}

#[test]
fn settings_keys_are_checked() {
    let dir = config_dir(&[
        MAIN,
        (
            "afkd/settings.conf",
            r##"package afkd

REPO    :: "/srv/afkd"
SCRATCH :: "#{run.scratch_dir}/cache"
CLAIMED :: "/tmp/#{run.claim}"

jail :: sandbox {
  network    loopbak
  read_write [ REPO, run.scratch_dir, SCRATCH, "srv/relative", CLAIMED ]
  read_only  "/usr/"
}

lane :: queue { slots 33 }

open :: sandbox { }

nightly :: service(daily) {
  at       "09:00"
  days     [ mon, "tue", fri ]
  dys      [ sat ]
  days     [ sat ]
  priority urgent
  queue    lnae
  work_dir "."
  description "run #{run.id} of the nightly build"
  on_run {
    $ make
  }
}

hourly_job :: service(hourly) {
  between [ "#{run.id}:00", "18:00" ]
  on_run {
    $ make
  }
}

watcher :: service(fswatch) {
  paths    [ "~/src", "src", "/srv/afkd/docs" ]
  debounce 1s to 2s
  events   [ create, modfy ]
  on_run {
    $ make
  }
}

ticker :: service(interval) {
  every     3m to 2m
  catch_up  yes
  autostart { }
  on_run {
    $ make
  }
}

poller :: service(interval) {
  every  2m to 2m
  on_run "make"
}

tuned :: agent(claude) {
  model  opus
  tools  [ Bash, "Read" ]
  effort "high"
}

envs :: service(manual) {
  env {
    "GH-TOKEN": "x",
    CACHE_DIR:  "#{run.scratch_dir}/cache",
    CARD:       run.claim,
  }
  on_run {
    $ make
  }
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"afkd/settings.conf:8:14: error: network has no value "loopbak"
  network    loopbak
             ^^^^^^^
  hint: did you mean "loopback"?
  note: network takes none, loopback or host
afkd/settings.conf:9:48: error: read_write takes an absolute path, not "srv/relative"
  read_write [ REPO, run.scratch_dir, SCRATCH, "srv/relative", CLAIMED ]
                                               ^^^^^^^^^^^^^^
  hint: start it with /; a relative path, "." included, is an error here
afkd/settings.conf:9:64: error: run.claim is not available in read_write
  read_write [ REPO, run.scratch_dir, SCRATCH, "srv/relative", CLAIMED ]
                                                               ^^^^^^^
  note: read_write takes run.scratch_dir and run.id only
  note: it comes from constant CLAIMED (afkd/settings.conf:5)
afkd/settings.conf:10:14: error: read_only takes a list, even of one item
  read_only  "/usr/"
             ^^^^^^^
  hint: write [ "/usr/" ]
afkd/settings.conf:13:23: error: slots must be 0 to 32, not 33
lane :: queue { slots 33 }
                      ^^
afkd/settings.conf:15:1: error: sandbox "open" sets none of network, read_only and read_write
open :: sandbox { }
^^^^
  hint: set at least one of them
afkd/settings.conf:18:12: error: at takes a list, even of one item
  at       "09:00"
           ^^^^^^^
  hint: write [ "09:00" ]
afkd/settings.conf:19:19: error: tue is a bare word here
  days     [ mon, "tue", fri ]
                  ^^^^^
  hint: write tue, without quotes
afkd/settings.conf:20:3: error: unknown setting "dys" for service(daily)
  dys      [ sat ]
  ^^^
  hint: did you mean "days"?
afkd/settings.conf:21:3: error: setting "days" is set twice
  days     [ sat ]
  ^^^^
  note: the first is here (afkd/settings.conf:19)
afkd/settings.conf:22:12: error: priority has no value "urgent"
  priority urgent
           ^^^^^^
  note: priority takes low, normal or high
afkd/settings.conf:23:12: error: unknown name "lnae"
  queue    lnae
           ^^^^
  hint: did you mean "lane" (afkd/settings.conf:13)?
afkd/settings.conf:24:12: error: work_dir takes an absolute path, not "."
  work_dir "."
           ^^^
  hint: start it with /; a relative path, "." included, is an error here
afkd/settings.conf:25:22: error: run.id is not available in description
  description "run #{run.id} of the nightly build"
                     ^^^^^^
  note: description takes no run.* field
afkd/settings.conf:31:1: error: missing required setting "at" for service(hourly)
hourly_job :: service(hourly) {
^^^^^^^^^^
afkd/settings.conf:32:16: error: run.id is not available in between
  between [ "#{run.id}:00", "18:00" ]
               ^^^^^^
  note: between takes no run.* field
afkd/settings.conf:39:14: error: a path in paths cannot start with ~
  paths    [ "~/src", "src", "/srv/afkd/docs" ]
             ^^^^^^^
  hint: write "#{env.HOME}/…"
afkd/settings.conf:40:12: error: debounce takes no jitter range
  debounce 1s to 2s
           ^^^^^^^^
  hint: write one duration
afkd/settings.conf:41:22: error: events has no value "modfy"
  events   [ create, modfy ]
                     ^^^^^
  hint: did you mean "modify"?
  note: events takes create, modify or delete
afkd/settings.conf:48:13: error: a jitter range runs from low to high
  every     3m to 2m
            ^^^^^^^^
  hint: write 2m to 3m
afkd/settings.conf:49:13: error: unknown name "yes"
  catch_up  yes
            ^^^
  hint: did you mean "true"?
afkd/settings.conf:50:13: error: autostart takes a value, not a { … } block
  autostart { }
            ^^^
afkd/settings.conf:57:10: error: a jitter range needs two different durations
  every  2m to 2m
         ^^^^^^^^
  hint: write one duration for a fixed value
afkd/settings.conf:58:10: error: on_run is a code slot
  on_run "make"
         ^^^^^^
  hint: write on_run { statements }
afkd/settings.conf:62:10: error: unknown name "opus"
  model  opus
         ^^^^
  hint: a string is quoted: "opus"
afkd/settings.conf:63:12: error: unknown name "Bash"
  tools  [ Bash, "Read" ]
           ^^^^
  hint: a string is quoted: "Bash"
afkd/settings.conf:64:10: error: high is a bare word here
  effort "high"
         ^^^^^^
  hint: write high, without quotes
afkd/settings.conf:69:5: error: "GH-TOKEN" is not an environment variable name
    "GH-TOKEN": "x",
    ^^^^^^^^^^
  note: a name is letters, digits and _, not starting with a digit
afkd/settings.conf:71:17: error: run.claim is not available in env
    CARD:       run.claim,
                ^^^^^^^^^
  note: env takes run.scratch_dir and run.id only
"##,
    );
}

#[test]
fn services_are_checked() {
    let long = "é".repeat(201);
    let services = format!(
        r##"package afkd

import "@test/kanban"
import "@test/plain"

bare :: service(manual)

queued :: service(manual) {{
  priority high
}}

none :: service(manual) {{
  instances 0
  on_run {{
    $ make
  }}
}}

many :: service(manual) {{
  instances 11
  on_run {{
    $ make
  }}
}}

quoted :: service(manual) {{
  instances "auto"
  on_run {{
    $ make
  }}
}}

empty :: service(manual) {{
  description ""
  icon        ""
  on_run {{
    $ make
  }}
}}

wordy :: service(manual) {{
  description "{long}"
  icon        "🔹🔹🔹🔹🔹"
  on_run {{
    $ make
  }}
}}

tabbed :: service(manual) {{
  description "builds\tand ships"
  icon        "\t🚀"
  on_run {{
    $ make
  }}
}}

fine :: service(manual) {{
  description "ビルドして出荷する: builds and ships 🚀"
  icon        "🚀 ok"
  on_run {{
    $ make
  }}
}}

plain_main :: service(plain) {{
  on_run {{
    $ make
  }}
}}

qualified :: service(kanban.card) {{
  on_run {{
    $ make
  }}
}}

worker :: service(kanban.fast) {{
  on_run {{
    $ make
  }}
}}

typo :: service(kanban.prr) {{
  on_run {{
    $ make
  }}
}}

prs :: service(kanban.pr) {{
  repo "afkd"
  on_run {{
    $ make
  }}
}}

for key in [ "x", "x.0" ] {{
  hooks[key] :: service(manual) {{
    instances 2
    on_run {{
      $ make
    }}
  }}
}}
"##
    );
    let dir = config_dir(&[
        MAIN,
        ("afkd/services.conf", &services),
        (
            "afkd/other.conf",
            r##"package afkd

// No plugin import in this file: its kinds are not visible here.
elsewhere :: service(kanban) {
  on_run {
    $ make
  }
}
"##,
        ),
    ]);
    let installed = [
        provider(dir.path(), "@test/kanban"),
        provider(dir.path(), "@test/plain"),
    ];
    assert_typecheck(
        dir.path(),
        &installed,
        &[],
        r##"afkd/other.conf:4:22: error: unknown service kind "kanban"
elsewhere :: service(kanban) {
                     ^^^^^^
  hint: no plugin named kanban is imported in this file: add import "@test/kanban"
afkd/services.conf:6:1: error: missing required setting "on_run" for service(manual)
bare :: service(manual)
^^^^
  hint: add on_run { … }
afkd/services.conf:8:1: error: missing required setting "on_run" for service(manual)
queued :: service(manual) {
^^^^^^
  hint: add on_run { … }
afkd/services.conf:9:3: error: priority needs a queue
  priority high
  ^^^^^^^^
  hint: add queue <lane>: priority orders the runs waiting on a lane
afkd/services.conf:13:13: error: instances must be 1 to 10 or auto, not 0
  instances 0
            ^
afkd/services.conf:20:13: error: instances must be 1 to 10 or auto, not 11
  instances 11
            ^^
afkd/services.conf:27:13: error: auto is a bare word here
  instances "auto"
            ^^^^^^
  hint: write auto, without quotes
afkd/services.conf:34:15: error: description is empty
  description ""
              ^^
afkd/services.conf:35:15: error: icon is empty
  icon        ""
              ^^
afkd/services.conf:42:15: error: description is 201 characters long, over the 200 allowed
  description "ééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééé"
              ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
afkd/services.conf:43:15: error: icon is 10 cells wide, over the 8 allowed
  icon        "🔹🔹🔹🔹🔹"
              ^^^^^^^^^^^^
afkd/services.conf:50:15: error: description holds the control character \t
  description "builds\tand ships"
              ^^^^^^^^^^^^^^^^^^^
afkd/services.conf:51:15: error: icon holds the control character \t
  icon        "\t🚀"
              ^^^^^^
afkd/services.conf:65:23: error: plugin plain marks no main service kind
plain_main :: service(plain) {
                      ^^^^^
  hint: name one of its kinds: service(plain.check)
afkd/services.conf:71:22: error: kanban.card is the main kind of plugin kanban
qualified :: service(kanban.card) {
                     ^^^^^^^^^^^
  hint: write service(kanban)
afkd/services.conf:77:19: error: kanban.fast is an agent kind, not a service kind
worker :: service(kanban.fast) {
                  ^^^^^^^^^^^
  hint: declare an agent of it: agent(kanban.fast)
afkd/services.conf:83:17: error: unknown service kind "kanban.prr"
typo :: service(kanban.prr) {
                ^^^^^^^^^^
  hint: did you mean "kanban.pr"?
afkd/services.conf:97:3: error: service "afkd.hooks.x.0" takes a name reserved for a copy of "afkd.hooks.x"
  hooks[key] :: service(manual) {
  ^^^^^
  note: "afkd.hooks.x" (afkd/services.conf:97) runs several instances, named afkd.hooks.x.0 to afkd.hooks.x.9
"##,
    );
}

#[test]
fn agents_are_checked() {
    let dir = config_dir(&[
        MAIN,
        (
            "afkd/agents.conf",
            r##"package afkd

import "@test/kanban"

CARD :: "card-#{run.claim}"

coder :: agent(codex) {
  tools   [ "Bash" ]
  modle   "gpt-5.1-codex"
  effort  max
  timeout "4h"
}

zero :: agent(claude) {
  timeout 0s
}

sessioned :: agent(claude) {
  session CARD
}

fast :: agent(kanban.fast) {
  tier    large
  timeout 10m
  model   "fast-1"
}

main_worker :: agent(kanban) {
  timeout 10m
}

use_fast :: proc(a: agent(kanban.fast)) -> string {
  r := a <- "go"
  return r.text
}

use_slow :: proc(a: agent(kanban.slow)) {
  a <- "go"
}

ask :: proc() {
  sessioned <- "summarise the card"
}

note :: proc() {
  $ echo "took #{run.duration}"
}

report :: proc() {
  $ echo "cost #{run.cost} over #{run.turns} turns"
}

ticker :: service(interval) {
  on_run {
    ask()
    $ echo #{run.claim}
    $ echo #{run.duration}
  }
}

cards :: service(kanban) {
  board     "b"
  api_key   "k"
  token     "t"
  pick_from "Up for Grabs"
  on_claim {
    $ echo claimed #{run.claim}
  }
  on_run {
    note()
    ask()
  }
  on_done {
    report()
    $ echo "done in #{run.duration}"
  }
}
"##,
        ),
    ]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_typecheck(
        dir.path(),
        &installed,
        &[],
        r##"afkd/agents.conf:8:3: error: unknown setting "tools" for agent(codex)
  tools   [ "Bash" ]
  ^^^^^
  note: tools is a setting of claude
afkd/agents.conf:9:3: error: unknown setting "modle" for agent(codex)
  modle   "gpt-5.1-codex"
  ^^^^^
  hint: did you mean "model"?
afkd/agents.conf:10:11: error: effort has no value "max"
  effort  max
          ^^^
  note: effort takes minimal, low, medium, high or xhigh
afkd/agents.conf:11:11: error: expected duration, found string
  timeout "4h"
          ^^^^
afkd/agents.conf:15:11: error: timeout must be longer than 0s
  timeout 0s
          ^^
afkd/agents.conf:19:11: error: run.claim is valid only under a trigger that claims work
  session CARD
          ^^^^
  note: agent "sessioned" is used by service "ticker" (afkd/agents.conf:53), and service(interval) claims nothing
  note: it comes from constant CARD (afkd/agents.conf:5)
afkd/agents.conf:25:3: error: unknown setting "model" for agent(kanban.fast)
  model   "fast-1"
  ^^^^^
afkd/agents.conf:28:22: error: plugin kanban marks no main agent kind
main_worker :: agent(kanban) {
                     ^^^^^^
  hint: name one of its kinds: agent(kanban.fast)
afkd/agents.conf:37:27: error: unknown agent kind "kanban.slow"
use_slow :: proc(a: agent(kanban.slow)) {
                          ^^^^^^^^^^^
  note: its agent kinds are kanban.fast
afkd/agents.conf:46:18: error: run.duration is valid only in a post-run hook
  $ echo "took #{run.duration}"
                 ^^^^^^^^^^^^
  note: afkd.note is called from on_run of service "cards" (afkd/agents.conf:61)
  note: on_run is not a post-run hook
afkd/agents.conf:56:14: error: run.claim is valid only under a trigger that claims work
    $ echo #{run.claim}
             ^^^^^^^^^
  note: service(interval) claims nothing
afkd/agents.conf:57:14: error: run.duration is valid only in a post-run hook
    $ echo #{run.duration}
             ^^^^^^^^^^^^
  note: on_run is not a post-run hook
"##,
    );
}

#[test]
fn daemon_and_plugin_configs_are_checked() {
    // A config file with a missing required key, a wrong type, an unknown key and a
    // word outside the enum; the daemon's `listen` without `password`.
    let dir = config_dir(&[
        (
            "afkd.conf",
            "package main\n\ndaemon {\n  runs_dir \"runs\"\n  listen   \"0.0.0.0:8788\"\n}\n",
        ),
        (
            "plugins/@examples/web_ui.conf",
            "// ~/.config/afkd/plugins/@examples/web_ui.conf\nport  \"8080\"\ntheme blue\nthme  dark\n",
        ),
    ]);
    let installed = [companion(dir.path(), "@examples/web_ui")];
    assert_typecheck(
        dir.path(),
        &installed,
        &[],
        r##"afkd.conf:4:12: error: runs_dir takes an absolute path, not "runs"
  runs_dir "runs"
           ^^^^^^
  hint: start it with /; a relative path, "." included, is an error here
afkd.conf:5:3: error: listen needs a password
  listen   "0.0.0.0:8788"
  ^^^^^^
  hint: set password, or password none to bind unauthenticated
plugins/@examples/web_ui.conf:1:1: error: missing required setting "token" for plugin @examples/web_ui
// ~/.config/afkd/plugins/@examples/web_ui.conf
^
plugins/@examples/web_ui.conf:2:7: error: expected int, found string
port  "8080"
      ^^^^^^
plugins/@examples/web_ui.conf:3:7: error: theme has no value "blue"
theme blue
      ^^^^
  note: theme takes light or dark
plugins/@examples/web_ui.conf:4:1: error: unknown setting "thme" for plugin @examples/web_ui
thme  dark
^^^^
  hint: did you mean "theme"?
"##,
    );

    // `run.*` and an unset `env.NAME` in a config file; a file for a companion without
    // a config schema, for a provider, and for a plugin that is not installed.
    let dir = config_dir(&[
        ("afkd.conf", "package main\n"),
        (
            "plugins/@examples/web_ui.conf",
            "port  env.WEB_UI_PORT\ntoken \"#{run.id}\"\n",
        ),
        ("plugins/@local/quiet.conf", "volume 3\n"),
        ("plugins/@test/kanban.conf", "board \"b\"\n"),
        ("plugins/@acme/ghost.conf", "haunt true\n"),
    ]);
    let installed = [
        companion(dir.path(), "@examples/web_ui"),
        companion(dir.path(), "@local/quiet"),
        provider(dir.path(), "@test/kanban"),
    ];
    assert_typecheck(
        dir.path(),
        &installed,
        &[],
        r##"plugins/@acme/ghost.conf:1:1: warning: no plugin @acme/ghost is installed, so this file is ignored

^
  hint: install the plugin, or delete the file
plugins/@test/kanban.conf:1:1: warning: @test/kanban is a provider plugin, which reads no config file, so this file is ignored

^
  hint: its settings go in the services and agents of its kinds
plugins/@examples/web_ui.conf:1:7: error: environment variable WEB_UI_PORT is not set
port  env.WEB_UI_PORT
      ^^^^^^^^^^^^^^^
  hint: set it in the daemon's environment, or give a default: env.WEB_UI_PORT ?? "…"
plugins/@examples/web_ui.conf:2:10: error: run.* is not available in a settings file
token "#{run.id}"
         ^^^^^^
  note: a settings file is read once, at load
plugins/@local/quiet.conf:1:1: warning: plugin @local/quiet has no config schema, so this file is ignored
volume 3
^
  hint: delete the file, or check the plugin's docs for where its settings go
"##,
    );

    // No file at all: a required key is still missing, reported at the entry file.
    let dir = config_dir(&[("afkd.conf", "package main\n")]);
    let installed = [companion(dir.path(), "@examples/web_ui")];
    assert_typecheck(
        dir.path(),
        &installed,
        &[],
        r##"afkd.conf:1:1: error: missing required setting "token" for plugin @examples/web_ui, which has no config file
package main
^
  hint: create plugins/@examples/web_ui.conf and set token there
"##,
    );

    // §16.4's example, with the variable set, and a quoted password: clean.
    let dir = config_dir(&[
        (
            "afkd.conf",
            "package main\n\ndaemon {\n  listen   \"[::1]:8788\"\n  password \"none\"\n}\n",
        ),
        (
            "plugins/@examples/web_ui.conf",
            "// ~/.config/afkd/plugins/@examples/web_ui.conf\nport  8080\ntheme dark\ntoken env.WEB_UI_TOKEN\n",
        ),
    ]);
    let installed = [companion(dir.path(), "@examples/web_ui")];
    assert_typecheck(
        dir.path(),
        &installed,
        &[("WEB_UI_TOKEN", "d6f1c0de-web-ui")],
        "",
    );
}

#[test]
fn warnings_are_reported() {
    let main = format!(
        "{}{TIDY}",
        r##"package main

import "@test/kanban"

paused :: queue { slots 0 }
single :: queue
wide   :: queue { slots 3 }

short_hook :: service(webhook) {
  secret "deploy-hook"
  on_run {
    $ make
  }
}

long_hook :: service(webhook) {
  secret "0123456789abcdef0123456789abcdef"
  on_run {
    $ make
  }
}

pool :: service(interval) {
  every     5m
  instances auto
  on_run {
    $ make
  }
}

narrow :: service(kanban) {
  board "b"; api_key "k"; token "t"; pick_from "Up for Grabs"
  queue     single
  instances auto
  on_run {
    $ make
  }
}

held :: service(kanban) {
  board "b"; api_key "k"; token "t"; pick_from "Up for Grabs"
  queue     paused
  instances auto
  on_run {
    $ make
  }
}

roomy :: service(kanban) {
  board "b"; api_key "k"; token "t"; pick_from "Up for Grabs"
  queue     wide
  instances auto
  on_run {
    $ make
  }
}

month_end :: service(monthly) {
  day [ 1, 28, 29, 31, fifth_mon, fifth_weekday, last, last_fri ]
  at  [ "18:00" ]
  on_run {
    $ make
  }
}

jail :: sandbox {
  network   none
  read_only [ "/usr/" ]
}

cage :: sandbox {
  read_write [ "#{run.scratch_dir}/x", "#{env.HOME}/src/", "/srv/data" ]
}

outside :: service(manual) {
  work_dir "/srv/elsewhere"
  sandbox  cage
  on_run {
    $ make
  }
}

inside :: service(manual) {
  work_dir "#{env.HOME}/src/app"
  sandbox  cage
  on_run {
    $ make
  }
}

reviewer :: agent(claude) {
  skills [ "@test/kanban/kanban", "house-style" ]
}

"##
    );
    let dir = config_dir(&[("afkd.conf", &main)]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_typecheck(
        dir.path(),
        &installed,
        &[("HOME", "/home/user")],
        r##"afkd.conf:5:25: warning: queue "paused" is paused at slots 0
paused :: queue { slots 0 }
                        ^
  note: every run on it waits until the lane gets a slot
  hint: give it a slot, or open it at run time with queue.set_slots
afkd.conf:10:10: warning: webhook secret is shorter than 32 characters
  secret "deploy-hook"
         ^^^^^^^^^^^^^
  note: the secret is the only credential the trigger has
afkd.conf:25:13: warning: instances auto behind service(interval) adds runs, not capacity
  instances auto
            ^^^^
  note: an auto pool grows with claimed work, and service(interval) claims nothing
afkd.conf:34:13: warning: instances auto on a 1-slot lane never grows
  instances auto
            ^^^^
  note: queue "single" (afkd.conf:6) admits one run at a time
  hint: give the lane more slots, or drop instances auto
afkd.conf:59:16: warning: day 29 never runs in a month shorter than 29 days
  day [ 1, 28, 29, 31, fifth_mon, fifth_weekday, last, last_fri ]
               ^^
  note: such a month is skipped, not shifted to its last day
  hint: use last or a last_<weekday> token for the end of every month
afkd.conf:59:20: warning: day 31 never runs in a month shorter than 31 days
  day [ 1, 28, 29, 31, fifth_mon, fifth_weekday, last, last_fri ]
                   ^^
  note: such a month is skipped, not shifted to its last day
  hint: use last or a last_<weekday> token for the end of every month
afkd.conf:59:24: warning: fifth_mon never runs in a month with only four Mondays
  day [ 1, 28, 29, 31, fifth_mon, fifth_weekday, last, last_fri ]
                       ^^^^^^^^^
  note: such a month is skipped, not shifted to its last day
  hint: use last or a last_<weekday> token for the end of every month
afkd.conf:66:1: warning: sandbox "jail" does not bind the run scratch dir
jail :: sandbox {
^^^^
  note: a step that writes to $AFKD_SCRATCH_DIR inside it fails
  hint: add run.scratch_dir to read_write
afkd.conf:76:12: warning: work_dir "/srv/elsewhere" is not under a path the sandbox binds
  work_dir "/srv/elsewhere"
           ^^^^^^^^^^^^^^^^
  note: sandbox "cage" is declared here (afkd.conf:71)
  hint: bind work_dir in read_write or read_only, or move it under a bound path
afkd.conf:92:35: warning: skill "house-style" is not bundled or provided by an installed plugin
  skills [ "@test/kanban/kanban", "house-style" ]
                                  ^^^^^^^^^^^^^
  note: afkd doctor also looks in <work_dir>/.afkd/skills/ and the config directory's skills/
afkd.conf:96:6: warning: this sh command duplicates git.fetch
  sh("git fetch origin master")
     ^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: call git.fetch(…), which needs no shell
afkd.conf:97:6: warning: this sh command duplicates fs.remove_dir
  sh("rm -rf #{run.scratch_dir}/cache")
     ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: call fs.remove_dir(…), which needs no shell
afkd.conf:98:6: warning: this sh command duplicates fs.make_dir
  sh("mkdir -p build/日本")
     ^^^^^^^^^^^^^^^^^^^^^
  hint: call fs.make_dir(…), which needs no shell
afkd.conf:99:6: warning: this sh command duplicates git.is_merged
  sh("git merge-base --is-ancestor HEAD origin/master")
     ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: call git.is_merged(…), which needs no shell
afkd.conf:108:12: warning: password none binds the TCP endpoint unauthenticated
  password none
           ^^^^
  note: anyone who reaches the listen address controls afkd
  hint: a literal password "none" is quoted
"##,
    );
}

/// The tail of `warnings_are_reported`'s main file: `sh` commands a std function
/// covers and ones it does not, and the `daemon` block.
const TIDY: &str = r##"tidy :: proc() {
  sh("git fetch origin master")
  sh("rm -rf #{run.scratch_dir}/cache")
  sh("mkdir -p build/日本")
  sh("git merge-base --is-ancestor HEAD origin/master")
  sh("rm -f $AFKD_SCRATCH_DIR/*.ok")
  sh("rm build/*.o")
  sh("git fetch origin master && git status")
  $ git fetch origin master
}

daemon {
  listen   "127.0.0.1:8788"
  password none
}
"##;

/// `src` as a settings file read from `top.conf`.
fn settings_file(src: &str) -> SettingsFile {
    let parsed = parse_settings(src);
    SettingsFile {
        file: None,
        source: SourceFile::new("top.conf", src),
        body: parsed.body,
        diagnostics: parsed.diagnostics,
    }
}

/// `check_top`'s diagnostics for `src`, under the environment `vars`.
fn top(src: &str, vars: &[(&str, &str)]) -> String {
    let file = settings_file(src);
    let env = support::env_of(vars);
    check_top(&file, &env)
        .iter()
        .map(|d| d.render(&file.source))
        .collect()
}

#[test]
fn top_conf_is_checked() {
    // §17.2's example.
    let example = r#"// ~/.config/afkd/top.conf
endpoint "orion:8788"
password env.AFKD_PASSWORD
color    truecolor

keys {
  global   { quit [ "ctrl-q" ] }
  overview {
    filter        [ "s" ]
    service_start [ "ctrl-s" ]
    show_info     [ ]
  }
  output {
    focus_next [ "w" ]
    tree { follow_frontier [ "ctrl-g" ] }
    log  { half_up [ "ctrl-b" ]; half_down [ "ctrl-f" ] }
  }
}
"#;
    assert_text(&top(example, &[("AFKD_PASSWORD", "s3cret")]), "");
    assert_text(
        &top(
            r#"endpoint orion
colour   truecolor
color    rainbow
password run.id
keys {
  global { quit "ctrl-q" }
  output { focus_next [ "w", 1 ] }
}
keys { }
"#,
            &[],
        ),
        r##"top.conf:1:10: error: unknown name "orion"
endpoint orion
         ^^^^^
  hint: a string is quoted: "orion"
top.conf:2:1: error: unknown setting "colour" for top.conf
colour   truecolor
^^^^^^
  hint: did you mean "color"?
top.conf:3:10: error: color has no value "rainbow"
color    rainbow
         ^^^^^^^
  note: color takes ansi, truecolor or auto
top.conf:4:10: error: run.* is not available in a settings file
password run.id
         ^^^^^^
  note: a settings file is read once, at load
top.conf:6:17: error: quit takes a list, even of one item
  global { quit "ctrl-q" }
                ^^^^^^^^
  hint: write [ "ctrl-q" ]
top.conf:7:30: error: expected string, found int
  output { focus_next [ "w", 1 ] }
                             ^
top.conf:9:1: error: setting "keys" is set twice
keys { }
^^^^
  note: the first is here (top.conf:5)
"##,
    );
}

/// `top_settings`' read of `src`, under the environment `vars`, its errors rendered.
fn top_read(src: &str, vars: &[(&str, &str)]) -> Result<afkd_lang::TopRead, String> {
    let file = settings_file(src);
    let env = support::env_of(vars);
    top_settings(&file, &env)
        .map_err(|diagnostics| diagnostics.iter().map(|d| d.render(&file.source)).collect())
}

fn text(t: &str) -> IrValue {
    IrValue::Value(Value::Str(t.into()))
}

fn setting(key: &str, value: IrValue, line: usize) -> Setting {
    Setting {
        key: key.into(),
        value,
        line,
    }
}

#[test]
fn top_settings_reads_a_clean_file_back() {
    // §17.2's shape with the values that break a reader: an env var holding spaces and
    // wide glyphs, a `??` default, a word, nested `keys` bodies, an unbinding `[ ]` and
    // empty braces.
    let src = r#"// ~/.config/afkd/top.conf
endpoint "münchen.example:8788"
password env.AFKD_PASSWORD ?? "unused"
color    truecolor

keys {
  global   { quit [ "ctrl-q", "ctrl-c" ] }
  overview { show_info [ ] }
  output   { tree { } }
}
"#;
    let read = top_read(src, &[("AFKD_PASSWORD", "s3cret 日本 ✓")]).expect("reads clean");
    assert!(read.color_fault.is_none());
    let list = |items: &[&str]| {
        IrValue::Value(Value::List(
            items.iter().map(|t| Value::Str((*t).into())).collect(),
        ))
    };
    assert_eq!(
        read.settings,
        Settings {
            entries: vec![
                setting("endpoint", text("münchen.example:8788"), 2),
                setting("password", text("s3cret 日本 ✓"), 3),
                setting("color", IrValue::Word("truecolor".into()), 4),
                setting(
                    "keys",
                    IrValue::Tree(Settings {
                        entries: vec![
                            setting(
                                "global",
                                IrValue::Tree(Settings {
                                    entries: vec![setting("quit", list(&["ctrl-q", "ctrl-c"]), 7)],
                                }),
                                7,
                            ),
                            setting(
                                "overview",
                                IrValue::Tree(Settings {
                                    entries: vec![setting("show_info", list(&[]), 8)],
                                }),
                                8,
                            ),
                            setting(
                                "output",
                                IrValue::Tree(Settings {
                                    entries: vec![setting(
                                        "tree",
                                        IrValue::Tree(Settings::default()),
                                        9
                                    )],
                                }),
                                9,
                            ),
                        ],
                    }),
                    6,
                ),
            ],
        }
    );
}

#[test]
fn a_bad_color_is_set_aside_alone() {
    // Every way `color` can be wrong — a word outside the enum, a quoted word, an unset
    // variable, a second `color` — sets `color` aside and keeps the rest of the file, with
    // the first colour fault as the one line to print.
    for (color, headline) in [
        (
            "color neon",
            "top.conf:3:7: error: color has no value \"neon\"",
        ),
        (
            "color \"truecolor\"",
            "top.conf:3:7: error: truecolor is a bare word here",
        ),
        (
            "color env.AFKD_COLOR",
            "top.conf:3:7: error: environment variable AFKD_COLOR is not set",
        ),
        (
            "color ansi\ncolor truecolor",
            "top.conf:4:1: error: setting \"color\" is set twice",
        ),
    ] {
        let src = format!(
            "endpoint \"h:1\"\npassword env.AFKD_PASSWORD\n{color}\nkeys {{ global {{ quit [ \"ctrl-q\" ] }} }}\n"
        );
        let read = top_read(&src, &[("AFKD_PASSWORD", "s3cret")])
            .unwrap_or_else(|e| panic!("`{color}` drops only the colour:\n{e}"));
        let keys: Vec<&str> = read
            .settings
            .entries
            .iter()
            .map(|s| s.key.as_str())
            .collect();
        assert_eq!(keys, ["endpoint", "password", "keys"], "`{color}`");
        let fault = read.color_fault.expect("the colour fault");
        let rendered = fault.render(&SourceFile::new("top.conf", src.as_str()));
        assert_eq!(rendered.lines().next(), Some(headline), "`{color}`");
    }
}

#[test]
fn an_error_outside_color_drops_the_whole_file() {
    // A fault anywhere else is the whole file's, and every diagnostic comes back — the
    // colour fault beside it too, so nothing is hidden.
    assert_text(
        &top_read("endpoint 5\ncolor neon\n", &[]).expect_err("an endpoint fault"),
        r#"top.conf:1:10: error: expected string, found int
endpoint 5
         ^
top.conf:2:7: error: color has no value "neon"
color neon
      ^^^^
  note: color takes ansi, truecolor or auto
"#,
    );
    assert!(top_read("endpoint \"h:1\"\ncolor truecolor\nkeys {\n", &[]).is_err());
    assert!(top_read("password env.AFKD_PASSWORD\ncolor ansi\n", &[]).is_err());
}

#[test]
fn a_setting_reads_the_same_in_a_definition_and_a_settings_file() {
    // `password` is a key of both the `daemon` block and `top.conf`, checked by the
    // one shared rule, so a wrong value reads the same on both surfaces.
    let dir = config_dir(&[(
        "afkd.conf",
        "package main\n\ndaemon {\nlisten \"127.0.0.1:8788\"\npassword 8788\n}\n",
    )]);
    let program = support::typecheck(dir.path(), &[], &[]);
    let file = top("endpoint \"orion:8788\"\npassword 8788\n", &[]);
    let body = |rendered: &str| rendered.split_once(": ").map(|(_, rest)| rest.to_string());
    assert_eq!(body(&program), body(&file));
    assert!(
        program.contains("error: expected string, found int"),
        "{program}"
    );
}

#[test]
fn a_provider_without_a_proto_2_manifest_is_an_error_at_each_import() {
    // `@test/legacy` is installed but has no schema: its manifest is proto 1. Each file
    // importing it is told so once, at its import line, and a kind of it is not reported
    // again.
    let dir = config_dir(&[
        MAIN,
        (
            "afkd/services.conf",
            r##"package afkd

import "@test/legacy"

inbox :: service(legacy) {
  on_run {
    $ make
  }
}
"##,
        ),
        (
            "afkd/agents.conf",
            "package afkd\nimport \"@test/legacy\"\nimport \"@test/kanban\"\n\nreviewer :: agent(legacy.fast)\n",
        ),
    ]);
    let installed = [
        provider(dir.path(), "@test/kanban"),
        provider(dir.path(), "@test/legacy"),
    ];
    assert_typecheck(
        dir.path(),
        &installed,
        &[],
        r##"afkd/agents.conf:2:1: error: plugin "@test/legacy" has no proto 2 manifest
import "@test/legacy"
^^^^^^^^^^^^^^^^^^^^^
  note: a v2 config reads a plugin's kinds, actions and values from its proto 2 manifest
  hint: `afkd update @test/legacy` once its author ships one
afkd/services.conf:3:1: error: plugin "@test/legacy" has no proto 2 manifest
import "@test/legacy"
^^^^^^^^^^^^^^^^^^^^^
  note: a v2 config reads a plugin's kinds, actions and values from its proto 2 manifest
  hint: `afkd update @test/legacy` once its author ships one
"##,
    );
}
