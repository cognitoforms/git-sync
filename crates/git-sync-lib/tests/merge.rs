use git_sync_lib::{
    CommandGitTransport, ConflictFileContent, RepositorySynchronizer, ResolvedFileContent,
    SyncConfig, FALLBACK_BRANCH_PREFIX,
};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use tempfile::TempDir;

const BASE_CONTENT: &str = "base content\n";
const OURS_CONTENT: &str = "our changes\n";
const THEIRS_CONTENT: &str = "their changes\n";
const FALLBACK_BRANCH: &str = "git-sync/test-host-1234";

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

fn setup_git_user(dir: &Path) {
    run_git(dir, &["config", "user.name", "Test User"]);
    run_git(dir, &["config", "user.email", "test@example.com"]);
}

/// Clone with line-ending translation disabled, so file contents on disk stay byte-identical
/// to what the fixtures wrote regardless of the developer's global `core.autocrlf` (which on
/// Windows would otherwise turn every `"…\n"` assertion into a `"…\r\n"` mismatch).
fn clone_verbatim(parent: &Path, src: &str, dst: &str) {
    run_git(
        parent,
        &[
            "clone",
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.eol=lf",
            src,
            dst,
        ],
    );
}

fn read_file(dir: &Path, name: &str) -> String {
    fs::read_to_string(dir.join(name)).unwrap()
}

fn head_is_clean(dir: &Path) -> bool {
    let out = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(dir)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().is_empty()
}

