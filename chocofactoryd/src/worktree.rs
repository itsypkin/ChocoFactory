//! Manages the git worktree lifecycle for coding-style tasks (design §5.5,
//! Q7): a working copy is created on first entry into a stage that needs
//! one and removed once the task reaches a terminal stage or is cancelled.
//! This is the standalone git plumbing; the workflow engine (#7) is what
//! will eventually call `ensure`/`remove` at the right stage transitions.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex as StdMutex};
use std::time::Duration;

use tokio::process::Command;
use tokio::sync::Mutex as AsyncMutex;

#[derive(Debug)]
pub enum WorktreeError {
    Spawn(std::io::Error),
    /// A filesystem operation other than spawning git (reading a `.git`
    /// gitlink, writing the completion marker, canonicalizing a path).
    Io(std::io::Error),
    NotAGitRepo {
        path: PathBuf,
        source: Box<WorktreeError>,
    },
    NoParentDir(PathBuf),
    /// `worktree_path` resolves relative to `repo.parent()`; a relative
    /// `repo` would make that resolution depend on the daemon's current
    /// working directory, which can silently vary across calls.
    RepoNotAbsolute(PathBuf),
    /// `kind` names which identifier was rejected ("project" or "task_id").
    InvalidIdentifier {
        kind: &'static str,
        value: String,
    },
    /// `project` and `task_id` each pass `validate_identifier` on their
    /// own, but joined via `-wt-` they'd produce a path component longer
    /// than `MAX_WORKTREE_DIR_LEN`.
    CombinedIdentifierTooLong {
        project: String,
        task_id: String,
        len: usize,
    },
    /// Something already exists at the computed worktree path that isn't
    /// a *complete, verified* git worktree of the requested `repo` — no
    /// `.git` gitlink at all, a checkout interrupted mid-`add` (gitlink
    /// present but our completion marker isn't), or a worktree that
    /// actually belongs to some other repository.
    PathOccupied(PathBuf),
    GitFailed {
        args: Vec<String>,
        stderr: String,
    },
}

impl fmt::Display for WorktreeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WorktreeError::Spawn(err) => write!(f, "failed to spawn git: {err}"),
            WorktreeError::Io(err) => write!(f, "filesystem error: {err}"),
            WorktreeError::NotAGitRepo { path, source } => {
                write!(f, "not a git repository: {} ({source})", path.display())
            }
            WorktreeError::NoParentDir(path) => write!(
                f,
                "repo path has no parent directory to place a worktree next to: {}",
                path.display()
            ),
            WorktreeError::RepoNotAbsolute(path) => {
                write!(f, "repo path must be absolute: {}", path.display())
            }
            WorktreeError::InvalidIdentifier { kind, value } => {
                write!(
                    f,
                    "invalid {kind} {value:?}: must be non-empty, at most {MAX_IDENTIFIER_LEN} bytes, must not be \".\"/\"..\" or contain \"-wt-\", and may only contain ASCII letters, digits, '-', '_', or '.'"
                )
            }
            WorktreeError::CombinedIdentifierTooLong {
                project,
                task_id,
                len,
            } => write!(
                f,
                "project {project:?} and task_id {task_id:?} combine into a {len}-byte worktree directory name, exceeding the {MAX_WORKTREE_DIR_LEN}-byte filesystem limit"
            ),
            WorktreeError::PathOccupied(path) => write!(
                f,
                "worktree path {} already exists but isn't a complete, verified git worktree of this repo — a previous `ensure` may have been interrupted, the path may belong to a different repo, or it's used by something else; remove it manually before retrying",
                path.display()
            ),
            WorktreeError::GitFailed { args, stderr } => {
                let rendered = args
                    .iter()
                    .map(|a| format!("{a:?}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                write!(f, "git {rendered} failed: {}", stderr.trim())
            }
        }
    }
}

impl std::error::Error for WorktreeError {}

/// Per-worktree-path locks serializing `ensure`/`remove` so concurrent
/// calls for the same task don't race on the `path.exists()` check
/// followed by a non-atomic git operation. Mirrors the per-key-lock
/// convention in `session.rs`'s `Mutex<HashMap<String, SessionSlot>>`.
/// Entries are removed once nobody else is waiting on them, so this map
/// doesn't grow unbounded over the daemon's lifetime.
///
/// Keyed by the resolved worktree path rather than the raw `(project,
/// task_id)` pair: `worktree_path` joins them with a plain `-wt-`
/// separator, which isn't collision-free (e.g. `("foo", "bar-wt-baz")`
/// and `("foo-wt-bar", "baz")` both resolve to `foo-wt-bar-wt-baz`).
/// Keying on the path guarantees two pairs that resolve to the same
/// directory always share the same lock, since that directory — not the
/// identifier pair — is the actual contended resource.
static LOCKS: LazyLock<StdMutex<HashMap<String, Arc<AsyncMutex<()>>>>> =
    LazyLock::new(|| StdMutex::new(HashMap::new()));

