//! The on-attach run backfill's fold: a local `afkd top` client folds each service's persisted
//! runs into its card's run tree, peek and log before live events stream in, since the daemon
//! keeps no ring and the run files are the only source. It reads through
//! [`afkd_wire::backfill`]'s window, the one the daemon serves a TCP client, so the two folds
//! read the same runs.

use std::time::{Duration, Instant};

use afkd_engine::log::{LogStream, RUN_LOG_FILE};
use afkd_engine::logtext::sanitize_log_line;
use afkd_tui::{DashboardModel, LogLine, LOG_RING_CAPACITY};
use afkd_wire::backfill::{tree_backfill_window, RunBases};
use afkd_wire::logfile;
use afkd_wire::proto::ServiceState;

/// Folds each service's latest runs, kept or in flight, into `model`, tree and log tail, on
/// every local attach and reconnect: after the snapshot seed and before any wire frame, so
/// backfilled content precedes live content. Bases that are both `None` backfill nothing.
pub(crate) fn backfill_latest_runs(
    model: &mut DashboardModel,
    services: &[ServiceState],
    bases: &RunBases,
) {
    for svc in services {
        let busy = svc.busy_ms != 0;
        // The wire name and the run dir are one identity, through `name_segment`.
        let service_runs = bases.segment(&afkd_lang::name_segment(&svc.name));
        // Oldest first, so a newer generation's first root clears the prior one through the
        // tree's own generation guard.
        let window = tree_backfill_window(&service_runs);
        for event in window.events {
            model.apply_trace(&svc.name, event);
        }
        // The newest real run only, the last of the tree's own list, so the log never anchors
        // on a trace-less dir the tree skipped. A busy service's too: a mid-run attach must see
        // the scrollback already on disk. The text goes through the live path's sanitizer, so a
        // line yields byte-identical ring text either way, which is what the seam keys on.
        if let Some(run_dir) = window.dirs.last() {
            let tail = logfile::tail_run_log(&run_dir.join(RUN_LOG_FILE), LOG_RING_CAPACITY);
            let mut texts = Vec::with_capacity(tail.len());
            for (stamp, line) in tail {
                let line = sanitize_log_line(&line);
                texts.push(line.clone());
                model.apply_log(LogLine {
                    service: svc.name.clone(),
                    stream: LogStream::Stdout,
                    stamp,
                    line,
                    node: None,
                });
            }
            // Only a busy service's run can still re-stream; armed after the pushes, so the
            // backfill never filters itself.
            if busy {
                model.arm_log_seam(&svc.name, texts);
            }
        }
        // Re-assert the `Liveness` anchor from the wire, overriding what the replayed folds
        // left, through the same expression a remote attach runs. A wire `None` blanks it:
        // skipping it would leave the folds' `now` and read `0s`.
        model.seed_activity(
            &svc.name,
            svc.last_activity_ms
                .and_then(|ms| Instant::now().checked_sub(Duration::from_millis(ms))),
        );
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::SystemTime;

    use afkd_engine::log::TRACE_FILE;
    use afkd_engine::logclock::StampTime;
    use afkd_engine::trace::{NodeKind, NodeStatus, TraceEvent, TraceNode};
    use afkd_tui::{CardModel, TRACE_TREE_CAPACITY};
    use afkd_wire::backfill::{newest_recorded_run_dir, ServiceRuns};
    use afkd_wire::paths::RUNS_LEAF;
    use afkd_wire::testutil::backfill::{
        close_ev, cmd_under_scope_events, in_progress_events, open_ev, open_kind_ev, root_events,
        scope_wrapper_events, service_state, stamp, write_abandoned_dir, write_run,
        write_trace_run,
    };
    use afkd_wire::testutil::set_mtime;
    use afkd_wire::tracefile;

    use super::*;

    /// A single-card model whose one service is not-busy — the shape a cold local attach
    /// seeds before the backfill folds into it.
    fn model_with_card(service: &str) -> DashboardModel {
        let card = CardModel::seed(service.to_owned(), "interval 1h", false);
        DashboardModel::seed("/sock", Instant::now(), vec![card])
    }

    /// One realistic **nested** run over the id range `first..=last`, the shape a sandboxed
    /// selfdev run persists: a `sandbox` scope root, a workflow under it, an agent under that,
    /// and every remaining id a tool leaf under the agent — the ancestor chain the card's peek
    /// renders. `gen` tags every label, so a fold can be searched for stragglers from the wrong
    /// generation; `live` leaves the whole chain open (a mid-run, the one the on-attach
    /// backfill must not decapitate). Ids are consecutive and ascending in open order, exactly
    /// as the per-service allocator mints them within one generation.
    fn nested_run_events(gen: char, first: u64, last: u64, live: bool) -> Vec<TraceEvent> {
        assert!(
            last >= first + 3,
            "a nested run needs a sandbox, a workflow, an agent and at least one leaf",
        );
        let tools = [
            "Bash rg -n \"fn seed_from_snapshot|reconnect\" crates/app/src/top.rs",
            "Read …/crates/app/src/top.rs",
            "Edit …/crates/tui/src/tracetree.rs 🚀 部署",
            "Bash cargo test -p afkd-app --lib backfill",
        ];
        let mut events = vec![
            open_kind_ev(
                first,
                None,
                NodeKind::Sandbox,
                &format!("gen{gen}::sandbox"),
            ),
            open_kind_ev(
                first + 1,
                Some(first),
                NodeKind::Workflow,
                &format!("gen{gen} wf afkd.discuss_task"),
            ),
            open_kind_ev(
                first + 2,
                Some(first + 1),
                NodeKind::Agent,
                &format!("gen{gen} afkd.discusser"),
            ),
        ];
        for id in first + 3..=last {
            let tool = tools[(id - first - 3) as usize % tools.len()];
            events.push(open_kind_ev(
                id,
                Some(first + 2),
                NodeKind::Tool,
                &format!("gen{gen} {tool}"),
            ));
        }
        if !live {
            events.extend((first..=last).rev().map(close_ev));
        }
        events
    }

    #[test]
    fn the_wire_idle_since_is_the_only_activity_source() {
        // The daemon's `last_activity_ms` is the **sole** source of the column, on
        // both transports — it is itself seeded from these run dirs, so the local client
        // keeps no file-mtime opinion of its own. Two halves over one disk whose files
        // say ~90s:
        //   (a) the wire's ~10s wins outright — the rendered cell reads the seconds band, not
        //       the minute band the mtime would have produced;
        //   (b) a wire `None` over that same trace-bearing disk renders **blank**, not the
        //       mtime's ~90s and not the replayed folds' `0s`. That is the arm an mtime
        //       fallback gets wrong: it reports a minted-but-empty arming dir's mtime as
        //       activity.
        use afkd_lang::Keymap;
        use afkd_tui::{list_view, Keys};

        let home = tempfile::tempdir().expect("tempdir");
        let run_dir = write_run(home.path(), "web", "260714-093015");
        let now_epoch = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("epoch")
            .as_secs();
        set_mtime(&run_dir.join(RUN_LOG_FILE), now_epoch - 90);
        set_mtime(&run_dir.join(TRACE_FILE), now_epoch - 90);

        // (a) Wire present: the ~10s wire value is what renders. Distinguishable from the
        // ~90s mtime *and* comfortably under any runner's host uptime (no monotonic underflow,
        // unlike a large idle-since near boot).
        let mut model = model_with_card("web");
        let svc = ServiceState {
            last_activity_ms: Some(10_000),
            state_ms: None,
            ..service_state("web", 0)
        };
        backfill_latest_runs(&mut model, &[svc], &kept_under(home.path()));
        let keymap = Keymap::default();
        let cell = &list_view(&model, Instant::now(), Keys::from(&keymap)).rows[0].liveness;
        assert!(
            cell.ends_with('s') && !cell.contains(' '),
            "the wire's ~10s idle-since renders as a lone seconds token, not the mtime's ~90s \
             minute band: {cell:?}",
        );

        // (b) Wire absent: blank, over a disk the tree half of the very same backfill just
        // folded — so this is not "nothing on disk", it is "the daemon says this service has
        // not run".
        let mut blank = model_with_card("web");
        backfill_latest_runs(
            &mut blank,
            &[service_state("web", 0)],
            &kept_under(home.path()),
        );
        assert!(
            !blank.cards[0].trace.is_empty(),
            "the fixture's disk really is foldable — the tree half read it",
        );
        assert!(
            blank.cards[0].last_activity_at.is_none(),
            "a wire `None` blanks the anchor rather than leaving the folds' `now`",
        );
        let cell = &list_view(&blank, Instant::now(), Keys::from(&keymap)).rows[0].liveness;
        assert_eq!(
            cell, "",
            "a blank wire activity renders blank over a trace-bearing disk, not 0s",
        );
    }

    /// One physical `run.log` line as `StampingSink` writes it: the fixed 19-byte civil stamp,
    /// a space, then the raw text.
    fn stamped(text: &str) -> String {
        format!("260714 09:30:15.250 {text}\n")
    }

    /// An **adversarial** in-progress `run.log`: its raw (unsanitized) physical lines and the
    /// ring text each must fold to. Covers the classes a real mid-run transcript carries —
    /// a narration tag, an ANSI-SGR-coloured line, a wide/unicode path, a tab + an embedded
    /// `\r`, an empty line, a very long line — plus a final **unterminated** line (a run killed
    /// mid-write). The expected texts are derived from the same fixture, never hand-written.
    fn adversarial_log() -> (String, Vec<String>) {
        let raw = [
            "[web] cargo build --release".to_owned(),
            "\u{1b}[31merror\u{1b}[0m: could not compile `afkd`".to_owned(),
            "🚀 部署 /home/marisa/Projects/afkd/target/release/afkd".to_owned(),
            "col1\tcol2\rcol3".to_owned(),
            String::new(),
            format!("warning: unused variable `{}`", "x".repeat(400)),
        ];
        let mut body: String = raw.iter().map(|l| stamped(l)).collect();
        // A killed run's final partial line: stamped, but never newline-terminated.
        body.push_str(&stamped("[web] cat wedge.fifo").replace('\n', ""));
        let mut texts: Vec<String> = raw.iter().map(|l| sanitize_log_line(l)).collect();
        texts.push("[web] cat wedge.fifo".into());
        (body, texts)
    }

    #[test]
    fn a_busy_log_backfill_then_live_overlap_is_idempotent() {
        // A service running at attach has its in-progress `run.log` folded into the
        // ring, so a client attaching mid-run sees the scrollback already on disk. The fixture
        // is adversarial (escapes, wide unicode, tab/embedded `\r`, empty, very long,
        // unterminated), and the expectation is *derived* from it through the live path's own
        // `sanitize_log_line` — not hand-written.
        //
        // The live tail continues from the backfilled scrollback with no duplicate at the
        // seam. Fold the last three of its lines again **through the live path's shape** (a
        // fresh `LogLine` with a *different* stamp and a `node`, as the wire fold mints — so
        // nothing but the text can match), then two genuinely new lines. The ring must read
        // exactly `tail ++ new`: the pre-attach transcript is never eaten by the seam guard.
        let home = tempfile::tempdir().expect("tempdir");
        let run_dir = write_trace_run(home.path(), "web", "260714-093015-m", &in_progress_events());
        let (body, tail) = adversarial_log();
        std::fs::write(run_dir.join(RUN_LOG_FILE), &body).expect("write log");

        let mut model = model_with_card("web");
        backfill_latest_runs(
            &mut model,
            &[service_state("web", 4200)],
            &kept_under(home.path()),
        );
        let card = model.cards.iter().find(|c| c.name == "web").expect("card");
        assert_eq!(card.trace.len(), 3, "the busy tree is still seeded");
        let got: Vec<String> = card.log.iter().map(|e| e.text.clone()).collect();
        assert_eq!(
            got, tail,
            "the busy log matches the on-disk tail, sanitized"
        );
        // The control bytes the live path strips never reach the ring on this path either.
        assert!(
            got.iter()
                .all(|t| !t.contains('\u{1b}') && !t.contains('\r') && !t.contains('\t')),
            "every backfilled line is printable-cell text: {got:?}",
        );

        // The `[register, disk-read]` overlap: the daemon re-streams the tail's last three
        // lines, then the run speaks again.
        let live = |text: &str| LogLine {
            service: "web".into(),
            stream: LogStream::Stdout,
            stamp: StampTime {
                second: 59,
                millis: 999,
                ..stamp()
            },
            line: text.to_owned(),
            node: Some(3),
        };
        let new = ["EOF on wedge.fifo".to_owned(), "[web] done".to_owned()];
        for text in tail[tail.len() - 3..].iter().chain(new.iter()) {
            model.apply_log(live(text));
        }

        let card = model.cards.iter().find(|c| c.name == "web").expect("card");
        let got: Vec<String> = card.log.iter().map(|e| e.text.clone()).collect();
        let want: Vec<String> = tail.iter().chain(new.iter()).cloned().collect();
        assert_eq!(
            got, want,
            "the replayed overlap folded once — nothing doubled, nothing lost, order kept",
        );
    }

    #[test]
    fn a_not_busy_service_arms_no_seam_guard() {
        // A not-busy service's `run.log` is final
        // and can never re-stream, so its backfill arms nothing — a live line whose text equals
        // a backfilled one is a *genuine* repeat and is admitted, never swallowed.
        let home = tempfile::tempdir().expect("tempdir");
        write_run(home.path(), "web", "260714-093015"); // hello / bye

        let mut model = model_with_card("web");
        backfill_latest_runs(
            &mut model,
            &[service_state("web", 0)],
            &kept_under(home.path()),
        );
        model.apply_log(LogLine {
            service: "web".into(),
            stream: LogStream::Stdout,
            stamp: stamp(),
            line: "[web] hello".into(),
            node: None,
        });

        let card = model.cards.iter().find(|c| c.name == "web").expect("card");
        assert_eq!(
            card.log.iter().map(|e| e.text.as_str()).collect::<Vec<_>>(),
            vec!["[web] hello", "[web] bye", "[web] hello"],
            "the not-busy path arms no guard, so a genuine repeat survives",
        );
    }

    #[test]
    fn the_seed_and_tree_agree_on_which_dirs_are_runs() {
        // Over one disk holding a runless sandbox lifecycle dir (newest) beside a real
        // run, both consumers exclude the *same* dir — the lifecycle takes no tree slot **and**
        // is not the seed's anchor. The cmd-under-sandbox counterpart, a genuine work node, still
        // does both. A plain (non-packaged) service so the name's case fold — its own
        // tested concern — never sits between the writer and the reader here.
        let home = tempfile::tempdir().expect("tempdir");
        let base = home.path().join(RUNS_LEAF).join("digest");
        let run = write_trace_run(
            home.path(),
            "digest",
            "260624-120000-m",
            &root_events(2, NodeKind::Cmd, "./bin/digest", NodeStatus::Ok),
        );
        let reload = write_trace_run(
            home.path(),
            "digest",
            "260724-073949",
            &scope_wrapper_events(NodeKind::Sandbox),
        );
        set_mtime(&run, 1_000);
        set_mtime(&reload, 2_000); // newest by mtime, yet runless

        // The tree folds only the run's node — the lifecycle dir took no slot.
        let mut model = model_with_card("digest");
        backfill_latest_runs(
            &mut model,
            &[service_state("digest", 0)],
            &kept_under(home.path()),
        );
        let card = model
            .cards
            .iter()
            .find(|c| c.name == "digest")
            .expect("card");
        assert_eq!(
            card.trace.roots(),
            &[2],
            "only the run's node is in the tree; the lifecycle dir contributed nothing",
        );
        // …and the seed anchors on that same run, not the reload — both exclude the reload dir.
        assert_eq!(
            newest_recorded_run_dir(&ServiceRuns::kept(&base)).as_ref(),
            Some(&run),
            "the seed and the tree agree: the reload lifecycle dir counts for neither",
        );

        // The cmd-under-sandbox counterpart: a work node under the wrapper is a run, so it takes
        // a tree slot and is the seed's anchor.
        let cmd_home = tempfile::tempdir().expect("tempdir");
        let cmd_base = cmd_home.path().join(RUNS_LEAF).join("digest");
        let cmd_run = write_trace_run(
            cmd_home.path(),
            "digest",
            "260724-073949",
            &cmd_under_scope_events(NodeKind::Sandbox),
        );
        let mut cmd_model = model_with_card("digest");
        backfill_latest_runs(
            &mut cmd_model,
            &[service_state("digest", 0)],
            &kept_under(cmd_home.path()),
        );
        let cmd_card = cmd_model
            .cards
            .iter()
            .find(|c| c.name == "digest")
            .expect("card");
        assert_eq!(
            cmd_card.trace.roots(),
            &[1],
            "the sandbox wrapper with a cmd child folds into the tree (a run)",
        );
        assert_eq!(
            newest_recorded_run_dir(&ServiceRuns::kept(&cmd_base)).as_ref(),
            Some(&cmd_run),
            "and the seed anchors on it too — both count it",
        );
    }

    #[test]
    fn a_later_run_is_the_one_backfilled() {
        // Latest-run-only (the "what just happened" bound): two runs on disk, the newer one
        // (by mtime) is the one the log tail folds in — the log anchors on the newest of the
        // tree's run list, so the newer run wins.
        let home = tempfile::tempdir().expect("tempdir");
        let older = write_run(home.path(), "web", "260714-090000");
        let newer = write_trace_run(
            home.path(),
            "web",
            "260714-093015",
            // A genuine run (a `Cmd` root), so the run filter keeps it as the newer anchor — a
            // runless trace here would be filtered and the log would fall back to `older`.
            &root_events(2, NodeKind::Cmd, "newest-run", NodeStatus::Ok),
        );
        std::fs::write(
            newer.join(RUN_LOG_FILE),
            "260714 09:30:15.250 [web] newest-line\n",
        )
        .expect("write log");
        set_mtime(&older, 1_000);
        set_mtime(&newer, 2_000);

        let mut model = model_with_card("web");
        backfill_latest_runs(
            &mut model,
            &[service_state("web", 0)],
            &kept_under(home.path()),
        );

        let card = model.cards.iter().find(|c| c.name == "web").expect("card");
        let lines: Vec<&str> = card.log.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(
            lines,
            vec!["[web] newest-line"],
            "only the latest run backfilled"
        );
    }

    #[test]
    fn no_home_and_no_runs_backfill_nothing_without_panic() {
        // A `None` home, a service with no runs dir, and a truncated trace all degrade
        // to nothing without panicking.
        let mut model = model_with_card("web");
        backfill_latest_runs(&mut model, &[service_state("web", 0)], &RunBases::default());
        assert!(model
            .cards
            .iter()
            .find(|c| c.name == "web")
            .unwrap()
            .trace
            .is_empty());

        let home = tempfile::tempdir().expect("tempdir");
        // A service with a runs dir but a garbage trace / partial log still never panics.
        let run_dir = home
            .path()
            .join(RUNS_LEAF)
            .join("web")
            .join("260714-093015");
        std::fs::create_dir_all(&run_dir).expect("mkdir");
        std::fs::write(run_dir.join(TRACE_FILE), "!!! not json\n{\"ev\":\"opened\"")
            .expect("garbage trace");
        std::fs::write(run_dir.join(RUN_LOG_FILE), "260714 09:30:15.250 [web] tail")
            .expect("partial log");

        backfill_latest_runs(
            &mut model,
            &[service_state("web", 0)],
            &kept_under(home.path()),
        );
        let card = model.cards.iter().find(|c| c.name == "web").expect("card");
        // The garbage trace parsed no complete node, so it confirms no run: the dir is excluded
        // from the run list, taking neither a tree slot nor the log anchor. A trace with no
        // confirmable run node contributes nothing on either surface (still no panic).
        assert!(card.trace.is_empty());
        assert!(
            card.log.is_empty(),
            "a runless garbage-trace dir anchors no log tail",
        );
    }

    #[test]
    fn the_real_two_generation_window_folds_the_newer_generation_intact() {
        // Over the id ranges of one service's `<state dir>/runs/afkd.discuss/`: gen
        // A's window survivors are its **high** ids (115..206 / 207..227 / 228..266 — its low-id
        // dirs having aged out), then gen B (2..53 / 54..119 / 120..131 / 132..169 / 170..204,
        // the last still running). Each run is the real nested shape (sandbox → workflow → agent
        // → tool leaves), not a lone node, so a window that cuts a run's ancestors is visible at
        // all: an 8-dir window would let gen B's id 115 reopen gen A's id 115 **mid-run**,
        // wiping 265 nodes together with the live run's own ancestors and re-rooting every later
        // event (nodes=90, roots=8).
        //
        // Both guards are asserted over the one fixture: the **window** (what a client
        // attaching on this disk folds) and the **fold guard** (what a client that folds gen A
        // *and* gen B ends up holding).
        let home = tempfile::tempdir().expect("tempdir");
        let base = home.path().join(RUNS_LEAF).join("afkd.discuss");
        let gen_a = [(115, 206), (207, 227), (228, 266)];
        let gen_b = [(2, 53), (54, 119), (120, 131), (132, 169), (170, 204)];

        let mut a_dirs = Vec::new();
        let mut all_events = Vec::new();
        for (i, (first, last)) in gen_a.into_iter().enumerate() {
            let events = nested_run_events('A', first, last, false);
            all_events.extend(events.clone());
            let dir = write_trace_run(
                home.path(),
                "afkd.discuss",
                &format!("260725-08581{i}-card-WOvS53gF-1"),
                &events,
            );
            set_mtime(&dir, 1_000 + i as u64);
            a_dirs.push(dir);
        }
        let live = gen_b.len() - 1;
        for (i, (first, last)) in gen_b.into_iter().enumerate() {
            let events = nested_run_events('B', first, last, i == live);
            all_events.extend(events.clone());
            let dir = write_trace_run(
                home.path(),
                "afkd.discuss",
                &format!("260726-07110{i}-card-0i36mqOA-1"),
                &events,
            );
            set_mtime(&dir, 2_000 + i as u64);
        }

        // The window: gen B's five dirs, oldest→newest, and not one of gen A's.
        let window = tree_backfill_window(&ServiceRuns::kept(&base));
        assert_eq!(window.dirs.len(), 5, "the window is gen B's five run dirs");
        assert!(
            !window.dirs.iter().any(|d| a_dirs.contains(d)),
            "the walk stopped before gen A: {:?}",
            window.dirs,
        );

        // Attaching on this disk: the whole run, not one without its head.
        let mut model = model_with_card("afkd.discuss");
        backfill_latest_runs(
            &mut model,
            &[service_state("afkd.discuss", 4200)],
            &kept_under(home.path()),
        );
        let attached = model.cards[0].trace.clone();

        // And the fold guard on its own, over the literal "gen A then gen B" sequence:
        // even handed *both* generations' events, the fold lands on the same tree.
        let mut folded = model_with_card("afkd.discuss");
        for ev in all_events {
            folded.apply_trace("afkd.discuss", ev);
        }
        let folded = folded.cards[0].trace.clone();

        for (label, trace) in [("attached", &attached), ("folded", &folded)] {
            assert_eq!(
                trace.len(),
                203,
                "{label}: gen B's five runs fold whole — 52+66+12+38+35 nodes",
            );
            assert_eq!(
                trace.roots().len(),
                5,
                "{label}: five roots, one per gen B run — not a root per orphaned leaf",
            );
            // No gen A node survived, by label: gen A's 115..206 range overlaps gen B's ids, so
            // only the label can tell the two generations' nodes apart.
            for &root in trace.roots() {
                assert!(
                    trace.get(root).expect("a root").label.starts_with("genB"),
                    "{label}: a gen A root lingers: {:?}",
                    trace.get(root).map(|n| n.label.clone()),
                );
            }
            // The decapitation signature: a wiped run's later events declare a parent the tree
            // no longer holds, so rule 2 re-roots them as parentless leaves. Every non-root node
            // here must resolve to a parent that really holds it as a child.
            for &root in trace.roots() {
                let mut stack = vec![root];
                let mut seen = 0usize;
                while let Some(id) = stack.pop() {
                    let node = trace.get(id).expect("a reachable node");
                    seen += 1;
                    for &child in &node.children {
                        assert_eq!(
                            trace.get(child).expect("a child").parent,
                            Some(id),
                            "{label}: node {child} does not point back at its parent",
                        );
                        stack.push(child);
                    }
                }
                assert!(seen >= 4, "{label}: root {root} kept its nested chain");
            }
            // The live run (ids 170..204) still has its ancestor path — sandbox → workflow →
            // agent → leaves — which is what the inline peek walks up from (`peek_container` is
            // `pub(crate)` in `afkd_tui`, so assert the chain it would find).
            let sandbox = trace.get(170).expect("the live run's sandbox root");
            assert_eq!(sandbox.parent, None);
            assert_eq!(sandbox.children, vec![171]);
            let workflow = trace.get(171).expect("the live workflow");
            assert_eq!(workflow.children, vec![172]);
            let agent = trace.get(172).expect("the live agent");
            assert_eq!(
                agent.children.len(),
                32,
                "{label}: the live agent kept every tool leaf",
            );
        }

        // Gen A's runs are out of the on-attach tree by design — a client that stayed
        // connected does not hold them either — but they are not lost: `afkd trace` reads them
        // back off the very dir the window skipped.
        let a_events = tracefile::read_trace_events(&a_dirs[0].join(TRACE_FILE));
        assert!(
            a_events.iter().any(|ev| matches!(
                ev,
                TraceEvent::Opened { node, .. } if node.label.starts_with("genA")
            )),
            "the skipped generation's trace still parses for `afkd trace`",
        );
    }

    #[test]
    fn the_window_stops_when_the_kept_nodes_reach_the_tree_capacity() {
        // The bound: the walk stops **after** the dir that brings the kept nodes to
        // `TRACE_TREE_CAPACITY`. Crossing on that last dir rather than stopping short is
        // deliberate — folding a superset is harmless (the tree evicts whole oldest roots down
        // to the same set a connected client retains) while stopping short would show fewer runs
        // than one. Fourteen 200-node runs of one generation: ten cross the 2000-node bound.
        const PER_RUN: u64 = 200;
        const PLANTED: u64 = 14;
        let home = tempfile::tempdir().expect("tempdir");
        let base = home.path().join(RUNS_LEAF).join("web");
        for i in 0..PLANTED {
            let first = i * PER_RUN + 1;
            let mut events = vec![open_ev(first, None, &format!("run {i}"))];
            events.extend((first + 1..first + PER_RUN).map(|id| {
                open_ev(
                    id,
                    Some(first),
                    "Bash cargo test -p afkd-app --lib backfill 🚀",
                )
            }));
            events.extend((first..first + PER_RUN).rev().map(close_ev));
            let dir = write_trace_run(home.path(), "web", &format!("260726-0730{i:02}-m"), &events);
            set_mtime(&dir, 1_000 + i);
        }

        let kept = TRACE_TREE_CAPACITY.div_ceil(PER_RUN as usize);
        let window = tree_backfill_window(&ServiceRuns::kept(&base));
        assert_eq!(
            window.dirs.len(),
            kept,
            "the walk keeps just enough dirs to cross the node bound",
        );
        // The crossing dir is included; the one older than it is not.
        let names: Vec<String> = window
            .dirs
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.first().map(String::as_str), Some("260726-073004-m"));
        assert_eq!(names.last().map(String::as_str), Some("260726-073013-m"));

        let mut model = model_with_card("web");
        backfill_latest_runs(
            &mut model,
            &[service_state("web", 0)],
            &kept_under(home.path()),
        );
        let card = &model.cards[0];
        assert_eq!(
            card.trace.len(),
            TRACE_TREE_CAPACITY,
            "the folded tree lands on the tree's own bound, whole runs",
        );
        assert_eq!(card.trace.roots().len(), kept, "ten whole runs retained");
    }

    #[test]
    fn non_overlapping_generations_trim_without_a_collision() {
        // On the reader side: two generations whose retained id ranges do **not** overlap
        // produce no id collision at all, so nothing about a reused id can detect the boundary.
        // Gen A's window survivor is one high-id run (115..266); gen B's first run is 2..53.
        // The walk stops on the id *regression*, and the tree holds gen B only — otherwise gen
        // A's higher ids masquerade as the newest nodes and the peek anchors on yesterday's run.
        let home = tempfile::tempdir().expect("tempdir");
        let base = home.path().join(RUNS_LEAF).join("web");
        let a = write_trace_run(
            home.path(),
            "web",
            "260725-085816-m",
            &nested_run_events('A', 115, 266, false),
        );
        let b = write_trace_run(
            home.path(),
            "web",
            "260726-071130-m",
            &nested_run_events('B', 2, 53, false),
        );
        set_mtime(&a, 1_000);
        set_mtime(&b, 2_000);

        assert_eq!(
            tree_backfill_window(&ServiceRuns::kept(&base)).dirs,
            vec![b],
            "the window stops before the older generation, with no collision to go on",
        );

        let mut model = model_with_card("web");
        backfill_latest_runs(
            &mut model,
            &[service_state("web", 0)],
            &kept_under(home.path()),
        );
        let card = &model.cards[0];
        assert_eq!(card.trace.roots(), &[2], "gen B's root only");
        assert_eq!(
            card.trace.len(),
            52,
            "gen B's 52 nodes, none of gen A's 152"
        );
        assert!(
            card.trace.get(266).is_none(),
            "gen A's frontier is gone — the peek cannot anchor on it",
        );
    }

    #[test]
    fn a_fixed_disk_folds_to_a_byte_identical_peek_and_tree() {
        // Bug B's literal AC ("same disk state → same peek, every attach"). Seed a burst of
        // forced runs as distinct monotonic roots (ids 3,4,5,…), including a same-second `-<ms>`
        // conflict pair and a subset carrying the rare clone-path guard child, plus one
        // abandoned trace-less dir. Fold the *identical* disk into two fresh models and assert
        // the peek's recent-window projection and the roots are byte-identical — no read-dir
        // order sensitivity, and the abandoned dir never perturbs the fold.
        use afkd_tui::tracetree::NodeStatus as TreeStatus;

        // A forced run with a clone-path guard child: `not is_dir …/.git` skipped, then the cmd.
        let run_with_guard = |root: u64, child: u64, label: &str| -> Vec<TraceEvent> {
            vec![
                open_ev(root, None, label),
                TraceEvent::Opened {
                    node: TraceNode {
                        id: child,
                        parent: Some(root),
                        kind: NodeKind::Guard,
                        label: "not is_dir /tmp/clone/.git".into(),
                        detail: String::new(),
                    },
                    at: stamp(),
                },
                TraceEvent::Closed {
                    id: child,
                    status: NodeStatus::Skipped,
                    elapsed_ms: 0,
                    out: None,
                    cost: None,
                    turns: None,
                    tokens: None,
                },
                close_ev(root),
            ]
        };

        // Fold the fixed disk into a fresh model, returning the peek + roots projection.
        let fold = |home: &Path| -> (Vec<u64>, Vec<(u64, String, TreeStatus)>) {
            let mut model = model_with_card("web");
            backfill_latest_runs(&mut model, &[service_state("web", 0)], &kept_under(home));
            let card = model.cards.iter().find(|c| c.name == "web").expect("card");
            let roots = card.trace.roots().to_vec();
            let recent = card
                .trace
                .recent(8)
                .iter()
                .map(|n| (n.id, n.label.clone(), n.status))
                .collect();
            (roots, recent)
        };

        // Build the identical burst under two independent homes.
        let build = |home: &Path| {
            // init (id 1) + a plain run (id 2).
            let init = write_trace_run(
                home,
                "web",
                "260718-072300-init",
                &root_events(1, NodeKind::Guard, "boot-init", NodeStatus::Skipped),
            );
            let f2 = write_trace_run(
                home,
                "web",
                "260718-072331-m",
                &root_events(2, NodeKind::Cmd, "run2", NodeStatus::Ok),
            );
            // A same-second `-<ms>` conflict pair: two forced runs whose *run ids* collide at
            // second resolution, so the later one carries the `-822-` conflict segment (which
            // sorts its name *before* the earlier natural one). ids 3+4 and 5.
            let f3 = write_trace_run(
                home,
                "web",
                "260718-072617-m",
                &run_with_guard(3, 4, "run3"),
            );
            let f4 = write_trace_run(
                home,
                "web",
                "260718-072617-822-m",
                &root_events(5, NodeKind::Cmd, "run4", NodeStatus::Ok),
            );
            let f5 = write_trace_run(
                home,
                "web",
                "260718-072659-m",
                &run_with_guard(6, 7, "run5"),
            );
            // An abandoned trace-less dir, newest of all — must never perturb the fold.
            let abandoned = write_abandoned_dir(home, "web", "260718-072700");
            // A fixed total order: (mtime, name). The conflict pair's mtimes are adjacent, not
            // equal — a real dir mtime is sub-second, so it orders a same-*name*-second pair
            // correctly and the name tiebreak never has to (it would invert them, since the
            // conflict segment sorts first).
            set_mtime(&init, 1_000);
            set_mtime(&f2, 2_000);
            set_mtime(&f3, 3_000);
            set_mtime(&f4, 3_001); // one tick after f3 — the same run-id second
            set_mtime(&f5, 4_000);
            set_mtime(&abandoned, 9_999);
        };

        let home_a = tempfile::tempdir().expect("tempdir a");
        let home_b = tempfile::tempdir().expect("tempdir b");
        build(home_a.path());
        build(home_b.path());

        let a = fold(home_a.path());
        let b = fold(home_b.path());
        assert_eq!(
            a, b,
            "same disk state folds to a byte-identical peek + tree"
        );
        // Sanity: the burst genuinely unioned (init + four distinct run roots), and the guard
        // children rode along — not a trivially-equal empty tree. Roots are in fold order, so
        // compare the *set*. Ids are the ones a real per-service allocator mints — strictly
        // increasing over the whole generation, children included — which is what the window
        // walk reads as "one generation": all five run dirs are kept, none stops the walk.
        let mut roots = a.0.clone();
        roots.sort_unstable();
        assert_eq!(roots, vec![1, 2, 3, 5, 6], "init + four distinct run roots");
        assert!(
            a.1.iter().any(|(_, label, _)| label.contains(".git")),
            "the clone-path guard child folded into the peek window",
        );
    }

    /// The bases of a daemon whose state dir is `home`, with no live base: the kept corpus a
    /// fixture writes under `<home>/runs`.
    fn kept_under(home: &Path) -> RunBases {
        RunBases::kept(home.join(RUNS_LEAF))
    }
}