fn current_branch(dir: &Path) -> String {
    let out = Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(dir)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn conflict_path(f: &ConflictFileContent) -> &str {
    match f {
        ConflictFileContent::Content { path, .. }
        | ConflictFileContent::DeletedByUs { path, .. }
        | ConflictFileContent::DeletedByThem { path, .. } => path,
        ConflictFileContent::RenameRename { our_path, .. } => our_path,
    }
}

fn make_syncer(repo_path: &Path, branch_name: &str, target_branch: &str) -> RepositorySynchronizer {
    RepositorySynchronizer::new_with_transport(
        repo_path,
        SyncConfig {
            branch_name: branch_name.to_string(),
            target_branch: Some(target_branch.to_string()),
            remote_name: "origin".to_string(),
            ..SyncConfig::default()
        },
        Arc::new(CommandGitTransport),
    )
    .unwrap()
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

/// Creates a local + bare repo pair where `git merge origin/main` has been
/// attempted and left the index in conflict state (repo state == Merge).
///
/// Layout:
///   bare/   ← A (base), C (theirs) — origin
///   local1/ ← A, C (helper used to push C)
///   local/  ← A, B (ours) — git fetch done, merge attempted, CONFLICT
///
/// Returns the path to `local/`.
fn setup_direct_conflict(tmp: &TempDir) -> std::path::PathBuf {
    let bare = tmp.path().join("bare");
    let local1 = tmp.path().join("local1");
    let local = tmp.path().join("local");

    // ── bare repo ──────────────────────────────────────────────────────────
    run_git(tmp.path(), &["init", "--bare", "bare"]);
    // Ensure the default branch is "main" regardless of system git config.
    run_git(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);

    // ── local1: initial commit A + "their" commit C ────────────────────────
    clone_verbatim(tmp.path(), "bare", "local1");
    setup_git_user(&local1);
    // Ensure we're on "main" even if system default is "master".
    run_git(&local1, &["symbolic-ref", "HEAD", "refs/heads/main"]);

    fs::write(local1.join("file.txt"), BASE_CONTENT).unwrap();
    run_git(&local1, &["add", "file.txt"]);
    run_git(&local1, &["commit", "-m", "initial"]);
    run_git(&local1, &["push", "origin", "HEAD:main"]);

    // ── local: clone (gets A), make "our" commit B (don't push) ───────────
    clone_verbatim(tmp.path(), "bare", "local");
    setup_git_user(&local);

    fs::write(local.join("file.txt"), OURS_CONTENT).unwrap();
    run_git(&local, &["commit", "-am", "our changes"]);

    // ── local1: push "their" commit C ──────────────────────────────────────
    fs::write(local1.join("file.txt"), THEIRS_CONTENT).unwrap();
    run_git(&local1, &["commit", "-am", "their changes"]);
    run_git(&local1, &["push", "origin", "main"]);

    // ── local: fetch + attempt merge (expected to conflict — exit 1 is OK) ─
    run_git(&local, &["fetch", "origin"]);
    let _ = Command::new("git")
        .args(["merge", "--no-edit", "origin/main"])
        .current_dir(&local)
        .output()
        .unwrap();

    local
}

/// Creates a repo in the fallback-branch state that git-sync produces when
/// `conflict_branch = true`:
///
///   HEAD → refs/heads/git-sync/test-host-1234 → B (ours, parent=A)
///   refs/heads/main                            → C (theirs, parent=A)
///   refs/remotes/origin/main                   → C
///
/// Returns the path to `local/`.
fn setup_fallback_branch(tmp: &TempDir) -> std::path::PathBuf {
    let bare = tmp.path().join("bare");
    let helper = tmp.path().join("helper");
    let local = tmp.path().join("local");

    // Verify that FALLBACK_BRANCH starts with the expected prefix.
    assert!(FALLBACK_BRANCH.starts_with(FALLBACK_BRANCH_PREFIX));

    // ── bare + helper: commit A ─────────────────────────────────────────────
    run_git(tmp.path(), &["init", "--bare", "bare"]);
    run_git(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);

    clone_verbatim(tmp.path(), "bare", "helper");
    setup_git_user(&helper);
    run_git(&helper, &["symbolic-ref", "HEAD", "refs/heads/main"]);

    fs::write(helper.join("file.txt"), BASE_CONTENT).unwrap();
    run_git(&helper, &["add", "file.txt"]);
    run_git(&helper, &["commit", "-m", "initial"]);
    run_git(&helper, &["push", "origin", "HEAD:main"]);

    // ── local: clone (gets A on main), create fallback branch + commit B ──
    clone_verbatim(tmp.path(), "bare", "local");
    setup_git_user(&local);

    run_git(&local, &["checkout", "-b", FALLBACK_BRANCH]);
    fs::write(local.join("file.txt"), OURS_CONTENT).unwrap();
    run_git(&local, &["commit", "-am", "our changes"]);

    // ── helper: push "their" commit C to main ──────────────────────────────
    fs::write(helper.join("file.txt"), THEIRS_CONTENT).unwrap();
    run_git(&helper, &["commit", "-am", "their changes"]);
    run_git(&helper, &["push", "origin", "main"]);

    // ── local: fetch (refs/remotes/origin/main → C) + update local main ───
    run_git(&local, &["fetch", "origin"]);
    run_git(&local, &["branch", "-f", "main", "origin/main"]);

    local
}

// ---------------------------------------------------------------------------
// Group 1 — get_conflict_files_content
// ---------------------------------------------------------------------------

#[test]
fn direct_conflict_extracts_ours_theirs_base() {
    let tmp = TempDir::new().unwrap();
    let local = setup_direct_conflict(&tmp);
    let s = make_syncer(&local, "main", "main");

    let files = s.get_conflict_files_content().unwrap();
    assert_eq!(files.len(), 1);
    let ConflictFileContent::Content {
        path,
        ours,
        theirs,
        base,
        ..
    } = &files[0]
    else {
        panic!("expected Content conflict");
    };
    assert_eq!(path, "file.txt");
    assert_eq!(ours.as_str(), OURS_CONTENT);
    assert_eq!(theirs.as_str(), THEIRS_CONTENT);
    assert_eq!(base.as_deref(), Some(BASE_CONTENT));
}

#[test]
fn direct_conflict_extracts_multiple_files() {
    let tmp = TempDir::new().unwrap();
    let local = setup_direct_conflict(&tmp);
    let local1 = tmp.path().join("local1");

    // Abort the existing merge so we can rebuild with two conflicting files.
    run_git(&local, &["merge", "--abort"]);

    // local: add second.txt and commit (still on main, now 1 commit ahead of C)
    fs::write(local.join("second.txt"), "ours second\n").unwrap();
    run_git(&local, &["add", "second.txt"]);
    run_git(&local, &["commit", "-m", "add second.txt ours"]);

    // local1: add second.txt with different content, push
    fs::write(local1.join("second.txt"), "theirs second\n").unwrap();
    run_git(&local1, &["add", "second.txt"]);
    run_git(&local1, &["commit", "-m", "add second.txt theirs"]);
    run_git(&local1, &["push", "origin", "main"]);

    run_git(&local, &["fetch", "origin"]);
    let _ = Command::new("git")
        .args(["merge", "--no-edit", "origin/main"])
        .current_dir(&local)
        .output()
        .unwrap();

    let s = make_syncer(&local, "main", "main");
    let files = s.get_conflict_files_content().unwrap();
    assert_eq!(
        files.len(),
        2,
        "expected 2 conflicting files, got: {:?}",
        files.iter().map(conflict_path).collect::<Vec<_>>()
    );
}

#[test]
fn fallback_branch_extracts_via_in_memory_merge() {
    let tmp = TempDir::new().unwrap();
    let local = setup_fallback_branch(&tmp);
    let s = make_syncer(&local, FALLBACK_BRANCH, "main");

    let files = s.get_conflict_files_content().unwrap();
    assert_eq!(files.len(), 1);
    let ConflictFileContent::Content {
        path,
        ours,
        theirs,
        base,
        ..
    } = &files[0]
    else {
        panic!("expected Content conflict");
    };
    assert_eq!(path, "file.txt");
    assert_eq!(ours.as_str(), OURS_CONTENT);
    assert_eq!(theirs.as_str(), THEIRS_CONTENT);
    assert_eq!(base.as_deref(), Some(BASE_CONTENT));
}

// ---------------------------------------------------------------------------
// Group 2 — Direct conflict resolution
// ---------------------------------------------------------------------------

#[test]
fn direct_resolve_keep_mine() {
    let tmp = TempDir::new().unwrap();
    let local = setup_direct_conflict(&tmp);
    // `do_merge_with_favor` calls `repo.merge()` fresh; it needs the working
    // tree to be clean (no existing conflict markers), so abort first.
    run_git(&local, &["merge", "--abort"]);
    let s = make_syncer(&local, "main", "main");

    s.resolve_keep_mine().unwrap();

    assert_eq!(read_file(&local, "file.txt"), OURS_CONTENT);
    assert!(
        head_is_clean(&local),
        "working tree should be clean after resolve"
    );
}

#[test]
fn direct_resolve_accept_remote() {
    let tmp = TempDir::new().unwrap();
    let local = setup_direct_conflict(&tmp);
    run_git(&local, &["merge", "--abort"]);
    let s = make_syncer(&local, "main", "main");

    s.resolve_accept_remote().unwrap();

    assert_eq!(read_file(&local, "file.txt"), THEIRS_CONTENT);
    assert!(
        head_is_clean(&local),
        "working tree should be clean after resolve"
    );
}

#[test]
fn direct_complete_merge_with_ours_content() {
    let tmp = TempDir::new().unwrap();
    let local = setup_direct_conflict(&tmp);
    let s = make_syncer(&local, "main", "main");

    s.complete_conflict_merge(vec![ResolvedFileContent::Written {
        path: "file.txt".to_string(),
        content: OURS_CONTENT.to_string(),
    }])
    .unwrap();

    assert_eq!(read_file(&local, "file.txt"), OURS_CONTENT);
    assert!(
        head_is_clean(&local),
        "working tree should be clean after merge"
    );
}

#[test]
fn direct_complete_merge_with_custom_content() {
    let tmp = TempDir::new().unwrap();
    let local = setup_direct_conflict(&tmp);
    let s = make_syncer(&local, "main", "main");

    s.complete_conflict_merge(vec![ResolvedFileContent::Written {
        path: "file.txt".to_string(),
        content: "custom\n".to_string(),
    }])
    .unwrap();

    assert_eq!(read_file(&local, "file.txt"), "custom\n");
    assert!(
        head_is_clean(&local),
        "working tree should be clean after merge"
    );
}

// ---------------------------------------------------------------------------
// Group 3 — Fallback branch resolution
// ---------------------------------------------------------------------------

#[test]
fn fallback_complete_merge_lands_on_target() {
    let tmp = TempDir::new().unwrap();
    let local = setup_fallback_branch(&tmp);
    let s = make_syncer(&local, FALLBACK_BRANCH, "main");

    s.complete_conflict_merge(vec![ResolvedFileContent::Written {
        path: "file.txt".to_string(),
        content: "merged\n".to_string(),
    }])
    .unwrap();

    assert_eq!(current_branch(&local), "main");
    assert_eq!(read_file(&local, "file.txt"), "merged\n");
    assert!(
        head_is_clean(&local),
        "working tree should be clean after merge"
    );
}

#[test]
fn fallback_complete_merge_creates_merge_commit() {
    let tmp = TempDir::new().unwrap();
    let local = setup_fallback_branch(&tmp);
    let s = make_syncer(&local, FALLBACK_BRANCH, "main");

    s.complete_conflict_merge(vec![ResolvedFileContent::Written {
        path: "file.txt".to_string(),
        content: "merged\n".to_string(),
    }])
    .unwrap();

    // %P prints space-separated parent OIDs; a merge commit has 2.
    let out = Command::new("git")
        .args(["log", "--pretty=format:%P", "-1"])
        .current_dir(&local)
        .output()
        .unwrap();
    let parents = String::from_utf8_lossy(&out.stdout);
    let parent_count = parents.split_whitespace().count();
    assert_eq!(
        parent_count,
        2,
        "HEAD should be a merge commit with 2 parents, got parents: {:?}",
        parents.trim()
    );
}

#[test]
fn fallback_abandon_returns_to_target() {
    let tmp = TempDir::new().unwrap();
    let local = setup_fallback_branch(&tmp);
    let s = make_syncer(&local, FALLBACK_BRANCH, "main");

    s.abandon_conflict_branch().unwrap();

    assert_eq!(current_branch(&local), "main");

    let out = Command::new("git")
        .args(["branch", "--list", FALLBACK_BRANCH])
        .current_dir(&local)
        .output()
        .unwrap();
    let branch_list = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(
        branch_list.is_empty(),
        "fallback branch should have been deleted, but found: {:?}",
        branch_list
    );
}

// ---------------------------------------------------------------------------
// Group 4 — Delete/Modify conflicts
// ---------------------------------------------------------------------------

/// Sets up a direct merge conflict where *our* side deleted `file.txt` and
/// *their* side (origin/main) modified it.  The result is `our = None`,
/// `their = Some(THEIRS_CONTENT)`.
///
/// Layout:
///   bare/   ← A (base), C (theirs modified file.txt) — origin
///   local/  ← A, then deleted file.txt — merge attempted, CONFLICT
fn setup_direct_delete_modify_conflict(tmp: &TempDir) -> std::path::PathBuf {
    let bare = tmp.path().join("bare_dm");
    let helper = tmp.path().join("helper_dm");
    let local = tmp.path().join("local_dm");

    run_git(tmp.path(), &["init", "--bare", "bare_dm"]);
    run_git(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);

    clone_verbatim(tmp.path(), "bare_dm", "helper_dm");
    setup_git_user(&helper);
    run_git(&helper, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    fs::write(helper.join("file.txt"), BASE_CONTENT).unwrap();
    run_git(&helper, &["add", "file.txt"]);
    run_git(&helper, &["commit", "-m", "initial"]);
    run_git(&helper, &["push", "origin", "HEAD:main"]);

    clone_verbatim(tmp.path(), "bare_dm", "local_dm");
    setup_git_user(&local);
    // Our side: delete the file.
    fs::remove_file(local.join("file.txt")).unwrap();
    run_git(&local, &["rm", "file.txt"]);
    run_git(&local, &["commit", "-m", "delete file"]);

    // Their side: modify the file.
    fs::write(helper.join("file.txt"), THEIRS_CONTENT).unwrap();
    run_git(&helper, &["commit", "-am", "their changes"]);
    run_git(&helper, &["push", "origin", "main"]);

    run_git(&local, &["fetch", "origin"]);
    // Attempt merge — expected to conflict.
    let _ = Command::new("git")
        .args(["merge", "--no-edit", "origin/main"])
        .current_dir(&local)
        .output()
        .unwrap();

    local
}

/// Sets up a direct merge conflict where *we* modified `file.txt` and
/// *their* side (origin/main) deleted it.  The result is `our = Some(OURS_CONTENT)`,
/// `their = None`.
fn setup_direct_modify_delete_conflict(tmp: &TempDir) -> std::path::PathBuf {
    let bare = tmp.path().join("bare_md");
    let helper = tmp.path().join("helper_md");
    let local = tmp.path().join("local_md");

    run_git(tmp.path(), &["init", "--bare", "bare_md"]);
    run_git(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);

    clone_verbatim(tmp.path(), "bare_md", "helper_md");
    setup_git_user(&helper);
    run_git(&helper, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    fs::write(helper.join("file.txt"), BASE_CONTENT).unwrap();
    run_git(&helper, &["add", "file.txt"]);
    run_git(&helper, &["commit", "-m", "initial"]);
    run_git(&helper, &["push", "origin", "HEAD:main"]);

    clone_verbatim(tmp.path(), "bare_md", "local_md");
    setup_git_user(&local);
    // Our side: modify the file.
    fs::write(local.join("file.txt"), OURS_CONTENT).unwrap();
    run_git(&local, &["commit", "-am", "our changes"]);

    // Their side: delete the file.
    run_git(&helper, &["rm", "file.txt"]);
    run_git(&helper, &["commit", "-m", "delete file"]);
    run_git(&helper, &["push", "origin", "main"]);

    run_git(&local, &["fetch", "origin"]);
    // Attempt merge — expected to conflict.
    let _ = Command::new("git")
        .args(["merge", "--no-edit", "origin/main"])
        .current_dir(&local)
        .output()
        .unwrap();

    local
}

#[test]
fn test_get_conflict_files_content_delete_by_us() {
    let tmp = TempDir::new().unwrap();
    let local = setup_direct_delete_modify_conflict(&tmp);
    let s = make_syncer(&local, "main", "main");

    let files = s.get_conflict_files_content().unwrap();
    assert_eq!(files.len(), 1);
    let ConflictFileContent::DeletedByUs { path, theirs, .. } = &files[0] else {
        panic!("expected DeletedByUs conflict");
    };
    assert_eq!(path, "file.txt");
    assert_eq!(theirs.as_str(), THEIRS_CONTENT);
}

#[test]
fn test_get_conflict_files_content_delete_by_them() {
    let tmp = TempDir::new().unwrap();
    let local = setup_direct_modify_delete_conflict(&tmp);
    let s = make_syncer(&local, "main", "main");

    let files = s.get_conflict_files_content().unwrap();
    assert_eq!(files.len(), 1);
    let ConflictFileContent::DeletedByThem { path, ours, .. } = &files[0] else {
        panic!("expected DeletedByThem conflict");
    };
    assert_eq!(path, "file.txt");
    assert_eq!(ours.as_str(), OURS_CONTENT);
}

#[test]
fn test_complete_merge_keep_file_after_delete_by_us() {
    let tmp = TempDir::new().unwrap();
    let local = setup_direct_delete_modify_conflict(&tmp);
    let s = make_syncer(&local, "main", "main");

    // Resolve by keeping the file with theirs content.
    s.complete_conflict_merge(vec![ResolvedFileContent::Written {
        path: "file.txt".to_string(),
        content: THEIRS_CONTENT.to_string(),
    }])
    .unwrap();

    assert!(
        local.join("file.txt").exists(),
        "file should exist after keep"
    );
    assert_eq!(read_file(&local, "file.txt"), THEIRS_CONTENT);
    assert!(
        head_is_clean(&local),
        "working tree should be clean after merge"
    );
}

#[test]
fn test_complete_merge_delete_file_after_delete_by_us() {
    let tmp = TempDir::new().unwrap();
    let local = setup_direct_delete_modify_conflict(&tmp);
    let s = make_syncer(&local, "main", "main");

    // Resolve by accepting the deletion.
    s.complete_conflict_merge(vec![ResolvedFileContent::Deleted {
        path: "file.txt".to_string(),
    }])
    .unwrap();

    assert!(
        !local.join("file.txt").exists(),
        "file should not exist after delete resolution"
    );
    assert!(
        head_is_clean(&local),
        "working tree should be clean after merge"
    );
}

// ---------------------------------------------------------------------------
// Group 5 — Rename/Rename conflicts
// ---------------------------------------------------------------------------

/// Sets up a rename/rename conflict: local renames `file.txt → ours.txt`,
/// remote renames `file.txt → theirs.txt`.  After fetch + attempted merge,
/// the index is left in conflict state with a RenameRename entry.
fn setup_rename_rename_conflict(tmp: &TempDir) -> std::path::PathBuf {
    let bare = tmp.path().join("bare_rr");
    let helper = tmp.path().join("helper_rr");
    let local = tmp.path().join("local_rr");

    run_git(tmp.path(), &["init", "--bare", "bare_rr"]);
    run_git(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);

    clone_verbatim(tmp.path(), "bare_rr", "helper_rr");
    setup_git_user(&helper);
    run_git(&helper, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    fs::write(helper.join("file.txt"), BASE_CONTENT).unwrap();
    run_git(&helper, &["add", "file.txt"]);
    run_git(&helper, &["commit", "-m", "initial"]);
    run_git(&helper, &["push", "origin", "HEAD:main"]);

    clone_verbatim(tmp.path(), "bare_rr", "local_rr");
    setup_git_user(&local);
    run_git(&local, &["mv", "file.txt", "ours.txt"]);
    run_git(&local, &["commit", "-m", "rename to ours"]);

    run_git(&helper, &["mv", "file.txt", "theirs.txt"]);
    run_git(&helper, &["commit", "-m", "rename to theirs"]);
    run_git(&helper, &["push", "origin", "main"]);

    run_git(&local, &["fetch", "origin"]);
    let _ = Command::new("git")
        .args(["merge", "--no-edit", "origin/main"])
        .current_dir(&local)
        .output()
        .unwrap();

    local
}

#[test]
fn rename_rename_conflict_detected() {
    let tmp = TempDir::new().unwrap();
    let local = setup_rename_rename_conflict(&tmp);
    let s = make_syncer(&local, "main", "main");

    let files = s.get_conflict_files_content().unwrap();
    assert_eq!(files.len(), 1);
    let ConflictFileContent::RenameRename {
        our_path,
        their_path,
        ours,
        theirs,
        ..
    } = &files[0]
    else {
        panic!("expected RenameRename conflict, got: {:?}", files[0]);
    };
    assert_eq!(our_path, "ours.txt");
    assert_eq!(their_path, "theirs.txt");
    assert_eq!(ours.as_str(), BASE_CONTENT);
    assert_eq!(theirs.as_str(), BASE_CONTENT);
}

#[test]
fn rename_rename_resolve_choose_ours() {
    let tmp = TempDir::new().unwrap();
    let local = setup_rename_rename_conflict(&tmp);
    let s = make_syncer(&local, "main", "main");

    s.complete_conflict_merge(vec![ResolvedFileContent::RenameResolved {
        chosen_path: "ours.txt".to_string(),
        discarded_path: "theirs.txt".to_string(),
        content: BASE_CONTENT.to_string(),
    }])
    .unwrap();

    assert!(local.join("ours.txt").exists(), "ours.txt should exist");
    assert!(
        !local.join("theirs.txt").exists(),
        "theirs.txt should be gone"
    );
    assert_eq!(read_file(&local, "ours.txt"), BASE_CONTENT);
    assert!(head_is_clean(&local), "working tree should be clean");
}

#[test]
fn rename_rename_resolve_choose_theirs() {
    let tmp = TempDir::new().unwrap();
    let local = setup_rename_rename_conflict(&tmp);
    let s = make_syncer(&local, "main", "main");

    s.complete_conflict_merge(vec![ResolvedFileContent::RenameResolved {
        chosen_path: "theirs.txt".to_string(),
        discarded_path: "ours.txt".to_string(),
        content: BASE_CONTENT.to_string(),
    }])
    .unwrap();

    assert!(local.join("theirs.txt").exists(), "theirs.txt should exist");
    assert!(!local.join("ours.txt").exists(), "ours.txt should be gone");
    assert_eq!(read_file(&local, "theirs.txt"), BASE_CONTENT);
    assert!(head_is_clean(&local), "working tree should be clean");
}

// ---------------------------------------------------------------------------
// Group 6 — get_conflict_info
// ---------------------------------------------------------------------------

#[test]
fn conflict_info_direct_lists_conflicted_files() {
    let tmp = TempDir::new().unwrap();
    let local = setup_direct_conflict(&tmp);
    let s = make_syncer(&local, "main", "main");

    let paths = s.get_conflict_info().unwrap();
    assert!(
        paths.contains(&"file.txt".to_string()),
        "expected file.txt in conflict info, got: {:?}",
        paths
    );
}

#[test]
fn conflict_info_fallback_lists_would_conflict() {
    let tmp = TempDir::new().unwrap();
    let local = setup_fallback_branch(&tmp);
    let s = make_syncer(&local, FALLBACK_BRANCH, "main");

    let paths = s.get_conflict_info().unwrap();
    assert!(
        paths.contains(&"file.txt".to_string()),
        "expected file.txt in conflict info, got: {:?}",
        paths
    );
}
