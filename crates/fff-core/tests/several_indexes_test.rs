// The only test of its program, whose limit of open files it lowers for good.
#![cfg(target_os = "macos")]

use fff_search::file_picker::FilePicker;
use fff_search::{FilePickerOptions, SharedFilePicker, SharedFrecency, WatcherStatus};
use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const SETTLED: Duration = Duration::from_secs(60);
const REPOSITORIES: usize = 12;

// Several indexes of one process with few file descriptors, each with many repositories outside its
// tree, start beside a thread that opens and closes files: all are watched. One that finds no
// descriptors for its tree says so, answers, and is watched with what changed once there are some.
#[test]
fn indexes_of_one_process_are_watched_however_few_descriptors_it_has() {
    // SAFETY: the program has no other thread that reads the environment yet.
    unsafe { std::env::remove_var("FFF_TEST_POLL_WATCHER_MS") };
    let limit = libc::rlimit {
        rlim_cur: 256,
        rlim_max: 256,
    };
    // SAFETY: the call reads the limit it is given.
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
    let first = stdin();
    let tmp = tempfile::tempdir().unwrap();
    let root = fff_search::path_utils::canonicalize(tmp.path()).unwrap();
    let trees: Vec<_> = (0..5).map(|n| tree(&root, n)).collect();

    let done = AtomicBool::new(false);
    let mut indexes = Vec::new();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(Ordering::SeqCst) {
                drop(open(&root, 100));
            }
        });
        let _stop = Stop(&done);
        // At once, then one after another.
        indexes.extend(trees[..3].iter().map(|tree| index(tree)));
        for tree in &trees[3..4] {
            indexes.iter().for_each(ready);
            indexes.push(index(tree));
        }
        indexes.iter().for_each(ready);
    });

    // Whatever the other indexes still give back is taken too.
    let mut taken = Vec::new();
    let mut last = Instant::now();
    while last.elapsed() < Duration::from_millis(500) {
        let more = open(&root, 256);
        if !more.is_empty() {
            last = Instant::now();
        }
        taken.extend(more);
        std::thread::sleep(Duration::from_millis(5));
    }
    let late = &trees[4];
    // Too few for the stream, and for a scan that misses nothing.
    taken.truncate(taken.len() - 6);
    indexes.push(index(late));
    let index = &indexes[4];
    assert!(index.wait_for_scan(SETTLED));
    until("it says that it is not watched", || {
        status(index) == WatcherStatus::Failed
    });
    std::fs::write(late.join("meanwhile.txt"), "").unwrap();
    taken.clear();
    until("it is watched again", || {
        status(index) == WatcherStatus::Ready
    });
    until("what changed meanwhile is seen", || {
        files(index) == REPOSITORIES + 1
    });
    assert_eq!(stdin(), first, "descriptor 0 is another file");
}

// Ends the thread beside the indexes, also on the way out of a failure.
struct Stop<'a>(&'a AtomicBool);

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

fn open(dir: &Path, count: usize) -> Vec<File> {
    (0..count).map_while(|_| File::open(dir).ok()).collect()
}

fn stdin() -> Option<(u64, u64)> {
    let file = std::fs::metadata("/dev/fd/0").ok()?;
    Some((file.dev(), file.ino()))
}

fn until(what: &str, holds: impl Fn() -> bool) {
    let begun = Instant::now();
    while !holds() {
        assert!(begun.elapsed() < SETTLED, "never: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

// A tree with worktrees whose git dirs lie outside it.
fn tree(root: &Path, n: usize) -> PathBuf {
    let tree = root.join(format!("tree{n}"));
    for repo in 0..REPOSITORIES {
        let git_dir = root.join(format!("repos{n}/{repo}/.git"));
        git2::Repository::init_bare(&git_dir).unwrap();
        let work_tree = tree.join(repo.to_string());
        std::fs::create_dir_all(&work_tree).unwrap();
        let gitlink = format!("gitdir: {}\n", git_dir.display());
        std::fs::write(work_tree.join(".git"), gitlink).unwrap();
        std::fs::write(work_tree.join("file.txt"), "").unwrap();
    }
    tree
}

fn index(tree: &Path) -> SharedFilePicker {
    let picker = SharedFilePicker::default();
    let options = FilePickerOptions {
        base_path: tree.to_string_lossy().into_owned(),
        enable_content_indexing: false,
        watch: true,
        ..Default::default()
    };
    FilePicker::new_with_shared_state(picker.clone(), SharedFrecency::noop(), options).unwrap();
    picker
}

fn ready(index: &SharedFilePicker) {
    assert!(index.wait_for_scan(SETTLED));
    until("it is watched", || status(index) == WatcherStatus::Ready);
    assert_eq!(files(index), REPOSITORIES, "an index misses files");
}

fn status(index: &SharedFilePicker) -> WatcherStatus {
    let guard = index.read().unwrap();
    guard.as_ref().unwrap().background_status().watcher()
}

fn files(index: &SharedFilePicker) -> usize {
    index.read().unwrap().as_ref().unwrap().live_file_count()
}
