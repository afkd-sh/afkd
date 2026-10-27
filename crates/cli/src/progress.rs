//! The live progress `afkd install` and `afkd update` draw on a terminal's stderr: a header
//! per step and under it at most one live line, redrawn in place. The redraw is a bare `\r`
//! padded to the previous width (no `ESC[K`, so `TERM=dumb` renders it), which only works on
//! a line that never wraps: so the live line holds no URL and stays under 60 columns.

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

/// The partial cell at the bar's fill edge, one to seven eighths.
const EIGHTHS: [char; 7] = ['▏', '▎', '▍', '▌', '▋', '▊', '▉'];

/// The spinner's cadence, and the least time between two byte-count redraws.
const TICK: Duration = Duration::from_millis(100);

/// A step's header, or `None` for the one event that is not a step (a byte count).
pub(crate) fn header_line(event: &InstallProgress, plugin: Option<&str>) -> Option<String> {
    let header = match event {
        InstallProgress::Resolving { name, index } => format!("Resolving {name} through {index}"),
        InstallProgress::Copying { path } => format!("Copying {path}"),
        InstallProgress::Cloning { url } => format!("Cloning {url}"),
        InstallProgress::Downloading { url, .. } => format!("Downloading {url}"),
        InstallProgress::Downloaded { .. } => return None,
    };
    Some(match plugin {
        Some(plugin) => format!("{plugin}: {header}"),
        None => header,
    })
}

/// The download bar: [`BAR_CELLS`] cells filled in floored eighths, so it is full only once
/// everything has arrived. A zero `total` draws an empty bar rather than dividing by it.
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

/// A byte count: whole bytes under 1 KiB, else KiB, MiB or GiB to one rounded decimal.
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

/// What a live line shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Live {
    /// A step with no total to measure against: a clone, timed from `started`.
    Timer { started: Instant },
    /// A download: the running count, and the length the server stated, if any.
    Bytes { received: u64, total: Option<u64> },
}

