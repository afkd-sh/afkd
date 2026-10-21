//! The live progress `afkd install` and `afkd update` draw on a terminal's stderr.
//!
//! `afkd-app` hands over each step as data ([`InstallProgress`]); this module owns every
//! word of it. A step prints a **header** once, whole, and under it at most one short,
//! indented **live line** that is redrawn in place while the step runs — a bar where the
//! server stated a size, else a spinner beside an elapsed time or a byte count. The next
//! header, the report or the fault freezes the live line at its final form first, so
//! nothing is ever written onto the end of it.
//!
//! The wording is pure ([`header_line`], [`bar_cells`], [`live_line`] and the formatters),
//! the way `render`'s report lines are, so tests pin it without a terminal. Only
//! [`Progress`] writes, and the CLI builds one only when stderr is a terminal: a pipe gets
//! nothing from here at all.
//!
//! **The live line never wraps.** It is redrawn with a bare `\r` and padded to the previous
//! draw's width — no `ESC[K`, so `TERM=dumb` renders it — and a wrapped line cannot be
//! redrawn that way. So it holds no URL (that is the header's) and stays under 60 columns
//! at the tarball cap, which is why no terminal width is ever read.

use std::io::{self, Write};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use afkd_app::InstallProgress;
use unicode_width::UnicodeWidthStr;

/// How many cells the download bar spans.
const BAR_CELLS: usize = 24;

/// The spinner's frames: the ten-frame braille cycle.
const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// The partial cell at the bar's fill edge, one to seven eighths — the precision
/// `docs/tui-style.md` §5 uses for the trend ladder.
const EIGHTHS: [char; 7] = ['▏', '▎', '▍', '▌', '▋', '▊', '▉'];

/// The spinner's cadence, and the least time between two byte-count redraws.
const TICK: Duration = Duration::from_millis(100);

/// A step's header, or `None` for the one event that is not a step (a byte count).
/// `update` passes the plugin, so a sweep reads plugin by plugin.
pub(crate) fn header_line(event: &InstallProgress, plugin: Option<&str>) -> Option<String> {
    let header = match event {
        InstallProgress::Resolving { name, index } => format!("Resolving {name} through {index}"),
        InstallProgress::Copying { path } => format!("Copying {path}"),
        InstallProgress::Cloning { url } => format!("Cloning {url}"),
        InstallProgress::Downloading { url, .. } => format!("Downloading {url}"),
        InstallProgress::Building { command } => format!("Building `{command}`"),
        InstallProgress::Downloaded { .. } => return None,
    };
    Some(match plugin {
        Some(plugin) => format!("{plugin}: {header}"),
        None => header,
    })
}

/// The download bar: always [`BAR_CELLS`] cells, filled in eighths and floored, so it never
/// shows more than has arrived and is full only once all of it has. A `received` past
/// `total` is a full bar; a `total` of zero draws an empty one rather than dividing by it.
pub(crate) fn bar_cells(received: u64, total: u64) -> String {
    let eighths = match total {
        0 => 0,
        _ => {
            let filled = u128::from(received.min(total)) * (BAR_CELLS as u128 * 8);
            // At most `BAR_CELLS * 8`, so the narrowing loses nothing.
            (filled / u128::from(total)) as usize
        }
    };
    let (full, part) = (eighths / 8, eighths % 8);
    let mut bar = "█".repeat(full);
    let mut used = full;
    if part > 0 {
        bar.push(EIGHTHS[part - 1]);
        used += 1;
    }
    bar.push_str(&"░".repeat(BAR_CELLS - used));
    bar
}

/// A whole percent, floored like the bar and right-aligned in three columns (`  7%`).
pub(crate) fn percent(received: u64, total: u64) -> String {
    let whole = match total {
        0 => 0,
        _ => u128::from(received.min(total)) * 100 / u128::from(total),
    };
    format!("{whole:>3}%")
}

