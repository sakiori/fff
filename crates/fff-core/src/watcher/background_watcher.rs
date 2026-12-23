use super::git_changes::{GitStateChange, announce_git_state};
use super::ref_watches::RefWatches;
use super::rescan_tap::{RescanLog, Tapped};
use crate::constants::MAX_OVERFLOW_FILES;
use crate::error::Error;
use crate::file_picker::{FFFMode, FilePicker, FilePickerIgnoreOptions};
use crate::rescan_schedule::pause_after_refusals;
use crate::scm::{ScmStatusWorker, ScmWorkspace};
use crate::shared::{SharedFilePicker, SharedFrecency};
use crate::walk::DirHook;
use notify::event::ModifyKind;
use notify::{Config, EventKind, EventKindMask, PathOp, RecursiveMode, Watcher, WatcherKind};
use notify_debouncer_full::{DebounceEventResult, DebouncedEvent, NoCache, new_debouncer_opt};
use parking_lot::Mutex;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};

// The OS-native backend; test and debug builds can poll instead (see `test_poll_interval`).
enum Debouncer {
    Native(notify_debouncer_full::Debouncer<Tapped<notify::RecommendedWatcher>, NoCache>),
    Poll(notify_debouncer_full::Debouncer<Tapped<notify::PollWatcher>, NoCache>),
}

impl Debouncer {
    fn watch(&mut self, path: &Path, mode: RecursiveMode) -> notify::Result<()> {
        #[cfg(test)]
        let _starting = StartGuard::begin(self);
        #[cfg(test)]
        if REFUSED.lock().iter().any(|refused| refused == path) {
            return Err(notify::Error::new(notify::ErrorKind::WatchStartFailed));
        }
        match self {
            Debouncer::Native(debouncer) => debouncer.watch(path, mode),
            Debouncer::Poll(debouncer) => debouncer.watch(path, mode),
        }
    }

    // Applies every op in one update, going on past a failed one, and returns the paths whose watch
    // does not stand. On FSEvents the stream outside the tree starts again (see `Tapped`): refused,
    // it takes in all its paths once a later update starts it.
    fn update(&mut self, mut ops: Vec<PathOp>) -> Failed {
        let Failed {
            mut paths,
            mut refused,
            mut unsure,
        } = Failed::default();
        #[cfg(test)]
        ops.retain(|op| {
            let refused = matches!(op, PathOp::Watch(path, _) if REFUSED.lock().contains(path));
            paths.extend(refused.then(|| op.as_path().to_path_buf()));
            !refused
        });
        #[cfg(test)]
        let _starting = self.starts_stream(&ops).then(|| StartGuard::begin(self));
        while !ops.is_empty() {
            let result = match self {
                Debouncer::Native(debouncer) => debouncer.update_paths(ops),
                Debouncer::Poll(debouncer) => debouncer.update_paths(ops),
            };
            let Err(error) = result else {
                unsure = false;
                break;
            };
            unsure = error.origin.is_some();
            match &error.origin {
                Some(PathOp::Watch(path, _)) => {
                    warn!("Failed to watch {}: {}", path.display(), error.source);
                    paths.push(path.clone());
                }
                // Its directory went, and the backend dropped the watch with it.
                Some(PathOp::Unwatch(path)) => {
                    debug!("Failed to unwatch {}: {}", path.display(), error.source)
                }
                Some(_) => warn!("Failed to update a watched path: {}", error.source),
                None => refused = Some(error.source),
            }
            ops = error.remaining;
        }
        Failed {
            paths,
            refused,
            unsure,
        }
    }

    // Whether FSEvents starts a stream for `ops`.
    #[cfg(test)]
    fn starts_stream(&self, ops: &[PathOp]) -> bool {
        let watched = self.watched_paths().unwrap_or_default();
        let changes = |op: &PathOp| {
            let path = op.as_path();
            let covered = (watched.iter()).any(|(known, mode)| {
                *mode == RecursiveMode::Recursive && known != path && path.starts_with(known)
            });
            let known = watched.iter().any(|(known, _)| known == path);
            !covered && known != matches!(op, PathOp::Watch(..))
        };
        matches!(self, Debouncer::Native(_))
            && <notify::RecommendedWatcher as Watcher>::kind() == WatcherKind::Fsevent
            && ops.iter().any(changes)
    }

    #[cfg(test)]
    fn watched_paths(&self) -> notify::Result<Vec<(PathBuf, RecursiveMode)>> {
        let watched = match self {
            Debouncer::Native(debouncer) => debouncer.watched_paths(),
            Debouncer::Poll(debouncer) => debouncer.watched_paths(),
        }?;
        let pair = |watched: notify::WatchedPath| (watched.path, watched.recursive_mode);
        Ok(watched.into_iter().map(pair).collect())
    }

    fn stop_nonblocking(self) {
        match self {
            Debouncer::Native(debouncer) => debouncer.stop_nonblocking(),
            Debouncer::Poll(debouncer) => debouncer.stop_nonblocking(),
        }
    }
}

// What of an update does not stand.
#[derive(Default)]
struct Failed {
    paths: Vec<PathBuf>,
    // Why FSEvents did not start the stream outside the tree.
    refused: Option<notify::Error>,
    // The last op failed, and notify tells that alone: whether the stream started, it only logs.
    unsure: bool,
}

/// The index's file-system watcher: its owner thread alone starts, changes and stops its streams,
/// walks subscribing only their directories inline. Stopping it never waits.
pub struct BackgroundWatcher {
    watches: Arc<Watches>,
}

// What the watcher's threads share: the way to the owner thread and what it watches for.
pub(crate) struct Watches {
    // Closed when the watcher stops, so the owner thread ends and stops the streams.
    tasks: Mutex<Option<mpsc::Sender<WatchTask>>>,
    // Set when the watcher stops: its streams deliver nothing more, its queued tasks are dropped,
    // and no directory is subscribed any more.
    stopped: Arc<AtomicBool>,
    // The tree's stream where it watches each directory, which walks subscribe inline, as
    // Watchman's crawler adds its inotify watches; held for one subscription at a time.
    directories: Mutex<Option<Debouncer>>,
    recursive: bool,
    // FSEvents takes its time to start a stream, so no walk waits for one there, and one that
    // starts again can lose what changes meanwhile.
    fsevents: bool,
    pub(super) refs: RefWatches,
    // The git dirs this watcher watches, which its walks register: a new watcher starts with
    // none but the own one, so it watches every repository its walk meets.
    pub(crate) git_dirs: Arc<crate::git_dirs::GitDirs>,
    git_status: Arc<dyn ScmStatusWorker>,
    base_path: PathBuf,
    // A rebuild's new watcher tells listeners of no repository until the rebuild announces
    // every one, so each is heard once.
    quiet: AtomicBool,
    // False for an index without Git integration, which follows no repository's state.
    follows_git: bool,
    // Test seam: tasks sent and not yet handled.
    #[cfg(test)]
    queued: AtomicUsize,
}

impl Watches {
    // Listeners are about to hear of the state of the work trees of `states`, which is read again,
    // and of the refs of those of `refs`. What a stream that starts again loses after this moment
    // shows by how a repository looks then.
    pub(super) fn look<'a>(
        &self,
        states: impl IntoIterator<Item = &'a PathBuf>,
        refs: impl IntoIterator<Item = &'a PathBuf>,
    ) {
        if self.fsevents {
            let states: Vec<&PathBuf> = states.into_iter().collect();
            let refs: Vec<&PathBuf> = refs.into_iter().collect();
            self.git_dirs.look(&self.base_path, &states, &refs);
        }
    }

    pub(super) fn send(&self, task: WatchTask) -> bool {
        #[cfg(test)]
        self.queued.fetch_add(1, Ordering::SeqCst);
        let sent = (self.tasks.lock().as_ref()).is_some_and(|tasks| tasks.send(task).is_ok());
        #[cfg(test)]
        if !sent {
            self.queued.fetch_sub(1, Ordering::SeqCst);
        }
        sent
    }

    pub(crate) fn request_git_state(&self, change: GitStateChange) -> bool {
        self.send(match change {
            GitStateChange::Repository(work_tree) => WatchTask::NewRepository(work_tree),
            GitStateChange::Registered(work_tree, git_dir) => {
                WatchTask::WatchRepositories(vec![Met {
                    work_tree,
                    git_dir,
                    done: None,
                }])
            }
            GitStateChange::Head(git_dir, gone) => WatchTask::FollowHead(git_dir, gone),
            GitStateChange::Forgotten => WatchTask::TakeBack,
            GitStateChange::Info(git_dir) => WatchTask::NewGitInfo(git_dir),
        })
    }

    // Whether the owner thread has a task to handle, as a stream restart it runs.
    #[cfg(test)]
    fn busy(&self) -> bool {
        self.queued.load(Ordering::SeqCst) > 0
    }

    // The tasks a leaving owner thread drops count as handled, and none is queued after.
    #[cfg(test)]
    fn drop_queued(&self, tasks: &mpsc::Receiver<WatchTask>, waiting: usize) {
        self.tasks.lock().take();
        let dropped = tasks.try_iter().count() + waiting;
        self.queued.fetch_sub(dropped, Ordering::SeqCst);
    }

    // Sends a task with a reply and waits for it; `None` once the watcher stopped.
    fn ask<R>(&self, task: impl FnOnce(mpsc::Sender<R>) -> WatchTask) -> Option<R> {
        let (reply, answer) = mpsc::channel();
        self.send(task(reply)).then(|| answer.recv().ok()).flatten()
    }

    // The paths the streams watch, as their owner thread reads them within a minute.
    #[cfg(test)]
    fn watched_paths(&self) -> Vec<(PathBuf, RecursiveMode)> {
        let (reply, answer) = mpsc::channel();
        let sent = self.send(WatchTask::Watched(reply));
        let answer = sent.then(|| answer.recv_timeout(Duration::from_secs(60)));
        answer.and_then(Result::ok).unwrap_or_default()
    }
}

// The owner thread, the one actor that holds the streams: every change of what they watch
// reaches it as a task, in order.
struct Owner {
    watches: Arc<Watches>,
    // `None` where the tree is watched per directory: `Watches::directories` holds the stream.
    stream: Option<Debouncer>,
    picker: crate::shared::WeakFilePicker,
    own_work_tree: Option<PathBuf>,
    own_git_dir: Option<PathBuf>,
    lost: Lost,
    // The paths watched for the git state of each git dir. Several may need one path, which is
    // taken back with the last of them.
    held: ahash::AHashMap<PathBuf, Held>,
    // The stream outside the tree did not start: when it is tried again, and how often it was refused.
    refused: Option<(Instant, u32)>,
    // Whether the stream outside the tree started again since the repositories were looked at.
    restarted: bool,
    // The work trees the task in hand found for listeners, each told once when it ends.
    told: Told,
}

#[derive(Default)]
struct Held {
    // See `git_state_watches`; the own repository's stay for as long as the watcher.
    state: Vec<(PathBuf, RecursiveMode)>,
    // Where the ref of its HEAD shows, only while a watch stands there.
    head: Vec<PathBuf>,
}

impl Held {
    fn paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.state.iter().map(|(path, _)| path).chain(&self.head)
    }
}

#[derive(Default)]
struct Told {
    repositories: Vec<PathBuf>,
    refs: Vec<PathBuf>,
}

