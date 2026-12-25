//! Runs a command to completion (design §5.2, P2-1): a workflow stage's
//! command through [`run`], or an already built [`Command`] through
//! `run_cancellable` for a caller that may have to take it back.
//!
//! Its own module rather than a private helper in `engine.rs` because
//! P2-2's `poll` stage kind needs exactly this runner, just invoked
//! repeatedly on an interval — the only difference between the two kinds
//! is what they do with the result, not how the command is run.
//!
//! Deliberately knows nothing about tasks, stages, or the database: it
//! takes a command and a working directory and reports what happened.
//!
//! The command inherits the daemon's environment wholesale, like every
//! other subprocess this codebase spawns (`adapter/claude.rs`,
//! `worktree.rs`) — a stage command is operator-authored YAML, trusted the
//! same way the daemon's own configuration is. The stage's `env:` and the
//! engine's `CHOCO_*` variables are layered on top of that inheritance
//! (#101); they are set as environment variables and never spliced into a
//! string, so text an agent wrote cannot be parsed by a shell. Output is buffered in full
//! before any cap is applied, so a command that prints without bound is
//! bounded only by memory; that is the same exposure `worktree.rs` already
//! carries, and streaming it would mean draining both pipes by hand for
//! every command.

use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::watch;

use crate::proc_table::ProcEntry;
use crate::workflow_def::ShellCommand;

/// What a command did. Note this is the *success* type even when the
/// command failed: a nonzero exit is a normal, expected result that the
/// caller maps to an `error` outcome, not an error in running it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellOutcome {
    /// `None` when the child was killed by a signal rather than exiting on
    /// its own — including the kill this module performs on `timed_out`.
    /// Never treated as success.
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub duration: Duration,
    pub timed_out: bool,
    /// The command timed out, a SIGKILL of its process group was attempted,
    /// and this module then did not see the command and its output finish:
    /// collecting them failed, or had not completed [`REAP_GRACE`] later.
    ///
    /// Deliberately "did not see it finish" rather than "did not exit":
    /// neither case says why, and something may still be running. Only ever
    /// set alongside `timed_out`.
    pub escaped: bool,
}

impl ShellOutcome {
    /// Exit code 0 and only exit code 0 (§5.2). A timed-out or
    /// signal-killed child has no exit code and is never a success.
    pub fn succeeded(&self) -> bool {
        self.exit_code == Some(0)
    }
}

#[derive(Debug)]
pub enum ShellError {
    /// The command could not be started at all — no `sh` on PATH, or a
    /// `script_file` that isn't executable (`EACCES`, the "forgot
    /// `chmod +x`" case). Distinct from a command that ran and failed.
    Spawn(std::io::Error),
    /// Reading the child's stdout/stderr failed partway through.
    Io(std::io::Error),
}

impl std::fmt::Display for ShellError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ShellError::Spawn(err) => write!(f, "failed to start command: {err}"),
            ShellError::Io(err) => write!(f, "failed to read command output: {err}"),
        }
    }
}

impl std::error::Error for ShellError {}

/// How long to wait, after a timed-out command, for the command to exit and
/// its output to close. Bounded so that a wait which does not complete cannot
/// take the task down with it.
const REAP_GRACE: Duration = Duration::from_secs(5);

/// Kills a command's whole process group when dropped, unless disarmed.
///
/// `Command::kill_on_drop` only signals the process the daemon spawned. An
/// inline command is `sh -c "<line>"`, so for anything that isn't a single
/// leaf process — a pipeline, `make && npm test`, a script that backgrounds
/// work — the grandchildren survive and keep running in the task's working
/// directory. The stage meanwhile reports `error`, and a workflow with
/// `on: { error: <self> }` and a `loop_guard` promptly starts another copy
/// on top of the first.
///
/// Paired with `Command::process_group(0)`, which makes the child a group
/// leader whose pgid equals its pid.
struct ProcessGroup(Option<u32>);

impl ProcessGroup {
    fn armed(pid: Option<u32>) -> Self {
        // `None` means the child already exited and tokio reaped it, so
        // there is no group left to signal.
        ProcessGroup(pid)
    }

    /// Signals the group now, and stops the drop path from signalling it a
    /// second time.
    fn kill(&mut self) {
        if let Some(pid) = self.0.take() {
            // Classified and logged inside; a shell stage has no note to
            // leave the outcome in.
            let _ = kill_group(pid);
        }
    }

    /// The command is over on its own; there is nothing left to kill.
    /// Signalling anyway would risk hitting an unrelated process that has
    /// since been given the same pid.
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.kill();
    }
}