/// A byte count: whole bytes under 1 KiB, else KiB, MiB or GiB to one rounded decimal. A
/// tarball is capped at 64 MiB; the GiB step is for `self-uninstall`, whose run history
/// can outgrow that.
pub(crate) fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    if bytes < KIB {
        return format!("{bytes} B");
    }
    let tenths = |unit: u64| (u128::from(bytes) * 10 + u128::from(unit / 2)) / u128::from(unit);
    // Rounded rather than floored, so a count just shy of 1 MiB would read `1024.0 KiB`;
    // that is the point at which it is spelled in MiB instead, and likewise for GiB.
    let kib = tenths(KIB);
    if kib < 10 * 1024 {
        return format!("{}.{} KiB", kib / 10, kib % 10);
    }
    let mib = tenths(KIB * KIB);
    if mib < 10 * 1024 {
        return format!("{}.{} MiB", mib / 10, mib % 10);
    }
    let gib = tenths(KIB * KIB * KIB);
    format!("{}.{} GiB", gib / 10, gib % 10)
}

/// An elapsed time: `Ns` under a minute, else `NmSSs`.
pub(crate) fn format_elapsed(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    match secs < 60 {
        true => format!("{secs}s"),
        false => format!("{}m{:02}s", secs / 60, secs % 60),
    }
}

/// What a live line shows, with the clock already read — so [`live_line`] is pure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LiveView {
    /// A step with no total to measure against: a clone or a build.
    Timer(Duration),
    /// A download: the running count, and the length the server stated, if any.
    Bytes { received: u64, total: Option<u64> },
}

/// One live line, two spaces in. `spinner` is the frame to draw, or `None` for the frozen
/// form. A download with a usable total is a bar with its percent and figures, spinner or
/// not; anything else is the spinner beside the figure, and the figure alone once frozen.
pub(crate) fn live_line(view: &LiveView, spinner: Option<char>) -> String {
    let figure = match *view {
        LiveView::Timer(elapsed) => format_elapsed(elapsed),
        // A stated length of zero is no length: it would draw a bar full before a byte came.
        LiveView::Bytes { received, total } => match total.filter(|&total| total > 0) {
            Some(total) => {
                return format!(
                    "  {} {}  {} / {}",
                    bar_cells(received, total),
                    percent(received, total),
                    format_bytes(received),
                    format_bytes(total)
                )
            }
            None => format_bytes(received),
        },
    };
    match spinner {
        Some(glyph) => format!("  {glyph} {figure}"),
        None => format!("  {figure}"),
    }
}

/// The live line a step opens, if it has one. The index lookup and a local copy are over
/// too soon for one to be worth drawing.
fn live_for(event: &InstallProgress) -> Option<Live> {
    match event {
        InstallProgress::Cloning { .. } | InstallProgress::Building { .. } => Some(Live::Timer {
            started: Instant::now(),
        }),
        InstallProgress::Downloading { total, .. } => Some(Live::Bytes {
            received: 0,
            total: *total,
        }),
        InstallProgress::Resolving { .. }
        | InstallProgress::Copying { .. }
        | InstallProgress::Downloaded { .. } => None,
    }
}

/// The live line's state: [`LiveView`] with a start time where it has a clock.
enum Live {
    Timer { started: Instant },
    Bytes { received: u64, total: Option<u64> },
}

impl Live {
    fn view(&self) -> LiveView {
        match *self {
            Live::Timer { started } => LiveView::Timer(started.elapsed()),
            Live::Bytes { received, total } => LiveView::Bytes { received, total },
        }
    }
}

/// The progress writer: stamps the pure lines onto `out`, and owns the ticker that turns
/// the spinner while a clone or a build blocks the thread that would otherwise draw it.
///
/// The ticker and the observer share one [`Screen`] behind one lock, and each draw is one
/// `write_all` under it, so a tick and an event never interleave bytes. [`Progress::finish`]
/// — or the `Drop` that calls it, so an early return cannot leave the ticker running or the
/// cursor mid-line — stops the ticker and freezes the last live line.
pub(crate) struct Progress {
    screen: Arc<Mutex<Screen>>,
    stop: Option<mpsc::Sender<()>>,
    ticker: Option<JoinHandle<()>>,
}

impl Progress {
    /// A writer over stderr. The caller decides whether stderr is a terminal.
    pub(crate) fn stderr() -> Self {
        Self::new(Box::new(io::stderr()))
    }

