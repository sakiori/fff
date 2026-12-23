use std::path::{Path, PathBuf};

use ahash::{AHashMap, AHashSet};
use parking_lot::Mutex;

use crate::watch::GitStateChange;

// The git dirs of the repositories inside one index, with their work trees. Each index has its
// own, so a walk of an index that was replaced registers nothing into its successor.
#[derive(Default)]
pub(crate) struct GitDirs(Mutex<AHashMap<PathBuf, GitDir>>);

// A git dir the index registered, with its work tree and the common dir holding its refs.
pub(crate) struct RegisteredGitDir {
    pub(crate) git_dir: PathBuf,
    pub(crate) work_tree: PathBuf,
    pub(crate) common_dir: PathBuf,
}

// A recorded git dir: its work tree, the common dir holding its refs, and which directory
// it was when recorded.
struct GitDir {
    work_tree: PathBuf,
    common_dir: PathBuf,
    // The files of the refs HEAD leads through to its commit, none while it names the commit.
    head: Vec<PathBuf>,
    identity: Option<DirIdentity>,
    // How it looked when its listeners last heard of it, where that may be asked (`look`).
    looks: Option<Looks>,
}

// What tells that the state of a repository changed, and that its refs did, of the files listeners
// hear of.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Looks {
    state: u64,
    refs: u64,
}

// A repository that looks otherwise than its listeners know.
pub(crate) struct Unseen {
    pub(crate) work_tree: PathBuf,
    pub(crate) state: bool,
    pub(crate) refs: bool,
}

// What tells a directory from one created at the same path later: a file system may give
// the new one the inode the old one freed, but not its birth time, where it records one.
#[derive(Clone, Copy, PartialEq, Eq)]
struct DirIdentity {
    file: (u64, u64),
    born: Option<std::time::SystemTime>,
}

impl GitDirs {
    // Returns false when `git_dir` was known already as the directory it is now; true for a
    // new one and for one removed and created again since, also within one batch.
    pub(crate) fn register(&self, git_dir: &Path, work_tree: &Path) -> bool {
        let identity = dir_identity(git_dir);
        let common_dir = crate::watch::common_dir_of(git_dir);
        let head = head_refs(git_dir, &common_dir);
        let mut git_dirs = self.0.lock();
        let looks = git_dirs.get(git_dir).and_then(|known| known.looks);
        let known = git_dirs.insert(
            git_dir.to_path_buf(),
            GitDir {
                work_tree: work_tree.to_path_buf(),
                common_dir,
                head,
                identity,
                looks,
            },
        );
        known.is_none_or(|known| known.identity != identity || identity.is_none())
    }

    // Forgets the git dirs of repositories at or below a removed `path`, so that one created
    // there again is recorded and watched anew: the old watches went with it. The removal
    // decides, also when the path is back by the time the batch is read, as a file system
    // may give the new directory the old one's inode. Returns their work trees.
    pub(crate) fn forget_under(&self, path: &Path) -> Vec<PathBuf> {
        let mut forgotten = Vec::new();
        self.0.lock().retain(|git_dir, known| {
            let kept = !git_dir.starts_with(path) && !known.work_tree.starts_with(path);
            if !kept {
                forgotten.push(known.work_tree.clone());
            }
            kept
        });
        forgotten
    }

    // The work trees whose HEAD names the ref in `path`, which changed. HEAD itself changed has its
    // ref read again; that, and a directory on the way to a ref, may need another watch.
    pub(crate) fn follow_heads(
        &self,
        path: &Path,
        removed: bool,
        watches: &mut Vec<GitStateChange>,
    ) -> Vec<PathBuf> {
        if path.file_name().is_some_and(|name| name == "HEAD") {
            if let Some(git_dir) = path.parent()
                && self.read_head(git_dir)
            {
                watches.push(GitStateChange::Head(git_dir.to_path_buf(), None));
            }
            return Vec::new();
        }
        let store = |name| name == "refs" || name == "reftable";
        if !path.components().any(|part| store(part.as_os_str())) {
            return Vec::new();
        }
        let (mut moved, mut read_again) = (Vec::new(), Vec::new());
        for (git_dir, known) in self.0.lock().iter() {
            if known.head.iter().any(|file| file == path) {
                moved.push(known.work_tree.clone());
                read_again.push(git_dir.clone());
            } else if known.head.iter().any(|file| file.starts_with(path)) {
                let gone = removed.then(|| path.to_path_buf());
                watches.push(GitStateChange::Head(git_dir.clone(), gone));
            }
        }
        // A branch may have become a symbolic ref, or name another one.
        read_again.retain(|git_dir| self.read_head(git_dir));
        watches.extend((read_again.into_iter()).map(|git_dir| GitStateChange::Head(git_dir, None)));
        moved
    }

