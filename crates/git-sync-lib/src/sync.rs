mod transport;

use crate::error::{Result, SyncError};
use chrono::Local;
use git2::{BranchType, FileFavor, MergeOptions, Oid, Repository, Status, StatusOptions};
use normalize_path::NormalizePath;
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};

use transport::fallback_commit_identity;
pub use transport::{CommandGitTransport, CommitOutcome, GitTransport};

/// Prefix for fallback branches created by git-sync
pub const FALLBACK_BRANCH_PREFIX: &str = "git-sync/";

/// Everything a sync decision depends on, frozen as immutable object IDs.
///
/// Once a snapshot is taken, all planning is pure computation over the object database.
/// Files changing on disk afterwards cannot change the outcome — they are caught by the
/// re-snapshot check in [`RepositorySynchronizer::apply`], which reports
/// [`SyncError::WorktreeBusy`] rather than applying a stale plan.
#[derive(Debug, Clone)]
struct SyncSnapshot {
    /// The branch HEAD pointed at when the snapshot was taken.
    branch: String,

    /// Commit HEAD pointed at.
    head_oid: Oid,

    /// `head_oid`'s tree.
    head_tree: Oid,

    /// The upstream tracking commit, if the branch has one.
    upstream_oid: Option<Oid>,

    /// Tree of the working tree as it was on disk, per `sync_new_files`.
    /// Equal to `head_tree` when there is nothing uncommitted to carry across.
    work_tree: Oid,
}

impl SyncSnapshot {
    /// Whether the working tree holds content that is not in `head_oid` and so has to be
    /// carried across any ref move.
    fn has_local_changes(&self) -> bool {
        self.work_tree != self.head_tree
    }

    /// The same snapshot, but replaying onto `oid` instead of the branch's own upstream.
    ///
    /// Used when returning from a conflict branch, where the commit to replay onto is the
    /// target branch rather than the fallback branch's upstream.
    fn with_upstream(mut self, oid: Oid) -> Self {
        self.upstream_oid = Some(oid);
        self
    }
}

/// A record of the paths git-sync itself wrote to the working tree, and when.
///
/// The file watcher's `EventFilter` drops `.git` paths but not working-tree files, so
/// without this every checkout generates an event burst that queues another sync, which
/// checks out again. Sharing this log with the watcher lets it recognize its own tail.
#[derive(Debug, Clone, Default)]
pub struct SelfWriteLog {
    inner: Arc<Mutex<HashMap<PathBuf, Instant>>>,
}

impl SelfWriteLog {
    /// Note that git-sync just wrote `paths`.
    ///
    /// Each path carries its own timestamp: recording a new batch must not extend the
    /// suppression window of paths written by an earlier one, or a real user edit to a
    /// file git-sync touched long ago would be dropped for as long as syncing continues.
    pub fn record(&self, paths: impl IntoIterator<Item = PathBuf>) {
        let Ok(mut guard) = self.inner.lock() else {
            // A poisoned lock only costs us watcher suppression, which is an optimization.
            return;
        };

        let now = Instant::now();
        for path in paths {
            guard.insert(path, now);
        }

        // Drop entries that can no longer suppress anything, so continuous syncing does
        // not grow the map without bound.
        guard.retain(|_, at| now.duration_since(*at) < Self::MAX_WINDOW);
    }

    /// Whether `path` was written by git-sync itself within `window`.
    pub fn wrote_recently(&self, path: &Path, window: Duration) -> bool {
        let Ok(guard) = self.inner.lock() else {
            return false;
        };

        guard
            .get(path)
            .is_some_and(|at| at.elapsed() <= window.min(Self::MAX_WINDOW))
    }

    /// Upper bound on how long a record is kept, independent of the caller's window. Keeps
    /// a stale record from suppressing a real edit to the same file much later.
    const MAX_WINDOW: Duration = Duration::from_secs(30);
}

/// The result of planning a rebase entirely in memory. No refs have moved and the working
/// tree has not been touched; the caller decides what to do with the outcome.
#[derive(Debug)]
enum RebaseOutcome {
    /// Nothing to replay.
    UpToDate,

    /// The replay succeeded; `new_head` is the rebased tip, not yet referenced by anything.
    Rebased { new_head: Oid },

    /// The replay hit a conflict. `paths` lists the conflicted files.
    Conflicted { paths: Vec<String> },

    /// The range cannot be replayed at all, independently of any conflict — currently only
    /// when it contains a merge commit, which an in-memory rebase cannot handle.
    ///
    /// Kept distinct from [`RebaseOutcome::Conflicted`] because the conflict-branch fallback
    /// cannot help here: the same unreplayable range blocks the return to the target branch
    /// on every later cycle, so taking it would strand the repository on the fallback branch.
    Unsupported { reason: String },
}

/// Configuration for the synchronizer
#[derive(Debug, Clone)]
pub struct SyncConfig {
    /// Whether to sync new/untracked files
    pub sync_new_files: bool,

    /// Whether to skip git hooks when committing
    pub skip_hooks: bool,

    /// Custom commit message (can include {hostname} and {timestamp} placeholders)
    pub commit_message: Option<String>,

    /// Remote name to sync with (e.g., "origin")
    pub remote_name: String,

    /// Branch name to sync (current working branch)
    pub branch_name: String,

    /// When true, create a fallback branch on merge conflicts instead of failing
    pub conflict_branch: bool,

    /// The target branch we want to track (used for returning from fallback)
    /// If None, defaults to the repository's default branch
    pub target_branch: Option<String>,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            sync_new_files: true, // Default to syncing untracked files
            skip_hooks: false,
            commit_message: None,
            remote_name: "origin".to_string(),
            branch_name: "main".to_string(),
            conflict_branch: false,
            target_branch: None,
        }
    }
}

/// Repository state that might prevent syncing
#[derive(Debug, Clone, PartialEq)]
pub enum RepositoryState {
    /// Repository is clean and ready
    Clean,

    /// Repository has uncommitted changes
    Dirty,

    /// Repository is in the middle of a rebase
    Rebasing,

    /// Repository is in the middle of a merge
    Merging,

    /// Repository is cherry-picking
    CherryPicking,

    /// Repository is bisecting
    Bisecting,

    /// Repository is applying patches (git am)
    ApplyingPatches,

    /// Repository is in the middle of a revert
    Reverting,

    /// HEAD is detached
    DetachedHead,
}

/// Sync state relative to remote
#[derive(Debug, Clone, PartialEq)]
pub enum SyncState {
    /// Local and remote are equal
    Equal,

    /// Local is ahead of remote
    Ahead(usize),

    /// Local is behind remote
    Behind(usize),

    /// Local and remote have diverged
    Diverged { ahead: usize, behind: usize },

    /// No upstream branch
    NoUpstream,
}

/// Unhandled file state that prevents sync
#[derive(Debug, Clone, PartialEq)]
pub enum UnhandledFileState {
    /// File has merge conflicts
    Conflicted { path: String },
}

/// 3-way file content for merging, shaped by conflict type.
#[derive(Debug)]
pub enum ConflictFileContent {
    /// Both sides modified the file (standard 3-way merge).
    /// `their_path` is set when their side also renamed the file.
    Content {
        path: String,
        their_path: Option<String>,
        ours: String,
        theirs: String,
        base: Option<String>,
    },
    /// Our side deleted the file; their side modified it.
    DeletedByUs {
        path: String,
        theirs: String,
        base: Option<String>,
    },
    /// Their side deleted the file; our side modified it.
    DeletedByThem {
        path: String,
        ours: String,
        base: Option<String>,
    },
    /// Both sides renamed the file to different paths. Content may also differ.
    RenameRename {
        our_path: String,
        their_path: String,
        ours: String,
        theirs: String,
        base: Option<String>,
    },
}

/// Resolution for a single conflict file.
#[derive(Debug, Clone)]
pub enum ResolvedFileContent {
    /// Write content to path (content conflicts; keep-side of delete conflicts).
    Written { path: String, content: String },
    /// Delete the file (accept-deletion side of delete conflicts).
    Deleted { path: String },
    /// Rename/rename: write to chosen_path, delete discarded_path.
    RenameResolved {
        chosen_path: String,
        discarded_path: String,
        content: String,
    },
}

/// State for tracking fallback branch return attempts (in-memory only)
#[derive(Debug, Clone, Default)]
pub struct FallbackState {
    /// The OID of the target branch when we last checked if return was possible
    /// Used to avoid redundant merge checks when target hasn't moved
    pub last_checked_target_oid: Option<Oid>,
}

/// Main synchronizer struct
pub struct RepositorySynchronizer {
    repo: Repository,
    config: SyncConfig,
    _repo_path: PathBuf,
    fallback_state: FallbackState,
    transport: Arc<dyn GitTransport>,
    /// Shared with the file watcher so our own checkouts don't queue further syncs.
    self_writes: SelfWriteLog,
}

impl RepositorySynchronizer {
    /// Create a new synchronizer for the given repository path
    pub fn new(repo_path: impl AsRef<Path>, config: SyncConfig) -> Result<Self> {
        Self::new_with_transport(repo_path, config, Arc::new(CommandGitTransport))
    }

    /// Create a new synchronizer with explicit git transport implementation
    pub fn new_with_transport(
        repo_path: impl AsRef<Path>,
        config: SyncConfig,
        transport: Arc<dyn GitTransport>,
    ) -> Result<Self> {
        let repo_path = repo_path.as_ref().to_path_buf();
        let repo = Repository::open(&repo_path).map_err(|_| SyncError::NotARepository {
            path: repo_path.display().to_string(),
        })?;

        Ok(Self {
            repo,
            config,
            _repo_path: repo_path,
            fallback_state: FallbackState::default(),
            transport,
            self_writes: SelfWriteLog::default(),
        })
    }

    /// Create a new synchronizer with auto-detected branch name
    pub fn new_with_detected_branch(
        repo_path: impl AsRef<Path>,
        config: SyncConfig,
    ) -> Result<Self> {
        Self::new_with_detected_branch_and_transport(
            repo_path,
            config,
            Arc::new(CommandGitTransport),
        )
    }

