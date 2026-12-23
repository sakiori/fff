use std::ffi::{CString, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use ahash::{AHashMap, AHashSet};

use super::dir_walk::DirWalk;
use crate::file_picker::FilePicker;
use crate::shared::SharedFilePicker;
use crate::stat::inode_of;

// FSEvents tells the two names of a rename apart, in either order and seconds apart under load, and
// an older write of the file later still, so none waits for another: the file's inode leads to the
// other name, from the file system for a path that went and from the index for a new one.

// Files that leave with one directory, each asked where it is: a few tell where it went.
const MAX_ASKED: usize = 64;

// Where the files went that a reconcile is about to drop, those at or below the `gone` paths and
// those its walks no longer list: the new name of each, or of the directory it went with, that is
// in the tree and that the reconcile does not record yet.
pub(super) fn gone_to(
    shared: &SharedFilePicker,
    base_path: &Path,
    gone: &[&Path],
    walks: &[DirWalk],
    recorded: impl Fn(&Path) -> bool,
) -> Vec<PathBuf> {
    let dropped = match shared.read() {
        Ok(guard) => (guard.as_ref()).map(|picker| dropped(picker, base_path, gone, walks)),
        Err(_) => None,
    }
    .unwrap_or_default();
    if dropped.is_empty() {
        return Vec::new();
    }
    // The index may be spelled through a symlink, the file system's answer is not.
    let real_base = crate::path_utils::canonicalize(base_path);
    let real_base = real_base.as_deref().unwrap_or(base_path);
    let mut found = Vec::new();
    for (name, file, inode) in dropped {
        let to = path_of(&file, base_path, inode)
            .and_then(|to| Some(base_path.join(to.strip_prefix(real_base).ok()?)));
        if let Some(to) = to.filter(|to| !super::is_git_file(to) && !recorded(to)) {
            found.push((renamed_with(&name, &file, &to), to, inode));
        }
    }
    // The index may have the file there already: moved in an earlier batch, or a hard link.
    if let Ok(guard) = shared.read()
        && let Some(picker) = guard.as_ref()
    {
        found.retain(|(_, to, inode)| {
            (picker.get_file_by_path(to))
                .is_none_or(|at| at.is_deleted() || at.inode.get() != *inode)
        });
    }
    let names: AHashSet<PathBuf> = found.into_iter().map(|(name, _, _)| name).collect();
    names.into_iter().collect()
}

// The indexed files that `files`, new at their paths, were before, each with its path now, where
// the path before is free.
pub(super) fn came_from(
    shared: &SharedFilePicker,
    base_path: &Path,
    files: impl Iterator<Item = PathBuf>,
) -> Vec<(PathBuf, PathBuf)> {
    let mut volumes = Volumes::default();
    // By device and inode, which only together name a file.
    let mut new: AHashMap<(u64, u64), PathBuf> = files
        .filter_map(|file| {
            let now = file.symlink_metadata().ok()?;
            let inode = inode_of(now.ino());
            (inode != 0 && volumes.keep_inodes(now.dev(), &file))
                .then_some(((now.dev(), inode), file))
        })
        .collect();
    if new.is_empty() {
        return Vec::new();
    }
    let inodes: AHashSet<u64> = new.keys().map(|(_, inode)| *inode).collect();
    let known: Vec<(PathBuf, u64)> = match shared.read() {
        Ok(guard) => (guard.iter())
            .flat_map(|picker| live_files(picker).map(move |file| (picker, file)))
            .map(|(picker, file)| (picker, file, file.inode.get()))
            .filter(|(_, _, inode)| inodes.contains(inode))
            .map(|(picker, file, inode)| (file.absolute_path(picker, base_path), inode))
            .collect(),
        Err(_) => Vec::new(),
    };
    // A path still there is another name of the file, or has another file now.
    let gone = |path: &Path| path.symlink_metadata().is_err();
    (known.into_iter())
        .filter(|(from, _)| gone(from))
        .filter_map(|(from, inode)| {
            let device = nearest_dir(&from, base_path).metadata().ok()?.dev();
            Some((from, new.remove(&(device, inode))?))
        })
        .collect()
}

// The name that went with `file`, itself or a directory above it, where `file` is `to` now.
fn renamed_with(name: &Path, file: &Path, to: &Path) -> PathBuf {
    let below = file.strip_prefix(name).unwrap_or(Path::new(""));
    match to.ends_with(below) {
        true => to.ancestors().nth(below.iter().count()).unwrap_or(to),
        false => to,
    }
    .to_path_buf()
}

// The indexed files that leave, some of each directory's, with the name each leaves by and its
// inode.
fn dropped(
    picker: &FilePicker,
    base_path: &Path,
    gone: &[&Path],
    walks: &[DirWalk],
) -> Vec<(PathBuf, PathBuf, u64)> {
    let mut files = Vec::new();
    // Directories that went and directories walked, with how many files of each were asked.
    let mut dirs: Vec<(&Path, Option<&DirWalk>, usize)> = Vec::new();
    for &name in gone {
        match picker.get_file_by_path(name) {
            Some(file) if !file.is_deleted() => {
                files.push((name.to_path_buf(), name.to_path_buf(), file.inode.get()))
            }
            _ if picker.knows_dir(name) => dirs.push((name, None, 0)),
            _ => {}
        }
    }
    dirs.extend((walks.iter()).map(|walk| (walk.dir.as_path(), Some(walk), 0)));
    if dirs.is_empty() {
        return files;
    }
    // The indexed directories at or below each: files know theirs by its number.
    let mut held: AHashMap<u32, usize> = AHashMap::new();
    for (index, dir) in (0..).zip(picker.get_dirs()) {
        let path = dir.absolute_path(picker, base_path);
        if let Some(at) = dirs.iter().position(|(name, ..)| path.starts_with(name)) {
            held.insert(index, at);
        }
    }
    for file in live_files(picker) {
        let Some(&at) = held.get(&file.parent_dir_index) else {
            continue;
        };
        let (dir, walk, asked) = &mut dirs[at];
        if *asked >= MAX_ASKED
            || walk.is_some_and(|walk| walk.lists_file(&file.relative_path(picker)))
        {
            continue;
        }
        *asked += 1;
        let path = file.absolute_path(picker, base_path);
        let name = if walk.is_some() {
            path.clone()
        } else {
            dir.to_path_buf()
        };
        files.push((name, path, file.inode.get()));
    }
    files
}

fn live_files(picker: &FilePicker) -> impl Iterator<Item = &crate::types::FileItem> {
    (picker.get_files().iter()).filter(|file| !file.is_deleted())
}

// The volumes of one reconcile by their device, and whether each gives no inode twice. FAT gives a
// new file the number a deleted one freed at once, so there an inode names no file for long.
#[derive(Default)]
struct Volumes(AHashMap<u64, bool>);

impl Volumes {
    // `path` is any on the volume.
    fn keep_inodes(&mut self, device: u64, path: &Path) -> bool {
        *(self.0.entry(device))
            .or_insert_with(|| volume_of(path).is_some_and(|on| keeps_inodes(&on)))
    }
}

fn volume_of(path: &Path) -> Option<libc::statfs> {
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: `path` ends in a NUL and a zeroed `statfs` is a valid one.
    unsafe {
        let mut volume: libc::statfs = std::mem::zeroed();
        (libc::statfs(path.as_ptr(), &mut volume) == 0).then_some(volume)
    }
}

fn keeps_inodes(volume: &libc::statfs) -> bool {
    let name = volume.f_fstypename.map(|part| part as u8);
    [&b"apfs\0"[..], b"hfs\0"]
        .iter()
        .any(|kept| name.starts_with(kept))
}

// The directory that held `path`, or the nearest one above it there is: on the volume of `path`.
fn nearest_dir<'a>(path: &'a Path, base_path: &'a Path) -> &'a Path {
    (path.ancestors().skip(1))
        .find(|dir| dir.is_dir())
        .unwrap_or(base_path)
}

// Where the file that was at `was` is now, wherever on its volume, or `None` once it is deleted or
// where its inode cannot tell.
fn path_of(was: &Path, base_path: &Path, inode: u64) -> Option<PathBuf> {
    unsafe extern "C" {
        // <sys/fsgetpath.h>, since macOS 10.13.
        fn fsgetpath(
            buf: *mut libc::c_char,
            size: libc::size_t,
            volume: *const libc::fsid_t,
            inode: u64,
        ) -> libc::ssize_t;
    }
    let volume = volume_of(nearest_dir(was, base_path)).filter(keeps_inodes)?;
    if inode == 0 {
        return None;
    }
    let mut buffer = vec![0u8; libc::PATH_MAX as usize];
    // SAFETY: `buffer` is written within its length.
    let length = unsafe {
        fsgetpath(
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &volume.f_fsid,
            inode,
        )
    };
    // The length counts the NUL.
    buffer.truncate(usize::try_from(length).ok()?.checked_sub(1)?);
    let path = PathBuf::from(OsString::from_vec(buffer));
    (path.symlink_metadata().ok()?.ino() == inode).then_some(path)
}
