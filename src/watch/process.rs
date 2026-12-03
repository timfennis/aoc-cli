//! Spawning solution runs under a memory limit, in their own process group, and reaping them

use super::Event;
use anyhow::Context;
use std::io::{self, BufRead, BufReader, ErrorKind, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::Instant;

pub const GIB: u64 = 1 << 30;

/// Runs get a lower CPU priority so the editor stays responsive during heavy runs
pub const NICENESS: i32 = 10;

const TAB_WIDTH: usize = 4;

/// How runs are kept from exhausting the machine's memory
#[derive(Debug, Clone, Copy)]
pub enum Limiter {
    /// A transient systemd scope with `MemoryMax`: limits real memory and the kernel OOM-kills only the run
    Cgroup(u64),
    /// `RLIMIT_AS`: limits virtual address space, the fallback when systemd isn't available
    Rlimit(u64),
    Unlimited,
}

impl Limiter {
    pub fn new(bytes: Option<u64>) -> Self {
        match bytes {
            None => Limiter::Unlimited,
            Some(bytes) if cgroup_available(bytes) => Limiter::Cgroup(bytes),
            Some(bytes) => Limiter::Rlimit(bytes),
        }
    }

    pub fn bytes(self) -> Option<u64> {
        match self {
            Limiter::Cgroup(bytes) | Limiter::Rlimit(bytes) => Some(bytes),
            Limiter::Unlimited => None,
        }
    }
}

/// `min(total / 2, available * 3/4)`, so a run can neither take most of the machine nor push it into swap
pub fn default_limit() -> io::Result<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo")?;
    let field = |name: &str| {
        meminfo
            .lines()
            .find_map(|line| {
                let value = line.strip_prefix(name)?.strip_prefix(':')?;
                value.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()
            })
            .map(|kib| kib * 1024)
            .ok_or_else(|| {
                io::Error::new(
                    ErrorKind::InvalidData,
                    format!("{name} missing from /proc/meminfo"),
                )
            })
    };

    let total = field("MemTotal")?;
    let available = field("MemAvailable")?;
    Ok((total / 2).min(available / 4 * 3))
}

fn systemd_run(bytes: u64) -> Command {
    let mut cmd = Command::new("systemd-run");
    cmd.args(["--user", "--scope", "--quiet", "--collect"])
        .arg(format!("--property=MemoryMax={bytes}"))
        // Without this the run could still drive the machine into swap thrashing
        .arg("--property=MemorySwapMax=0")
        .arg("--");
    cmd
}

/// Whether the user's systemd instance can put runs in a memory-limited scope
fn cgroup_available(bytes: u64) -> bool {
    // SAFETY: getuid has no preconditions and cannot fail
    let uid = unsafe { libc::getuid() };
    // Without a delegated memory controller systemd accepts MemoryMax but cannot enforce it
    let delegated = std::fs::read_to_string(format!(
        "/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/cgroup.subtree_control"
    ))
    .is_ok_and(|controllers| controllers.split_whitespace().any(|c| c == "memory"));

    delegated
        && systemd_run(bytes)
            .arg("true")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
}

/// Starts `ndc <solution>` with `input` on stdin. Output and the exit arrive as [`Event`]s tagged with `id`.
///
/// Must be called from the main thread: the run is killed when the thread that spawned it exits.
pub fn spawn(
    id: u64,
    solution: &Path,
    input: Vec<u8>,
    limiter: Limiter,
    events: &Sender<Event>,
) -> anyhow::Result<libc::pid_t> {
    // stdout and stderr share one pipe so their lines stay in order
    let (reader, writer) = io::pipe().context("cannot create output pipe")?;

    let mut cmd = match limiter {
        Limiter::Cgroup(bytes) => {
            let mut cmd = systemd_run(bytes);
            cmd.arg("ndc");
            cmd
        }
        Limiter::Rlimit(_) | Limiter::Unlimited => Command::new("ndc"),
    };
    cmd.arg(solution)
        .current_dir(solution.parent().unwrap_or(Path::new(".")))
        .stdin(Stdio::piped())
        .stdout(writer.try_clone().context("cannot clone output pipe")?)
        .stderr(writer)
        // pgid = pid, so killing the group also takes down anything the run started
        .process_group(0);

    let address_space = match limiter {
        Limiter::Rlimit(bytes) => Some(bytes),
        Limiter::Cgroup(_) | Limiter::Unlimited => None,
    };
    let parent = std::process::id() as libc::pid_t;
    // SAFETY: the closure only makes async-signal-safe syscalls
    unsafe {
        cmd.pre_exec(move || prepare_child(parent, address_space));
    }

    let mut child = cmd
        .spawn()
        .context("failed to start ndc, is it installed and on your PATH?")?;
    // The Command holds copies of the pipe's write end; the reader only sees EOF once they're closed
    drop(cmd);

    let pid = child.id() as libc::pid_t;

    let mut stdin = child.stdin.take().expect("stdin is piped");
    thread::spawn(move || {
        // A run that exits early or never reads its input makes this fail with a broken pipe, which is fine
        let _ = stdin.write_all(&input);
    });

    let output = events.clone();
    thread::spawn(move || {
        let mut reader = BufReader::new(reader);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let line = sanitize(&String::from_utf8_lossy(&buf));
                    if output.send(Event::Output { run: id, line }).is_err() {
                        return;
                    }
                }
            }
        }
        let _ = output.send(Event::OutputDone { run: id });
    });

    let exit = events.clone();
    thread::spawn(move || {
        let (status, peak_rss) = reap(pid);
        let _ = exit.send(Event::Exited {
            run: id,
            at: Instant::now(),
            status,
            peak_rss,
        });
    });

    // Dropping a Child neither kills nor waits for it; the thread above reaps it
    drop(child);
    Ok(pid)
}

