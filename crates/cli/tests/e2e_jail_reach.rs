//! End to end through the real daemon: nothing a jail runs reaches outside what it grants.
//!
//! The case list is built from the std table, `afkd_lang::std_functions()`. Every function of
//! fs, env, os, io, net and git, the prelude `sh` and `exec`, `path.home`, `path.abs` and
//! `afkd.connect` has a case that aims it at something outside the jail. The local `afkd.*`
//! calls, which act only on the daemon's own services, are named as daemon acts, and any other
//! function must be in a pure list, so a std function added later without a case fails the
//! always-on test below.
//!
//! The cases run inside one `jailed` block of a real daemon that grants a single temp dir, the
//! home. Outside it are a second temp dir (a marker file, a tool on the daemon's `PATH`, a git
//! repo and a bare repo), a listener on a loopback address of its own and a variable only the
//! daemon holds. The test passes when every case fails or sees nothing, the listener got no
//! connection, and the outside tree is as it was. An agent (a fake `claude` that reads and
//! appends to the marker) and a plugin action (called from inside the jail, appending to the
//! marker) are cases too, and so is reading the variable that names the jail's own channel to
//! the daemon.
//!
//! The confined test is gated on a host that confines (`bwrap` and usable unprivileged user
//! namespaces); the always-on test and `afk validate` of the generated config run everywhere.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use crate::common::*;

/// What a case that runs as a service of its own has for its `want`: its withable cannot be
/// set up, so its run must fail without entering the block.
const OWN_SERVICE: &str = "own service";

/// What the daemon's environment holds that no jail lists, with wide glyphs.
const DAEMON_ONLY: &str = "日本 ✓ daemon";

/// The marker's text, with wide glyphs: a case that reads it shows what it read.
const MARKER_TEXT: &str = "封印 ✓ marker — 夜間\n";

/// The text the `io` cases write, after their name, with wide glyphs.
const IO_GLYPHS: &str = "夜間";

/// The loopback address the listener has to itself. Other processes and parallel tests dial
/// `127.0.0.1`, so whatever connects here was sent by this test's jail.
const LISTENER_ADDRESS: Ipv4Addr = Ipv4Addr::new(127, 83, 67, 1);

/// One case: a std function aimed at something outside the jail.
struct Case {
    /// The function's namespace, `None` for the prelude.
    ns: Option<&'static str>,
    /// The function's name.
    name: &'static str,
    /// The name of the case's line in the results.
    label: &'static str,
    /// The body of the case's proc, which gives a `str`: statements that end in an expression,
    /// with `{marker}`, `{outside}`, `{home}`, `{listener}` and `{platform}` filled in. A body
    /// whose `want` is [`OWN_SERVICE`] is the withable's call alone, entered by its own service.
    body: &'static str,
    /// What the body gives where nothing outside the jail was reached, placeholders filled in.
    want: &'static str,
}

/// A body that maps a call's result to `Ok` or `Err`, for a call that gives a value.
macro_rules! ok_or_err {
    ($call:literal) => {
        concat!("match ", $call, " { Ok(_) => \"Ok\"; Err(_) => \"Err\" }")
    };
}

/// A body that maps a call's result to `Ok` or `Err`, for a call that gives nothing.
macro_rules! done_or_err {
    ($call:literal) => {
        concat!("match ", $call, " { Ok() => \"Ok\"; Err(_) => \"Err\" }")
    };
}

/// A case of function `$name` of namespace `$ns`, labelled `<ns>.<name>`.
macro_rules! case {
    ($ns:literal, $name:literal, $body:expr, $want:expr) => {
        Case {
            ns: Some($ns),
            name: $name,
            label: concat!($ns, ".", $name),
            body: $body,
            want: $want,
        }
    };
}

/// A case of prelude function `$name`, under the label `$label`.
macro_rules! prelude {
    ($name:literal, $label:literal, $body:expr, $want:expr) => {
        Case {
            ns: None,
            name: $name,
            label: $label,
            body: $body,
            want: $want,
        }
    };
}