impl Owner {
    // Until the watcher stops: the tasks still queued then are dropped, and the streams stop.
    fn run(mut self, tasks: mpsc::Receiver<WatchTask>) {
        let mut waiting: std::collections::VecDeque<WatchTask> = Default::default();
        while let Some(mut task) = waiting.pop_front().or_else(|| self.next(&tasks)) {
            waiting.extend(tasks.try_iter());
            // Repositories that wait one behind the other are taken in as one task, which goes
            // through all the known ones once.
            if let WatchTask::WatchRepositories(met) = &mut task {
                while let Some(WatchTask::WatchRepositories(more)) =
                    waiting.pop_front_if(|next| matches!(next, WatchTask::WatchRepositories(_)))
                {
                    met.extend(more);
                    #[cfg(test)]
                    self.watches.queued.fetch_sub(1, Ordering::SeqCst);
                }
            }
            // Once the watcher stopped or its picker was dropped, the thread leaves.
            let Some(picker) = self.live().then(|| self.picker.upgrade()).flatten() else {
                #[cfg(test)]
                self.watches.queued.fetch_sub(1, Ordering::SeqCst);
                break;
            };
            #[cfg(test)]
            let number = handled(&self.watches, &task);
            #[cfg(test)]
            TASK.with(|task| task.set(number));
            // A task that panics leaves what the streams watch unknown, as the index's loop
            // treats a turn: the watcher stops, and the index is rebuilt with a new one.
            let handled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                #[cfg(test)]
                panicking_task(&self.watches.base_path);
                self.watch_at_once(&task, &waiting);
                self.handle(&picker, task);
                self.tell(&picker, waiting.is_empty());
            }));
            #[cfg(test)]
            TASK.with(|task| task.set(0));
            #[cfg(test)]
            self.watches.queued.fetch_sub(1, Ordering::SeqCst);
            if handled.is_err() {
                error!("A task of the watcher's thread panicked; rebuilding with a new watcher");
                self.watches.stopped.store(true, Ordering::Release);
                (self.lost)();
                break;
            }
        }
        #[cfg(test)]
        self.watches.drop_queued(&tasks, waiting.len());
        let directories = self.watches.directories.lock().take();
        (self.stream.take().into_iter())
            .chain(directories)
            .for_each(Debouncer::stop_nonblocking);
    }

    // The next task, or the one to start a refused stream again once that is due.
    fn next(&self, tasks: &mpsc::Receiver<WatchTask>) -> Option<WatchTask> {
        let Some((due, _)) = self.refused else {
            return tasks.recv().ok();
        };
        match tasks.recv_timeout(due.saturating_duration_since(Instant::now())) {
            Ok(task) => Some(task),
            Err(mpsc::RecvTimeoutError::Disconnected) => None,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                #[cfg(test)]
                self.watches.queued.fetch_add(1, Ordering::SeqCst);
                Some(WatchTask::StartAgain)
            }
        }
    }

    // Whether the watcher still runs: a task in flight when it stops tells nobody of it.
    fn live(&self) -> bool {
        !self.watches.stopped.load(Ordering::Acquire)
    }

    // Whether listeners hear of the git state this task found.
    fn tells(&self) -> bool {
        self.live() && !self.watches.quiet.load(Ordering::Acquire)
    }

    // Watches a directory of the tree on its own where the tree is watched per directory.
    fn watch_directory(&mut self, dir: &Path) {
        if let Some(stream) = self.watches.directories.lock().as_mut() {
            let _ = stream.watch(dir, RecursiveMode::NonRecursive);
        }
    }

    fn handle(&mut self, picker: &SharedFilePicker, task: WatchTask) {
        match task {
            WatchTask::NewRepository(work_tree) => {
                self.watch_directory(&work_tree);
                if self.watches.follows_git
                    && let Some(git_dir) = git_dir_of(&work_tree)
                    && self.watches.git_dirs.register(&git_dir, &work_tree)
                {
                    self.watch_repositories(picker, &[(work_tree, git_dir)]);
                }
            }
            WatchTask::WatchRepositories(met) => {
                let (met, done): (Vec<_>, Vec<_>) = (met.into_iter())
                    .map(|met| ((met.work_tree, met.git_dir), met.done))
                    .unzip();
                self.watch_repositories(picker, &met);
                for done in done.into_iter().flatten() {
                    let _ = done.send(());
                }
            }
            WatchTask::FollowHead(git_dir, gone) => self.follow_head(&git_dir, gone.as_deref()),
            WatchTask::TakeBack => self.take_back_forgotten(),
            WatchTask::StartAgain => self.start_again(),
            WatchTask::NewGitInfo(git_dir) => {
                self.watch_new_info(picker, &git_dir);
            }
            WatchTask::SyncRefs(told) => {
                self.watches.refs.reread_storages();
                self.sync_refs(picker, told);
            }
            WatchTask::FollowRefs(done) => {
                self.sync_refs(picker, Vec::new());
                if let Some(done) = done {
                    let _ = done.send(());
                }
            }
            // After every repository the rebuild's walk met, which went before it.
            WatchTask::Announce => {
                self.watches.quiet.store(false, Ordering::Release);
                if let Some(options) =
                    (picker.read().ok()).and_then(|guard| Some(WatcherOptions::of(guard.as_ref()?)))
                {
                    let workdir = (picker.read().ok())
                        .and_then(|guard| Some(guard.as_ref()?.git_root()?.to_path_buf()));
                    let (base_path, git_status) =
                        (&self.watches.base_path, &self.watches.git_status);
                    let git_status = git_status.as_ref();
                    announce_git_state(picker, base_path, &workdir, &options, git_status, None);
                }
            }
            #[cfg(test)]
            WatchTask::Watched(reply) => {
                let directories = self.watches.directories.lock();
                let stream = self.stream.as_ref().or(directories.as_ref());
                let mut paths =
                    (stream.and_then(|stream| stream.watched_paths().ok())).unwrap_or_default();
                paths.sort();
                let _ = reply.send(paths);
            }
        }
    }

    // Returns the paths whose watch does not stand, which are held no longer.
    fn update(&mut self, ops: Vec<PathOp>) -> Vec<PathBuf> {
        let outside = self.watches.fsevents
            && (ops.iter()).any(|op| !op.as_path().starts_with(&self.watches.base_path));
        #[cfg(test)]
        if started_by(&self.watches, self.stream.as_ref(), &ops) {
            started_stream(&self.watches.base_path);
        }
        let Failed {
            paths: failed,
            refused,
            unsure,
        } = if let Some(stream) = self.stream.as_mut() {
            stream.update(ops)
        } else if let Some(directories) = self.watches.directories.lock().as_mut() {
            directories.update(ops)
        } else {
            Failed::default()
        };
        let unsure = outside && unsure;
        if !unsure && (outside || refused.is_some()) {
            #[cfg(test)]
            let refused = (REFUSED_STREAMS.lock().contains(&self.watches.base_path))
                .then(|| notify::Error::new(notify::ErrorKind::WatchStartFailed))
                .or(refused);
            self.started(refused);
        }
        if !failed.is_empty() {
            for held in self.held.values_mut() {
                held.state.retain(|(path, _)| !failed.contains(path));
                held.head.retain(|path| !failed.contains(path));
            }
        }
        // Watching a held path again starts a stream that was refused, or tells why not. It costs
        // nothing while one runs.
        if unsure {
            self.start_again();
        }
        failed
    }

    // The stream outside the tree was started again, or `refused`: it is tried again after a pause.
    fn started(&mut self, refused: Option<notify::Error>) {
        self.restarted = true;
        let before = self.refused;
        self.refused = refused.map(|error| {
            // Tried ahead of its time, as other paths changed: the pause grows no longer for that.
            if let Some(waiting) = before.filter(|(due, _)| Instant::now() < *due) {
                return waiting;
            }
            let times = before.map_or(1, |(_, times)| times + 1);
            let pause = pause_after_refusals(times);
            warn!(
                %error,
                ?pause,
                "The system does not watch the repositories outside {}: changes of their git state \
                 go unseen until it does, and it is asked again after a pause",
                self.watches.base_path.display()
            );
            (Instant::now() + pause, times)
        });
    }

    // Any path of a stream that does not run, watched again, starts it with all of them.
    fn start_again(&mut self) {
        let base_path = &self.watches.base_path;
        let outside = (self.held.values().flat_map(|held| &held.state))
            .find(|(path, _)| !path.starts_with(base_path) && path.exists());
        match outside.cloned() {
            Some(watch) => drop(self.update(vec![watch_op(watch)])),
            None => self.refused = None,
        }
    }

    // Whether a git dir or a ref listener needs the watch of `path` itself.
    fn needed(&self, path: &Path) -> bool {
        (self.held.values().flat_map(Held::paths)).any(|known| known == path)
            || self.watches.refs.watches(path)
    }

    // Whether the tree's watch, or a recursive one of git state, tells what happens in `dir`.
    fn covered(&self, dir: &Path) -> bool {
        self.watches.recursive && dir.starts_with(&self.watches.base_path)
            || (self.held.values()).any(|held| recursively_in(&held.state, dir))
    }

    // Whether the index follows the repository of `git_dir`: one that went, or another worktree's
    // whose files show beside those of a followed one, gets no watch.
    fn follows(&self, git_dir: &Path) -> bool {
        (self.watches.git_dirs.work_tree(git_dir)).is_some_and(|work_tree| {
            work_tree.starts_with(&self.watches.base_path)
                || self.own_work_tree.as_ref() == Some(&work_tree)
        })
    }

    // A walk meets repositories faster than FSEvents starts a stream: those that wait are watched
    // with the one in hand, so the stream they share starts again once.
    fn watch_at_once(&mut self, task: &WatchTask, waiting: &std::collections::VecDeque<WatchTask>) {
        if !self.watches.fsevents || !matches!(task, WatchTask::WatchRepositories(_)) {
            return;
        }
        let met: Vec<PathBuf> = (std::iter::once(task).chain(waiting))
            .filter_map(|task| match task {
                WatchTask::WatchRepositories(met) => Some(met),
                _ => None,
            })
            .flatten()
            .map(|met| met.git_dir.clone())
            .filter(|git_dir| !self.held.contains_key(git_dir) && self.follows(git_dir))
            .collect();
        self.watch_states(&met);
    }

    // Watches what the git state of a repository still lacks, and returns whether a watch was
    // added.
    fn watch_state(&mut self, git_dir: &Path) -> bool {
        self.watch_states(&[git_dir.to_path_buf()])
    }

    fn watch_states(&mut self, git_dirs: &[PathBuf]) -> bool {
        let mut ops = Vec::new();
        let mut added = Vec::new();
        for git_dir in git_dirs {
            let new = self.lacking(git_dir, &mut ops);
            ops.extend(new.iter().cloned().map(watch_op));
            added.extend(new);
        }
        if ops.is_empty() {
            return false;
        }
        let failed = self.update(ops);
        added.iter().any(|(path, _)| !failed.contains(path))
    }

    // What to watch for the git state of a repository, held from now on. What it needs no more goes
    // to `ops`.
    fn lacking(&mut self, git_dir: &Path, ops: &mut Vec<PathOp>) -> Vec<(PathBuf, RecursiveMode)> {
        // The own repository's stand from the start.
        let own = self.own_git_dir.as_deref() == Some(git_dir);
        if own && !self.watches.fsevents
            || self.watches.recursive && git_dir.starts_with(&self.watches.base_path)
        {
            return Vec::new();
        }
        let wanted =
            git_state_watches(git_dir, &self.watches.base_path, self.watches.fsevents, own);
        if (self.held.get(git_dir)).is_some_and(|held| held.state == wanted) {
            return Vec::new();
        }
        let mut new = wanted.clone();
        new.retain(|(path, _)| !self.needed(path));
        let held = self.held.entry(git_dir.to_path_buf()).or_default();
        let before = std::mem::replace(&mut held.state, wanted);
        ops.extend(self.take_back(before.into_iter().map(|(path, _)| path)));
        new
    }

    // Takes back what of `paths` nothing needs any more. A walk's own watch of a directory in the
    // tree stays, as that of a bare repository's `refs` is.
    fn take_back(&self, paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathOp> {
        let walked =
            |path: &Path| path.starts_with(&self.watches.base_path) && !super::is_git_file(path);
        (paths.into_iter())
            .filter(|path| !self.needed(path) && !walked(path))
            .map(PathOp::unwatch)
            .collect()
    }

    // The directories whose refs need no watch of their own. On FSEvents the one path of a repository
    // takes them in, or will once its task is handled.
    fn watched_whole(&self) -> ahash::AHashSet<PathBuf> {
        let watched = (self.held.values().flat_map(|held| &held.state))
            .filter(|(_, mode)| *mode == RecursiveMode::Recursive)
            .map(|(path, _)| path.clone());
        let base_path = &self.watches.base_path;
        let known = (self.watches.fsevents.then(|| self.watches.git_dirs.all()))
            .into_iter()
            .flatten()
            .filter(|known| known.work_tree.starts_with(base_path))
            .map(|known| known.common_dir)
            .filter(|common_dir| !base_path.starts_with(common_dir));
        watched.chain(known).collect()
    }

    // The changes of the ref watches. A path that a git dir needs too stays watched for it.
    fn plan_refs(
        &mut self,
        picker: &SharedFilePicker,
        renew: &ahash::AHashSet<PathBuf>,
    ) -> super::ref_watches::RefPlan {
        // Known repositories without a watch yet, as those whose task waits.
        if self.watches.fsevents {
            let waiting: Vec<PathBuf> = (self.watches.git_dirs.all().into_iter())
                .map(|known| known.git_dir)
                .filter(|git_dir| !self.held.contains_key(git_dir) && self.follows(git_dir))
                .collect();
            self.watch_states(&waiting);
        }
        // Read once the plan has read the repositories, as a walk registers more meanwhile.
        let whole = std::cell::OnceCell::new();
        let held = |dir: &Path| {
            let whole = whole.get_or_init(|| self.watched_whole());
            dir.ancestors().any(|dir| whole.contains(dir))
        };
        let mut plan = self.watches.refs.plan_beside(picker, renew, held);
        let kept: Vec<PathBuf> = (plan.ops.iter())
            .filter(|op| matches!(op, PathOp::Unwatch(_)) && self.needed(op.as_path()))
            .map(|op| op.as_path().to_path_buf())
            .collect();
        (plan.ops).extend(kept.into_iter().map(PathOp::watch_non_recursive));
        // Their listeners know their refs as they are now.
        self.watches.look([], &plan.followed);
        plan
    }

    // Repositories went: what only they needed is watched no longer.
    fn take_back_forgotten(&mut self) {
        let gone: Vec<PathBuf> = (self.held.keys())
            .filter(|git_dir| self.own_git_dir.as_ref() != Some(git_dir))
            .filter(|git_dir| self.watches.git_dirs.work_tree(git_dir).is_none())
            .cloned()
            .collect();
        let held: Vec<PathBuf> = (gone.iter())
            .filter_map(|git_dir| self.held.remove(git_dir))
            .flat_map(|held| held.paths().cloned().collect::<Vec<_>>())
            .collect();
        let ops = self.take_back(once_each(held));
        if !ops.is_empty() {
            self.update(ops);
        }
    }

    // What the repositories outside the tree lost while their stream started again: the state and
    // the refs of those that look otherwise than when their listeners last heard of them. A stream that
    // was refused goes on from the last event it told, so a change made meanwhile is told twice, by
    // its look and by its event: that costs a listener one more read of the status or the refs.
    fn tell_unseen(&mut self) {
        for unseen in self.watches.git_dirs.look_again(&self.watches.base_path) {
            let work_tree: PathBuf = unseen.work_tree.components().collect();
            if unseen.state {
                if self.own_work_tree.as_ref() == Some(&unseen.work_tree) {
                    self.watches.git_status.request_full_rescan();
                }
                self.told.repositories.push(work_tree.clone());
            }
            if unseen.refs {
                self.told.refs.push(work_tree);
            }
        }
    }

    // Watches the git state of walked repositories, each a work tree and its git dir, unless covered,
    // with their followed refs, and announces them, as `git init` to `git add` outrun a walk; a first
    // scan has none to hear it.
    fn watch_repositories(&mut self, picker: &SharedFilePicker, met: &[(PathBuf, PathBuf)]) {
        // A git dir created again lost its watches with the old one.
        let git_dirs: ahash::AHashSet<PathBuf> =
            met.iter().map(|(_, git_dir)| git_dir.clone()).collect();
        let lost = |path: &Path| path.ancestors().any(|dir| git_dirs.contains(dir));
        for held in self.held.values_mut() {
            held.state.retain(|(path, _)| !lost(path));
            held.head.retain(|path| !lost(path));
        }
        let followed: Vec<PathBuf> = (git_dirs.iter())
            .filter(|git_dir| self.follows(git_dir))
            .cloned()
            .collect();
        self.watch_states(&followed);
        // So did its refs; a linked worktree shares its main repository's.
        let mut renew = git_dirs;
        renew.retain(|git_dir| super::common_dir_of(git_dir) == *git_dir);
        let refs = self.plan_refs(picker, &renew);
        if !refs.ops.is_empty() {
            self.update(refs.ops);
        }
        for git_dir in &followed {
            self.watch_head(git_dir);
        }
        let work_trees = met.iter().map(|(work_tree, _)| work_tree);
        (self.watches).look(work_trees.clone(), &refs.appeared);
        self.told.repositories.extend(work_trees.cloned());
        self.told.refs.extend(refs.appeared);
    }

    // Watches where the ref of a repository's HEAD shows, nearer to it as its directories appear,
    // and no longer where it showed before. Returns whether a watch was added: the ref may have
    // moved before it. One that failed is tried again the next time.
    fn watch_head(&mut self, git_dir: &Path) -> bool {
        let watches = Arc::clone(&self.watches);
        let watch = |dirs: &[PathBuf]| -> Vec<PathOp> {
            dirs.iter().map(PathOp::watch_non_recursive).collect()
        };
        if !self.follows(git_dir) {
            return false;
        }
        let mut added = self.watch_state(git_dir);
        let mut refused: Vec<PathBuf> = Vec::new();
        loop {
            let mut wanted = watches.git_dirs.head_dirs(git_dir);
            wanted.retain(|dir| !self.covered(dir));
            wanted.sort_unstable();
            wanted.dedup();
            let held = self.held.entry(git_dir.to_path_buf()).or_default();
            if held.head == wanted {
                return added;
            }
            let before = std::mem::take(&mut held.head);
            let mut new = wanted.clone();
            new.retain(|dir| !before.contains(dir) && !self.needed(dir));
            if new.iter().any(|dir| refused.contains(dir)) {
                self.held.entry(git_dir.to_path_buf()).or_default().head = before;
                return added;
            }
            self.held.entry(git_dir.to_path_buf()).or_default().head = wanted.clone();
            let mut ops = self.take_back(before.iter().cloned());
            ops.extend(watch(&new));
            let failed = self.update(ops);
            if !failed.is_empty() {
                // Nearer to the ref none stands, so the ones before stay.
                wanted.retain(|dir| !failed.contains(dir));
                let mut back = before;
                back.retain(|dir| !wanted.contains(dir));
                let lost = self.update(watch(&back));
                back.retain(|dir| !lost.contains(dir));
                wanted.extend(back);
                self.held.entry(git_dir.to_path_buf()).or_default().head = wanted;
            }
            added |= new.iter().any(|dir| !failed.contains(dir));
            refused.extend(failed);
        }
    }

    // HEAD names another ref, or a directory on the way to its ref came or went, as `gone` did.
    fn follow_head(&mut self, git_dir: &Path, gone: Option<&Path>) {
        if let Some(gone) = gone {
            let mut went = Vec::new();
            for held in self.held.values_mut() {
                went.extend((held.head.iter().filter(|dir| dir.starts_with(gone))).cloned());
                held.head.retain(|dir| !dir.starts_with(gone));
            }
            let ops = self.take_back(once_each(went));
            if !ops.is_empty() {
                self.update(ops);
            }
        }
        if !self.watch_head(git_dir) {
            return;
        }
        let Some(work_tree) = self.watches.git_dirs.work_tree(git_dir) else {
            return;
        };
        self.watches.look([&work_tree], []);
        if self.own_work_tree.as_ref() == Some(&work_tree) {
            self.watches.git_status.request_full_rescan();
        }
        self.told.repositories.push(work_tree);
    }

    // Brings the ref watches in line with the ref listeners, which hear of each work tree whose
    // refs appeared or that `told` names.
    fn sync_refs(&mut self, picker: &SharedFilePicker, told: Vec<PathBuf>) {
        let plan = self.plan_refs(picker, &Default::default());
        if !plan.ops.is_empty() {
            self.update(plan.ops);
        }
        self.watches.look([], &plan.appeared);
        self.told.refs.extend(told.into_iter().chain(plan.appeared));
    }

    // Tells listeners once of each work tree the task found, unless the watcher stopped or is
    // quiet. All repositories are looked at again after the `last` task that waits, not after each.
    fn tell(&mut self, picker: &SharedFilePicker, last: bool) {
        if last && std::mem::take(&mut self.restarted) {
            self.tell_unseen();
        }
        let Told { repositories, refs } = std::mem::take(&mut self.told);
        if !self.tells() {
            return;
        }
        for work_tree in once_each(repositories) {
            picker.notify_repository_change(&work_tree);
        }
        for work_tree in once_each(refs) {
            picker.notify_ref_change(&work_tree);
        }
    }

    // Watches a git dir's `info` that appeared after the git dir was watched; its exclude file,
    // maybe written before the watch, is checked as if changed, which applies its rules.
    fn watch_new_info(&mut self, picker: &SharedFilePicker, git_dir: &Path) {
        let info = git_dir.join("info");
        let sharing: Vec<PathBuf> = (self.watches.git_dirs.all().into_iter())
            .filter(|known| known.common_dir == git_dir || known.git_dir == git_dir)
            .map(|known| known.git_dir)
            .collect();
        // One path takes in all of a repository on FSEvents, also of one whose task waits.
        if self.watches.fsevents {
            let followed = sharing.iter().filter(|git_dir| self.follows(git_dir));
            let followed: Vec<PathBuf> = followed.cloned().collect();
            self.watch_states(&followed);
        }
        if !self.covered(&info)
            && (self.update(vec![PathOp::watch_non_recursive(info.clone())])).is_empty()
        {
            for git_dir in sharing {
                let held = self.held.entry(git_dir).or_default();
                held.state.push((info.clone(), RecursiveMode::NonRecursive));
            }
        }
        let exclude = info.join("exclude");
        if self.live() && exclude.is_file() {
            let event = notify::Event::new(EventKind::Modify(ModifyKind::Any)).add_path(exclude);
            let event = DebouncedEvent::new(event, std::time::Instant::now());
            let _ = picker.submit_events(None, vec![event]);
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct WatcherOptions {
    pub(crate) mode: FFFMode,
    pub(crate) follow_symlinks: bool,
    pub(crate) ignore_options: FilePickerIgnoreOptions,
    pub(crate) enable_fs_root_scanning: bool,
    pub(crate) enable_home_dir_scanning: bool,
}

impl WatcherOptions {
    pub(crate) fn of(picker: &FilePicker) -> Self {
        Self {
            mode: picker.mode(),
            follow_symlinks: picker.follows_symlinks(),
            ignore_options: picker.ignore_options().clone(),
            enable_fs_root_scanning: picker.fs_root_scanning_enabled(),
            enable_home_dir_scanning: picker.home_dir_scanning_enabled(),
        }
    }
}

pub(super) enum WatchTask {
    /// A `.git` appeared in this directory, which the walk had already reached.
    NewRepository(PathBuf),
    /// A walk met these repositories, or a change of their state told of them, which registered their
    /// git dirs.
    WatchRepositories(Vec<Met>),
    /// The HEAD of this git dir names another ref, or a directory on the way to its ref appeared,
    /// or went, as the one named did.
    FollowHead(PathBuf, Option<PathBuf>),
    /// Repositories were forgotten: what is watched for them alone is taken back.
    TakeBack,
    /// FSEvents refused the stream outside the tree some time ago.
    StartAgain,
    /// This git dir gained its `info`, which holds its exclude file.
    NewGitInfo(PathBuf),
    /// A ref store or its format may have changed: the ref watches follow, and ref listeners
    /// hear of these work trees with those whose refs appeared.
    SyncRefs(Vec<PathBuf>),
    /// The ref listeners or the git dirs they may follow changed: the ref watches follow, then
    /// `done` hears.
    FollowRefs(Option<mpsc::Sender<()>>),
    /// The rebuild that installed this watcher is published: listeners hear of every repository.
    Announce,
    #[cfg(test)]
    Watched(mpsc::Sender<Vec<(PathBuf, RecursiveMode)>>),
}

/// A repository a walk met; `done` hears once it is watched.
pub(super) struct Met {
    work_tree: PathBuf,
    git_dir: PathBuf,
    done: Option<mpsc::Sender<()>>,
}

const DEBOUNCE_TIMEOUT: Duration = Duration::from_millis(50);
/// More affected paths than this in one batch aggregate into the directories they changed.
pub(crate) const MAX_BATCH_PATHS: usize = MAX_OVERFLOW_FILES * 4;
// Per-directory subscriptions stop after this many failures in a row.
const MAX_CONSECUTIVE_WATCH_FAILURES: usize = 16;

// The loop hears from the owner thread once the watcher is installed, or could not be, and
// once it was lost to a task that panicked.
pub(crate) type Installed = Box<dyn FnOnce(Result<BackgroundWatcher, Error>) + Send>;
pub(crate) type Lost = Box<dyn Fn() + Send>;

impl BackgroundWatcher {
    // Starts the owner thread, which creates the streams and hands the watcher to `installed`;
    // false when the thread cannot start.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start(
        base_path: PathBuf,
        git: Option<ScmWorkspace>,
        shared_picker: &SharedFilePicker,
        options: WatcherOptions,
        scm_status_worker: Arc<dyn ScmStatusWorker>,
        trace_span: tracing::Span,
        quiet: bool,
        installed: Installed,
        lost: Lost,
    ) -> bool {
        let picker = shared_picker.weaken();
        let spawned = std::thread::Builder::new()
            .name("fff-watcher-own".into())
            .spawn(move || {
                #[cfg(test)]
                OWNER_ROOT.with(|root| *root.borrow_mut() = Some(base_path.clone()));
                // The run loops of its streams take its priority, the scans' pool's.
                crate::parallelism::pin_user_initiated();
                let _g = trace_span.enter();
                let Some(shared_picker) = picker.upgrade() else {
                    return;
                };
                let git_workdir = git.as_ref().map(|git| git.workdir.clone());
                let (tasks, task_receiver) = mpsc::channel::<WatchTask>();
                // A setup that panics fails as any other, so the initial scan goes on without it.
                let created = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    Self::create(
                        &base_path,
                        git.as_ref(),
                        &shared_picker,
                        &options,
                        scm_status_worker,
                        tasks,
                        quiet,
                    )
                }))
                .unwrap_or_else(|_| {
                    error!("Setting up the watcher panicked");
                    Err(Error::ThreadPanic)
                });
                match created {
                    Ok((watcher, stream, failed)) => {
                        let mut owner = Owner {
                            watches: watcher.watches(),
                            stream,
                            picker: shared_picker.weaken(),
                            own_work_tree: git_workdir,
                            own_git_dir: git.as_ref().map(own_git_dir),
                            lost,
                            held: ahash::AHashMap::new(),
                            refused: None,
                            restarted: false,
                            told: Told::default(),
                        };
                        if let (Some(git), Some(git_dir)) = (&git, owner.own_git_dir.clone()) {
                            let held = owner.held.entry(git_dir.clone()).or_default();
                            held.state = own_watches(git, &base_path, fsevents(&base_path));
                            owner.watch_head(&git_dir);
                            owner.watches.look([&git.workdir], [&git.workdir]);
                        }
                        if let Some(error) = failed.refused {
                            owner.started(Some(error));
                        }
                        drop(shared_picker);
                        installed(Ok(watcher));
                        owner.run(task_receiver);
                    }
                    Err(e) => {
                        drop(shared_picker);
                        installed(Err(e));
                    }
                }
                info!("Background watcher is stopped");
            });
        spawned
            .inspect_err(|e| error!(?e, "Failed to start the watcher's thread"))
            .is_ok()
    }

    fn create(
        base_path: &Path,
        git: Option<&ScmWorkspace>,
        shared_picker: &SharedFilePicker,
        options: &WatcherOptions,
        scm_status_worker: Arc<dyn ScmStatusWorker>,
        tasks: mpsc::Sender<WatchTask>,
        quiet: bool,
    ) -> Result<(Self, Option<Debouncer>, Failed), Error> {
        info!(
            "Initializing background watcher for path: {}, mode: {:?}",
            base_path.display(),
            options.mode,
        );

        // Root and home watching are error prone; consumers must opt in explicitly.
        crate::path_utils::validate_base_path(
            base_path,
            options.enable_fs_root_scanning,
            options.enable_home_dir_scanning,
        )?;

        // macOS: one recursive FSEvents stream for the tree, and one that all paths outside it
        // share (see `Tapped`). Each change of a stream's paths starts it again, so a path per
        // directory is no option.
        // Yes we pay for filtering events on handler phase but it is usable
        //
        // Windows doesn't seem to have a hard cap, but in practice non recursive watching
        // does a way worse job and often looses events which is not an option for us.
        //
        // Linux keeps the per-dir NonRecursive strategy: inotify has no
        // kernel-level watcher recursion, so we have to manually watch every single interested
        // directory for watch events which is in practice stable and fast if system has enough
        // spare watcher (configurable by the user, usually 100k - 1m)
        let use_recursive = recursive_watch(base_path);

        let poll_interval = test_poll_interval(base_path);
        let fsevents = fsevents(base_path);
        // Each change of the paths outside the tree starts their FSEvents stream again, so ref
        // watches, which come and go with their listeners, stay there once added.
        let follows_git = !options.ignore_options.disable_git;
        let refs = RefWatches::new(base_path, use_recursive, git, fsevents, follows_git);
        // The own git dir is watched from the start, so a walk reaching the work tree finds it
        // known, and watches it anew only once it was created again.
        let git_dirs = Arc::new(crate::git_dirs::GitDirs::default());
        if let Some(git) = git {
            git_dirs.register(&own_git_dir(git), &git.workdir);
        }

        let stopped = Arc::new(AtomicBool::new(false));
        let mut stream = match poll_interval {
            None => Debouncer::Native(Self::create_debouncer(shared_picker, &stopped, None)?),
            Some(interval) => {
                info!(?interval, "File watcher uses the polling backend");
                Debouncer::Poll(Self::create_debouncer(
                    shared_picker,
                    &stopped,
                    Some(interval),
                )?)
            }
        };

        if use_recursive {
            stream.watch(base_path, RecursiveMode::Recursive)?;
            info!(
                "File watcher initialized with single recursive watch on {}",
                base_path.display(),
            );
        } else {
            // Scans subscribe every directory they walk through `dir_hook`.
            stream.watch(base_path, RecursiveMode::NonRecursive)?;
            info!(
                "File watcher initialized with per-directory watches on {}",
                base_path.display(),
            );
        }
        // The .git directory is excluded from the file list but we still need to observe
        // changes that affect git status (staging, committing, branch switches, merges, etc).
        // The own git dir may lie outside the tree, as a linked worktree's does.
        let own_git = git
            .map(|git| own_watches(git, base_path, fsevents))
            .unwrap_or_default();
        let held = |dir: &Path| recursively_in(&own_git, dir);
        let own_refs = refs.own_targets(shared_picker, held);
        let mut own_git: Vec<PathOp> = own_git.into_iter().map(watch_op).collect();
        own_git.extend(own_refs);
        let covered = |dir: &Path| use_recursive && dir.starts_with(base_path);
        own_git.retain(|op| !covered(op.as_path()));
        let failed = stream.update(own_git);
        #[cfg(test)]
        started_stream(base_path);

        info!("Background file watcher initialized successfully");

        let (stream, directories) = match use_recursive {
            true => (Some(stream), None),
            false => (None, Some(stream)),
        };
        let watches = Arc::new(Watches {
            tasks: Mutex::new(Some(tasks)),
            stopped,
            directories: Mutex::new(directories),
            recursive: use_recursive,
            fsevents,
            refs,
            git_dirs,
            git_status: scm_status_worker,
            base_path: base_path.to_path_buf(),
            quiet: AtomicBool::new(quiet),
            follows_git,
            #[cfg(test)]
            queued: AtomicUsize::new(0),
        });
        Ok((Self { watches }, stream, failed))
    }

    fn create_debouncer<W: notify::Watcher>(
        shared_picker: &SharedFilePicker,
        stopped: &Arc<AtomicBool>,
        poll_interval: Option<Duration>,
    ) -> Result<notify_debouncer_full::Debouncer<W, NoCache>, Error> {
        let config = poll_interval
            .map_or_else(Config::default, |interval| {
                Config::default().with_poll_interval(interval)
            })
            .with_follow_symlinks(false)
            // only the actual modification events, ignore the open syscals that we can generate by
            // our own grep calls and preview window rendering
            .with_event_kinds(EventKindMask::CORE);

        let file_picker = shared_picker.weaken();
        let stopped = Arc::clone(stopped);
        // The debouncer keeps one pending recrawl request: the tap keeps every one.
        let rescans = RescanLog::default();
        let installed = rescans.install_for_next_watcher();
        let debouncer = new_debouncer_opt(
            notify_debouncer_full::Config::default()
                .with_timeout(DEBOUNCE_TIMEOUT)
                .with_tick_rate(DEBOUNCE_TIMEOUT / 2)
                .with_notify_config(config),
            move |result: DebounceEventResult| match result {
                Ok(mut events) => {
                    rescans.merge_into(&mut events);
                    if stopped.load(Ordering::Acquire) {
                        return;
                    }
                    let Some(file_picker) = file_picker.upgrade() else {
                        return;
                    };
                    // Held for a running scan, or applied on the index's writer. Waiting for it
                    // is the backpressure: the debouncer merges what arrives meanwhile.
                    let submitted = file_picker.submit_events(None, events);
                    drop(file_picker);
                    if let Some(done) = submitted {
                        let _ = done.recv();
                    }
                }
                Err(errors) => {
                    error!("File watcher errors: {:?}", errors);
                }
            },
            // There is an issue with recommended cache implementation on macos
            // it keeps track of all the files added to the watcher which is not a problem
            // for us because any rename to the file will anyway require the removing from the
            // ordedred index and adding it back with the new name
            NoCache::new(),
        );
        drop(installed);

        Ok(debouncer?)
    }

    /// Signal the watcher to shut down without blocking on its worker
    /// threads. Safe to call from any context, including while holding
    /// the [`SharedFilePicker`] write lock.
    pub fn stop(&mut self) {
        self.watches.stopped.store(true, Ordering::Release);
        // Closing the owner thread's queue wakes it, and it stops the streams.
        self.watches.tasks.lock().take();
        info!("Background file watcher stop signaled");
    }

    /// Runs for each directory a walk reaches: subscribes it unless one recursive watch
    /// covers the tree, and watches the git state of a repository it holds.
    pub(crate) fn dir_hook(&self) -> Option<DirHook> {
        Some(DirSubscriptions::hook(&self.watches))
    }

    // Test seam: a watcher with no thread, no stream and no git watches of its walks, which
    // holds a registry of git dirs.
    #[cfg(test)]
    pub(crate) fn unstarted(base_path: &Path) -> Self {
        let watches = Watches {
            tasks: Mutex::new(None),
            stopped: Arc::default(),
            directories: Mutex::new(None),
            recursive: false,
            fsevents: false,
            refs: RefWatches::new(base_path, false, None, false, true),
            git_dirs: Arc::default(),
            git_status: crate::scm::ScmBackend::configured().create_worker(Arc::default()),
            base_path: base_path.to_path_buf(),
            quiet: AtomicBool::new(false),
            follows_git: false,
            #[cfg(test)]
            queued: AtomicUsize::new(0),
        };
        Self {
            watches: Arc::new(watches),
        }
    }

    // Has listeners hear of every repository the watcher follows, after what it was asked before.
    pub(crate) fn announce(&self) {
        self.send(WatchTask::Announce);
    }

    // Changes the watched paths off the picker lock, as the ref listeners need.
    pub(crate) fn watches(&self) -> Arc<Watches> {
        Arc::clone(&self.watches)
    }

    pub(super) fn send(&self, task: WatchTask) -> bool {
        self.watches.send(task)
    }

    // Has the owner thread bring the ref watches in line with the ref listeners; `done` hears.
    pub(crate) fn follow_refs(&self, done: mpsc::Sender<()>) -> bool {
        self.send(WatchTask::FollowRefs(Some(done)))
    }
}

