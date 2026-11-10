//! The run-dir writer's half of the surface-parity guardrails (the rest are
//! `afkd_client::parity`'s): a packaged service's run dir is derived twice, by the daemon that
//! writes it ([`crate::scratch_root`]'s composition) and by every reader that finds it from the
//! service's qualified name alone, so the two must land on one `pkg.name` directory over one
//! shared fixture.
//!
//! The reader here is the daemon's own, [`served_backfill_lines`], folded as a remote `afkd top`
//! folds it ([`fold_served_backfill`]). A local `afkd top` folds the same runs off disk in the
//! client crate, which the daemon's crate does not reach; the client's parity pins that fold to
//! this one, node for node and line for line, so a writer that agrees with the served reader
//! agrees with both.
//!
//! [`served_backfill_lines`]: afkd_wire::backfill::served_backfill_lines

use afkd_engine::log::RUN_LOG_FILE;
use afkd_wire::paths::RUNS_LEAF;
use afkd_wire::testutil::fold::{
    all_nodes, card_trace, fold_served_backfill, fold_tree, kept_bases,
};
use afkd_wire::testutil::{parity_events, set_mtime, write_trace_jsonl};

#[test]
fn namespaced_service_writes_and_reads_one_segment() {
    // A namespaced service's run dir is derived twice — by the **writer**
    // (`scratch_root`'s `runs_base(..).join(name_segment(name))`) and by the run **reader**
    // the daemon serves an attach from. They must not drift, or a service writes to one dir and
    // attaches to an empty pane from another. Assert it over one shared fixture: compose the
    // writer's dir, write the run *there*, then let the real reader find it from the qualified
    // name alone — no hand-written path on the reader side.
    // The identity comes from a package (lang-v2 §3.6): `<package>.<name>`, with a digit and
    // an underscore that must survive the encoding.
    const SERVICE: &str = "lunchbox.deploy_2";

    let config = crate::testconfig::load_tree(&[
        ("daemon.afkd", "import \"lunchbox\"\n"),
        (
            "lunchbox/lunchbox.afkd",
            "import \"afkd\"; import \"service:interval\"\n\n\
             deploy_2 :: service(interval) {\n  every 1h\n\n  \
             on_run proc(run: afkd.Run) {\n    $ true\n  }\n}\n",
        ),
    ]);
    let svc = &config.services[0];
    assert_eq!(svc.name, SERVICE, "identity keeps its spelling");

    // Writer side: the exact composition `scratch_root` performs, minus its env read.
    let home = tempfile::tempdir().expect("tempdir");
    let written = crate::runs_base(&config, Some(home.path()), &svc.root)
        .join(afkd_lang::name_segment(&svc.name));
    assert_eq!(
        written,
        home.path().join(RUNS_LEAF).join("lunchbox.deploy_2"),
        "the writer encodes the identity into one path segment",
    );

    // Plant a real run under the dir the *writer* chose, with the adversarial fixture.
    let run = written.join("260721-171415-card-4uXsZDD0-1");
    std::fs::create_dir_all(&run).expect("mkdir run");
    write_trace_jsonl(&run, &parity_events());
    std::fs::write(
        run.join(RUN_LOG_FILE),
        "260721 17:14:15.250 [lunchbox.deploy_2] 🚀 deploy ok — 部署 ✓\n",
    )
    .expect("write log");
    set_mtime(&run, 2_000);

    // Reader side: the backfill the daemon serves, given only the qualified wire name.
    let model = fold_served_backfill(&kept_bases(home.path()), &[(SERVICE, false)]);

    // The reader found the writer's dir: the whole fixture tree and the log line are folded.
    let live = fold_tree(&parity_events());
    assert_eq!(
        all_nodes(card_trace(&model, SERVICE)),
        all_nodes(&live),
        "the served reader folds the run the writer's dir composition wrote",
    );
    let card = model
        .cards
        .iter()
        .find(|c| c.name == SERVICE)
        .expect("card");
    let log: Vec<&str> = card.log.iter().map(|e| e.text.as_str()).collect();
    assert_eq!(log, vec!["[lunchbox.deploy_2] 🚀 deploy ok — 部署 ✓"]);
}