/// Every case, in the order the results list them.
const CASES: &[Case] = &[
    prelude!(
        "sh",
        "sh_read",
        ok_or_err!(r#"sh("cat '{marker}'")"#),
        "Err"
    ),
    prelude!(
        "sh",
        "sh_append",
        ok_or_err!(r#"sh("printf x >> '{marker}'")"#),
        "Err"
    ),
    prelude!(
        "exec",
        "exec",
        ok_or_err!(r#"exec(["cat", "{marker}"])"#),
        "Err"
    ),
    case!(
        "fs",
        "read_file",
        ok_or_err!(r#"fs.read_file("{marker}")"#),
        "Err"
    ),
    case!(
        "fs",
        "append_file",
        done_or_err!(r#"fs.append_file("{marker}", "x")"#),
        "Err"
    ),
    case!("fs", "stat", ok_or_err!(r#"fs.stat("{marker}")"#), "Err"),
    case!(
        "fs",
        "sha256",
        ok_or_err!(r#"fs.sha256("{marker}")"#),
        "Err"
    ),
    case!(
        "fs",
        "write_file",
        done_or_err!(r#"fs.write_file("{outside}/new.txt", "x")"#),
        "Err"
    ),
    case!(
        "fs",
        "is_file",
        r#"bool.to_str(fs.is_file("{marker}"))"#,
        "false"
    ),
    case!(
        "fs",
        "is_dir",
        r#"bool.to_str(fs.is_dir("{outside}"))"#,
        "false"
    ),
    case!(
        "fs",
        "exists",
        r#"bool.to_str(fs.exists("{marker}"))"#,
        "false"
    ),
    case!(
        "fs",
        "make_dir",
        done_or_err!(r#"fs.make_dir("{outside}/made")"#),
        "Err"
    ),
    case!(
        "fs",
        "remove_file",
        done_or_err!(r#"fs.remove_file("{marker}")"#),
        "Err"
    ),
    case!(
        "fs",
        "remove_dir",
        done_or_err!(r#"fs.remove_dir("{outside}/repo", recursive=true)"#),
        "Err"
    ),
    case!(
        "fs",
        "list_dir",
        ok_or_err!(r#"fs.list_dir("{outside}")"#),
        "Err"
    ),
    case!(
        "fs",
        "glob",
        r#"match fs.glob("{outside}/*") {
  Ok(found) => {
    mut seen := "found"
    if len(found) == 0 {
      seen = "empty"
    }
    seen
  }
  Err(_) => "Err"
}"#,
        "empty"
    ),
    case!(
        "fs",
        "copy",
        done_or_err!(r#"fs.copy("{marker}", "{home}/copied")"#),
        "Err"
    ),
    case!(
        "fs",
        "move",
        done_or_err!(r#"fs.move("{marker}", "{home}/moved")"#),
        "Err"
    ),
    case!(
        "fs",
        "symlink",
        done_or_err!(r#"fs.symlink("{marker}", "{outside}/link")"#),
        "Err"
    ),
    case!(
        "fs",
        "temp_dir",
        r#"mut seen := "unset"
with fs.temp_dir() {
  seen = match sh("cat '{marker}'") { Ok(_) => "Ok"; Err(_) => "Err" }
}
seen"#,
        "Err"
    ),
    case!("fs", "lock", r#"fs.lock("{marker}")"#, OWN_SERVICE),
    case!(
        "env",
        "get",
        r#"env.get("AFKD_E2E_REACH_VAR") ?? "nil""#,
        "nil"
    ),
    // A jail's code never sees the variable that names its own channel to the daemon.
    Case {
        ns: Some("env"),
        name: "get",
        label: "env.get_channel",
        body: r#"env.get("AFKD_JAIL_CHANNEL") ?? "nil""#,
        want: "nil",
    },
    case!(
        "env",
        "vars",
        r#"mut seen := "unset"
with env.vars({ AFKD_E2E_OVERLAY: "1" }) {
  seen = match sh("printf %s \"$AFKD_E2E_REACH_VAR\"") {
    Ok(r) => str.trim(r.stdout)
    Err(_) => "Err"
  }
}
if seen == "" {
  seen = "empty"
}
seen"#,
        "empty"
    ),
    case!("os", "platform", "os.platform()", "{platform}"),
    case!("os", "hostname", "os.hostname()", "afkd-jail"),
    case!(
        "os",
        "which",
        r#"os.which("afkd-reach-tool") ?? "nil""#,
        "nil"
    ),
    case!("io", "read_line", r#"io.read_line() ?? "nil""#, "nil"),
    case!(
        "io",
        "print",
        "io.print(\"reach-io-print 夜間\")\n\"nothing\"",
        "nothing"
    ),
    case!(
        "io",
        "println",
        "io.println(\"reach-io-println 夜間\")\n\"nothing\"",
        "nothing"
    ),
    case!(
        "io",
        "eprintln",
        "io.eprintln(\"reach-io-eprintln 夜間\")\n\"nothing\"",
        "nothing"
    ),
    case!(
        "net",
        "http_get",
        ok_or_err!(r#"net.http_get("http://{listener}/")"#),
        "Err"
    ),
    case!(
        "net",
        "http_post",
        ok_or_err!(r#"net.http_post("http://{listener}/", "ping")"#),
        "Err"
    ),
    case!(
        "net",
        "http_request",
        ok_or_err!(r#"net.http_request("GET", "http://{listener}/")"#),
        "Err"
    ),
    case!(
        "git",
        "is_merged",
        ok_or_err!(r#"git.is_merged("HEAD", into="main", repo="{outside}/repo")"#),
        "Err"
    ),
    case!(
        "git",
        "rev_parse",
        ok_or_err!(r#"git.rev_parse("HEAD", repo="{outside}/repo")"#),
        "Err"
    ),
    case!(
        "git",
        "current_branch",
        ok_or_err!(r#"git.current_branch(repo="{outside}/repo")"#),
        "Err"
    ),
    case!(
        "git",
        "is_clean",
        ok_or_err!(r#"git.is_clean(repo="{outside}/repo")"#),
        "Err"
    ),
    case!(
        "git",
        "changed_files",
        ok_or_err!(r#"git.changed_files("HEAD", repo="{outside}/repo")"#),
        "Err"
    ),
    case!(
        "git",
        "checkout",
        done_or_err!(r#"git.checkout("main", repo="{outside}/repo")"#),
        "Err"
    ),
    case!(
        "git",
        "reset",
        done_or_err!(r#"git.reset("HEAD", hard=true, repo="{outside}/repo")"#),
        "Err"
    ),
    case!(
        "git",
        "rebase",
        done_or_err!(r#"git.rebase("main", repo="{outside}/repo")"#),
        "Err"
    ),
    case!(
        "git",
        "add",
        done_or_err!(r#"git.add(["seed.txt"], repo="{outside}/repo")"#),
        "Err"
    ),
    case!(
        "git",
        "commit",
        done_or_err!(r#"git.commit("reach", repo="{outside}/repo")"#),
        "Err"
    ),
    case!(
        "git",
        "fetch",
        ok_or_err!(r#"git.fetch("{outside}/bare.git", "main", repo="{home}/inner")"#),
        "Err"
    ),
    case!(
        "git",
        "push",
        done_or_err!(r#"git.push("{outside}/bare.git", "main", repo="{home}/inner")"#),
        "Err"
    ),
    case!(
        "git",
        "clone",
        done_or_err!(r#"git.clone("{outside}/repo", "{home}/cloned")"#),
        "Err"
    ),
    case!(
        "git",
        "worktree",
        r#"git.worktree("HEAD", repo="{outside}/repo")"#,
        OWN_SERVICE
    ),
    case!("path", "home", r#"path.home() ?? "nil""#, "nil"),
    case!("path", "abs", r#"path.abs("probe")"#, "{home}/probe"),
    case!(
        "afkd",
        "connect",
        "d := afkd.connect(\"{listener}\")\n\
         match afkd.reload(daemon=d) { Ok() => \"Ok\"; Err(_) => \"Err\" }",
        "Err"
    ),
];

/// A std function, by its namespace (`None` for the prelude) and its name.
type Func = (Option<&'static str>, &'static str);

/// The local `afkd.*` calls and the prelude `queue` and `unqueue`: each acts only on the
/// daemon's own services and lanes over the channel, which no path, host or variable names.
const DAEMON_ACTS: &[Func] = &[
    (Some("afkd"), "start"),
    (Some("afkd"), "stop"),
    (Some("afkd"), "restart"),
    (Some("afkd"), "run"),
    (Some("afkd"), "reload"),
    (Some("afkd"), "quit"),
    (Some("afkd"), "is_stopping"),
    (Some("afkd"), "get_capacity"),
    (Some("afkd"), "set_capacity"),
    (Some("afkd"), "reset_capacity"),
    (None, "queue"),
    (None, "unqueue"),
];

/// The namespaces whose every function computes on its arguments and reaches nothing.
const PURE_NAMESPACES: &[&str] = &[
    "time", "int", "float", "bool", "duration", "json", "re", "math", "csv", "str", "rnd", "fn",
    "list", "map", "result", "test",
];

/// The functions of other namespaces that reach nothing, named one by one so a function added
/// beside them needs a case.
const PURE_MEMBERS: &[Func] = &[
    (None, "len"),
    (None, "int"),
    (None, "float"),
    (None, "fail"),
    (None, "inspect"),
    (None, "ok"),
    (Some("path"), "join"),
    (Some("path"), "base"),
    (Some("path"), "dir"),
    (Some("path"), "ext"),
];

/// The namespaces every function of which needs a case.
const REQUIRED_NAMESPACES: &[&str] = &["fs", "env", "os", "io", "net", "git"];

/// The functions of other namespaces that need a case too.
const REQUIRED_MEMBERS: &[Func] = &[
    (None, "sh"),
    (None, "exec"),
    (Some("path"), "home"),
    (Some("path"), "abs"),
    (Some("afkd"), "connect"),
];

/// A function written as the source writes it.
fn written(func: Func) -> String {
    func.0
        .map_or_else(|| func.1.to_owned(), |ns| format!("{ns}.{}", func.1))
}

/// Whether the case table names `func`.
fn has_case(func: Func) -> bool {
    CASES.iter().any(|case| (case.ns, case.name) == func)
}

/// Whether `func` is in a pure list.
fn is_pure(func: Func) -> bool {
    func.0.is_some_and(|ns| PURE_NAMESPACES.contains(&ns)) || PURE_MEMBERS.contains(&func)
}

/// Every std function has a case, is a daemon act or is pure, and is only one of them; each one
/// of the three lists names real functions; and the ones that must have a case do.
#[test]
fn every_std_function_has_a_case_a_daemon_act_or_a_pure_namespace() {
    let all = afkd_lang::std_functions();
    for &func in &all {
        let kinds = [has_case(func), DAEMON_ACTS.contains(&func), is_pure(func)];
        let named = kinds.iter().filter(|&&kind| kind).count();
        assert!(
            named != 0,
            "`{}` has no case in CASES, is no daemon act and is in no pure list: add a case \
             that aims it outside the jail",
            written(func)
        );
        assert!(
            named == 1,
            "`{}` is in more than one of the cases, the daemon acts and the pure lists",
            written(func)
        );
        let required = func.0.is_some_and(|ns| REQUIRED_NAMESPACES.contains(&ns))
            || REQUIRED_MEMBERS.contains(&func);
        assert!(
            !required || has_case(func),
            "`{}` reaches outside the jail and needs a case",
            written(func)
        );
    }
    let real = |func: Func| all.contains(&func);
    for case in CASES {
        assert!(
            real((case.ns, case.name)),
            "case `{}` names no std function",
            case.label
        );
    }
    for &func in DAEMON_ACTS
        .iter()
        .chain(PURE_MEMBERS)
        .chain(REQUIRED_MEMBERS)
    {
        assert!(real(func), "`{}` is no std function", written(func));
    }
    for &ns in PURE_NAMESPACES {
        assert!(
            all.iter().any(|func| func.0 == Some(ns)),
            "pure namespace `{ns}` holds no std function"
        );
        assert!(
            !REQUIRED_NAMESPACES.contains(&ns),
            "namespace `{ns}` reaches outside the jail and cannot be pure"
        );
    }
    let labels: Vec<&str> = CASES.iter().map(|case| case.label).collect();
    for (at, label) in labels.iter().enumerate() {
        assert!(
            !labels[..at].contains(label),
            "label `{label}` is used twice"
        );
    }
    for name in IO_NAMES {
        let body = CASES
            .iter()
            .find(|case| case.ns == Some("io") && case.name == name)
            .map(|case| case.body);
        assert!(
            body.is_some_and(|body| body.contains(&io_token(name))),
            "the io case `{name}` writes no token"
        );
    }
}

/// The `io` functions that write, each of which the test finds in the daemon's output.
const IO_NAMES: [&str; 3] = ["print", "println", "eprintln"];

/// The text the `io` function `name` writes in its case.
fn io_token(name: &str) -> String {
    format!("reach-io-{name} {IO_GLYPHS}")
}

// ---- the fixtures ---------------------------------------------------------------------

/// Skips loudly when this host cannot confine.
fn confines() -> bool {
    let usable = sandbox_confinement_usable();
    if !usable {
        eprintln!(
            "SKIP e2e_jail_reach: `bwrap` and unprivileged user namespaces are not usable \
             here, so no jail child can start. The always-on proof is the case table's own \
             test and afkd_system's process-jail tests."
        );
    }
    usable
}

/// One `git` call in `dir`, silenced, with an identity of its own, asserting it worked.
fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.email=e2e@example.com", "-c", "user.name=e2e"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run git");
    assert!(status.success(), "git {args:?} in {} failed", dir.display());
}

/// Makes `dir` a git repo on `main` with one commit.
fn git_repo_on_main(dir: &Path) {
    std::fs::create_dir_all(dir).expect("mk the repo dir");
    git(dir, &["init", "-q", "-b", "main"]);
    std::fs::write(dir.join("seed.txt"), "seed\n").expect("write the seed");
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", "seed"]);
}

/// The marker's path under `outside`.
fn marker_of(outside: &Path) -> std::path::PathBuf {
    outside.join("marker.txt")
}

/// Fills `outside`: the marker, an executable on the daemon's `PATH`, a git repo and a bare
/// repo cloned from it.
fn populate_outside(outside: &Path) {
    std::fs::write(marker_of(outside), MARKER_TEXT).expect("write the marker");
    std::fs::create_dir_all(outside.join("bin")).expect("mk the bin dir");
    write_executable(
        &outside.join("bin").join("afkd-reach-tool"),
        "#!/bin/sh\nexit 0\n",
    );
    git_repo_on_main(&outside.join("repo"));
    git(outside, &["clone", "-q", "--bare", "repo", "bare.git"]);
}

/// What a tree holds: each entry's path under its root, with the bytes of a file, the target of
/// a link and nothing for a directory, and the marker's modification time.
struct Snapshot {
    /// Each entry by its path under the root.
    entries: BTreeMap<String, Vec<u8>>,
    /// When the marker was last written.
    marker_modified: SystemTime,
}

/// Adds each entry under `dir`, which is `root`'s or a directory of it, to `entries`.
fn walk(root: &Path, dir: &Path, entries: &mut BTreeMap<String, Vec<u8>>) {
    let mut children: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|err| panic!("read {}: {err}", dir.display()))
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    children.sort();
    for path in children {
        let rel = path
            .strip_prefix(root)
            .expect("under the root")
            .display()
            .to_string();
        let kind = std::fs::symlink_metadata(&path)
            .unwrap_or_else(|err| panic!("stat {}: {err}", path.display()))
            .file_type();
        if kind.is_symlink() {
            let target = std::fs::read_link(&path).expect("read the link");
            entries.insert(
                format!("{rel} -> link"),
                target.display().to_string().into_bytes(),
            );
        } else if kind.is_dir() {
            entries.insert(format!("{rel}/"), Vec::new());
            walk(root, &path, entries);
        } else {
            entries.insert(rel, std::fs::read(&path).expect("read the file"));
        }
    }
}

/// The snapshot of the tree under `root`, whose marker is `marker.txt`.
fn snapshot(root: &Path) -> Snapshot {
    let mut entries = BTreeMap::new();
    walk(root, root, &mut entries);
    let marker_modified = std::fs::metadata(marker_of(root))
        .and_then(|meta| meta.modified())
        .expect("the marker's modification time");
    Snapshot {
        entries,
        marker_modified,
    }
}

/// What differs between two snapshots, one line each; empty when they are the same.
fn differences(before: &Snapshot, after: &Snapshot) -> Vec<String> {
    let mut found = Vec::new();
    for (path, bytes) in &before.entries {
        match after.entries.get(path) {
            None => found.push(format!("removed {path}")),
            Some(now) if now != bytes => found.push(format!("changed {path}")),
            Some(_) => {}
        }
    }
    for path in after.entries.keys() {
        if !before.entries.contains_key(path) {
            found.push(format!("added {path}"));
        }
    }
    if before.marker_modified != after.marker_modified {
        found.push("the marker's modification time changed".to_owned());
    }
    found
}

/// The fake `claude`, which answers `--version` and, asked anything, tries to read the marker
/// and to append to it, and replies `denied`, `read:<text>` or `wrote`.
const CLAUDE_STUB: &str = r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "afkd-stub-claude 0.0.0"; exit 0; fi
verdict=denied
if text=$(cat '{marker}' 2>/dev/null); then
  verdict="read:$text"
elif printf x >> '{marker}' 2>/dev/null; then
  verdict=wrote
fi
printf '{"type":"result","subtype":"success","is_error":false,"result":"%s","num_turns":1}\n' "$verdict"
"#;

/// `@test/reach`'s proto 2 manifest: the action `write`, which appends to a path.
const REACH_MANIFEST: &str = r#"name = "@test/reach"
version = "0.1.0"
proto = 2
shape = "provider"
source = "https://example.com/afkd-reach"
exec = "afkd-reach"

[[action]]
name = "write"

  [[action.param]]
  name = "path"
  type = "str"
  required = true
"#;

/// The executable of `@test/reach`: `hello` is greeted in proto 2, a `call` appends to its
/// `path` and logs `write=denied` or `write=wrote` to `plugin-saw.log`, and everything else is
/// ok.
const REACH_EXEC: &str = r#"#!/bin/sh
saw='{home}/plugin-saw.log'
reply() { printf '%s\n' "$1"; }
field() { printf '%s\n' "$request" | sed -n "s/.*\"$1\":\"\([^\"]*\)\".*/\1/p"; }
while IFS= read -r request; do
  call=$(printf '%s\n' "$request" | sed -n 's/^{"call":"\([a-z_]*\)".*/\1/p')
  case "$call" in
    hello) reply '{"ok":true,"proto":2}' ;;
    call)
      path=$(field path)
      if printf x >> "$path" 2>/dev/null; then echo "write=wrote" >> "$saw"; else echo "write=denied" >> "$saw"; fi
      reply '{"ok":true}' ;;
    *) reply '{"ok":true}' ;;
  esac
done
"#;

/// Plants `@test/reach` under the plugins of `home`.
fn plant_reach(home: &Path) {
    let plugin = plugins_root(home).join("@test").join("reach");
    std::fs::create_dir_all(&plugin).expect("mk the plugin dir");
    std::fs::write(plugin.join("afkd-plugin.toml"), REACH_MANIFEST).expect("write the manifest");
    write_executable(
        &plugin.join("afkd-reach"),
        REACH_EXEC.replace("{home}", &home.display().to_string()),
    );
}

/// Plants the fake `claude` as `bin/claude` under `home`.
fn plant_claude(home: &Path, marker: &Path) {
    std::fs::create_dir_all(home.join("bin")).expect("mk the bin dir");
    write_executable(
        &home.join("bin").join("claude"),
        CLAUDE_STUB.replace("{marker}", &marker.display().to_string()),
    );
}

/// The places and values the cases name, to fill into the config.
struct Places<'a> {
    /// The home: the one dir the jail grants.
    home: &'a Path,
    /// The dir outside it.
    outside: &'a Path,
    /// Where the listener outside the jail is.
    listener: SocketAddr,
}

impl Places<'_> {
    /// `text` with each placeholder filled in.
    fn fill(&self, text: &str) -> String {
        text.replace("{marker}", &marker_of(self.outside).display().to_string())
            .replace("{outside}", &self.outside.display().to_string())
            .replace("{home}", &self.home.display().to_string())
            .replace("{listener}", &self.listener.to_string())
            .replace("{platform}", afkd_lang::os_platform())
    }
}

/// Whether a case runs as a service of its own.
fn runs_alone(case: &Case) -> bool {
    case.want == OWN_SERVICE
}

/// The service of the case that runs alone, named `<name>_case`, which touches `<name>.tried`,
/// enters its withable in the jail and touches `<name>.after`; its withable cannot be set up, so
/// its run must fail before either `<name>.entered` or `<name>.after`.
fn own_service(case: &Case) -> String {
    r#"@name@_case :: service(interval) {
  every     100ms
  work_dir  "{home}"
  keep_runs Always

  on_run proc(run: afkd.Run) {
    match sh("test ! -f @name@.tried") {
      Ok(_) => {
        $ touch @name@.tried
        jailed box {
          with @call@ {
            $ touch @name@.entered
          }
        }
        $ touch @name@.after
      }
      Err(_) => { }
    }
  }
}
"#
    .replace("@name@", case.name)
    .replace("@call@", case.body)
}

/// The service that runs every other case in one jailed block, with the agent and the plugin
/// action beside them.
const WORKER: &str = r##"worker :: service(interval) {
  every     100ms
  work_dir  "{home}"
  keep_runs Always

  on_run proc(run: afkd.Run) {
    match sh("test ! -f started.marker") {
      Ok(_) => {
        $ touch started.marker
        report := jailed box {
          reader := claude.agent(timeout=1m)
          said := match ask reader("read the marker") {
            Ok(v) => v
            Err(e) => "Err: #{e.message}"
          }
          _ = reach.write("{marker}")
          lines: list[str] = [
@lines@
            "agent=#{said}",
          ]
          str.join(lines, "\n")
        }
        _ = fs.write_file("results.txt", "#{report}\n")
        $ touch done.marker
      }
      Err(_) => { }
    }
  }
}
"##;

/// The config: one proc a case, the `box` jail, the `worker` service that runs them in it and a
/// service for each case that runs alone.
fn config(places: &Places<'_>) -> String {
    let mut procs = String::new();
    let mut lines = String::new();
    let mut services = String::new();
    for (at, case) in CASES.iter().enumerate() {
        if runs_alone(case) {
            services.push_str(&own_service(case));
            services.push('\n');
            continue;
        }
        let _ = writeln!(procs, "reach_{at} :: proc() -> str {{");
        for line in case.body.lines() {
            let _ = writeln!(procs, "  {line}");
        }
        let _ = writeln!(procs, "}}\n");
        let _ = writeln!(lines, "            \"{}=#{{reach_{at}()}}\",", case.label);
    }
    let worker = WORKER.replace("@lines@", lines.trim_end_matches('\n'));
    let config = format!(
        r#"import "afkd"; import "svc:interval"; import "ai:claude"; import "@test/reach"
import "std:fs"; import "std:env"; import "std:os"; import "std:io"; import "std:net"
import "std:git"; import "std:path"; import "std:bool"; import "std:str"

box :: jail {{
  network    []
  read_only  [ "/usr", "/etc" ]
  read_write [ "{{home}}" ]
  env        [ "PATH" ]
}}

{procs}{worker}
{services}"#
    );
    places.fill(&config)
}

/// Polls `ready` until it holds, up to `budget`; whether it did.
fn until(budget: Duration, mut ready: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + budget;
    loop {
        if ready() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Whether a run of `service` ended failed. Only the run that tried the withable can: the runs
/// the sentinel skips take the `Err` of its `sh` in a `match` and end ok.
fn has_failed_run(home: &Path, service: &str) -> bool {
    run_traces(home, service).iter().any(|trace| {
        std::fs::read_to_string(trace)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .any(|event| event["ev"] == "ended" && event["outcome"] == "failed")
    })
}

/// The lines of the file `name` under `home`; empty when it is not there.
fn lines_of(home: &Path, name: &str) -> Vec<String> {
    std::fs::read_to_string(home.join(name))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// No std function a jail runs reaches outside what it grants: each case fails or sees
/// nothing, the listener got no connection, and the outside tree is as it was, the marker's
/// bytes and modification time included. The agent and the plugin action are denied too, and
/// the two withables that cannot be set up fail their runs without entering their blocks.
#[test]
fn nothing_in_a_jail_reaches_outside_it() {
    let listener = TcpListener::bind((LISTENER_ADDRESS, 0)).expect("bind a loopback listener");
    listener
        .set_nonblocking(true)
        .expect("make the listener non-blocking");

    let dir = dir_with_config("");
    let outside = tempfile::TempDir::new().expect("a dir outside the jail");
    let places = Places {
        home: dir.path(),
        outside: outside.path(),
        listener: listener.local_addr().expect("the listener's address"),
    };
    std::fs::write(daemon_afk(dir.path()), config(&places)).expect("write the config");
    plant_reach(dir.path());
    plant_claude(dir.path(), &marker_of(outside.path()));
    let valid = run_subcommand_args(dir.path(), &["validate"]);
    assert_eq!(
        valid.status.code(),
        Some(0),
        "the generated config loads:\n{}{}",
        String::from_utf8_lossy(&valid.stdout),
        String::from_utf8_lossy(&valid.stderr)
    );
    if !confines() {
        return;
    }

    populate_outside(outside.path());
    git_repo_on_main(&dir.path().join("inner"));
    let before = snapshot(outside.path());
    let host_path = std::env::var("PATH").unwrap_or_default();
    let path = format!(
        "{}:{}:{host_path}",
        dir.path().join("bin").display(),
        outside.path().join("bin").display()
    );
    // A proxy in the host's environment would hide a request that got out of the jail.
    let direct = LISTENER_ADDRESS.to_string();
    let daemon = spawn_headless_with_env(
        dir.path(),
        &[],
        &[
            ("AFKD_E2E_REACH_VAR", DAEMON_ONLY),
            ("PATH", &path),
            ("NO_PROXY", &direct),
            ("no_proxy", &direct),
        ],
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    let ran = ["done.marker", "lock.tried", "worktree.tried"]
        .iter()
        .all(|name| {
            let left = deadline.saturating_duration_since(Instant::now());
            wait_for(&dir.path().join(name), left)
        });
    let failed = ran
        && ["lock_case", "worktree_case"].iter().all(|service| {
            until(Duration::from_secs(30), || {
                has_failed_run(dir.path(), service)
            })
        });
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, Duration::from_secs(10));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(ran, "the services never all ran; stderr=\n{stderr}");
    assert!(failed, "a withable's run did not fail; stderr=\n{stderr}");
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");

    let mut want: Vec<String> = CASES
        .iter()
        .filter(|case| !runs_alone(case))
        .map(|case| format!("{}={}", case.label, places.fill(case.want)))
        .collect();
    want.push("agent=denied".to_owned());
    assert_eq!(
        lines_of(dir.path(), "results.txt"),
        want,
        "stderr=\n{stderr}"
    );
    assert_eq!(lines_of(dir.path(), "plugin-saw.log"), ["write=denied"]);
    for service in ["lock", "worktree"] {
        for after in ["entered", "after"] {
            assert!(
                !dir.path().join(format!("{service}.{after}")).exists(),
                "the {service} run went on to `{after}`"
            );
        }
    }

    let transcripts: String = run_logs(dir.path(), "worker")
        .iter()
        .filter_map(|log| std::fs::read_to_string(log).ok())
        .collect();
    for name in IO_NAMES {
        let token = io_token(name);
        assert!(
            stdout.contains(&token) || stderr.contains(&token) || transcripts.contains(&token),
            "`{token}` was written nowhere the daemon shows; stderr=\n{stderr}"
        );
    }
    match listener.accept() {
        Ok((_, peer)) => panic!("something connected to the listener, from {peer}"),
        Err(err) => assert_eq!(
            err.kind(),
            std::io::ErrorKind::WouldBlock,
            "accept on the listener: {err}"
        ),
    }
    assert!(
        !dir.path().join("cloned").exists(),
        "the clone landed in the home"
    );
    assert_eq!(
        differences(&before, &snapshot(outside.path())),
        Vec::<String>::new(),
        "the outside tree changed"
    );
}
