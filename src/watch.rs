//! `aoc watch`: reruns a solution whenever it or its input changes and shows the latest output full-screen

mod desktop;
mod process;
mod ui;

use crate::{Puzzle, Workspace};
use anyhow::{Context, bail};
use notify::{EventKind, RecursiveMode, Watcher};
use process::{GIB, Limiter};
use ratatui::crossterm::event::{
    self as term, Event as TermEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
};
use std::cell::Cell;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{ErrorKind, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

/// Editors often write a file several times per save, so wait for things to settle before rerunning
const DEBOUNCE: Duration = Duration::from_millis(100);
/// Runs at least this long ring the bell and send a desktop notification when they finish
const NOTIFY_AFTER: Duration = Duration::from_secs(5);
const MESSAGE_TTL: Duration = Duration::from_secs(5);
/// Output lines kept per run, older lines are dropped
const MAX_LINES: usize = 20_000;
const FRAME: Duration = Duration::from_millis(16);
/// Refresh rate of the live runtime while a run is going
const TICK: Duration = Duration::from_millis(100);
const LOW_MEMORY_WARNING: u64 = 4 * GIB;

pub struct Options {
    pub mem: Option<MemSize>,
    pub timeout: Option<Duration>,
    pub example: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MemSize {
    Unlimited,
    Bytes(u64),
}

/// Parses sizes like `8G`, `512M` or `1.5GiB` (binary units, bare numbers are GiB) and `none`
pub fn parse_mem_size(arg: &str) -> Result<MemSize, String> {
    let lower = arg.trim().to_ascii_lowercase();
    if matches!(lower.as_str(), "none" | "off" | "unlimited") {
        return Ok(MemSize::Unlimited);
    }

    let invalid = || format!("invalid size {arg:?}, expected something like 8G, 512M or `none`");
    let (number, unit) = split_number(&lower);
    let number: f64 = number.parse().map_err(|_| invalid())?;
    let multiplier: u64 = match unit {
        "k" | "kb" | "kib" => 1 << 10,
        "m" | "mb" | "mib" => 1 << 20,
        "" | "g" | "gb" | "gib" => 1 << 30,
        "t" | "tb" | "tib" => 1 << 40,
        _ => return Err(invalid()),
    };
    let bytes = number * multiplier as f64;
    if bytes < 1.0 {
        return Err("the memory limit must be positive, use `none` to disable it".into());
    }
    Ok(MemSize::Bytes(bytes as u64))
}

/// Parses durations like `30`, `30s`, `500ms`, `5m` or `1h` (bare numbers are seconds)
pub fn parse_timeout(arg: &str) -> Result<Duration, String> {
    let lower = arg.trim().to_ascii_lowercase();
    let invalid = || format!("invalid duration {arg:?}, expected something like 30s or 5m");
    let (number, unit) = split_number(&lower);
    let number: f64 = number.parse().map_err(|_| invalid())?;
    let seconds = match unit {
        "ms" => number / 1000.0,
        "" | "s" | "sec" => number,
        "m" | "min" => number * 60.0,
        "h" => number * 3600.0,
        _ => return Err(invalid()),
    };
    Duration::try_from_secs_f64(seconds)
        .ok()
        .filter(|duration| !duration.is_zero())
        .ok_or_else(|| "the timeout must be positive".into())
}

fn split_number(text: &str) -> (&str, &str) {
    let end = text
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(end);
    (number, unit.trim())
}

pub fn watch(workspace: &Workspace, puzzle: &Puzzle, options: Options) -> anyhow::Result<()> {
    if !std::io::stdout().is_terminal() {
        bail!("`aoc watch` needs an interactive terminal, use `aoc run` instead");
    }

    let solution = workspace.solution_path(puzzle);
    let input = workspace.input_path(puzzle);
    let example = workspace.example_path(puzzle);

    // The directories must exist to be watched, and the files may well be created after we start
    let solution_dir = solution
        .parent()
        .expect("solution path has a year directory");
    let input_dir = input.parent().expect("input path has a year directory");
    for dir in [solution_dir, input_dir] {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }

    let (limit, limit_warning) = match options.mem {
        Some(MemSize::Unlimited) => (None, None),
        Some(MemSize::Bytes(bytes)) => (Some(bytes), None),
        None => match process::default_limit() {
            Ok(bytes) => (
                Some(bytes),
                (bytes < LOW_MEMORY_WARNING)
                    .then(|| format!("default memory limit is only {}", fmt_bytes(bytes))),
            ),
            Err(err) => (
                None,
                Some(format!("no memory limit, cannot read /proc/meminfo: {err}")),
            ),
        },
    };
    let limiter = Limiter::new(limit);

    let (events, rx) = mpsc::channel();

    let targets = [solution.clone(), input.clone(), example.clone()];
    let watch_events = events.clone();
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        let event = match res {
            // Opening a file to read it is reported as an access, don't let that trigger a rerun
            Ok(event) if matches!(event.kind, EventKind::Access(_)) => return,
            Ok(event) if event.paths.iter().any(|path| targets.contains(path)) => {
                Event::FileChanged
            }
            Ok(_) => return,
            Err(err) => Event::WatchError(err.to_string()),
        };
        let _ = watch_events.send(event);
    })
    .context("cannot start the file watcher")?;
    for dir in [solution_dir, input_dir] {
        watcher
            .watch(dir, RecursiveMode::NonRecursive)
            .with_context(|| format!("cannot watch {}", dir.display()))?;
    }

    let term_events = events.clone();
    std::thread::spawn(move || {
        while let Ok(event) = term::read() {
            if term_events.send(Event::Terminal(event)).is_err() {
                break;
            }
        }
    });

    let mut app = App {
        root: workspace.root.clone(),
        puzzle: puzzle.clone(),
        solution,
        input,
        example,
        limiter,
        limit_warning,
        timeout: options.timeout,
        mode: if options.example {
            InputMode::Example
        } else {
            InputMode::Puzzle
        },
        events,
        next_id: 0,
        current: None,
        previous: None,
        baselines: [None, None],
        started_hash: None,
        change_seen: None,
        waiting_for_solution: false,
        scroll: None,
        view: Cell::new((80, 24)),
        message: None,
        quit: false,
    };

    let mut terminal = ratatui::try_init().context("cannot set up the terminal")?;
    let _restore = RestoreTerminal;

    app.start_run();

    let mut dirty = true;
    let mut last_draw = Instant::now() - FRAME;
    while !app.quit {
        let now = Instant::now();
        if dirty && now >= last_draw + FRAME {
            terminal
                .draw(|frame| app.view.set(ui::draw(frame, &app)))
                .context("cannot draw to the terminal")?;
            last_draw = now;
            dirty = false;
        }

        let mut wait = app.next_wakeup(now);
        if dirty {
            wait = wait.min((last_draw + FRAME).saturating_duration_since(now));
        }
        match rx.recv_timeout(wait) {
            Ok(event) => {
                app.handle(event);
                // Drain what's queued (fast output arrives line by line) before drawing again
                for event in rx.try_iter().take(10_000) {
                    app.handle(event);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        app.tick(Instant::now());
        dirty = true;
    }

    Ok(())
}

struct RestoreTerminal;

impl Drop for RestoreTerminal {
    fn drop(&mut self) {
        ratatui::restore();
    }
}

pub enum Event {
    FileChanged,
    WatchError(String),
    Terminal(TermEvent),
    Output {
        run: u64,
        line: String,
    },
    OutputDone {
        run: u64,
    },
    Exited {
        run: u64,
        at: Instant,
        status: Option<ExitStatus>,
        peak_rss: Option<u64>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum InputMode {
    Puzzle,
    Example,
}

impl InputMode {
    fn index(self) -> usize {
        self as usize
    }

    fn toggled(self) -> Self {
        match self {
            InputMode::Puzzle => InputMode::Example,
            InputMode::Example => InputMode::Puzzle,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopReason {
    User,
    Restart,
    Timeout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Success,
    Failed(i32),
    Crashed(i32),
    OutOfMemory,
    StackOverflow,
    Stopped(StopReason),
    /// waiting for the process failed, which shouldn't happen for our own child
    Lost,
}

impl Outcome {
    fn describe(self, elapsed: Duration, limiter: Limiter) -> String {
        let elapsed = fmt_duration(elapsed);
        match self {
            Outcome::Success => format!("done in {elapsed}"),
            Outcome::Failed(code) => format!("exited with code {code} after {elapsed}"),
            Outcome::Crashed(signal) => {
                format!("crashed with {} after {elapsed}", signal_name(signal))
            }
            Outcome::OutOfMemory => match limiter.bytes() {
                Some(limit) => {
                    format!("out of memory after {elapsed} (limit {})", fmt_bytes(limit))
                }
                None => format!("out of memory after {elapsed}"),
            },
            Outcome::StackOverflow => format!("stack overflow after {elapsed}"),
            Outcome::Stopped(StopReason::User) => format!("stopped after {elapsed}"),
            Outcome::Stopped(StopReason::Restart) => format!("restarted after {elapsed}"),
            Outcome::Stopped(StopReason::Timeout) => format!("timed out after {elapsed}"),
            Outcome::Lost => format!("lost track of the process after {elapsed}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Severity {
    Info,
    Warning,
    Error,
}

struct Message {
    text: String,
    severity: Severity,
    shown_at: Instant,
}

/// A run's output, keeping the last [`MAX_LINES`] lines. Line indices count dropped lines too.
#[derive(Debug, Default, Clone)]
struct Output {
    lines: Vec<String>,
    dropped: usize,
}

impl Output {
    fn push(&mut self, line: String) {
        self.lines.push(line);
        // Drop in batches so we don't shift the whole buffer on every line
        if self.lines.len() >= MAX_LINES + MAX_LINES / 4 {
            let excess = self.lines.len() - MAX_LINES;
            self.lines.drain(..excess);
            self.dropped += excess;
        }
    }

    fn get(&self, index: usize) -> Option<&str> {
        let index = index.checked_sub(self.dropped)?;
        self.lines.get(index).map(String::as_str)
    }

    fn total(&self) -> usize {
        self.dropped + self.lines.len()
    }

    fn is_empty(&self) -> bool {
        self.total() == 0
    }

    fn last_nonempty(&self) -> Option<&str> {
        self.lines
            .iter()
            .rev()
            .map(|line| line.trim())
            .find(|line| !line.is_empty())
    }

    fn tail_contains(&self, needle: &str) -> bool {
        self.lines
            .iter()
            .rev()
            .take(5)
            .any(|line| line.contains(needle))
    }
}

struct Exit {
    at: Instant,
    status: Option<ExitStatus>,
    peak_rss: Option<u64>,
}

struct Run {
    id: u64,
    pid: libc::pid_t,
    mode: InputMode,
    started: Instant,
    input_missing: bool,
    output: Output,
    /// Output of the previous completed run with the same input, to highlight changed lines
    compare_to: Option<Arc<Output>>,
    exit: Option<Exit>,
    output_done: bool,
    /// Set when we killed the run
    stop: Option<StopReason>,
    /// Whether completion (baseline, notification) has been handled
    finalized: bool,
}

impl Run {
    fn finished(&self) -> bool {
        self.exit.is_some() && self.output_done
    }

    fn elapsed(&self, now: Instant) -> Duration {
        let end = self.exit.as_ref().map_or(now, |exit| exit.at);
        end.saturating_duration_since(self.started)
    }

    fn outcome(&self, limiter: Limiter) -> Option<Outcome> {
        use std::os::unix::process::ExitStatusExt;

        if !self.finished() {
            return None;
        }
        if let Some(reason) = self.stop {
            return Some(Outcome::Stopped(reason));
        }
        let Some(status) = self.exit.as_ref()?.status else {
            return Some(Outcome::Lost);
        };

        Some(if status.success() {
            Outcome::Success
        } else if let Some(code) = status.code() {
            Outcome::Failed(code)
        } else {
            let signal = status.signal().unwrap_or(0);
            // Rust's allocation failure handler prints this before aborting, which is how RLIMIT_AS shows up.
            // In a memory-limited cgroup the kernel's OOM killer sends SIGKILL instead.
            let cgroup_oom = signal == libc::SIGKILL && matches!(limiter, Limiter::Cgroup(_));
            if cgroup_oom || self.output.tail_contains("memory allocation of") {
                Outcome::OutOfMemory
            } else if self.output.tail_contains("has overflowed its stack") {
                Outcome::StackOverflow
            } else {
                Outcome::Crashed(signal)
            }
        })
    }

    /// Whether the line at `index` differs from the previous completed run
    fn is_changed(&self, index: usize) -> bool {
        self.compare_to
            .as_ref()
            .is_some_and(|base| base.get(index) != self.output.get(index))
    }

    fn changed_lines(&self) -> Option<usize> {
        let base = self.compare_to.as_ref()?;
        let total = base.total().max(self.output.total());
        Some((0..total).filter(|&index| self.is_changed(index)).count())
    }
}

struct App {
    root: PathBuf,
    puzzle: Puzzle,
    solution: PathBuf,
    input: PathBuf,
    example: PathBuf,
    limiter: Limiter,
    limit_warning: Option<String>,
    timeout: Option<Duration>,
    mode: InputMode,
    events: Sender<Event>,
    next_id: u64,
    current: Option<Run>,
    /// The run before `current`, shown dimmed until `current` prints something
    previous: Option<Run>,
    /// Output of the last completed run per input mode
    baselines: [Option<Arc<Output>>; 2],
    /// Hash of the solution and input the current run started with
    started_hash: Option<u64>,
    /// When the last relevant file change was seen, for debouncing
    change_seen: Option<Instant>,
    waiting_for_solution: bool,
    /// First visible output row, `None` follows the end of the output
    scroll: Option<usize>,
    /// Size of the output area as of the last draw (text columns, rows)
    view: Cell<(usize, usize)>,
    message: Option<Message>,
    quit: bool,
}

impl App {
    fn input_path(&self) -> &Path {
        match self.mode {
            InputMode::Puzzle => &self.input,
            InputMode::Example => &self.example,
        }
    }

    /// `path` relative to the AoC root, for display
    fn rel(&self, path: &Path) -> String {
        path.strip_prefix(&self.root)
            .unwrap_or(path)
            .display()
            .to_string()
    }

    fn show(&mut self, severity: Severity, text: impl Into<String>) {
        self.message = Some(Message {
            text: text.into(),
            severity,
            shown_at: Instant::now(),
        });
    }

    fn inputs_hash(&self) -> Option<u64> {
        let source = std::fs::read(&self.solution).ok()?;
        let input = std::fs::read(self.input_path()).unwrap_or_default();
        Some(hash_inputs(&source, &input, self.mode))
    }

    fn start_run(&mut self) {
        let source = match std::fs::read(&self.solution) {
            Ok(source) => source,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                self.waiting_for_solution = true;
                self.started_hash = None;
                return;
            }
            Err(err) => {
                let text = format!("cannot read {}: {err}", self.rel(&self.solution));
                self.show(Severity::Error, text);
                return;
            }
        };
        self.waiting_for_solution = false;

        // Some solutions have their input hardcoded, so a missing input file isn't fatal
        let (input, input_missing) = match std::fs::read(self.input_path()) {
            Ok(input) => (input, false),
            Err(err) if err.kind() == ErrorKind::NotFound => (Vec::new(), true),
            Err(err) => {
                let text = format!("cannot read {}: {err}", self.rel(self.input_path()));
                self.show(Severity::Error, text);
                return;
            }
        };
        self.started_hash = Some(hash_inputs(&source, &input, self.mode));

        // Only one run at a time
        self.stop(StopReason::Restart);

        self.next_id += 1;
        let id = self.next_id;
        let pid = match process::spawn(id, &self.solution, input, self.limiter, &self.events) {
            Ok(pid) => pid,
            Err(err) => {
                self.show(Severity::Error, format!("{err:#}"));
                return;
            }
        };

        let run = Run {
            id,
            pid,
            mode: self.mode,
            started: Instant::now(),
            input_missing,
            output: Output::default(),
            compare_to: self.baselines[self.mode.index()].clone(),
            exit: None,
            output_done: false,
            stop: None,
            finalized: false,
        };
        // Keep the last run that printed something to show until the new one does
        if let Some(old) = self.current.replace(run)
            && !old.output.is_empty()
        {
            self.previous = Some(old);
        }
        self.scroll = None;
    }

    fn stop(&mut self, reason: StopReason) {
        if let Some(run) = &mut self.current
            && run.exit.is_none()
            && run.stop.is_none()
        {
            process::kill_group(run.pid);
            run.stop = Some(reason);
        }
    }

    fn run_mut(&mut self, id: u64) -> Option<&mut Run> {
        [self.current.as_mut(), self.previous.as_mut()]
            .into_iter()
            .flatten()
            .find(|run| run.id == id)
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::FileChanged => self.change_seen = Some(Instant::now()),
            Event::WatchError(err) => self.show(Severity::Error, format!("file watcher: {err}")),
            Event::Terminal(TermEvent::Key(key)) if key.kind == KeyEventKind::Press => {
                self.on_key(key);
            }
            Event::Terminal(_) => {}
            Event::Output { run, line } => {
                if let Some(run) = self.run_mut(run) {
                    run.output.push(line);
                }
            }
            Event::OutputDone { run } => {
                if let Some(run) = self.run_mut(run) {
                    run.output_done = true;
                }
                self.finalize_current();
            }
            Event::Exited {
                run,
                at,
                status,
                peak_rss,
            } => {
                if let Some(run) = self.run_mut(run) {
                    run.exit = Some(Exit {
                        at,
                        status,
                        peak_rss,
                    });
                }
                self.finalize_current();
            }
        }
    }

    /// Handles the current run completing: records its output for comparison and notifies about long runs
    fn finalize_current(&mut self) {
        let Some(run) = &mut self.current else { return };
        if run.finalized || !run.finished() {
            return;
        }
        run.finalized = true;

        if run.stop.is_none() {
            self.baselines[run.mode.index()] = Some(Arc::new(run.output.clone()));
        }

        let elapsed = run.elapsed(Instant::now());
        let stopped_by_user = matches!(run.stop, Some(StopReason::User | StopReason::Restart));
        if elapsed >= NOTIFY_AFTER && !stopped_by_user {
            let outcome = run.outcome(self.limiter).expect("run is finished");
            let summary = format!(
                "{} day {}: {}",
                self.puzzle.year,
                self.puzzle.day,
                outcome.describe(elapsed, self.limiter)
            );
            let body = run.output.last_nonempty().unwrap_or_default().to_owned();
            desktop::notify(summary, body);
        }
    }

    fn on_key(&mut self, key: KeyEvent) {
        let (_, height) = self.view.get();
        let page = height.max(2) as isize - 1;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c') if ctrl => self.quit = true,
            KeyCode::Char('d') if ctrl => self.scroll_by(page / 2),
            KeyCode::Char('u') if ctrl => self.scroll_by(-page / 2),
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('r') => self.start_run(),
            KeyCode::Char('x') => self.stop(StopReason::User),
            KeyCode::Char('e') => {
                self.mode = self.mode.toggled();
                self.start_run();
            }
            KeyCode::Char('c') => self.copy(false),
            KeyCode::Char('C') => self.copy(true),
            KeyCode::Char('j') | KeyCode::Down => self.scroll_by(1),
            KeyCode::Char('k') | KeyCode::Up => self.scroll_by(-1),
            KeyCode::PageDown | KeyCode::Char(' ') => self.scroll_by(page),
            KeyCode::PageUp => self.scroll_by(-page),
            KeyCode::Char('g') | KeyCode::Home => self.scroll_by(-isize::MAX),
            KeyCode::Char('G') | KeyCode::End => self.scroll = None,
            _ => {}
        }
    }

    fn scroll_by(&mut self, delta: isize) {
        let (width, height) = self.view.get();
        let Some((run, _)) = self.shown() else { return };
        let max_top = ui::total_rows(&run.output, width).saturating_sub(height);
        let top = self.scroll.unwrap_or(max_top).min(max_top);
        let top = top.saturating_add_signed(delta).min(max_top);
        // Scrolling back to the end resumes following new output
        self.scroll = (top < max_top).then_some(top);
    }

    /// Copies the answer (the last word of the last line) or the whole last line
    fn copy(&mut self, whole_line: bool) {
        let Some(line) = self.shown().and_then(|(run, _)| run.output.last_nonempty()) else {
            self.show(Severity::Warning, "nothing to copy");
            return;
        };
        let text = if whole_line {
            line
        } else {
            line.split_whitespace().last().unwrap_or(line)
        }
        .to_owned();

        let via = desktop::copy_to_clipboard(&text);
        let preview: String = if text.chars().count() > 40 {
            text.chars().take(39).chain(['…']).collect()
        } else {
            text
        };
        self.show(Severity::Info, format!("copied {preview:?} via {via}"));
    }

    /// The run whose output is on screen, and whether it is a dimmed earlier run
    fn shown(&self) -> Option<(&Run, bool)> {
        match (&self.current, &self.previous) {
            (Some(current), Some(previous)) if current.output.is_empty() && !current.finished() => {
                Some((previous, true))
            }
            (Some(current), _) => Some((current, false)),
            (None, previous) => previous.as_ref().map(|run| (run, true)),
        }
    }

    fn tick(&mut self, now: Instant) {
        if let Some(seen) = self.change_seen
            && now.duration_since(seen) >= DEBOUNCE
        {
            self.change_seen = None;
            if self
                .inputs_hash()
                .is_some_and(|hash| Some(hash) != self.started_hash)
            {
                self.start_run();
            }
        }

        if let (Some(timeout), Some(run)) = (self.timeout, &self.current)
            && run.exit.is_none()
            && run.elapsed(now) >= timeout
        {
            self.stop(StopReason::Timeout);
        }

        if self
            .message
            .as_ref()
            .is_some_and(|message| now.duration_since(message.shown_at) >= MESSAGE_TTL)
        {
            self.message = None;
        }
    }

    /// How long the event loop may sleep before something on screen needs updating
    fn next_wakeup(&self, now: Instant) -> Duration {
        if let Some(seen) = self.change_seen {
            return (seen + DEBOUNCE).saturating_duration_since(now);
        }
        if self.current.as_ref().is_some_and(|run| !run.finished()) {
            return TICK;
        }
        Duration::from_millis(500)
    }
}

fn hash_inputs(source: &[u8], input: &[u8], mode: InputMode) -> u64 {
    let mut hasher = DefaultHasher::new();
    source.hash(&mut hasher);
    input.hash(&mut hasher);
    mode.hash(&mut hasher);
    hasher.finish()
}

fn signal_name(signal: i32) -> String {
    let name = match signal {
        libc::SIGABRT => "SIGABRT",
        libc::SIGBUS => "SIGBUS",
        libc::SIGFPE => "SIGFPE",
        libc::SIGILL => "SIGILL",
        libc::SIGINT => "SIGINT",
        libc::SIGKILL => "SIGKILL",
        libc::SIGPIPE => "SIGPIPE",
        libc::SIGSEGV => "SIGSEGV",
        libc::SIGTERM => "SIGTERM",
        libc::SIGTRAP => "SIGTRAP",
        _ => return format!("signal {signal}"),
    };
    name.to_owned()
}

fn fmt_duration(duration: Duration) -> String {
    let millis = duration.as_millis();
    if millis < 1000 {
        format!("{millis}ms")
    } else if millis < 60_000 && duration.subsec_millis() == 0 {
        format!("{}s", duration.as_secs())
    } else if millis < 60_000 {
        format!("{:.2}s", duration.as_secs_f64())
    } else {
        let secs = duration.as_secs();
        format!("{}m{:02}s", secs / 60, secs % 60)
    }
}

/// Like [`fmt_duration`] but with one decimal, so the live timer doesn't flicker
fn fmt_running(duration: Duration) -> String {
    if duration < Duration::from_secs(1) {
        format!("{}ms", duration.as_millis() / 100 * 100)
    } else if duration < Duration::from_secs(60) {
        format!("{:.1}s", duration.as_secs_f64())
    } else {
        fmt_duration(duration)
    }
}

fn fmt_bytes(bytes: u64) -> String {
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= 1 << 20 {
        format!("{} MiB", bytes >> 20)
    } else {
        format!("{} KiB", bytes >> 10)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_memory_sizes() {
        assert_eq!(parse_mem_size("8G"), Ok(MemSize::Bytes(8 * GIB)));
        assert_eq!(parse_mem_size("8"), Ok(MemSize::Bytes(8 * GIB)));
        assert_eq!(parse_mem_size("1.5GiB"), Ok(MemSize::Bytes(3 * GIB / 2)));
        assert_eq!(parse_mem_size("512m"), Ok(MemSize::Bytes(512 << 20)));
        assert_eq!(parse_mem_size("512 MB"), Ok(MemSize::Bytes(512 << 20)));
        assert_eq!(parse_mem_size("none"), Ok(MemSize::Unlimited));
        assert!(parse_mem_size("0").is_err());
        assert!(parse_mem_size("lots").is_err());
        assert!(parse_mem_size("8X").is_err());
    }

    #[test]
    fn parses_timeouts() {
        assert_eq!(parse_timeout("30"), Ok(Duration::from_secs(30)));
        assert_eq!(parse_timeout("30s"), Ok(Duration::from_secs(30)));
        assert_eq!(parse_timeout("1.5m"), Ok(Duration::from_secs(90)));
        assert_eq!(parse_timeout("250ms"), Ok(Duration::from_millis(250)));
        assert!(parse_timeout("0").is_err());
        assert!(parse_timeout("soon").is_err());
    }

    #[test]
    fn formats_durations() {
        assert_eq!(fmt_duration(Duration::from_millis(42)), "42ms");
        assert_eq!(fmt_duration(Duration::from_millis(1234)), "1.23s");
        assert_eq!(fmt_duration(Duration::from_secs(30)), "30s");
        assert_eq!(fmt_duration(Duration::from_secs(123)), "2m03s");
        assert_eq!(fmt_running(Duration::from_millis(3250)), "3.2s");
    }

    #[test]
    fn output_keeps_absolute_indices_when_dropping_lines() {
        let mut output = Output::default();
        for i in 0..MAX_LINES + MAX_LINES / 4 {
            output.push(i.to_string());
        }
        assert_eq!(output.lines.len(), MAX_LINES);
        assert_eq!(output.get(0), None);
        assert_eq!(
            output.get(output.dropped),
            Some(output.dropped.to_string().as_str())
        );
        assert_eq!(output.total(), MAX_LINES + MAX_LINES / 4);
    }
}
