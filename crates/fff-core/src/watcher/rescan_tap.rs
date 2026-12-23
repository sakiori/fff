use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use notify::{
    Config, Event, EventHandler, PathOp, RecursiveMode, UpdatePathsError, WatchPathConfig,
    WatchedPath, Watcher, WatcherKind,
};
use notify_debouncer_full::DebouncedEvent;
use parking_lot::Mutex;

// Past this many paths the recrawl requests stand for the whole root.
const MAX_LOGGED: usize = 1024;

// Every recrawl request a watcher reported, once per path. notify-debouncer-full keeps only the
// latest pending one, so a second subtree's request in the same window would replace the first.
#[derive(Clone, Default)]
pub(crate) struct RescanLog(Arc<Mutex<Vec<Event>>>);

// Clears the log handed to the next watcher of this thread on every way out of building it.
pub(crate) struct Installed;

impl Drop for Installed {
    fn drop(&mut self) {
        NEXT_LOG.with(|next| next.borrow_mut().take());
    }
}

impl RescanLog {
    // Hands the log to the next `Tapped` watcher built on this thread, as the debouncer builds
    // its watcher itself, until the returned guard is dropped.
    pub(crate) fn install_for_next_watcher(&self) -> Installed {
        NEXT_LOG.with(|next| *next.borrow_mut() = Some(self.clone()));
        Installed
    }

    // Replaces the batch's recrawl requests with every one reported since the last batch.
    pub(crate) fn merge_into(&self, events: &mut Vec<DebouncedEvent>) {
        if !events.iter().any(|event| event.need_rescan()) {
            return;
        }
        let logged = std::mem::take(&mut *self.0.lock());
        if logged.is_empty() {
            return;
        }
        let time = (events.iter())
            .find(|event| event.need_rescan())
            .map(|event| event.time)
            .unwrap_or_else(std::time::Instant::now);
        events.retain(|event| !event.need_rescan());
        events.extend(
            logged
                .into_iter()
                .map(|event| DebouncedEvent::new(event, time)),
        );
    }

    // A request without a path, as an overflowed queue sends, covers every other one.
    fn record(&self, event: &Event) {
        let mut log = self.0.lock();
        if log.iter().any(|logged| logged.paths.is_empty()) {
            return;
        }
        if event.paths.is_empty() || log.len() >= MAX_LOGGED {
            let mut root = event.clone();
            root.paths.clear();
            *log = vec![root];
            return;
        }
        if !log.iter().any(|logged| logged.paths == event.paths) {
            log.push(event.clone());
        }
    }
}

thread_local! {
    static NEXT_LOG: RefCell<Option<RescanLog>> = const { RefCell::new(None) };
}

// A watcher whose recrawl requests are also logged before the debouncer coalesces them. An FSEvents
// stream starts again, from the last event it told, for each change of its paths and may lose what
// changes meanwhile: the tree's own never does, and all paths outside it share a second one.
pub(crate) struct Tapped<W> {
    // The first path watched, whose stream takes every path below it too.
    root: Option<PathBuf>,
    tree: W,
    // FSEvents alone needs it.
    outside: Option<Box<Outside<W>>>,
}

// Git dirs outside the tree, each watched with all it holds.
struct Outside<W> {
    watcher: W,
    // The directories watched recursively, for the handler.
    whole: Arc<Mutex<Vec<PathBuf>>>,
}

// Passes on what tells of a repository, not the objects a fetch writes.
struct GitStateHandler {
    handler: SharedHandler,
    whole: Arc<Mutex<Vec<PathBuf>>>,
}

impl EventHandler for GitStateHandler {
    fn handle_event(&mut self, event: notify::Result<Event>) {
        let noise = event.as_ref().is_ok_and(|event| {
            let whole = self.whole.lock();
            !event.need_rescan()
                && !event.paths.is_empty()
                && (event.paths.iter()).all(|path| {
                    (whole.iter().filter_map(|dir| path.strip_prefix(dir).ok()))
                        .min_by_key(|inside| inside.components().count())
                        .is_some_and(|inside| !tells_git_state(inside))
                })
        });
        if !noise {
            self.handler.handle_event(event);
        }
    }
}

