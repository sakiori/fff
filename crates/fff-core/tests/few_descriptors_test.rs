// The only test of its program, whose limit of open files it lowers for good.
#![cfg(target_os = "macos")]

use fff_search::file_picker::FilePicker;
use fff_search::{FilePickerOptions, SharedFilePicker, SharedFrecency};
use std::path::Path;
use std::time::Duration;

#[path = "support/fsevents.rs"]
#[allow(dead_code)]
mod fsevents;

// Nothing can raise a hard limit of 256 open files, as `ulimit -n 256` sets one: the index of a
// linked worktree, whose git dir lies outside it, still hears of a commit.
#[test]
fn a_linked_worktree_is_followed_at_a_hard_limit_of_256_open_files() {
    let limit = libc::rlimit {
        rlim_cur: 256,
        rlim_max: 256,
    };
    // SAFETY: the call reads the limit it is given.
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
    let tmp = tempfile::tempdir().unwrap();
    let root = fff_search::path_utils::canonicalize(tmp.path()).unwrap();
    let (main, linked) = (root.join("main"), root.join("linked"));
    std::fs::create_dir(&main).unwrap();
    let commit = |dir: &Path| {
        let args = ["commit", "-q", "--allow-empty", "-m", "next"];
        git(dir, &args);
    };
    git(&main, &["init", "-q", "-b", "main"]);
    commit(&main);
    git(&main, &["worktree", "add", "-q", "../linked"]);

    let witness = fsevents::Witness::of(&root);
    witness.caught_up();
    let picker = SharedFilePicker::default();
    FilePicker::new_with_shared_state(
        picker.clone(),
        SharedFrecency::noop(),
        FilePickerOptions {
            base_path: linked.to_string_lossy().into_owned(),
            enable_content_indexing: false,
            watch: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(picker.wait_for_scan(Duration::from_secs(30)));
    assert!(picker.wait_for_watcher(Duration::from_secs(30)));
    let (sender, told) = std::sync::mpsc::channel();
    let _state = picker.subscribe_repository_state(move |root| {
        let _ = sender.send(root.to_path_buf());
    });
    witness.until_heard(
        || "a commit in a linked worktree".to_owned(),
        |_| {
            commit(&linked);
            main.join(".git/refs/heads/linked")
        },
        || told.try_iter().any(|root| root == linked),
    );
}

fn git(dir: &Path, args: &[&str]) {
    let done = std::process::Command::new("git")
        .args(["-c", "user.name=test", "-c", "user.email=test@test.com"])
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(done.success(), "git {args:?}");
}