fn lock_key(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn acquire_lock(key: &str) -> Arc<AsyncMutex<()>> {
    let mut locks = LOCKS.lock().unwrap();
    locks
        .entry(key.to_string())
        .or_insert_with(|| Arc::new(AsyncMutex::new(())))
        .clone()
}

/// Drops the map entry for `key` if `lock` is the last reference to it
/// (i.e. the map's own clone plus ours, and nobody else concurrently
/// waiting) — otherwise a still-waiting caller would create a fresh,
/// disconnected lock instead of joining the existing queue.
fn release_lock(key: &str, lock: &Arc<AsyncMutex<()>>) {
    let mut locks = LOCKS.lock().unwrap();
    if Arc::strong_count(lock) <= 2 {
        locks.remove(key);
    }
}

/// Holds the per-worktree-path lock for the duration of an
/// `ensure`/`remove` call. An RAII guard (rather than a manual
/// lock/unlock pair) so the `LOCKS` entry is reliably released via
/// `Drop` on every exit path — normal return, an error via `?`, or the
/// calling future being dropped mid-await (e.g. under a
/// `tokio::time::timeout`) — without which a cancelled caller could
/// otherwise leak that entry for the rest of the process's lifetime.
struct KeyLock {
    key: String,
    lock: Arc<AsyncMutex<()>>,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl KeyLock {
    async fn acquire(path: &Path) -> Self {
        Self::acquire_key(lock_key(path)).await
    }

    async fn acquire_key(key: String) -> Self {
        let lock = acquire_lock(&key);
        // Construct `Self` (with `guard: None`) *before* awaiting the
        // mutex, not after. If this function's caller is cancelled while
        // still waiting to acquire — before the mutex is ever held — `self`
        // already exists as a live local in this async fn's state machine,
        // so `Drop` still runs and `release_lock` still fires. Building
        // `Self` only once the guard is in hand would skip `Drop`
        // entirely for a cancellation in that window, leaking the map
        // entry for `key` (self-healing only if that same key is ever
        // used again — never, otherwise).
        let mut this = Self {
            key,
            lock: Arc::clone(&lock),
            guard: None,
        };
        this.guard = Some(lock.lock_owned().await);
        this
    }
}

impl Drop for KeyLock {
    fn drop(&mut self) {
        // Release the mutex itself first so `release_lock`'s strong-count
        // check reflects only the map's clone and `self.lock`, not also
        // the owned guard's internal clone.
        self.guard.take();
        release_lock(&self.key, &self.lock);
    }
}

/// A generous per-identifier sanity cap. Doesn't by itself bound the
/// combined `{project}-wt-{task_id}` path component — see
/// `MAX_WORKTREE_DIR_LEN` for that.
const MAX_IDENTIFIER_LEN: usize = 200;

/// POSIX `NAME_MAX` on most Linux/macOS filesystems: the length limit for
/// a single path component, which `worktree_path` builds as
/// `{project}-wt-{task_id}`. Two identifiers each under
/// `MAX_IDENTIFIER_LEN` can still combine past this, so it's checked
/// separately in `worktree_path`.
const MAX_WORKTREE_DIR_LEN: usize = 255;

fn validate_identifier(kind: &'static str, value: &str) -> Result<(), WorktreeError> {
    let is_valid = !value.is_empty()
        && value.len() <= MAX_IDENTIFIER_LEN
        && value != "."
        && value != ".."
        // `worktree_path` joins `project`/`task_id` with a literal
        // `-wt-`; banning that substring from either part prevents the
        // documented collision (e.g. ("foo", "bar-wt-baz") vs.
        // ("foo-wt-bar", "baz")) from silently aliasing two unrelated
        // tasks onto the same checkout/branch.
        && !value.contains("-wt-")
        // Allowlist rather than denylist: fails fast with a clear
        // `InvalidIdentifier` for anything unusual (spaces, newlines,
        // other punctuation), instead of it sailing through only to hit
        // an opaque `GitFailed` later when git itself rejects it as a
        // ref/path component. Also subsumes the `/`, `\`, NUL checks.
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if is_valid {
        Ok(())
    } else {
        Err(WorktreeError::InvalidIdentifier {
            kind,
            value: value.to_string(),
        })
    }
}

/// The sibling directory a task's worktree lives in, per design §5.5:
/// `../<project>-wt-<task_id>` relative to `repo`.
pub fn worktree_path(repo: &Path, project: &str, task_id: &str) -> Result<PathBuf, WorktreeError> {
    if !repo.is_absolute() {
        return Err(WorktreeError::RepoNotAbsolute(repo.to_path_buf()));
    }
    validate_identifier("project", project)?;
    validate_identifier("task_id", task_id)?;
    let dir_name = format!("{project}-wt-{task_id}");
    if dir_name.len() > MAX_WORKTREE_DIR_LEN {
        return Err(WorktreeError::CombinedIdentifierTooLong {
            project: project.to_string(),
            task_id: task_id.to_string(),
            len: dir_name.len(),
        });
    }
    let parent = repo
        .parent()
        .ok_or_else(|| WorktreeError::NoParentDir(repo.to_path_buf()))?;
    Ok(parent.join(dir_name))
}

/// The branch a task's worktree checks out, per design §5.5: `task/<task_id>`.
///
/// Note: this depends only on `task_id`, not `project` — unlike
/// `worktree_path` (and the `KeyLock` keyed on it), the branch name and
/// the per-path lock don't cover the same identity. Callers must treat
/// `task_id` as unique across every `(repo, project)` this module ever
/// manages, not just within one project: two `ensure` calls for the same
/// `repo` with the *same* `task_id` but *different* `project` strings
/// would resolve to different worktree paths (so different locks, no
/// mutual exclusion) while racing to create the identical branch
/// `task/<task_id>` in that repo.
pub fn branch_name(task_id: &str) -> String {
    format!("task/{task_id}")
}

/// Filename of the marker `ensure_locked` writes into a worktree's git
/// admin directory (`<repo>/.git/worktrees/<name>/`, *not* the checked-out
/// working directory itself) once `git worktree add` has fully finished.
/// Its presence is what lets the `path.exists()` fast path distinguish a
/// genuinely complete worktree from one left mid-checkout by a crash (git
/// writes the `.git` gitlink before populating files, so gitlink presence
/// alone doesn't prove the checkout finished) or from an unrelated
/// directory.
const COMPLETE_MARKER: &str = "chocofactory-complete";

/// Reads a linked worktree's `.git` gitlink file (`gitdir: <admin-dir>`)
/// and returns the admin directory it points at, or `None` if `path`
/// doesn't have one (not a worktree, or corrupt).
fn worktree_admin_dir(path: &Path) -> Option<PathBuf> {
    let contents = std::fs::read_to_string(path.join(".git")).ok()?;
    let gitdir = contents.trim().strip_prefix("gitdir:")?.trim();
    Some(PathBuf::from(gitdir))
}

/// Returns the worktree's admin directory only if `path` is a *complete*
/// linked worktree that actually belongs to `repo` — its gitlink resolves
/// to a directory under `repo`'s own common git-dir's `worktrees/`
/// subdirectory (see `git_common_dir` for why that's resolved via git
/// itself rather than assumed to be `<repo>/.git`), and the
/// `COMPLETE_MARKER` written by a prior successful `ensure` is present.
/// Anything else (bogus directory, a worktree of some *other* repo, or a
/// checkout interrupted mid-`add`) returns `None`.
///
/// Note: a `canonicalize`/`git_common_dir` failure for a reason other
/// than "doesn't exist" (e.g. a permissions error) is indistinguishable
/// here from a genuine ownership mismatch — both just fall through to
/// `None`/`PathOccupied`. That's a minor loss of error-message precision,
/// not a correctness issue, since either way the right response is the
/// same: don't treat `path` as ensured.
async fn verified_worktree_admin_dir(repo: &Path, path: &Path) -> Option<PathBuf> {
    let admin_dir = worktree_admin_dir(path)?;
    let admin_parent = admin_dir.parent()?;
    // `git_common_dir` already canonicalizes its result, and git never
    // makes `worktrees/` itself a symlink, so `expected_parent` is already
    // canonical — only `admin_parent` (from the gitlink's raw text) needs
    // resolving before comparing.
    let common_dir = git_common_dir(repo).await.ok()?;
    let expected_parent = common_dir.join("worktrees");
    let actual = std::fs::canonicalize(admin_parent).ok()?;
    if actual != expected_parent {
        return None;
    }
    admin_dir
        .join(COMPLETE_MARKER)
        .exists()
        .then_some(admin_dir)
}

/// Marks a just-created worktree at `path` as complete by writing
/// `COMPLETE_MARKER` into its admin directory. Called only right after
/// `git worktree add` itself has already reported success, so failure
/// here means a real (if unlikely) filesystem problem, not a git one.
///
/// If this fails (or something deletes the marker afterwards — e.g. a
/// concurrent external process touching `.git`, or a transient I/O
/// error), the worktree itself is left fully valid on disk, but every
/// future `ensure` for this task will see the marker missing and
/// permanently return `PathOccupied`, requiring the manual cleanup its
/// error message describes. Deliberately fail-safe rather than fail-open:
/// an occasional false-positive lockout is preferable to silently
/// re-accepting a checkout we can no longer vouch for.
fn mark_worktree_complete(path: &Path) -> Result<(), WorktreeError> {
    let admin_dir =
        worktree_admin_dir(path).ok_or_else(|| WorktreeError::PathOccupied(path.to_path_buf()))?;
    std::fs::write(admin_dir.join(COMPLETE_MARKER), []).map_err(WorktreeError::Io)
}

async fn branch_exists(repo: &Path, branch: &str) -> bool {
    run_git(
        repo,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .await
    .is_ok()
}

/// Like [`branch_exists`], but tells "no such branch" (`show-ref` exit 1)
/// apart from git failing to answer, which is an error rather than "absent".
async fn branch_present(repo: &Path, branch: &str) -> Result<bool, WorktreeError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["show-ref", "--verify", "--quiet"])
        .arg(format!("refs/heads/{branch}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(WorktreeError::Spawn)?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(WorktreeError::GitFailed {
            args: vec![
                "show-ref".into(),
                "--verify".into(),
                format!("refs/heads/{branch}"),
            ],
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }),
    }
}

/// Creates the task's worktree if it doesn't already exist (idempotent, so
/// re-entering the triggering stage — e.g. after a daemon restart — is
/// safe). Returns the worktree's path either way.
///
/// `start` is the commit a *new* branch is forked from (`git worktree add -b
/// <branch> -- <path> <start>`); `None` forks from the checkout's HEAD. When
/// the branch already exists it is attached as it is and `start` is ignored,
/// so the branch keeps its commits.
///
/// Only called from `start_task`, which runs once at create; retries,
/// resumes and the restart sweep never call it, so a task's base is resolved
/// and forked exactly once.
pub async fn ensure(
    repo: &Path,
    project: &str,
    task_id: &str,
    start: Option<&str>,
) -> Result<PathBuf, WorktreeError> {
    // Validate first: cheap, and gives a more specific/actionable error
    // than paying for a `git rev-parse` only to still fail afterwards.
    let path = worktree_path(repo, project, task_id)?;
    ensure_git_repo(repo).await?;
    let _lock = KeyLock::acquire(&path).await;
    // Also the per-repository lock `resolve_base` takes: a `git fetch` into
    // the repo while `git worktree add` is half done can fail its
    // connectivity check on the new worktree's not-yet-valid HEAD.
    let _repo_lock = repo_lock(repo).await?;
    ensure_locked(repo, task_id, &path, start).await
}

async fn ensure_locked(
    repo: &Path,
    task_id: &str,
    path: &Path,
    start: Option<&str>,
) -> Result<PathBuf, WorktreeError> {
    if path.exists() {
        // Bare `.git`-file presence isn't enough: git writes that gitlink
        // (and registers the worktree) *before* populating the working
        // tree, so a daemon crash mid-`add` leaves a `.git` file pointing
        // at a genuinely incomplete checkout. `verified_worktree_admin_dir`
        // additionally requires our own completion marker (written only
        // after `add` fully succeeds, see `mark_worktree_complete`) and
        // that the worktree actually belongs to `repo` — not some other
        // repository's worktree that happens to occupy this path.
        if verified_worktree_admin_dir(repo, path).await.is_none() {
            return Err(WorktreeError::PathOccupied(path.to_path_buf()));
        }
        return Ok(path.to_path_buf());
    }

    // Clear any stale registration left behind if a previous worktree dir
    // was removed by hand (e.g. after a crash) rather than via `git
    // worktree remove` — otherwise `add` fails with "missing but already
    // registered worktree" before we even get to the branch.
    run_git(repo, &["worktree", "prune"]).await?;

    let branch = branch_name(task_id);
    let path_str = path.to_string_lossy().into_owned();
    // Check whether the branch survived (e.g. from a prior attempt whose
    // worktree dir was since removed by hand) directly, rather than
    // parsing git's (locale-dependent, ambiguous) stderr text.
    //
    // `--` ends option parsing before the positional path/branch args,
    // so a `project`/`task_id` starting with `-` (combined with a
    // relative `repo` whose worktree path ends up with no leading `/`)
    // can't be misparsed by git as a flag.
    if branch_exists(repo, &branch).await {
        run_git(repo, &["worktree", "add", "--", &path_str, &branch]).await?;
    } else if let Some(start) = start {
        run_git(
            repo,
            &["worktree", "add", "-b", &branch, "--", &path_str, start],
        )
        .await?;
    } else {
        run_git(repo, &["worktree", "add", "-b", &branch, "--", &path_str]).await?;
    }
    mark_worktree_complete(path)?;
    Ok(path.to_path_buf())
}

/// Removes the task's worktree, discarding any uncommitted changes in it.
/// A no-op if it's already gone (idempotent — task cancellation may race
/// with a stage that already removed it on reaching `done`).
pub async fn remove(repo: &Path, project: &str, task_id: &str) -> Result<(), WorktreeError> {
    let path = worktree_path(repo, project, task_id)?;
    ensure_git_repo(repo).await?;
    let _lock = KeyLock::acquire(&path).await;
    remove_locked(repo, &path).await
}

/// What [`delete_branch`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchOutcome {
    /// `git branch -D` removed the branch; `sha` is the tip it had.
    Deleted { sha: String },
    /// `only_if_safe` was set and the tip is not known to be anywhere else.
    Kept { sha: String, reason: String },
    /// There was no such branch to begin with.
    Absent,
}