// Whether a path in a common dir may tell of the state or the refs of its repository, of a linked
// worktree or of a submodule.
fn tells_git_state(inside: &Path) -> bool {
    let parts: Vec<_> = inside.iter().collect();
    let first = parts.first().and_then(|part| part.to_str());
    match first {
        _ if parts.len() < 2 => true,
        Some("info" | "refs" | "reftable") => true,
        Some("worktrees") if parts.len() < 4 => true,
        Some("worktrees" | "modules") => {
            !(parts.iter()).any(|part| *part == "objects" || *part == "logs" || *part == "lfs")
        }
        _ => false,
    }
}

#[derive(Clone)]
struct SharedHandler(Arc<Mutex<dyn EventHandler>>);

impl EventHandler for SharedHandler {
    fn handle_event(&mut self, event: notify::Result<Event>) {
        self.0.lock().handle_event(event);
    }
}

struct TapHandler<F> {
    handler: F,
    log: Option<RescanLog>,
}

impl<F: EventHandler> EventHandler for TapHandler<F> {
    fn handle_event(&mut self, event: notify::Result<Event>) {
        #[cfg(test)]
        let mut event = event;
        #[cfg(test)]
        if let Ok(event) = &mut event
            && !super::background_watcher::deliverable(event)
        {
            return;
        }
        if let (Ok(event), Some(log)) = (&event, &self.log)
            && event.need_rescan()
        {
            log.record(event);
        }
        self.handler.handle_event(event);
    }
}

impl<W: Watcher> Outside<W> {
    #[expect(clippy::result_large_err, reason = "as `Watcher::update_paths`")]
    fn update_paths(&mut self, ops: Vec<PathOp>) -> Result<(), UpdatePathsError> {
        let updated = self.watcher.update_paths(ops);
        let watched = self.watcher.watched_paths().unwrap_or_default();
        *self.whole.lock() = (watched.into_iter())
            .filter(|watched| watched.recursive_mode == RecursiveMode::Recursive)
            .map(|watched| watched.path)
            .collect();
        updated
    }
}

impl<W: Watcher> Tapped<W> {
    // Test seam: records how many streams run for the root.
    #[cfg(all(test, target_os = "macos"))]
    fn count_streams(&self) {
        let outside = (self.outside.as_ref()).map(|outside| &outside.watcher);
        let running = ([Some(&self.tree), outside].into_iter().flatten())
            .filter(|watcher| watcher.watched_paths().is_ok_and(|paths| !paths.is_empty()))
            .count();
        let root = self.root.clone().unwrap_or_default();
        STREAMS.lock().push((root, running));
    }
}

#[cfg(all(test, target_os = "macos"))]
static STREAMS: Mutex<Vec<(PathBuf, usize)>> = Mutex::new(Vec::new());

// The streams that run for the index of `root`.
#[cfg(all(test, target_os = "macos"))]
pub(super) fn streams_of(root: &Path) -> usize {
    (STREAMS.lock().iter().rev())
        .find(|(known, _)| known == root)
        .map_or(0, |(_, running)| *running)
}

impl<W: Watcher> Watcher for Tapped<W> {
    fn new<F: EventHandler>(event_handler: F, config: Config) -> notify::Result<Self> {
        let log = NEXT_LOG.with(|next| next.borrow_mut().take());
        let handler = SharedHandler(Arc::new(Mutex::new(TapHandler {
            handler: event_handler,
            log,
        })));
        let outside = match W::kind() {
            WatcherKind::Fsevent => {
                let whole = Arc::default();
                let handler = GitStateHandler {
                    handler: handler.clone(),
                    whole: Arc::clone(&whole),
                };
                // Watching the directories above each path too takes a file descriptor for each of
                // them, and FSEvents refuses a stream there are none for.
                let watcher = W::new(handler, config.clone().with_fsevent_watch_root(false))?;
                Some(Box::new(Outside { watcher, whole }))
            }
            _ => None,
        };
        Ok(Self {
            root: None,
            tree: W::new(handler, config)?,
            outside,
        })
    }