impl Drop for BackgroundWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

// Applies changes to `paths` reported by a program exactly as watcher events for them, on the
// index's loop in order with the watcher's. Returns false when a scan holds them.
pub(crate) fn apply_reported_changes(
    shared_picker: &SharedFilePicker,
    shared_frecency: SharedFrecency,
    paths: Vec<PathBuf>,
) -> bool {
    let now = std::time::Instant::now();
    let events = (paths.into_iter())
        .map(|path| {
            let event = notify::Event::new(EventKind::Modify(ModifyKind::Any)).add_path(path);
            DebouncedEvent::new(event, now)
        })
        .collect();
    match shared_picker.submit_events(Some(shared_frecency), events) {
        None => true,
        // Dropped unapplied when the index was replaced meanwhile.
        Some(done) => done.recv().unwrap_or(false),
    }
}

// Test seam: watchers use notify's polling backend instead of the OS event service, so
// tests check the event handling without depending on how promptly the OS delivers
// events. Tests set `FFF_TEST_POLL_WATCHER_MS` to an interval in milliseconds or
// register their roots with `poll_watcher_for`. Release builds outside tests always
// use the native backend.
#[cfg(any(test, debug_assertions))]
fn test_poll_interval(base_path: &Path) -> Option<Duration> {
    #[cfg(test)]
    if NATIVE_ROOTS.lock().iter().any(|root| root == base_path) {
        return None;
    }
    if POLLED_ROOTS.lock().iter().any(|root| root == base_path) {
        return Some(Duration::from_millis(25));
    }
    let interval = std::env::var("FFF_TEST_POLL_WATCHER_MS").ok()?;
    match interval.parse() {
        Ok(millis) => Some(Duration::from_millis(millis)),
        Err(e) => {
            warn!(?e, %interval, "Ignoring FFF_TEST_POLL_WATCHER_MS");
            None
        }
    }
}

#[cfg(not(any(test, debug_assertions)))]
fn test_poll_interval(_base_path: &Path) -> Option<Duration> {
    None
}

#[cfg(any(test, debug_assertions))]
static POLLED_ROOTS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

// Roots whose watchers tests of native backends start natively, whatever the variable says.
#[cfg(test)]
static NATIVE_ROOTS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

// Test seam: streams of a root start this much later, as FSEvents' when its daemon is slow.
#[cfg(test)]
static SLOW_STARTS: Mutex<Vec<(PathBuf, Duration)>> = Mutex::new(Vec::new());

#[cfg(test)]
pub(crate) fn slow_stream_starts_for(root: &Path, delay: Duration) {
    SLOW_STARTS.lock().push((root.to_path_buf(), delay));
}

// Test seam: when each start of a root's native streams by its owner thread began and ended. The
// time inside is the backend's: FSEvents' daemon registers concurrent streams one at a time.
#[cfg(test)]
static STARTS: Mutex<Vec<Starting>> = Mutex::new(Vec::new());

#[cfg(test)]
struct Starting {
    root: PathBuf,
    began: std::time::Instant,
    ended: Option<std::time::Instant>,
}

