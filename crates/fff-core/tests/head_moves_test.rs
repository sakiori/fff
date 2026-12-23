use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use fff_search::file_picker::FilePicker;
use fff_search::git::Status;
use fff_search::{FilePickerOptions, SharedFilePicker, SharedFrecency};
use tempfile::TempDir;

const TIMEOUT: Duration = Duration::from_secs(30);
// Git takes microseconds from a ref's log to the ref: long enough here for a status read between.
const GAP: Duration = Duration::from_millis(700);

// Git appends to `logs/HEAD` before it moves the branch, so a status read in between is stale.
#[test]
fn a_branch_that_moves_after_its_log_leaves_the_committed_file_clean() {
    let (_tmp, root) = committed_repository();
    let picker = watched(&root);
    stage_new_file(&picker, &root);
    let commit = commit_of_index(&root);

    let mut log = fs::OpenOptions::new()
        .append(true)
        .open(root.join(".git/logs/HEAD"))
        .unwrap();
    let old = git(&root, &["rev-parse", "HEAD"]);
    writeln!(log, "{old} {commit} t <t@e> 1700000000 +0000\tcommit: new").unwrap();
    std::thread::sleep(GAP);
    move_ref(&root.join(".git/refs/heads/main"), &commit);

    assert_clean(&picker, &root);
}

#[test]
fn a_commit_without_a_reflog_leaves_the_committed_file_clean() {
    let (_tmp, root) = committed_repository();
    git(&root, &["config", "core.logAllRefUpdates", "false"]);
    fs::remove_dir_all(root.join(".git/logs")).unwrap();
    let picker = watched(&root);
    stage_new_file(&picker, &root);
    let commit = commit_of_index(&root);
    std::thread::sleep(GAP);
    move_ref(&root.join(".git/refs/heads/main"), &commit);
    assert_clean(&picker, &root);
}

// Git's older form of HEAD, a link to the branch's file.
#[cfg(unix)]
#[test]
fn a_head_that_is_a_link_to_its_branch_is_followed() {
    let (_tmp, root) = committed_repository();
    let head = root.join(".git/HEAD");
    fs::remove_file(&head).unwrap();
    std::os::unix::fs::symlink("refs/heads/main", &head).unwrap();
    let picker = watched(&root);
    stage_new_file(&picker, &root);
    let commit = commit_of_index(&root);
    std::thread::sleep(GAP);
    move_ref(&root.join(".git/refs/heads/main"), &commit);
    assert_clean(&picker, &root);
}

// The objects of a repository tell nothing of its state, but a directory may have their name.
#[test]
fn a_repository_below_a_directory_called_objects_is_followed() {
    let (_tmp, root) = canonical_tempdir();
    let root = root.join("objects");
    commit_all(&root);
    let picker = watched(&root);
    stage_new_file(&picker, &root);
    let commit = commit_of_index(&root);
    std::thread::sleep(GAP);
    move_ref(&root.join(".git/refs/heads/main"), &commit);
    assert_clean(&picker, &root);
}

// Another worktree moves the branch: nothing in this one's git dir changes.
#[test]
fn a_linked_worktree_s_branch_moved_from_elsewhere_is_seen() {
    let (_tmp, root) = committed_repository();
    let (_beside, linked) = canonical_tempdir();
    let linked = linked.join("linked");
    git(&root, &["worktree", "add", "-q", "-b", "wt", path(&linked)]);
    let picker = watched(&linked);
    stage_new_file(&picker, &linked);
    let commit = commit_of_index(&linked);
    std::thread::sleep(GAP);
    git(&root, &["update-ref", "refs/heads/wt", &commit]);
    assert_clean(&picker, &linked);
}

// `pack-refs` removes the branch's file and its directory; the next commit makes both again.
#[test]
fn a_packed_branch_in_a_directory_of_its_own_is_followed() {
    let (_tmp, root) = committed_repository();
    let picker = watched(&root);
    git(&root, &["switch", "-q", "-c", "topic/deep/one"]);
    git(&root, &["pack-refs", "--all"]);
    let _ = fs::remove_dir_all(root.join(".git/refs/heads/topic"));
    stage_new_file(&picker, &root);
    let commit = commit_of_index(&root);
    std::thread::sleep(GAP);
    let branch = root.join(".git/refs/heads/topic/deep/one");
    fs::create_dir_all(branch.parent().unwrap()).unwrap();
    std::thread::sleep(GAP);
    move_ref(&branch, &commit);
    assert_clean(&picker, &root);
}