/// SIGKILLs the process group led by `pid`.
///
/// Shared with `session::SessionManager::cancel` (#69), which needs the
/// same "signal the whole tree, not just the process we spawned" semantics
/// for an agent subprocess that a timed-out `shell` stage needs for its
/// command. Deliberately one implementation rather than two: the `pgid <=
/// 0` guard below is the difference between killing a child and killing
/// the daemon, and that is not a check worth having a second, subtly
/// different copy of.
///
/// Callers must only pass the pid of a child spawned with
/// `Command::process_group(0)` (so pgid == pid), and must not have reaped
/// it yet — after `wait`, the pid may belong to something else entirely.
pub(crate) fn kill_group(pid: u32) -> GroupKill {
    let Ok(pgid) = i32::try_from(pid) else {
        return GroupKill::NothingAlive;
    };
    // The environment-free scan is a few pid-info reads. `ProcessGroup::kill`
    // runs this from `Drop`, which cannot await, and `block_in_place` panics
    // on a current-thread runtime, so it runs inline.
    let live = crate::proc_table::read(None).map(|table| live_members(&table, pgid));
    kill_group_with(pid, live).0
}

/// How many live (non-zombie) members the table shows in group `pgid`.
pub(crate) fn live_members(table: &[crate::proc_table::ProcEntry], pgid: i32) -> usize {
    table
        .iter()
        .filter(|entry| entry.pgid == pgid && !entry.zombie)
        .count()
}

/// What a group kill did. Neither `killpg`'s return value nor its errno says
/// whether anything alive was killed: on macOS a group whose only members are
/// zombies fails with `EPERM`, on Linux the same call returns 0. So the
/// outcome is decided by a scan taken just before the signal.
#[derive(Debug)]
pub(crate) enum GroupKill {
    /// `n` live members were seen before the kill, and SIGKILL was delivered
    /// to the group. That says nothing about whether they are dead: a
    /// delivered signal is not a death, and the session's sweep checks the
    /// process table afterwards.
    Killed(usize),
    /// The scan saw no live member, whatever `killpg` returned.
    NothingAlive,
    /// A live member was seen and the signal failed (never `ESRCH`).
    Failed(std::io::Error),
    /// The scan itself failed. The signal was still sent; its result is kept.
    Unknown {
        scan_error: std::io::Error,
        signal_result: Result<(), std::io::Error>,
    },
}

/// Sends SIGKILL to group `pid` and classifies the result from `live`, the
/// count of live members a scan just before saw (or the scan's error).
///
/// The `bool` is `true` only when `killpg` was called and returned 0, that is
/// when the kernel delivered SIGKILL to the group. It is `false` on the early
/// returns where `killpg` is never called and on every `killpg` error. It
/// cannot be derived from the [`GroupKill`]: `NothingAlive` covers both a
/// delivered signal (Linux, a group of only zombies) and a failed one (`ESRCH`).
pub(crate) fn kill_group_with(pid: u32, live: std::io::Result<usize>) -> (GroupKill, bool) {
    let Ok(pgid) = i32::try_from(pid) else {
        return (GroupKill::NothingAlive, false);
    };
    // `killpg(0, …)` means "my own process group" — the daemon would
    // SIGKILL itself and everything sharing its group. `child.id()` can't
    // return 0, so this is unreachable; it's here because the cost of the
    // check is two lines and the cost of being wrong is the whole daemon.
    if pgid <= 0 {
        return (GroupKill::NothingAlive, false);
    }
    // SAFETY: `killpg` only sends a signal; both failure modes ("no such
    // group", "not permitted") come back through the return value.
    //
    // The pgid is the child's own pid. Callers must not have reaped the
    // child: after `wait` the number may belong to something else. On the
    // session paths `SessionManager` enforces that with the `pgid` lock:
    // `drain_session` clears the pgid under it immediately before reaping,
    // so a kill either signals a pid still the agent's or sees `None`.
    // On the `ProcessGroup` `Io` paths a reap by `try_join3` before the pipe
    // read failed leaves a theoretical window; killing is still the right
    // call there.
    let result = unsafe { libc::killpg(pgid, libc::SIGKILL) };
    let signal_result = if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    };
    let delivered = signal_result.is_ok();
    (classify_group_kill(pgid, live, signal_result), delivered)
}