#[cfg(test)]
thread_local! {
    // The root whose streams this thread, an owner thread, starts.
    static OWNER_ROOT: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

// Ends the start it names when dropped, also on a way out by an error.
#[cfg(test)]
struct StartGuard(Option<usize>);

#[cfg(test)]
impl StartGuard {
    // Times a start or restart of a native stream on an owner thread, and nothing elsewhere.
    fn begin(debouncer: &Debouncer) -> Self {
        let root = OWNER_ROOT.with(|root| root.borrow().clone());
        let Some(root) = root.filter(|_| matches!(debouncer, Debouncer::Native(_))) else {
            return Self(None);
        };
        let mut starts = STARTS.lock();
        starts.push(Starting {
            root,
            began: std::time::Instant::now(),
            ended: None,
        });
        Self(Some(starts.len() - 1))
    }
}

#[cfg(test)]
impl Drop for StartGuard {
    fn drop(&mut self) {
        if let Some(at) = self.0 {
            STARTS.lock()[at].ended = Some(std::time::Instant::now());
        }
    }
}

// How many starts of a root's native streams began.
#[cfg(test)]
pub(crate) fn stream_starts(root: &Path) -> usize {
    (STARTS.lock().iter())
        .filter(|start| start.root == root)
        .count()
}

// Whether `done` holds within `limit` of the product's time past `from`. The backend's time, up to
// 120 s, is that of a start under way at `from` and of the first `starts` the product needs after.
#[cfg(test)]
pub(crate) fn within_product_time(
    root: &Path,
    from: std::time::Instant,
    limit: Duration,
    starts: usize,
    mut done: impl FnMut() -> bool,
) -> bool {
    let backend_limit = Duration::from_secs(120);
    loop {
        if done() {
            return true;
        }
        let now = std::time::Instant::now();
        let backend: Duration = {
            let all = STARTS.lock();
            let running = |start: &&Starting| start.ended.is_none_or(|ended| ended > from);
            let mine = (all.iter())
                .filter(|start| start.root == root)
                .filter(running);
            let (under_way, begun): (Vec<_>, Vec<_>) = mine.partition(|start| start.began < from);
            (under_way.into_iter().chain(begun.into_iter().take(starts)))
                .map(|start| {
                    let (began, ended) = (start.began.max(from), start.ended.unwrap_or(now));
                    ended.saturating_duration_since(began)
                })
                .sum()
        };
        assert!(
            backend < backend_limit,
            "the backend spent {backend:?} starting the streams of {}",
            root.display()
        );
        if now.saturating_duration_since(from) >= limit + backend {
            return done();
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

// Test seam: the watches of these paths fail, as at the system's limit.
#[cfg(test)]
pub(crate) static REFUSED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

// Test seam: the stream outside the tree of each of these roots is refused.
#[cfg(test)]
static REFUSED_STREAMS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

// Test seam: paths at or below these never reach the index from a stream, as when FSEvents loses
// their events; whether anything is left of an event.
#[cfg(test)]
static UNDELIVERED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

#[cfg(test)]
pub(super) fn deliverable(event: &mut notify::Event) -> bool {
    let undelivered = UNDELIVERED.lock();
    let had = !event.paths.is_empty();
    (event.paths).retain(|path| !undelivered.iter().any(|hidden| path.starts_with(hidden)));
    !had || !event.paths.is_empty()
}

// Test seam: each task of the owner threads, in order.
#[cfg(test)]
static HANDLED: Mutex<Vec<Handled>> = Mutex::new(Vec::new());

#[cfg(test)]
struct Handled {
    task: usize,
    watcher: usize,
    root: PathBuf,
    kind: &'static str,
}

#[cfg(all(test, target_os = "macos"))]
fn tasks_handled(root: &Path) -> usize {
    (HANDLED.lock().iter())
        .filter(|handled| handled.root == root)
        .count()
}

// Test seam: a task of an owner thread, the watcher it served and the work trees it told
// repository and ref listeners of.
#[cfg(test)]
pub(crate) struct TaskTold {
    pub(crate) task: usize,
    pub(crate) watcher: usize,
    pub(crate) kind: &'static str,
    pub(crate) repositories: Vec<PathBuf>,
    pub(crate) refs: Vec<PathBuf>,
}

// The tasks of `root`'s owner threads numbered above `since`, in order.
#[cfg(test)]
pub(crate) fn tasks_told(root: &Path, since: usize) -> Vec<TaskTold> {
    let handled: Vec<_> = (HANDLED.lock().iter())
        .filter(|handled| handled.root == root && handled.task > since)
        .map(|handled| (handled.task, handled.watcher, handled.kind))
        .collect();
    let told = |told: &Mutex<Vec<(usize, PathBuf)>>, task: usize| -> Vec<PathBuf> {
        (told.lock().iter())
            .filter(|(known, _)| *known == task)
            .map(|(_, work_tree)| work_tree.clone())
            .collect()
    };
    (handled.into_iter())
        .map(|(task, watcher, kind)| TaskTold {
            task,
            watcher,
            kind,
            repositories: told(&REPOSITORIES_TOLD, task),
            refs: told(&REFS_TOLD, task),
        })
        .collect()
}

#[cfg(test)]
pub(crate) fn tasks_started() -> usize {
    TASKS.load(Ordering::SeqCst)
}

#[cfg(test)]
fn handled(watches: &Arc<Watches>, task: &WatchTask) -> usize {
    let number = TASKS.fetch_add(1, Ordering::SeqCst) + 1;
    let kind = match task {
        WatchTask::NewRepository(_) => "NewRepository",
        WatchTask::WatchRepositories(_) => "WatchRepositories",
        WatchTask::FollowHead(..) => "FollowHead",
        WatchTask::TakeBack => "TakeBack",
        WatchTask::StartAgain => "StartAgain",
        WatchTask::NewGitInfo(_) => "NewGitInfo",
        // An announcement's, which names the work trees it announced.
        WatchTask::SyncRefs(told) if !told.is_empty() => "SyncRefs naming",
        WatchTask::SyncRefs(_) => "SyncRefs",
        WatchTask::FollowRefs(_) => "FollowRefs",
        WatchTask::Announce => "Announce",
        WatchTask::Watched(_) => "Watched",
    };
    HANDLED.lock().push(Handled {
        task: number,
        watcher: Arc::as_ptr(watches) as usize,
        root: watches.base_path.clone(),
        kind,
    });
    number
}

// Test seam: the repository and ref notifications each task of an owner thread made, by task.
#[cfg(test)]
static TASKS: AtomicUsize = AtomicUsize::new(0);

#[cfg(test)]
static REPOSITORIES_TOLD: Mutex<Vec<(usize, PathBuf)>> = Mutex::new(Vec::new());

#[cfg(test)]
static REFS_TOLD: Mutex<Vec<(usize, PathBuf)>> = Mutex::new(Vec::new());

#[cfg(test)]
thread_local! {
    static TASK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn repository_told(work_tree: &Path) {
    told_in_task(&REPOSITORIES_TOLD, work_tree);
}

#[cfg(test)]
pub(crate) fn ref_told(work_tree: &Path) {
    told_in_task(&REFS_TOLD, work_tree);
}

#[cfg(test)]
fn told_in_task(told: &Mutex<Vec<(usize, PathBuf)>>, work_tree: &Path) {
    let task = TASK.with(std::cell::Cell::get);
    if task != 0 {
        told.lock().push((task, work_tree.to_path_buf()));
    }
}

// Test seam: the next task of a root's owner thread panics.
#[cfg(test)]
static PANICKING_TASKS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

#[cfg(test)]
pub(crate) fn panicking_task_for(root: &Path) {
    PANICKING_TASKS.lock().push(root.to_path_buf());
}

#[cfg(test)]
fn panicking_task(base_path: &Path) {
    let mut panicking = PANICKING_TASKS.lock();
    if let Some(at) = panicking.iter().position(|root| root == base_path) {
        panicking.remove(at);
        drop(panicking);
        panic!("a task of the watcher's thread failed halfway");
    }
}

// Test seam: setting up a root's streams panics.
#[cfg(test)]
static PANICKING_STARTS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

#[cfg(test)]
pub(crate) fn panicking_stream_starts_for(root: &Path) {
    PANICKING_STARTS.lock().push(root.to_path_buf());
}

#[cfg(test)]
fn started_by(watches: &Watches, stream: Option<&Debouncer>, ops: &[PathOp]) -> bool {
    let directories = watches.directories.lock();
    (stream.or(directories.as_ref())).is_some_and(|stream| stream.starts_stream(ops))
}

#[cfg(test)]
fn started_stream(base_path: &Path) {
    if PANICKING_STARTS.lock().iter().any(|root| root == base_path) {
        panic!("starting the streams failed halfway");
    }
    let delay =
        (SLOW_STARTS.lock().iter()).find_map(|(root, delay)| (root == base_path).then_some(*delay));
    if let Some(delay) = delay {
        std::thread::sleep(delay);
    }
}

// Roots whose watchers tests start with a watch per directory, as on Linux, on any platform.
#[cfg(test)]
static PER_DIRECTORY_ROOTS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

#[cfg(all(test, target_os = "macos"))]
pub(crate) fn native_watcher_for(root: &Path) {
    NATIVE_ROOTS.lock().push(root.to_path_buf());
}

#[cfg(test)]
pub(crate) fn watch_per_directory_for(root: &Path) {
    PER_DIRECTORY_ROOTS.lock().push(root.to_path_buf());
}

fn recursive_watch(_base_path: &Path) -> bool {
    #[cfg(test)]
    if PER_DIRECTORY_ROOTS
        .lock()
        .iter()
        .any(|root| root == _base_path)
    {
        return false;
    }
    cfg!(any(target_os = "macos", target_os = "windows"))
}

/// Test seam: watchers started later for `root` in this process poll instead of
/// using OS events. Debug and test builds only.
#[cfg(any(test, debug_assertions))]
#[doc(hidden)]
pub fn poll_watcher_for(root: &Path) {
    let root = crate::path_utils::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    POLLED_ROOTS.lock().push(root);
}

// Subscribes directories one at a time as a walk reaches them, inline, and has the owner thread
// watch the git state of the repositories among them, which walks skip.
struct DirSubscriptions {
    watches: Arc<Watches>,
    watched: AtomicUsize,
    consecutive_failures: AtomicUsize,
}

impl DirSubscriptions {
    fn hook(watches: &Arc<Watches>) -> DirHook {
        let subscriptions = Self {
            watches: Arc::clone(watches),
            watched: AtomicUsize::new(0),
            consecutive_failures: AtomicUsize::new(0),
        };
        Arc::new(move |dir: &Path| subscriptions.reach(dir))
    }

    fn reach(&self, dir: &Path) {
        if !self.watches.recursive {
            self.subscribe(dir);
        }
        if self.watches.follows_git {
            self.watch_git_state(dir);
        }
    }

    // A directory is subscribed before it is read, as Watchman's crawler does. Once the watcher
    // stopped, nothing is.
    fn subscribe(&self, dir: &Path) {
        if self.consecutive_failures.load(Ordering::Relaxed) >= MAX_CONSECUTIVE_WATCH_FAILURES {
            return;
        }
        let mut directories = self.watches.directories.lock();
        if self.watches.stopped.load(Ordering::Acquire) {
            return;
        }
        let Some(stream) = directories.as_mut() else {
            return;
        };
        match stream.watch(dir, RecursiveMode::NonRecursive) {
            Ok(()) => {
                self.watched.fetch_add(1, Ordering::Relaxed);
                self.consecutive_failures.store(0, Ordering::Relaxed);
            }
            Err(e) => {
                let failures = self.consecutive_failures.fetch_add(1, Ordering::Relaxed) + 1;
                if failures <= 4 {
                    warn!("Failed to watch directory {}: {}", dir.display(), e);
                }
                if failures == MAX_CONSECUTIVE_WATCH_FAILURES {
                    warn!(
                        consecutive_failures = failures,
                        watched = self.watched.load(Ordering::Relaxed),
                        "Giving up setting file watcher for all the directories. Check if your system has enough fs watchers limit."
                    );
                }
            }
        }
    }

    // Records work tree `dir`'s git dir and watches it if new or replaced, never again, as a
    // polling snapshot loses what changed since; the walk waits unless streams start slowly.
    fn watch_git_state(&self, dir: &Path) {
        let Some(git_dir) = git_dir_of(dir) else {
            return;
        };
        if !self.watches.git_dirs.register(&git_dir, dir) {
            return;
        }
        let work_tree = dir.to_path_buf();
        let met = |done| {
            WatchTask::WatchRepositories(vec![Met {
                work_tree,
                git_dir,
                done,
            }])
        };
        if self.watches.fsevents {
            self.watches.send(met(None));
        } else {
            self.watches.ask(|done| met(Some(done)));
        }
    }
}

impl Drop for DirSubscriptions {
    fn drop(&mut self) {
        debug!(
            watched = *self.watched.get_mut(),
            "Directory watches registered"
        );
    }
}

// The work trees in path order, each once.
fn once_each(work_trees: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut work_trees: Vec<PathBuf> = (work_trees.into_iter())
        .map(|work_tree| work_tree.components().collect())
        .collect();
    work_trees.sort_unstable();
    work_trees.dedup();
    work_trees
}

// Whether `dir` is a git dir by its shape.
pub(crate) fn is_git_dir(dir: &Path) -> bool {
    dir.join("HEAD").is_file() && (dir.join("objects").is_dir() || dir.join("commondir").is_file())
}

// Whether one of `watches` tells all that happens in `dir`.
fn recursively_in(watches: &[(PathBuf, RecursiveMode)], dir: &Path) -> bool {
    (watches.iter()).any(|(path, mode)| *mode == RecursiveMode::Recursive && dir.starts_with(path))
}

fn watch_op((path, mode): (PathBuf, RecursiveMode)) -> PathOp {
    PathOp::Watch(path, notify::WatchPathConfig::new(mode))
}

// Whether FSEvents watches the index of `base_path`.
fn fsevents(base_path: &Path) -> bool {
    test_poll_interval(base_path).is_none()
        && <notify::RecommendedWatcher as Watcher>::kind() == WatcherKind::Fsevent
}

// What is watched for the git state of a repository, beside where HEAD's ref shows (`GitDirs`): its
// git dir, and in its common dir `info`, whose exclude file holds rules for its whole work tree.
// On FSEvents the whole common dir as one path, of which `Tapped` passes on what tells of a
// repository: each change of the paths starts the stream again, and no branch or worktree brings one.
fn git_state_watches(
    git_dir: &Path,
    base_path: &Path,
    fsevents: bool,
    with_common_dir: bool,
) -> Vec<(PathBuf, RecursiveMode)> {
    let common_dir = super::common_dir_of(git_dir);
    // A bare repository may hold its worktrees, the tree among them, which has its own stream.
    if fsevents && !base_path.starts_with(&common_dir) {
        return vec![(common_dir, RecursiveMode::Recursive)];
    }
    let mut dirs = vec![git_dir.to_path_buf(), common_dir.join("info")];
    if with_common_dir && common_dir.components().ne(git_dir.components()) {
        dirs.push(common_dir);
    }
    dirs.retain(|dir| dir.is_dir());
    let flat = |dir| (dir, RecursiveMode::NonRecursive);
    dirs.into_iter().map(flat).collect()
}

// The index's own repository's. A linked worktree's `info`, created later in its main repository's
// git dir, appears there: that git dir is watched too, ref listeners or not.
fn own_watches(
    git: &ScmWorkspace,
    base_path: &Path,
    fsevents: bool,
) -> Vec<(PathBuf, RecursiveMode)> {
    git_state_watches(&git.metadata, base_path, fsevents, true)
}

// The git dir the index's own repository is registered by, which a `.git` symlink only leads to.
fn own_git_dir(git: &ScmWorkspace) -> PathBuf {
    git_dir_of(&git.workdir).unwrap_or_else(|| git.metadata.clone())
}

// The git dir of a repository whose work tree is `dir`: its `.git` directory, or the one
// its `.git` file names.
pub(crate) fn git_dir_of(dir: &Path) -> Option<PathBuf> {
    let dot_git = dir.join(".git");
    let metadata = dot_git.symlink_metadata().ok()?;
    if metadata.is_dir() {
        return Some(dot_git);
    }
    if !metadata.is_file() {
        return None;
    }
    let content = String::from_utf8(crate::stat::read_regular(&dot_git)?).ok()?;
    let target = content.strip_prefix("gitdir:")?.trim();
    crate::path_utils::canonicalize(dir.join(target)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_picker::{FilePicker, FilePickerOptions};
    use crate::watch::{WatchEvent, WatchEventKind, WatchOptions};
    use notify::Event;
    use notify::event::{CreateKind, DataChange, ModifyKind, RemoveKind};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    #[test]
    fn overflow_admission_is_bounded_without_rejecting_existing_files() {
        let tmp = tempfile::tempdir().unwrap();
        let base = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let mut picker = FilePicker::new(FilePickerOptions {
            base_path: base.to_string_lossy().into_owned(),
            watch: false,
            ..Default::default()
        })
        .unwrap();
        picker.collect_files().unwrap();

        for i in 0..MAX_OVERFLOW_FILES {
            let path = base.join(format!("file-{i}.txt"));
            std::fs::write(&path, "initial").unwrap();
            assert!(picker.handle_create_or_modify(&path).is_some());
        }
        let extra = base.join("extra.txt");
        std::fs::write(&extra, "extra").unwrap();
        assert!(picker.add_new_file(&extra).is_none());
        assert_eq!(picker.get_overflow_files().len(), MAX_OVERFLOW_FILES);

        let existing = base.join("file-0.txt");
        std::fs::write(&existing, "modified content").unwrap();
        assert!(picker.handle_create_or_modify(&existing).is_some());
        assert_eq!(picker.get_overflow_files().len(), MAX_OVERFLOW_FILES);
    }

    #[test]
    fn new_directory_overflow_rescans_every_file() {
        let tmp = tempfile::tempdir().unwrap();
        let base = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let shared_picker = SharedFilePicker::default();
        let mut picker = FilePicker::new(FilePickerOptions {
            base_path: base.to_string_lossy().into_owned(),
            watch: false,
            ..Default::default()
        })
        .unwrap();
        picker.collect_files().unwrap();
        *shared_picker.write().unwrap() = Some(picker);
        shared_picker.rebase_watches(&base);
        let (sender, receiver) = mpsc::channel::<Vec<WatchEvent>>();
        shared_picker
            .watch_registry()
            .subscribe(
                &base,
                "**",
                WatchOptions::default(),
                Box::new(move |_, events| {
                    let _ = sender.send(events.to_vec());
                }),
            )
            .unwrap();

        let dir = base.join("new-directory");
        std::fs::create_dir(&dir).unwrap();
        for i in 0..MAX_OVERFLOW_FILES * 2 {
            std::fs::write(dir.join(format!("file-{i}.txt")), "content").unwrap();
        }
        let created = Event::new(EventKind::Create(CreateKind::Folder)).add_path(dir.clone());
        shared_picker.feed(None, vec![DebouncedEvent::new(created, Instant::now())]);
        // Past the capacity none of its files is read or reported: the rescan that takes them in
        // tells subscribers once its index is in place.
        let mut reported = Vec::new();
        loop {
            let events = receiver.recv_timeout(Duration::from_secs(10)).unwrap();
            if let Some(rescan) = events.iter().find(|e| e.kind == WatchEventKind::Rescan) {
                assert_eq!(rescan.path, base);
                break;
            }
            reported.extend(events);
        }
        assert!(reported.is_empty(), "{reported:?}");
        assert!(shared_picker.wait_for_indexing_complete(Duration::from_secs(10)));
        let guard = shared_picker.read().unwrap();
        let picker = guard.as_ref().unwrap();
        for i in 0..MAX_OVERFLOW_FILES * 2 {
            assert!(
                picker
                    .get_file_by_path(dir.join(format!("file-{i}.txt")))
                    .is_some()
            );
        }
        assert_eq!(picker.get_overflow_files().len(), 0);
    }

    #[test]
    fn replacement_batch_emits_one_modified_event() {
        let tmp = tempfile::tempdir().unwrap();
        let base = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let path = base.join("file.txt");
        std::fs::write(&path, "before").unwrap();
        let (shared_picker, receiver) = subscribed_picker(&base);

        std::fs::write(&path, "after").unwrap();
        apply(
            &shared_picker,
            &base,
            vec![
                EventKind::Remove(RemoveKind::File),
                EventKind::Create(CreateKind::File),
                EventKind::Modify(ModifyKind::Data(DataChange::Content)),
            ],
            &path,
        );

        let received = receiver.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].path, path);
        assert_eq!(received[0].kind, WatchEventKind::Modified);
    }

    // Events of one path split across batches report each applied transition once.
    #[test]
    fn replacement_split_across_batches_emits_removed_then_created() {
        let tmp = tempfile::tempdir().unwrap();
        let base = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let path = base.join("file.txt");
        std::fs::write(&path, "before").unwrap();
        let (shared_picker, receiver) = subscribed_picker(&base);
        let next = || receiver.recv_timeout(Duration::from_secs(1)).unwrap();

        std::fs::remove_file(&path).unwrap();
        apply(
            &shared_picker,
            &base,
            vec![EventKind::Remove(RemoveKind::File)],
            &path,
        );
        assert_eq!(next()[0].kind, WatchEventKind::Removed);

        // A repeated removal of an already removed file is not a transition.
        apply(
            &shared_picker,
            &base,
            vec![EventKind::Remove(RemoveKind::File)],
            &path,
        );
        std::fs::write(&path, "after").unwrap();
        apply(
            &shared_picker,
            &base,
            vec![EventKind::Create(CreateKind::File)],
            &path,
        );
        let received = next();
        assert_eq!(received.len(), 1, "{received:?}");
        assert_eq!(received[0].kind, WatchEventKind::Created);
    }

    #[cfg(any(feature = "libgit2", feature = "gitoxide"))]
    #[test]
    fn dotgit_status_filter_matches_worktree_state_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let status = std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(tmp.path())
            .status()
            .unwrap();
        assert!(status.success());
        let workspace = crate::scm::ScmWorkspace::discover(tmp.path()).unwrap();
        let git_dir = workspace.metadata.clone();
        let opened = workspace.open().unwrap();
        let repo = Some(super::super::repository::Repo {
            workspace: &workspace,
            repo: &opened,
        });
        use crate::watch::git_changes::{
            affects_worktree_state, is_dotgit_change_affecting_status,
        };

        // A linked worktree's operation in progress is its own, not the main checkout's.
        for nested in [
            "worktrees/wt/MERGE_HEAD",
            "worktrees/wt/CHERRY_PICK_HEAD",
            "x/REVERT_HEAD",
        ] {
            assert!(!affects_worktree_state(Path::new(nested)), "{nested}");
        }
        let affecting = ["index", "index.lock", "HEAD", "MERGE_HEAD"];
        for p in affecting {
            assert!(
                is_dotgit_change_affecting_status(&git_dir.join(p), repo),
                "{p} must trigger a git status rescan"
            );
        }

        // Refs (fetch/push/tags), HEAD's own followed apart, logs and commit scratch files must not.
        let non_affecting = [
            "logs/HEAD",
            "refs/heads/main",
            "refs/heads/main.lock",
            "logs/refs/remotes/origin/main",
            "COMMIT_EDITMSG",
            "packed-refs",
        ];
        for p in non_affecting {
            assert!(
                !is_dotgit_change_affecting_status(&git_dir.join(p), repo),
                "{p} must NOT trigger a git status rescan"
            );
        }

        // Worktree paths outside .git never match.
        assert!(!is_dotgit_change_affecting_status(
            &tmp.path().join("src/main.rs"),
            repo
        ));
        assert!(!is_dotgit_change_affecting_status(
            &git_dir.join("index"),
            None
        ));
    }

    #[test]
    fn removed_repositories_are_forgotten_until_they_return() {
        let tmp = tempfile::tempdir().unwrap();
        let base = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let inner = base.join("inner");
        let worktree = base.join("worktree");
        git2::Repository::init(&inner).unwrap();
        std::fs::create_dir(&worktree).unwrap();
        let (shared_picker, _events) = subscribed_picker(&base);
        // The registry is the installed watcher's.
        (shared_picker.write().unwrap().as_mut().unwrap()).background_watcher =
            Some(BackgroundWatcher::unstarted(&base));
        let linked = base.join("main/.git/worktrees/worktree");
        assert!(shared_picker.register_git_dir(&inner.join(".git"), &inner));
        assert!(shared_picker.register_git_dir(&linked, &worktree));
        let removed = |path: &Path| {
            let event = Event::new(EventKind::Remove(notify::event::RemoveKind::Folder))
                .add_path(path.to_path_buf());
            crate::watch::apply_events(
                &shared_picker,
                &WatcherOptions::default(),
                None,
                None,
                vec![DebouncedEvent::new(event, Instant::now())],
            );
            // Listeners hear on the dispatch thread.
            shared_picker.watch_registry().wait_for_dispatch();
        };
        // A repository's git dir that still exists is kept.
        removed(&inner.join(".git/index.lock"));
        assert!(
            shared_picker
                .registered_git_dir(&inner.join(".git/index"))
                .is_some()
        );
        std::fs::remove_dir_all(&inner).unwrap();
        removed(&inner);
        assert!(
            shared_picker
                .registered_git_dir(&inner.join(".git/index"))
                .is_none()
        );
        // A linked worktree goes with its work tree, wherever its git dir lies.
        std::fs::remove_dir_all(&worktree).unwrap();
        removed(&worktree);
        assert!(
            shared_picker
                .registered_git_dir(&linked.join("index"))
                .is_none()
        );
        // Once back, it is recorded, and so watched, again.
        git2::Repository::init(&inner).unwrap();
        assert!(shared_picker.register_git_dir(&inner.join(".git"), &inner));
        assert!(!shared_picker.register_git_dir(&inner.join(".git"), &inner));
        // Gone and back before any batch saw it go: another directory at the same path.
        std::fs::remove_dir_all(inner.join(".git")).unwrap();
        git2::Repository::init(&inner).unwrap();
        assert!(shared_picker.register_git_dir(&inner.join(".git"), &inner));

        // A removal event forgets it although the path is back, so a file system that hands
        // the new directory the old one's identity cannot hide the change; another event on a
        // path that exists does not.
        let changed = |path: &Path| {
            let event =
                Event::new(EventKind::Modify(notify::event::ModifyKind::Any)).add_path(path.into());
            crate::watch::apply_events(
                &shared_picker,
                &WatcherOptions::default(),
                None,
                None,
                vec![DebouncedEvent::new(event, Instant::now())],
            );
            // Listeners hear on the dispatch thread.
            shared_picker.watch_registry().wait_for_dispatch();
        };
        changed(&inner);
        assert!(
            shared_picker
                .registered_git_dir(&inner.join(".git/index"))
                .is_some()
        );
        removed(&inner);
        assert!(
            shared_picker
                .registered_git_dir(&inner.join(".git/index"))
                .is_none()
        );
        assert!(shared_picker.register_git_dir(&inner.join(".git"), &inner));
        removed(&inner.join(".git"));
        assert!(
            shared_picker
                .registered_git_dir(&inner.join(".git/index"))
                .is_none()
        );
    }

    #[test]
    fn repository_listeners_hear_git_state_changes_only() {
        let tmp = tempfile::tempdir().unwrap();
        let base = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let repo = git2::Repository::init(&base).unwrap();
        let workdir = Some(base.clone());
        std::fs::write(base.join("file.txt"), "a").unwrap();
        let (shared_picker, _events) = subscribed_picker(&base);
        let (sender, heard) = mpsc::channel::<PathBuf>();
        let _subscription = shared_picker
            .subscribe_repository_state(move |root| sender.send(root.to_path_buf()).unwrap());
        let handle = |path: PathBuf| {
            let event =
                Event::new(EventKind::Modify(notify::event::ModifyKind::Any)).add_path(path);
            crate::watch::apply_events(
                &shared_picker,
                &WatcherOptions::default(),
                workdir.as_deref(),
                None,
                vec![DebouncedEvent::new(event, Instant::now())],
            );
            // Listeners hear on the dispatch thread.
            shared_picker.watch_registry().wait_for_dispatch();
        };
        handle(base.join("file.txt"));
        handle(repo.path().join("refs/heads/main"));
        assert!(
            heard.try_recv().is_err(),
            "a file or a ref change is no git state change"
        );
        handle(repo.path().join("index"));
        assert_eq!(heard.try_recv().unwrap(), base);

        // A repository nested in the index is told apart by its own root.
        let inner = base.join("inner");
        git2::Repository::init(&inner).unwrap();
        handle(inner.join(".git/refs/heads/main"));
        assert!(
            heard.try_recv().is_err(),
            "a ref change is no git state change"
        );
        handle(inner.join(".git/index"));
        assert_eq!(heard.try_recv().unwrap(), inner);
        assert!(
            heard.try_recv().is_err(),
            "the outer repository did not change"
        );

        // Git dirs inside `.git`: a linked worktree's and a submodule's, named by work tree.
        let signature = git2::Signature::now("fff", "fff@example.invalid").unwrap();
        let tree = repo
            .find_tree(repo.index().unwrap().write_tree().unwrap())
            .unwrap();
        repo.commit(Some("HEAD"), &signature, &signature, "init", &tree, &[])
            .unwrap();
        repo.worktree("wt", &base.join("wt"), None).unwrap();
        handle(repo.path().join("worktrees/wt/index"));
        assert_eq!(heard.try_recv().unwrap(), base.join("wt"));
        let mut options = git2::RepositoryInitOptions::new();
        options.workdir_path(&base.join("sub")).no_dotgit_dir(true);
        git2::Repository::init_opts(repo.path().join("modules/sub"), &options).unwrap();
        handle(repo.path().join("modules/sub/HEAD"));
        assert_eq!(heard.try_recv().unwrap(), base.join("sub"));
        assert!(heard.try_recv().is_err());
    }

    // An index without Git integration follows no repository: git state changes and new
    // repositories inside it are not heard, and no walk records a git dir.
    #[test]
    fn an_index_without_git_follows_no_repository_state() {
        let tmp = tempfile::tempdir().unwrap();
        let base = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let inner = base.join("inner");
        git2::Repository::init(&inner).unwrap();
        std::fs::write(inner.join("file.txt"), "a").unwrap();
        let (shared_picker, _events) = subscribed_picker(&base);
        let (sender, heard) = mpsc::channel::<PathBuf>();
        let _subscription = shared_picker
            .subscribe_repository_state(move |root| sender.send(root.to_path_buf()).unwrap());
        let handle = |options: &WatcherOptions, path: PathBuf| {
            let event =
                Event::new(EventKind::Modify(notify::event::ModifyKind::Any)).add_path(path);
            crate::watch::apply_events(
                &shared_picker,
                options,
                None,
                None,
                vec![DebouncedEvent::new(event, Instant::now())],
            );
            // Listeners hear on the dispatch thread.
            shared_picker.watch_registry().wait_for_dispatch();
        };
        let without_git = WatcherOptions {
            ignore_options: FilePickerIgnoreOptions {
                disable_git: true,
                ..Default::default()
            },
            ..Default::default()
        };
        handle(&without_git, inner.join(".git/index"));
        assert!(
            heard.try_recv().is_err(),
            "an index without git heard git state"
        );
        handle(&WatcherOptions::default(), inner.join(".git/index"));
        assert_eq!(heard.try_recv().unwrap(), inner);
        // Only the zlob walker builds an index without Git integration.
        #[cfg(feature = "zlob")]
        walk_records_no_git_dir(&base, &inner, without_git.ignore_options);
    }

    #[cfg(feature = "zlob")]
    fn walk_records_no_git_dir(base: &Path, inner: &Path, ignore: FilePickerIgnoreOptions) {
        poll_watcher_for(base);
        let shared_picker = SharedFilePicker::default();
        FilePicker::new_with_shared_state_and_ignore_options(
            shared_picker.clone(),
            SharedFrecency::noop(),
            FilePickerOptions {
                base_path: base.to_string_lossy().into_owned(),
                enable_content_indexing: false,
                watch: true,
                ..Default::default()
            },
            ignore,
        )
        .unwrap();
        assert!(shared_picker.wait_for_scan(Duration::from_secs(30)));
        assert!(shared_picker.wait_for_watcher(Duration::from_secs(30)));
        assert!(
            shared_picker
                .registered_git_dir(&inner.join(".git/index"))
                .is_none()
        );
    }

    #[test]
    fn ref_listeners_hear_the_refs_and_heads_of_the_work_trees_of_their_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let base = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let repo = git2::Repository::init(&base).unwrap();
        std::fs::create_dir(base.join("src")).unwrap();
        std::fs::write(base.join("src/file.txt"), "a").unwrap();
        commit(&repo);
        repo.worktree("wt", &base.join("wt"), None).unwrap();
        let git_dir = crate::path_utils::canonicalize(repo.path()).unwrap();
        let (shared_picker, workdir) = polled_picker(&base);
        let (state_sender, state) = mpsc::channel::<PathBuf>();
        let _state = shared_picker
            .subscribe_repository_state(move |root| state_sender.send(root.to_path_buf()).unwrap());
        let handle = |path: PathBuf| modified(&shared_picker, &base, &workdir, path);
        let (sender, heard) = mpsc::channel::<PathBuf>();
        let subscription = shared_picker
            .subscribe_ref_changes(&base, move |root| sender.send(root.to_path_buf()).unwrap());
        let (src_sender, src_heard) = mpsc::channel::<PathBuf>();
        let _src = shared_picker.subscribe_ref_changes(&base.join("src"), move |root| {
            src_sender.send(root.to_path_buf()).unwrap()
        });

        // Branches live in the common dir, which both work trees share.
        for changed in [
            "refs/heads/main",
            "refs/heads/feature/nested",
            "refs/tags/v1",
            "refs/remotes/origin/main",
            "packed-refs",
        ] {
            handle(git_dir.join(changed));
            assert_eq!(drain(&heard), [base.clone(), base.join("wt")], "{changed}");
            assert_eq!(
                drain(&src_heard),
                [base.as_path()],
                "{changed} below the work tree"
            );
        }
        assert!(
            drain(&state).is_empty(),
            "a ref change is no git state change"
        );

        // HEAD belongs to one work tree, and stays a git state change.
        handle(git_dir.join("HEAD"));
        assert_eq!(drain(&heard), [base.as_path()]);
        handle(git_dir.join("worktrees/wt/HEAD"));
        assert_eq!(drain(&heard), [base.join("wt")]);
        assert!(
            drain(&src_heard) == [base.as_path(), base.as_path()],
            "src is not in the linked worktree, so its own work tree stands for it"
        );
        assert_eq!(drain(&state), [base.clone(), base.join("wt")]);

        // Upstreams and remotes are shared; a worktree's own config is its own.
        handle(git_dir.join("config"));
        assert_eq!(drain(&heard), [base.clone(), base.join("wt")]);
        handle(git_dir.join("worktrees/wt/config.worktree"));
        assert_eq!(drain(&heard), [base.join("wt")]);
        handle(git_dir.join("config.worktree"));
        assert_eq!(drain(&heard), [base.as_path()]);
        drain(&src_heard);

        for unrelated in [
            "config.lock",
            "refs/heads/main.lock",
            "packed-refs.lock",
            "HEAD.lock",
            "refs/stash",
            "refs/notes/commits",
            "FETCH_HEAD",
            "ORIG_HEAD",
            "logs/HEAD",
            "logs/refs/heads/main",
        ] {
            handle(git_dir.join(unrelated));
            assert!(drain(&heard).is_empty(), "{unrelated} is no ref change");
        }
        handle(base.join("refs/heads/main"));
        assert!(drain(&heard).is_empty(), "a project's own refs folder");

        drop(subscription);
        handle(git_dir.join("refs/heads/main"));
        assert!(drain(&heard).is_empty(), "a dropped listener hears nothing");
        assert_eq!(
            drain(&src_heard),
            [base.as_path()],
            "the other one still does"
        );
    }

    #[test]
    fn an_outside_common_dir_watched_for_refs_is_no_git_state() {
        let tmp = tempfile::tempdir().unwrap();
        let root = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let main = root.join("main");
        let repo = git2::Repository::init(&main).unwrap();
        std::fs::write(main.join("file.txt"), "a").unwrap();
        commit(&repo);
        repo.worktree("linked", &root.join("linked"), None).unwrap();
        let main_git_dir = crate::path_utils::canonicalize(repo.path()).unwrap();
        let base = root.join("linked");
        let (shared_picker, workdir) = polled_picker(&base);
        let (state_sender, state) = mpsc::channel::<PathBuf>();
        let _state = shared_picker
            .subscribe_repository_state(move |root| state_sender.send(root.to_path_buf()).unwrap());
        let (sender, heard) = mpsc::channel::<PathBuf>();
        let _refs = shared_picker
            .subscribe_ref_changes(&base, move |root| sender.send(root.to_path_buf()).unwrap());
        let handle = |path: PathBuf| modified(&shared_picker, &base, &workdir, path);

        // The main checkout's own state, seen only because its common dir holds the refs.
        handle(main_git_dir.join("index"));
        handle(main_git_dir.join("HEAD"));
        assert!(drain(&state).is_empty());
        assert!(
            drain(&heard).is_empty(),
            "the main checkout's HEAD is its own"
        );
        assert!(
            (shared_picker.registered_git_dirs().iter()).all(|known| known.git_dir != main_git_dir),
            "the main repository is no repository of the index"
        );

        handle(main_git_dir.join("refs/heads/other"));
        assert_eq!(drain(&heard), [base.as_path()]);
        // HEAD is both kinds of event, and both spell the work tree as one path does.
        handle(main_git_dir.join("worktrees/linked/HEAD"));
        let spelled = |heard: Vec<PathBuf>| {
            (heard.iter())
                .map(|root| root.as_os_str().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(spelled(drain(&heard)), [base.as_os_str()]);
        assert_eq!(spelled(drain(&state)), [base.as_os_str()]);
    }

    #[test]
    fn the_own_git_dir_is_known_once_the_watcher_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let base = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let repo = git2::Repository::init(&base).unwrap();
        std::fs::write(base.join("file.txt"), "a").unwrap();
        commit(&repo);
        let (shared_picker, _workdir) = polled_picker(&base);
        // A walk reaching the work tree, as after an event for the root, watches nothing anew:
        // watching a path again takes a new snapshot when polling and loses what changed since.
        assert!(!shared_picker.register_git_dir(&base.join(".git"), &base));
    }

    // A linked worktree's git dir registered by a change of its HEAD, before the worktree's `.git`
    // reaches the watcher, is followed at once: its ref listener hears its next ref change.
    #[test]
    fn a_git_dir_registered_by_a_change_of_its_state_is_followed_for_refs() {
        let tmp = tempfile::tempdir().unwrap();
        let base = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let main = base.join("main");
        std::fs::create_dir(&main).unwrap();
        let repo = git2::Repository::init(&main).unwrap();
        std::fs::write(main.join("file.txt"), "a").unwrap();
        commit(&repo);
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        repo.branch("wt", &head, false).unwrap();
        let sub = base.join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("s.txt"), "s").unwrap();
        let (shared_picker, workdir) = polled_picker(&base);
        let (sender, heard) = mpsc::channel::<PathBuf>();
        let _refs = shared_picker
            .subscribe_ref_changes(&sub, move |root| sender.send(root.to_path_buf()).unwrap());
        let handle = |path: PathBuf| modified(&shared_picker, &base, &workdir, path);
        let watches = shared_picker.installed_watches().unwrap();
        let idle = || {
            let deadline = Instant::now() + Duration::from_secs(30);
            while watches.busy() {
                assert!(Instant::now() < deadline, "the watcher's thread stays busy");
                std::thread::sleep(Duration::from_millis(20));
            }
        };

        // What `git worktree add` writes before the worktree's `.git`.
        let main_git_dir = crate::path_utils::canonicalize(repo.path()).unwrap();
        let admin = main_git_dir.join("worktrees/wt");
        let worktree = sub.join("wt");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::create_dir(&worktree).unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        let gitdir = format!("{}\n", worktree.join(".git").display());
        std::fs::write(admin.join("gitdir"), gitdir).unwrap();
        std::fs::write(admin.join("HEAD"), "ref: refs/heads/wt\n").unwrap();
        handle(admin.join("HEAD"));
        let registered = shared_picker.registered_git_dirs();
        assert!(
            registered.iter().any(|known| known.git_dir == admin),
            "the worktree's git dir is not registered"
        );
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .unwrap();
        handle(worktree.join(".git"));
        idle();
        drain(&heard);

        let signature = git2::Signature::now("fff", "fff@example.invalid").unwrap();
        let tree = head.tree().unwrap();
        let next = (repo.commit(None, &signature, &signature, "next", &tree, &[&head])).unwrap();
        std::fs::write(main_git_dir.join("refs/heads/wt"), format!("{next}\n")).unwrap();
        handle(main_git_dir.join("refs/heads/wt"));
        let told = drain(&heard);
        assert!(told.contains(&worktree), "{told:?}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn fsevents_changes_the_tree_s_stream_only_at_its_setup() {
        let tmp = tempfile::tempdir().unwrap();
        let root = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let (main, other) = (root.join("main"), root.join("other"));
        let repos = [&main, &other].map(|dir| {
            let repo = git2::Repository::init(dir).unwrap();
            std::fs::write(dir.join("file.txt"), "a").unwrap();
            commit(&repo);
            repo
        });
        let linked = root.join("linked");
        repos[0].worktree("linked", &linked, None).unwrap();
        repos[1]
            .worktree("nested", &linked.join("nested"), None)
            .unwrap();
        let (shared_picker, watcher) = native_picker(&linked, 3);
        let watches = watcher.watches;
        let paths = |outside: bool| -> Vec<(PathBuf, RecursiveMode)> {
            (watches.watched_paths().into_iter())
                .filter(|(path, _)| path.starts_with(&linked) != outside)
                .collect()
        };

        // The walk met the nested worktree's git dir, outside the tree, after the setup.
        assert_eq!(paths(false), [(linked.clone(), RecursiveMode::Recursive)]);
        let _refs = shared_picker.subscribe_ref_changes(&linked, |_| {});
        assert_eq!(paths(false), [(linked.clone(), RecursiveMode::Recursive)]);
        let outside: Vec<_> = paths(true).into_iter().map(|(path, _)| path).collect();
        for git_dir in [main.join(".git"), other.join(".git")] {
            let git_dir = crate::path_utils::canonicalize(git_dir).unwrap();
            assert!(outside.contains(&git_dir), "{git_dir:?} in {outside:?}");
        }
    }

    // A repository met after the walk starts the stream it shares again: the ones watched already
    // are told of nothing, as nothing of theirs changed, and their changes keep coming.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_repository_added_outside_the_tree_tells_nothing_of_the_others() {
        let tmp = tempfile::tempdir().unwrap();
        let root = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let (main, other) = (root.join("main"), root.join("other"));
        let repos = [&main, &other].map(|dir| {
            let repo = git2::Repository::init(dir).unwrap();
            std::fs::write(dir.join("file.txt"), "a").unwrap();
            commit(&repo);
            repo
        });
        let linked = root.join("linked");
        repos[0].worktree("linked", &linked, None).unwrap();
        crate::watch::fsevents::Witness::of(&root).caught_up();
        let (shared_picker, watcher) = native_picker(&linked, 2);
        let _refs = shared_picker.subscribe_ref_changes(&linked, |_| {});
        let git_status = (shared_picker.read().unwrap().as_ref())
            .map(|picker| Arc::clone(&picker.scm_status_worker))
            .unwrap();
        let idle = || {
            within(Instant::now(), Duration::from_secs(60), || {
                !watcher.watches.busy()
            })
        };
        assert!(idle());
        let since = TASKS.load(Ordering::SeqCst);
        let fresh = linked.join("fresh");
        repos[1].worktree("fresh", &fresh, None).unwrap();
        (watcher.dir_hook().unwrap())(&fresh);
        assert!(idle());
        let told = |told: &Mutex<Vec<(usize, PathBuf)>>| -> Vec<PathBuf> {
            (told.lock().iter())
                .filter(|(task, work_tree)| *task > since && work_tree.starts_with(&linked))
                .map(|(_, work_tree)| work_tree.clone())
                .collect()
        };
        assert!(told(&REPOSITORIES_TOLD).contains(&fresh));
        for told in [told(&REPOSITORIES_TOLD), told(&REFS_TOLD)] {
            assert!(!told.contains(&linked), "{told:?}");
        }
        // The linked worktree's branch still moves in that stream.
        let status_reads = git_status.full_rescans_requested();
        let head = repos[0].head().unwrap().peel_to_commit().unwrap();
        let (signature, tree) = (head.author(), head.tree().unwrap());
        let branch = crate::path_utils::canonicalize(main.join(".git/refs/heads/linked")).unwrap();
        crate::watch::fsevents::Witness::of(&main).until_heard(
            || "the status read after the branch moved".to_owned(),
            |n| {
                let next = format!("next {n}");
                let next = repos[0].commit(None, &signature, &signature, &next, &tree, &[&head]);
                (repos[0].reference("refs/heads/linked", next.unwrap(), true, "moved")).unwrap();
                branch.clone()
            },
            || git_status.full_rescans_requested() > status_reads,
        );
    }

    // A ref store that appears outside the tree is followed from one task: ref listeners hear once
    // of its work tree in it.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_task_that_watches_a_new_ref_store_tells_its_work_tree_once() {
        let tmp = tempfile::tempdir().unwrap();
        let root = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let main = root.join("main");
        let repo = git2::Repository::init(&main).unwrap();
        std::fs::write(main.join("file.txt"), "a").unwrap();
        commit(&repo);
        let linked = root.join("linked");
        repo.worktree("linked", &linked, None).unwrap();
        // A repository whose git dir, outside the index, has no refs yet.
        let lone = root.join("lone.git");
        std::fs::create_dir_all(lone.join("objects")).unwrap();
        std::fs::write(lone.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir(linked.join("lone")).unwrap();
        let gitlink = format!("gitdir: {}\n", lone.display());
        std::fs::write(linked.join("lone/.git"), gitlink).unwrap();
        let (shared_picker, watcher) = native_picker(&linked, 2);
        let _refs = shared_picker.subscribe_ref_changes(&linked, |_| {});
        let idle = || {
            let deadline = Instant::now() + Duration::from_secs(60);
            while watcher.watches.busy() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        idle();
        let since = TASKS.load(Ordering::SeqCst);

        // The store appears whole, as one event, reported as the stream would deliver it.
        let staged = root.join("staged-refs");
        std::fs::create_dir_all(staged.join("heads")).unwrap();
        std::fs::rename(&staged, lone.join("refs")).unwrap();
        let reported = Instant::now();
        let refs = vec![lone.join("refs")];
        let answer = shared_picker.apply_reported_changes(&SharedFrecency::noop(), refs);
        assert_eq!(answer, crate::ReportedChanges::Applied);
        let watched = within_product_time(&linked, reported, Duration::from_secs(10), 1, || {
            watcher
                .watches
                .refs
                .delivered()
                .contains(&lone.join("refs"))
        });
        assert!(watched, "the new ref store is not watched within 10 s");
        idle();
        let told: Vec<_> = (REFS_TOLD.lock().iter())
            .filter(|(task, work_tree)| *task > since && work_tree.starts_with(&linked))
            .cloned()
            .collect();
        let work_tree = linked.join("lone");
        let mut tasks: Vec<_> = (told.iter())
            .filter(|(_, known)| *known == work_tree)
            .map(|(task, _)| *task)
            .collect();
        let times = tasks.len();
        tasks.dedup();
        assert!(times > 0, "{work_tree:?} was not told: {told:?}");
        assert_eq!(
            tasks.len(),
            times,
            "{work_tree:?} twice in a task: {told:?}"
        );
    }

    // HEAD names another branch and its event is lost: the recovery follows the new one.
    #[test]
    fn a_head_that_moved_unseen_is_followed_once_the_loss_is_told() {
        let tmp = tempfile::tempdir().unwrap();
        let base = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let repo = git2::Repository::init(&base).unwrap();
        std::fs::write(base.join("a.txt"), "a").unwrap();
        commit(&repo);
        let (shared_picker, _) = polled_picker(&base);
        let watches = shared_picker.installed_watches().unwrap();
        let idle = || within(Instant::now(), Duration::from_secs(30), || !watches.busy());
        let git_dir = base.join(".git");
        UNDELIVERED.lock().push(git_dir.join("HEAD"));
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/topic/new\n").unwrap();
        let lost = Event::new(EventKind::Other)
            .set_flag(notify::event::Flag::Rescan)
            .add_path(git_dir.clone());
        shared_picker.feed(None, vec![DebouncedEvent::new(lost, Instant::now())]);
        assert!(idle(), "the watcher's thread is still busy");

        let (sender, heard) = mpsc::channel::<PathBuf>();
        let _state = shared_picker
            .subscribe_repository_state(move |root| sender.send(root.to_path_buf()).unwrap());
        std::fs::create_dir_all(git_dir.join("refs/heads/topic")).unwrap();
        let head = repo.revparse_single("refs/heads/topic/new").err();
        assert!(head.is_some(), "the branch is unborn");
        let old = std::fs::read_dir(git_dir.join("refs/heads")).unwrap();
        let old = (old.flatten().map(|entry| entry.path())).find(|path| path.is_file());
        std::fs::copy(old.unwrap(), git_dir.join("refs/heads/topic/new")).unwrap();
        let told = heard.recv_timeout(Duration::from_secs(30));
        assert_eq!(told.expect("the new branch is followed"), base);
    }

    // However many repositories have their git dir outside the tree, their streams are one.
    #[cfg(target_os = "macos")]
    #[test]
    fn repositories_outside_the_tree_share_one_stream() {
        let tmp = tempfile::tempdir().unwrap();
        let root = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let (tree, main) = (root.join("tree"), root.join("main"));
        std::fs::create_dir(&tree).unwrap();
        let repo = git2::Repository::init(&main).unwrap();
        std::fs::write(main.join("file.txt"), "a").unwrap();
        commit(&repo);
        for n in 0..6 {
            let name = format!("wt{n}");
            repo.worktree(&name, &tree.join(&name), None).unwrap();
        }
        let (shared_picker, watcher) = native_picker(&tree, 13);
        let streams = || crate::watch::rescan_tap::streams_of(&tree);
        let idle = || {
            within(Instant::now(), Duration::from_secs(60), || {
                !watcher.watches.busy()
            })
        };
        assert!(idle(), "the watcher's thread stays busy");
        assert_eq!(streams(), 2, "after the walk");
        for n in 6..9 {
            let name = format!("wt{n}");
            repo.worktree(&name, &tree.join(&name), None).unwrap();
            let reported = vec![tree.join(&name)];
            shared_picker.apply_reported_changes(&SharedFrecency::noop(), reported);
        }
        assert!(idle(), "the watcher's thread stays busy");
        assert_eq!(streams(), 2, "after three more");
        let git_dirs = shared_picker.registered_git_dirs();
        assert_eq!(git_dirs.len(), 9, "each is followed");
    }

    // The stream all repositories outside the tree share starts again for a new one, and can lose
    // what changes then: who looks otherwise than last told is told, once, and nobody else.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_change_lost_while_the_shared_stream_starts_again_is_told_once() {
        let tmp = tempfile::tempdir().unwrap();
        let root = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let tree = root.join("tree");
        std::fs::create_dir(&tree).unwrap();
        let repos = ["lost", "still", "second", "third"].map(|name| {
            let repo = git2::Repository::init(root.join(name)).unwrap();
            std::fs::write(root.join(name).join("file.txt"), "a").unwrap();
            commit(&repo);
            repo
        });
        let add = |at: usize, name: &str| {
            repos[at].worktree(name, &tree.join(name), None).unwrap();
        };
        add(0, "lost");
        add(1, "still");
        crate::watch::fsevents::Witness::of(&root).caught_up();
        let (_picker, watcher) = native_picker(&tree, 2);
        let idle = || {
            within(Instant::now(), Duration::from_secs(60), || {
                !watcher.watches.busy()
            })
        };
        assert!(idle());
        let told_since = |since: usize| -> Vec<PathBuf> {
            (REPOSITORIES_TOLD.lock().iter())
                .filter(|(task, work_tree)| *task > since && work_tree.starts_with(&tree))
                .map(|(_, work_tree)| work_tree.clone())
                .collect()
        };
        UNDELIVERED.lock().push(root.join("lost"));
        let head = repos[0].head().unwrap().peel_to_commit().unwrap();
        let (author, content) = (head.author(), head.tree().unwrap());
        let next = repos[0].commit(None, &author, &author, "next", &content, &[&head]);
        (repos[0].reference("refs/heads/lost", next.unwrap(), true, "moved")).unwrap();
        for (at, name, others) in [(2, "second", vec!["lost"]), (3, "third", vec![])] {
            let since = TASKS.load(Ordering::SeqCst);
            add(at, name);
            (watcher.dir_hook().unwrap())(&tree.join(name));
            assert!(idle());
            let mut told = told_since(since);
            told.retain(|work_tree| *work_tree != tree.join(name));
            let others: Vec<_> = others.into_iter().map(|name| tree.join(name)).collect();
            assert_eq!(told, others, "told with {name}");
        }
    }

    // An index of `tree`, whose worktrees `names`, each of a repository of its own outside the
    // tree, are followed. No event of these repositories arrives from a stream: a test reports the
    // changes that are heard, and the others are lost.
    #[cfg(target_os = "macos")]
    struct Outside {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        tree: PathBuf,
        picker: SharedFilePicker,
        watches: Arc<Watches>,
    }

    #[cfg(target_os = "macos")]
    impl Outside {
        fn of(names: &[&str]) -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = crate::path_utils::canonicalize(tmp.path()).unwrap();
            let tree = root.join("tree");
            std::fs::create_dir(&tree).unwrap();
            UNDELIVERED.lock().push(root.join("repos"));
            // Without a watcher yet, which `add` tells of its worktree.
            for name in names {
                Self::create(&root, name);
            }
            let (picker, watcher) = native_picker(&tree, 2);
            let watches = watcher.watches;
            let outside = Self {
                _tmp: tmp,
                root,
                tree,
                picker,
                watches,
            };
            outside.idle();
            outside
        }

        fn create(root: &Path, name: &str) {
            let repo = git2::Repository::init(root.join("repos").join(name)).unwrap();
            std::fs::write(root.join("repos").join(name).join("file.txt"), "a").unwrap();
            commit(&repo);
            (repo.worktree(name, &root.join("tree").join(name), None)).unwrap();
        }

        fn git_dir(&self, name: &str) -> PathBuf {
            self.root.join("repos").join(name).join(".git")
        }

        fn idle(&self) {
            let idle = within(Instant::now(), Duration::from_secs(60), || {
                !self.watches.busy()
            });
            assert!(idle, "the watcher's thread stays busy");
        }

        fn report(&self, path: PathBuf) {
            (self.picker).apply_reported_changes(&SharedFrecency::noop(), vec![path]);
            self.idle();
        }

        // Adds the worktree of a new repository, which starts the shared stream again.
        fn add(&self, name: &str) {
            Self::create(&self.root, name);
            self.report(self.tree.join(name));
        }

        // A file staged in a worktree writes its `index`, which is returned.
        fn stage(&self, name: &str) -> PathBuf {
            let repo = git2::Repository::open(self.tree.join(name)).unwrap();
            std::fs::write(self.tree.join(name).join("staged.txt"), "staged").unwrap();
            let mut index = repo.index().unwrap();
            index.add_path(Path::new("staged.txt")).unwrap();
            index.write().unwrap();
            self.git_dir(name)
                .join("worktrees")
                .join(name)
                .join("index")
        }

        // The refs that all worktrees of a repository share change.
        fn pack(&self, name: &str) -> PathBuf {
            let packed = self.git_dir(name).join("packed-refs");
            std::fs::write(&packed, "# pack-refs with: peeled fully-peeled sorted \n").unwrap();
            packed
        }

        // The repositories outside the tree by name, once for each path watched for them.
        fn followed(&self) -> Vec<String> {
            let repos = self.root.join("repos");
            let watched = self.watches.watched_paths().into_iter();
            let mut names: Vec<_> = watched
                .filter_map(|(path, _)| {
                    let inside = path.strip_prefix(&repos).ok()?;
                    Some(inside.iter().next()?.to_str()?.to_owned())
                })
                .collect();
            names.sort();
            names
        }

        // How often the stream outside the tree was started again by itself.
        fn started_again(&self) -> usize {
            (HANDLED.lock().iter())
                .filter(|handled| handled.root == self.tree && handled.kind == "StartAgain")
                .count()
        }

        // How often `name` was told since the task numbered `since`: its state and its refs.
        fn told(&self, name: &str, since: usize) -> (usize, usize) {
            let work_tree = self.tree.join(name);
            let times =
                |told: Vec<PathBuf>| told.iter().filter(|known| **known == work_tree).count();
            (tasks_told(&self.tree, since).into_iter()).fold((0, 0), |(state, refs), task| {
                (state + times(task.repositories), refs + times(task.refs))
            })
        }
    }

    // One half of what a repository tells is lost, its state or its refs, and then the other half
    // is heard. That one is known then; the lost one is still told once the stream started again.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_change_lost_beside_one_that_was_heard_is_told_once_the_stream_starts_again() {
        let outside = Outside::of(&["index", "refs"]);
        let _refs = (outside.picker).subscribe_ref_changes(&outside.tree, |_| {});
        outside.stage("index");
        outside.report(outside.pack("index"));
        outside.pack("refs");
        outside.report(outside.stage("refs"));
        let since = tasks_started();
        outside.add("next");
        assert_eq!(outside.told("index", since), (1, 0), "a lost `index`");
        assert_eq!(outside.told("refs", since), (0, 1), "a lost ref");
        let since = tasks_started();
        outside.add("last");
        for name in ["index", "refs"] {
            assert_eq!(outside.told(name, since), (0, 0), "{name} again");
        }
    }

    // Refs that changed while nobody listened to them are no news to who listens later.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_ref_listener_hears_nothing_of_what_changed_before_it() {
        let outside = Outside::of(&["one"]);
        outside.report(outside.pack("one"));
        let _refs = (outside.picker).subscribe_ref_changes(&outside.tree, |_| {});
        let since = tasks_started();
        outside.add("next");
        assert_eq!(outside.told("one", since), (0, 0));
    }

    // A ref listener that comes while the walk's repositories still wait to be watched adds nothing to
    // the one path of each.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_ref_listener_adds_no_path_to_a_repository_that_waits() {
        let outside = Outside::of(&["one"]);
        for name in ["two", "six"] {
            Outside::create(&outside.root, name);
            let git_dir = outside.git_dir(name).join("worktrees").join(name);
            (outside.watches.git_dirs).register(&git_dir, &outside.tree.join(name));
        }
        let _refs = (outside.picker).subscribe_ref_changes(&outside.tree, |_| {});
        assert_eq!(outside.followed(), ["one", "six", "two"]);
    }

    // The `info` of a repository appears: the repository's one path takes it in, watched already or
    // still to be.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_new_info_gets_no_path_of_its_own() {
        let outside = Outside::of(&["one"]);
        Outside::create(&outside.root, "two");
        let git_dir = outside.git_dir("two").join("worktrees/two");
        (outside.watches.git_dirs).register(&git_dir, &outside.tree.join("two"));
        for name in ["one", "two"] {
            std::fs::create_dir_all(outside.git_dir(name).join("info")).unwrap();
            outside.report(outside.git_dir(name).join("info"));
        }
        let _refs = (outside.picker).subscribe_ref_changes(&outside.tree, |_| {});
        assert_eq!(outside.followed(), ["one", "two"]);
    }

    // The system refuses the stream outside the tree: it is tried again until it runs, and what
    // changed meanwhile is told once then.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_refused_stream_outside_the_tree_is_started_again_by_itself() {
        let outside = Outside::of(&["one", "two"]);
        REFUSED_STREAMS.lock().push(outside.tree.clone());
        let since = tasks_started();
        outside.add("new");
        outside.stage("one");
        // Between two tries, so that the next one is not refused.
        let before = loop {
            let mut refused = REFUSED_STREAMS.lock();
            if !outside.watches.busy() {
                refused.retain(|root| *root != outside.tree);
                break outside.started_again();
            }
            drop(refused);
            std::thread::sleep(Duration::from_millis(5));
        };
        // The first of them was that of the new repository.
        let refusals = before as u32 + 1;
        let limit = pause_after_refusals(refusals) + Duration::from_secs(20);
        let started = within(Instant::now(), limit, || outside.started_again() > before);
        assert!(started, "it is not tried again");
        // Refused once more, it would be tried after the next pause.
        std::thread::sleep(pause_after_refusals(refusals + 1) + Duration::from_secs(1));
        assert_eq!(outside.started_again(), before + 1, "the stream runs");
        assert_eq!(outside.told("one", since), (1, 0));
        assert_eq!(outside.followed(), ["new", "one", "two"]);
    }

    // The system refuses a stream of more than 4096 paths. A repository that went before it was
    // watched fails in the next update, of which notify tells that alone: the refused stream is
    // asked for again all the same.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_refused_stream_is_started_again_though_a_repository_went() {
        let outside = Outside::of(&["one"]);
        let watch = |name: &str| {
            let (git_dir, work_tree) = (outside.git_dir(name), outside.tree.join(name));
            (outside.watches.git_dirs).register(&git_dir, &work_tree);
            WatchTask::WatchRepositories(vec![Met {
                work_tree,
                git_dir,
                done: None,
            }])
        };
        let mut met = Vec::new();
        for at in 0..4096 {
            let name = format!("met{at}");
            std::fs::create_dir_all(outside.git_dir(&name)).unwrap();
            met.push(watch(&name));
        }
        // Its task watches every repository that is known.
        outside.watches.send(met.pop().unwrap());
        outside.idle();
        outside.watches.send(watch("gone"));
        outside.idle();
        let before = outside.started_again();
        let again = within(Instant::now(), Duration::from_secs(30), || {
            outside.started_again() > before
        });
        assert!(again, "it is not tried again");
    }

    // A linked worktree goes and comes back. A change in its new git dir is heard before the work
    // tree is walked again, so the change, not the walk, makes the repository known: its git dir is
    // watched all the same, and what is staged later is heard.
    #[test]
    fn a_worktree_known_from_a_change_of_its_state_is_watched() {
        let tmp = tempfile::tempdir().unwrap();
        let base = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let repo = git2::Repository::init(&base).unwrap();
        std::fs::write(base.join("a.txt"), "a").unwrap();
        commit(&repo);
        let (work_tree, git_dir) = (base.join("wt"), base.join(".git/worktrees/wt"));
        repo.worktree("wt", &work_tree, None).unwrap();
        let (picker, watches) = per_directory_picker(&base);
        let idle = || {
            let idle = within(Instant::now(), Duration::from_secs(30), || !watches.busy());
            assert!(idle, "the watcher's thread is still busy");
        };
        let watched = || {
            let paths = watches.watched_paths();
            paths.iter().any(|(path, _)| *path == git_dir)
        };
        let feed = |kind, path: &Path| {
            let event = Event::new(kind).add_path(path.to_path_buf());
            picker.feed(None, vec![DebouncedEvent::new(event, Instant::now())]);
            idle();
        };
        idle();
        assert!(watched());

        // What the streams tell comes from here on in the order the test gives it.
        UNDELIVERED.lock().push(base.clone());
        std::thread::sleep(Duration::from_millis(200));
        std::fs::remove_dir_all(&work_tree).unwrap();
        std::fs::remove_dir_all(&git_dir).unwrap();
        feed(EventKind::Remove(RemoveKind::Folder), &git_dir);
        feed(EventKind::Remove(RemoveKind::Folder), &work_tree);
        assert!(!watched(), "the watch of the old git dir stands");

        let branch = repo.find_reference("refs/heads/wt").unwrap();
        let mut add = git2::WorktreeAddOptions::new();
        repo.worktree("wt", &work_tree, Some(add.reference(Some(&branch))))
            .unwrap();
        feed(EventKind::Create(CreateKind::File), &git_dir.join("index"));
        feed(EventKind::Create(CreateKind::Folder), &work_tree);
        assert!(watched(), "the new git dir is not watched");

        let (sender, heard) = mpsc::channel::<PathBuf>();
        let _state =
            picker.subscribe_repository_state(move |root| sender.send(root.to_path_buf()).unwrap());
        std::thread::sleep(Duration::from_millis(200));
        picker.watch_registry().wait_for_dispatch();
        drain(&heard);
        UNDELIVERED.lock().retain(|path| *path != base);
        let linked = git2::Repository::open(&work_tree).unwrap();
        std::fs::write(work_tree.join("new.txt"), "new").unwrap();
        let mut index = linked.index().unwrap();
        index.add_path(Path::new("new.txt")).unwrap();
        index.write().unwrap();
        let told = heard.recv_timeout(Duration::from_secs(30));
        assert_eq!(told.expect("staging is heard"), work_tree);
    }

    // An index of `base` that polls, with a watch per directory as on Linux.
    fn per_directory_picker(base: &Path) -> (SharedFilePicker, Arc<Watches>) {
        watch_per_directory_for(base);
        let (shared_picker, _) = polled_picker(base);
        let watches = shared_picker.installed_watches().unwrap();
        (shared_picker, watches)
    }

    // Reports a change of `path` and returns the paths watched once it is handled.
    fn watched_after(picker: &SharedFilePicker, watches: &Watches, path: PathBuf) -> Vec<PathBuf> {
        picker.apply_reported_changes(&SharedFrecency::noop(), vec![path]);
        let idle = within(Instant::now(), Duration::from_secs(30), || !watches.busy());
        assert!(idle, "the watcher's thread stays busy");
        let mut paths: Vec<_> = (watches.watched_paths().into_iter())
            .map(|(path, _)| path)
            .collect();
        paths.sort();
        paths
    }

    fn head_names(git_dir: &Path, branch: &str) -> PathBuf {
        let head = git_dir.join("HEAD");
        std::fs::write(&head, format!("ref: refs/heads/{branch}\n")).unwrap();
        head
    }

    // Each branch `a/b` lies in a directory of its own, watched only while HEAD names it.
    #[test]
    fn a_branch_s_directory_is_watched_only_while_head_names_it() {
        let tmp = tempfile::tempdir().unwrap();
        let base = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let repo = git2::Repository::init(&base).unwrap();
        std::fs::write(base.join("a.txt"), "a").unwrap();
        commit(&repo);
        let git_dir = base.join(".git");
        let first = std::fs::read_to_string(git_dir.join("HEAD")).unwrap();
        let first = first.trim().rsplit('/').next().unwrap().to_owned();
        let (picker, watches) = per_directory_picker(&base);
        let before = watched_after(&picker, &watches, git_dir.join("HEAD"));
        assert!(before.contains(&git_dir.join("refs/heads")), "{before:?}");
        for n in 0..20 {
            let dir = git_dir.join(format!("refs/heads/agent{n}"));
            std::fs::create_dir(&dir).unwrap();
            std::fs::copy(git_dir.join("refs/heads").join(&first), dir.join("task")).unwrap();
            let head = head_names(&git_dir, &format!("agent{n}/task"));
            let watched = watched_after(&picker, &watches, head);
            assert!(watched.contains(&dir), "{n}: {watched:?}");
            assert_eq!(watched.len(), before.len(), "{n}: {watched:?}");
        }
        let head = head_names(&git_dir, &first);
        assert_eq!(watched_after(&picker, &watches, head), before);
    }

    // Linux tells of a directory's own removal once nobody holds it open, so also after the git dir of
    // a worktree removed and added again is watched: it stays watched.
    #[test]
    fn a_late_removal_of_a_git_dir_that_is_back_leaves_it_watched() {
        let tmp = tempfile::tempdir().unwrap();
        let root = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let (tree, main) = (root.join("tree"), root.join("main"));
        std::fs::create_dir(&tree).unwrap();
        let repo = git2::Repository::init(&main).unwrap();
        std::fs::write(main.join("file.txt"), "a").unwrap();
        commit(&repo);
        repo.worktree("wt", &tree.join("wt"), None).unwrap();
        let git_dir = main.join(".git/worktrees/wt");
        let (picker, watches) = per_directory_picker(&tree);
        let before = watched_after(&picker, &watches, tree.join("wt/.git"));
        assert!(before.contains(&git_dir), "{before:?}");
        let gone = Event::new(EventKind::Remove(RemoveKind::Folder)).add_path(git_dir.clone());
        picker.feed(None, vec![DebouncedEvent::new(gone, Instant::now())]);
        let after = watched_after(&picker, &watches, tree.join("wt/file.txt"));
        assert_eq!(after, before);
        assert_eq!(picker.registered_git_dirs().len(), 1);
    }

    // What was watched for a worktree of a repository outside the tree goes with it, but for what
    // another worktree needs too.
    #[test]
    fn a_removed_worktree_leaves_no_watch_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let root = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let (tree, main) = (root.join("tree"), root.join("main"));
        std::fs::create_dir(&tree).unwrap();
        let repo = git2::Repository::init(&main).unwrap();
        std::fs::write(main.join("file.txt"), "a").unwrap();
        commit(&repo);
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        let add = |name: &str| {
            let branch = repo.branch(&format!("{name}/task"), &head, false).unwrap();
            let mut options = git2::WorktreeAddOptions::new();
            options.reference(Some(branch.get()));
            (repo.worktree(name, &tree.join(name), Some(&options))).unwrap();
        };
        add("kept");
        let (picker, watches) = per_directory_picker(&tree);
        let outside = |watched: Vec<PathBuf>| -> Vec<PathBuf> {
            (watched.into_iter())
                .filter(|path| !path.starts_with(&tree))
                .collect()
        };
        let before = outside(watched_after(&picker, &watches, tree.join("kept/.git")));
        let git_dir = main.join(".git");
        assert!(
            before.contains(&git_dir.join("refs/heads/kept")),
            "{before:?}"
        );
        for n in 0..3 {
            let name = format!("wt{n}");
            add(&name);
            let watched = outside(watched_after(&picker, &watches, tree.join(&name)));
            assert_eq!(watched.len(), before.len() + 2, "{name}: {watched:?}");
            std::fs::remove_dir_all(tree.join(&name)).unwrap();
            std::fs::remove_dir_all(git_dir.join("worktrees").join(&name)).unwrap();
            let gone = Event::new(EventKind::Remove(RemoveKind::Folder)).add_path(tree.join(&name));
            picker.feed(None, vec![DebouncedEvent::new(gone, Instant::now())]);
            let watched = outside(watched_after(&picker, &watches, tree.join("kept/.git")));
            assert_eq!(watched, before, "{name} went");
        }
    }

    // The system refuses a watch now and then, as at its limit: it is asked for again, and until it
    // grants one the directory above stays watched.
    #[test]
    fn a_refused_watch_of_a_branch_s_directory_is_tried_again() {
        let tmp = tempfile::tempdir().unwrap();
        let base = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let repo = git2::Repository::init(&base).unwrap();
        std::fs::write(base.join("a.txt"), "a").unwrap();
        commit(&repo);
        let git_dir = base.join(".git");
        let (picker, watches) = per_directory_picker(&base);
        let (heads, dir) = (git_dir.join("refs/heads"), git_dir.join("refs/heads/topic"));
        std::fs::create_dir(&dir).unwrap();
        REFUSED.lock().push(dir.clone());
        let head = head_names(&git_dir, "topic/new");
        let watched = watched_after(&picker, &watches, head);
        assert!(
            watched.contains(&heads) && !watched.contains(&dir),
            "{watched:?}"
        );
        REFUSED.lock().retain(|path| *path != dir);
        let watched = watched_after(&picker, &watches, dir.clone());
        assert!(
            watched.contains(&dir) && !watched.contains(&heads),
            "{watched:?}"
        );
    }

    // The system tells that it lost events for the whole tree, by its root, by a directory above or,
    // for an overflowed queue, by no path: a commit among them is seen as well.
    #[test]
    fn a_loss_told_for_the_whole_tree_has_the_git_status_read_again() {
        let tmp = tempfile::tempdir().unwrap();
        let base = crate::path_utils::canonicalize(tmp.path()).unwrap();
        for dir in [&base, &base.join("nested")] {
            let repo = git2::Repository::init(dir).unwrap();
            std::fs::write(dir.join("a.txt"), "a").unwrap();
            commit(&repo);
        }
        let (shared_picker, _) = polled_picker(&base);
        let git_status = (shared_picker.read().unwrap().as_ref())
            .map(|picker| Arc::clone(&picker.scm_status_worker))
            .unwrap();
        let (sender, heard) = mpsc::channel::<PathBuf>();
        let _state = shared_picker
            .subscribe_repository_state(move |root| sender.send(root.to_path_buf()).unwrap());
        for path in [Some(base.clone()), Some(PathBuf::from("/")), None] {
            std::thread::sleep(Duration::from_millis(200));
            drain(&heard);
            let read = git_status.full_rescans_requested();
            let mut lost = Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan);
            lost.paths.extend(path.clone());
            shared_picker.feed(None, vec![DebouncedEvent::new(lost, Instant::now())]);
            shared_picker.watch_registry().wait_for_dispatch();
            assert!(git_status.full_rescans_requested() > read, "{path:?}");
            assert_eq!(
                drain(&heard),
                [base.clone(), base.join("nested")],
                "{path:?}"
            );
        }
    }

    // A directory appears unseen, holding a repository and files, and only one of its files is
    // reported: the directory is walked whole, so its files are indexed and its repository heard.
    #[test]
    fn a_file_below_a_directory_that_appeared_unseen_brings_in_the_whole_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let base = crate::path_utils::canonicalize(tmp.path()).unwrap();
        std::fs::write(base.join("a.txt"), "a").unwrap();
        let (shared_picker, _) = polled_picker(&base);
        let watches = (shared_picker.read().unwrap().as_ref())
            .and_then(|picker| picker.background_watcher.as_ref().map(|w| w.watches()))
            .unwrap();
        let (sender, heard) = mpsc::channel::<PathBuf>();
        let _state = shared_picker
            .subscribe_repository_state(move |root| sender.send(root.to_path_buf()).unwrap());
        let unseen = base.join("unseen");
        UNDELIVERED.lock().push(unseen.clone());
        git2::Repository::init(unseen.join("repo")).unwrap();
        for file in ["repo/a.rs", "repo/b.rs", "c.rs"] {
            std::fs::write(unseen.join(file), "fn f() {}").unwrap();
        }
        let reported = vec![unseen.join("repo/a.rs")];
        let answer = shared_picker.apply_reported_changes(&SharedFrecency::noop(), reported);
        assert_eq!(answer, crate::ReportedChanges::Applied);
        let idle = within(Instant::now(), Duration::from_secs(30), || !watches.busy());
        assert!(idle, "the watcher's thread is still busy");
        shared_picker.watch_registry().wait_for_dispatch();
        let files: Vec<String> = {
            let guard = shared_picker.read().unwrap();
            let picker = guard.as_ref().unwrap();
            let live = (picker.get_files().iter()).filter(|file| !file.is_deleted());
            live.map(|file| file.relative_path(picker)).collect()
        };
        for file in ["unseen/repo/a.rs", "unseen/repo/b.rs", "unseen/c.rs"] {
            assert!(
                files.iter().any(|known| known == file),
                "{file} not in {files:?}"
            );
        }
        assert_eq!(drain(&heard), [unseen.join("repo")]);
    }

    // Ignored files below directories the index never saw change nothing: none is walked, as
    // none would be again and again while those files are written.
    #[test]
    fn an_ignored_file_below_a_directory_never_seen_walks_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let base = crate::path_utils::canonicalize(tmp.path()).unwrap();
        git2::Repository::init(&base).unwrap();
        std::fs::write(base.join(".gitignore"), "*.log\nbuild/\n").unwrap();
        let (shared_picker, _) = polled_picker(&base);
        let unseen = base.join("unseen");
        UNDELIVERED.lock().push(unseen.clone());
        std::fs::create_dir_all(unseen.join("logs")).unwrap();
        std::fs::create_dir_all(unseen.join("build/sub")).unwrap();
        std::fs::write(unseen.join("logs/a.log"), "a").unwrap();
        std::fs::write(unseen.join("build/sub/b.rs"), "fn f() {}").unwrap();
        let reported = vec![unseen.join("logs/a.log"), unseen.join("build/sub/b.rs")];
        let answer = shared_picker.apply_reported_changes(&SharedFrecency::noop(), reported);
        assert_eq!(answer, crate::ReportedChanges::Applied);
        assert_eq!(super::super::reconcile::walks_at_or_below(&unseen), 0);
        let guard = shared_picker.read().unwrap();
        let picker = guard.as_ref().unwrap();
        let below =
            |file: &crate::types::FileItem| file.relative_path(picker).starts_with("unseen/");
        assert!(!picker.get_files().iter().any(below));
    }

    // A directory walked for a file below it is known from then on: that file reported again,
    // or a new one in it, walks nothing more.
    #[test]
    fn a_directory_walked_for_a_file_never_seen_is_walked_once() {
        let tmp = tempfile::tempdir().unwrap();
        let base = crate::path_utils::canonicalize(tmp.path()).unwrap();
        std::fs::write(base.join("a.txt"), "a").unwrap();
        let (shared_picker, _) = polled_picker(&base);
        let unseen = base.join("unseen");
        UNDELIVERED.lock().push(unseen.clone());
        std::fs::create_dir_all(unseen.join("sub")).unwrap();
        std::fs::write(unseen.join("sub/a.rs"), "fn f() {}").unwrap();
        let frecency = SharedFrecency::noop();
        let walks = || super::super::reconcile::walks_at_or_below(&unseen);
        let answer = shared_picker.apply_reported_changes(&frecency, vec![unseen.join("sub/a.rs")]);
        assert_eq!(answer, crate::ReportedChanges::Applied);
        assert_eq!(walks(), 1);
        shared_picker.apply_reported_changes(&frecency, vec![unseen.join("sub/a.rs")]);
        assert_eq!(walks(), 1);
        // The walk's root holds no file of its own, so only the walk made it known.
        std::fs::write(unseen.join("b.rs"), "fn g() {}").unwrap();
        shared_picker.apply_reported_changes(&frecency, vec![unseen.join("b.rs")]);
        assert_eq!(walks(), 1);
        let guard = shared_picker.read().unwrap();
        let picker = guard.as_ref().unwrap();
        let files: Vec<String> = (picker.get_files().iter())
            .filter(|file| !file.is_deleted())
            .map(|file| file.relative_path(picker))
            .collect();
        for file in ["unseen/sub/a.rs", "unseen/b.rs"] {
            assert!(
                files.iter().any(|known| known == file),
                "{file} not in {files:?}"
            );
        }
    }

    // A linked worktree of a repository outside the tree is added inside it: repository and ref
    // listeners hear of it, each work tree once in a task of the watcher's thread.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_task_that_follows_a_new_linked_worktree_tells_each_work_tree_once() {
        let tmp = tempfile::tempdir().unwrap();
        let root = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let (tree, outside) = (root.join("tree"), root.join("outside"));
        for (dir, file) in [(&tree, "a.txt"), (&outside, "m.txt")] {
            let repo = git2::Repository::init(dir).unwrap();
            std::fs::write(dir.join(file), "a").unwrap();
            commit(&repo);
        }
        let (shared_picker, watcher) = native_picker(&tree, 2);
        let _repositories = shared_picker.subscribe_repository_state(|_| {});
        let _refs = shared_picker.subscribe_ref_changes(&tree, |_| {});
        let idle = || {
            let deadline = Instant::now() + Duration::from_secs(60);
            while watcher.watches.busy() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        idle();
        let since = TASKS.load(Ordering::SeqCst);
        let told = |told: &Mutex<Vec<(usize, PathBuf)>>| -> Vec<(usize, PathBuf)> {
            (told.lock().iter())
                .filter(|(task, work_tree)| *task > since && work_tree.starts_with(&tree))
                .cloned()
                .collect()
        };

        let outside = git2::Repository::open(&outside).unwrap();
        let worktree = |n: usize| tree.join(format!("wt-{n}"));
        let (starts, mut added) = (stream_starts(&tree), 0);
        crate::watch::fsevents::Witness::of(&root).until_heard(
            || format!("a worktree added, in {:?}", told(&REPOSITORIES_TOLD)),
            |n| {
                let name = format!("wt-{n}");
                outside.worktree(&name, &worktree(n), None).unwrap();
                added = n + 1;
                worktree(n)
            },
            || {
                let told = told(&REPOSITORIES_TOLD);
                (0..crate::watch::fsevents::ATTEMPTS)
                    .any(|n| told.iter().any(|(_, known)| *known == worktree(n)))
            },
        );
        std::thread::sleep(Duration::from_millis(500));
        idle();
        // One update of the outside stream watches all of a repository.
        let starts = stream_starts(&tree) - starts;
        assert!(
            starts <= added,
            "{starts} stream starts for {added} worktrees"
        );
        for told in [told(&REPOSITORIES_TOLD), told(&REFS_TOLD)] {
            let mut once = told.clone();
            once.sort();
            once.dedup();
            assert_eq!(once.len(), told.len(), "twice in a task: {told:?}");
        }
    }

    // A repository with its git dir outside appears in a ready index: its watches change on the
    // watcher's thread, so a slow stream restart holds up no change the loop applies meanwhile.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_slow_stream_restart_holds_up_no_reported_change() {
        use crate::scan::tests::on_a_thread;
        let tmp = tempfile::tempdir().unwrap();
        let root = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let (main, tree) = (root.join("main"), root.join("tree"));
        std::fs::create_dir_all(&main).unwrap();
        let repo = git2::Repository::init(&main).unwrap();
        std::fs::write(main.join("file.txt"), "a").unwrap();
        commit(&repo);
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(tree.join("a.rs"), "fn a() {}").unwrap();
        let (shared_picker, _watcher) = native_picker(&tree, 1);
        slow_stream_starts_for(&tree, Duration::from_secs(4));
        repo.worktree("wt", &tree.join("wt"), None).unwrap();
        let (reporter, reported) = (shared_picker.clone(), tree.join("wt"));
        let worktree = on_a_thread(move || {
            reporter.apply_reported_changes(&SharedFrecency::noop(), vec![reported])
        });
        std::thread::sleep(Duration::from_millis(300));
        std::fs::write(tree.join("b.rs"), "fn b() {}").unwrap();
        let (started, reporter) = (Instant::now(), shared_picker.clone());
        let reported = vec![tree.join("b.rs")];
        let answered =
            on_a_thread(move || reporter.apply_reported_changes(&SharedFrecency::noop(), reported));
        let (answered, waited) = (
            answered.recv_timeout(Duration::from_secs(30)),
            started.elapsed(),
        );
        assert!(
            answered.is_ok() && waited < Duration::from_millis(1500),
            "a reported change waited {waited:?}"
        );
        let worktree = worktree.recv_timeout(Duration::from_secs(30));
        assert!(worktree.is_ok(), "the worktree's report: {worktree:?}");
    }

    // A stopped watcher's owner thread drops what is still queued for it: no repository is
    // watched or announced, and no stream changes, for an index that is gone.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_stopped_watcher_drops_its_queued_tasks() {
        let tmp = tempfile::tempdir().unwrap();
        let root = crate::path_utils::canonicalize(tmp.path()).unwrap();
        let (main, tree) = (root.join("main"), root.join("tree"));
        std::fs::create_dir_all(&main).unwrap();
        let repo = git2::Repository::init(&main).unwrap();
        std::fs::write(main.join("file.txt"), "a").unwrap();
        commit(&repo);
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(tree.join("a.rs"), "fn a() {}").unwrap();
        let (shared_picker, watcher) = native_picker(&tree, 1);
        slow_stream_starts_for(&tree, Duration::from_secs(1));
        let worktrees: Vec<PathBuf> = (0..4).map(|i| tree.join(format!("wt{i}"))).collect();
        for (i, path) in worktrees.iter().enumerate() {
            repo.worktree(&format!("wt{i}"), path, None).unwrap();
        }
        let _ = shared_picker.apply_reported_changes(&SharedFrecency::noop(), worktrees);
        std::thread::sleep(Duration::from_millis(300));
        shared_picker.remove_index();
        let at_removal = tasks_handled(&tree);
        std::thread::sleep(Duration::from_secs(6));
        // The task running at the removal ends; none queued after it starts.
        assert!(
            tasks_handled(&tree) <= at_removal + 1,
            "{} tasks started after the removal",
            tasks_handled(&tree) - at_removal
        );
        // Once the task in flight ends, the test seam counts the dropped tasks as handled.
        let deadline = Instant::now() + Duration::from_secs(60);
        while watcher.watches.busy() {
            assert!(
                Instant::now() < deadline,
                "dropped tasks still count as queued"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_watch_update_goes_on_past_a_failed_path() {
        let tmp = tempfile::tempdir().unwrap();
        let config = Config::default().with_poll_interval(Duration::from_secs(60));
        let debouncer = new_debouncer_opt::<_, Tapped<notify::PollWatcher>, _>(
            notify_debouncer_full::Config::default().with_notify_config(config),
            |_: DebounceEventResult| {},
            NoCache::new(),
        )
        .unwrap();
        let mut debouncer = Debouncer::Poll(debouncer);
        let missing = tmp.path().join("missing");
        debouncer.update(vec![
            PathOp::watch_recursive(&missing),
            PathOp::watch_non_recursive(tmp.path()),
            PathOp::unwatch(&missing),
        ]);
        let watched = debouncer.watched_paths().unwrap();
        assert_eq!(
            watched,
            [(tmp.path().to_path_buf(), RecursiveMode::NonRecursive)]
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn fsevents_starts_one_stream_for_an_update_and_none_for_paths_it_watches() {
        let tmp = tempfile::tempdir().unwrap();
        let debouncer = new_debouncer_opt::<_, Tapped<notify::RecommendedWatcher>, _>(
            notify_debouncer_full::Config::default(),
            |_: DebounceEventResult| {},
            NoCache::new(),
        )
        .unwrap();
        let mut debouncer = Debouncer::Native(debouncer);
        let dir = tmp.path().to_path_buf();
        let sub = dir.join("sub");
        let deep = sub.join("deep");
        std::fs::create_dir_all(&deep).unwrap();
        let both = || {
            vec![
                PathOp::watch_non_recursive(&dir),
                PathOp::watch_recursive(&sub),
            ]
        };
        assert!(debouncer.starts_stream(&both()));
        debouncer.update(both());
        assert!(!debouncer.starts_stream(&both()), "nothing new to watch");
        debouncer.update(both());
        assert_eq!(debouncer.watched_paths().unwrap().len(), 2);
        // Covered by the recursive watch, whose stream tells it already.
        let below = vec![PathOp::watch_non_recursive(&deep)];
        assert!(!debouncer.starts_stream(&below));
        debouncer.update(below);
        assert_eq!(debouncer.watched_paths().unwrap().len(), 3);
        debouncer.update(vec![PathOp::unwatch(&sub), PathOp::unwatch(&deep)]);
        let watched = debouncer.watched_paths().unwrap();
        assert_eq!(watched, [(dir.clone(), RecursiveMode::NonRecursive)]);
    }

    fn subscribed_picker(base: &Path) -> (SharedFilePicker, mpsc::Receiver<Vec<WatchEvent>>) {
        let shared_picker = SharedFilePicker::default();
        let mut picker = FilePicker::new(FilePickerOptions {
            base_path: base.to_string_lossy().into_owned(),
            watch: false,
            ..Default::default()
        })
        .unwrap();
        picker.collect_files().unwrap();
        shared_picker.rebase_watches(base);
        *shared_picker.write().unwrap() = Some(picker);

        let (sender, receiver) = mpsc::channel::<Vec<WatchEvent>>();
        shared_picker
            .watch_registry()
            .subscribe(
                base,
                "**",
                WatchOptions::default(),
                Box::new(move |_, events| sender.send(events.to_vec()).unwrap()),
            )
            .unwrap();
        (shared_picker, receiver)
    }

    // An index of `base` whose polling watcher sees no change made before it started.
    fn polled_picker(base: &Path) -> (SharedFilePicker, Option<PathBuf>) {
        poll_watcher_for(base);
        let shared_picker = SharedFilePicker::default();
        FilePicker::new_with_shared_state(
            shared_picker.clone(),
            SharedFrecency::noop(),
            FilePickerOptions {
                base_path: base.to_string_lossy().into_owned(),
                enable_content_indexing: false,
                watch: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(shared_picker.wait_for_scan(Duration::from_secs(30)));
        assert!(shared_picker.wait_for_watcher(Duration::from_secs(30)));
        let workdir = (shared_picker.read().unwrap().as_ref())
            .and_then(|picker| picker.git_root().map(Path::to_path_buf));
        (shared_picker, workdir)
    }

    // An index of `base` with the native watcher, and its watcher's shared state. Its first stream
    // is started within 10 s and the index is ready within 30 s, besides the daemon's time.
    #[cfg(target_os = "macos")]
    // `starts`: those its setup needs, of the tree's stream and the git state inside and out.
    fn native_picker(base: &Path, starts: usize) -> (SharedFilePicker, WatcherHandle) {
        NATIVE_ROOTS.lock().push(base.to_path_buf());
        let shared_picker = SharedFilePicker::default();
        let created = Instant::now();
        FilePicker::new_with_shared_state(
            shared_picker.clone(),
            SharedFrecency::noop(),
            FilePickerOptions {
                base_path: base.to_string_lossy().into_owned(),
                enable_content_indexing: false,
                watch: true,
                ..Default::default()
            },
        )
        .unwrap();
        let requested = within(created, Duration::from_secs(10), || stream_starts(base) > 0);
        assert!(requested, "no stream was started within 10 s");
        let ready = within_product_time(base, created, Duration::from_secs(30), starts, || {
            shared_picker.wait_for_scan(Duration::ZERO)
                && shared_picker.wait_for_watcher(Duration::ZERO)
        });
        assert!(ready, "the scan and the watcher are not ready");
        let handle = (shared_picker.read().unwrap().as_ref())
            .and_then(|picker| picker.background_watcher.as_ref())
            .map(|watcher| WatcherHandle {
                watches: watcher.watches(),
                hook: watcher.dir_hook(),
            })
            .unwrap();
        (shared_picker, handle)
    }

    #[cfg(target_os = "macos")]
    struct WatcherHandle {
        watches: Arc<Watches>,
        hook: Option<DirHook>,
    }

    #[cfg(target_os = "macos")]
    impl WatcherHandle {
        fn dir_hook(&self) -> Option<DirHook> {
            self.hook.clone()
        }
    }

    fn modified(picker: &SharedFilePicker, base: &Path, workdir: &Option<PathBuf>, path: PathBuf) {
        let event = Event::new(EventKind::Modify(ModifyKind::Any)).add_path(path);
        let _ = base;
        crate::watch::apply_events(
            picker,
            &WatcherOptions::default(),
            workdir.as_deref(),
            None,
            vec![DebouncedEvent::new(event, Instant::now())],
        );
        // Listeners hear on the dispatch thread.
        picker.watch_registry().wait_for_dispatch();
    }

    // What a listener heard so far, in path order.
    fn drain(heard: &mpsc::Receiver<PathBuf>) -> Vec<PathBuf> {
        let mut heard: Vec<_> = heard.try_iter().collect();
        heard.sort();
        heard
    }

    fn commit(repo: &git2::Repository) {
        let signature = git2::Signature::now("fff", "fff@example.invalid").unwrap();
        let mut index = repo.index().unwrap();
        index
            .add_all(["*"], git2::IndexAddOption::DEFAULT, None)
            .unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        repo.commit(Some("HEAD"), &signature, &signature, "init", &tree, &[])
            .unwrap();
    }

    fn apply(shared_picker: &SharedFilePicker, base: &Path, kinds: Vec<EventKind>, path: &Path) {
        let now = Instant::now();
        let events = kinds
            .into_iter()
            .map(|kind| DebouncedEvent::new(Event::new(kind).add_path(path.to_path_buf()), now))
            .collect();
        let _ = base;
        crate::watch::apply_events(
            shared_picker,
            &WatcherOptions::default(),
            None,
            None,
            events,
        );
    }

    // Whether `done` holds within `limit` of `from`.
    fn within(from: Instant, limit: Duration, mut done: impl FnMut() -> bool) -> bool {
        while !done() {
            if from.elapsed() >= limit {
                return done();
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }
}