/// Deletes the task's local branch `task/<task_id>` from `repo` (#102), under
/// the same per-path lock as [`remove`], and only once the worktree is gone:
/// git refuses to delete a branch that is checked out, and deleting beneath a
/// live worktree would strand it. If the worktree path still exists this
/// returns [`WorktreeError::PathOccupied`] and deletes nothing.
///
/// With `only_if_safe`, the branch is deleted only if its tip is reachable
/// from some remote-tracking ref (`git for-each-ref --contains <tip>
/// refs/remotes`): that covers both "pushed" and "already merged into a
/// fetched `origin/main`". Decided from local refs only, never the network.
/// Any git error while checking counts as *not safe*.
///
/// `before_delete` is awaited with the tip SHA immediately before `git
/// branch -D`, so the caller can record the tip somewhere durable first. It
/// returns whether it did: if not, the branch is kept (the recorded SHA is the
/// only way back once the branch and its reflog are gone).
pub async fn delete_branch<F, Fut>(
    repo: &Path,
    project: &str,
    task_id: &str,
    only_if_safe: bool,
    before_delete: F,
) -> Result<BranchOutcome, WorktreeError>
where
    F: FnOnce(String) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let path = worktree_path(repo, project, task_id)?;
    ensure_git_repo(repo).await?;
    let _lock = KeyLock::acquire(&path).await;
    if path.exists() {
        return Err(WorktreeError::PathOccupied(path));
    }
    let branch = branch_name(task_id);
    if !branch_present(repo, &branch).await? {
        return Ok(BranchOutcome::Absent);
    }
    let sha = run_git_stdout(
        repo,
        &[
            "rev-parse",
            "--verify",
            &format!("refs/heads/{branch}^{{commit}}"),
        ],
    )
    .await?;
    if only_if_safe {
        let reason = unsafe_reason(
            run_git_stdout(repo, &["for-each-ref", "--contains", &sha, "refs/remotes"]).await,
        );
        if let Some(reason) = reason {
            return Ok(BranchOutcome::Kept { sha, reason });
        }
    }
    if !before_delete(sha.clone()).await {
        return Ok(BranchOutcome::Kept {
            sha,
            reason: "could not record the branch tip on the timeline".to_string(),
        });
    }
    run_git(repo, &["branch", "-D", "--", &branch]).await?;
    Ok(BranchOutcome::Deleted { sha })
}

/// Turns the answer of `git for-each-ref --contains <tip> refs/remotes` into
/// "why this branch is not safe to delete", or `None` when some remote ref
/// contains the tip. A git error is *not safe* (fail closed).
fn unsafe_reason(refs: Result<String, WorktreeError>) -> Option<String> {
    match refs {
        Ok(out) if !out.is_empty() => None,
        Ok(_) => Some("not on any remote: no remote-tracking ref contains it".to_string()),
        Err(err) => Some(format!("not on any remote: could not check ({err})")),
    }
}

async fn remove_locked(repo: &Path, path: &Path) -> Result<(), WorktreeError> {
    if !path.exists() {
        return Ok(());
    }
    let path_str = path.to_string_lossy().into_owned();
    // A single `--force` overrides a dirty working tree, but not one this
    // module (or anything else) has separately `git worktree lock`ed —
    // that needs `--force` twice. Not a concern today since nothing here
    // ever locks a worktree, but worth knowing if that ever changes.
    run_git(repo, &["worktree", "remove", "--force", "--", &path_str]).await
}

async fn ensure_git_repo(repo: &Path) -> Result<(), WorktreeError> {
    // `LC_ALL=C`: task creation matches git's own wording to tell a plain
    // folder from other failures, so it must not be translated.
    match run_git_locale(repo, &["rev-parse", "--git-dir"], Some("C")).await {
        Ok(_) => Ok(()),
        // `rev-parse --git-dir` ran and failed. Usually `repo` isn't inside
        // a git repository, but a broken gitlink or a missing directory
        // lands here too; git's own message in `source` says which.
        Err(err @ WorktreeError::GitFailed { .. }) => Err(WorktreeError::NotAGitRepo {
            path: repo.to_path_buf(),
            source: Box::new(err),
        }),
        // Anything else (e.g. `Spawn` if the `git` binary itself is
        // missing/unexecutable) isn't a repo problem — don't mislabel it.
        Err(other) => Err(other),
    }
}

/// Resolves `repo`'s actual common git directory via `git rev-parse
/// --git-common-dir`, rather than assuming the `<repo>/.git`-as-directory
/// layout used elsewhere in this file for computing worktree *paths*
/// (unrelated to admin-directory lookups). That assumption breaks for
/// bare repositories (no `.git` at all — the git-dir *is* `repo`),
/// `--separate-git-dir` repositories (`.git` is a gitlink pointing
/// elsewhere, indistinguishable by shape alone from a worktree/submodule
/// gitlink), and `repo` values that are themselves a linked worktree
/// (common-dir correctly resolves to the shared main repo either way).
/// Asking git directly handles all of these uniformly.
async fn git_common_dir(repo: &Path) -> Result<PathBuf, WorktreeError> {
    let raw = run_git_stdout(repo, &["rev-parse", "--git-common-dir"]).await?;
    let path = PathBuf::from(raw);
    let absolute = if path.is_absolute() {
        path
    } else {
        repo.join(path)
    };
    std::fs::canonicalize(&absolute).map_err(WorktreeError::Io)
}

/// How long one network call (`fetch`, `ls-remote`) made while resolving a
/// task's base may run before it is killed and reported as a failure.
pub const BASE_NETWORK_TIMEOUT: Duration = Duration::from_secs(60);

/// The commit a task forks from, and the ref it was named by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBase {
    pub base_ref: String,
    pub base_commit: String,
}

#[derive(Debug)]
pub enum BaseError {
    /// `--base ""`.
    Empty,
    /// A local ref that does not resolve, or a remote branch that does not exist.
    UnknownRef {
        base: String,
        repo: PathBuf,
        stderr: String,
    },
    /// The remote answered, but named no default branch under `refs/heads/`.
    NoDefaultBranch {
        remote: String,
    },
    /// No `--base`, two or more remotes, none called `origin`.
    SeveralRemotes {
        repo: PathBuf,
    },
    /// No `--base`, no remote, and HEAD does not point at a commit.
    UnbornHead {
        repo: PathBuf,
        stderr: String,
    },
    /// A network call to the remote failed or timed out.
    Remote {
        remote: String,
        op: &'static str,
        stderr: String,
    },
    Git(WorktreeError),
}

impl fmt::Display for BaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BaseError::Empty => write!(f, "--base is empty"),
            BaseError::UnknownRef { base, repo, stderr } => write!(
                f,
                "base '{base}' does not resolve to a commit in {}: {}",
                repo.display(),
                stderr.trim()
            ),
            BaseError::NoDefaultBranch { remote } => {
                write!(f, "could not tell {remote}'s default branch; pass --base")
            }
            BaseError::SeveralRemotes { repo } => write!(
                f,
                "{} has several remotes and none is origin; pass --base <remote>/<branch>",
                repo.display()
            ),
            BaseError::UnbornHead { repo, stderr } => write!(
                f,
                "{} has no commit at HEAD to fork from: {}",
                repo.display(),
                stderr.trim()
            ),
            BaseError::Remote { remote, op, stderr } => {
                write!(
                    f,
                    "could not {op} from remote '{remote}': {}",
                    stderr.trim()
                )
            }
            BaseError::Git(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for BaseError {}

impl From<WorktreeError> for BaseError {
    fn from(err: WorktreeError) -> Self {
        BaseError::Git(err)
    }
}

/// Finishes of one git invocation made by [`run_git_resolve`].
struct GitRun {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

enum Ran {
    Done(GitRun),
    TimedOut,
}

/// Runs git for base resolution: no prompts, no stdin, killed when dropped,
/// and killed after `timeout` when one is given.
async fn run_git_resolve(
    repo: &Path,
    args: &[&str],
    timeout: Option<Duration>,
) -> Result<Ran, WorktreeError> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Not kill_on_drop: that sends SIGKILL, which leaves a ref
        // `.lock` file behind if git is mid-fetch. `TermOnDrop` sends
        // SIGTERM, which git cleans up after.
        .kill_on_drop(false);
    let child = cmd.spawn().map_err(WorktreeError::Spawn)?;
    let mut guard = TermOnDrop(Some(child));
    let child = guard.0.as_mut().expect("child present");
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let work = async {
        use tokio::io::AsyncReadExt;
        let mut out = Vec::new();
        let mut err = Vec::new();
        let read_out = async {
            if let Some(s) = stdout.as_mut() {
                s.read_to_end(&mut out).await?;
            }
            Ok::<_, std::io::Error>(())
        };
        let read_err = async {
            if let Some(s) = stderr.as_mut() {
                s.read_to_end(&mut err).await?;
            }
            Ok::<_, std::io::Error>(())
        };
        let (a, b) = tokio::join!(read_out, read_err);
        a?;
        b?;
        let status = child.wait().await?;
        Ok::<_, std::io::Error>((status, out, err))
    };
    let result = match timeout {
        Some(limit) => match tokio::time::timeout(limit, work).await {
            Ok(result) => result,
            Err(_) => {
                // SIGTERM git and wait for it here, while the caller still
                // holds the per-repo lock, so git has removed its ref lock
                // file before the next create can start a fetch.
                if let Some(child) = guard.0.take() {
                    terminate_and_reap(child).await;
                }
                return Ok(Ran::TimedOut);
            }
        },
        None => work.await,
    }
    .map_err(WorktreeError::Spawn)?;
    guard.0 = None;
    let (status, out, err) = result;
    Ok(Ran::Done(GitRun {
        code: status.code(),
        stdout: String::from_utf8_lossy(&out).trim().to_string(),
        stderr: String::from_utf8_lossy(&err).trim().to_string(),
    }))
}

/// Sends SIGTERM to a still-running git when dropped (timeout or a cancelled
/// request) and reaps it in the background, escalating to SIGKILL after a
/// grace period. SIGTERM lets git remove the ref lock files it holds.
struct TermOnDrop(Option<tokio::process::Child>);

impl Drop for TermOnDrop {
    fn drop(&mut self) {
        let Some(child) = self.0.take() else {
            return;
        };
        if let Some(pid) = child.id() {
            // SAFETY: plain signal to a child pid we own and have not reaped.
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGTERM);
            }
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(reap_or_kill(child));
        }
    }
}

