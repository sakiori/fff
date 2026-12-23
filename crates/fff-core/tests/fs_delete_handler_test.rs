//! Reproducer: macOS FSEvents does not deliver Remove events for files
//! deleted from NonRecursive-watched directories when multiple directories
//! are watched via stop/restart cycles.
//!
//! This test watches a temp directory NonRecursively, creates a file,
//! verifies the Create event, deletes the file, and checks whether a
//! Remove (or any) event is delivered.

use notify::event::*;
use notify::{Config, EventKindMask, RecommendedWatcher, RecursiveMode, Watcher};
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

#[path = "support/fsevents.rs"]
#[allow(dead_code)]
mod fsevents;

fn setup_temp_git_repo() -> (PathBuf, tempfile::TempDir) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap();

    // Create a git repo like the bun test does
    std::process::Command::new("git")
        .args(["init", "-b", "main"])
        .current_dir(&dir)
        .output()
        .unwrap();

    fs::write(dir.join("hello.txt"), "hello\n").unwrap();
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();

    std::process::Command::new("git")
        .args(["add", "-A"])
        .current_dir(&dir)
        .output()
        .unwrap();
    std::process::Command::new("git")
        .args(["commit", "-m", "init"])
        .current_dir(&dir)
        .output()
        .unwrap();

    (dir, tmp)
}

// Creates a file and deletes it, each until an event of it is `heard`.
fn hears_a_creation_and_a_deletion(
    witness: &fsevents::Witness,
    dir: &std::path::Path,
    mut heard: impl FnMut() -> Vec<Event>,
) {
    let file_path = dir.join("testfile.txt");
    let mut events: Vec<Event> = Vec::new();
    let create = || fs::write(&file_path, "content\n").unwrap();
    witness.until_heard(
        || "the Create event of testfile.txt".to_owned(),
        |_| {
            create();
            file_path.clone()
        },
        || {
            events.extend(heard());
            (events.iter()).any(|event| event.paths.contains(&file_path))
        },
    );

    // Drain what is left of the create
    std::thread::sleep(Duration::from_millis(500));
    heard();
    let mut events: Vec<Event> = Vec::new();
    witness.until_heard(
        || "the Remove event of testfile.txt".to_owned(),
        |attempt| {
            if attempt > 0 {
                create();
            }
            fs::remove_file(&file_path).unwrap();
            file_path.clone()
        },
        || {
            events.extend(heard());
            (events.iter()).any(|event| {
                matches!(event.kind, EventKind::Remove(_)) && event.paths.contains(&file_path)
            })
        },
    );
}

/// Raw notify watcher: single NonRecursive watch on a directory.
/// Create a file, delete it, check if Remove event is delivered.
#[test]
fn raw_notify_nonrecursive_detects_deletion() {
    let (dir, _tmp) = setup_temp_git_repo();
    let witness = fsevents::Witness::of(&dir);
    let (tx, rx) = mpsc::channel();

    let config = Config::default()
        .with_follow_symlinks(false)
        .with_event_kinds(EventKindMask::CORE);

    let mut watcher = RecommendedWatcher::new(
        move |res: notify::Result<Event>| {
            if let Ok(ev) = res {
                let _ = tx.send(ev);
            }
        },
        config,
    )
    .unwrap();

    // Watch ONLY the root dir NonRecursively (like fff does)
    watcher
        .watch(dir.as_path(), RecursiveMode::NonRecursive)
        .unwrap();

    // Let the watcher stabilize
    std::thread::sleep(Duration::from_millis(500));

    // Drain any startup events
    while rx.try_recv().is_ok() {}

    hears_a_creation_and_a_deletion(&witness, &dir, || rx.try_iter().collect());
}

/// Same test but with MULTIPLE NonRecursive watches (base + src + .git)
/// to match what fff actually does. Each watch() call stops/restarts the FSEvents stream.
#[test]
fn raw_notify_multi_nonrecursive_detects_deletion() {
    let (dir, _tmp) = setup_temp_git_repo();
    let witness = fsevents::Witness::of(&dir);
    let (tx, rx) = mpsc::channel();

    let config = Config::default()
        .with_follow_symlinks(false)
        .with_event_kinds(EventKindMask::CORE);

    let mut watcher = RecommendedWatcher::new(
        move |res: notify::Result<Event>| {
            if let Ok(ev) = res {
                let _ = tx.send(ev);
            }
        },
        config,
    )
    .unwrap();

    // Watch multiple directories NonRecursively — EACH call restarts the FSEvents stream
    watcher
        .watch(dir.as_path(), RecursiveMode::NonRecursive)
        .unwrap();
    watcher
        .watch(&dir.join("src"), RecursiveMode::NonRecursive)
        .unwrap();
    watcher
        .watch(&dir.join(".git"), RecursiveMode::NonRecursive)
        .unwrap();

    // Let the watcher stabilize
    std::thread::sleep(Duration::from_millis(500));
    while rx.try_recv().is_ok() {}

    hears_a_creation_and_a_deletion(&witness, &dir, || rx.try_iter().collect());
}

/// Test with debouncer (matching exactly what fff uses)
#[test]
fn debounced_nonrecursive_detects_deletion() {
    use notify_debouncer_full::{DebounceEventResult, NoCache, new_debouncer_opt};

    let (dir, _tmp) = setup_temp_git_repo();
    let witness = fsevents::Witness::of(&dir);
    let (tx, rx) = mpsc::channel();

    let notify_config = Config::default()
        .with_follow_symlinks(false)
        .with_event_kinds(EventKindMask::CORE);

    let mut debouncer: notify_debouncer_full::Debouncer<RecommendedWatcher, NoCache> =
        new_debouncer_opt(
            notify_debouncer_full::Config::default()
                .with_timeout(Duration::from_millis(50))
                .with_tick_rate(Duration::from_millis(25))
                .with_notify_config(notify_config),
            move |result: DebounceEventResult| {
                if let Ok(events) = result {
                    for ev in events {
                        eprintln!(
                            "  [debounced-cb] kind={:?} paths={:?}",
                            ev.event.kind, ev.event.paths
                        );
                        let _ = tx.send(ev);
                    }
                }
            },
            NoCache::new(),
        )
        .unwrap();

    // Watch like fff does
    debouncer
        .watch(dir.as_path(), RecursiveMode::NonRecursive)
        .unwrap();
    debouncer
        .watch(dir.join("src"), RecursiveMode::NonRecursive)
        .unwrap();
    debouncer
        .watch(dir.join(".git"), RecursiveMode::NonRecursive)
        .unwrap();

    // Longer stabilization — each watch() restarts the FSEvents stream
    std::thread::sleep(Duration::from_secs(1));
    while rx.try_recv().is_ok() {}

    hears_a_creation_and_a_deletion(&witness, &dir, || {
        rx.try_iter().map(|event| event.event).collect()
    });
}