    fn watch(&mut self, path: &Path, recursive_mode: RecursiveMode) -> notify::Result<()> {
        self.watch_with(path, WatchPathConfig::new(recursive_mode))
    }

    fn watch_with(&mut self, path: &Path, config: WatchPathConfig) -> notify::Result<()> {
        self.update_paths(vec![PathOp::Watch(path.to_path_buf(), config)])
            .map_err(|error| error.source)
    }

    fn unwatch(&mut self, path: &Path) -> notify::Result<()> {
        self.update_paths(vec![PathOp::unwatch(path)])
            .map_err(|error| error.source)
    }

    fn update_paths(&mut self, ops: Vec<PathOp>) -> Result<(), UpdatePathsError> {
        let Some(outside) = &mut self.outside else {
            return self.tree.update_paths(ops);
        };
        if self.root.is_none() {
            self.root = ops.first().map(|op| op.as_path().to_path_buf());
        }
        let below = |path: &Path| (self.root.as_ref()).is_none_or(|root| path.starts_with(root));
        let (tree, beyond): (Vec<_>, Vec<_>) =
            (ops.into_iter()).partition(|op| below(op.as_path()));
        // The first failure returns with all that is left.
        if let Err(mut error) = self.tree.update_paths(tree) {
            error.remaining.extend(beyond);
            return Err(error);
        }
        let updated = match beyond.is_empty() {
            true => Ok(()),
            false => outside.update_paths(beyond),
        };
        #[cfg(all(test, target_os = "macos"))]
        self.count_streams();
        updated
    }

    fn configure(&mut self, option: Config) -> notify::Result<bool> {
        let outside =
            (self.outside.as_mut()).map(|outside| outside.watcher.configure(option.clone()));
        Ok(self.tree.configure(option)? & outside.transpose()?.unwrap_or(true))
    }

    fn watched_paths(&self) -> notify::Result<Vec<WatchedPath>> {
        let mut watched = self.tree.watched_paths()?;
        if let Some(outside) = &self.outside {
            watched.extend(outside.watcher.watched_paths()?);
        }
        Ok(watched)
    }

    fn kind() -> WatcherKind {
        W::kind()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::EventKind;
    use notify::event::{CreateKind, Flag};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    fn lost(path: &str) -> Event {
        Event::new(EventKind::Other)
            .set_flag(Flag::Rescan)
            .add_path(PathBuf::from(path))
    }

    #[test]
    fn the_log_keeps_each_path_once_and_a_root_request_covers_the_rest() {
        let log = RescanLog::default();
        log.record(&lost("/w/a"));
        log.record(&lost("/w/a"));
        log.record(&lost("/w/b"));
        assert_eq!(log.0.lock().len(), 2);
        for i in 0..MAX_LOGGED {
            log.record(&lost(&format!("/w/d{i}")));
        }
        let logged = log.0.lock().clone();
        assert_eq!(logged.len(), 1);
        assert!(logged[0].paths.is_empty() && logged[0].need_rescan());
        log.record(&lost("/w/c"));
        assert_eq!(log.0.lock().len(), 1);
    }

    #[test]
    fn building_a_watcher_never_leaves_the_log_installed() {
        let log = RescanLog::default();
        drop(log.install_for_next_watcher());
        assert!(NEXT_LOG.with(|next| next.borrow().is_none()));
    }

    #[test]
    fn every_recrawl_request_survives_the_debouncer_keeping_one() {
        let log = RescanLog::default();
        let forwarded = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&forwarded);
        let mut handler = TapHandler {
            handler: move |event: notify::Result<Event>| seen.lock().push(event.unwrap()),
            log: Some(log.clone()),
        };
        handler.handle_event(Ok(lost("/w/a")));
        handler.handle_event(Ok(Event::new(EventKind::Create(CreateKind::File))));
        handler.handle_event(Ok(lost("/w/b")));
        assert_eq!(forwarded.lock().len(), 3);

        // The debouncer hands over only the latest request.
        let mut batch = vec![DebouncedEvent::new(lost("/w/b"), Instant::now())];
        log.merge_into(&mut batch);
        let paths: Vec<_> = batch.iter().map(|event| event.paths.clone()).collect();
        assert_eq!(paths, [[PathBuf::from("/w/a")], [PathBuf::from("/w/b")]]);

        // A batch without a request leaves the log for the batch that carries it.
        handler.handle_event(Ok(lost("/w/c")));
        let mut plain = vec![DebouncedEvent::new(
            Event::new(EventKind::Create(CreateKind::File)),
            Instant::now(),
        )];
        log.merge_into(&mut plain);
        assert_eq!(plain.len(), 1);
        let mut batch = vec![DebouncedEvent::new(lost("/w/c"), Instant::now())];
        log.merge_into(&mut batch);
        assert_eq!(batch.len(), 1);
    }

