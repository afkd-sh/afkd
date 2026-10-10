//! Settings against their schemas (lang-v2 §9-§17, §18.2, §18.3): every §18.2
//! "Settings", "Services", "Agents" and "Daemon and plugins" check and every §18.3
//! warning, each as the full §18.1 text a user reads, the loader's and resolver's
//! diagnostics first. Plugin kinds and config files are checked against the manifests
//! of [`support::TestSchemas`].
//!
//! The rest of those §18.2 rows is reported before the checker runs, and pinned where
//! it is: a missing kind by the parser (`conformance/syntax/`); an unknown compiled-in kind,
//! a plugin not imported in the file, and a plugin name equal to an imported package or a
//! std namespace by the resolver (`conformance/names/`, `conformance/packages/`); reply
//! fields a kind lacks by the type checker (`conformance/types/`); a plugin that is not
//! installed by the loader (`conformance/packages/`); and `daemon` outside main or
//! repeated, and the §18.3 warning for a package the scan found but nothing imports, by
//! the loader (`packages.rs`).

mod support;

use std::fs;
use std::path::Path;

use afkd_lang::ir::{Setting, SettingValue as IrValue, Settings};
use afkd_lang::{check_top, parse_settings, top_settings, SettingsFile, SourceFile, Value};
use support::{assert_text, assert_typecheck, companion, config_dir, provider};

/// The main file of a tree whose package `apps` holds the files under test.
const MAIN: (&str, &str) = ("daemon.afkd", "\nimport \"apps\"\n");

/// The environment §24's selfdev fixture reads.
const SELFDEV_ENV: [(&str, &str); 4] = [
    ("HOME", "/home/user"),
    ("KANBAN_API_KEY", "key"),
    ("KANBAN_TOKEN", "token"),
    ("GH_TOKEN", "ghp_x"),
];