/// Decides a group kill's outcome from the pre-kill scan and `killpg`'s
/// result. Pure apart from logging, so every branch can be tested.
pub(crate) fn classify_group_kill(
    pgid: i32,
    live: std::io::Result<usize>,
    signal_result: Result<(), std::io::Error>,
) -> GroupKill {
    match live {
        Err(scan_error) => {
            tracing::warn!(pgid, %scan_error, ?signal_result, "could not scan the process table before killing a process group");
            GroupKill::Unknown {
                scan_error,
                signal_result,
            }
        }
        Ok(0) => {
            tracing::debug!(pgid, "process group had no live member to kill");
            GroupKill::NothingAlive
        }
        Ok(n) => match signal_result {
            Ok(()) => GroupKill::Killed(n),
            // It exited between the scan and the signal.
            Err(err) if err.raw_os_error() == Some(libc::ESRCH) => GroupKill::NothingAlive,
            Err(err) => {
                tracing::error!(pgid, %err, "failed to kill a process group with live members");
                GroupKill::Failed(err)
            }
        },
    }
}

/// Runs `command` in `cwd` to completion, or kills it once `timeout`
/// elapses.
///
/// An inline `command:` goes through `sh -c` because the design's own
/// examples are shell pipelines (§5.1's `... | sort -u`), so treating the
/// string as an argv array would break them. A `script_file:` is spawned
/// directly instead, so its `#!` line chooses the interpreter rather than
/// everything silently running under `sh`; the loader has already resolved
/// it to an existing absolute path.
pub async fn run(
    command: &ShellCommand,
    cwd: &Path,
    timeout: Option<Duration>,
    env: &[(String, String)],
) -> Result<ShellOutcome, ShellError> {
    let mut cmd = match command {
        ShellCommand::Inline(line) => {
            let mut cmd = Command::new("sh");
            cmd.arg("-c").arg(line);
            cmd
        }
        ShellCommand::ScriptFile(path) => Command::new(path),
    };

    // Layered on the inherited environment; never turned into a string.
    cmd.envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));

    run_command(cmd, cwd, timeout).await
}

/// How every command here is started: in `cwd`, with no input, its output
/// piped, and in a process group of its own.
fn prepare(cmd: &mut Command, cwd: &Path) {
    cmd.current_dir(cwd)
        // Nothing is ever written to a stage command's stdin, and leaving
        // it inherited would let a command that reads stdin block forever
        // on the daemon's own (matches `worktree.rs`'s `run_git_stdout`).
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // `kill_on_drop` alone only reaps the process the daemon spawned —
        // for an inline command that's the `sh`, not the pipeline or build
        // it started. Putting the command in its own process group lets
        // `ProcessGroup` below signal the whole tree, so a timed-out
        // `make && npm test` can't leave grandchildren running in the
        // task's working copy while the workflow retries the same command
        // on top of them.
        //
        // The tradeoff: a command in its own group no longer receives the
        // terminal's signals, so Ctrl-C on a foreground daemon reaches the
        // daemon but not the command. The daemon now shuts down
        // gracefully, and dropping the runtime drops this guard, which
        // SIGKILLs the group; SIGKILL of the daemon itself is the
        // remaining case, and the startup park sweep covers it by
        // parking the interrupted task.
        .process_group(0)
        .kill_on_drop(true);
}

/// Runs an already built command in `cwd` to completion. The command's
/// program, arguments and environment are the caller's.
pub(crate) async fn run_command(
    mut cmd: Command,
    cwd: &Path,
    timeout: Option<Duration>,
) -> Result<ShellOutcome, ShellError> {
    prepare(&mut cmd, cwd);

    let started = Instant::now();
    let mut child = cmd.spawn().map_err(ShellError::Spawn)?;

    // Armed until the command is known to be over: every early return below
    // (an I/O failure, the caller dropping this future mid-run) then reaps
    // the whole group on the way out rather than orphaning it.
    let mut group = ProcessGroup::armed(child.id());
    // `stdin` is `Stdio::null()`, so nothing can be blocked writing to the
    // child; dropping our handle just closes an unused pipe.
    drop(child.stdin.take());
    let wait = child.wait_with_output();
    tokio::pin!(wait);

    let output = match timeout {
        Some(limit) => match tokio::time::timeout(limit, &mut wait).await {
            Ok(result) => {
                let output = result.map_err(ShellError::Io)?;
                group.disarm();
                output
            }
            Err(_elapsed) => {
                group.kill();
                // The pipes are still open, so finishing the wait both
                // reaps the zombie and yields whatever the command managed
                // to print before it died — the most useful thing an
                // operator gets from a hung stage. Bounded, because the
                // wait can fail to complete for reasons SIGKILL can't fix
                // (see `escaped` below) and must not wedge this task.
                let collected = tokio::time::timeout(REAP_GRACE, &mut wait).await;
                group.disarm();
                let (stdout, stderr, escaped) = match collected {
                    Ok(Ok(output)) => (
                        String::from_utf8_lossy(&output.stdout).into_owned(),
                        String::from_utf8_lossy(&output.stderr).into_owned(),
                        false,
                    ),
                    // The command ran out of time; failing to collect what
                    // it printed loses a diagnostic, not the outcome.
                    Ok(Err(err)) => {
                        tracing::warn!(%err, "could not collect a timed-out command's output");
                        (String::new(), String::new(), true)
                    }
                    // SIGKILL was attempted and the wait still hasn't finished.
                    // `wait_with_output` needs EOF on both pipes as well as
                    // the child's exit, and this result says neither which is
                    // missing nor why. Something may still be running, so it
                    // is reported as `escaped`, not as an ordinary timeout.
                    Err(_elapsed) => {
                        tracing::warn!(
                            grace_secs = REAP_GRACE.as_secs(),
                            "gave up waiting for a timed-out command and its output after attempting to signal its process group; something it started may still be running"
                        );
                        (String::new(), String::new(), true)
                    }
                };
                return Ok(ShellOutcome {
                    exit_code: None,
                    stdout,
                    stderr,
                    duration: started.elapsed(),
                    timed_out: true,
                    escaped,
                });
            }
        },
        None => {
            let output = wait.await.map_err(ShellError::Io)?;
            group.disarm();
            output
        }
    };

    Ok(ShellOutcome {
        exit_code: output.status.code(),
        // Lossy rather than a hard error: a command whose output isn't
        // valid UTF-8 still ran, and its exit code is what decides the
        // stage's outcome. Matches `worktree.rs`'s handling of git output.
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        duration: started.elapsed(),
        timed_out: false,
        escaped: false,
    })
}