    // Of a common dir watched whole only what tells of a repository is passed on.
    #[test]
    fn a_common_dir_tells_of_state_and_refs_not_of_objects() {
        for telling in [
            "",
            "index",
            "HEAD",
            "packed-refs",
            "info",
            "info/exclude",
            "refs/heads/logs/objects",
            "reftable/tables.list",
            "worktrees/wt",
            "worktrees/wt/HEAD",
            "worktrees/wt/reftable/tables.list",
            "modules/lib/HEAD",
            "worktrees/wt/modules/lib/index",
        ] {
            assert!(tells_git_state(Path::new(telling)), "{telling}");
        }
        for noise in [
            "objects/ab/cdef",
            "logs/HEAD",
            "lfs/objects/ab/cd",
            "worktrees/wt/logs/HEAD",
            "modules/lib/objects/ab/cdef",
            "wt/src/main.rs",
        ] {
            assert!(!tells_git_state(Path::new(noise)), "{noise}");
        }
    }

    // A watcher on FSEvents whose stream of a path named `held` starts once the gate opens.
    struct Holding;

    static GATE: Mutex<()> = Mutex::new(());
    static HELD: AtomicBool = AtomicBool::new(false);

    impl Watcher for Holding {
        fn new<F: EventHandler>(_: F, _: Config) -> notify::Result<Self> {
            Ok(Self)
        }
        fn watch(&mut self, _: &Path, _: RecursiveMode) -> notify::Result<()> {
            unreachable!()
        }
        fn unwatch(&mut self, _: &Path) -> notify::Result<()> {
            unreachable!()
        }
        fn update_paths(&mut self, ops: Vec<PathOp>) -> Result<(), UpdatePathsError> {
            if ops.iter().any(|op| op.as_path().ends_with("held")) {
                HELD.store(true, Ordering::SeqCst);
                drop(GATE.lock());
            }
            Ok(())
        }
        fn watched_paths(&self) -> notify::Result<Vec<WatchedPath>> {
            Ok(Vec::new())
        }
        fn kind() -> WatcherKind {
            WatcherKind::Fsevent
        }
    }

    // The system takes its time to start the stream of one index: another one's starts meanwhile.
    #[test]
    fn a_stream_that_hangs_while_it_starts_delays_no_other_index() {
        let watch = |path: &str| {
            let mut watcher = Tapped::<Holding>::new(|_| {}, Config::default()).unwrap();
            watcher.watch(Path::new(path), RecursiveMode::Recursive)
        };
        let gate = GATE.lock();
        std::thread::scope(|scope| {
            scope.spawn(|| watch("/held").unwrap());
            while !HELD.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
            let (started, other) = std::sync::mpsc::channel();
            scope.spawn(move || started.send(watch("/other")).unwrap());
            let other = other.recv_timeout(std::time::Duration::from_secs(10));
            drop(gate);
            other.expect("it waits for the one that hangs").unwrap();
        });
    }