    fn new(out: Box<dyn Write + Send>) -> Self {
        let screen = Arc::new(Mutex::new(Screen {
            out,
            live: None,
            frame: 0,
            drawn: 0,
            last_draw: Instant::now(),
        }));
        let (stop, stopped) = mpsc::channel::<()>();
        let shared = Arc::clone(&screen);
        // Without a ticker the spinner stands still between events and nothing else
        // changes, so a refused spawn is not worth failing an install over.
        let ticker = thread::Builder::new()
            .name("afkd-progress".into())
            .spawn(move || {
                while let Err(RecvTimeoutError::Timeout) = stopped.recv_timeout(TICK) {
                    lock(&shared).tick();
                }
            })
            .ok();
        Progress {
            screen,
            stop: Some(stop),
            ticker,
        }
    }

    /// Observe one `afkd install` step.
    pub(crate) fn install(&self, event: InstallProgress) {
        lock(&self.screen).observe(None, event);
    }

    /// Observe one step of `plugin`'s `afkd update`.
    pub(crate) fn update(&self, plugin: &str, event: InstallProgress) {
        lock(&self.screen).observe(Some(plugin), event);
    }

    /// Stop the ticker and freeze the last live line, leaving the cursor at the start of a
    /// fresh line for whatever prints next. Idempotent.
    pub(crate) fn finish(&mut self) {
        // Dropping the sender is what ends the ticker's wait; joining it is what makes
        // "nothing is drawn after this returns" true.
        drop(self.stop.take());
        if let Some(ticker) = self.ticker.take() {
            let _ = ticker.join();
        }
        lock(&self.screen).freeze();
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        self.finish();
    }
}

/// The screen's lock, taken even if a panicking holder poisoned it — a progress line is
/// never worth a second panic.
fn lock(screen: &Mutex<Screen>) -> MutexGuard<'_, Screen> {
    screen.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What is on the terminal: the live line, if a step has one, and how wide it was drawn.
struct Screen {
    out: Box<dyn Write + Send>,
    live: Option<Live>,
    /// The spinner frame to draw next.
    frame: usize,
    /// The width of the last live draw still on the cursor's line, padded over by the next.
    drawn: usize,
    last_draw: Instant,
}

impl Screen {
    fn observe(&mut self, plugin: Option<&str>, event: InstallProgress) {
        if let InstallProgress::Downloaded { bytes } = event {
            if let Some(Live::Bytes { received, .. }) = &mut self.live {
                *received = bytes;
                // Throttled to the spinner's cadence; the next tick draws what this skips.
                if self.last_draw.elapsed() >= TICK {
                    self.draw(false);
                }
            }
            return;
        }
        let Some(header) = header_line(&event, plugin) else {
            return;
        };
        self.freeze();
        let _ = writeln!(self.out, "{header}");
        let _ = self.out.flush();
        self.live = live_for(&event);
        self.frame = 0;
        self.draw(false);
    }

    fn tick(&mut self) {
        if self.live.is_some() {
            self.frame = (self.frame + 1) % SPINNER.len();
            self.draw(false);
        }
    }

    /// Draw the live line one last time, without its spinner, and end it.
    fn freeze(&mut self) {
        self.draw(true);
        self.live = None;
    }