/// Whether `cancel` has been asked for.
pub(crate) fn is_cancelled(cancel: &Option<watch::Receiver<bool>>) -> bool {
    cancel.as_ref().is_some_and(|cancel| *cancel.borrow())
}

/// Resolves when `cancel` is asked for, or its sender is gone. Never without
/// a receiver.
async fn cancelled(cancel: &Option<watch::Receiver<bool>>) {
    let Some(cancel) = cancel else {
        return std::future::pending().await;
    };
    let mut cancel = cancel.clone();
    let _ = cancel.wait_for(|cancel| *cancel).await;
}

/// Appends what `pipe` has next to `into`, and closes it at its end.
async fn read_some(
    pipe: &mut Option<impl AsyncRead + Unpin>,
    into: &mut Vec<u8>,
) -> std::io::Result<()> {
    if let Some(reader) = pipe
        && reader.read_buf(into).await? == 0
    {
        *pipe = None;
    }
    Ok(())
}

/// SIGKILLs the group that `group` guards and returns only once `table` shows
/// no live member of it, signalling again and saying so every [`REAP_GRACE`]
/// for as long as it does not.
///
/// The group's leader must not have been reaped yet: that keeps the group's ID
/// from having been given to anything else.
async fn end_group(group: &mut ProcessGroup, table: impl Fn() -> std::io::Result<Vec<ProcEntry>>) {
    let Some(pid) = group.0.take() else {
        return;
    };
    loop {
        // Classified and logged inside; the table below is what decides.
        let _ = kill_group(pid);
        let signalled = tokio::time::Instant::now();
        loop {
            let live = table().map(|table| live_members(&table, pid as i32));
            if matches!(live, Ok(0)) {
                return;
            }
            if signalled.elapsed() >= REAP_GRACE {
                tracing::error!(
                    pgid = pid,
                    ?live,
                    "a killed helper's process group is still not confirmed gone; signalling it again"
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// [`run_command`] for a caller that can take the command back. `Ok(None)`
/// means `cancel` was asked for before the command was over: either it was
/// never started, or its process group was SIGKILLed, the process table then
/// showed no live member of the group, and the command was reaped. Output that
/// something outside the group still holds open is discarded.
///
/// A timeout ends the group the same way, and then reports as [`run_command`]
/// does, except that `escaped` keeps what had been read.
pub(crate) async fn run_cancellable(
    mut cmd: Command,
    cwd: &Path,
    limit: Duration,
    cancel: Option<watch::Receiver<bool>>,
) -> Result<Option<ShellOutcome>, ShellError> {
    if is_cancelled(&cancel) {
        return Ok(None);
    }
    prepare(&mut cmd, cwd);
    let table = || crate::proc_table::read(None);

    let started = Instant::now();
    let mut child = cmd.spawn().map_err(ShellError::Spawn)?;
    let mut group = ProcessGroup::armed(child.id());
    let (mut stdout_pipe, mut stderr_pipe) = (child.stdout.take(), child.stderr.take());
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let deadline = tokio::time::sleep(limit);
    tokio::pin!(deadline);
    let mut timed_out = false;

    // The command is waited for only once both pipes are closed, so it is
    // unreaped, and its group ID its own, whenever the group is signalled.
    let status = loop {
        tokio::select! {
            biased;
            () = cancelled(&cancel) => {
                end_group(&mut group, table).await;
                child.wait().await.map_err(ShellError::Io)?;
                return Ok(None);
            }
            () = &mut deadline => {
                if timed_out {
                    break None;
                }
                timed_out = true;
                end_group(&mut group, table).await;
                deadline.as_mut().reset(tokio::time::Instant::now() + REAP_GRACE);
            }
            read = read_some(&mut stdout_pipe, &mut stdout), if stdout_pipe.is_some() => {
                read.map_err(ShellError::Io)?;
            }
            read = read_some(&mut stderr_pipe, &mut stderr), if stderr_pipe.is_some() => {
                read.map_err(ShellError::Io)?;
            }
            status = child.wait(), if stdout_pipe.is_none() && stderr_pipe.is_none() => {
                break Some(status.map_err(ShellError::Io)?);
            }
        }
    };
    group.disarm();
    if status.is_none() {
        tracing::warn!(
            grace_secs = REAP_GRACE.as_secs(),
            "gave up waiting for a timed-out command's output; something it started may still be running"
        );
    }

    Ok(Some(ShellOutcome {
        exit_code: status
            .filter(|_| !timed_out)
            .and_then(|status| status.code()),
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
        duration: started.elapsed(),
        timed_out,
        escaped: status.is_none(),
    }))
}

#[cfg(test)]
mod tests {
    // --- group-kill outcomes ---------------------------------------------

    fn wait_for_table(what: &str, mut ok: impl FnMut(&[crate::proc_table::ProcEntry]) -> bool) {
        chocofactory_test_support::wait_until_blocking(what, || {
            let table = crate::proc_table::read(None).expect("reading the process table");
            if ok(&table) {
                Ok(())
            } else {
                Err(format!("{} process(es) in the table", table.len()))
            }
        });
    }

    fn in_own_group(command: &mut std::process::Command) -> std::process::Child {
        use std::os::unix::process::CommandExt;
        command.process_group(0).spawn().unwrap()
    }

    #[test]
    fn a_group_of_only_zombies_has_nothing_alive() {
        let mut child = in_own_group(std::process::Command::new("sh").args(["-c", "exit 0"]));
        let pgid = child.id();
        // Exited but not reaped.
        wait_for_table("the child to exit", |t| live_members(t, pgid as i32) == 0);
        assert!(matches!(kill_group(pgid), GroupKill::NothingAlive));
        child.wait().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_live_group_is_killed() {
        let mut child = in_own_group(std::process::Command::new("sleep").arg("600"));
        let pgid = child.id();
        wait_for_table("the child to run", |t| live_members(t, pgid as i32) == 1);
        assert!(matches!(kill_group(pgid), GroupKill::Killed(1)));
        child.wait().unwrap();

        // A group is over only once the table says so: not when the table
        // can't be read, nor while it still shows a member.
        let child = in_own_group(std::process::Command::new("sleep").arg("600"));
        let mut group = ProcessGroup::armed(Some(child.id()));
        let member = ProcEntry {
            pid: 1,
            ppid: 1,
            pgid: child.id() as i32,
            sid: 1,
            uid: 0,
            start: 1,
            zombie: false,
            comm: "stuck".into(),
            marker: crate::proc_table::MarkerStatus::NotChecked,
        };
        let log = LogBuf::default();
        let _capture = log.capture();
        let asked = tokio::time::Instant::now();
        let gone_after = REAP_GRACE + Duration::from_secs(1);
        end_group(&mut group, || {
            if asked.elapsed() < Duration::from_secs(1) {
                Err(std::io::Error::other("no table"))
            } else if asked.elapsed() < gone_after {
                Ok(vec![member.clone()])
            } else {
                Ok(Vec::new())
            }
        })
        .await;
        assert!(asked.elapsed() >= gone_after, "{:?}", asked.elapsed());
        assert!(
            log.text().contains("still not confirmed gone"),
            "{}",
            log.text()
        );
        assert_eq!(reaped_signal(child), Some(libc::SIGKILL));
    }

    #[tokio::test]
    async fn a_zombie_leader_with_a_live_member_kills_the_member() {
        let mut child =
            in_own_group(std::process::Command::new("sh").args(["-c", "sleep 600 & exit 0"]));
        let pgid = child.id();
        // The leader has exited (zombie) and the sleep still lives.
        wait_for_table("the member to outlive its leader", |t| {
            live_members(t, pgid as i32) == 1
                && !t.iter().any(|e| e.pid == pgid as i32 && !e.zombie)
        });
        assert!(matches!(kill_group(pgid), GroupKill::Killed(1)));
        wait_for_table("the member to die", |t| live_members(t, pgid as i32) == 0);
        child.wait().unwrap();

        // The cancellable runner times such a command out, and reports no exit
        // code even though the leader exited 0.
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 600 & exit 0"]);
        let limit = Duration::from_secs(2);
        let outcome = run_cancellable(command, Path::new("/"), limit, None).await;
        let outcome = outcome.unwrap().expect("nothing cancelled it");
        assert_eq!(
            (outcome.exit_code, outcome.timed_out, outcome.escaped),
            (None, true, false)
        );
    }

    /// The signal of a reaped leader.
    fn reaped_signal(mut child: std::process::Child) -> Option<i32> {
        use std::os::unix::process::ExitStatusExt;
        child.wait().unwrap().signal()
    }

    /// T4: the delivered flag is true exactly when `killpg` returned 0.
    #[test]
    fn the_delivered_flag_is_true_exactly_when_killpg_returned_zero() {
        let sleeper = || in_own_group(std::process::Command::new("sleep").arg("300"));
        let (leader, live) = (sleeper(), Ok(1));
        let (kill, delivered) = kill_group_with(leader.id(), live);
        assert!(matches!(kill, GroupKill::Killed(1)), "{kill:?}");
        assert!(delivered, "(i) delivered is true");
        assert_eq!(reaped_signal(leader), Some(libc::SIGKILL));

        let leader = sleeper();
        let (kill, delivered) = kill_group_with(leader.id(), Ok(0));
        assert!(matches!(kill, GroupKill::NothingAlive), "{kill:?}");
        assert!(delivered, "(ii) delivered is true");
        assert_eq!(reaped_signal(leader), Some(libc::SIGKILL));

        let leader = sleeper();
        let (kill, delivered) = kill_group_with(leader.id(), Err(std::io::Error::other("scan")));
        assert!(
            matches!(
                kill,
                GroupKill::Unknown {
                    signal_result: Ok(()),
                    ..
                }
            ),
            "{kill:?}"
        );
        assert!(delivered, "(iii) delivered is true");
        assert_eq!(reaped_signal(leader), Some(libc::SIGKILL));

        // (iv) No such group: ESRCH reads as nothing alive.
        let (kill, delivered) = kill_group_with(99_999_999, Ok(1));
        assert!(matches!(kill, GroupKill::NothingAlive), "{kill:?}");
        assert!(!delivered, "(iv) delivered is false");

        // (v) Not a pid: `killpg` is never called.
        let (kill, delivered) = kill_group_with(u32::MAX, Ok(1));
        assert!(matches!(kill, GroupKill::NothingAlive), "{kill:?}");
        assert!(!delivered, "(v) delivered is false");
    }

    /// T8: pgid 0 means "my own group" to `killpg`; it is never signalled.
    /// (Not mutation-tested: removing the guard would SIGKILL this test
    /// runner's own process group.)
    #[test]
    fn a_zero_pgid_is_never_signalled() {
        let (kill, delivered) = kill_group_with(0, Ok(1));
        assert!(matches!(kill, GroupKill::NothingAlive), "{kill:?}");
        assert!(!delivered);
    }

    #[test]
    fn the_delivered_flag_is_false_when_killpg_is_refused() {
        // SAFETY: only reads the uid and probes pids with signal 0.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped: running as root, every pid is signalable");
            return;
        }
        let foreign = (2..5000).find(|&pid| {
            // SAFETY: signal 0 only checks permission, and the kill is a killpg.
            let rc = unsafe { libc::killpg(pid, 0) };
            rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        });
        let Some(foreign) = foreign else {
            eprintln!("skipped: no foreign pid found");
            return;
        };
        let (kill, delivered) = kill_group_with(foreign as u32, Ok(1));
        assert!(matches!(kill, GroupKill::Failed(_)), "{kill:?}");
        assert!(!delivered, "(vi) delivered is false");
    }

    #[test]
    fn classification_of_every_scan_and_signal_combination() {
        let eperm = || std::io::Error::from_raw_os_error(libc::EPERM);
        let esrch = || std::io::Error::from_raw_os_error(libc::ESRCH);
        // The zombie-only EPERM (macOS) and a plain 0 (Linux) both read as
        // nothing alive, and `EPERM` is never a kill.
        assert!(matches!(
            classify_group_kill(7, Ok(0), Err(eperm())),
            GroupKill::NothingAlive
        ));
        assert!(matches!(
            classify_group_kill(7, Ok(0), Ok(())),
            GroupKill::NothingAlive
        ));
        assert!(matches!(
            classify_group_kill(7, Ok(0), Err(esrch())),
            GroupKill::NothingAlive
        ));
        assert!(matches!(
            classify_group_kill(7, Ok(2), Ok(())),
            GroupKill::Killed(2)
        ));
        // Exited between the scan and the signal.
        assert!(matches!(
            classify_group_kill(7, Ok(2), Err(esrch())),
            GroupKill::NothingAlive
        ));
        // A live member and a refused signal is a failure.
        assert!(matches!(
            classify_group_kill(7, Ok(2), Err(eperm())),
            GroupKill::Failed(_)
        ));
        // The scan itself failed: the signal result is kept.
        match classify_group_kill(7, Err(std::io::Error::other("scan")), Ok(())) {
            GroupKill::Unknown { signal_result, .. } => assert!(signal_result.is_ok()),
            other => panic!("{other:?}"),
        }
    }

    use std::path::PathBuf;

    use super::*;
    use crate::test_support::LogBuf;

    fn inline(line: &str) -> ShellCommand {
        ShellCommand::Inline(line.to_string())
    }

    /// Scratch directory that cleans itself up, mirroring the local
    /// `TempDir` helpers already used in `engine.rs`/`workflow_def.rs`
    /// (the repo has no `tempfile` dependency).
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("choco-shell-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&path).unwrap();
            TempDir(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn captures_stdout_of_a_successful_command() {
        let outcome = run(&inline("printf 'hello'"), &std::env::temp_dir(), None, &[])
            .await
            .unwrap();

        assert!(outcome.succeeded());
        assert_eq!(outcome.exit_code, Some(0));
        assert_eq!(outcome.stdout, "hello");
        assert!(!outcome.timed_out);
    }

    #[tokio::test]
    async fn reports_a_nonzero_exit_with_its_stderr() {
        let outcome = run(
            &inline("printf 'boom' >&2; exit 3"),
            &std::env::temp_dir(),
            None,
            &[],
        )
        .await
        .unwrap();

        assert!(!outcome.succeeded());
        assert_eq!(outcome.exit_code, Some(3));
        assert_eq!(outcome.stderr, "boom");
    }

    /// §5.1's own example command is a pipeline, so the runner must go
    /// through a shell rather than treating the string as an argv array.
    #[tokio::test]
    async fn runs_an_inline_command_through_a_shell() {
        let outcome = run(
            &inline("printf 'b\\na\\na\\n' | sort -u | tr -d '\\n'"),
            &std::env::temp_dir(),
            None,
            &[],
        )
        .await
        .unwrap();

        assert_eq!(outcome.stdout, "ab");
    }

    #[tokio::test]
    async fn runs_the_command_in_the_given_directory() {
        let dir = TempDir::new();
        std::fs::write(dir.path().join("marker"), b"x").unwrap();

        let outcome = run(&inline("ls"), dir.path(), None, &[]).await.unwrap();

        assert_eq!(outcome.stdout.trim(), "marker");
    }

    #[tokio::test]
    async fn kills_a_command_that_outlives_its_timeout() {
        let outcome = run(
            &inline("sleep 30"),
            &std::env::temp_dir(),
            Some(Duration::from_millis(100)),
            &[],
        )
        .await
        .unwrap();

        assert!(outcome.timed_out);
        assert!(!outcome.succeeded());
        assert_eq!(outcome.exit_code, None);
        // The wait returned on the timeout rather than after the sleep.
        assert!(outcome.duration < Duration::from_secs(5));
    }

    /// The timeout has to reap the command's whole process tree, not just
    /// the `sh` we spawned. Otherwise a timed-out pipeline or build keeps
    /// running in the task's working copy while the workflow's `on: error`
    /// edge starts another copy on top of it.
    ///
    /// The grandchild here touches a file after a delay; if it survived the
    /// timeout, that file would appear.
    #[tokio::test]
    async fn a_timeout_kills_the_whole_process_group_not_just_the_shell() {
        let dir = TempDir::new();
        let marker = dir.path().join("grandchild-survived");

        let outcome = run(
            &inline(&format!(
                "sh -c 'sleep 2; touch {}' & wait",
                marker.display()
            )),
            dir.path(),
            // Long enough that `sh` has certainly forked the grandchild
            // before the kill lands. With a 1ms timeout this test could
            // pass on a loaded machine because nothing had been forked
            // yet — never failing spuriously, but quietly ceasing to test
            // anything.
            Some(Duration::from_millis(300)),
            &[],
        )
        .await
        .unwrap();
        assert!(outcome.timed_out);
        assert!(!outcome.escaped, "the group should have died on SIGKILL");

        // Well past when the grandchild would have fired had it lived. A
        // negative check (only "it did not happen" follows), so a fixed
        // sleep can pass falsely but cannot fail.
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(
            !marker.exists(),
            "grandchild outlived the timeout and kept working in the task's cwd"
        );
    }

    /// A killed command's partial output is still worth reporting — it is
    /// often the only clue about where the command hung.
    #[tokio::test]
    async fn a_timed_out_command_still_reports_what_it_printed() {
        let outcome = run(
            &inline("printf 'got this far'; sleep 30"),
            &std::env::temp_dir(),
            Some(Duration::from_secs(1)),
            &[],
        )
        .await
        .unwrap();

        assert!(outcome.timed_out);
        assert_eq!(outcome.stdout, "got this far");
    }

    #[tokio::test]
    async fn a_command_finishing_inside_its_timeout_is_not_timed_out() {
        let outcome = run(
            &inline("printf 'fast'"),
            &std::env::temp_dir(),
            Some(Duration::from_secs(30)),
            &[],
        )
        .await
        .unwrap();

        assert!(outcome.succeeded());
        assert!(!outcome.timed_out);
        assert_eq!(outcome.stdout, "fast");
    }

    /// A `script_file` is spawned directly, so its `#!` line picks the
    /// interpreter — running everything under `sh` would break any script
    /// that isn't a shell script.
    #[tokio::test]
    async fn runs_a_script_file_under_its_own_shebang() {
        let dir = TempDir::new();
        let script = dir.path().join("script");
        // `print(...)` is a syntax error in sh, so this only produces the
        // expected stdout if the shebang was actually honored.
        crate::test_support::write_executable(
            &script,
            "#!/usr/bin/env python3\nprint('from python')\n",
        );

        let outcome = run(
            &ShellCommand::ScriptFile(script),
            &std::env::temp_dir(),
            None,
            &[],
        )
        .await
        .unwrap();

        assert!(outcome.succeeded());
        assert_eq!(outcome.stdout.trim(), "from python");
    }

    #[tokio::test]
    async fn a_non_executable_script_file_is_a_spawn_error() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new();
        let script = dir.path().join("script");
        std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o644)).unwrap();

        let err = run(
            &ShellCommand::ScriptFile(script),
            &std::env::temp_dir(),
            None,
            &[],
        )
        .await
        .unwrap_err();

        assert!(matches!(err, ShellError::Spawn(_)), "got {err:?}");
        // The message has to name the reason, since it's the only clue an
        // operator gets that a chmod is missing.
        assert!(err.to_string().contains("failed to start command"));
    }

    #[tokio::test]
    async fn non_utf8_output_does_not_fail_the_run() {
        let outcome = run(
            &inline("printf '\\377\\376'"),
            &std::env::temp_dir(),
            None,
            &[],
        )
        .await
        .unwrap();

        assert!(outcome.succeeded());
        assert!(!outcome.stdout.is_empty());
    }

    #[tokio::test]
    async fn a_signal_killed_command_has_no_exit_code() {
        let outcome = run(&inline("kill -TERM $$"), &std::env::temp_dir(), None, &[])
            .await
            .unwrap();

        assert_eq!(outcome.exit_code, None);
        assert!(!outcome.succeeded());
        assert!(!outcome.timed_out);
    }

    /// #101: text an agent wrote reaches the child as an environment
    /// variable, so nothing in it is ever parsed by a shell.
    #[tokio::test]
    async fn env_values_are_never_parsed_by_a_shell() {
        let dir = TempDir::new();
        let d = dir.path().display();
        let value = format!(
            "\"quote\" 'single' $(touch {d}/a) `touch {d}/b` ; touch {d}/c \\ %s\nsecond line"
        );
        let outcome = run(
            &inline("printf '%s' \"$X\""),
            dir.path(),
            None,
            &[("X".to_string(), value.clone())],
        )
        .await
        .unwrap();

        assert!(outcome.succeeded());
        assert_eq!(outcome.stdout, value);
        for marker in ["a", "b", "c"] {
            assert!(!dir.path().join(marker).exists(), "{marker} was created");
        }
    }

    #[tokio::test]
    async fn a_stage_env_variable_overrides_an_inherited_one() {
        // HOME is inherited from the daemon's environment; the stage env wins.
        let inherited = std::env::var("HOME").expect("HOME is set for the test");
        assert_ne!(inherited, "/choco/override");
        let outcome = run(
            &inline("printf '%s' \"$HOME\""),
            &std::env::temp_dir(),
            None,
            &[("HOME".to_string(), "/choco/override".to_string())],
        )
        .await
        .unwrap();
        assert_eq!(outcome.stdout, "/choco/override");
    }
}
