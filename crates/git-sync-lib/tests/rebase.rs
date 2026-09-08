//! Tests for the in-memory rebase / fast-forward path.
//!
//! The invariant every test here defends is the same: a sync either applies completely or
//! leaves the repository exactly as it found it. It must never leave `.git/rebase-merge/`
//! behind, never detach HEAD, never write conflict markers into the working tree, and never
//! silently discard an uncommitted edit.

use git_sync_lib::{CommandGitTransport, RepositorySynchronizer, SyncConfig, SyncError};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use tempfile::TempDir;

const BASE: &str = "base content\n";

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn run_git(cwd: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap_or_else(|e| panic!("failed to spawn git: {}", e));
    assert!(
        output.status.success(),
        "git {} failed:\nstdout: {}\nstderr: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn git_output(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap_or_else(|e| panic!("failed to spawn git: {}", e));
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn setup_git_user(dir: &Path) {
    run_git(dir, &["config", "user.name", "Test User"]);
    run_git(dir, &["config", "user.email", "test@example.com"]);
}

/// Clone with line-ending translation disabled, so file contents on disk are byte-identical
/// to what the test wrote regardless of the developer's global `core.autocrlf`.
fn clone_verbatim(parent: &Path, name: &str) {
    run_git(
        parent,
        &[
            "clone",
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.eol=lf",
            "bare",
            name,
        ],
    );
}

fn read_file(dir: &Path, name: &str) -> String {
    fs::read_to_string(dir.join(name)).unwrap_or_else(|e| panic!("reading {}: {}", name, e))
}

fn rev_parse(dir: &Path, rev: &str) -> String {
    git_output(dir, &["rev-parse", rev])
}

fn current_branch(dir: &Path) -> String {
    git_output(dir, &["rev-parse", "--abbrev-ref", "HEAD"])
}

fn commits_ahead(dir: &Path, range: &str) -> usize {
    git_output(dir, &["rev-list", "--count", range])
        .parse()
        .unwrap()
}

/// The core invariant: whatever else happened, the repository is not wedged.
fn assert_no_debris(dir: &Path) {
    assert!(
        !dir.join(".git/rebase-merge").exists(),
        ".git/rebase-merge was left behind — the repository is wedged"
    );
    assert!(
        !dir.join(".git/rebase-apply").exists(),
        ".git/rebase-apply was left behind — the repository is wedged"
    );
    assert!(
        !dir.join(".git/MERGE_HEAD").exists(),
        ".git/MERGE_HEAD was left behind — the repository is mid-merge"
    );
    assert_ne!(
        current_branch(dir),
        "HEAD",
        "HEAD was left detached — the repository is wedged"
    );

    // No file may contain conflict markers.
    let tracked = git_output(dir, &["ls-files"]);
    for name in tracked.lines() {
        let content = fs::read_to_string(dir.join(name)).unwrap_or_default();
        assert!(
            !content.contains("<<<<<<<"),
            "{} has conflict markers in the working tree",
            name
        );
    }
}

fn make_syncer(repo_path: &Path, conflict_branch: bool) -> RepositorySynchronizer {
    RepositorySynchronizer::new_with_transport(
        repo_path,
        SyncConfig {
            branch_name: "main".to_string(),
            target_branch: Some("main".to_string()),
            remote_name: "origin".to_string(),
            conflict_branch,
            ..SyncConfig::default()
        },
        Arc::new(CommandGitTransport),
    )
    .unwrap()
}

/// A bare origin plus two clones sharing a base commit that contains `foo.txt`,
/// `bar.txt` and `baz.txt`, all set to [`BASE`].
///
/// Returns `(local, helper)`. `helper` stands in for another machine pushing to origin.
fn setup_pair(tmp: &TempDir) -> (PathBuf, PathBuf) {
    let bare = tmp.path().join("bare");
    let helper = tmp.path().join("helper");
    let local = tmp.path().join("local");

    run_git(tmp.path(), &["init", "--bare", "bare"]);
    run_git(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);

    clone_verbatim(tmp.path(), "helper");
    setup_git_user(&helper);
    run_git(&helper, &["symbolic-ref", "HEAD", "refs/heads/main"]);

    for name in ["foo.txt", "bar.txt", "baz.txt"] {
        fs::write(helper.join(name), BASE).unwrap();
    }
    run_git(&helper, &["add", "."]);
    run_git(&helper, &["commit", "-m", "initial"]);
    run_git(&helper, &["push", "origin", "HEAD:main"]);

    clone_verbatim(tmp.path(), "local");
    setup_git_user(&local);

    (local, helper)
}

/// `helper` changes `name` to `content` and pushes it to origin/main.
fn push_from_helper(helper: &Path, name: &str, content: &str) {
    fs::write(helper.join(name), content).unwrap();
    run_git(helper, &["add", name]);
    run_git(helper, &["commit", "-m", &format!("their {}", name)]);
    run_git(helper, &["push", "origin", "main"]);
}

/// `local` changes `name` to `content` and commits it without pushing.
fn commit_locally(local: &Path, name: &str, content: &str) {
    fs::write(local.join(name), content).unwrap();
    run_git(local, &["add", name]);
    run_git(local, &["commit", "-m", &format!("our {}", name)]);
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn rebase_replays_local_commits_onto_upstream() {
    let tmp = TempDir::new().unwrap();
    let (local, helper) = setup_pair(&tmp);

    commit_locally(&local, "bar.txt", "ours\n");
    push_from_helper(&helper, "foo.txt", "theirs\n");
    run_git(&local, &["fetch", "origin"]);

    let syncer = make_syncer(&local, false);
    syncer.rebase().expect("rebase should succeed");

    assert_no_debris(&local);
    assert_eq!(current_branch(&local), "main");

    // Both sides' changes are present in the working tree...
    assert_eq!(read_file(&local, "bar.txt"), "ours\n");
    assert_eq!(read_file(&local, "foo.txt"), "theirs\n");

    // ...and our commit now sits on top of theirs.
    assert_eq!(commits_ahead(&local, "origin/main..HEAD"), 1);
    assert_eq!(commits_ahead(&local, "HEAD..origin/main"), 0);
}

/// Regression test for the `GIT_EAPPLIED` wedge.
///
/// When the same change is made locally and remotely, replaying the local commit produces a
/// tree identical to its parent's. libgit2 reports that as `GIT_EAPPLIED`; treating it as a
/// fatal error used to abort the rebase mid-flight and leave the repository permanently
/// stuck in `Rebasing`, which is the single most common way this tool wedged itself.
#[test]
fn rebase_skips_commit_that_became_empty() {
    let tmp = TempDir::new().unwrap();
    let (local, helper) = setup_pair(&tmp);

    // The identical edit, made independently on both sides.
    commit_locally(&local, "foo.txt", "same change\n");
    push_from_helper(&helper, "foo.txt", "same change\n");
    run_git(&local, &["fetch", "origin"]);

    let syncer = make_syncer(&local, false);
    syncer
        .rebase()
        .expect("a commit that became empty must be skipped, not fatal");

    assert_no_debris(&local);
    assert_eq!(read_file(&local, "foo.txt"), "same change\n");

    // Our commit contributed nothing, so we should land exactly on upstream.
    assert_eq!(
        rev_parse(&local, "HEAD"),
        rev_parse(&local, "origin/main"),
        "HEAD should equal upstream once our redundant commit is dropped"
    );
}

/// An uncommitted edit to a file the incoming commits don't touch must survive.
/// Previously the trailing `force()` checkout overwrote it with no error at all.
#[test]
fn dirty_unrelated_file_survives_rebase() {
    let tmp = TempDir::new().unwrap();
    let (local, helper) = setup_pair(&tmp);

    commit_locally(&local, "bar.txt", "ours\n");
    push_from_helper(&helper, "foo.txt", "theirs\n");
    run_git(&local, &["fetch", "origin"]);

    // Uncommitted work in progress, in a file neither side committed.
    fs::write(local.join("baz.txt"), "work in progress\n").unwrap();

    let syncer = make_syncer(&local, false);
    syncer.rebase().expect("rebase should succeed");

    assert_no_debris(&local);
    assert_eq!(
        read_file(&local, "baz.txt"),
        "work in progress\n",
        "uncommitted work was destroyed by the rebase"
    );
    assert_eq!(read_file(&local, "foo.txt"), "theirs\n");
    assert_eq!(read_file(&local, "bar.txt"), "ours\n");
}

/// An uncommitted edit to a file the incoming commits *do* touch must either be merged or
/// reported — never silently replaced by the incoming content.
#[test]
fn dirty_overlapping_file_is_not_clobbered() {
    let tmp = TempDir::new().unwrap();
    let (local, helper) = setup_pair(&tmp);

    commit_locally(&local, "bar.txt", "ours\n");
    push_from_helper(&helper, "foo.txt", "theirs\n");
    run_git(&local, &["fetch", "origin"]);

    // Uncommitted edit to the very file the incoming commit rewrites.
    fs::write(local.join("foo.txt"), "my uncommitted edit\n").unwrap();

    let syncer = make_syncer(&local, false);
    let result = syncer.rebase();

    assert_no_debris(&local);

    let foo = read_file(&local, "foo.txt");
    match result {
        // Reported rather than applied: the edit must be exactly as the user left it.
        Err(SyncError::ManualInterventionRequired { .. }) | Err(SyncError::WorktreeBusy) => {
            assert_eq!(
                foo, "my uncommitted edit\n",
                "the working tree must be untouched when nothing was applied"
            );
        }
        // Merged: the edit must still be represented, not replaced wholesale.
        Ok(()) => {
            assert!(
                foo.contains("my uncommitted edit"),
                "the uncommitted edit was silently replaced with: {:?}",
                foo
            );
        }
        Err(e) => panic!("unexpected error: {}", e),
    }
}

/// A genuine conflict must be detected before anything is written, so the fallback branch is
/// created from a clean working tree with no rebase state to unwind.
#[test]
fn conflict_leaves_no_debris() {
    let tmp = TempDir::new().unwrap();
    let (local, helper) = setup_pair(&tmp);

    // Both sides rewrite the same file differently — a real conflict.
    commit_locally(&local, "foo.txt", "ours\n");
    push_from_helper(&helper, "foo.txt", "theirs\n");
    run_git(&local, &["fetch", "origin"]);

    let syncer = make_syncer(&local, true);
    syncer
        .rebase()
        .expect("with conflict_branch enabled a conflict should route to a fallback branch");

    assert_no_debris(&local);
    assert!(
        current_branch(&local).starts_with("git-sync/"),
        "expected to be on a fallback branch, got {}",
        current_branch(&local)
    );
    // Our version is intact on the fallback branch — nothing was merged into it.
    assert_eq!(read_file(&local, "foo.txt"), "ours\n");
}

/// Regression test for the `force()` checkout in `fast_forward_merge`, which discarded
/// uncommitted edits, and for its moving the branch ref *before* checking out.
#[test]
fn fast_forward_preserves_dirty_file() {
    let tmp = TempDir::new().unwrap();
    let (local, helper) = setup_pair(&tmp);

    push_from_helper(&helper, "foo.txt", "theirs\n");
    run_git(&local, &["fetch", "origin"]);

    // Purely behind, with uncommitted work in an untouched file.
    fs::write(local.join("baz.txt"), "work in progress\n").unwrap();

    let syncer = make_syncer(&local, false);
    syncer
        .fast_forward_merge()
        .expect("fast-forward should succeed");

    assert_no_debris(&local);
    assert_eq!(
        read_file(&local, "baz.txt"),
        "work in progress\n",
        "fast-forward destroyed uncommitted work"
    );
    assert_eq!(read_file(&local, "foo.txt"), "theirs\n");
    assert_eq!(rev_parse(&local, "HEAD"), rev_parse(&local, "origin/main"));
}

/// An in-memory rebase cannot replay a merge commit — libgit2 hard-errors partway through.
/// We must detect that up front and fall back, not fail mid-replay and wedge the repository.
#[test]
fn merge_commit_in_replay_range_does_not_wedge() {
    let tmp = TempDir::new().unwrap();
    let (local, helper) = setup_pair(&tmp);

    // Build a merge commit on main that is not in upstream: branch off, commit, merge back.
    run_git(&local, &["checkout", "-b", "side"]);
    commit_locally(&local, "bar.txt", "side work\n");
    run_git(&local, &["checkout", "main"]);
    commit_locally(&local, "baz.txt", "main work\n");
    run_git(&local, &["merge", "--no-ff", "--no-edit", "side"]);

    // Now make upstream move too, so we are genuinely diverged.
    push_from_helper(&helper, "foo.txt", "theirs\n");
    run_git(&local, &["fetch", "origin"]);

    assert!(
        commits_ahead(&local, "origin/main..HEAD") > 1,
        "fixture should have several local commits including a merge"
    );

    let syncer = make_syncer(&local, false);
    let result = syncer.rebase();

    // Whatever it decides, it must not leave the repository wedged.
    assert_no_debris(&local);
    assert!(
        matches!(result, Err(SyncError::ManualInterventionRequired { .. })),
        "expected a clean report, got {:?}",
        result.map(|_| "Ok")
    );

    // And our local work is untouched.
    assert_eq!(read_file(&local, "bar.txt"), "side work\n");
    assert_eq!(read_file(&local, "baz.txt"), "main work\n");
}

// ---------------------------------------------------------------------------
// Regression tests
// ---------------------------------------------------------------------------

/// Install a no-op hook so `commit_hooks_present()` routes commits through the git CLI.
fn install_hook(dir: &Path, name: &str) {
    let hooks = dir.join(".git/hooks");
    fs::create_dir_all(&hooks).unwrap();
    let path = hooks.join(name);
    fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn make_syncer_with(repo_path: &Path, sync_new_files: bool) -> RepositorySynchronizer {
    RepositorySynchronizer::new_with_transport(
        repo_path,
        SyncConfig {
            branch_name: "main".to_string(),
            target_branch: Some("main".to_string()),
            remote_name: "origin".to_string(),
            sync_new_files,
            ..SyncConfig::default()
        },
        Arc::new(CommandGitTransport),
    )
    .unwrap()
}

/// The hook path shells out to `git commit`, which commits only what is staged. If nothing
/// stages the working tree first, every edit in a repo that has a `pre-commit` hook is
/// silently dropped while the sync still reports success.
#[test]
fn hook_repo_commits_tracked_edits() {
    let tmp = TempDir::new().unwrap();
    let (local, _helper) = setup_pair(&tmp);
    install_hook(&local, "pre-commit");

    let before = rev_parse(&local, "HEAD");
    fs::write(local.join("foo.txt"), "edited\n").unwrap();

    make_syncer_with(&local, true).auto_commit().unwrap();

    assert_ne!(
        rev_parse(&local, "HEAD"),
        before,
        "a commit should have been created"
    );
    assert_eq!(
        git_output(&local, &["show", "HEAD:foo.txt"]),
        "edited",
        "the commit must contain the edit, not an empty tree"
    );
    assert_eq!(
        git_output(&local, &["status", "--porcelain"]),
        "",
        "working tree should be clean after the commit"
    );
}

/// Same path, but for a brand-new file, which `commit -a` would miss even if it were used.
#[test]
fn hook_repo_commits_new_files_when_enabled() {
    let tmp = TempDir::new().unwrap();
    let (local, _helper) = setup_pair(&tmp);
    install_hook(&local, "commit-msg");

    fs::write(local.join("brand-new.txt"), "new\n").unwrap();

    make_syncer_with(&local, true).auto_commit().unwrap();

    assert_eq!(
        git_output(&local, &["show", "HEAD:brand-new.txt"]),
        "new",
        "a new file should be committed when sync_new_files is on"
    );
}

/// `sync_new_files = false` must still mean "tracked files only" on the hook path.
#[test]
fn hook_repo_skips_new_files_when_disabled() {
    let tmp = TempDir::new().unwrap();
    let (local, _helper) = setup_pair(&tmp);
    install_hook(&local, "pre-commit");

    fs::write(local.join("foo.txt"), "edited\n").unwrap();
    fs::write(local.join("brand-new.txt"), "new\n").unwrap();

    make_syncer_with(&local, false).auto_commit().unwrap();

    assert_eq!(
        git_output(&local, &["show", "HEAD:foo.txt"]),
        "edited",
        "the tracked edit should be committed"
    );
    assert_eq!(
        git_output(&local, &["status", "--porcelain"]),
        "?? brand-new.txt",
        "the untracked file should be left alone"
    );
}

/// An untracked file colliding with an incoming one is permanent: every retry hits the same
/// wall. Reporting it as a transient "busy" leaves the repo silently not syncing forever.
#[test]
fn untracked_collision_is_reported_not_retried() {
    let tmp = TempDir::new().unwrap();
    let (local, helper) = setup_pair(&tmp);

    // Upstream adds a file the user happens to already have, untracked, with other content.
    push_from_helper(&helper, "collide.txt", "theirs\n");
    fs::write(local.join("collide.txt"), "mine\n").unwrap();
    run_git(&local, &["fetch", "origin"]);

    let syncer = make_syncer_with(&local, false);
    let result = syncer.fast_forward_merge();

    assert_no_debris(&local);
    match result {
        Err(SyncError::ManualInterventionRequired { reason }) => {
            assert!(
                reason.contains("collide.txt"),
                "the error should name the blocking file, got: {}",
                reason
            );
        }
        other => panic!(
            "expected ManualInterventionRequired naming the file, got {:?}",
            other.map(|_| "Ok")
        ),
    }

    // The user's file is untouched.
    assert_eq!(read_file(&local, "collide.txt"), "mine\n");
}

/// With `conflict_branch` on, an unreplayable range must not send the repo to a fallback
/// branch: the same range blocks the return trip, so it would be stranded there forever.
#[test]
fn merge_commit_does_not_strand_on_conflict_branch() {
    let tmp = TempDir::new().unwrap();
    let (local, helper) = setup_pair(&tmp);

    run_git(&local, &["checkout", "-b", "side"]);
    commit_locally(&local, "bar.txt", "side work\n");
    run_git(&local, &["checkout", "main"]);
    commit_locally(&local, "baz.txt", "main work\n");
    run_git(&local, &["merge", "--no-ff", "--no-edit", "side"]);

    push_from_helper(&helper, "foo.txt", "theirs\n");
    run_git(&local, &["fetch", "origin"]);

    let syncer = make_syncer(&local, true);
    let result = syncer.rebase();

    assert_no_debris(&local);
    assert_eq!(
        current_branch(&local),
        "main",
        "must stay on main rather than being stranded on a fallback branch"
    );
    match result {
        Err(SyncError::ManualInterventionRequired { reason }) => {
            assert!(
                reason.contains("merge commit"),
                "the error should explain the real cause, got: {}",
                reason
            );
        }
        other => panic!(
            "expected ManualInterventionRequired, got {:?}",
            other.map(|_| "Ok")
        ),
    }
}

/// Recording a new batch must not renew the suppression window of paths from an older one,
/// or a genuine user edit to a file git-sync wrote a while ago gets dropped.
#[test]
fn self_write_log_ages_paths_independently() {
    use git_sync_lib::SelfWriteLog;
    use std::time::Duration;

    let log = SelfWriteLog::default();
    let window = Duration::from_millis(40);

    log.record([PathBuf::from("old.txt")]);
    assert!(log.wrote_recently(Path::new("old.txt"), window));

    std::thread::sleep(Duration::from_millis(120));
    log.record([PathBuf::from("new.txt")]);

    assert!(
        !log.wrote_recently(Path::new("old.txt"), window),
        "the older path's window must not be renewed by a later batch"
    );
    assert!(
        log.wrote_recently(Path::new("new.txt"), window),
        "the freshly recorded path is still within its window"
    );
}

/// A checkout must announce its writes to the watcher, or every sync re-triggers itself.
#[test]
fn apply_reports_written_paths_to_the_watcher() {
    use git_sync_lib::SelfWriteLog;
    use std::time::Duration;

    let tmp = TempDir::new().unwrap();
    let (local, helper) = setup_pair(&tmp);

    push_from_helper(&helper, "foo.txt", "theirs\n");
    run_git(&local, &["fetch", "origin"]);

    let log = SelfWriteLog::default();
    let syncer = make_syncer(&local, false).with_self_write_log(log.clone());
    syncer.fast_forward_merge().unwrap();

    // Recorded paths are absolute, because that is the form the file watcher sees.
    assert!(
        log.wrote_recently(&local.join("foo.txt"), Duration::from_secs(5)),
        "the checked-out path should be recorded so the watcher can ignore its own event"
    );
}