#[test]
fn the_complete_example_checks_clean_against_the_kanban_double() {
    // §24 as a tree, the tracker renamed `kanban`: every agent, sandbox, lane and
    // service setting, the plugin's main kind and hooks with their parameters, procs
    // taking the run as `core.Run`, `session per_claim` on an agent only claiming
    // services use, and the outcome in post-run hooks.
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/selfdev");
    let installed = [provider(&root, "@test/kanban")];
    assert_typecheck(&root, &installed, &SELFDEV_ENV, "");

    // The same tree with `board` dropped from `develop`: the pass above is not vacuous.
    let read = |path: &str| fs::read_to_string(root.join(path)).unwrap();
    let selfdev = read("selfdev/selfdev.afkd");
    let without_board = selfdev.replacen("  board         KANBAN_BOARD\n", "", 1);
    assert_ne!(selfdev, without_board);
    let dir = config_dir(&[
        ("daemon.afkd", &read("daemon.afkd")),
        ("shared/queues.afkd", &read("shared/queues.afkd")),
        ("selfdev/selfdev.afkd", &without_board),
    ]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_typecheck(
        dir.path(),
        &installed,
        &SELFDEV_ENV,
        r#"selfdev/selfdev.afkd:161:1: error: missing required setting "board" for service(kanban)
develop :: service(kanban) {
^^^^^^^
  hint: add board "…"
"#,
    );
}

#[test]
fn settings_keys_are_checked() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/settings.afkd",
            r##"import "core"; import "core:fswatch"; import "core:interval"; import "core:daily"; import "core:hourly"; import "core:manual"; import "vendor:claude"

REPO    :: "/srv/afkd"
SCRATCH :: "/srv/afkd/cache"
CLAIMED :: "/tmp/claimed"

jail :: sandbox {
  network    loopbak
  read_write [ REPO, run.scratch_dir, SCRATCH, "srv/relative", CLAIMED ]
  read_only  "/usr/"
}

lane :: queue { capacity 33 }

open :: sandbox { }

nightly :: service(daily) {
  at       "09:00"
  days     [ mon, "tue", fri ]
  dys      [ sat ]
  days     [ sat ]
  priority urgent
  queue    lnae
  work_dir "."
  description "the nightly build ✓ 日本"
  on_run(run: core.Run) {
    $ make
  }
}

hourly_job :: service(hourly) {
  between [ "08:00", "18:00" ]
  on_run(run: core.Run) {
    $ make
  }
}

watcher :: service(fswatch) {
  paths    [ "~/src", "src", "/srv/afkd/docs" ]
  debounce 1s~2s
  events   [ create, modfy ]
  on_run(run: core.Run, changes: list[string]) {
    $ make
  }
}

ticker :: service(interval) {
  every     3m~2m
  catch_up  yes
  autostart { }
  on_run(run: core.Run) {
    $ make
  }
}

poller :: service(interval) {
  every  2m~2m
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
    CACHE_DIR:  "/srv/afkd/cache",
    CARD:       "カード",
  }
  on_run(run: core.Run) {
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
        r##"apps/settings.afkd:9:22: warning: the run's scratch dir is bound automatically
  read_write [ REPO, run.scratch_dir, SCRATCH, "srv/relative", CLAIMED ]
                     ^^^^^^^^^^^^^^^
  hint: remove it: every sandbox binds the run's scratch dir read-write
apps/settings.afkd:8:14: error: network has no value "loopbak"
  network    loopbak
             ^^^^^^^
  hint: did you mean "loopback"?
  note: network takes none, loopback or host
apps/settings.afkd:9:48: error: read_write takes an absolute path, not "srv/relative"
  read_write [ REPO, run.scratch_dir, SCRATCH, "srv/relative", CLAIMED ]
                                               ^^^^^^^^^^^^^^
  hint: start it with /; a relative path, "." included, is an error here
apps/settings.afkd:13:26: error: capacity must be 0 to 32, not 33
lane :: queue { capacity 33 }
                         ^^
apps/settings.afkd:15:1: error: sandbox "open" sets none of network, read_only and read_write
open :: sandbox { }
^^^^
  hint: set at least one of them
apps/settings.afkd:19:19: error: tue is a bare word here
  days     [ mon, "tue", fri ]
                  ^^^^^
  hint: write tue, without quotes
apps/settings.afkd:20:3: error: unknown setting "dys" for service(daily)
  dys      [ sat ]
  ^^^
  hint: did you mean "days"?
apps/settings.afkd:21:3: error: setting "days" is set twice
  days     [ sat ]
  ^^^^
  note: the first is here (apps/settings.afkd:19)
  hint: remove one of them
apps/settings.afkd:22:12: error: priority has no value "urgent"
  priority urgent
           ^^^^^^
  hint: write one of its words, such as priority low
  note: priority takes low, normal or high
apps/settings.afkd:23:12: error: unknown name "lnae"
  queue    lnae
           ^^^^
  hint: did you mean "lane" (apps/settings.afkd:13)?
apps/settings.afkd:24:12: error: work_dir takes an absolute path, not "."
  work_dir "."
           ^^^
  hint: start it with /; a relative path, "." included, is an error here
apps/settings.afkd:31:1: error: missing required setting "at" for service(hourly)
hourly_job :: service(hourly) {
^^^^^^^^^^
  hint: add at "…"
apps/settings.afkd:39:14: error: a path in paths cannot start with ~
  paths    [ "~/src", "src", "/srv/afkd/docs" ]
             ^^^^^^^
  hint: write "#{HOME}/…", with HOME :: env.get("HOME") ?? "/root"
apps/settings.afkd:40:12: error: debounce takes no jitter range
  debounce 1s~2s
           ^^^^^
  hint: write one duration
apps/settings.afkd:41:22: error: events has no value "modfy"
  events   [ create, modfy ]
                     ^^^^^
  hint: did you mean "modify"?
  note: events takes create, modify or delete
apps/settings.afkd:48:13: error: a jitter range runs from low to high
  every     3m~2m
            ^^^^^
  hint: write 2m~3m
apps/settings.afkd:49:13: error: unknown name "yes"
  catch_up  yes
            ^^^
  hint: did you mean "true"?
apps/settings.afkd:50:13: error: autostart takes a value, not a { … } block
  autostart { }
            ^^^
  hint: write autostart true
apps/settings.afkd:57:10: error: a jitter range needs two different durations
  every  2m~2m
         ^^^^^
  hint: write one duration for a fixed value
apps/settings.afkd:58:10: error: on_run is a code slot
  on_run "make"
         ^^^^^^
  hint: write on_run(run: core.Run) { statements }
apps/settings.afkd:62:10: error: unknown name "opus"
  model  opus
         ^^^^
  hint: a string is quoted: "opus"
apps/settings.afkd:63:12: error: unknown name "Bash"
  tools  [ Bash, "Read" ]
           ^^^^
  hint: a string is quoted: "Bash"
apps/settings.afkd:64:10: error: high is a bare word here
  effort "high"
         ^^^^^^
  hint: write high, without quotes
apps/settings.afkd:69:5: error: "GH-TOKEN" is not an environment variable name
    "GH-TOKEN": "x",
    ^^^^^^^^^^
  note: a name is letters, digits and _, not starting with a digit
  hint: write GH_TOKEN
"##,
    );
}

#[test]
fn services_are_checked() {
    let long = "é".repeat(201);
    let services = format!(
        r##"import "core"; import "core:manual"

import "@test/kanban"
import "@test/plain"

bare :: service(manual)

queued :: service(manual) {{
  priority high
}}

none :: service(manual) {{
  instances 0
  on_run(run: core.Run) {{
    $ make
  }}
}}

many :: service(manual) {{
  instances 11
  on_run(run: core.Run) {{
    $ make
  }}
}}

quoted :: service(manual) {{
  instances "auto"
  on_run(run: core.Run) {{
    $ make
  }}
}}

empty :: service(manual) {{
  description ""
  icon        ""
  on_run(run: core.Run) {{
    $ make
  }}
}}

wordy :: service(manual) {{
  description "{long}"
  icon        "🔹🔹🔹🔹🔹"
  on_run(run: core.Run) {{
    $ make
  }}
}}

tabbed :: service(manual) {{
  description "builds\tand ships"
  icon        "\t🚀"
  on_run(run: core.Run) {{
    $ make
  }}
}}

fine :: service(manual) {{
  description "ビルドして出荷する: builds and ships 🚀"
  icon        "🚀 ok"
  on_run(run: core.Run) {{
    $ make
  }}
}}

plain_main :: service(plain) {{
  on_run(run: core.Run) {{
    $ make
  }}
}}

qualified :: service(kanban.card) {{
  on_run(run: core.Run, card: kanban.Card) {{
    $ make
  }}
}}

worker :: service(kanban.fast) {{
  on_run(run: core.Run) {{
    $ make
  }}
}}

typo :: service(kanban.prr) {{
  on_run(run: core.Run) {{
    $ make
  }}
}}

prs :: service(kanban.pr) {{
  repo "afkd"
  on_run(run: core.Run, pr: kanban.Pull_Request) {{
    $ make
  }}
}}
"##
    );
    let dir = config_dir(&[
        MAIN,
        ("apps/services.afkd", &services),
        (
            "apps/other.afkd",
            r##"import "core"

// No plugin import in this file: its kinds are not visible here.
elsewhere :: service(kanban) {
  on_run(run: core.Run, card: kanban.Card) {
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
        r#"apps/other.afkd:4:22: error: unknown service kind "kanban"
elsewhere :: service(kanban) {
                     ^^^^^^
  hint: no plugin named kanban is imported in this file: add import "@test/kanban"
apps/other.afkd:5:31: error: unknown type "kanban.Card"
  on_run(run: core.Run, card: kanban.Card) {
                              ^^^^^^^^^^^
  hint: no plugin named kanban is imported in this file: add import "@test/kanban"
apps/services.afkd:6:1: error: missing required setting "on_run" for service(manual)
bare :: service(manual)
^^^^
  hint: add on_run(run: core.Run) { … }
apps/services.afkd:8:1: error: missing required setting "on_run" for service(manual)
queued :: service(manual) {
^^^^^^
  hint: add on_run(run: core.Run) { … }
apps/services.afkd:9:3: error: priority needs a queue
  priority high
  ^^^^^^^^
  hint: add queue <lane>: priority orders the runs waiting on a lane
apps/services.afkd:13:13: error: instances must be 1 to 10 or auto, not 0
  instances 0
            ^
apps/services.afkd:20:13: error: instances must be 1 to 10 or auto, not 11
  instances 11
            ^^
apps/services.afkd:27:13: error: auto is a bare word here
  instances "auto"
            ^^^^^^
  hint: write auto, without quotes
apps/services.afkd:34:15: error: description is empty
  description ""
              ^^
  hint: describe the service, or drop the setting
apps/services.afkd:35:15: error: icon is empty
  icon        ""
              ^^
  hint: write an emoji or a short word, or drop the setting
apps/services.afkd:42:15: error: description is 201 characters long, over the 200 allowed
  description "ééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééééé"
              ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
apps/services.afkd:43:15: error: icon is 10 cells wide, over the 8 allowed
  icon        "🔹🔹🔹🔹🔹"
              ^^^^^^^^^^^^
apps/services.afkd:50:15: error: description holds the control character \t
  description "builds\tand ships"
              ^^^^^^^^^^^^^^^^^^^
  hint: remove it: a description is one line of text
apps/services.afkd:51:15: error: icon holds the control character \t
  icon        "\t🚀"
              ^^^^^^
apps/services.afkd:65:23: error: plugin plain marks no main service kind
plain_main :: service(plain) {
                      ^^^^^
  hint: name one of its kinds: service(plain.check)
apps/services.afkd:71:22: error: kanban.card is the main kind of plugin kanban
qualified :: service(kanban.card) {
                     ^^^^^^^^^^^
  hint: write service(kanban)
apps/services.afkd:77:19: error: kanban.fast is an agent kind, not a service kind
worker :: service(kanban.fast) {
                  ^^^^^^^^^^^
  hint: declare an agent of it: agent(kanban.fast)
apps/services.afkd:83:17: error: unknown service kind "kanban.prr"
typo :: service(kanban.prr) {
                ^^^^^^^^^^
  hint: did you mean "kanban.pr"?
"#,
    );
}

#[test]
fn agents_are_checked() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/agents.afkd",
            r##"import "core"; import "core:interval"; import "vendor:claude"; import "vendor:codex"

import "@test/kanban"

CARD :: "card"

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
  session per_claim
}

fast :: agent(kanban.fast) {
  tier    large
  timeout 10m
  model   "fast-1"
}

main_worker :: agent(kanban) {
  timeout 10m
}

use_fast :: proc(a: kanban.Fast_Agent) -> string {
  r := a <- "go"
  return r.text
}

use_slow :: proc(a: kanban.Fast_Agent) {
  a <- "go"
}

ask :: proc() {
  sessioned <- "summarise the card"
}

note :: proc(run: core.Run) {
  $ echo "took #{run.id}"
}

report :: proc(outcome: core.Outcome) {
  $ echo "ok #{outcome.ok} after #{outcome.duration}: #{outcome.error}"
}

ticker :: service(interval) {
  every 1s
  on_run(run: core.Run) {
    ask()
    $ echo #{run.id} #{CARD}
    $ echo #{run.scratch_dir}
  }
}

cards :: service(kanban) {
  board     "b"
  api_key   "k"
  token     "t"
  pick_from "Up for Grabs"
  on_claim(card: kanban.Card) {
    $ echo claimed #{card.key}
  }
  on_run(run: core.Run, card: kanban.Card) {
    note(run)
    ask()
  }
  on_done(_: core.Run, card: kanban.Card, outcome: core.Outcome) {
    report(outcome)
    $ echo "done in #{outcome.duration}"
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
        r#"apps/agents.afkd:8:3: error: unknown setting "tools" for agent(codex)
  tools   [ "Bash" ]
  ^^^^^
  note: tools is a setting of claude
  hint: remove it, or declare agent(claude)
apps/agents.afkd:9:3: error: unknown setting "modle" for agent(codex)
  modle   "gpt-5.1-codex"
  ^^^^^
  hint: did you mean "model"?
apps/agents.afkd:10:11: error: effort has no value "max"
  effort  max
          ^^^
  hint: write one of its words, such as effort minimal
  note: effort takes minimal, low, medium, high or xhigh
apps/agents.afkd:11:11: error: expected duration, found string
  timeout "4h"
          ^^^^
  note: setting "timeout" takes a duration
  hint: write 4h without quotes
apps/agents.afkd:15:11: error: timeout must be longer than 0s
  timeout 0s
          ^^
  hint: write a duration above 0s, such as 30m
apps/agents.afkd:19:11: error: session per_claim needs a trigger that claims work
  session per_claim
          ^^^^^^^^^
  note: agent "sessioned" is used by service "ticker" (apps/agents.afkd:53), and service(interval) claims nothing
  hint: drop session per_claim, or use the agent only under a claiming trigger
apps/agents.afkd:25:3: error: unknown setting "model" for agent(kanban.fast)
  model   "fast-1"
  ^^^^^
  hint: its settings are timeout, skills, session or tier
apps/agents.afkd:28:22: error: plugin kanban marks no main agent kind
main_worker :: agent(kanban) {
                     ^^^^^^
  hint: name one of its kinds: agent(kanban.fast)
apps/agents.afkd:38:3: warning: the kanban.Fast_Reply that a <- … returns is never used
  a <- "go"
  ^^^^^^^^^
  hint: check it, as in r := a <- … then if !r.ok { fail(r.error) }, or drop it with _ = a <- …
apps/agents.afkd:42:3: warning: the claude.Reply that sessioned <- … returns is never used
  sessioned <- "summarise the card"
  ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in r := sessioned <- … then if !r.ok { fail(r.error) }, or drop it with _ = sessioned <- …
"#,
    );
}

#[test]
fn daemon_and_plugin_configs_are_checked() {
    // A config file with a missing required key, a wrong type, an unknown key and a
    // word outside the enum; the daemon's `listen` without `password`.
    let dir = config_dir(&[
        (
            "daemon.afkd",
            "\n\ndaemon {\n  runs_dir \"runs\"\n  listen   \"0.0.0.0:8788\"\n}\n",
        ),
        (
            "plugins/@examples/web_ui.afkd",
            "// ~/.config/afkd/plugins/@examples/web_ui.afkd\nport  \"8080\"\ntheme blue\nthme  dark\n",
        ),
    ]);
    let installed = [companion(dir.path(), "@examples/web_ui")];
    assert_typecheck(
        dir.path(),
        &installed,
        &[],
        r##"daemon.afkd:4:12: error: runs_dir takes an absolute path, not "runs"
  runs_dir "runs"
           ^^^^^^
  hint: start it with /; a relative path, "." included, is an error here
daemon.afkd:5:3: error: listen needs a password
  listen   "0.0.0.0:8788"
  ^^^^^^
  hint: set password, or password nil to bind unauthenticated
plugins/@examples/web_ui.afkd:1:1: error: missing required setting "token" for plugin @examples/web_ui
// ~/.config/afkd/plugins/@examples/web_ui.afkd
^
  hint: add token "…"
plugins/@examples/web_ui.afkd:2:7: error: expected int, found string
port  "8080"
      ^^^^^^
  note: setting "port" takes an int
  hint: write 8080 without quotes
plugins/@examples/web_ui.afkd:3:7: error: theme has no value "blue"
theme blue
      ^^^^
  hint: write one of its words, such as theme light
  note: theme takes light or dark
plugins/@examples/web_ui.afkd:4:1: error: unknown setting "thme" for plugin @examples/web_ui
thme  dark
^^^^
  hint: did you mean "theme"?
"##,
    );

    // `run.*` and an unset variable a `string` needs in a config file; a file for a companion without
    // a config schema, for a provider, and for a plugin that is not installed.
    let dir = config_dir(&[
        ("daemon.afkd", "\n"),
        (
            "plugins/@examples/web_ui.afkd",
            "port  env.get(\"WEB_UI_PORT\")\ntoken \"#{run.id}\"\n",
        ),
        ("plugins/@local/quiet.afkd", "volume 3\n"),
        ("plugins/@test/kanban.afkd", "board \"b\"\n"),
        ("plugins/@acme/ghost.afkd", "haunt true\n"),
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
        r##"plugins/@acme/ghost.afkd:1:1: warning: no plugin @acme/ghost is installed, so this file is ignored

^
  hint: install the plugin, or delete the file
plugins/@test/kanban.afkd:1:1: warning: @test/kanban is a provider plugin, which reads no config file, so this file is ignored

^
  hint: its settings go in the services and agents of its kinds
plugins/@examples/web_ui.afkd:1:7: error: expected int, found string?
port  env.get("WEB_UI_PORT")
      ^^^^^^^^^^^^^^^^^^^^^^
  note: setting "port" takes an int
plugins/@examples/web_ui.afkd:2:10: error: a settings file value is a literal or env.get(…)
token "#{run.id}"
         ^^^^^^
  hint: write the value itself, or env.get("NAME") ?? … to read it from the environment
plugins/@local/quiet.afkd:1:1: warning: plugin @local/quiet has no config schema, so this file is ignored
volume 3
^
  hint: delete the file, or check the plugin's docs for where its settings go
"##,
    );

    // No file at all: a required key is still missing, reported at the entry file.
    let dir = config_dir(&[("daemon.afkd", "\n")]);
    let installed = [companion(dir.path(), "@examples/web_ui")];
    assert_typecheck(
        dir.path(),
        &installed,
        &[],
        r##"daemon.afkd:1:1: error: missing required setting "token" for plugin @examples/web_ui, which has no config file

^
  hint: create plugins/@examples/web_ui.afkd and set token there
"##,
    );

    // §16.4's example, with the variable set, and a quoted password: clean.
    let dir = config_dir(&[
        (
            "daemon.afkd",
            "\n\ndaemon {\n  listen   \"[::1]:8788\"\n  password \"none\"\n}\n",
        ),
        (
            "plugins/@examples/web_ui.afkd",
            "// ~/.config/afkd/plugins/@examples/web_ui.afkd\nport  8080\ntheme dark\ntoken env.get(\"WEB_UI_TOKEN\") ?? \"REPLACE_ME\"\n",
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
        r##"import "core"; import "core:env"; import "core:interval"; import "core:monthly"; import "core:manual"; import "core:webhook"; import "vendor:claude"

import "@test/kanban"

paused :: queue { capacity 0 }
single :: queue
wide   :: queue { capacity 3 }

short_hook :: service(webhook) {
  secret "deploy-hook"
  on_run(run: core.Run, request: webhook.Request) {
    $ make
  }
}

long_hook :: service(webhook) {
  secret "0123456789abcdef0123456789abcdef"
  on_run(run: core.Run, request: webhook.Request) {
    $ make
  }
}

pool :: service(interval) {
  every     5m
  instances auto
  on_run(run: core.Run) {
    $ make
  }
}

narrow :: service(kanban) {
  board "b"; api_key "k"; token "t"; pick_from "Up for Grabs"
  queue     single
  instances auto
  on_run(run: core.Run, card: kanban.Card) {
    $ make
  }
}

held :: service(kanban) {
  board "b"; api_key "k"; token "t"; pick_from "Up for Grabs"
  queue     paused
  instances auto
  on_run(run: core.Run, card: kanban.Card) {
    $ make
  }
}

roomy :: service(kanban) {
  board "b"; api_key "k"; token "t"; pick_from "Up for Grabs"
  queue     wide
  instances auto
  on_run(run: core.Run, card: kanban.Card) {
    $ make
  }
}

month_end :: service(monthly) {
  day [ 1, 28, 29, 31, fifth_mon, fifth_weekday, last, last_fri ]
  at  [ "18:00" ]
  on_run(run: core.Run) {
    $ make
  }
}

jail :: sandbox {
  network   none
  read_only [ "/usr/" ]
}
HOME :: env.get("HOME") ?? "/root"
cage :: sandbox {
  read_write [ run.scratch_dir, "#{HOME}/src/", "/srv/data" ]
}

outside :: service(manual) {
  work_dir "/srv/elsewhere"
  sandbox  cage
  on_run(run: core.Run) {
    $ make
  }
}

inside :: service(manual) {
  work_dir "#{HOME}/src/app"
  sandbox  cage
  on_run(run: core.Run) {
    $ make
  }
}

reviewer :: agent(claude) {
  skills [ "@test/kanban/kanban", "house-style" ]
}

"##
    );
    let dir = config_dir(&[("daemon.afkd", &main)]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_typecheck(
        dir.path(),
        &installed,
        &[("HOME", "/home/user")],
        r##"daemon.afkd:72:16: warning: the run's scratch dir is bound automatically
  read_write [ run.scratch_dir, "#{HOME}/src/", "/srv/data" ]
               ^^^^^^^^^^^^^^^
  hint: remove it: every sandbox binds the run's scratch dir read-write
daemon.afkd:5:28: warning: queue "paused" is paused at capacity 0
paused :: queue { capacity 0 }
                           ^
  note: every run on it waits until the lane gets capacity
  hint: give it capacity, or open it at run time with daemon.set_capacity
daemon.afkd:10:10: warning: webhook secret is shorter than 32 characters
  secret "deploy-hook"
         ^^^^^^^^^^^^^
  note: the secret is the only credential the trigger has
daemon.afkd:25:13: warning: instances auto behind service(interval) adds runs, not capacity
  instances auto
            ^^^^
  note: an auto pool grows with claimed work, and service(interval) claims nothing
daemon.afkd:34:13: warning: instances auto on a lane of capacity 1 never grows
  instances auto
            ^^^^
  note: queue "single" (daemon.afkd:6) admits one run at a time
  hint: give the lane more capacity, or drop instances auto
daemon.afkd:59:16: warning: day 29 never runs in a month shorter than 29 days
  day [ 1, 28, 29, 31, fifth_mon, fifth_weekday, last, last_fri ]
               ^^
  note: such a month is skipped, not shifted to its last day
  hint: use last or a last_<weekday> token for the end of every month
daemon.afkd:59:20: warning: day 31 never runs in a month shorter than 31 days
  day [ 1, 28, 29, 31, fifth_mon, fifth_weekday, last, last_fri ]
                   ^^
  note: such a month is skipped, not shifted to its last day
  hint: use last or a last_<weekday> token for the end of every month
daemon.afkd:59:24: warning: fifth_mon never runs in a month with only four Mondays
  day [ 1, 28, 29, 31, fifth_mon, fifth_weekday, last, last_fri ]
                       ^^^^^^^^^
  note: such a month is skipped, not shifted to its last day
  hint: use last or a last_<weekday> token for the end of every month
daemon.afkd:76:12: warning: work_dir "/srv/elsewhere" is not under a path the sandbox binds
  work_dir "/srv/elsewhere"
           ^^^^^^^^^^^^^^^^
  note: sandbox "cage" is declared here (daemon.afkd:71)
  hint: bind work_dir in read_write or read_only, or move it under a bound path
daemon.afkd:92:35: warning: skill "house-style" is not bundled or provided by an installed plugin
  skills [ "@test/kanban/kanban", "house-style" ]
                                  ^^^^^^^^^^^^^
  note: afkd doctor also looks in <work_dir>/.afkd/skills/ and the config directory's skills/
daemon.afkd:96:3: warning: the core.Process_Result that sh returns is never used
  sh("git fetch origin master")
  ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in r := sh(…) then if !r.ok { fail(r.error) }, or drop it with _ = sh(…)
daemon.afkd:96:6: warning: this sh command duplicates git.fetch
  sh("git fetch origin master")
     ^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: call git.fetch(…), which needs no shell
daemon.afkd:97:3: warning: the core.Process_Result that sh returns is never used
  sh("rm -rf #{run.scratch_dir}/cache")
  ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in r := sh(…) then if !r.ok { fail(r.error) }, or drop it with _ = sh(…)
daemon.afkd:97:6: warning: this sh command duplicates fs.remove_dir
  sh("rm -rf #{run.scratch_dir}/cache")
     ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: call fs.remove_dir(…), which needs no shell
daemon.afkd:98:3: warning: the core.Process_Result that sh returns is never used
  sh("mkdir -p build/日本")
  ^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in r := sh(…) then if !r.ok { fail(r.error) }, or drop it with _ = sh(…)
daemon.afkd:98:6: warning: this sh command duplicates fs.make_dir
  sh("mkdir -p build/日本")
     ^^^^^^^^^^^^^^^^^^^^^
  hint: call fs.make_dir(…), which needs no shell
daemon.afkd:99:3: warning: the core.Process_Result that sh returns is never used
  sh("git merge-base --is-ancestor HEAD origin/master")
  ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in r := sh(…) then if !r.ok { fail(r.error) }, or drop it with _ = sh(…)
daemon.afkd:99:6: warning: this sh command duplicates git.is_merged
  sh("git merge-base --is-ancestor HEAD origin/master")
     ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: call git.is_merged(…), which needs no shell
daemon.afkd:100:3: warning: the core.Process_Result that sh returns is never used
  sh("rm -f $AFKD_SCRATCH_DIR/*.ok")
  ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in r := sh(…) then if !r.ok { fail(r.error) }, or drop it with _ = sh(…)
daemon.afkd:101:3: warning: the core.Process_Result that sh returns is never used
  sh("rm build/*.o")
  ^^^^^^^^^^^^^^^^^^
  hint: check it, as in r := sh(…) then if !r.ok { fail(r.error) }, or drop it with _ = sh(…)
daemon.afkd:102:3: warning: the core.Process_Result that sh returns is never used
  sh("git fetch origin master && git status")
  ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in r := sh(…) then if !r.ok { fail(r.error) }, or drop it with _ = sh(…)
daemon.afkd:108:12: warning: password nil binds the TCP endpoint unauthenticated
  password nil
           ^^^
  note: anyone who reaches the listen address controls afkd
  hint: restrict listen to a trusted address, or set a password
"##,
    );
}

/// The tail of `warnings_are_reported`'s main file: `sh` commands a std function
/// covers and ones it does not, and the `daemon` block.
const TIDY: &str = r##"tidy :: proc(run: core.Run) {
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
  password nil
}
"##;

/// `src` as a settings file read from `top.afkd`.
fn settings_file(src: &str) -> SettingsFile {
    let parsed = parse_settings(src);
    SettingsFile {
        file: None,
        source: SourceFile::new("top.afkd", src),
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
    let example = r#"// ~/.config/afkd/top.afkd
endpoint "orion:8788"
password env.get("AFKD_PASSWORD") ?? "REPLACE_ME"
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
        r#"top.afkd:1:10: error: unknown name "orion"
endpoint orion
         ^^^^^
  hint: a string is quoted: "orion"
top.afkd:2:1: error: unknown setting "colour" for top.afkd
colour   truecolor
^^^^^^
  hint: did you mean "color"?
top.afkd:3:10: error: color has no value "rainbow"
color    rainbow
         ^^^^^^^
  hint: write one of its words, such as color ansi
  note: color takes ansi, truecolor or auto
top.afkd:4:10: error: a settings file value is a literal or env.get(…)
password run.id
         ^^^^^^
  hint: write the value itself, or env.get("NAME") ?? … to read it from the environment
top.afkd:7:30: error: expected string, found int
  output { focus_next [ "w", 1 ] }
                             ^
  note: setting "focus_next" takes a list[string]
  hint: write "1"
top.afkd:9:1: error: setting "keys" is set twice
keys { }
^^^^
  note: the first is here (top.afkd:5)
  hint: remove one of them
"#,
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
    let src = r#"// ~/.config/afkd/top.afkd
endpoint "münchen.example:8788"
password env.get("AFKD_PASSWORD") ?? "unused"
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
fn a_top_conf_reads_bare_and_lone_chords_as_lists() {
    // The client's own reader shapes a leaf by the `keys` tree's type: a lone chord is a
    // list of one, and bare or wrapped chords the list their brackets make.
    let leaves = |keys: &str| {
        let read = top_read(&format!("color ansi\nkeys {{\n{keys}}}\n"), &[]).expect("reads clean");
        let Some(IrValue::Tree(keys)) = read.settings.get("keys").cloned() else {
            panic!("keys is a tree: {:?}", read.settings);
        };
        keys
    };
    let bare = leaves("  global { quit \"ctrl-q\" }\n  output {\n    focus_next \"w\",\n               \"→\"\n  }\n");
    let bracketed = leaves(
        "  global { quit [ \"ctrl-q\" ] }\n  output {\n    focus_next [ \"w\", \"→\" ]\n  }\n",
    );
    let leaf = |tree: &Settings, scope: &str, key: &str| match tree.get(scope) {
        Some(IrValue::Tree(scope)) => scope.get(key).cloned(),
        other => panic!("{scope} is a tree: {other:?}"),
    };
    for (scope, key, chords) in [
        ("global", "quit", &["ctrl-q"][..]),
        ("output", "focus_next", &["w", "→"]),
    ] {
        let list = IrValue::Value(Value::List(
            chords.iter().map(|c| Value::Str((*c).into())).collect(),
        ));
        assert_eq!(leaf(&bare, scope, key), Some(list.clone()), "{scope}.{key}");
        assert_eq!(leaf(&bracketed, scope, key), Some(list), "{scope}.{key}");
    }
}

#[test]
fn a_bad_color_is_set_aside_alone() {
    // Every way `color` can be wrong — a word outside the enum, a quoted word, an unset
    // variable, a second `color` — sets `color` aside and keeps the rest of the file, with
    // the first colour fault as the one line to print.
    for (color, headline) in [
        (
            "color neon",
            "top.afkd:3:7: error: color has no value \"neon\"",
        ),
        (
            "color \"truecolor\"",
            "top.afkd:3:7: error: truecolor is a bare word here",
        ),
        (
            "color env.get(\"AFKD_COLOR\")",
            "top.afkd:3:7: error: color takes a bare word",
        ),
        (
            "color ansi\ncolor truecolor",
            "top.afkd:4:1: error: setting \"color\" is set twice",
        ),
    ] {
        let src = format!(
            "endpoint \"h:1\"\npassword env.get(\"AFKD_PASSWORD\") ?? \"\"\n{color}\nkeys {{ global {{ quit [ \"ctrl-q\" ] }} }}\n"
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
        let rendered = fault.render(&SourceFile::new("top.afkd", src.as_str()));
        assert_eq!(rendered.lines().next(), Some(headline), "`{color}`");
    }
}

#[test]
fn top_reads_env_get_without_an_import() {
    // A settings file imports nothing, yet reads a variable: set, empty (a value, not
    // unset) and unset, which falls back. An empty password is an error of its own
    // (`top_password_rules`), so `endpoint` reads the empty one.
    let src = "endpoint env.get(\"AFKD_ENDPOINT\") ?? \"orion:8788\"\npassword env.get(\"AFKD_PASSWORD\") ?? \"REPLACE_ME\"\n";
    for (vars, endpoint, password) in [
        (
            &[("AFKD_PASSWORD", "s3cret — 日本 ✓")][..],
            "orion:8788",
            "s3cret — 日本 ✓",
        ),
        (&[("AFKD_ENDPOINT", "")][..], "", "REPLACE_ME"),
        (&[][..], "orion:8788", "REPLACE_ME"),
    ] {
        assert_eq!(top(src, vars), "", "{vars:?}");
        let read_back = top_read(src, vars).expect("reads clean");
        assert_eq!(
            read_back.settings.get("endpoint"),
            Some(&text(endpoint)),
            "{vars:?}"
        );
        assert_eq!(
            read_back.settings.get("password"),
            Some(&text(password)),
            "{vars:?}"
        );
    }
    // A read is a `string?`: a `string` key asks for its fallback.
    assert_text(
        &top(
            "password env.get(\"AFKD_PASSWORD\")\nendpoint env.get(\"AFKD_ENDPOINT\") ?? env.get(\"AFKD_HOST\") ?? 8788\ncolor env.get(3) ?? \"ansi\"\n",
            &[],
        ),
        r#"top.afkd:1:10: error: expected string, found string?
password env.get("AFKD_PASSWORD")
         ^^^^^^^^^^^^^^^^^^^^^^^^
  note: setting "password" takes a string
  hint: env.get("AFKD_PASSWORD") may be nil: give a fallback with env.get("AFKD_PASSWORD") ?? …
top.afkd:2:62: error: expected string, found int
endpoint env.get("AFKD_ENDPOINT") ?? env.get("AFKD_HOST") ?? 8788
                                                             ^^^^
  hint: the default of a variable is a string: write "…"
top.afkd:3:7: error: color takes a bare word
color env.get(3) ?? "ansi"
      ^^^^^^^^^^^^^^^^^^^^
  hint: write one of ansi, truecolor or auto
top.afkd:3:15: error: expected string, found int
color env.get(3) ?? "ansi"
              ^
  hint: write "3"
"#,
    );
}

/// `daemon.afkd` holding `prelude`, then a `daemon` block on a routable address whose
/// `password` is `password`, type-checked under the environment `vars`.
fn daemon_password(prelude: &str, password: &str, vars: &[(&str, &str)]) -> String {
    let src = format!(
        "import \"core:env\"\n{prelude}\ndaemon {{\n  listen   \"0.0.0.0:8788\"\n  password {password}\n}}\n"
    );
    let dir = config_dir(&[("daemon.afkd", &src)]);
    support::typecheck(dir.path(), &[], vars)
}

#[test]
fn daemon_password_rules() {
    // §17.1: a non-empty string gates the endpoint, and only `nil` written as the value
    // opens it. Nothing computed opens it, whatever the environment holds, and an empty
    // password is never one, however it is written.
    const SET: &[(&str, &str)] = &[("AFKD_PASSWORD", "s3cret ✓ 日本")];
    const EMPTY: &[(&str, &str)] = &[("AFKD_PASSWORD", "")];
    const UNSET: &[(&str, &str)] = &[];
    let clean = [
        ("", "\"none\"", UNSET),
        ("", "\"s3cret — 日本 ✓\"", UNSET),
        ("", "\"   \"", UNSET),
        ("", "env.get(\"AFKD_PASSWORD\")", SET),
        ("", "env.get(\"AFKD_PASSWORD\") ?? \"fallback ✓\"", UNSET),
        ("", "env.get(\"AFKD_PASSWORD\") ?? \"fallback ✓\"", SET),
        ("PW :: env.get(\"AFKD_PASSWORD\")\n", "PW", SET),
    ];
    for (prelude, password, vars) in clean {
        assert_text(&daemon_password(prelude, password, vars), "");
    }
    assert_text(
        &daemon_password("", "nil", UNSET),
        r#"daemon.afkd:5:12: warning: password nil binds the TCP endpoint unauthenticated
  password nil
           ^^^
  note: anyone who reaches the listen address controls afkd
  hint: restrict listen to a trusted address, or set a password
"#,
    );
    assert_text(
        &daemon_password("", "none", UNSET),
        r#"daemon.afkd:5:12: error: password takes a string or nil, not none
  password none
           ^^^^
  note: password nil binds the TCP endpoint unauthenticated, and a quoted "none" is a literal password
  hint: write nil
"#,
    );
    // Empty: written, through a constant, or a variable that is set but empty.
    assert_text(
        &daemon_password("", "\"\"", UNSET),
        r#"daemon.afkd:5:12: error: password is empty
  password ""
           ^^
  hint: set a non-empty password, or password nil to bind unauthenticated
"#,
    );
    assert_text(
        &daemon_password("PW :: \"\"\n", "PW", UNSET),
        r#"daemon.afkd:6:12: error: password is empty
  password PW
           ^^
  hint: set a non-empty password, or password nil to bind unauthenticated
"#,
    );
    assert_text(
        &daemon_password("", "env.get(\"AFKD_PASSWORD\") ?? \"s3cret ✓ 日本\"", EMPTY),
        r#"daemon.afkd:5:12: error: password is empty: AFKD_PASSWORD is set but empty
  password env.get("AFKD_PASSWORD") ?? "s3cret ✓ 日本"
           ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: set a non-empty password, or password nil to bind unauthenticated
"#,
    );
    // A `nil` written into the value is an error at it, set or unset, so no environment
    // can open the endpoint.
    for vars in [UNSET, EMPTY, SET] {
        assert_text(
            &daemon_password("", "(env.get(\"AFKD_PASSWORD\") ?? nil)", vars),
            r#"daemon.afkd:5:41: error: a computed password cannot be nil
  password (env.get("AFKD_PASSWORD") ?? nil)
                                        ^^^
  note: only password nil, written as the value, binds unauthenticated, so no environment variable can open the endpoint
  hint: fall back to a non-empty password, or write password nil to bind unauthenticated
"#,
        );
    }
    // `nil` at load: an unset variable is named, a constant's is not.
    assert_text(
        &daemon_password("", "env.get(\"AFKD_PASSWORD\")", UNSET),
        r#"daemon.afkd:5:12: error: password is nil: AFKD_PASSWORD is unset
  password env.get("AFKD_PASSWORD")
           ^^^^^^^^^^^^^^^^^^^^^^^^
  note: only password nil, written as the value, binds unauthenticated, so no environment variable can open the endpoint
  hint: set AFKD_PASSWORD, or write password nil to bind unauthenticated
"#,
    );
    assert_text(
        &daemon_password("PW :: env.get(\"AFKD_PASSWORD\")\n", "PW", UNSET),
        r#"daemon.afkd:6:12: error: password is nil at load
  password PW
           ^^
  note: only password nil, written as the value, binds unauthenticated, so no environment variable can open the endpoint
  hint: set a password, or write password nil to bind unauthenticated
"#,
    );
}

#[test]
fn top_password_rules() {
    // §17.2: the client has no unauthenticated login to ask for, and leaving `password`
    // out already means "prompt me", so `nil`, `none` and an empty password are each an
    // error whose hint is to leave it out.
    let refused = [
        (
            "nil",
            &[][..],
            "2:10: error: password takes a string, not nil",
        ),
        (
            "none",
            &[][..],
            "2:10: error: password takes a string, not none",
        ),
        ("\"\"", &[][..], "2:10: error: password is empty"),
        (
            "env.get(\"AFKD_PASSWORD\") ?? \"s3cret ✓ 日本\"",
            &[("AFKD_PASSWORD", "")][..],
            "2:10: error: password is empty: AFKD_PASSWORD is set but empty",
        ),
    ];
    for (password, vars, headline) in refused {
        let src = format!("endpoint \"orion:8788\"\npassword {password}\n");
        let rendered = top(&src, vars);
        assert_eq!(
            rendered.lines().next(),
            Some(format!("top.afkd:{headline}").as_str()),
            "password {password}"
        );
        assert!(
            rendered.ends_with("  hint: leave password out to be prompted for it\n"),
            "password {password}: {rendered}"
        );
        assert!(top_read(&src, vars).is_err(), "password {password}");
    }
    // A non-empty password reads back as itself; none at all is no `password` setting.
    for (password, vars, read) in [
        ("\"s3cret — 日本 ✓\"", &[][..], "s3cret — 日本 ✓"),
        (
            "env.get(\"AFKD_PASSWORD\") ?? \"fallback\"",
            &[("AFKD_PASSWORD", "s3cret ✓")][..],
            "s3cret ✓",
        ),
        ("\"none\"", &[][..], "none"),
    ] {
        let src = format!("endpoint \"orion:8788\"\npassword {password}\n");
        assert_eq!(top(&src, vars), "", "password {password}");
        let read_back = top_read(&src, vars).expect("reads clean");
        assert_eq!(read_back.settings.get("password"), Some(&text(read)));
    }
    let read_back = top_read("endpoint \"orion:8788\"\n", &[]).expect("reads clean");
    assert_eq!(read_back.settings.get("password"), None);
}

#[test]
fn top_env_name_is_now_env_get() {
    // `env.NAME` is an error in a settings file too, one per read whether the variable is
    // set or not, and nothing after it is reported again: not unset, not never nil.
    let src = "password env.AFKD_PASSWORD\nendpoint env.get(\"AFKD_HOST\") ?? env.AFKD_ENDPOINT ?? \"orion:8788\"\n";
    let expected = r#"top.afkd:1:10: error: env.AFKD_PASSWORD is now env.get("AFKD_PASSWORD")
password env.AFKD_PASSWORD
         ^^^^^^^^^^^^^^^^^
  hint: write env.get("AFKD_PASSWORD")
  note: env.get(name) reads a variable when it is evaluated, and is nil when it is unset
top.afkd:2:34: error: env.AFKD_ENDPOINT is now env.get("AFKD_ENDPOINT")
endpoint env.get("AFKD_HOST") ?? env.AFKD_ENDPOINT ?? "orion:8788"
                                 ^^^^^^^^^^^^^^^^^
  hint: write env.get("AFKD_ENDPOINT")
  note: env.get(name) reads a variable when it is evaluated, and is nil when it is unset
"#;
    for vars in [
        &[][..],
        &[
            ("AFKD_PASSWORD", "s3cret — 日本 ✓"),
            ("AFKD_ENDPOINT", "orion:8788"),
        ][..],
    ] {
        assert_text(&top(src, vars), expected);
        assert_eq!(
            top_read(src, vars).err().as_deref(),
            Some(expected),
            "{vars:?}"
        );
    }
}

#[test]
fn an_error_outside_color_drops_the_whole_file() {
    // A fault anywhere else is the whole file's, and every diagnostic comes back — the
    // colour fault beside it too, so nothing is hidden.
    assert_text(
        &top_read("endpoint 5\ncolor neon\n", &[]).expect_err("an endpoint fault"),
        r#"top.afkd:1:10: error: expected string, found int
endpoint 5
         ^
  note: setting "endpoint" takes a string
  hint: write "5"
top.afkd:2:7: error: color has no value "neon"
color neon
      ^^^^
  hint: write one of its words, such as color ansi
  note: color takes ansi, truecolor or auto
"#,
    );
    assert!(top_read("endpoint \"h:1\"\ncolor truecolor\nkeys {\n", &[]).is_err());
    assert!(top_read("password env.get(\"AFKD_PASSWORD\")\ncolor ansi\n", &[]).is_err());
}

#[test]
fn a_setting_reads_the_same_in_a_definition_and_a_settings_file() {
    // `password` is a key of both the `daemon` block and `top.afkd`, checked by the
    // one shared rule, so a wrong value reads the same on both surfaces.
    let dir = config_dir(&[(
        "daemon.afkd",
        "\n\ndaemon {\nlisten \"127.0.0.1:8788\"\npassword 8788\n}\n",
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
fn an_empty_variable_in_a_setting_is_checked_as_the_empty_string() {
    // An empty variable is a value, not unset: the setting's own checks see "".
    let dir = config_dir(&[(
        "daemon.afkd",
        "import \"core\"; import \"core:env\"; import \"core:webhook\"\nhook :: service(webhook) {\n  secret env.get(\"HOOK_SECRET\") ?? \"unset\"\n  on_run(run: core.Run, request: webhook.Request) {\n    $ make\n  }\n}\n",
    )]);
    assert_typecheck(
        dir.path(),
        &[],
        &[("HOOK_SECRET", "")],
        r#"daemon.afkd:3:10: warning: webhook secret is shorter than 32 characters
  secret env.get("HOOK_SECRET") ?? "unset"
         ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  note: the secret is the only credential the trigger has
"#,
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
            "apps/services.afkd",
            r##"import "core"

import "@test/legacy"

inbox :: service(legacy) {
  on_run(run: core.Run) {
    $ make
  }
}
"##,
        ),
        (
            "apps/agents.afkd",
            "\nimport \"@test/legacy\"\nimport \"@test/kanban\"\n\nreviewer :: agent(legacy.fast)\n",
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
        r##"apps/agents.afkd:2:1: error: plugin "@test/legacy" has no proto 2 manifest
import "@test/legacy"
^^^^^^^^^^^^^^^^^^^^^
  note: a v2 config reads a plugin's kinds and actions from its proto 2 manifest
  hint: `afkd update @test/legacy` once its author ships one
apps/services.afkd:3:1: error: plugin "@test/legacy" has no proto 2 manifest
import "@test/legacy"
^^^^^^^^^^^^^^^^^^^^^
  note: a v2 config reads a plugin's kinds and actions from its proto 2 manifest
  hint: `afkd update @test/legacy` once its author ships one
"##,
    );
}

#[test]
fn a_lone_value_of_a_list_key_is_one_item_judged_as_one() {
    // §4.3: a list key takes one item alone, and a constant list as itself. The item is
    // judged as a written item is, and the program's rules over a list (skills, monthly
    // days, a sandbox's binds) read it too.
    let dir = config_dir(&[
        MAIN,
        (
            "apps/lists.afkd",
            r##"import "core"; import "core:fswatch"; import "core:monthly"; import "vendor:claude"

DOC_PATHS :: [ "docs", "日本/設計 ノート" ]
EVENTS    :: [ "create" ]

jail :: sandbox {
  read_write "/srv/api"
  read_only  run.scratch_dir
}

loose :: sandbox {
  read_only "./相対"
}

coder :: agent(claude) {
  skills "missing-日本"
  tools  "Bash"
}

docs :: service(fswatch) {
  paths  DOC_PATHS
  events modify
  match  "**/*.md"
  on_run(run: core.Run, changes: list[string]) {
    $ make docs
  }
}

home :: service(fswatch) {
  paths  "~/src/日本"
  events "modify"
  on_run(run: core.Run, changes: list[string]) {
    $ make
  }
}

typo :: service(fswatch) {
  paths  "src"
  events modfy
  ignore EVENTS
  on_run(run: core.Run, changes: list[string]) {
    $ make
  }
}

words :: service(fswatch) {
  paths  "src"
  events EVENTS
  on_run(run: core.Run, changes: list[string]) {
    $ make
  }
}

month_end :: service(monthly) {
  day      31
  at       "02:00"
  work_dir "/srv/api/sub"
  sandbox  jail
  on_run(run: core.Run) {
    $ make
  }
}

late :: service(monthly) {
  day 32
  at  5
  on_run(run: core.Run) {
    $ make
  }
}

last :: service(monthly) {
  day last
  at  "03:00"
  on_run(run: core.Run) {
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
        r##"apps/lists.afkd:8:14: warning: the run's scratch dir is bound automatically
  read_only  run.scratch_dir
             ^^^^^^^^^^^^^^^
  hint: remove it: every sandbox binds the run's scratch dir read-write
apps/lists.afkd:12:13: error: read_only takes an absolute path, not "./相対"
  read_only "./相対"
            ^^^^^^^^
  hint: start it with /; a relative path, "." included, is an error here
apps/lists.afkd:16:10: warning: skill "missing-日本" is not bundled or provided by an installed plugin
  skills "missing-日本"
         ^^^^^^^^^^^^^^
  note: afkd doctor also looks in <work_dir>/.afkd/skills/ and the config directory's skills/
apps/lists.afkd:30:10: error: a path in paths cannot start with ~
  paths  "~/src/日本"
         ^^^^^^^^^^^^
  hint: write "#{HOME}/…", with HOME :: env.get("HOME") ?? "/root"
apps/lists.afkd:31:10: error: modify is a bare word here
  events "modify"
         ^^^^^^^^
  hint: write modify, without quotes
apps/lists.afkd:39:10: error: events has no value "modfy"
  events modfy
         ^^^^^
  hint: did you mean "modify"?
  note: events takes create, modify or delete
apps/lists.afkd:48:10: error: events takes a bare word
  events EVENTS
         ^^^^^^
  hint: write one of create, modify or delete
apps/lists.afkd:55:12: warning: day 31 never runs in a month shorter than 31 days
  day      31
           ^^
  note: such a month is skipped, not shifted to its last day
  hint: use last or a last_<weekday> token for the end of every month
apps/lists.afkd:65:7: error: day must be 1 to 31 or last, first_mon, first_tue, first_wed, first_thu, first_fri, first_sat, first_sun, first_weekday, second_mon, second_tue, second_wed, …, not 32
  day 32
      ^^
apps/lists.afkd:66:7: error: expected list[string], found int
  at  5
      ^
  note: setting "at" takes a list[string]
"##,
    );
}