    // Records how the state of the repositories of `states`, and the refs of those of `refs`, look,
    // where they lie outside `base_path`. The other half of one stays as its listeners know it.
    pub(crate) fn look(&self, base_path: &Path, states: &[&PathBuf], refs: &[&PathBuf]) {
        let [states, refs]: [AHashSet<&PathBuf>; 2] =
            [states, refs].map(|work_trees| work_trees.iter().copied().collect());
        self.look_at(base_path, |known| {
            (
                states.contains(&known.work_tree),
                refs.contains(&known.work_tree),
            )
        });
    }

    // Records how every repository with git state outside `base_path` looks, and returns those that
    // looked otherwise before.
    pub(crate) fn look_again(&self, base_path: &Path) -> Vec<Unseen> {
        self.look_at(base_path, |known| {
            (known.looks.is_some(), known.looks.is_some())
        })
    }

    // `told` says whether the state and the refs of a repository are recorded; one that was never
    // looked at has both recorded, to compare with later.
    fn look_at(&self, base_path: &Path, told: impl Fn(&GitDir) -> (bool, bool)) -> Vec<Unseen> {
        let outside: Vec<(PathBuf, PathBuf, (bool, bool))> = (self.0.lock().iter())
            .filter(|(git_dir, known)| {
                !git_dir.starts_with(base_path) || !known.common_dir.starts_with(base_path)
            })
            .map(|(git_dir, known)| (git_dir.clone(), known.common_dir.clone(), told(known)))
            .filter(|(_, _, (state, refs))| *state || *refs)
            .collect();
        // Worktrees share the refs of their repository, which are read once.
        let mut shared: AHashMap<PathBuf, u64> = AHashMap::new();
        let mut unseen = Vec::new();
        for (git_dir, common_dir, (state, refs)) in outside {
            self.read_head(&git_dir);
            let refs_now = *(shared.entry(common_dir)).or_insert_with_key(|dir| refs_look(dir));
            let head = (self.0.lock().get(&git_dir)).map(|known| known.head.clone());
            let now = Looks {
                state: state_look(&git_dir, &head.unwrap_or_default()),
                refs: refs_now,
            };
            let mut git_dirs = self.0.lock();
            let Some(known) = git_dirs.get_mut(&git_dir) else {
                continue;
            };
            let before = known.looks.unwrap_or(now);
            known.looks = Some(Looks {
                state: if state { now.state } else { before.state },
                refs: if refs { now.refs } else { before.refs },
            });
            if before != now {
                unseen.push(Unseen {
                    work_tree: known.work_tree.clone(),
                    state: before.state != now.state,
                    refs: before.refs != now.refs,
                });
            }
        }
        unseen
    }

    // Reads HEAD of a registered git dir again; whether it names another ref.
    fn read_head(&self, git_dir: &Path) -> bool {
        let common_dir = (self.0.lock().get(git_dir)).map(|known| known.common_dir.clone());
        let Some(common_dir) = common_dir else {
            return false;
        };
        let head = head_refs(git_dir, &common_dir);
        (self.0.lock().get_mut(git_dir)).is_some_and(|known| {
            let changed = known.head != head;
            known.head = head;
            changed
        })
    }

    // Where changes of the ref HEAD names now show: its directory, or the nearest one there is.
    pub(crate) fn head_dirs(&self, git_dir: &Path) -> Vec<PathBuf> {
        self.read_head(git_dir);
        let (head, common_dir) = match self.0.lock().get(git_dir) {
            Some(known) => (known.head.clone(), known.common_dir.clone()),
            None => return Vec::new(),
        };
        (head.iter())
            .filter_map(|file| {
                (file.ancestors().skip(1))
                    .take_while(|dir| *dir != common_dir)
                    .find(|dir| dir.is_dir())
            })
            .map(Path::to_path_buf)
            .collect()
    }

    // The registered git dir holding `path`, with its work tree.
    pub(crate) fn holding(&self, path: &Path) -> Option<(PathBuf, PathBuf)> {
        let git_dirs = self.0.lock();
        path.ancestors().skip(1).find_map(|dir| {
            git_dirs
                .get(dir)
                .map(|known| (dir.to_path_buf(), known.work_tree.clone()))
        })
    }

