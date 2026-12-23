use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

// How long a test waits for a change to be told. On a loaded machine FSEvents holds every client's
// deliveries back at once, 15 s and more, which says nothing of the code under test.
pub fn limit(at_least: Duration) -> Duration {
    match cfg!(target_os = "macos") {
        true => at_least.max(Duration::from_secs(60)),
        false => at_least,
    }
}

// How often a change may be lost before a test gives up, and how long it tries in all: less than
// nextest lets a test run, which ends one without a word of what it waited for.
pub const ATTEMPTS: usize = 10;
const IN_ALL: Duration = Duration::from_secs(240);

// How long a test waits until FSEvents told of what is done: below the limit of nextest, which ends a
// test without a word of what it waited for.
#[cfg(target_os = "macos")]
const CAUGHT_UP: Duration = Duration::from_secs(120);

thread_local! {
    static BESIDE: std::cell::RefCell<Option<Witness>> = const { std::cell::RefCell::new(None) };
}

// Starts a stream beside the index of `root` for a test that cannot make its change again, so that
// its failure says whether FSEvents told of the change (`told_beside`).
pub fn watch_beside(root: &Path) {
    if cfg!(target_os = "macos") {
        BESIDE.set(Some(Witness::of(root)));
    }
}

pub fn told_beside() {
    #[cfg(target_os = "macos")]
    BESIDE.with_borrow(|beside| {
        if let Some(witness) = beside {
            let told = witness.stream.told.lock().unwrap();
            let last = &told[told.len().saturating_sub(20)..];
            eprintln!(
                "a stream beside the index was told {} times, the last of {last:?}",
                told.len()
            );
        }
    });
}

// A stream of the test's own: a change it was told of has to reach the index too, and one it was not
// told of, as FSEvents loses some under load, is made again.
pub struct Witness {
    begun: Instant,
    #[cfg(target_os = "macos")]
    stream: native::Stream,
}

impl Witness {
    pub fn of(root: &Path) -> Self {
        #[cfg(not(target_os = "macos"))]
        let _ = root;
        Self {
            begun: Instant::now(),
            #[cfg(target_os = "macos")]
            stream: native::Stream::of(root),
        }
    }

    // Makes a change until `heard` holds: `change` makes the nth one and returns a path it wrote or
    // renamed. Fails once the index missed a change that this stream was told of.
    pub fn until_heard(
        &self,
        what: impl Fn() -> String,
        mut change: impl FnMut(usize) -> PathBuf,
        mut heard: impl FnMut() -> bool,
    ) {
        for attempt in 0..ATTEMPTS {
            let elapsed = self.begun.elapsed();
            assert!(
                elapsed < IN_ALL,
                "{}: FSEvents lost {attempt} attempts, and the test ran {elapsed:?}",
                what()
            );
            let since = self.told();
            let path = change(attempt);
            let begun = Instant::now();
            let mut told = None;
            while !heard() {
                if told.is_none() && self.told_since(since, &path) {
                    told = Some(Instant::now());
                }
                let late = told.is_some_and(|told| told.elapsed() > Duration::from_secs(10));
                assert!(!late, "{}: told of, and not heard within 10 s", what());
                if told.is_none() && begun.elapsed() > Duration::from_secs(20) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            if told.is_some() || heard() {
                return;
            }
            eprintln!("{}: FSEvents lost attempt {attempt}", what());
        }
        panic!("{}: FSEvents lost {ATTEMPTS} attempts", what());
    }

    // Whether nothing below the root was told after the first `since` events, by `told`.
    pub fn told_nothing_since(&self, since: usize) -> bool {
        #[cfg(target_os = "macos")]
        let nothing = !(self.stream.told.lock().unwrap()[since..].iter())
            .any(|path| path.starts_with(&self.stream.root));
        #[cfg(not(target_os = "macos"))]
        let nothing = since == 0;
        nothing
    }

    #[cfg(not(target_os = "macos"))]
    pub fn told(&self) -> usize {
        0
    }

    #[cfg(not(target_os = "macos"))]
    pub fn told_since(&self, _since: usize, _path: &Path) -> bool {
        true
    }

    // How many events this stream was told so far.
    #[cfg(target_os = "macos")]
    pub fn told(&self) -> usize {
        self.stream.told.lock().unwrap().len()
    }

    #[cfg(target_os = "macos")]
    pub fn told_since(&self, since: usize, path: &Path) -> bool {
        (self.stream.told.lock().unwrap()[since..].iter()).any(|known| known == path)
    }

    #[cfg(not(target_os = "macos"))]
    pub fn caught_up(&self) {}

    // Returns once FSEvents has told what changed below the root so far. Before that, a change takes
    // its number late, so a stream started after it is told of it too.
    #[cfg(target_os = "macos")]
    pub fn caught_up(&self) {
        let begun = Instant::now();
        // Changes of one path are held back and joined for a while, so a mark can overtake one: two
        // in a row with nothing of the root's before them say that all was told.
        let mut quiet = 0;
        while quiet < 2 {
            let elapsed = begun.elapsed();
            assert!(
                elapsed < CAUGHT_UP,
                "FSEvents still tells of old changes after {elapsed:?}"
            );
            quiet = match self.stream.changed_before_a_mark() {
                true => 0,
                false => quiet + 1,
            };
        }
    }
}

#[cfg(target_os = "macos")]
mod native {
    use notify::{Config, Event, RecommendedWatcher, RecursiveMode, Watcher};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    pub(super) struct Stream {
        pub(super) root: PathBuf,
        marks: PathBuf,
        pub(super) told: Arc<Mutex<Vec<PathBuf>>>,
        _watcher: RecommendedWatcher,
        _dir: tempfile::TempDir,
    }

    impl Stream {
        pub(super) fn of(root: &Path) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let marks = dir.path().canonicalize().unwrap();
            let told: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
            let sink = Arc::clone(&told);
            let handler = move |event: notify::Result<Event>| {
                sink.lock().unwrap().extend(event.unwrap().paths);
            };
            let mut watcher = RecommendedWatcher::new(handler, Config::default()).unwrap();
            watcher.watch(&marks, RecursiveMode::Recursive).unwrap();
            watcher.watch(root, RecursiveMode::Recursive).unwrap();
            Self {
                root: root.to_path_buf(),
                marks,
                told,
                _watcher: watcher,
                _dir: dir,
            }
        }

        // Whether anything below the root was told before a mark written now, or a second or more
        // later, as a mark can be lost.
        pub(super) fn changed_before_a_mark(&self) -> bool {
            std::thread::sleep(Duration::from_millis(300));
            let before = self.told.lock().unwrap().len();
            let begun = Instant::now();
            for count in 0.. {
                let elapsed = begun.elapsed();
                assert!(
                    elapsed < super::CAUGHT_UP,
                    "FSEvents tells nothing of a file written each second for {elapsed:?}"
                );
                let mark = self.marks.join(format!("{before}-{count}"));
                std::fs::write(&mark, "").unwrap();
                let written = Instant::now();
                while written.elapsed() < Duration::from_secs(1) {
                    std::thread::sleep(Duration::from_millis(10));
                    let told = self.told.lock().unwrap();
                    let mut since = told[before..].iter();
                    if let Some(at) = since.position(|path| {
                        path.parent() == Some(self.marks.as_path())
                            && (path.file_name()).is_some_and(|name| {
                                name.to_string_lossy().starts_with(&format!("{before}-"))
                            })
                    }) {
                        let earlier = &told[before..before + at];
                        return earlier.iter().any(|path| path.starts_with(&self.root));
                    }
                }
            }
            unreachable!()
        }
    }
}
