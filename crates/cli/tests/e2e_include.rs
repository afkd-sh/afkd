//! End-to-end **include splicing** test: prove an `include`d definition is
//! spliced into the config graph and actually *runs* through the whole binary —
//! the happy path that `cli.rs` only covers in its missing/cycle failure modes.
//!
//! `include` targets resolve relative to the main config file's directory
//! (`<dir>/.afkd/`), so the included `.conf` is written there with `write_sibling`.

mod common;

use common::*;

/// The default `afkd.conf` carries only an `include "extra.conf"` directive; the
/// service that does the guarded, marker-touching work lives entirely in the
/// included file. If the artifact the *included* service produces appears, the
/// include was spliced and executed end-to-end.
#[test]
fn included_definitions_are_spliced_and_run() {
    let dir = dir_with_config(r#"include "extra.conf""#);
    write_sibling(
        dir.path(),
        "extra.conf",
        r#"
        service worker {
          trigger interval { every 100ms }
          on_trigger {
            if run_cmd "test ! -f done.marker" {
              run_cmd "echo from-include > spliced.txt"
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let out = run_observing(dir.path(), DONE);

    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(
        read_trimmed(dir.path(), "spliced.txt"),
        "from-include",
        "the service defined only in the included file ran"
    );
}