    // Every registered git dir with its work tree and common dir.
    pub(crate) fn all(&self) -> Vec<RegisteredGitDir> {
        (self.0.lock().iter())
            .map(|(git_dir, known)| RegisteredGitDir {
                git_dir: git_dir.clone(),
                work_tree: known.work_tree.clone(),
                common_dir: known.common_dir.clone(),
            })
            .collect()
    }

    // The work tree of the registered git dir `git_dir` itself.
    pub(crate) fn work_tree(&self, git_dir: &Path) -> Option<PathBuf> {
        (self.0.lock().get(git_dir)).map(|known| known.work_tree.clone())
    }
}

// The files of the refs HEAD leads through, one but for a branch that is a symbolic ref itself. A
// reftable repository keeps HEAD in its tables, and a file naming no ref in HEAD's place.
fn head_refs(git_dir: &Path, common_dir: &Path) -> Vec<PathBuf> {
    // Git's own limit of symbolic refs (refs.c, `SYMREF_MAXDEPTH`).
    const MAX_DEPTH: usize = 5;
    const REFTABLE_STUB: &str = "refs/heads/.invalid";
    let mut refs: Vec<PathBuf> = Vec::new();
    let mut file = git_dir.join("HEAD");
    while refs.len() < MAX_DEPTH
        && let Some(name) = named_ref(&file)
    {
        if name == REFTABLE_STUB {
            let mut tables = [common_dir, git_dir].map(|dir| dir.join("reftable/tables.list"));
            tables.sort();
            refs.extend(tables);
            refs.dedup();
            break;
        }
        file = common_dir.join(name);
        refs.push(file.clone());
    }
    refs
}

// The ref a symbolic ref's file names: in its content, or as a link to the ref, git's older form.
fn named_ref(file: &Path) -> Option<String> {
    let is_ref =
        |name: &str| name.starts_with("refs/") && !name.split('/').any(|part| part == "..");
    let linked = std::fs::read_link(file).ok();
    if let Some(name) = linked.and_then(|to| to.to_str().map(str::to_owned))
        && is_ref(&name)
    {
        return Some(name);
    }
    let content = String::from_utf8(crate::stat::read_regular(file)?).ok()?;
    let name = content.strip_prefix("ref:")?.trim();
    is_ref(name).then(|| name.to_owned())
}

fn state_look(git_dir: &Path, head: &[PathBuf]) -> u64 {
    let names = [
        "HEAD",
        "index",
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
    ];
    let files = names.map(|name| git_dir.join(name));
    file_looks(files.iter().chain(head))
}

// A ref is written by renaming a file into its directory, whose time tells of it.
fn refs_look(common_dir: &Path) -> u64 {
    let names = ["packed-refs", "config", "reftable/tables.list"];
    let mut paths: Vec<PathBuf> = names.map(|name| common_dir.join(name)).into();
    let mut dirs = vec![common_dir.join("refs")];
    while let Some(dir) = dirs.pop() {
        dirs.extend(dirs_in(&dir));
        paths.push(dir);
    }
    let mut worktrees = dirs_in(&common_dir.join("worktrees"));
    worktrees.sort_unstable();
    for admin_dir in worktrees {
        let names = ["HEAD", "gitdir", "locked", "reftable/tables.list"];
        paths.extend(names.map(|name| admin_dir.join(name)));
    }
    paths.sort_unstable();
    file_looks(&paths)
}

fn dirs_in(dir: &Path) -> Vec<PathBuf> {
    (std::fs::read_dir(dir).into_iter().flatten().flatten())
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect()
}

fn file_looks<'a>(paths: impl IntoIterator<Item = &'a PathBuf>) -> u64 {
    use std::hash::{BuildHasher, Hash, Hasher};
    let mut hasher = crate::types::fixed_hasher().build_hasher();
    for path in paths {
        let stat = (path.symlink_metadata().ok()).map(|now| crate::stat::Stat::of(&now));
        let stat = stat.map(|stat| (stat.size, stat.modified, stat.nanos, stat.stamp));
        (path, stat).hash(&mut hasher);
    }
    hasher.finish()
}

fn dir_identity(path: &Path) -> Option<DirIdentity> {
    let metadata = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::MetadataExt;
        (metadata.dev(), metadata.ino())
    };
    #[cfg(not(unix))]
    let file = (0, 0);
    Some(DirIdentity {
        file,
        born: metadata.created().ok(),
    })
}