/// Runs in the forked child just before exec
fn prepare_child(parent: libc::pid_t, address_space: Option<u64>) -> io::Result<()> {
    // SAFETY: plain syscalls on the current process
    unsafe {
        #[cfg(target_os = "linux")]
        {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(io::Error::last_os_error());
            }
            // The parent may have exited before the death signal was armed
            if libc::getppid() != parent {
                libc::_exit(1);
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = parent;

        // Best effort: running at normal priority is no reason to fail the run
        libc::setpriority(libc::PRIO_PROCESS, 0, NICENESS);

        if let Some(bytes) = address_space {
            let limit = libc::rlimit {
                rlim_cur: bytes as libc::rlim_t,
                rlim_max: bytes as libc::rlim_t,
            };
            if libc::setrlimit(libc::RLIMIT_AS, &limit) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

/// Waits for the process and returns its exit status and peak resident memory in bytes
fn reap(pid: libc::pid_t) -> (Option<ExitStatus>, Option<u64>) {
    let mut status = 0;
    // SAFETY: rusage is plain old data, all zeroes is a valid value
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    loop {
        // SAFETY: both pointers are valid for the duration of the call
        let reaped = unsafe { libc::wait4(pid, &mut status, 0, &mut usage) };
        if reaped == pid {
            break;
        }
        if reaped == -1 && io::Error::last_os_error().kind() == ErrorKind::Interrupted {
            continue;
        }
        return (None, None);
    }

    // ru_maxrss is in KiB on Linux and in bytes on macOS
    let factor = if cfg!(target_os = "macos") { 1 } else { 1024 };
    let peak = u64::try_from(usage.ru_maxrss).ok().map(|rss| rss * factor);
    (Some(ExitStatus::from_raw(status)), peak)
}

/// SIGKILLs the run's whole process group
pub fn kill_group(pid: libc::pid_t) {
    // SAFETY: kill has no memory safety preconditions. The pid is only reused once the waiter thread
    // has reaped it, and callers only kill runs whose exit hasn't been reported yet.
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
}

/// Makes a line of program output safe to draw: drops escape sequences and control characters,
/// expands tabs, and keeps only what a carriage return would leave visible
pub fn sanitize(raw: &str) -> String {
    let line = raw.strip_suffix('\n').unwrap_or(raw);
    let line = line.strip_suffix('\r').unwrap_or(line);
    // Progress output redraws the line with `\r`; only the text after the last one remains visible
    let line = line.rsplit('\r').next().unwrap_or(line);

    let mut out = String::with_capacity(line.len());
    let mut column = 0;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.next() {
                // CSI: parameters up to a final byte in @..=~
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC: terminated by BEL or ESC \
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\x07' || (c == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\t' => {
                let spaces = TAB_WIDTH - column % TAB_WIDTH;
                out.extend(std::iter::repeat_n(' ', spaces));
                column += spaces;
            }
            c if c.is_control() => {}
            c => {
                out.push(c);
                column += 1;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_newlines_and_colors() {
        assert_eq!(sanitize("hello\n"), "hello");
        assert_eq!(sanitize("crlf\r\n"), "crlf");
        assert_eq!(sanitize("\x1b[1;31mred\x1b[0m text\n"), "red text");
        assert_eq!(sanitize("\x1b]0;title\x07after"), "after");
        assert_eq!(sanitize("\x1b]8;;http://x\x1b\\link"), "link");
    }

    #[test]
    fn sanitize_keeps_text_after_carriage_return() {
        assert_eq!(sanitize("10%\r50%\r100%\n"), "100%");
    }

    #[test]
    fn sanitize_expands_tabs() {
        assert_eq!(sanitize("a\tb"), "a   b");
        assert_eq!(sanitize("abcd\te"), "abcd    e");
        assert_eq!(sanitize("bell\x07"), "bell");
    }
}