    /// Redraw the live line over the previous one, if there is a live line at all.
    fn draw(&mut self, frozen: bool) {
        let Some(view) = self.live.as_ref().map(Live::view) else {
            return;
        };
        let line = live_line(&view, (!frozen).then_some(SPINNER[self.frame]));
        let width = line.width();
        let mut bytes = format!("\r{line}{}", " ".repeat(self.drawn.saturating_sub(width)));
        match frozen {
            true => {
                bytes.push('\n');
                self.drawn = 0;
            }
            false => self.drawn = width,
        }
        // Cosmetic, like every other progress byte: a closed stderr must not fail the verb.
        let _ = self.out.write_all(bytes.as_bytes());
        let _ = self.out.flush();
        self.last_draw = Instant::now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tarball cap (`fetch.rs`'s `MAX_TARBALL_BYTES`): the widest a byte figure gets.
    const CAP: u64 = 64 * 1024 * 1024;

    #[test]
    fn every_phase_has_its_header() {
        let cases = [
            (
                InstallProgress::Resolving {
                    name: "linear".into(),
                    index: "https://afkd.sh/plugins.json".into(),
                },
                "Resolving linear through https://afkd.sh/plugins.json",
            ),
            (
                InstallProgress::Copying {
                    path: "/srv/プラグイン/linear".into(),
                },
                "Copying /srv/プラグイン/linear",
            ),
            (
                InstallProgress::Cloning {
                    url: "https://github.com/example/afkd-linear".into(),
                },
                "Cloning https://github.com/example/afkd-linear",
            ),
            (
                InstallProgress::Downloading {
                    url: "https://example.com/afkd-notify-1.2.0.tar.gz".into(),
                    total: Some(3_565_158),
                },
                "Downloading https://example.com/afkd-notify-1.2.0.tar.gz",
            ),
            (
                InstallProgress::Building {
                    command: "cargo build --release".into(),
                },
                "Building `cargo build --release`",
            ),
        ];
        for (event, want) in &cases {
            assert_eq!(header_line(event, None).as_deref(), Some(*want));
            assert_eq!(
                header_line(event, Some("linear")),
                Some(format!("linear: {want}")),
                "update prefixes the plugin"
            );
        }
        assert_eq!(
            header_line(&InstallProgress::Downloaded { bytes: 65_536 }, None),
            None,
            "a byte count is not a step"
        );
    }

    #[test]
    fn the_bar_is_always_24_cells() {
        let total = 3 * 1024 * 1024;
        let cases = [
            (0, "░".repeat(24)),
            // One 192nd of the total is exactly one eighth of the first cell.
            (total / 192, format!("▏{}", "░".repeat(23))),
            // Just shy of the next eighth still floors to the one before.
            (total / 192 * 2 - 1, format!("▏{}", "░".repeat(23))),
            (total / 2, format!("{}{}", "█".repeat(12), "░".repeat(12))),
            // 44%: 84.48 eighths ⇒ ten full cells and a half.
            (
                total * 44 / 100,
                format!("{}▌{}", "█".repeat(10), "░".repeat(13)),
            ),
            (total - 1, format!("{}▉", "█".repeat(23))),
            (total, "█".repeat(24)),
            (total + 4096, "█".repeat(24)),
        ];
        for (received, want) in &cases {
            let bar = bar_cells(*received, total);
            assert_eq!(&bar, want, "{received} of {total}");
            assert_eq!(bar.chars().count(), 24, "{bar}");
            assert_eq!(bar.width(), 24, "{bar}");
        }
        assert_eq!(bar_cells(10, 0), "░".repeat(24), "no division by zero");
    }

    #[test]
    fn percent_is_whole_and_right_aligned() {
        assert_eq!(percent(0, 3_565_158), "  0%");
        assert_eq!(percent(7, 100), "  7%");
        assert_eq!(percent(1_572_864, 3_565_158), " 44%");
        assert_eq!(
            percent(3_565_157, 3_565_158),
            " 99%",
            "floored, never early"
        );
        assert_eq!(percent(3_565_158, 3_565_158), "100%");
        assert_eq!(percent(CAP, 0), "  0%");
    }

    #[test]
    fn a_download_with_a_total_draws_the_bar() {
        let view = LiveView::Bytes {
            received: 1_572_864,
            total: Some(3_565_158),
        };
        let want = format!(
            "  {}▌{}  44%  1.5 MiB / 3.4 MiB",
            "█".repeat(10),
            "░".repeat(13)
        );
        assert_eq!(live_line(&view, Some('⠹')), want);
        assert_eq!(live_line(&view, None), want, "the bar form has no spinner");
    }

    #[test]
    fn no_total_and_zero_total_draw_the_spinner_form() {
        for total in [None, Some(0)] {
            let view = LiveView::Bytes {
                received: 1_572_864,
                total,
            };
            assert_eq!(live_line(&view, Some('⠼')), "  ⠼ 1.5 MiB", "{total:?}");
            assert_eq!(live_line(&view, None), "  1.5 MiB", "{total:?}");
        }
        let view = LiveView::Timer(Duration::from_secs(72));
        assert_eq!(live_line(&view, Some('⠼')), "  ⠼ 1m12s");
        assert_eq!(live_line(&view, None), "  1m12s");
    }

    #[test]
    fn elapsed_format() {
        for (secs, want) in [
            (0, "0s"),
            (59, "59s"),
            (60, "1m00s"),
            (725, "12m05s"),
            (600, "10m00s"),
        ] {
            assert_eq!(format_elapsed(Duration::from_secs(secs)), want);
        }
        assert_eq!(
            format_elapsed(Duration::from_millis(59_999)),
            "59s",
            "floored"
        );
    }

    #[test]
    fn byte_format() {
        for (bytes, want) in [
            (0, "0 B"),
            (512, "512 B"),
            (1023, "1023 B"),
            (1024, "1.0 KiB"),
            (1_536, "1.5 KiB"),
            (1024 * 1024 - 1, "1.0 MiB"),
            (1_572_864, "1.5 MiB"),
            (CAP, "64.0 MiB"),
            (1024 * 1024 * 1024 - 1, "1.0 GiB"),
            (5 * 1024 * 1024 * 1024 / 2, "2.5 GiB"),
        ] {
            assert_eq!(format_bytes(bytes), want, "{bytes}");
        }
    }

    #[test]
    fn every_live_line_stays_under_60_columns() {
        let views = [
            LiveView::Bytes {
                received: CAP,
                total: Some(CAP),
            },
            LiveView::Bytes {
                received: CAP - 1,
                total: Some(CAP),
            },
            LiveView::Bytes {
                received: CAP,
                total: None,
            },
            // The build's bound, the longest a timer runs.
            LiveView::Timer(Duration::from_secs(600)),
        ];
        for view in &views {
            for spinner in [Some('⠏'), None] {
                let line = live_line(view, spinner);
                assert!(line.width() < 60, "{} columns: {line:?}", line.width());
            }
        }
    }

    /// A `Write` the test can read back while the `Progress` still owns it.
    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Shared {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    #[test]
    fn finish_leaves_the_cursor_on_a_fresh_line() {
        let out = Shared::default();
        let mut progress = Progress::new(Box::new(out.clone()));
        progress.install(InstallProgress::Building {
            command: "sleep 1".into(),
        });
        // Long enough for the ticker to redraw the spinner at least once.
        thread::sleep(TICK * 3);
        progress.finish();
        let text = out.text();

        assert!(text.starts_with("Building `sleep 1`\n\r  ⠋ 0s"), "{text:?}");
        assert!(
            text.matches('\r').count() >= 3,
            "the ticker redrew: {text:?}"
        );
        let (_, last) = text.rsplit_once('\r').expect("a redraw");
        assert_eq!(
            last, "  0s  \n",
            "frozen without its spinner, padded over it: {text:?}"
        );
        assert!(text.ends_with('\n'), "{text:?}");

        thread::sleep(TICK * 2);
        progress.finish();
        drop(progress);
        assert_eq!(out.text(), text, "nothing is drawn after finish");
    }

    #[test]
    fn a_header_freezes_the_previous_live_line_and_pads_over_a_wider_draw() {
        let out = Shared::default();
        let mut progress = Progress::new(Box::new(out.clone()));
        progress.update(
            "notify",
            InstallProgress::Downloading {
                url: "https://example.com/afkd-notify-1.2.0.tar.gz".into(),
                total: None,
            },
        );
        // Whether or not the throttle lets this one draw, the freeze below draws it.
        progress.update("notify", InstallProgress::Downloaded { bytes: 1_572_864 });
        progress.update(
            "notify",
            InstallProgress::Building {
                command: "make".into(),
            },
        );
        progress.finish();
        let text = out.text();

        let lines: Vec<&str> = text.split('\n').collect();
        assert_eq!(
            lines[0],
            "notify: Downloading https://example.com/afkd-notify-1.2.0.tar.gz"
        );
        // Frozen at the last count even when the throttle skipped drawing it live.
        let (_, frozen) = lines[1].rsplit_once('\r').expect("a draw");
        assert_eq!(frozen.trim_end(), "  1.5 MiB", "{text:?}");
        assert_eq!(lines[2], "notify: Building `make`", "{text:?}");
        let (_, last) = lines[3].rsplit_once('\r').expect("a draw");
        assert_eq!(last, "  0s  ", "padded over `  ⠋ 0s`: {text:?}");
    }
}