    // Watching one more path outside the tree tells nothing of what happened there before, tells
    // nothing again, and loses nothing of the tree, whose stream runs on.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_path_watched_later_brings_no_change_made_before() {
        use crate::watch::fsevents::{ATTEMPTS, limit};
        use std::time::Duration;
        type Seen = Arc<Mutex<Vec<PathBuf>>>;
        let tmp = tempfile::tempdir().unwrap();
        let root = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let [tree, first, later] = ["tree", "first", "later"].map(|name| root.join(name));
        for dir in [&tree, &first, &later] {
            std::fs::create_dir(dir).unwrap();
        }
        let collector = || {
            let seen = Seen::default();
            let sink = Arc::clone(&seen);
            let handler = move |event: notify::Result<Event>| {
                sink.lock().extend(event.unwrap().paths);
            };
            let watcher = Tapped::<notify::RecommendedWatcher>::new(handler, Config::default());
            (watcher.unwrap(), seen)
        };
        let times =
            |seen: &Seen, path: &Path| (seen.lock().iter()).filter(|known| *known == path).count();
        let within = |time: Duration, seen: &Seen, path: &Path| {
            let begun = Instant::now();
            while times(seen, path) == 0 && begun.elapsed() < time {
                std::thread::sleep(Duration::from_millis(5));
            }
            times(seen, path) > 0
        };
        // FSEvents can lose a change, so a file is written until it is told of.
        let written = |seen: &Seen, path: &Path| {
            let begun = Instant::now();
            loop {
                std::fs::write(path, "").unwrap();
                if within(Duration::from_secs(2), seen, path) {
                    return;
                }
                assert!(
                    begun.elapsed() < limit(Duration::ZERO),
                    "{path:?} never came"
                );
            }
        };
        // Tells when FSEvents has seen what the test wrote, whatever the watcher under test does.
        let (mut witness, witnessed) = collector();
        witness.watch(&root, RecursiveMode::Recursive).unwrap();
        let (mut watcher, seen) = collector();
        watcher.watch(&tree, RecursiveMode::Recursive).unwrap();
        watcher.watch(&first, RecursiveMode::NonRecursive).unwrap();
        let told = first.join("told");
        written(&seen, &told);

        let old: Vec<_> = (0..10).map(|i| later.join(format!("old{i}"))).collect();
        for path in &old {
            written(&witnessed, path);
        }
        // FSEvents tells some changes twice, the second time to every client.
        let before: Vec<_> = old.iter().map(|path| times(&witnessed, path)).collect();
        watcher.watch(&later, RecursiveMode::NonRecursive).unwrap();
        written(&seen, &later.join("new"));
        let repeated: Vec<_> = (old.iter().zip(before))
            .filter(|(path, before)| times(&seen, path) > times(&witnessed, path) - before)
            .collect();
        assert!(repeated.is_empty(), "told of {repeated:?}");
        assert!(
            times(&seen, &told) <= times(&witnessed, &told),
            "told again"
        );

        // Written while the watcher takes a path in.
        for attempt in 0..ATTEMPTS {
            let meanwhile = tree.join(format!("meanwhile{attempt}"));
            let last = root.join(format!("last{attempt}"));
            std::fs::create_dir(&last).unwrap();
            std::fs::write(&meanwhile, "").unwrap();
            watcher.watch(&last, RecursiveMode::NonRecursive).unwrap();
            if within(Duration::from_secs(20), &seen, &meanwhile) {
                return;
            }
            let lost = times(&witnessed, &meanwhile) == 0;
            assert!(lost, "a change made while a path was taken in is lost");
            assert_eq!(streams_of(&tree), 2, "one for the tree and one outside it");
        }
        panic!("FSEvents lost {ATTEMPTS} changes");
    }
}
