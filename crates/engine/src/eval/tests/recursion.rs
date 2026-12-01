//! Procs that call themselves (§8.2): every call its own node under the call that made it, at
//! most [`MAX_CALL_DEPTH`] calls open at once on a run's path, a `parallel` branch and a tool
//! call counting on from their caller, and the run's stack holding the deepest walk the limit
//! allows. Each run goes on a thread with [`RUN_STACK`], as the daemon's do.

use crate::eval::{MAX_CALL_DEPTH, RUN_STACK};

use super::*;

/// What `run` gives, run on a thread with the stack the daemon gives a run.
fn on_run_stack<T: Send>(run: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(RUN_STACK)
            .spawn_scoped(scope, run)
            .expect("the run's thread starts")
            .join()
            .expect("the run does not panic")
    })
}

/// `depth(n)`, which calls itself until `n` is 1, `n` calls open at the deepest, and gives `n`.
const DEPTH: &str = r"
depth :: proc(n: int) -> int {
  if n == 1 {
    return 1
  }
  1 + depth(n - 1)
}
";

#[test]
fn a_proc_that_calls_itself_opens_a_node_per_call_each_under_the_last() {
    let h = Harness::new("$ echo #{int.to_str(depth(3))}", DEPTH);
    assert_eq!(on_run_stack(|| h.run()), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo '3'"]);
    let calls: Vec<(u64, Option<u64>)> = h
        .opened()
        .into_iter()
        .filter(|(.., kind, _)| *kind == NodeKind::Workflow)
        .map(|(id, parent, ..)| (id, parent))
        .collect();
    assert_eq!(calls.len(), 3, "{calls:?}");
    for pair in calls.windows(2) {
        assert_eq!(
            pair[1].1,
            Some(pair[0].0),
            "each call is under the one before"
        );
    }
    // Each reads as the call is written, with the argument it was made with.
    assert_eq!(h.calls(), ["depth(3)", "depth(2)", "depth(1)"]);
}

#[test]
fn the_last_call_the_limit_allows_runs_and_the_next_one_faults() {
    let at_limit = format!("$ echo #{{int.to_str(depth({MAX_CALL_DEPTH}))}}");
    let h = Harness::new(&at_limit, DEPTH);
    assert_eq!(on_run_stack(|| h.run()), Signal::Proceed);
    assert_eq!(h.commands.seen(), [format!("echo '{MAX_CALL_DEPTH}'")]);

    let past = format!("$ echo #{{int.to_str(depth({}))}}", MAX_CALL_DEPTH + 1);
    let h = Harness::new(&past, DEPTH);
    assert_eq!(
        on_run_stack(|| h.run()),
        h.fault(
            "1 + depth(n - 1)",
            &format!(
                "depth() nests {} calls deep, past the limit of {MAX_CALL_DEPTH}",
                MAX_CALL_DEPTH + 1
            )
        )
    );
    assert!(h.commands.seen().is_empty(), "the fault ends the run");
    assert_eq!(
        h.calls().len(),
        MAX_CALL_DEPTH,
        "the faulting call opens no node"
    );
}

/// `dive(n, rest)`, which calls itself until `n` is 1 and then runs a `parallel` whose second
/// branch calls `climb(rest)`, `rest` calls more.
const DIVE: &str = r"
dive :: proc(n: int, rest: int) {
  if n > 1 {
    dive(n - 1, rest)
    return
  }
  parallel {
    $ echo branch
    climb(rest)
  }
}

climb :: proc(n: int) {
  if n > 1 {
    climb(n - 1)
  }
}
";

#[test]
fn a_parallel_branch_counts_on_from_its_caller() {
    let fits = format!("dive(200, {})", MAX_CALL_DEPTH - 200);
    let h = Harness::new(&fits, DIVE);
    assert_eq!(on_run_stack(|| h.run()), Signal::Proceed);

    let over = format!("dive(200, {})", MAX_CALL_DEPTH - 199);
    let h = Harness::new(&over, DIVE);
    assert_eq!(
        on_run_stack(|| h.run()),
        h.fault(
            "climb(n - 1)",
            &format!(
                "climb() nests {} calls deep, past the limit of {MAX_CALL_DEPTH}",
                MAX_CALL_DEPTH + 1
            )
        )
    );
}

#[test]
fn a_tool_call_counts_on_from_the_send_that_made_it() {
    // A send made with `MAX_CALL_DEPTH - 2` calls open: the tool's proc is one more and the
    // proc it calls the last the limit allows; one call deeper, the call past the limit is the
    // tool's answer, and the run goes on.
    let h = Harness::new("$ echo ready", TOOL_DEPTH);
    let interp = h.interp(&h.commands);
    let evaluator = Evaluator {
        seams: &interp,
        usage: Mutex::default(),
        deferred: Mutex::default(),
        sessions: Mutex::default(),
        spent: Mutex::default(),
    };
    let reach = h.tool("fixer", "reach");
    let mut ctx = h.ctx();
    ctx.calls = MAX_CALL_DEPTH - 2;
    assert_eq!(
        on_run_stack(|| evaluator.call(&reach, &serde_json::json!({"word": "深い"}), &ctx)),
        Ok(None)
    );
    ctx.calls = MAX_CALL_DEPTH - 1;
    let past = on_run_stack(|| evaluator.call(&reach, &serde_json::json!({"word": "深い"}), &ctx));
    assert_eq!(
        past,
        Err(format!(
            "{}: leaf() nests {} calls deep, past the limit of {MAX_CALL_DEPTH}",
            h.at("leaf(word)"),
            MAX_CALL_DEPTH + 1
        ))
    );
    assert_eq!(h.commands.seen(), ["echo '深い'"]);
}

/// `reach`, a tool that calls `leaf`, which echoes its word.
const TOOL_DEPTH: &str = r#"
/// Reaches a word down.
///
/// Parameters:
///   word : The word.
reach :: proc(word: str) {
  leaf(word)
}

leaf :: proc(word: str) {
  $ echo #{word}
}

fixer :: agent(claude) { model "sonnet"; tools reach }
"#;

/// A recursive struct and the procs that build it a level a call and walk it the same way,
/// each level a `for` and an `if`.
const WALK: &str = r#"
Node :: struct {
  name: str,
  children: list[Node],
}

build :: proc(node: Node, n: int) -> Node {
  if n == 0 {
    return node
  }
  build(Node{ name: "n#{int.to_str(n)} — 節", children: [ node ] }, n - 1)
}

walk :: proc(node: Node) -> int {
  mut total := 1
  for child in node.children {
    if child.name != "" && len(child.children) >= 0 {
      total = total + walk(child)
    }
  }
  total
}
"#;

#[test]
fn the_run_stack_holds_the_deepest_walk_the_limit_allows() {
    // `build` opens as many calls as the tree has levels, and `walk` one per node, each the
    // deepest the limit allows, in the build the tests run, whose frames are the largest.
    let levels = MAX_CALL_DEPTH - 1;
    let body = format!(
        "$ echo #{{int.to_str(walk(build(Node{{ name: \"leaf\", children: [] }}, {levels})))}}"
    );
    let h = Harness::new(&body, WALK);
    assert_eq!(on_run_stack(|| h.run()), Signal::Proceed);
    assert_eq!(h.commands.seen(), [format!("echo '{}'", levels + 1)]);
}