    /// Create a new synchronizer with auto-detected branch and explicit git transport
    pub fn new_with_detected_branch_and_transport(
        repo_path: impl AsRef<Path>,
        mut config: SyncConfig,
        transport: Arc<dyn GitTransport>,
    ) -> Result<Self> {
        let repo_path = repo_path.as_ref().to_path_buf();
        let repo = Repository::open(&repo_path).map_err(|_| SyncError::NotARepository {
            path: repo_path.display().to_string(),
        })?;

        // Try to detect current branch
        if let Ok(head) = repo.head() {
            if head.is_branch() {
                if let Some(branch_name) = head.shorthand() {
                    config.branch_name = branch_name.to_string();
                }
            }
        }

        Ok(Self {
            repo,
            config,
            _repo_path: repo_path,
            fallback_state: FallbackState::default(),
            transport,
            self_writes: SelfWriteLog::default(),
        })
    }

    /// A handle to the log of paths this synchronizer writes itself.
    ///
    /// Hand this to the file watcher so it can ignore the events our own checkouts produce.
    pub fn self_write_log(&self) -> SelfWriteLog {
        self.self_writes.clone()
    }

    /// Report self-writes into an existing log rather than a private one.
    ///
    /// Needed because a synchronizer is created fresh for each sync cycle, while the watcher
    /// consuming the log outlives all of them.
    pub fn with_self_write_log(mut self, log: SelfWriteLog) -> Self {
        self.self_writes = log;
        self
    }

    /// Note the paths a checkout just wrote, so the watcher can ignore them.
    fn record_self_writes(&self, paths: &[PathBuf]) {
        if !paths.is_empty() {
            debug!("Writing {} path(s) to the working tree", paths.len());
        }
        self.self_writes.record(paths.iter().cloned());
    }

    /// Get the current repository state
    pub fn get_repository_state(&self) -> Result<RepositoryState> {
        // Check if HEAD is detached
        match self.repo.head_detached() {
            Ok(true) => return Ok(RepositoryState::DetachedHead),
            Ok(false) => {}
            // Unborn branches are valid in bootstrap flows.
            Err(e) if e.code() == git2::ErrorCode::UnbornBranch => {}
            Err(e) => return Err(e.into()),
        }

        // Check for various in-progress operations
        let state = self.repo.state();
        match state {
            git2::RepositoryState::Clean => {
                // Check if working directory is dirty
                let mut status_opts = StatusOptions::new();
                status_opts.include_untracked(true);
                let statuses = self.repo.statuses(Some(&mut status_opts))?;

                if statuses.is_empty() {
                    Ok(RepositoryState::Clean)
                } else {
                    Ok(RepositoryState::Dirty)
                }
            }
            git2::RepositoryState::Merge => Ok(RepositoryState::Merging),
            git2::RepositoryState::Rebase
            | git2::RepositoryState::RebaseInteractive
            | git2::RepositoryState::RebaseMerge => Ok(RepositoryState::Rebasing),
            git2::RepositoryState::CherryPick | git2::RepositoryState::CherryPickSequence => {
                Ok(RepositoryState::CherryPicking)
            }
            git2::RepositoryState::Revert | git2::RepositoryState::RevertSequence => {
                Ok(RepositoryState::Reverting)
            }
            git2::RepositoryState::Bisect => Ok(RepositoryState::Bisecting),
            git2::RepositoryState::ApplyMailbox | git2::RepositoryState::ApplyMailboxOrRebase => {
                Ok(RepositoryState::ApplyingPatches)
            }
        }
    }

    /// Check if there are local changes that need to be committed
    pub fn has_local_changes(&self) -> Result<bool> {
        let mut status_opts = StatusOptions::new();
        status_opts.include_untracked(self.config.sync_new_files);

        let statuses = self.repo.statuses(Some(&mut status_opts))?;

        for entry in statuses.iter() {
            let status = entry.status();
            let tracked_or_staged_changes = Status::WT_MODIFIED
                | Status::WT_DELETED
                | Status::WT_RENAMED
                | Status::WT_TYPECHANGE
                | Status::INDEX_MODIFIED
                | Status::INDEX_DELETED
                | Status::INDEX_RENAMED
                | Status::INDEX_TYPECHANGE
                | Status::INDEX_NEW;

            if self.config.sync_new_files {
                // Check for any changes including new files
                if status.intersects(tracked_or_staged_changes | Status::WT_NEW) {
                    return Ok(true);
                }
            } else {
                // Only check for modifications to tracked files
                if status.intersects(tracked_or_staged_changes) {
                    return Ok(true);
                }
            }
        }

        Ok(false)
    }

    /// Check if there are unhandled file states that should prevent sync
    pub fn check_unhandled_files(&self) -> Result<Option<UnhandledFileState>> {
        let mut status_opts = StatusOptions::new();
        status_opts.include_untracked(true);

        let statuses = self.repo.statuses(Some(&mut status_opts))?;

        for entry in statuses.iter() {
            let status = entry.status();
            let path = entry.path().unwrap_or("<unknown>").to_string();

            // Check for conflicted files
            if status.is_conflicted() {
                return Ok(Some(UnhandledFileState::Conflicted { path }));
            }
        }

        Ok(None)
    }

    /// Get the current branch name
    pub fn get_current_branch(&self) -> Result<String> {
        let head = match self.repo.head() {
            Ok(head) => head,
            Err(e) if e.code() == git2::ErrorCode::UnbornBranch => {
                if let Some(branch) = self.unborn_head_branch_name()? {
                    return Ok(branch);
                }
                if !self.config.branch_name.is_empty() {
                    return Ok(self.config.branch_name.clone());
                }
                return Err(SyncError::Other(
                    "Repository HEAD is unborn and branch name could not be determined".to_string(),
                ));
            }
            Err(e) => return Err(e.into()),
        };

        if !head.is_branch() {
            return Err(SyncError::DetachedHead);
        }

        let branch_name = head
            .shorthand()
            .ok_or_else(|| SyncError::Other("Could not get branch name".to_string()))?;

        Ok(branch_name.to_string())
    }

    /// Get the sync state relative to the remote
    pub fn get_sync_state(&self) -> Result<SyncState> {
        let branch_name = self.get_current_branch()?;
        let local_branch = self.repo.find_branch(&branch_name, BranchType::Local)?;

        // Get the upstream branch
        let upstream = match local_branch.upstream() {
            Ok(upstream) => upstream,
            Err(_) => return Ok(SyncState::NoUpstream),
        };

        // Get the OIDs for comparison
        let local_oid = local_branch
            .get()
            .target()
            .ok_or_else(|| SyncError::Other("Could not get local branch OID".to_string()))?;
        let upstream_oid = upstream
            .get()
            .target()
            .ok_or_else(|| SyncError::Other("Could not get upstream branch OID".to_string()))?;

        // If they're the same, we're in sync
        if local_oid == upstream_oid {
            return Ok(SyncState::Equal);
        }

        // Count commits ahead and behind
        let (ahead, behind) = self.repo.graph_ahead_behind(local_oid, upstream_oid)?;

        match (ahead, behind) {
            (0, 0) => Ok(SyncState::Equal),
            (a, 0) if a > 0 => Ok(SyncState::Ahead(a)),
            (0, b) if b > 0 => Ok(SyncState::Behind(b)),
            (a, b) if a > 0 && b > 0 => Ok(SyncState::Diverged {
                ahead: a,
                behind: b,
            }),
            _ => Ok(SyncState::Equal),
        }
    }

    /// Stage every syncable change into `index`, honoring `sync_new_files`.
    ///
    /// This only mutates the passed index; whether that index is ever persisted to
    /// `.git/index` is the caller's decision.
    fn stage_all_into(&self, index: &mut git2::Index) -> Result<()> {
        if self.config.sync_new_files {
            // Add all changes including new files
            //
            // libgit2 can surface untracked nested repositories (e.g. git worktrees) as a
            // directory path with a trailing slash like `.worktrees/foo/`. Those directory
            // marker paths are not valid index paths, so attempting to add them fails with:
            //   invalid path: '.../'; class=Index (10)
            //
            // Use an `add_all` callback to skip these directory markers, and (when they look
            // like nested repos) skip their contents too.
            let repo_root = self._repo_path.clone();
            let mut nested_repo_prefixes: Vec<String> = Vec::new();
            let mut cb = |path: &Path, _matched_spec: &[u8]| -> i32 {
                let path_s = path.to_string_lossy();

                // Skip anything under a nested git repo we already detected.
                if nested_repo_prefixes.iter().any(|p| path_s.starts_with(p)) {
                    return 1;
                }

                // Avoid ever attempting to add `.git` internals (for nested repos).
                if path_s.contains("/.git/") || path_s.ends_with("/.git") {
                    return 1;
                }

                // Skip directory markers (they are not valid index paths). If it looks like a
                // nested git repo, remember the prefix so we skip its contents too.
                if path_s.ends_with('/') {
                    let no_slash = path_s.trim_end_matches('/');
                    if repo_root.join(no_slash).join(".git").exists() {
                        nested_repo_prefixes.push(format!("{}/", no_slash));
                    }
                    return 1;
                }

                0
            };

            index.add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, Some(&mut cb))?;
        } else {
            // Only update tracked files
            index.update_all(["*"].iter(), None)?;
        }