/// One live line as it reads at `now`; `spinner` is the frame to draw, or `None` for the
/// frozen form.
pub(crate) fn live_line(live: &Live, now: Instant, spinner: Option<char>) -> String {
    let figure = match *live {
        Live::Timer { started } => format_elapsed(now.saturating_duration_since(started)),
        // A stated length of zero is no length: it would draw a bar full before a byte came.
        Live::Bytes { received, total } => match total.filter(|&total| total > 0) {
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

/// The progress writer. The ticker and the observer share one [`Screen`] behind one lock,
/// and each draw is one `write_all` under it, so a tick and an event never interleave bytes.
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

    /// Observes one `afkd install` step.
    pub(crate) fn install(&self, event: InstallProgress) {
        lock(&self.screen).observe(None, event);
    }

    /// Observes one step of `plugin`'s `afkd update`.
    pub(crate) fn update(&self, plugin: &str, event: InstallProgress) {
        lock(&self.screen).observe(Some(plugin), event);
    }

    /// Stops the ticker and freezes the last live line. Idempotent.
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
        // The index lookup and a local copy are over too soon to be worth a live line.
        self.live = match event {
            InstallProgress::Cloning { .. } => Some(Live::Timer {
                started: Instant::now(),
            }),
            InstallProgress::Downloading { total, .. } => Some(Live::Bytes { received: 0, total }),
            InstallProgress::Resolving { .. }
            | InstallProgress::Copying { .. }
            | InstallProgress::Downloaded { .. } => None,
        };
        self.frame = 0;
        self.draw(false);
    }

    fn tick(&mut self) {
        if self.live.is_some() {
            self.frame = (self.frame + 1) % SPINNER.len();
            self.draw(false);
        }
    }

    /// Draws the live line one last time, without its spinner, and ends it.
    fn freeze(&mut self) {
        self.draw(true);
        self.live = None;
    }

    fn draw(&mut self, frozen: bool) {
        let Some(live) = &self.live else {
            return;
        };
        let line = live_line(
            live,
            Instant::now(),
            (!frozen).then_some(SPINNER[self.frame]),
        );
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
    fn the_bar_is_always_24_cells_and_its_percent_whole_and_right_aligned() {
        let total = 3 * 1024 * 1024;
        let cases = [
            (0, total, "░".repeat(24), "  0%"),
            // One 192nd of the total is exactly one eighth of the first cell.
            (total / 192, total, format!("▏{}", "░".repeat(23)), "  0%"),
            // Just shy of the next eighth still floors to the one before.
            (
                total / 192 * 2 - 1,
                total,
                format!("▏{}", "░".repeat(23)),
                "  1%",
            ),
            (
                total / 2,
                total,
                format!("{}{}", "█".repeat(12), "░".repeat(12)),
                " 50%",
            ),
            // 84.48 eighths ⇒ ten full cells and a half; 43.99…% floors to 43.
            (
                total * 44 / 100,
                total,
                format!("{}▌{}", "█".repeat(10), "░".repeat(13)),
                " 43%",
            ),
            // Floored, never early.
            (total - 1, total, format!("{}▉", "█".repeat(23)), " 99%"),
            (total, total, "█".repeat(24), "100%"),
            (total + 4096, total, "█".repeat(24), "100%"),
            // No division by zero.
            (10, 0, "░".repeat(24), "  0%"),
        ];
        for (received, total, want, whole) in &cases {
            let bar = bar_cells(*received, *total);
            assert_eq!(&bar, want, "{received} of {total}");
            assert_eq!(bar.chars().count(), 24, "{bar}");
            assert_eq!(bar.width(), 24, "{bar}");
            assert_eq!(percent(*received, *total), *whole, "{received} of {total}");
        }
    }

    #[test]
    fn a_download_with_a_total_draws_the_bar() {
        let view = Live::Bytes {
            received: 1_572_864,
            total: Some(3_565_158),
        };
        let now = Instant::now();
        let want = format!(
            "  {}▌{}  44%  1.5 MiB / 3.4 MiB",
            "█".repeat(10),
            "░".repeat(13)
        );
        assert_eq!(live_line(&view, now, Some('⠹')), want);
        assert_eq!(
            live_line(&view, now, None),
            want,
            "the bar form has no spinner"
        );
    }

    #[test]
    fn no_total_and_zero_total_draw_the_spinner_form() {
        let started = Instant::now();
        for total in [None, Some(0)] {
            let view = Live::Bytes {
                received: 1_572_864,
                total,
            };
            assert_eq!(
                live_line(&view, started, Some('⠼')),
                "  ⠼ 1.5 MiB",
                "{total:?}"
            );
            assert_eq!(live_line(&view, started, None), "  1.5 MiB", "{total:?}");
        }
        let view = Live::Timer { started };
        let now = started + Duration::from_secs(72);
        assert_eq!(live_line(&view, now, Some('⠼')), "  ⠼ 1m12s");
        assert_eq!(live_line(&view, now, None), "  1m12s");
    }

    #[test]
    fn elapsed_and_byte_counts_format() {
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
        let started = Instant::now();
        let views = [
            Live::Bytes {
                received: CAP,
                total: Some(CAP),
            },
            Live::Bytes {
                received: CAP - 1,
                total: Some(CAP),
            },
            Live::Bytes {
                received: CAP,
                total: None,
            },
            Live::Timer { started },
        ];
        // Five times the clone's bound, past the longest a timer runs.
        let now = started + Duration::from_secs(600);
        for view in &views {
            for spinner in [Some('⠏'), None] {
                let line = live_line(view, now, spinner);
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
        progress.install(InstallProgress::Cloning {
            url: "git@forge.internal:plugins/afkd-linear.git".into(),
        });
        // Long enough for the ticker to redraw the spinner at least once.
        thread::sleep(TICK * 3);
        progress.finish();
        let text = out.text();

        assert!(
            text.starts_with("Cloning git@forge.internal:plugins/afkd-linear.git\n\r  ⠋ 0s"),
            "{text:?}"
        );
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
        // The sweep's next plugin, a clone: its header freezes the bar above.
        progress.update(
            "@local/web",
            InstallProgress::Cloning {
                url: "https://git.example.com/afkd-web.git".into(),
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
        assert_eq!(
            lines[2], "@local/web: Cloning https://git.example.com/afkd-web.git",
            "{text:?}"
        );
        let (_, last) = lines[3].rsplit_once('\r').expect("a draw");
        assert_eq!(last, "  0s  ", "padded over `  ⠋ 0s`: {text:?}");
    }
}