#[test]
fn a_repository_inside_the_index_is_told_once_its_branch_has_moved() {
    let (_tmp, root) = canonical_tempdir();
    let repo = root.join("repo");
    commit_all(&repo);
    let picker = watched(&root);
    let (sender, heard) = mpsc::channel();
    let _state = picker.subscribe_repository_state(move |work_tree| {
        let _ = sender.send(work_tree.to_path_buf());
    });
    let commit = git(
        &repo,
        &["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "x"],
    );
    std::thread::sleep(GAP);
    heard.try_iter().for_each(drop);
    move_ref(&repo.join(".git/refs/heads/main"), &commit);
    let told = heard.recv_timeout(TIMEOUT).expect("the repository is told");
    assert_eq!(told.components().collect::<PathBuf>(), repo);
}

// A reftable repository keeps every ref, HEAD among them, in its tables.
#[test]
fn a_reftable_repository_inside_the_index_is_told_once_its_branch_has_moved() {
    let (_tmp, root) = canonical_tempdir();
    let repo = root.join("repo");
    fs::create_dir(&repo).unwrap();
    let made = Command::new("git")
        .args(["init", "-q", "-b", "main", "--ref-format=reftable"])
        .current_dir(&repo)
        .output()
        .unwrap();
    if !made.status.success() {
        eprintln!("skipped: the installed git has no reftable");
        return;
    }
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
    let picker = watched(&root);
    let (sender, heard) = mpsc::channel();
    let _state = picker.subscribe_repository_state(move |work_tree| {
        let _ = sender.send(work_tree.to_path_buf());
    });
    let commit = git(
        &repo,
        &["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "x"],
    );
    std::thread::sleep(GAP);
    heard.try_iter().for_each(drop);
    git(&repo, &["update-ref", "refs/heads/main", &commit]);
    let told = heard.recv_timeout(TIMEOUT).expect("the repository is told");
    assert_eq!(told.components().collect::<PathBuf>(), repo);
}

// A ref listener's watches of all refs come and go around the one of HEAD's.
#[test]
fn the_branch_is_followed_after_the_last_ref_listener_left() {
    let (_tmp, root) = committed_repository();
    let picker = watched(&root);
    drop(picker.subscribe_ref_changes(&root, |_| {}));
    std::thread::sleep(GAP);
    stage_new_file(&picker, &root);
    let commit = commit_of_index(&root);
    std::thread::sleep(GAP);
    move_ref(&root.join(".git/refs/heads/main"), &commit);
    assert_clean(&picker, &root);
}

// Other branches move all the time in a busy repository: none of them reads the status.
#[test]
fn other_branches_tell_nothing_of_a_repository() {
    let (_tmp, root) = canonical_tempdir();
    let repo = root.join("repo");
    commit_all(&repo);
    let picker = watched(&root);
    let (sender, heard) = mpsc::channel();
    let _state = picker.subscribe_repository_state(move |work_tree| {
        let _ = sender.send(work_tree.to_path_buf());
    });
    let commit = git(&repo, &["rev-parse", "HEAD"]);
    std::thread::sleep(GAP);
    heard.try_iter().for_each(drop);
    for name in ["heads/other", "remotes/origin/main", "tags/v1"] {
        let to = repo.join(".git/refs").join(name);
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        move_ref(&to, &commit);
    }
    std::thread::sleep(GAP);
    assert_eq!(heard.try_iter().collect::<Vec<_>>(), Vec::<PathBuf>::new());
}

fn assert_clean(picker: &SharedFilePicker, root: &Path) {
    let clean = within(Duration::from_secs(10), || {
        status_of(picker, root) == Some(Status::CURRENT)
    });
    let status = status_of(picker, root);
    assert!(clean, "10 s after the commit the file is {status:?}");
}

fn stage_new_file(picker: &SharedFilePicker, root: &Path) {
    fs::write(root.join("new.rs"), "fn new() {}\n").unwrap();
    git(root, &["add", "new.rs"]);
    let staged = within(TIMEOUT, || {
        status_of(picker, root) == Some(Status::INDEX_NEW)
    });
    assert!(staged, "staged, the file is {:?}", status_of(picker, root));
}

// A commit of what is staged that no ref names yet. Git writes the index's tree beside it.
fn commit_of_index(root: &Path) -> String {
    let tree = git(root, &["write-tree"]);
    git(root, &["commit-tree", &tree, "-p", "HEAD", "-m", "new"])
}

// As Git moves one: a lock file renamed into place.
fn move_ref(file: &Path, commit: &str) {
    let lock = file.with_extension("lock");
    fs::write(&lock, format!("{commit}\n")).unwrap();
    fs::rename(&lock, file).unwrap();
}

fn status_of(picker: &SharedFilePicker, root: &Path) -> Option<Status> {
    let guard = picker.read().unwrap();
    (guard.as_ref().unwrap())
        .get_file_by_path(root.join("new.rs"))
        .and_then(|file| file.git_status)
}

fn watched(root: &Path) -> SharedFilePicker {
    if cfg!(target_os = "macos") {
        fff_search::watch::poll_watcher_for(root);
    }
    let picker = SharedFilePicker::default();
    let options = FilePickerOptions {
        base_path: root.to_string_lossy().into_owned(),
        watch: true,
        ..Default::default()
    };
    FilePicker::new_with_shared_state(picker.clone(), SharedFrecency::noop(), options).unwrap();
    assert!(picker.wait_for_scan(TIMEOUT) && picker.wait_for_watcher(TIMEOUT));
    assert!(picker.wait_for_git_status(TIMEOUT));
    picker
}

fn committed_repository() -> (TempDir, PathBuf) {
    let (tmp, root) = canonical_tempdir();
    commit_all(&root);
    (tmp, root)
}

fn commit_all(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("kept.rs"), "fn kept() {}\n").unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", "init"]);
}

fn canonical_tempdir() -> (TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = fff_search::path_utils::canonicalize(tmp.path()).unwrap();
    (tmp, root)
}

fn path(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn within(limit: Duration, done: impl Fn() -> bool) -> bool {
    let begun = Instant::now();
    while !done() {
        if begun.elapsed() > limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .envs(["GIT_AUTHOR_NAME", "GIT_COMMITTER_NAME"].map(|name| (name, "t")))
        .envs(["GIT_AUTHOR_EMAIL", "GIT_COMMITTER_EMAIL"].map(|name| (name, "t@e")))
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "git {args:?}: {error}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}