        Ok(())
    }

    /// Hash the current working tree into the object database and return its tree OID.
    ///
    /// This deliberately never calls `index.write()`, so `.git/index` is untouched and no
    /// `index.lock` is taken — the user's own git commands and their editor's git
    /// integration can run concurrently. The in-process index is re-read from disk
    /// afterwards to discard our staging mutations.
    ///
    /// The returned tree is an immutable snapshot: everything downstream of it is computed
    /// from OIDs, so files changing on disk afterwards cannot affect the result.
    fn snapshot_worktree(&self) -> Result<Oid> {
        let mut index = self.repo.index()?;
        // Start from exactly what is on disk, not from whatever this handle last held.
        index.read(true)?;

        let tree = self
            .stage_all_into(&mut index)
            .and_then(|()| index.write_tree().map_err(SyncError::from));

        // Always restore the index from disk, even if staging failed. libgit2 hands out the
        // same cached index object for every `repo.index()` call, so leaving our scratch
        // staging in place would leak into anything else in this process that reads or
        // writes the index.
        let restored = index.read(true);

        let tree = tree?;
        restored?;

        Ok(tree)
    }

    /// Build a signature for commits we create ourselves, falling back to a synthesized
    /// identity when the repository/global config has no `user.name`/`user.email` (the
    /// same fallback the CLI commit path uses, so both agree).
    fn commit_signature(&self) -> Result<git2::Signature<'static>> {
        if let Ok(sig) = self.repo.signature() {
            return Ok(sig.to_owned());
        }

        let (name, email) = fallback_commit_identity();
        Ok(git2::Signature::now(&name, &email)?)
    }

    /// Auto-commit local changes
    pub fn auto_commit(&self) -> Result<()> {
        info!("Auto-committing local changes");

        // Prepare commit message
        let message = if let Some(ref msg) = self.config.commit_message {
            msg.replace("{hostname}", &hostname::get()?.to_string_lossy())
                .replace(
                    "{timestamp}",
                    &Local::now().format("%Y-%m-%d %I:%M:%S %p %Z").to_string(),
                )
        } else {
            format!(
                "changes from {} on {}",
                hostname::get()?.to_string_lossy(),
                Local::now().format("%Y-%m-%d %I:%M:%S %p %Z")
            )
        };

        // The CLI path is only needed when hooks have to run: it shells out to `git commit`,
        // which takes `.git/index.lock`. Inside the sync critical section that contends with
        // the user's own git commands, so it is avoided whenever hooks cannot observe it.
        let outcome = if self.commit_hooks_present() {
            debug!("Commit hooks present; committing via the git CLI so they run");
            // `git commit` is invoked with neither `-a` nor a pathspec, so it commits
            // exactly what is staged. Stage first, using the same rules as the in-memory
            // path — in particular honouring `sync_new_files`, which `commit -a`/`add -A`
            // would not. Without this the index is whatever the user left behind and the
            // commit silently captures none of their edits.
            self.stage_all_to_disk()?;
            self.transport
                .commit(&self._repo_path, &message, self.config.skip_hooks)?
        } else {
            self.commit_in_memory(&message)?
        };

        match outcome {
            CommitOutcome::Created => info!("Created auto-commit: {}", message),
            CommitOutcome::NoChanges => {
                debug!("No changes to commit");
            }
        }

        Ok(())
    }

    /// Whether this repository has a hook that a commit would need to run.
    ///
    /// Only these two affect committing; the rest (`pre-push`, `post-commit`, …) either run
    /// elsewhere or cannot influence the result. `skip_hooks` means we pass `--no-verify`
    /// anyway, so there is nothing to preserve.
    fn commit_hooks_present(&self) -> bool {
        if self.config.skip_hooks {
            return false;
        }

        let hooks = self.repo.path().join("hooks");
        ["pre-commit", "commit-msg"]
            .iter()
            .any(|h| hooks.join(h).is_file())
    }

    /// Stage the working tree into `.git/index` and persist it, so a subsequent
    /// `git commit` (the hook path) commits the same content the in-memory path would.
    ///
    /// Unlike [`Self::snapshot_worktree`] this deliberately does write the index, because
    /// the CLI has no other way to see what we want committed.
    fn stage_all_to_disk(&self) -> Result<()> {
        let mut index = self.repo.index()?;
        // Start from exactly what is on disk, not from whatever this handle last held.
        index.read(true)?;

        if let Err(e) = self.stage_all_into(&mut index) {
            // Leave the on-disk index alone rather than persisting a half-staged one.
            let _ = index.read(true);
            return Err(e);
        }

        index.write()?;
        Ok(())
    }

    /// Commit the working tree without going through the git CLI.
    ///
    /// All the expensive work (hashing the working tree, writing the tree and commit
    /// objects) happens against the object database with no lock held. `.git/index` is
    /// written exactly once at the end, to the tree we just committed, rather than being
    /// rebuilt from a full working-tree rescan under `index.lock` the way `git commit` does
    /// it. A merge commit is produced when `MERGE_HEAD` is present, matching `git commit`.
    fn commit_in_memory(&self, message: &str) -> Result<CommitOutcome> {
        let mut index = self.repo.index()?;
        index.read(true)?;

        let staged = self
            .stage_all_into(&mut index)
            .and_then(|()| index.write_tree().map_err(SyncError::from));

        let tree_oid = match staged {
            Ok(oid) => oid,
            Err(e) => {
                // Leave the in-process index as it is on disk rather than half-staged.
                let _ = index.read(true);
                return Err(e);
            }
        };

        let head = self.repo.head()?;
        let head_commit = head.peel_to_commit()?;
        let merge_heads = self.merge_head_commits()?;

        // An empty commit is only pointless when it is not a merge — a merge commit with no
        // tree change is still meaningful, because it records the second parent.
        let outcome = if merge_heads.is_empty() && tree_oid == head_commit.tree_id() {
            CommitOutcome::NoChanges
        } else {
            let tree = self.repo.find_tree(tree_oid)?;
            let sig = self.commit_signature()?;

            let mut parents: Vec<&git2::Commit> = vec![&head_commit];
            parents.extend(merge_heads.iter());

            let refname = format!("refs/heads/{}", self.get_current_branch()?);
            let commit_oid =
                self.repo
                    .commit(Some(&refname), &sig, &sig, message, &tree, &parents)?;

            debug!("Created commit {} in memory", commit_oid);
            CommitOutcome::Created
        };

        // Persist the index so it agrees with the commit we just made. Without this the
        // index would still describe the old HEAD tree, and `git status` would show our own
        // commit as both a staged reversal and an unstaged change. Writing it in the
        // `NoChanges` case too reconciles an index left stale by an earlier failure.
        //
        // This is not destroying a staging area worth keeping: auto-commit commits the whole
        // working tree, so afterwards "index matches HEAD" is the only honest state.
        if let Err(e) = index.write() {
            // The commit itself succeeded, so don't fail the sync over a cosmetic
            // disagreement that the next cycle will fix.
            warn!(
                "Committed successfully but could not update the index: {}",
                e
            );
        }

        Ok(outcome)
    }

    /// The commits listed in `MERGE_HEAD`, i.e. the extra parents a commit made right now
    /// would pick up. Empty when no merge is in progress.
    fn merge_head_commits(&self) -> Result<Vec<git2::Commit<'_>>> {
        let merge_head = self.repo.path().join("MERGE_HEAD");
        if !merge_head.is_file() {
            return Ok(Vec::new());
        }

        let contents = fs::read_to_string(&merge_head)?;
        let mut commits = Vec::new();
        for line in contents.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let oid = Oid::from_str(line).map_err(|e| {
                SyncError::Other(format!("Invalid OID in MERGE_HEAD ({}): {}", line, e))
            })?;
            commits.push(self.repo.find_commit(oid)?);
        }

        Ok(commits)
    }

    /// Fetch a specific branch from remote
    pub fn fetch_branch(&self, branch: &str) -> Result<()> {
        info!(
            "Fetching branch {} from remote: {}",
            branch, self.config.remote_name
        );

        if let Err(e) =
            self.transport
                .fetch_branch(&self._repo_path, &self.config.remote_name, branch)
        {
            error!("Git fetch failed: {}", e);
            return Err(e);
        }

        info!(
            "Fetch completed successfully for branch {} from remote: {}",
            branch, self.config.remote_name
        );
        Ok(())
    }

    /// Fetch from remote
    pub fn fetch(&self) -> Result<()> {
        let current_branch = self.get_current_branch()?;
        self.fetch_branch(&current_branch)?;

        // If we're on a fallback branch and have a target branch, also fetch that
        if self.config.conflict_branch {
            if let Ok(target) = self.get_target_branch() {
                if target != current_branch {
                    // Ignore errors fetching target - it might not be necessary
                    let _ = self.fetch_branch(&target);
                }
            }
        }

        Ok(())
    }

    /// Push to remote
    pub fn push(&self) -> Result<()> {
        info!("Pushing to remote: {}", self.config.remote_name);

        let current_branch = self.get_current_branch()?;
        let refspec = format!("{}:{}", current_branch, current_branch);
        self.transport
            .push_refspec(&self._repo_path, &self.config.remote_name, &refspec)?;

        info!(
            "Push completed successfully to remote: {}",
            self.config.remote_name
        );
        Ok(())
    }

    /// Freeze everything a sync decision depends on into object IDs.
    ///
    /// This is the only point at which the working tree is read for planning purposes.
    /// Everything downstream operates on the returned OIDs.
    fn snapshot(&self) -> Result<SyncSnapshot> {
        let branch = self.get_current_branch()?;
        let head = self.repo.head()?;
        let head_commit = head.peel_to_commit()?;
        let head_oid = head_commit.id();
        let head_tree = head_commit.tree_id();

        let upstream_oid = self
            .repo
            .find_branch(&branch, BranchType::Local)
            .and_then(|b| b.upstream())
            .ok()
            .and_then(|u| u.get().target());

        let work_tree = self.snapshot_worktree()?;

        Ok(SyncSnapshot {
            branch,
            head_oid,
            head_tree,
            upstream_oid,
            work_tree,
        })
    }

    /// Whether any commit in `upstream..head` is a merge commit.
    ///
    /// An in-memory rebase cannot replay merge commits — libgit2's `rebase_next_inmemory`
    /// hard-errors with "cannot rebase a merge commit" partway through the replay. Checking
    /// up front lets us take the fallback path cleanly instead.
    fn replay_range_has_merge_commit(&self, snap: &SyncSnapshot) -> Result<bool> {
        let Some(upstream_oid) = snap.upstream_oid else {
            return Ok(false);
        };

        let mut walk = self.repo.revwalk()?;
        walk.push(snap.head_oid)?;
        walk.hide(upstream_oid)?;

        for oid in walk {
            let commit = self.repo.find_commit(oid?)?;
            if commit.parent_count() > 1 {
                return Ok(true);
            }
        }

        Ok(false)
    }

    /// Replay `upstream..head` onto the upstream tip entirely in memory.
    ///
    /// Nothing outside the object database is written: no `.git/rebase-merge/` state, no
    /// detached HEAD, no checkouts. `RebaseOptions::inmemory` also makes libgit2 skip its
    /// "working tree must be clean" and "no rebase in progress" preconditions, so this is
    /// safe to run while the user is editing files.
    ///
    /// Because there is no on-disk state, dropping the rebase on any error — including a
    /// panic — is complete cleanup. There is deliberately no `abort()` or `finish()` call:
    /// `git_rebase_finish` is a no-op for in-memory rebases and moves no reference, so the
    /// branch is moved by [`Self::apply`] instead.
    fn plan_rebase(&self, snap: &SyncSnapshot) -> Result<RebaseOutcome> {
        let Some(upstream_oid) = snap.upstream_oid else {
            return Ok(RebaseOutcome::UpToDate);
        };

        if upstream_oid == snap.head_oid {
            return Ok(RebaseOutcome::UpToDate);
        }

        // Bail before starting rather than failing mid-replay.
        if self.replay_range_has_merge_commit(snap)? {
            warn!("Replay range contains a merge commit; cannot rebase in memory");
            return Ok(RebaseOutcome::Unsupported {
                reason: "Local history contains a merge commit, which git-sync cannot replay onto the remote branch. Rebase or push manually to continue."
                    .to_string(),
            });
        }

        let local_annotated = self.repo.find_annotated_commit(snap.head_oid)?;
        let upstream_annotated = self.repo.find_annotated_commit(upstream_oid)?;

        let mut opts = git2::RebaseOptions::new();
        opts.inmemory(true);

        let mut rebase = self.repo.rebase(
            Some(&local_annotated),
            Some(&upstream_annotated),
            None,
            Some(&mut opts),
        )?;

        let sig = self.commit_signature()?;
        let mut new_head = upstream_oid;

        while let Some(operation) = rebase.next() {
            operation?;

            // For an in-memory rebase the merge result lands here, not in `.git/index`.
            // A conflict does not make `next()` fail, so it has to be checked explicitly.
            let conflicts = {
                let index = rebase.inmemory_index()?;
                if index.has_conflicts() {
                    Some(Self::collect_conflict_paths(&index)?)
                } else {
                    None
                }
            };

            if let Some(paths) = conflicts {
                warn!("Conflicts detected during in-memory rebase: {:?}", paths);
                return Ok(RebaseOutcome::Conflicted { paths });
            }

            match rebase.commit(None, &sig, None) {
                Ok(oid) => new_head = oid,
                // The replayed commit is empty — its content already landed upstream, which
                // happens routinely when an auto-commit is pushed from another machine.
                // libgit2 reports GIT_EAPPLIED and leaves its internal `last_commit`
                // untouched, so skipping the operation is correct and `new_head` stays put.
                Err(e) if e.code() == git2::ErrorCode::Applied => {
                    debug!("Skipping commit that became empty after rebase");
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
        }

        Ok(RebaseOutcome::Rebased { new_head })
    }

    /// Collect the paths of every conflicted entry in `index`.
    fn collect_conflict_paths(index: &git2::Index) -> Result<Vec<String>> {
        let mut paths = Vec::new();
        for conflict in index.conflicts()? {
            let path = Self::conflict_entry_path(conflict?);
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
        Ok(paths)
    }

    /// Move `snap.branch` to `new_head` and bring the working tree to match, carrying any
    /// uncommitted local content across.
    ///
    /// This is the only place in a sync cycle that writes to the working tree. It either
    /// applies completely or leaves the working tree and the branch ref exactly as they
    /// were:
    ///
    /// - If the working tree changed since `snap` was taken, nothing is applied and
    ///   [`SyncError::WorktreeBusy`] is returned so the caller can re-plan against the new
    ///   content.
    /// - The checkout is `safe()`, never `force()`, so libgit2 runs a full conflict-detection
    ///   pass and refuses to write rather than silently overwriting an edit.
    /// - The branch ref moves *last*, only once the working tree already matches it.
    ///
    /// Returns the paths written, for suppressing the file-watcher events this causes.
    fn apply(&self, snap: &SyncSnapshot, new_head: Oid) -> Result<()> {
        self.apply_to_branch(snap, &snap.branch, new_head)
    }

    /// [`Self::apply`], but moving `branch` rather than the branch the snapshot was taken on.
    ///
    /// The caller is responsible for pointing HEAD at `branch` afterwards when it differs
    /// from the current one — done in that order so the working tree already matches the
    /// branch by the time HEAD arrives at it.
    fn apply_to_branch(&self, snap: &SyncSnapshot, branch: &str, new_head: Oid) -> Result<()> {
        // 1. Optimistic concurrency: if anything on disk changed while we were planning,
        //    the plan is stale. Bail before touching a single file.
        let current_work_tree = self.snapshot_worktree()?;
        if current_work_tree != snap.work_tree {
            debug!("Working tree changed while planning; discarding plan");
            return Err(SyncError::WorktreeBusy);
        }

        let new_commit = self.repo.find_commit(new_head)?;
        let new_tree = new_commit.tree()?;

        // 2. Decide what tree to put on disk. Normally the working tree is fully committed
        //    and the answer is just the new commit's tree. When it carries content we chose
        //    not to commit (`sync_new_files = false`, or files excluded by gitignore rules),
        //    fold those edits across the ref move with a three-way merge in memory.
        let mut merged_index = if snap.has_local_changes() {
            let ancestor = self.repo.find_tree(snap.head_tree)?;
            let theirs = self.repo.find_tree(snap.work_tree)?;

            let mut merge_opts = MergeOptions::new();
            merge_opts.file_favor(FileFavor::Normal);

            let index = self
                .repo
                .merge_trees(&ancestor, &new_tree, &theirs, Some(&merge_opts))?;

            if index.has_conflicts() {
                let paths = Self::collect_conflict_paths(&index)?;
                warn!(
                    "Uncommitted local changes conflict with incoming changes: {:?}",
                    paths
                );
                return Err(SyncError::ManualInterventionRequired {
                    reason: format!(
                        "Uncommitted local changes conflict with incoming changes in: {}",
                        paths.join(", ")
                    ),
                });
            }

            Some(index)
        } else {
            None
        };

        // Paths we are about to write, computed before the checkout so we can hand them to
        // the watcher regardless of how the checkout reshuffles things.
        let written = self.paths_between(snap.head_tree, &mut merged_index, &new_tree)?;

        // Tell the watcher before writing anything, not after. It filters events
        // synchronously as they arrive, so a checkout long enough to deliver events while
        // it is still running would otherwise queue another sync off its own early writes.
        // Recording paths a failed checkout never wrote is harmless: no event arrives for
        // an unchanged file, and the record expires on its own.
        self.record_self_writes(&written);

        // 3. Check out. `safe()` means libgit2 verifies every target path first and writes
        //    nothing if any of them would lose data, which turns a race into a retry
        //    instead of into a silently clobbered file.
        let mut checkout = git2::build::CheckoutBuilder::new();
        checkout.safe().recreate_missing(true).update_index(true);

        // Collect the paths libgit2 refused to overwrite, so a permanent collision can name
        // the offending file instead of reporting a bare "busy".
        let blocked: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let blocked_cb = Rc::clone(&blocked);
        checkout
            .notify_on(git2::CheckoutNotificationType::CONFLICT)
            .notify(move |_why, path, _base, _target, _work| {
                if let Some(path) = path {
                    blocked_cb.borrow_mut().push(path.display().to_string());
                }
                true
            });

        let checkout_result = match merged_index.as_mut() {
            Some(index) => self.repo.checkout_index(Some(index), Some(&mut checkout)),
            None => self
                .repo
                .checkout_tree(new_tree.as_object(), Some(&mut checkout)),
        };

        if let Err(e) = checkout_result {
            if e.code() == git2::ErrorCode::Conflict {
                // Two very different situations produce the same error code. Tell them apart
                // by re-reading the working tree: if it still hashes to what we planned
                // against, nothing moved underneath us and retrying will fail identically.
                let unchanged = self
                    .snapshot_worktree()
                    .is_ok_and(|current| current == snap.work_tree);

                if unchanged {
                    let paths = blocked.borrow();
                    warn!(
                        "Checkout blocked by untracked working-tree files: {:?}",
                        paths
                    );
                    return Err(SyncError::ManualInterventionRequired {
                        reason: if paths.is_empty() {
                            "Incoming changes cannot be applied without overwriting untracked files. Move or remove them to continue."
                                .to_string()
                        } else {
                            format!(
                                "Incoming changes would overwrite untracked files: {}. Move or remove them to continue.",
                                paths.join(", ")
                            )
                        },
                    });
                }

                // A file really did change between the snapshot check and the checkout.
                // Nothing was written; treat it as a retry, not a failure.
                debug!("Checkout raced a working-tree edit; nothing applied: {}", e);
                return Err(SyncError::WorktreeBusy);
            }
            return Err(e.into());
        }

        // 4. Only now move the branch. If we die between the checkout and here, the working
        //    tree simply looks like it has staged changes — never like a conflicted or
        //    half-rebased repository.
        let refname = format!("refs/heads/{}", branch);
        let mut reference = self.repo.find_reference(&refname)?;
        reference.set_target(new_head, "git-sync: apply planned changes")?;

        Ok(())
    }

    /// The working-tree-relative paths that differ between `old_tree` and the tree being
    /// applied (either `merged_index`'s tree, or `new_tree` when there is no merge).
    fn paths_between(
        &self,
        old_tree: Oid,
        merged_index: &mut Option<git2::Index>,
        new_tree: &git2::Tree<'_>,
    ) -> Result<Vec<PathBuf>> {
        let old = self.repo.find_tree(old_tree)?;

        let diff = match merged_index.as_mut() {
            Some(index) => self
                .repo
                .diff_tree_to_index(Some(&old), Some(index), None)?,
            None => self
                .repo
                .diff_tree_to_tree(Some(&old), Some(new_tree), None)?,
        };

        let mut paths = Vec::new();
        for delta in diff.deltas() {
            for path in [delta.old_file().path(), delta.new_file().path()]
                .into_iter()
                .flatten()
            {
                let path = self._repo_path.join(path);
                if !paths.contains(&path) {
                    paths.push(path);
                }
            }
        }

        Ok(paths)
    }

    /// Perform a fast-forward merge
    pub fn fast_forward_merge(&self) -> Result<()> {
        info!("Performing fast-forward merge");

        let snap = self.snapshot()?;
        let upstream_oid = snap
            .upstream_oid
            .ok_or_else(|| SyncError::Other("Could not get upstream OID".to_string()))?;

        self.apply(&snap, upstream_oid)?;

        info!("Fast-forward merge completed - working tree updated");
        Ok(())
    }

    /// Perform a rebase
    pub fn rebase(&self) -> Result<()> {
        info!("Performing rebase");

        let snap = self.snapshot()?;

        match self.plan_rebase(&snap)? {
            RebaseOutcome::UpToDate => {
                debug!("Nothing to rebase");
                Ok(())
            }
            RebaseOutcome::Rebased { new_head } => {
                self.apply(&snap, new_head)?;
                info!("Rebase completed successfully - working tree updated");
                Ok(())
            }
            RebaseOutcome::Unsupported { reason } => {
                // Deliberately not routed through the conflict-branch fallback: the range
                // would be just as unreplayable on the way back, leaving the repository
                // stuck on the fallback branch forever.
                Err(SyncError::ManualInterventionRequired { reason })
            }
            RebaseOutcome::Conflicted { paths } => {
                // Nothing was written, so there is no rebase to abort and no debris to clean
                // up — we know about the conflict before having touched anything.
                if self.config.conflict_branch {
                    return self.handle_conflict_with_fallback();
                }

                Err(SyncError::ManualInterventionRequired {
                    reason: format!(
                        "Rebase conflicts detected in {}. Please resolve manually.",
                        paths.join(", ")
                    ),
                })
            }
        }
    }

    /// Detect the repository's default branch
    pub fn detect_default_branch(&self) -> Result<String> {
        // Try to get the default branch from origin/HEAD
        if let Ok(reference) = self.repo.find_reference("refs/remotes/origin/HEAD") {
            if let Ok(resolved) = reference.resolve() {
                if let Some(name) = resolved.shorthand() {
                    // name will be like "origin/main", extract just "main"
                    if let Some(branch) = name.strip_prefix("origin/") {
                        debug!("Detected default branch from origin/HEAD: {}", branch);
                        return Ok(branch.to_string());
                    }
                }
            }
        }

        // Fallback: check if main or master exists
        if self.repo.find_branch("main", BranchType::Local).is_ok()
            || self.repo.find_reference("refs/remotes/origin/main").is_ok()
        {
            debug!("Falling back to 'main' as default branch");
            return Ok("main".to_string());
        }

        if self.repo.find_branch("master", BranchType::Local).is_ok()
            || self
                .repo
                .find_reference("refs/remotes/origin/master")
                .is_ok()
        {
            debug!("Falling back to 'master' as default branch");
            return Ok("master".to_string());
        }

        // Last resort: use current branch
        self.get_current_branch()
    }

    /// Get the target branch (the branch we want to be on)
    pub fn get_target_branch(&self) -> Result<String> {
        if let Some(ref target) = self.config.target_branch {
            if !target.is_empty() {
                return Ok(target.clone());
            }
        }
        self.detect_default_branch()
    }

    /// Check if we're currently on a fallback branch
    pub fn is_on_fallback_branch(&self) -> Result<bool> {
        let current = self.get_current_branch()?;
        Ok(current.starts_with(FALLBACK_BRANCH_PREFIX))
    }

    /// Returns the current branch name if we are currently on a conflict fallback branch.
    pub fn get_conflict_branch(&self) -> Option<String> {
        match (self.is_on_fallback_branch(), self.get_current_branch()) {
            (Ok(true), Ok(branch)) => Some(branch),
            _ => None,
        }
    }

    /// Generate a fallback branch name
    fn generate_fallback_branch_name() -> String {
        let hostname = hostname::get()
            .map(|h| h.to_string_lossy().to_string())
            .unwrap_or_else(|_| "unknown".to_string());
        let timestamp = Local::now().format("%Y-%m-%d-%H%M%S");
        format!("{}{}-{}", FALLBACK_BRANCH_PREFIX, hostname, timestamp)
    }

    /// Create and switch to a fallback branch
    pub fn create_fallback_branch(&self) -> Result<String> {
        let branch_name = Self::generate_fallback_branch_name();
        info!("Creating fallback branch: {}", branch_name);

        // Get current HEAD commit
        let head_commit = self.repo.head()?.peel_to_commit()?;

        // Create the new branch
        self.repo
            .branch(&branch_name, &head_commit, false)
            .map_err(|e| SyncError::Other(format!("Failed to create fallback branch: {}", e)))?;

        // Switch to it. No checkout is needed or wanted: the branch was just created at the
        // current HEAD, so the working tree already matches it exactly. A checkout here can
        // only destroy uncommitted work — which is precisely what we are switching branches
        // in order to preserve.
        let refname = format!("refs/heads/{}", branch_name);
        self.repo.set_head(&refname)?;

        info!("Switched to fallback branch: {}", branch_name);
        Ok(branch_name)
    }

    /// Push a branch to remote (used for fallback branches)
    pub fn push_branch(&self, branch_name: &str) -> Result<()> {
        info!("Pushing branch {} to remote", branch_name);

        self.transport.push_branch_upstream(
            &self._repo_path,
            &self.config.remote_name,
            branch_name,
        )?;

        info!("Successfully pushed branch {} to remote", branch_name);
        Ok(())
    }

    /// Check if merging target branch into current HEAD would succeed (in-memory, no working tree changes)
    pub fn can_merge_cleanly(&self, target_branch: &str) -> Result<bool> {
        // Get the target branch reference
        let target_ref = format!("refs/remotes/{}/{}", self.config.remote_name, target_branch);
        let target_reference = self.repo.find_reference(&target_ref).map_err(|e| {
            SyncError::Other(format!(
                "Failed to find target branch {}: {}",
                target_branch, e
            ))
        })?;
        let target_commit = target_reference.peel_to_commit()?;

        // Get current HEAD
        let head_commit = self.repo.head()?.peel_to_commit()?;

        // Check if we're already ancestors (fast-forward possible)
        if self
            .repo
            .graph_descendant_of(target_commit.id(), head_commit.id())?
        {
            debug!(
                "Target branch {} is descendant of current HEAD, clean merge possible",
                target_branch
            );
            return Ok(true);
        }

        // Perform in-memory merge to check for conflicts
        let merge_opts = MergeOptions::new();
        let index = self
            .repo
            .merge_commits(&head_commit, &target_commit, Some(&merge_opts))
            .map_err(|e| SyncError::Other(format!("Failed to perform merge check: {}", e)))?;

        let has_conflicts = index.has_conflicts();
        debug!("In-memory merge check: has_conflicts={}", has_conflicts);

        Ok(!has_conflicts)
    }

    /// Get the OID of the target branch on remote
    fn get_target_branch_oid(&self, target_branch: &str) -> Result<Oid> {
        let target_ref = format!("refs/remotes/{}/{}", self.config.remote_name, target_branch);
        let reference = self.repo.find_reference(&target_ref)?;
        reference
            .target()
            .ok_or_else(|| SyncError::Other("Target branch has no OID".to_string()))
    }

    /// Attempt to return to the target branch from a fallback branch
    pub fn try_return_to_target(&mut self) -> Result<bool> {
        if !self.is_on_fallback_branch()? {
            return Ok(false);
        }

        let target_branch = self.get_target_branch()?;
        info!(
            "On fallback branch, checking if we can return to {}",
            target_branch
        );

        // Get current target branch OID
        let target_oid = match self.get_target_branch_oid(&target_branch) {
            Ok(oid) => oid,
            Err(e) => {
                warn!("Could not find target branch {}: {}", target_branch, e);
                return Ok(false);
            }
        };

        // Check if target has moved since last check
        if let Some(last_checked) = self.fallback_state.last_checked_target_oid {
            if last_checked == target_oid {
                debug!(
                    "Target branch {} hasn't changed since last check, skipping merge check",
                    target_branch
                );
                return Ok(false);
            }
        }

        // Target has moved, check if we can merge cleanly
        if !self.can_merge_cleanly(&target_branch)? {
            info!(
                "Cannot cleanly merge {} into current branch, staying on fallback",
                target_branch
            );
            self.fallback_state.last_checked_target_oid = Some(target_oid);
            return Ok(false);
        }

        info!(
            "Clean merge possible, returning to target branch {}",
            target_branch
        );

        // Get current branch commits that need to be rebased onto target
        let current_branch = self.get_current_branch()?;
        let current_oid = self
            .repo
            .head()?
            .target()
            .ok_or_else(|| SyncError::Other("Current HEAD has no OID".to_string()))?;

        // Find merge base between our fallback branch and target
        let merge_base = self.repo.merge_base(current_oid, target_oid)?;

        // Check if we have commits to rebase
        let (ahead, _) = self.repo.graph_ahead_behind(current_oid, merge_base)?;
        let has_commits_to_rebase = ahead > 0;

        let target_ref = format!("refs/heads/{}", target_branch);

        let remote_target_ref =
            format!("refs/remotes/{}/{}", self.config.remote_name, target_branch);
        let remote_target = self.repo.find_reference(&remote_target_ref)?;
        let remote_target_oid = remote_target
            .target()
            .ok_or_else(|| SyncError::Other("Remote target has no OID".to_string()))?;

        // Freeze the working tree before deciding anything, so an edit landing mid-return
        // is detected rather than overwritten.
        let snap = self.snapshot()?.with_upstream(remote_target_oid);

        // Work out the commit the target branch should end up at, entirely in memory. If
        // this yields a conflict, nothing has been written and we simply stay put.
        let new_target_head = if has_commits_to_rebase {
            info!(
                "Rebasing {} commits from {} onto {}",
                ahead, current_branch, target_branch
            );

            match self.plan_rebase(&snap)? {
                RebaseOutcome::Rebased { new_head } => new_head,
                RebaseOutcome::UpToDate => remote_target_oid,
                RebaseOutcome::Unsupported { reason } => {
                    warn!(
                        "Cannot replay onto {} ({}); staying on the fallback branch",
                        target_branch, reason
                    );
                    self.fallback_state.last_checked_target_oid = Some(target_oid);
                    return Ok(false);
                }
                RebaseOutcome::Conflicted { paths } => {
                    warn!(
                        "Conflicts rebasing back onto {} ({:?}); staying on the fallback branch",
                        target_branch, paths
                    );
                    // Nothing to abort or restore — the replay never left the object
                    // database, and HEAD never moved.
                    self.fallback_state.last_checked_target_oid = Some(target_oid);
                    return Ok(false);
                }
            }
        } else {
            remote_target_oid
        };

        // Make sure the local target branch exists before we point HEAD at it.
        if self.repo.find_reference(&target_ref).is_err() {
            let remote_commit = self.repo.find_commit(remote_target_oid)?;
            self.repo.branch(&target_branch, &remote_commit, false)?;
        }

        // One checked write to the working tree, moving the target branch (not the fallback
        // branch we are standing on) to the replayed tip.
        self.apply_to_branch(&snap, &target_branch, new_target_head)?;

        // Now that the working tree matches the target branch, stand on it.
        self.repo.set_head(&target_ref)?;

        // Clear fallback state
        self.fallback_state.last_checked_target_oid = None;

        info!("Successfully returned to target branch {}", target_branch);
        Ok(true)
    }

    /// Handle a rebase conflict by creating a fallback branch (when conflict_branch is enabled)
    fn handle_conflict_with_fallback(&self) -> Result<()> {
        if !self.config.conflict_branch {
            return Err(SyncError::ManualInterventionRequired {
                reason: "Rebase conflicts detected. Please resolve manually.".to_string(),
            });
        }

        info!("Conflict detected with conflict_branch enabled, creating fallback branch");

        // Create fallback branch from current state
        let fallback_branch = self.create_fallback_branch()?;

        // Commit any uncommitted changes on the fallback branch
        if self.has_local_changes()? {
            self.auto_commit()?;
        }

        // Push the fallback branch
        self.push_branch(&fallback_branch)?;

        info!(
            "Switched to fallback branch {} due to conflicts. \
             Will automatically return to target branch when conflicts are resolved.",
            fallback_branch
        );

        Ok(())
    }

    /// Perform an in-memory merge of HEAD against the remote target and return
    /// the resulting index. Returns `None` when not on a fallback branch.
    fn build_virtual_merge_index(&self) -> Result<Option<git2::Index>> {
        if !self.is_on_fallback_branch()? {
            return Ok(None);
        }
        let target_branch = self.get_target_branch()?;
        let target_ref = format!("refs/remotes/{}/{}", self.config.remote_name, target_branch);
        let target_reference = self
            .repo
            .find_reference(&target_ref)
            .map_err(|_| SyncError::Other(format!("Remote branch {} not found", target_branch)))?;
        let our_commit = self.repo.head()?.peel_to_commit()?;
        let target_commit = target_reference.peel_to_commit()?;
        let index = self
            .repo
            .merge_commits(&our_commit, &target_commit, None)
            .map_err(|e| SyncError::Other(format!("In-memory merge failed: {}", e)))?;
        Ok(Some(index))
    }

    /// Extract the primary path from a conflict entry, preferring our side,
    /// then theirs, then the common ancestor.
    fn conflict_entry_path(conflict: git2::IndexConflict) -> String {
        conflict
            .our
            .or(conflict.their)
            .or(conflict.ancestor)
            .and_then(|e| String::from_utf8(e.path).ok())
            .unwrap_or_else(|| "<unknown>".to_string())
    }

    /// Return the 3-way file content for every conflicting file so they
    /// can be merged.
    ///
    /// For a direct conflict (conflict markers already in the index): reads
    /// the staged conflict entries directly.
    ///
    /// For a conflict branch merge (user's work on a fallback branch): performs
    /// an in-memory merge against the remote target to extract the 3-way blobs.
    pub fn get_conflict_files_content(&self) -> Result<Vec<ConflictFileContent>> {
        if let Some(virtual_index) = self.build_virtual_merge_index()? {
            return self.extract_conflict_contents_from_index(&virtual_index);
        }
        // Direct conflict: read from the on-disk index
        let index = self.repo.index()?;
        self.extract_conflict_contents_from_index(&index)
    }

    fn extract_conflict_contents_from_index(
        &self,
        index: &git2::Index,
    ) -> Result<Vec<ConflictFileContent>> {
        use std::collections::HashMap;

        // For rename/rename conflicts, libgit2 yields the ancestor (stage 1),
        // our rename target (stage 2), and their rename target (stage 3) as
        // three *separate* conflict entries, each with a different path.
        // We detect them in a two-pass approach:
        //
        // Pass 1 — collect normal conflicts; stash ancestor-only entries.
        // Pass 2 — promote matching (DeletedByThem, DeletedByUs) pairs whose
        //          blob OIDs match a stashed ancestor into RenameRename.

        // Stashed ancestor-only entries: OID → (ancestor_path, base_content).
        let mut orphaned_ancestors: HashMap<git2::Oid, (String, Option<String>)> = HashMap::new();
        // Parallel OID tracking for entries pushed to `result`.
        let mut result: Vec<ConflictFileContent> = Vec::new();
        let mut result_oids: Vec<(Option<git2::Oid>, Option<git2::Oid>)> = Vec::new();

        let conflicts = index.conflicts()?;
        for conflict in conflicts.flatten() {
            let our_path = conflict
                .our
                .as_ref()
                .map(|e| String::from_utf8_lossy(&e.path).to_string());
            let their_path_raw = conflict
                .their
                .as_ref()
                .map(|e| String::from_utf8_lossy(&e.path).to_string());
            let ancestor_path_opt = conflict
                .ancestor
                .as_ref()
                .map(|e| String::from_utf8_lossy(&e.path).to_string());
            let path = our_path
                .clone()
                .or_else(|| their_path_raw.clone())
                .or_else(|| ancestor_path_opt.clone())
                .unwrap_or_default();
            if path.is_empty() {
                continue;
            }
            // Populated when their side renamed the file relative to ours.
            let their_path = their_path_raw.filter(|p| p != &path);
            // RenameRename (single-entry variant): both sides changed the path
            // away from the ancestor *and* libgit2 grouped all three stages
            // into one conflict.
            let our_renamed = our_path.as_deref() != ancestor_path_opt.as_deref();
            let they_renamed = their_path.is_some();

            let our_oid = conflict.our.as_ref().map(|e| e.id);
            let their_oid = conflict.their.as_ref().map(|e| e.id);

            let ours = conflict
                .our
                .as_ref()
                .map(|e| self.repo.find_blob(e.id))
                .transpose()
                .map_err(|e| SyncError::Other(format!("failed to read 'ours' blob: {e}")))?
                .map(|b| String::from_utf8_lossy(b.content()).into_owned());
            let theirs = conflict
                .their
                .as_ref()
                .map(|e| self.repo.find_blob(e.id))
                .transpose()
                .map_err(|e| SyncError::Other(format!("failed to read 'theirs' blob: {e}")))?
                .map(|b| String::from_utf8_lossy(b.content()).into_owned());
            let base = conflict
                .ancestor
                .as_ref()
                .and_then(|e| self.repo.find_blob(e.id).ok())
                .map(|b| String::from_utf8_lossy(b.content()).into_owned());

            let entry = match (ours, theirs) {
                // Ancestor-only: stage-1 entry orphaned by a rename/rename.
                // Stash it; pass 2 will correlate it with the ours/theirs entries.
                (None, None) => {
                    if let Some(ref anc) = conflict.ancestor {
                        if !anc.id.is_zero() {
                            orphaned_ancestors.insert(anc.id, (path, base));
                        }
                    }
                    continue;
                }
                (None, Some(theirs_content)) => ConflictFileContent::DeletedByUs {
                    path,
                    theirs: theirs_content,
                    base,
                },
                (Some(ours_content), None) => ConflictFileContent::DeletedByThem {
                    path,
                    ours: ours_content,
                    base,
                },
                (Some(ours_content), Some(theirs_content)) if our_renamed && they_renamed => {
                    ConflictFileContent::RenameRename {
                        our_path: path,
                        their_path: their_path.unwrap(), // guaranteed Some when they_renamed
                        ours: ours_content,
                        theirs: theirs_content,
                        base,
                    }
                }
                (Some(ours_content), Some(theirs_content)) => ConflictFileContent::Content {
                    path,
                    their_path,
                    ours: ours_content,
                    theirs: theirs_content,
                    base,
                },
            };
            result.push(entry);
            result_oids.push((our_oid, their_oid));
        }

        // Pass 2 — promote pairs into RenameRename.
        //
        // For a pure rename (identical content) the ancestor, ours, and theirs
        // blobs share the same OID, making correlation unambiguous.  For a
        // rename+content conflict the OIDs differ; we leave those as-is.
        if !orphaned_ancestors.is_empty() {
            let mut i = 0;
            while i < result.len() {
                // Look for an ours-only entry whose OID matches an orphaned ancestor.
                let our_oid = result_oids[i].0;
                let is_ours_only = matches!(
                    &result[i],
                    ConflictFileContent::DeletedByThem { base: None, .. }
                );
                if is_ours_only {
                    if let Some(oid) = our_oid {
                        if let Some((_anc_path, anc_content)) =
                            orphaned_ancestors.get(&oid).cloned()
                        {
                            // Find a theirs-only entry with the same OID.
                            let j = result.iter().enumerate().position(|(k, e)| {
                                k != i
                                    && matches!(
                                        e,
                                        ConflictFileContent::DeletedByUs { base: None, .. }
                                    )
                                    && result_oids[k].1 == Some(oid)
                            });
                            if let Some(j) = j {
                                let (their_path_str, theirs_content) =
                                    if let ConflictFileContent::DeletedByUs {
                                        path, theirs, ..
                                    } = &result[j]
                                    {
                                        (path.clone(), theirs.clone())
                                    } else {
                                        unreachable!()
                                    };
                                let (our_path_str, ours_content) =
                                    if let ConflictFileContent::DeletedByThem {
                                        path, ours, ..
                                    } = &result[i]
                                    {
                                        (path.clone(), ours.clone())
                                    } else {
                                        unreachable!()
                                    };

                                // Remove the higher index first to keep i valid.
                                let (lo, hi) = if i < j { (i, j) } else { (j, i) };
                                result.remove(hi);
                                result_oids.remove(hi);
                                result.remove(lo);
                                result_oids.remove(lo);

                                result.insert(
                                    lo,
                                    ConflictFileContent::RenameRename {
                                        our_path: our_path_str,
                                        their_path: their_path_str,
                                        ours: ours_content,
                                        theirs: theirs_content,
                                        base: anc_content,
                                    },
                                );
                                result_oids.insert(lo, (None, None));
                                orphaned_ancestors.remove(&oid);
                                // Don't advance i; re-examine the slot in case
                                // another pair was inserted before lo.
                                continue;
                            }
                        }
                    }
                }
                i += 1;
            }
        }

        Ok(result)
    }

    /// Apply user-resolved file contents to complete the merge.
    ///
    /// For a direct conflict (conflict markers in the index): writes resolved
    /// files, stages everything, and commits. `auto_commit` creates a merge
    /// commit when MERGE_HEAD is present, or a regular commit otherwise.
    ///
    /// For a conflict branch merge (on fallback branch): initiates the merge
    /// first so MERGE_HEAD is set, writes resolved files, commits the merge
    /// commit on the fallback branch, then fast-forwards the target branch to
    /// that commit and switches back to it.
    pub fn complete_conflict_merge(&self, resolved: Vec<ResolvedFileContent>) -> Result<()> {
        if self.is_on_fallback_branch()? {
            self.complete_conflict_branch_merge(resolved)
        } else {
            self.complete_direct_conflict_merge(resolved)
        }
    }

    fn complete_direct_conflict_merge(&self, resolved: Vec<ResolvedFileContent>) -> Result<()> {
        // If not yet in Merge state, initiate the merge first.
        if self.repo.state() != git2::RepositoryState::Merge {
            let branch_name = self.get_current_branch()?;
            let remote_ref_name =
                format!("refs/remotes/{}/{}", self.config.remote_name, branch_name);
            let remote_ref = self.repo.find_reference(&remote_ref_name).map_err(|_| {
                SyncError::Other(format!("Remote branch {} not found", branch_name))
            })?;
            let remote_annotated = self.repo.reference_to_annotated_commit(&remote_ref)?;
            let mut co = git2::build::CheckoutBuilder::new();
            co.force();
            self.repo
                .merge(&[&remote_annotated], None, Some(&mut co))
                .map_err(|e| SyncError::Other(format!("Merge failed: {}", e)))?;
        }

        self.write_and_commit_resolved(resolved)?;
        self.repo.cleanup_state()?;
        Ok(())
    }

    fn complete_conflict_branch_merge(&self, resolved: Vec<ResolvedFileContent>) -> Result<()> {
        let current_branch = self.get_current_branch()?;
        let target_branch = self.get_target_branch()?;
        let remote_target_ref =
            format!("refs/remotes/{}/{}", self.config.remote_name, target_branch);
        let remote_ref = self.repo.find_reference(&remote_target_ref).map_err(|_| {
            SyncError::Other(format!("Remote target branch {} not found", target_branch))
        })?;
        let target_annotated = self.repo.reference_to_annotated_commit(&remote_ref)?;

        // Initiate the merge to write MERGE_HEAD and the working tree.
        let mut co = git2::build::CheckoutBuilder::new();
        co.force();
        self.repo
            .merge(&[&target_annotated], None, Some(&mut co))
            .map_err(|e| SyncError::Other(format!("Merge failed: {}", e)))?;

        // Overwrite conflicted files with the user's resolved content.
        self.write_and_commit_resolved(resolved)?;

        // Get the merge commit OID (now HEAD of the fallback branch).
        let merge_commit_oid = self
            .repo
            .head()?
            .target()
            .ok_or_else(|| SyncError::Other("No HEAD after merge commit".to_string()))?;

        // Fast-forward the target branch to the merge commit.
        let target_ref_name = format!("refs/heads/{}", target_branch);
        match self.repo.find_reference(&target_ref_name) {
            Ok(_) => {
                self.repo.reference(
                    &target_ref_name,
                    merge_commit_oid,
                    true,
                    "git-sync: ff to resolved merge",
                )?;
            }
            Err(_) => {
                let commit = self.repo.find_commit(merge_commit_oid)?;
                self.repo.branch(&target_branch, &commit, false)?;
            }
        }

        // Switch to the target branch. It now points at the merge commit we just made on
        // the fallback branch, which is also HEAD, so the working tree already matches it —
        // no checkout is needed, and a forced one would discard anything the user edited
        // while resolving.
        self.repo.set_head(&target_ref_name)?;

        // Delete fallback branch (best-effort).
        if let Ok(mut branch) = self.repo.find_branch(&current_branch, BranchType::Local) {
            let _ = branch.delete();
        }

        self.repo.cleanup_state()?;
        info!(
            "Conflict branch merge completed, returned to {}",
            target_branch
        );
        Ok(())
    }

    /// Validate that a resolved file path is relative and does not escape
    /// the repository root via path traversal (e.g. `../`, absolute paths).
    fn validate_resolved_path(repo_path: &Path, relative: &str) -> Result<PathBuf> {
        let path = repo_path.join(relative).normalize();
        if !path.starts_with(repo_path) {
            return Err(SyncError::Other(format!(
                "Resolved file path escapes repository root: {}",
                relative
            )));
        }
        Ok(path)
    }

    fn write_resolved_file(repo_path: &Path, file: &ResolvedFileContent) -> Result<()> {
        match file {
            ResolvedFileContent::Written { path, content } => {
                let full = Self::validate_resolved_path(repo_path, path)?;
                if let Some(p) = full.parent() {
                    fs::create_dir_all(p)?;
                }
                fs::write(&full, content)?;
            }
            ResolvedFileContent::Deleted { path } => {
                let full = Self::validate_resolved_path(repo_path, path)?;
                if full.exists() {
                    fs::remove_file(&full)?;
                }
            }
            ResolvedFileContent::RenameResolved {
                chosen_path,
                discarded_path,
                content,
            } => {
                let chosen = Self::validate_resolved_path(repo_path, chosen_path)?;
                if let Some(p) = chosen.parent() {
                    fs::create_dir_all(p)?;
                }
                fs::write(&chosen, content)?;
                let discarded = Self::validate_resolved_path(repo_path, discarded_path)?;
                if discarded.exists() {
                    fs::remove_file(&discarded)?;
                }
            }
        }
        Ok(())
    }

    fn write_and_commit_resolved(&self, resolved: Vec<ResolvedFileContent>) -> Result<()> {
        resolved
            .iter()
            .try_for_each(|f| Self::write_resolved_file(&self._repo_path, f))?;
        self.auto_commit()
    }

    /// Resolve a direct conflict by merging the remote branch and keeping our
    /// version for every conflicting file.
    pub fn resolve_keep_mine(&self) -> Result<()> {
        info!("Resolving conflict: keeping our version");
        self.do_merge_with_favor(FileFavor::Ours)
    }

    /// Resolve a direct conflict by merging the remote branch and accepting the
    /// remote version for every conflicting file.
    pub fn resolve_accept_remote(&self) -> Result<()> {
        info!("Resolving conflict: accepting remote version");
        self.do_merge_with_favor(FileFavor::Theirs)
    }

    fn do_merge_with_favor(&self, favor: FileFavor) -> Result<()> {
        let branch_name = self.get_current_branch()?;
        let remote_ref_name = format!("refs/remotes/{}/{}", self.config.remote_name, branch_name);
        let remote_ref = self
            .repo
            .find_reference(&remote_ref_name)
            .map_err(|_| SyncError::Other(format!("Remote branch {} not found", branch_name)))?;
        let remote_annotated = self.repo.reference_to_annotated_commit(&remote_ref)?;

        let mut merge_opts = MergeOptions::new();
        merge_opts.file_favor(favor);

        let mut co = git2::build::CheckoutBuilder::new();
        co.force();
        self.repo
            .merge(&[&remote_annotated], Some(&mut merge_opts), Some(&mut co))
            .map_err(|e| SyncError::Other(format!("Merge failed: {}", e)))?;

        // Commit the merge result (MERGE_HEAD makes it a merge commit), using the
        // same safe staging logic as `auto_commit`.
        self.auto_commit()?;
        self.repo.cleanup_state()?;

        info!("Conflict resolved");
        Ok(())
    }

    /// Abandon the conflict branch: reset back to the remote target branch,
    /// discarding the local fallback commits. The fallback branch is deleted
    /// locally (it may still exist on the remote as a record).
    pub fn abandon_conflict_branch(&self) -> Result<()> {
        let current_branch = self.get_current_branch()?;
        if !current_branch.starts_with(FALLBACK_BRANCH_PREFIX) {
            return Err(SyncError::Other("Not on a conflict branch".to_string()));
        }

        let target_branch = self.get_target_branch()?;
        let remote_target_ref =
            format!("refs/remotes/{}/{}", self.config.remote_name, target_branch);
        let remote_ref = self.repo.find_reference(&remote_target_ref).map_err(|_| {
            SyncError::Other(format!("Remote target branch {} not found", target_branch))
        })?;
        let remote_oid = remote_ref
            .target()
            .ok_or_else(|| SyncError::Other("Remote target has no OID".to_string()))?;

        let target_ref_name = format!("refs/heads/{}", target_branch);

        // Update or create the local target branch at the remote OID.
        match self.repo.find_reference(&target_ref_name) {
            Ok(_) => {
                self.repo.reference(
                    &target_ref_name,
                    remote_oid,
                    true,
                    "git-sync: reset to remote",
                )?;
            }
            Err(_) => {
                let remote_commit = self.repo.find_commit(remote_oid)?;
                self.repo.branch(&target_branch, &remote_commit, false)?;
            }
        }

        // Check out the target branch. `force()` is deliberate here and is the only place it
        // survives: this method backs the UI's "discard my changes and go back", so
        // overwriting local edits is exactly what the user asked for.
        let object = self.repo.find_object(remote_oid, None)?;
        let mut co = git2::build::CheckoutBuilder::new();
        co.force();
        self.repo.checkout_tree(&object, Some(&mut co))?;
        self.repo.set_head(&target_ref_name)?;

        // Delete the fallback branch (best-effort).
        if let Ok(mut branch) = self.repo.find_branch(&current_branch, BranchType::Local) {
            let _ = branch.delete();
        }

        info!(
            "Abandoned conflict branch {}, returned to {}",
            current_branch, target_branch
        );
        Ok(())
    }

    /// Return a list of conflicted file paths.
    ///
    /// For a direct conflict (rebase was attempted and aborted, conflict markers
    /// remain in the index): reads staged conflict entries and working-tree
    /// conflict status flags.
    ///
    /// For a conflict branch merge (user's work was committed to a fallback
    /// branch): performs an in-memory merge against the remote target to
    /// identify which files would conflict.
    pub fn get_conflict_info(&self) -> Result<Vec<String>> {
        let mut paths: Vec<String> = Vec::new();

        // --- Direct conflict: read conflict markers from working tree / index ---
        // Check working-tree status flags.
        let mut status_opts = StatusOptions::new();
        status_opts.include_untracked(false);
        let statuses = self.repo.statuses(Some(&mut status_opts))?;
        for entry in statuses.iter() {
            if entry.status().is_conflicted() {
                paths.push(entry.path().unwrap_or("<unknown>").to_string());
            }
        }

        // Also scan the index for staged conflict entries (stage 1/2/3),
        // which may not always surface as STATUS_CONFLICTED above.
        let index = self.repo.index()?;
        if index.has_conflicts() {
            for conflict in index.conflicts()?.flatten() {
                let path = Self::conflict_entry_path(conflict);
                if !paths.contains(&path) {
                    paths.push(path);
                }
            }
        }

        if !paths.is_empty() {
            return Ok(paths);
        }

        // --- Conflict branch merge: in-memory merge to find would-be conflicts ---
        // We're on a fallback branch; the working tree has no markers yet.
        if let Some(virtual_index) = self.build_virtual_merge_index()? {
            if virtual_index.has_conflicts() {
                for conflict in virtual_index.conflicts()?.flatten() {
                    let path = Self::conflict_entry_path(conflict);
                    if !paths.contains(&path) {
                        paths.push(path);
                    }
                }
            }
        }

        Ok(paths)
    }

    /// Main sync operation
    pub fn sync(&mut self, check_only: bool) -> Result<()> {
        // A `WorktreeBusy` result means a file was saved while we were computing what to do,
        // so nothing was applied. Re-plan against the new content instead of waiting for the
        // next scheduled cycle — the second attempt also re-runs `auto_commit`, so the edit
        // that caused the retry gets committed rather than merely re-read.
        //
        // If the user is saving continuously we eventually give up and return `WorktreeBusy`,
        // which `SyncScheduler` retries with backoff. Either way nothing is left behind.
        for attempt in 1..=Self::SYNC_ATTEMPTS {
            match self.sync_once(check_only) {
                Err(SyncError::WorktreeBusy) if attempt < Self::SYNC_ATTEMPTS => {
                    debug!(
                        "Working tree changed mid-sync; re-planning (attempt {}/{})",
                        attempt + 1,
                        Self::SYNC_ATTEMPTS
                    );
                }
                other => return other,
            }
        }

        warn!("Working tree kept changing during sync; will retry later");
        Err(SyncError::WorktreeBusy)
    }

    /// How many times a single sync will re-plan around concurrent edits before deferring
    /// to the scheduler's backoff.
    const SYNC_ATTEMPTS: u32 = 3;

    fn sync_once(&mut self, check_only: bool) -> Result<()> {
        info!("Starting sync operation (check_only: {})", check_only);

        // Check repository state
        let repo_state = self.get_repository_state()?;
        match repo_state {
            RepositoryState::Clean | RepositoryState::Dirty => {
                // These states are OK to continue
            }
            RepositoryState::DetachedHead => {
                return Err(SyncError::DetachedHead);
            }
            _ => {
                return Err(SyncError::UnsafeRepositoryState {
                    state: format!("{:?}", repo_state),
                });
            }
        }

        // Check for unhandled files
        if let Some(unhandled) = self.check_unhandled_files()? {
            let reason = match unhandled {
                UnhandledFileState::Conflicted { path } => format!("Conflicted file: {}", path),
            };
            return Err(SyncError::ManualInterventionRequired { reason });
        }

        // If we're only checking, we're done
        if check_only {
            info!("Check passed, sync can proceed");
            return Ok(());
        }

        // Bootstrap flow for freshly cloned empty repositories.
        // In this state HEAD points to a branch name but has no commit yet.
        if self.is_head_unborn()? {
            info!("Repository HEAD is unborn; attempting initial publish");
            if self.has_local_changes()? {
                self.auto_commit()?;
                let branch = self.get_current_branch()?;
                self.push_branch(&branch)?;
            } else {
                info!("HEAD is unborn and there are no local changes to publish");
            }
            return Ok(());
        }

        // Fetch from remote first (needed for both normal sync and return-to-target check)
        self.fetch()?;

        // If we're on a fallback branch and conflict_branch is enabled,
        // try to return to the target branch
        if self.config.conflict_branch
            && self.is_on_fallback_branch()?
            && self.try_return_to_target()?
        {
            // Successfully returned to target, update branch name for sync state check
            info!("Returned to target branch, continuing with normal sync");
        }

        // Auto-commit if there are local changes
        if self.has_local_changes()? {
            self.auto_commit()?;
        }

        // Get sync state and handle accordingly
        let sync_state = self.get_sync_state()?;
        match sync_state {
            SyncState::Equal => {
                info!("Already in sync");
            }
            SyncState::Ahead(_) => {
                info!("Local is ahead, pushing");
                self.push()?;
            }
            SyncState::Behind(_) => {
                info!("Local is behind, fast-forwarding");
                self.fast_forward_merge()?;
            }
            SyncState::Diverged { .. } => {
                info!("Branches have diverged, rebasing");
                self.rebase()?;
                self.push()?;
            }
            SyncState::NoUpstream => {
                // If we're on a fallback branch that doesn't have upstream yet, push it
                if self.is_on_fallback_branch()? {
                    info!("Fallback branch has no upstream, pushing");
                    let branch = self.get_current_branch()?;
                    self.push_branch(&branch)?;
                } else {
                    let branch = self
                        .get_current_branch()
                        .unwrap_or_else(|_| "<unknown>".into());
                    return Err(SyncError::NoRemoteConfigured { branch });
                }
            }
        }

        // Verify we're in sync (skip for fallback branches that may not have upstream yet)
        let final_state = self.get_sync_state()?;
        if final_state != SyncState::Equal && final_state != SyncState::NoUpstream {
            warn!(
                "Sync completed but repository is not in sync: {:?}",
                final_state
            );
            return Err(SyncError::Other(
                "Sync completed but repository is not in sync".to_string(),
            ));
        }

        info!("Sync completed successfully");
        Ok(())
    }

    /// Clear a leftover in-progress rebase/merge/cherry-pick so syncing can resume.
    ///
    /// Older versions of git-sync ran rebases on disk and could die partway through, leaving
    /// `.git/rebase-merge/` behind and HEAD detached. Every later sync then failed with
    /// [`SyncError::UnsafeRepositoryState`] forever. The in-memory rebase can no longer
    /// create that state, but repositories wedged by an earlier version need a way out.
    ///
    /// This is deliberately **not** called automatically from `sync()`: the same state is
    /// what a user's own `git rebase -i` looks like, and silently destroying their in-flight
    /// work would be far worse than refusing to sync. It only runs when explicitly asked for.
    ///
    /// Refuses when the index has conflicts, since those represent a resolution someone may
    /// be partway through — use the conflict-resolution flow for that instead.
    pub fn recover_interrupted_state(&self) -> Result<bool> {
        let state = self.repo.state();
        if state == git2::RepositoryState::Clean {
            debug!("Nothing to recover; repository state is clean");
            return Ok(false);
        }

        if self.repo.index()?.has_conflicts() {
            return Err(SyncError::ManualInterventionRequired {
                reason: "The index has unresolved conflicts. Resolve or discard them first."
                    .to_string(),
            });
        }

        info!("Recovering from interrupted repository state: {:?}", state);

        // For a rebase, reopening it lets libgit2 restore the original HEAD and branch, which
        // `cleanup_state` on its own would not do.
        if matches!(
            state,
            git2::RepositoryState::Rebase
                | git2::RepositoryState::RebaseInteractive
                | git2::RepositoryState::RebaseMerge
        ) {
            match self.repo.open_rebase(None) {
                Ok(mut rebase) => {
                    rebase.abort()?;
                    info!("Aborted the interrupted rebase");
                    return Ok(true);
                }
                Err(e) => {
                    // The rebase state can be too damaged to reopen (e.g. a partially written
                    // todo list). Fall through to the blunt cleanup below.
                    warn!(
                        "Could not reopen the interrupted rebase ({}); clearing state",
                        e
                    );
                }
            }
        }

        self.repo.cleanup_state()?;
        info!("Cleared interrupted repository state");
        Ok(true)
    }

    /// Returns true when HEAD points at an unborn branch (no commit yet).
    fn is_head_unborn(&self) -> Result<bool> {
        match self.repo.head() {
            Ok(head) => match head.peel_to_commit() {
                Ok(_) => Ok(false),
                Err(e) if e.code() == git2::ErrorCode::UnbornBranch => Ok(true),
                Err(e) => Err(e.into()),
            },
            Err(e) if e.code() == git2::ErrorCode::UnbornBranch => Ok(true),
            Err(e) => Err(e.into()),
        }
    }

    fn unborn_head_branch_name(&self) -> Result<Option<String>> {
        let head_path = self.repo.path().join("HEAD");
        let head_contents = fs::read_to_string(head_path)?;
        Ok(head_contents
            .trim()
            .strip_prefix("ref: refs/heads/")
            .map(|s| s.to_string()))
    }
}