/// How long a SIGTERMed git gets to exit before it is SIGKILLed.
const TERM_GRACE: Duration = Duration::from_secs(10);

/// Waits for an already-SIGTERMed git; past the grace period, SIGKILLs it
/// (which can leave a ref lock file, so it is logged).
async fn reap_or_kill(mut child: tokio::process::Child) {
    if tokio::time::timeout(TERM_GRACE, child.wait())
        .await
        .is_err()
    {
        tracing::warn!(
            pid = child.id(),
            "git ignored SIGTERM for {}s; sending SIGKILL (a ref lock file may remain)",
            TERM_GRACE.as_secs()
        );
        let _ = child.kill().await;
    }
}

async fn terminate_and_reap(child: tokio::process::Child) {
    if let Some(pid) = child.id() {
        // SAFETY: plain signal to a child pid we own and have not reaped.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }
    reap_or_kill(child).await;
}

fn timed_out_text(limit: Duration) -> String {
    if limit.subsec_nanos() == 0 {
        format!("timed out after {}s", limit.as_secs())
    } else {
        format!("timed out after {:.1}s", limit.as_secs_f64())
    }
}

/// Resolves the commit a new task forks from (see the rules on
/// `create_task_from`), serialised per repository so concurrent fetches into
/// one repo cannot collide. Never reads or moves the checkout's HEAD.
pub async fn resolve_base(
    repo: &Path,
    base: Option<&str>,
    network_timeout: Duration,
) -> Result<ResolvedBase, BaseError> {
    if !repo.is_absolute() {
        return Err(WorktreeError::RepoNotAbsolute(repo.to_path_buf()).into());
    }
    ensure_git_repo(repo).await?;
    if base == Some("") {
        return Err(BaseError::Empty);
    }
    let _lock = repo_lock(repo).await?;
    resolve_base_locked(repo, base, network_timeout).await
}

/// The per-repository lock: one key per common git directory (linked
/// worktrees share it), held by base resolution and by `git worktree add`.
async fn repo_lock(repo: &Path) -> Result<KeyLock, WorktreeError> {
    let common = git_common_dir(repo).await?;
    Ok(KeyLock::acquire_key(format!("base:{}", common.display())).await)
}

async fn resolve_base_locked(
    repo: &Path,
    base: Option<&str>,
    timeout: Duration,
) -> Result<ResolvedBase, BaseError> {
    let remotes_out = run_git_stdout(repo, &["remote"]).await?;
    let remotes: Vec<&str> = remotes_out.lines().map(str::trim).collect();
    if let Some(base) = base {
        if let Some((remote, branch)) = split_remote_form(repo, &remotes, base).await? {
            return fetch_and_resolve(repo, remote, branch, base, timeout).await;
        }
        return resolve_local(repo, base, base).await;
    }
    let remote = if remotes.contains(&"origin") {
        "origin"
    } else if remotes.len() == 1 {
        remotes[0]
    } else if remotes.is_empty() {
        return resolve_head(repo).await;
    } else {
        return Err(BaseError::SeveralRemotes {
            repo: repo.to_path_buf(),
        });
    };
    let run = run_git_resolve(
        repo,
        &["ls-remote", "--symref", "--end-of-options", remote, "HEAD"],
        Some(timeout),
    )
    .await?;
    let out = match run {
        Ran::TimedOut => {
            return Err(BaseError::Remote {
                remote: remote.to_string(),
                op: "ls-remote",
                stderr: timed_out_text(timeout),
            });
        }
        Ran::Done(out) if out.code != Some(0) => {
            return Err(BaseError::Remote {
                remote: remote.to_string(),
                op: "ls-remote",
                stderr: out.stderr,
            });
        }
        Ran::Done(out) => out,
    };
    let branch = out
        .stdout
        .lines()
        .find_map(|line| {
            line.strip_prefix("ref: refs/heads/")
                .and_then(|rest| rest.strip_suffix("\tHEAD"))
        })
        .filter(|b| !b.is_empty() && *b != "HEAD")
        .ok_or_else(|| BaseError::NoDefaultBranch {
            remote: remote.to_string(),
        })?;
    if !valid_branch(repo, branch).await? {
        return Err(BaseError::NoDefaultBranch {
            remote: remote.to_string(),
        });
    }
    fetch_and_resolve(repo, remote, branch, &format!("{remote}/{branch}"), timeout).await
}

async fn valid_branch(repo: &Path, branch: &str) -> Result<bool, WorktreeError> {
    let name = format!("refs/heads/{branch}");
    match run_git_resolve(repo, &["check-ref-format", &name], None).await? {
        Ran::Done(out) => Ok(out.code == Some(0)),
        Ran::TimedOut => Ok(false),
    }
}

/// `Some((remote, branch))` when `base` is `<remote>/<branch>` for one of the
/// repo's remotes (longest remote name wins) and `<branch>` is a plain branch
/// name; `None` means "resolve it locally".
async fn split_remote_form<'a>(
    repo: &Path,
    remotes: &[&'a str],
    base: &'a str,
) -> Result<Option<(&'a str, &'a str)>, WorktreeError> {
    let best = remotes
        .iter()
        .filter(|r| !r.is_empty() && base.strip_prefix(**r).is_some_and(|x| x.starts_with('/')))
        .max_by_key(|r| r.len());
    let Some(remote) = best else {
        return Ok(None);
    };
    let branch = &base[remote.len() + 1..];
    if branch.is_empty() || branch == "HEAD" || !valid_branch(repo, branch).await? {
        return Ok(None);
    }
    Ok(Some((remote, branch)))
}

async fn resolve_local(repo: &Path, rev: &str, base_ref: &str) -> Result<ResolvedBase, BaseError> {
    let spec = format!("{rev}^{{commit}}");
    match run_git_resolve(
        repo,
        &["rev-parse", "--verify", "--end-of-options", &spec],
        None,
    )
    .await?
    {
        Ran::Done(out) if out.code == Some(0) => Ok(ResolvedBase {
            base_ref: base_ref.to_string(),
            base_commit: out.stdout,
        }),
        Ran::Done(out) => Err(BaseError::UnknownRef {
            base: base_ref.to_string(),
            repo: repo.to_path_buf(),
            stderr: out.stderr,
        }),
        Ran::TimedOut => unreachable!("no timeout was set"),
    }
}

async fn resolve_head(repo: &Path) -> Result<ResolvedBase, BaseError> {
    match resolve_local(repo, "HEAD", "HEAD").await {
        Err(BaseError::UnknownRef { repo, stderr, .. }) => {
            Err(BaseError::UnbornHead { repo, stderr })
        }
        other => other,
    }
}

async fn fetch_and_resolve(
    repo: &Path,
    remote: &str,
    branch: &str,
    base_ref: &str,
    timeout: Duration,
) -> Result<ResolvedBase, BaseError> {
    let tracking = format!("refs/remotes/{remote}/{branch}");
    let refspec = format!("+refs/heads/{branch}:{tracking}");
    let fetch = run_git_resolve(
        repo,
        &[
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            "--end-of-options",
            remote,
            &refspec,
        ],
        Some(timeout),
    )
    .await?;
    let fetch_err = match fetch {
        Ran::Done(out) if out.code == Some(0) => {
            return resolve_local(repo, &tracking, base_ref).await;
        }
        Ran::Done(out) => out.stderr,
        Ran::TimedOut => timed_out_text(timeout),
    };
    // Both "no such branch" and "remote unreachable" exit 128 from fetch, so
    // ask the remote directly which one it was.
    let head_ref = format!("refs/heads/{branch}");
    let probe = run_git_resolve(
        repo,
        &[
            "ls-remote",
            "--exit-code",
            "--end-of-options",
            remote,
            &head_ref,
        ],
        Some(timeout),
    )
    .await?;
    let stderr = match probe {
        Ran::Done(out) if out.code == Some(2) => {
            return Err(BaseError::UnknownRef {
                base: base_ref.to_string(),
                repo: repo.to_path_buf(),
                stderr: fetch_err,
            });
        }
        Ran::Done(out) if out.code == Some(0) => fetch_err,
        Ran::Done(out) => format!("{fetch_err}; ls-remote: {}", out.stderr),
        Ran::TimedOut => format!("{fetch_err}; ls-remote: {}", timed_out_text(timeout)),
    };
    Err(BaseError::Remote {
        remote: remote.to_string(),
        op: "fetch",
        stderr,
    })
}

async fn run_git(repo: &Path, args: &[&str]) -> Result<(), WorktreeError> {
    run_git_stdout(repo, args).await.map(|_| ())
}

async fn run_git_stdout(repo: &Path, args: &[&str]) -> Result<String, WorktreeError> {
    run_git_locale(repo, args, None).await
}

/// [`run_git_stdout`] with `LC_ALL` set for the child when `locale` is given.
async fn run_git_locale(
    repo: &Path,
    args: &[&str],
    locale: Option<&str>,
) -> Result<String, WorktreeError> {
    let mut command = Command::new("git");
    if let Some(locale) = locale {
        command.env("LC_ALL", locale);
    }
    let output = command
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Without this, dropping the `.output()` future (e.g. the calling
        // task cancelled via `KeyLock`'s cancellation path) leaves the
        // spawned git process running in the background, free to keep
        // mutating the worktree after the lock protecting it has already
        // been released. Matches the convention in `adapter/claude.rs`.
        .kill_on_drop(true)
        .output()
        .await
        .map_err(WorktreeError::Spawn)?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        Err(WorktreeError::GitFailed {
            args: args.iter().map(|s| s.to_string()).collect(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

/// What a worktree looked like at one moment (#172): enough to tell whether a
/// read-only role's turn changed it. Ignored files are not part of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeSnapshot {
    pub head: String,
    /// The full ref `HEAD` points at (`refs/heads/…`), or `""` when detached.
    pub branch: String,
    /// Lowercase hex SHA-256 of the raw `git status --porcelain=v1 -z
    /// --untracked-files=all` bytes followed by the id of a tree holding the
    /// content of every non-ignored file (so rewriting a file that was
    /// already dirty changes it too).
    pub status_sha256: String,
    pub status_entries: usize,
    /// The first [`STATUS_PREVIEW_LEN`] entries, one line each.
    pub status_preview: Vec<String>,
}

pub const STATUS_PREVIEW_LEN: usize = 20;

async fn run_git_raw(
    dir: &Path,
    args: &[&str],
) -> Result<(Option<i32>, Vec<u8>, String), WorktreeError> {
    run_git_raw_env(dir, args, None).await
}

async fn run_git_raw_env(
    dir: &Path,
    args: &[&str],
    index_file: Option<&Path>,
) -> Result<(Option<i32>, Vec<u8>, String), WorktreeError> {
    let mut command = Command::new("git");
    if let Some(index_file) = index_file {
        command.env("GIT_INDEX_FILE", index_file);
    }
    let output = command
        .arg("-C")
        .arg(dir)
        .arg("--no-optional-locks")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(WorktreeError::Spawn)?;
    Ok((
        output.status.code(),
        output.stdout,
        String::from_utf8_lossy(&output.stderr).into_owned(),
    ))
}

fn git_failed(args: &[&str], stderr: String) -> WorktreeError {
    WorktreeError::GitFailed {
        args: args.iter().map(|s| s.to_string()).collect(),
        stderr,
    }
}

/// Reads HEAD, the branch and `git status` of `dir` (#172).
pub async fn snapshot(dir: &Path) -> Result<WorktreeSnapshot, WorktreeError> {
    use sha2::{Digest, Sha256};

    let args = ["rev-parse", "HEAD"];
    let (code, stdout, stderr) = run_git_raw(dir, &args).await?;
    if code != Some(0) {
        return Err(git_failed(&args, stderr));
    }
    let head = String::from_utf8_lossy(&stdout).trim().to_string();

    let args = ["symbolic-ref", "-q", "HEAD"];
    let (code, stdout, stderr) = run_git_raw(dir, &args).await?;
    let branch = match code {
        Some(0) => String::from_utf8_lossy(&stdout).trim().to_string(),
        Some(1) if stdout.is_empty() && stderr.trim().is_empty() => String::new(),
        _ => return Err(git_failed(&args, stderr)),
    };

    let args = ["status", "--porcelain=v1", "-z", "--untracked-files=all"];
    let (code, status, stderr) = run_git_raw(dir, &args).await?;
    if code != Some(0) {
        return Err(git_failed(&args, stderr));
    }
    // The staged content: a partly staged file can be re-staged with other
    // bytes without moving the status line or the working-tree content.
    let args = [
        "diff",
        "--cached",
        "--binary",
        "--no-ext-diff",
        "--no-textconv",
    ];
    let (code, staged, stderr) = run_git_raw(dir, &args).await?;
    if code != Some(0) {
        return Err(git_failed(&args, stderr));
    }
    let tree = content_tree(dir).await?;
    let mut hasher = Sha256::new();
    hasher.update(&status);
    hasher.update(b"\0staged:");
    hasher.update(&staged);
    hasher.update(b"\0tree:");
    hasher.update(tree.as_bytes());
    let status_sha256 = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let entries = parse_status_entries(&status);
    Ok(WorktreeSnapshot {
        head,
        branch,
        status_sha256,
        status_entries: entries.len(),
        status_preview: entries.into_iter().take(STATUS_PREVIEW_LEN).collect(),
    })
}

/// The id of a tree holding the current content of every non-ignored file,
/// built in a throwaway index so the real index is left alone. (It does write
/// the file contents into the object database as loose objects.)
async fn content_tree(dir: &Path) -> Result<String, WorktreeError> {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let scratch = std::env::temp_dir().join(format!(
        "chocofactoryd-snapshot-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&scratch).map_err(WorktreeError::Spawn)?;
    /// Removes the scratch directory even if the future is dropped mid-way.
    struct RemoveOnDrop(PathBuf);
    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = RemoveOnDrop(scratch.clone());
    let index = scratch.join("index");
    async {
        let args = ["add", "-A", "--", "."];
        let (code, _, stderr) = run_git_raw_env(dir, &args, Some(&index)).await?;
        if code != Some(0) {
            return Err(git_failed(&args, stderr));
        }
        let args = ["write-tree"];
        let (code, stdout, stderr) = run_git_raw_env(dir, &args, Some(&index)).await?;
        if code != Some(0) {
            return Err(git_failed(&args, stderr));
        }
        Ok(String::from_utf8_lossy(&stdout).trim().to_string())
    }
    .await
}

/// Splits `-z` porcelain output into entries. A rename or copy entry carries
/// its original path in the next field.
fn parse_status_entries(raw: &[u8]) -> Vec<String> {
    let mut fields = raw
        .split(|b| *b == 0)
        .filter(|f| !f.is_empty())
        .map(|f| String::from_utf8_lossy(f).into_owned());
    let mut entries = Vec::new();
    while let Some(field) = fields.next() {
        let xy: Vec<char> = field.chars().take(2).collect();
        let renamed = xy.iter().any(|c| matches!(c, 'R' | 'C'));
        if renamed && let Some(orig) = fields.next() {
            let path = field.get(3..).unwrap_or("");
            let status = field.get(..2).unwrap_or("");
            entries.push(format!("{status} {orig} -> {path}"));
        } else {
            entries.push(field);
        }
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn git(repo: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    async fn init_repo(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        git(dir, &["init", "-q"]).await;
        git(dir, &["config", "user.email", "test@example.com"]).await;
        git(dir, &["config", "user.name", "Test"]).await;
        std::fs::write(dir.join("README.md"), "hello\n").unwrap();
        git(dir, &["add", "."]).await;
        git(dir, &["commit", "-q", "-m", "init"]).await;
    }

    #[tokio::test]
    async fn snapshot_tracks_head_branch_and_status() {
        let repo = tempdir().join("repo");
        init_repo(&repo).await;
        let head = run_git_stdout(&repo, &["rev-parse", "HEAD"]).await.unwrap();
        let branch = run_git_stdout(&repo, &["symbolic-ref", "HEAD"])
            .await
            .unwrap();

        let clean = snapshot(&repo).await.unwrap();
        assert_eq!(clean.head, head);
        assert_eq!(clean.branch, branch);
        assert!(clean.branch.starts_with("refs/heads/"));
        assert_eq!(clean.status_entries, 0);
        assert_eq!(snapshot(&repo).await.unwrap(), clean);

        std::fs::write(repo.join(".gitignore"), "ignored.txt\n").unwrap();
        git(&repo, &["add", ".gitignore"]).await;
        git(&repo, &["commit", "-q", "-m", "ignore"]).await;
        let clean = snapshot(&repo).await.unwrap();
        std::fs::write(repo.join("ignored.txt"), "x").unwrap();
        assert_eq!(snapshot(&repo).await.unwrap(), clean);

        std::fs::create_dir_all(repo.join("sub")).unwrap();
        std::fs::write(repo.join("sub/new.txt"), "x").unwrap();
        let dirty = snapshot(&repo).await.unwrap();
        assert_eq!(dirty.status_entries, 1);
        assert_eq!(dirty.status_preview, vec!["?? sub/new.txt".to_string()]);
        assert_ne!(dirty.status_sha256, clean.status_sha256);

        git(&repo, &["checkout", "-q", "--detach"]).await;
        assert_eq!(snapshot(&repo).await.unwrap().branch, "");
    }

    #[tokio::test]
    async fn snapshot_sees_a_content_change_to_an_already_dirty_file() {
        let repo = tempdir().join("repo");
        init_repo(&repo).await;
        std::fs::write(repo.join("README.md"), "edited once\n").unwrap();
        std::fs::write(repo.join("new.txt"), "one\n").unwrap();
        let before = snapshot(&repo).await.unwrap();
        assert_eq!(before.status_entries, 2);

        std::fs::write(repo.join("README.md"), "edited twice\n").unwrap();
        let tracked = snapshot(&repo).await.unwrap();
        assert_eq!(tracked.status_entries, 2);
        assert_ne!(tracked.status_sha256, before.status_sha256);

        std::fs::write(repo.join("new.txt"), "two\n").unwrap();
        let untracked = snapshot(&repo).await.unwrap();
        assert_ne!(untracked.status_sha256, tracked.status_sha256);
        assert_eq!(snapshot(&repo).await.unwrap(), untracked);
    }

    #[tokio::test]
    async fn snapshot_sees_a_restaged_file_whose_working_copy_did_not_change() {
        let repo = tempdir().join("repo");
        init_repo(&repo).await;
        std::fs::write(repo.join("README.md"), "one\n").unwrap();
        git(&repo, &["add", "README.md"]).await;
        std::fs::write(repo.join("README.md"), "two\n").unwrap();
        let before = snapshot(&repo).await.unwrap();

        std::fs::write(repo.join("README.md"), "three\n").unwrap();
        git(&repo, &["add", "README.md"]).await;
        std::fs::write(repo.join("README.md"), "two\n").unwrap();
        let after = snapshot(&repo).await.unwrap();
        // Same status line (MM), same working copy, different staged bytes.
        assert_eq!(after.status_preview, before.status_preview);
        assert_ne!(after.status_sha256, before.status_sha256);
    }

    #[tokio::test]
    async fn snapshot_errors_when_the_content_tree_cannot_be_built() {
        let repo = tempdir().join("repo");
        init_repo(&repo).await;
        git(&repo, &["config", "filter.broken.clean", "false"]).await;
        git(&repo, &["config", "filter.broken.required", "true"]).await;
        std::fs::write(repo.join(".gitattributes"), "*.dat filter=broken\n").unwrap();
        std::fs::write(repo.join("x.dat"), "payload\n").unwrap();
        let err = snapshot(&repo).await.unwrap_err();
        assert!(err.to_string().contains("add"), "{err}");
    }

    #[tokio::test]
    async fn snapshot_shows_a_rename_with_its_original_path() {
        let repo = tempdir().join("repo");
        init_repo(&repo).await;
        git(&repo, &["mv", "README.md", "MOVED.md"]).await;
        let snap = snapshot(&repo).await.unwrap();
        assert_eq!(snap.status_entries, 1);
        assert_eq!(snap.status_preview, vec!["R  README.md -> MOVED.md"]);
    }

    #[tokio::test]
    async fn snapshot_errors_outside_a_git_repository() {
        let dir = tempdir();
        std::fs::write(dir.join(".git"), "gitdir: /nonexistent\n").unwrap();
        assert!(snapshot(&dir).await.is_err());
    }

    fn tempdir() -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "chocofactoryd-worktree-test-{}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn worktree_path_places_sibling_dir_next_to_repo() {
        let repo = Path::new("/home/user/myrepo");
        let path = worktree_path(repo, "myproject", "task-123").unwrap();
        assert_eq!(path, Path::new("/home/user/myproject-wt-task-123"));
    }

    #[test]
    fn worktree_path_rejects_repo_with_no_parent() {
        let err = worktree_path(Path::new("/"), "myproject", "task-123").unwrap_err();
        assert!(matches!(err, WorktreeError::NoParentDir(_)));
    }

    #[test]
    fn worktree_path_rejects_path_traversal_in_project() {
        let repo = Path::new("/home/user/myrepo");
        let err = worktree_path(repo, "../../etc", "task-123").unwrap_err();
        assert!(matches!(
            err,
            WorktreeError::InvalidIdentifier {
                kind: "project",
                ..
            }
        ));
    }

    #[test]
    fn worktree_path_rejects_slash_in_task_id() {
        let repo = Path::new("/home/user/myrepo");
        let err = worktree_path(repo, "myproject", "task/../../evil").unwrap_err();
        assert!(matches!(
            err,
            WorktreeError::InvalidIdentifier {
                kind: "task_id",
                ..
            }
        ));
    }

    #[test]
    fn worktree_path_rejects_empty_identifiers() {
        let repo = Path::new("/home/user/myrepo");
        assert!(worktree_path(repo, "", "task-123").is_err());
        assert!(worktree_path(repo, "myproject", "").is_err());
    }

    #[test]
    fn worktree_path_rejects_relative_repo() {
        // A relative `repo` would make `worktree_path`'s sibling-directory
        // resolution depend on the daemon's current working directory.
        let err = worktree_path(Path::new("myrepo"), "myproject", "task-123").unwrap_err();
        assert!(matches!(err, WorktreeError::RepoNotAbsolute(_)));
    }

    #[test]
    fn worktree_path_rejects_lone_identifier_over_max_len() {
        let repo = Path::new("/home/user/myrepo");
        let too_long = "a".repeat(MAX_IDENTIFIER_LEN + 1);
        let err = worktree_path(repo, &too_long, "task-123").unwrap_err();
        assert!(matches!(
            err,
            WorktreeError::InvalidIdentifier {
                kind: "project",
                ..
            }
        ));
    }

    #[test]
    fn worktree_path_rejects_disallowed_characters() {
        let repo = Path::new("/home/user/myrepo");
        assert!(worktree_path(repo, "my project", "task-123").is_err());
        assert!(worktree_path(repo, "myproject", "task\n123").is_err());
    }

    #[test]
    fn branch_name_uses_task_prefix() {
        assert_eq!(branch_name("task-123"), "task/task-123");
    }

    #[tokio::test]
    async fn ensure_creates_worktree_on_new_branch() {
        let root = tempdir();
        let repo = root.join("myrepo");
        init_repo(&repo).await;

        let path = ensure(&repo, "myrepo", "task-1", None).await.unwrap();
        assert_eq!(path, root.join("myrepo-wt-task-1"));
        assert!(path.join("README.md").exists());

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn ensure_is_idempotent() {
        let root = tempdir();
        let repo = root.join("myrepo");
        init_repo(&repo).await;

        let first = ensure(&repo, "myrepo", "task-1", None).await.unwrap();
        let second = ensure(&repo, "myrepo", "task-1", None).await.unwrap();
        assert_eq!(first, second);

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn ensure_reuses_branch_if_worktree_dir_was_removed_by_hand() {
        let root = tempdir();
        let repo = root.join("myrepo");
        init_repo(&repo).await;

        let path = ensure(&repo, "myrepo", "task-1", None).await.unwrap();
        // Simulate a crash: the worktree dir is gone but git still thinks
        // it's registered and the branch survives.
        std::fs::remove_dir_all(&path).unwrap();

        let second = ensure(&repo, "myrepo", "task-1", None).await.unwrap();
        assert_eq!(second, path);
        assert!(path.join("README.md").exists());

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn ensure_errors_when_path_exists_but_is_not_a_git_worktree() {
        let root = tempdir();
        let repo = root.join("myrepo");
        init_repo(&repo).await;

        // Simulate a directory left behind by an interrupted `git
        // worktree add` (or an unrelated directory occupying the path):
        // it exists, but has no `.git`.
        let bogus_path = root.join("myrepo-wt-task-1");
        std::fs::create_dir_all(&bogus_path).unwrap();
        std::fs::write(bogus_path.join("stray.txt"), "not a worktree\n").unwrap();

        let err = ensure(&repo, "myrepo", "task-1", None).await.unwrap_err();
        assert!(matches!(err, WorktreeError::PathOccupied(p) if p == bogus_path));

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn ensure_errors_when_worktree_checkout_is_incomplete() {
        let root = tempdir();
        let repo = root.join("myrepo");
        init_repo(&repo).await;

        let path = ensure(&repo, "myrepo", "task-1", None).await.unwrap();

        // Simulate a crash landing between `git worktree add` finishing
        // (which writes the `.git` gitlink before populating files) and
        // our own completion marker being written, by deleting just the
        // marker and leaving everything else as `add` left it.
        let admin_dir = worktree_admin_dir(&path).unwrap();
        std::fs::remove_file(admin_dir.join(COMPLETE_MARKER)).unwrap();

        let err = ensure(&repo, "myrepo", "task-1", None).await.unwrap_err();
        assert!(matches!(err, WorktreeError::PathOccupied(p) if p == path));

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn ensure_errors_when_existing_path_belongs_to_a_different_repo() {
        let root = tempdir();
        let repo_a = root.join("repo-a");
        let repo_b = root.join("repo-b");
        init_repo(&repo_a).await;
        init_repo(&repo_b).await;

        // repo_a and repo_b share the same parent, so they compute the
        // identical worktree path for the same (project, task_id) pair.
        // ensure() for repo_a must not accept a worktree that's actually
        // registered under repo_b's admin directory.
        let path_b = ensure(&repo_b, "shared-name", "task-1", None)
            .await
            .unwrap();

        let err = ensure(&repo_a, "shared-name", "task-1", None)
            .await
            .unwrap_err();
        assert!(matches!(err, WorktreeError::PathOccupied(p) if p == path_b));

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn ensure_is_idempotent_when_repo_is_itself_a_linked_worktree() {
        let root = tempdir();
        let main_repo = root.join("myrepo");
        init_repo(&main_repo).await;

        // A linked worktree's `.git` is a *file* (gitlink), not a
        // directory. `git_common_dir` resolves through it to the shared
        // main repo's real git-dir either way, so using one as `repo` for
        // a nested task must work correctly and idempotently, not just
        // succeed once and then break (the bug this replaced).
        let nested_repo = ensure(&main_repo, "myrepo", "outer-task", None)
            .await
            .unwrap();

        let first = ensure(&nested_repo, "innerproject", "inner-task", None)
            .await
            .unwrap();
        let second = ensure(&nested_repo, "innerproject", "inner-task", None)
            .await
            .unwrap();
        assert_eq!(first, second);
        assert!(first.join("README.md").exists());

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn ensure_is_idempotent_against_a_bare_repo() {
        let root = tempdir();
        let plain_repo = root.join("plain");
        init_repo(&plain_repo).await;

        // A bare repo has no `.git` at all — the repo directory itself
        // *is* the git-dir. `git_common_dir` must resolve this correctly
        // (rather than assuming `<repo>/.git`) for idempotency to hold.
        let bare_repo = root.join("bare.git");
        git(
            &root,
            &[
                "clone",
                "--bare",
                "-q",
                plain_repo.to_str().unwrap(),
                bare_repo.to_str().unwrap(),
            ],
        )
        .await;

        let first = ensure(&bare_repo, "myproject", "task-1", None)
            .await
            .unwrap();
        let second = ensure(&bare_repo, "myproject", "task-1", None)
            .await
            .unwrap();
        assert_eq!(first, second);
        assert!(first.join("README.md").exists());

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn ensure_is_idempotent_against_a_separate_git_dir_repo() {
        let root = tempdir();
        let git_dir = root.join("elsewhere.git");
        let repo = root.join("myrepo");

        std::fs::create_dir_all(&repo).unwrap();
        git(
            &repo,
            &[
                "init",
                "-q",
                &format!("--separate-git-dir={}", git_dir.to_str().unwrap()),
            ],
        )
        .await;
        git(&repo, &["config", "user.email", "test@example.com"]).await;
        git(&repo, &["config", "user.name", "Test"]).await;
        std::fs::write(repo.join("README.md"), "hello\n").unwrap();
        git(&repo, &["add", "."]).await;
        git(&repo, &["commit", "-q", "-m", "init"]).await;

        // `repo`'s `.git` is a gitlink pointing at `git_dir` — the same
        // *shape* as a linked worktree or submodule, but a perfectly
        // ordinary standalone repo. It must not be treated as occupied.
        let first = ensure(&repo, "myproject", "task-1", None).await.unwrap();
        let second = ensure(&repo, "myproject", "task-1", None).await.unwrap();
        assert_eq!(first, second);
        assert!(first.join("README.md").exists());

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn remove_surfaces_git_error_for_a_directory_that_is_not_a_worktree() {
        let root = tempdir();
        let repo = root.join("myrepo");
        init_repo(&repo).await;

        let bogus_path = root.join("myrepo-wt-task-1");
        std::fs::create_dir_all(&bogus_path).unwrap();

        let err = remove(&repo, "myrepo", "task-1").await.unwrap_err();
        assert!(matches!(err, WorktreeError::GitFailed { .. }));

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn concurrent_ensure_calls_for_same_task_do_not_race() {
        let root = tempdir();
        let repo = root.join("myrepo");
        init_repo(&repo).await;
        let repo = Arc::new(repo);

        let mut handles = Vec::new();
        for _ in 0..8 {
            let repo = Arc::clone(&repo);
            handles.push(tokio::spawn(async move {
                ensure(&repo, "myrepo", "task-1", None).await
            }));
        }

        let mut paths = Vec::new();
        for handle in handles {
            paths.push(handle.await.unwrap().unwrap());
        }
        assert!(paths.iter().all(|p| *p == paths[0]));
        assert!(paths[0].join("README.md").exists());

        std::fs::remove_dir_all(root.as_path()).ok();
    }

    #[tokio::test]
    async fn concurrent_ensure_for_different_task_ids_does_not_interfere() {
        let root = tempdir();
        let repo = root.join("myrepo");
        init_repo(&repo).await;
        let repo = Arc::new(repo);

        let (a, b) = tokio::join!(
            ensure(&repo, "myrepo", "task-a", None),
            ensure(&repo, "myrepo", "task-b", None),
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_ne!(a, b);
        assert!(a.join("README.md").exists());
        assert!(b.join("README.md").exists());

        std::fs::remove_dir_all(root.as_path()).ok();
    }

    #[tokio::test]
    async fn lock_map_entry_is_removed_after_calls_settle() {
        let root = tempdir();
        let repo = root.join("myrepo");
        init_repo(&repo).await;

        // Unique key so this assertion can't be affected by other tests'
        // entries in the process-wide `LOCKS` map running concurrently.
        let path = ensure(&repo, "lockmap-test-project", "lockmap-test-task", None)
            .await
            .unwrap();
        remove(&repo, "lockmap-test-project", "lockmap-test-task")
            .await
            .unwrap();

        let key = lock_key(&path);
        assert!(!LOCKS.lock().unwrap().contains_key(&key));

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn worktree_path_rejects_wt_substring_to_prevent_directory_collisions() {
        // ("foo", "bar-wt-baz") and ("foo-wt-bar", "baz") would otherwise
        // both resolve to the same on-disk directory ("foo-wt-bar-wt-baz")
        // via the `-wt-` join in `worktree_path`, silently aliasing two
        // unrelated tasks onto the same checkout/branch. Banning the
        // separator substring from either part rejects both instead of
        // handing back a path for either.
        let repo = Path::new("/home/user/myrepo");
        assert!(worktree_path(repo, "foo", "bar-wt-baz").is_err());
        assert!(worktree_path(repo, "foo-wt-bar", "baz").is_err());
    }

    #[test]
    fn worktree_path_rejects_combined_identifiers_that_exceed_filesystem_limit() {
        // Individually well within MAX_IDENTIFIER_LEN, but joined via
        // `-wt-` the path component would be 200 + 4 + 200 = 404 bytes,
        // past the typical 255-byte filesystem NAME_MAX.
        let repo = Path::new("/home/user/myrepo");
        let project = "a".repeat(200);
        let task_id = "b".repeat(200);
        let err = worktree_path(repo, &project, &task_id).unwrap_err();
        assert!(matches!(
            err,
            WorktreeError::CombinedIdentifierTooLong { .. }
        ));
    }

    #[tokio::test]
    async fn concurrent_ensure_and_remove_do_not_race() {
        let root = tempdir();
        let repo = root.join("myrepo");
        init_repo(&repo).await;
        ensure(&repo, "myrepo", "task-1", None).await.unwrap();
        let repo = Arc::new(repo);

        let mut handles = Vec::new();
        for i in 0..6 {
            let repo = Arc::clone(&repo);
            handles.push(tokio::spawn(async move {
                if i % 2 == 0 {
                    ensure(&repo, "myrepo", "task-1", None).await.map(|_| ())
                } else {
                    remove(&repo, "myrepo", "task-1").await
                }
            }));
        }
        for handle in handles {
            handle.await.unwrap().unwrap();
        }

        std::fs::remove_dir_all(root.as_path()).ok();
    }

    #[tokio::test]
    async fn remove_deletes_worktree_directory() {
        let root = tempdir();
        let repo = root.join("myrepo");
        init_repo(&repo).await;

        let path = ensure(&repo, "myrepo", "task-1", None).await.unwrap();
        assert!(path.exists());

        remove(&repo, "myrepo", "task-1").await.unwrap();
        assert!(!path.exists());

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn remove_is_idempotent_when_already_gone() {
        let root = tempdir();
        let repo = root.join("myrepo");
        init_repo(&repo).await;

        remove(&repo, "myrepo", "task-1").await.unwrap();

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn remove_force_discards_uncommitted_changes() {
        let root = tempdir();
        let repo = root.join("myrepo");
        init_repo(&repo).await;

        let path = ensure(&repo, "myrepo", "task-1", None).await.unwrap();
        std::fs::write(path.join("scratch.txt"), "uncommitted\n").unwrap();

        remove(&repo, "myrepo", "task-1").await.unwrap();
        assert!(!path.exists());

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn ensure_rejects_non_git_repo() {
        let root = tempdir();
        let not_a_repo = root.join("plain-dir");
        std::fs::create_dir_all(&not_a_repo).unwrap();

        let err = ensure(&not_a_repo, "myproject", "task-1", None)
            .await
            .unwrap_err();
        // The underlying git error should be preserved, not discarded.
        match &err {
            WorktreeError::NotAGitRepo { source, .. } => {
                assert!(matches!(source.as_ref(), WorktreeError::GitFailed { .. }));
            }
            other => panic!("expected NotAGitRepo, got {other:?}"),
        }

        std::fs::remove_dir_all(&root).ok();
    }

    // ---- delete_branch (#102) ----

    async fn git_out(repo: &Path, args: &[&str]) -> String {
        run_git_stdout(repo, args).await.unwrap()
    }

    /// A repo whose `origin` is a bare repo it has pushed `main` to, with a
    /// task worktree holding one extra commit on `task/<id>`.
    async fn repo_with_origin_and_task(root: &Path, id: &str) -> (PathBuf, PathBuf, String) {
        let repo = root.join("myrepo");
        init_repo(&repo).await;
        git(&repo, &["branch", "-M", "main"]).await;
        let bare = root.join("origin.git");
        std::fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "-q", "--bare"]).await;
        git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]).await;
        git(&repo, &["push", "-q", "-u", "origin", "main"]).await;
        let wt = ensure(&repo, "myrepo", id, None).await.unwrap();
        std::fs::write(wt.join("work.txt"), "work\n").unwrap();
        git(&wt, &["add", "."]).await;
        git(&wt, &["commit", "-q", "-m", "work"]).await;
        let tip = git_out(&wt, &["rev-parse", "HEAD"]).await;
        (repo, wt, tip)
    }

    async fn no_hook(_: String) -> bool {
        true
    }

    #[tokio::test]
    async fn delete_branch_removes_a_pushed_branch() {
        let root = tempdir();
        let (repo, wt, tip) = repo_with_origin_and_task(&root, "task-1").await;
        git(&wt, &["push", "-q", "-u", "origin", "HEAD"]).await;
        remove(&repo, "myrepo", "task-1").await.unwrap();
        let mut seen = None;
        let out = delete_branch(&repo, "myrepo", "task-1", true, |sha| {
            // The hook must run while the branch still exists: that is
            // what lets the caller record the tip before it is deleted.
            let still_there = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["show-ref", "--verify", "--quiet", "refs/heads/task/task-1"])
                .status()
                .unwrap()
                .success();
            assert!(still_there, "the hook ran after the branch was deleted");
            seen = Some(sha);
            async { true }
        })
        .await
        .unwrap();
        assert_eq!(out, BranchOutcome::Deleted { sha: tip.clone() });
        assert_eq!(seen, Some(tip));
        assert!(!branch_exists(&repo, "task/task-1").await);
        std::fs::remove_dir_all(&root).ok();
    }

    /// Fail closed: if git can't answer the "is it on a remote" question,
    /// the branch is not safe to delete.
    #[test]
    fn a_failed_safety_check_counts_as_not_safe() {
        let err = WorktreeError::GitFailed {
            args: vec!["for-each-ref".into()],
            stderr: "boom".into(),
        };
        let reason = unsafe_reason(Err(err)).expect("an error must not count as safe");
        assert!(reason.starts_with("not on any remote"), "{reason}");
        assert!(reason.contains("boom"), "{reason}");
        assert_eq!(unsafe_reason(Ok("abc refs/remotes/origin/x".into())), None);
        assert!(unsafe_reason(Ok(String::new())).is_some());
    }

    /// A failing `git branch -D` is an error, not a silent success.
    #[tokio::test]
    async fn delete_branch_reports_a_failed_delete() {
        let root = tempdir();
        let (repo, _wt, _tip) = repo_with_origin_and_task(&root, "task-1").await;
        remove(&repo, "myrepo", "task-1").await.unwrap();
        std::fs::write(repo.join(".git/refs/heads/task/task-1.lock"), "").unwrap();
        let err = delete_branch(&repo, "myrepo", "task-1", false, no_hook)
            .await
            .unwrap_err();
        assert!(matches!(err, WorktreeError::GitFailed { .. }), "{err:?}");
        assert!(branch_exists(&repo, "task/task-1").await);
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn delete_branch_removes_a_branch_merged_into_a_remote_main() {
        let root = tempdir();
        let (repo, wt, tip) = repo_with_origin_and_task(&root, "task-1").await;
        // Land the work on main and publish it, without ever pushing the
        // task branch itself.
        remove(&repo, "myrepo", "task-1").await.unwrap();
        let _ = wt;
        git(&repo, &["merge", "-q", "--ff-only", "task/task-1"]).await;
        git(&repo, &["push", "-q", "origin", "main"]).await;
        assert!(
            git_out(&repo, &["for-each-ref", "refs/remotes/origin/task"])
                .await
                .is_empty()
        );
        let out = delete_branch(&repo, "myrepo", "task-1", true, no_hook)
            .await
            .unwrap();
        assert_eq!(out, BranchOutcome::Deleted { sha: tip });
        assert!(!branch_exists(&repo, "task/task-1").await);
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn delete_branch_keeps_unpushed_work_when_only_if_safe() {
        let root = tempdir();
        let (repo, _wt, tip) = repo_with_origin_and_task(&root, "task-1").await;
        remove(&repo, "myrepo", "task-1").await.unwrap();
        let mut hook_ran = false;
        let out = delete_branch(&repo, "myrepo", "task-1", true, |_| {
            hook_ran = true;
            async { true }
        })
        .await
        .unwrap();
        match out {
            BranchOutcome::Kept { sha, reason } => {
                assert_eq!(sha, tip);
                assert!(reason.starts_with("not on any remote"), "{reason}");
            }
            other => panic!("expected Kept, got {other:?}"),
        }
        assert!(!hook_ran, "nothing is deleted, so nothing is announced");
        assert!(branch_exists(&repo, "task/task-1").await);
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn delete_branch_removes_unpushed_work_when_not_only_if_safe() {
        let root = tempdir();
        let (repo, _wt, tip) = repo_with_origin_and_task(&root, "task-1").await;
        remove(&repo, "myrepo", "task-1").await.unwrap();
        let out = delete_branch(&repo, "myrepo", "task-1", false, no_hook)
            .await
            .unwrap();
        assert_eq!(out, BranchOutcome::Deleted { sha: tip });
        assert!(!branch_exists(&repo, "task/task-1").await);
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn delete_branch_reports_an_absent_branch() {
        let root = tempdir();
        let repo = root.join("myrepo");
        init_repo(&repo).await;
        let out = delete_branch(&repo, "myrepo", "task-1", false, no_hook)
            .await
            .unwrap();
        assert_eq!(out, BranchOutcome::Absent);
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn branch_present_errors_when_git_cannot_answer() {
        let root = tempdir();
        // Not a repository: `show-ref` exits 128, which is not "absent".
        let err = branch_present(&root, "task/task-1").await.unwrap_err();
        assert!(matches!(err, WorktreeError::GitFailed { .. }), "{err:?}");
        std::fs::remove_dir_all(&root).ok();
    }

    /// If the tip could not be recorded, the branch must survive.
    #[tokio::test]
    async fn delete_branch_keeps_the_branch_when_the_tip_cannot_be_recorded() {
        let root = tempdir();
        let (repo, _wt, tip) = repo_with_origin_and_task(&root, "task-1").await;
        remove(&repo, "myrepo", "task-1").await.unwrap();
        let out = delete_branch(&repo, "myrepo", "task-1", false, |_| async { false })
            .await
            .unwrap();
        match out {
            BranchOutcome::Kept { sha, reason } => {
                assert_eq!(sha, tip);
                assert_eq!(reason, "could not record the branch tip on the timeline");
            }
            other => panic!("expected Kept, got {other:?}"),
        }
        assert!(branch_exists(&repo, "task/task-1").await);
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn delete_branch_refuses_while_the_worktree_exists() {
        let root = tempdir();
        let (repo, wt, _tip) = repo_with_origin_and_task(&root, "task-1").await;
        let mut hook_ran = false;
        let err = delete_branch(&repo, "myrepo", "task-1", false, |_| {
            hook_ran = true;
            async { true }
        })
        .await
        .unwrap_err();
        assert!(matches!(err, WorktreeError::PathOccupied(_)), "{err}");
        assert!(!hook_ran);
        assert!(wt.exists());
        assert!(branch_exists(&repo, "task/task-1").await);
        std::fs::remove_dir_all(&root).ok();
    }

    async fn rev(dir: &Path, what: &str) -> String {
        run_git_stdout(dir, &["rev-parse", what]).await.unwrap()
    }

    #[tokio::test]
    async fn ensure_forks_a_new_branch_at_start_and_at_head_without_one() {
        let root = tempdir();
        let repo = root.join("myrepo");
        init_repo(&repo).await;
        let first = rev(&repo, "HEAD").await;
        std::fs::write(repo.join("two.txt"), "2").unwrap();
        git(&repo, &["add", "."]).await;
        git(&repo, &["commit", "-q", "-m", "two"]).await;
        let second = rev(&repo, "HEAD").await;

        let at_start = ensure(&repo, "myrepo", "t-start", Some(&first))
            .await
            .unwrap();
        assert_eq!(rev(&at_start, "HEAD").await, first);
        let at_head = ensure(&repo, "myrepo", "t-head", None).await.unwrap();
        assert_eq!(rev(&at_head, "HEAD").await, second);
        // The checkout itself never moved.
        assert_eq!(rev(&repo, "HEAD").await, second);
    }

    #[tokio::test]
    async fn ensure_attaches_an_existing_branch_and_ignores_start() {
        let root = tempdir();
        let repo = root.join("myrepo");
        init_repo(&repo).await;
        let a = rev(&repo, "HEAD").await;
        git(&repo, &["branch", "task/t-1", &a]).await;
        git(&repo, &["checkout", "-q", "task/t-1"]).await;
        std::fs::write(repo.join("b.txt"), "b").unwrap();
        git(&repo, &["add", "."]).await;
        git(&repo, &["commit", "-q", "-m", "b"]).await;
        let b = rev(&repo, "HEAD").await;
        git(&repo, &["checkout", "-q", "-"]).await;
        git(&repo, &["checkout", "-q", "--detach", &a]).await;
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "c"]).await;
        let c = rev(&repo, "HEAD").await;
        assert_ne!(b, c);

        let path = ensure(&repo, "myrepo", "t-1", Some(&c)).await.unwrap();
        assert_eq!(rev(&path, "HEAD").await, b);
        let log = run_git_stdout(&path, &["rev-list", "HEAD"]).await.unwrap();
        assert!(log.contains(&a) && log.contains(&b));
    }

    #[tokio::test]
    async fn resolve_base_runs_concurrently_on_a_repo_and_its_linked_worktree() {
        let root = tempdir();
        let repo = root.join("myrepo");
        init_repo(&repo).await;
        let linked = ensure(&repo, "myrepo", "t-linked", None).await.unwrap();
        let head = rev(&repo, "HEAD").await;

        let (a, b) = tokio::join!(
            resolve_base(&repo, None, BASE_NETWORK_TIMEOUT),
            resolve_base(&linked, Some("HEAD"), BASE_NETWORK_TIMEOUT),
        );
        assert_eq!(a.unwrap().base_commit, head);
        assert_eq!(b.unwrap().base_commit, head);
        // Both took the same per-repository key, and it was released.
        let key = format!("base:{}", git_common_dir(&repo).await.unwrap().display());
        assert!(!LOCKS.lock().unwrap().contains_key(&key));
    }

    #[tokio::test]
    async fn resolve_base_rejects_a_non_repo_and_a_relative_path() {
        let root = tempdir();
        let err = resolve_base(&root, None, BASE_NETWORK_TIMEOUT)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            BaseError::Git(WorktreeError::NotAGitRepo { .. })
        ));
        let err = resolve_base(Path::new("rel"), None, BASE_NETWORK_TIMEOUT)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            BaseError::Git(WorktreeError::RepoNotAbsolute(_))
        ));
    }
}
