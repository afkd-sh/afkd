//! A `mut` argument (§6.6): its place resolved once, at the call, its value passed in, and the
//! callee's final value of its parameter written back to the place when the callee returns,
//! so the caller sees what the callee did to a local, a field or an item of one, through every
//! way a proc is called. An item that is not there faults at the call (`Frame::read`'s own
//! test covers a key a map lacks), and a callee that faults writes nothing back.

use super::*;

/// Procs that each change what their `mut` parameter is passed.
const PROCS: &str = r##"
Card :: struct { id: str, labels: list[str] }

push :: proc(mut xs: list[str], x: str) {
  list.push(mut xs, x)
}

push_tagged :: proc(mut xs: list[str], tag: str, x: str) {
  list.push(mut xs, "#{tag} #{x}")
}

retitle :: proc(mut card: Card, id: str) {
  card.id = id
}

tally :: proc(mut m: map[str, int], key: str) {
  m[key] = 7
}

push_twice :: proc(mut xs: list[str], x: str) {
  push(mut xs, x)
  push(mut xs, x)
}

push_once :: proc(mut xs: list[str], x: str) {
  push(mut xs, x)
  if len(xs) > 1 {
    return
  }
  push(mut xs, "never")
}

fail_after :: proc(mut xs: list[str]) {
  list.push(mut xs, "partial")
  fail("stop — 停止")
}
"##;

#[test]
fn a_mut_parameter_changes_the_local_field_or_item_its_argument_names() {
    let h = Harness::new(
        r#"mut xs := [ "a" ]
push(mut xs, "日本")
mut card := Card{ id: "c-1", labels: [ ] }
push(mut card.labels, "ünï")
retitle(mut card, "c-2")
mut m := { a: 1 }
tally(mut m, "ü")
mut cards := [ Card{ id: "x", labels: [ ] }, Card{ id: "z", labels: [ ] } ]
retitle(mut cards[1], "y")
mut grid := [ [ "p" ], [ "q" ] ]
push(mut grid[0], "r")
$ echo #{int.to_str(len(xs))} #{xs[1] ?? ""} #{card.id} #{card.labels[0] ?? ""} #{int.to_str(m["ü"] ?? 0)} #{(cards[0] ?? card).id} #{(cards[1] ?? card).id} #{int.to_str(len(grid[0] ?? [ ]))}"#,
        PROCS,
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo '2' '日本' 'c-2' 'ünï' '7' 'x' 'y' '2'"]
    );
}

#[test]
fn a_call_through_a_proc_value_writes_back_as_a_direct_one_does() {
    let h = Harness::new(
        r#"mut xs := [ "a" ]
f := push
f(mut xs, "via a value")
g := fn.partial(push_tagged, tag="🦀")
g(mut xs, "bound")
$ echo #{int.to_str(len(xs))} #{xs[1] ?? ""} #{xs[2] ?? ""}"#,
        PROCS,
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo '3' 'via a value' '🦀 bound'"]);
}

#[test]
fn a_mut_parameter_passed_on_mut_and_an_early_return_still_write_back() {
    let h = Harness::new(
        r#"mut xs := [ "a" ]
push_twice(mut xs, "日本")
mut ys := [ "b" ]
push_once(mut ys, "c")
mut ones: list[str] = [ ]
push_once(mut ones, "d")
$ echo #{int.to_str(len(xs))} #{int.to_str(len(ys))} #{int.to_str(len(ones))}"#,
        PROCS,
    );
    assert_eq!(h.run(), Signal::Proceed);
    // `push_once` returns early when it already pushed to a list with another item.
    assert_eq!(h.commands.seen(), ["echo '3' '2' '2'"]);
}

#[test]
fn an_item_past_the_end_of_its_list_faults_at_the_call() {
    let h = Harness::new(
        r#"mut cards := [ Card{ id: "x", labels: [ ] } ]
retitle(mut cards[1], "y")
$ echo unreached"#,
        PROCS,
    );
    assert_eq!(
        h.run(),
        h.fault(
            "retitle(mut cards[1]",
            "index 1 is out of range for a list of 1 item"
        )
    );
    assert_eq!(h.commands.seen(), Vec::<String>::new());
}

#[test]
fn a_callee_that_faults_writes_nothing_back_and_ends_the_run() {
    let h = Harness::new(
        r#"mut xs := [ "a" ]
fail_after(mut xs)
$ echo #{int.to_str(len(xs))}"#,
        PROCS,
    );
    assert_eq!(h.run(), h.fault("fail(\"stop", "stop — 停止"));
    assert_eq!(h.commands.seen(), Vec::<String>::new());
}
