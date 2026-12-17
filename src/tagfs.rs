use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::num::NonZeroU32;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, UNIX_EPOCH};

use bytes::Bytes;
use fuse3::raw::prelude::*;
use fuse3::{Errno, Result as FuseResult, Timestamp};
use futures_util::stream;
use futures_util::{Stream, StreamExt};
/// Every handler below is synchronous top to bottom: stat, open, pread,
/// rename and fsync have no non-blocking form on Linux, and tokio::fs only
/// wraps each individual call in the same thing. fuse3 spawns a task per
/// request, so without this enough concurrent requests would occupy every
/// runtime worker, leaving nothing to run the loop that reads /dev/fuse and
/// stalling the whole mount. block_in_place hands this worker's queued tasks
/// to another thread for the duration, so the bodies stay plain synchronous
/// code holding plain synchronous locks. It requires the multi-thread
/// runtime: it panics under a current_thread one, which is why the async
/// tests below ask for `flavor = "multi_thread"`.
use tokio::task::block_in_place;

use crate::scanner::{
    is_reserved_name, FileEntry, ScanResult, SPECIAL_ALL_NAME, SPECIAL_UNTAGGED_NAME,
};

const ROOT_INODE: u64 = 1;
const ALL_INODE: u64 = 2;
const UNTAGGED_INODE: u64 = 3;
const TTL: Duration = Duration::from_secs(1);

/// One xattr per tag, with an empty value: `setfattr -n user.tag.rock` adds a
/// tag, `setfattr -x user.tag.rock` removes it and `getfattr` lists them.
/// The `user.` namespace is the only one unprivileged processes may use.
const XATTR_TAG_PREFIX: &str = "user.tag.";
/// All tags comma-joined, read-only. Same name and format KDE uses, so
/// Dolphin can show the tags.
const XATTR_XDG_TAGS: &str = "user.xdg.tags";

/// What an xattr name refers to.
#[derive(Debug, PartialEq, Eq)]
enum XattrName<'a> {
    Tag(&'a str),
    XdgTags,
    Other,
}

fn parse_xattr_name(name: &str) -> XattrName<'_> {
    if name == XATTR_XDG_TAGS {
        XattrName::XdgTags
    } else if let Some(tag) = name.strip_prefix(XATTR_TAG_PREFIX) {
        XattrName::Tag(tag)
    } else {
        XattrName::Other
    }
}

/// Whether a tag name (from an xattr, a tag rename, or `mkdir`) would be a
/// usable directory name that does not collide with the special directories
/// at the root.
fn valid_tag_name(tag: &str) -> bool {
    !tag.is_empty() && !tag.contains('/') && tag != "." && tag != ".." && !is_reserved_name(tag)
}

/// Answer an xattr read the way the kernel asks for it: size 0 is a probe
/// for the length, a buffer too small for the data is ERANGE.
fn xattr_reply(data: Vec<u8>, size: u32) -> FuseResult<ReplyXAttr> {
    if size == 0 {
        Ok(ReplyXAttr::Size(data.len() as u32))
    } else if data.len() > size as usize {
        Err(libc::ERANGE.into())
    } else {
        Ok(ReplyXAttr::Data(Bytes::from(data)))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SpecialKind {
    All,
    Untagged,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum InodeEntry {
    /// Virtual directory identified by its tag set
    Dir(BTreeSet<String>),
    /// Special flat directory (_all or _untagged)
    SpecialDir(SpecialKind),
    /// File identified by its basename (key into files map)
    File(String),
}

/// Inode tables that grow dynamically as paths are looked up.
struct InodeTable {
    inodes: HashMap<u64, InodeEntry>,
    dir_to_inode: HashMap<BTreeSet<String>, u64>,
    file_to_inode: HashMap<String, u64>,
    next_inode: u64,
}

impl InodeTable {
    fn new() -> Self {
        let mut tbl = Self {
            inodes: HashMap::new(),
            dir_to_inode: HashMap::new(),
            file_to_inode: HashMap::new(),
            next_inode: 4, // 1=root, 2=_all, 3=_untagged
        };
        // Pre-register root inode
        tbl.inodes
            .insert(ROOT_INODE, InodeEntry::Dir(BTreeSet::new()));
        tbl.dir_to_inode.insert(BTreeSet::new(), ROOT_INODE);
        // Pre-register special directory inodes
        tbl.inodes
            .insert(ALL_INODE, InodeEntry::SpecialDir(SpecialKind::All));
        tbl.inodes.insert(
            UNTAGGED_INODE,
            InodeEntry::SpecialDir(SpecialKind::Untagged),
        );
        tbl
    }

    fn get_or_alloc_dir(&mut self, tags: &BTreeSet<String>) -> u64 {
        if let Some(&ino) = self.dir_to_inode.get(tags) {
            return ino;
        }
        let ino = self.next_inode;
        self.next_inode += 1;
        self.dir_to_inode.insert(tags.clone(), ino);
        self.inodes.insert(ino, InodeEntry::Dir(tags.clone()));
        log::debug!("Allocated dir inode {} for tags {:?}", ino, tags);
        ino
    }

    fn get_or_alloc_file(&mut self, basename: &str) -> u64 {
        if let Some(&ino) = self.file_to_inode.get(basename) {
            return ino;
        }
        let ino = self.next_inode;
        self.next_inode += 1;
        self.file_to_inode.insert(basename.to_string(), ino);
        self.inodes
            .insert(ino, InodeEntry::File(basename.to_string()));
        log::debug!("Allocated file inode {} for {:?}", ino, basename);
        ino
    }

    fn get(&self, ino: u64) -> Option<&InodeEntry> {
        self.inodes.get(&ino)
    }

    fn remove_file(&mut self, basename: &str) {
        if let Some(ino) = self.file_to_inode.remove(basename) {
            self.inodes.remove(&ino);
            log::debug!("Removed file inode {} for {:?}", ino, basename);
        }
    }

    fn remove_dir(&mut self, tags: &BTreeSet<String>) {
        if let Some(ino) = self.dir_to_inode.remove(tags) {
            self.inodes.remove(&ino);
            log::debug!("Removed dir inode {} for tags {:?}", ino, tags);
        }
    }

    /// Move a file's inode number to a new basename, keeping the number.
    ///
    /// Does nothing when `old_bn` was never looked up: the table grows
    /// lazily and no op needs the entry to exist beforehand.
    fn rename_file(&mut self, old_bn: &str, new_bn: &str) {
        let Some(ino) = self.file_to_inode.remove(old_bn) else {
            return;
        };
        debug_assert!(
            !self.file_to_inode.contains_key(new_bn),
            "rename target basename {:?} already has an inode",
            new_bn
        );
        self.file_to_inode.insert(new_bn.to_string(), ino);
        self.inodes
            .insert(ino, InodeEntry::File(new_bn.to_string()));
        log::debug!(
            "Renamed file inode {} from {:?} to {:?}",
            ino,
            old_bn,
            new_bn
        );
    }

    /// Re-key every directory inode whose tag set contains `old_tag`,
    /// replacing the tag with `new_tag` and keeping the numbers.
    ///
    /// Orphan keys are included: a root lookup can allocate a tag set that
    /// only exists inside a larger one (`{rock}` when only `{music, rock}`
    /// does). Left behind, such an orphan key hands its number to a
    /// different tag on a later rename; see
    /// docs/adr/0001-rename-moves-inode-numbers.md.
    ///
    /// Collision-free under the invariant that every tag in a
    /// `dir_to_inode` key also has a `by_tags` entry: `rename_tag` rejects
    /// `new_tag` when `by_tags` has it, so no key can contain `new_tag`,
    /// and distinct old keys map to distinct new keys.
    fn rename_tag(&mut self, old_tag: &str, new_tag: &str) {
        // Collect first: re-keying while iterating would mutate the map.
        // A move's target key can never be another move's source key
        // (targets contain new_tag, sources contain old_tag, and the two
        // differ), so applying the moves in any order cannot interfere.
        let moves: Vec<(BTreeSet<String>, BTreeSet<String>, u64)> = self
            .dir_to_inode
            .iter()
            .filter(|(tags, _)| tags.contains(old_tag))
            .map(|(tags, &ino)| {
                let mut new_key = tags.clone();
                new_key.remove(old_tag);
                new_key.insert(new_tag.to_string());
                (tags.clone(), new_key, ino)
            })
            .collect();
        for (old_key, new_key, ino) in moves {
            debug_assert!(
                !self.dir_to_inode.contains_key(&new_key),
                "rename target tag set {:?} already has an inode",
                new_key
            );
            self.dir_to_inode.remove(&old_key);
            self.dir_to_inode.insert(new_key.clone(), ino);
            log::debug!("Re-keyed dir inode {} to tags {:?}", ino, new_key);
            self.inodes.insert(ino, InodeEntry::Dir(new_key));
        }
    }
}

/// Names in a stable order, for emitting directory entries.
///
/// readdir is paged: the kernel calls it repeatedly with a growing offset and
/// each call rebuilds the whole entry list, so the order must be identical
/// every time or a page boundary lands in a different place than the previous
/// call assumed. HashSet iteration order is not identical - every HashSet gets
/// its own hash seed, so a freshly built one iterates differently. That
/// silently dropped and duplicated entries on directories big enough to page
/// (~14k of 40k files missing, ~10k repeated). Tag entries come from a
/// BTreeSet and are already ordered; only file names need this.
/// Render a tag set the way the tag change log prints it.
fn fmt_tags(tags: &BTreeSet<String>) -> String {
    tags.iter().cloned().collect::<Vec<_>>().join(",")
}

fn sorted_names(names: &HashSet<String>) -> Vec<&String> {
    let mut v: Vec<&String> = names.iter().collect();
    v.sort_unstable();
    v
}

/// What a name denotes under a parent directory - see
/// [`FsState::denotation`].
#[derive(Debug)]
enum Denotation {
    /// A file with this basename is visible under the parent.
    File,
    /// A tag dir with this name is visible under the parent, carrying the
    /// tag set its inode will have. A visible file always wins the name,
    /// so a tag dir never accompanies a file.
    TagDir(BTreeSet<String>),
}

/// All mutable filesystem state, protected by a single RwLock.
struct FsState {
    files: HashMap<String, FileEntry>,
    tagdirs: HashMap<BTreeSet<String>, HashSet<PathBuf>>,
    by_tags: HashMap<String, HashSet<String>>,
    inode_table: InodeTable,
    /// tag -> the tagdirs keys containing it.
    ///
    /// get_avail_tags used to scan every key in tagdirs on every call, and it
    /// is called on every lookup: 259us per root lookup on a tree with 3000
    /// tag sets, against 2us for the same lookup on the source. This lets it
    /// scan only the keys that can possibly match, and its key set doubles as
    /// the list of tags that exist, which is the answer at the root.
    tag_index: HashMap<String, HashSet<BTreeSet<String>>>,
}

impl FsState {
    /// Tag sets arriving here are assumed to contain no reserved names
    /// (_all/_untagged): scan_tree enforces that at mount time, and its
    /// docs explain why the names are reserved. A future rescan pipeline
    /// (inotify) must apply the same rule when reconciling new data.
    fn new(
        files: HashMap<String, FileEntry>,
        tagdirs: HashMap<BTreeSet<String>, HashSet<PathBuf>>,
        by_tags: HashMap<String, HashSet<String>>,
    ) -> Self {
        let mut state = Self {
            files,
            tagdirs,
            by_tags,
            inode_table: InodeTable::new(),
            tag_index: HashMap::new(),
        };
        state.rebuild_tag_index();
        state
    }

    fn rebuild_tag_index(&mut self) {
        self.tag_index.clear();
        for key in self.tagdirs.keys() {
            for tag in key {
                self.tag_index
                    .entry(tag.clone())
                    .or_default()
                    .insert(key.clone());
            }
        }
    }

    /// Record a physical directory for a tag set, keeping tag_index in step.
    fn add_tagdir(&mut self, key: BTreeSet<String>, path: PathBuf) {
        for tag in &key {
            self.tag_index
                .entry(tag.clone())
                .or_default()
                .insert(key.clone());
        }
        self.tagdirs.entry(key).or_default().insert(path);
    }

    /// Drop a tag set entirely, keeping tag_index in step.
    fn remove_tagdir(&mut self, key: &BTreeSet<String>) {
        for tag in key {
            if let Some(keys) = self.tag_index.get_mut(tag) {
                keys.remove(key);
                // A tag with no directories left no longer exists.
                if keys.is_empty() {
                    self.tag_index.remove(tag);
                }
            }
        }
        self.tagdirs.remove(key);
    }

    /// Return tags that can still be navigated into from the current tag set.
    fn get_avail_tags(&self, current_tags: &BTreeSet<String>) -> BTreeSet<String> {
        // At the root every tag set matches, so the answer is every tag that
        // exists - which is exactly what tag_index is keyed by.
        if current_tags.is_empty() {
            return self.tag_index.keys().cloned().collect();
        }
        // Otherwise only keys holding the rarest of the current tags can be
        // supersets of all of them, so scan those instead of every key.
        let Some(candidates) = current_tags
            .iter()
            .filter_map(|t| self.tag_index.get(t))
            .min_by_key(|keys| keys.len())
        else {
            return BTreeSet::new();
        };
        let mut result = BTreeSet::new();
        for key in candidates {
            if current_tags.is_subset(key) {
                for tag in key {
                    if !current_tags.contains(tag) && !result.contains(tag) {
                        result.insert(tag.clone());
                    }
                }
            }
        }
        result
    }

    /// True when a file with this basename is visible in a directory
    /// carrying `tags`: the file must exist and carry every tag of the
    /// directory. The bulk form of the same test is `get_matching_files`,
    /// which readdir uses to plan the listing.
    fn file_visible(&self, tags: &BTreeSet<String>, name: &str) -> bool {
        self.files
            .get(name)
            .is_some_and(|fe| tags.is_subset(&fe.tags))
    }

    /// True when the tag `name` can still be navigated into from a
    /// directory carrying `tags`. The empty tag set - the root - answers
    /// straight from the index keys: `get_avail_tags` would clone every
    /// known tag just to test one name.
    fn tag_available(&self, tags: &BTreeSet<String>, name: &str) -> bool {
        if tags.is_empty() {
            return self.tag_index.contains_key(name);
        }
        self.get_avail_tags(tags).contains(name)
    }

    /// What `(parent, name)` denotes: a visible file, a visible tag dir
    /// (with the child's tag set), or nothing. `lookup`, `rename` and
    /// `unlink` resolve through this, the single source of truth for name
    /// denotation, so they cannot drift apart on what an address means -
    /// the rules once lived as separate copies in each handler and did
    /// drift: with a file and a tag sharing a basename, `rename` operated
    /// on the object the user did not address.
    ///
    /// The rules:
    /// - the root shows no files, only tag dirs (callers handle the
    ///   special dir names before asking);
    /// - a tag dir shows a file only when the file carries every tag of
    ///   the dir, and a visible file wins its name over a same-named tag
    ///   dir;
    /// - special dirs denote files only: `_all` shows every file,
    ///   `_untagged` only untagged ones; no tag dir is ever denoted there.
    fn denotation(&self, parent: u64, name: &str) -> Option<Denotation> {
        match self.inode_table.get(parent) {
            Some(InodeEntry::Dir(tags)) => {
                if parent != ROOT_INODE && self.file_visible(tags, name) {
                    return Some(Denotation::File);
                }
                if !self.tag_available(tags, name) {
                    return None;
                }
                let mut child_tags = tags.clone();
                child_tags.insert(name.to_string());
                Some(Denotation::TagDir(child_tags))
            }
            Some(InodeEntry::SpecialDir(SpecialKind::All)) => {
                self.files.contains_key(name).then_some(Denotation::File)
            }
            Some(InodeEntry::SpecialDir(SpecialKind::Untagged)) => self
                .files
                .get(name)
                .is_some_and(|fe| fe.tags.is_empty())
                .then_some(Denotation::File),
            // A file inode has no children to denote.
            _ => None,
        }
    }

    /// The tag set a parent contributes to a retag of the file `name`:
    /// the directory's own tags, the file's actual tags under `_all`,
    /// none under `_untagged` or at the root. `rename` asks for both
    /// endpoints of a move: the source gives the starting set, the
    /// destination the target. Anything that is not a directory - a
    /// file inode, an unknown inode - is ENOENT.
    ///
    /// Only `rename` uses this. `create`, `rmdir` and `mkdir` compute
    /// the parent's tags inline on purpose: inside a special dir those
    /// operations refuse with EPERM instead of resolving a baseline,
    /// so folding them in here would change their error semantics.
    fn retag_baseline(&self, parent: u64, name: &str) -> Result<BTreeSet<String>, Errno> {
        match self.inode_table.get(parent) {
            Some(InodeEntry::Dir(tags)) if parent != ROOT_INODE => Ok(tags.clone()),
            Some(InodeEntry::Dir(_)) => Ok(BTreeSet::new()),
            // Special dirs hold no tags of their own, so under `_all`
            // the retag baseline is the file's actual tags.
            Some(InodeEntry::SpecialDir(SpecialKind::All)) => Ok(self
                .files
                .get(name)
                .map(|fe| fe.tags.clone())
                .unwrap_or_default()),
            Some(InodeEntry::SpecialDir(SpecialKind::Untagged)) => Ok(BTreeSet::new()),
            // A file inode parents nothing.
            _ => Err(Errno::from(libc::ENOENT)),
        }
    }

    /// Return basenames of files with no tags.
    fn get_untagged_files(&self) -> HashSet<String> {
        self.files
            .iter()
            .filter(|(_, entry)| entry.tags.is_empty())
            .map(|(basename, _)| basename.clone())
            .collect()
    }

    /// Per-tag file sets plus the index of the smallest one.
    /// None if any tag is unknown (no file can match).
    fn tag_sets(&self, tags: &BTreeSet<String>) -> Option<(Vec<&HashSet<String>>, usize)> {
        let mut sets = Vec::with_capacity(tags.len());
        for tag in tags {
            sets.push(self.by_tags.get(tag)?);
        }
        let small = sets.iter().enumerate().min_by_key(|(_, s)| s.len())?.0;
        Some((sets, small))
    }

    fn in_all(sets: &[&HashSet<String>], small: usize, bn: &str) -> bool {
        sets.iter()
            .enumerate()
            .all(|(i, s)| i == small || s.contains(bn))
    }

    /// Return basenames of files matching all the given tags.
    /// Scans the rarest tag's set, so cost is bounded by the smallest tag,
    /// not by the first one alphabetically.
    fn get_matching_files(&self, tags: &BTreeSet<String>) -> HashSet<String> {
        if tags.is_empty() {
            return self.files.keys().cloned().collect();
        }
        let Some((sets, small)) = self.tag_sets(tags) else {
            return HashSet::new();
        };
        sets[small]
            .iter()
            .filter(|bn| Self::in_all(&sets, small, bn))
            .cloned()
            .collect()
    }

    /// Count files matching all the given tags without building any set.
    /// O(1) for zero or one tag, O(k * smallest set) beyond that.
    fn count_matching_files(&self, tags: &BTreeSet<String>) -> usize {
        if tags.is_empty() {
            return self.files.len();
        }
        let Some((sets, small)) = self.tag_sets(tags) else {
            return 0;
        };
        if sets.len() == 1 {
            return sets[0].len();
        }
        sets[small]
            .iter()
            .filter(|bn| Self::in_all(&sets, small, bn))
            .count()
    }

    /// Get or create a physical directory for a tag set.
    /// Returns the relative path to the directory.
    fn get_dir_for_tags(
        &mut self,
        tags: &BTreeSet<String>,
        root: &Path,
    ) -> std::io::Result<PathBuf> {
        let key = tags.clone();

        // If tagdirs already has this key, return the lexicographically first path
        if let Some(dirs) = self.tagdirs.get(&key) {
            if let Some(first) = dirs.iter().min() {
                return Ok(first.clone());
            }
        }

        // For empty tag set, return empty path (source root)
        if tags.is_empty() {
            let path = PathBuf::from("");
            self.add_tagdir(key, path.clone());
            return Ok(path);
        }

        // Construct path from sorted tags
        let sorted_tags: Vec<&String> = tags.iter().collect();
        let rel_path: PathBuf = sorted_tags.iter().map(|s| s.as_str()).collect();
        let full_path = root.join(&rel_path);

        std::fs::create_dir_all(&full_path)?;

        self.add_tagdir(key, rel_path.clone());

        // Ensure all tags have entries in by_tags
        for tag in tags {
            self.by_tags.entry(tag.clone()).or_default();
        }

        Ok(rel_path)
    }

    /// The final tag set of a file being renamed: the destination's tag
    /// set added, the source's removed, and the memberships outside the
    /// two surviving, applied to the file's actual tags.
    ///
    /// Both rename paths compute the survivor's tags this way - the plain
    /// relocation in `TagFs::rename_common` and the overwrite replace in
    /// [`FsState::rename_file_onto`] (ADR 0002) - so tag behaviour never
    /// depends on whether the destination existed. `old_base` and
    /// `new_base` are the retag baselines of the source and destination
    /// parents ([`FsState::retag_baseline`]).
    fn survivor_tags(
        file_tags: &BTreeSet<String>,
        old_base: &BTreeSet<String>,
        new_base: &BTreeSet<String>,
    ) -> BTreeSet<String> {
        let mut final_tags: BTreeSet<String> = file_tags.difference(old_base).cloned().collect();
        final_tags.extend(new_base.iter().cloned());
        final_tags
    }

    /// The relative ffn of the file with basename `bn` inside the tag-set
    /// directory `dir`; `dir` is empty for the source root, where the file
    /// sits at the top level. Consumers: the plain relocation
    /// ([`FsState::relocate_file`]), the overwrite replace
    /// ([`FsState::rename_file_onto`]), the retag in
    /// [`FsState::add_remove_tags`], and the `create` handler.
    fn ffn_in_dir(dir: &Path, bn: &str) -> PathBuf {
        if dir.as_os_str().is_empty() {
            PathBuf::from(bn)
        } else {
            dir.join(bn)
        }
    }

    /// Move a file to its final home under a plain rename, in one physical
    /// step: every guard runs before the first `rename(2)`, and the state
    /// commit happens only after it, so a refused or failed rename leaves
    /// disk and state exactly as they were. `TagFs::rename_common`'s plain
    /// path is the consumer; it used to commit twice - rename the basename,
    /// then retag - and a retag refusal after the first commit left the
    /// file renamed but not moved.
    ///
    /// The overwrite path ([`FsState::rename_file_onto`]) keeps its own
    /// ordering: ADR 0002 puts its atomic replace first, and the move to
    /// the final home is a separate, later step there.
    ///
    /// Contract: `old_bn` exists and `final_tags` is the survivor's final
    /// tag set ([`FsState::survivor_tags`]). A `new_bn` differing from
    /// `old_bn` is free in the files map - the caller's denotation checks
    /// establish that; a same-name call (`new_bn == old_bn`) is a pure
    /// retag and the file is its own destination. A refusal can leave the
    /// final tag set's directory pre-created, the same harmless leak
    /// `add_remove_tags` has.
    fn relocate_file(
        &mut self,
        old_bn: &str,
        new_bn: &str,
        final_tags: &BTreeSet<String>,
        root: &Path,
    ) -> std::io::Result<()> {
        let entry = self
            .files
            .get(old_bn)
            .ok_or_else(|| std::io::Error::from_raw_os_error(libc::ENOENT))?;
        let old_ffn = entry.ffn.clone();
        let old_tags = entry.tags.clone();

        // The final home. An unchanged tag set keeps the file's current
        // directory: a plain rename only re-bases the name, and moving to
        // the tag set's first registered directory would relocate the file
        // in multi-path layouts (`rock/` and `rock/rock/` are both the tag
        // set `{rock}`). A changed tag set moves the file to its new tags'
        // directory, created when new.
        let dir = if final_tags == &old_tags {
            old_ffn
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_default()
        } else {
            self.get_dir_for_tags(final_tags, root)?
        };
        let final_ffn = Self::ffn_in_dir(&dir, new_bn);

        // Refuse to clobber a physical file at the final home. The file's
        // own current path is the one exception: when the final home is
        // where the file already is, there is nothing to move.
        if final_ffn != old_ffn {
            let full_final = root.join(&final_ffn);
            if full_final.exists() {
                return Err(std::io::Error::from_raw_os_error(libc::EEXIST));
            }

            // The one physical step: the file lands in its final home in
            // a single rename(2). A failure here leaves state untouched.
            std::fs::rename(root.join(&old_ffn), &full_final)?;
        }

        // Commit: the file stands at its final home under the new basename,
        // carrying the final tag set. These steps cannot fail, so within
        // the process the move and the state either both happen or neither
        // does, and a crash leaves a single file on disk - at the old or
        // the final path - that a rescan reconciles.
        let mut entry = self.files.remove(old_bn).unwrap();
        entry.ffn = final_ffn;
        entry.tags = final_tags.clone();
        self.files.insert(new_bn.to_string(), entry);
        for tag in &old_tags {
            if let Some(set) = self.by_tags.get_mut(tag) {
                set.remove(old_bn);
            }
        }
        for tag in final_tags {
            self.by_tags
                .entry(tag.clone())
                .or_default()
                .insert(new_bn.to_string());
        }

        // Move the inode number to the new basename so references the
        // kernel still holds (cached dentries, open fds, dir snapshots)
        // keep resolving (ADR 0001). A file that was never looked up gets
        // no inode; the next lookup allocates one.
        self.inode_table.rename_file(old_bn, new_bn);

        if old_bn != new_bn {
            log::debug!(
                "tag change: {} renamed to {} [{}]",
                old_bn,
                new_bn,
                fmt_tags(final_tags)
            );
        } else if *final_tags != old_tags {
            log::debug!(
                "tag change: {} [{}] -> [{}]",
                old_bn,
                fmt_tags(&old_tags),
                fmt_tags(final_tags)
            );
        }

        Ok(())
    }

    /// Rename a file onto an existing basename, replacing it - POSIX
    /// `rename(2)` overwrite semantics (ADR 0002). The displaced file
    /// dies: state, tag membership, physical file, inode number.
    ///
    /// The survivor's final tag set is [`FsState::survivor_tags`], the
    /// same difference the plain rename path applies: its tags outside
    /// the source and destination tag sets survive, so an overwrite
    /// rename keeps the memberships a rename to a free name would keep,
    /// and the survivor lands in the directory of the resulting tag set.
    ///
    /// The caller reaches this only when the destination basename is
    /// visible under the destination parent, so the displaced file is
    /// well defined; `new_bn` must differ from `old_bn` (the same-name
    /// case is a pure retag and never collides).
    ///
    /// Physical ordering is crash-first: one `rename(2)` atomically
    /// replaces the displaced file with the survivor, and only then
    /// does state change. When the survivor's final home differs from
    /// the displaced file's path, a second `rename(2)` moves it on -
    /// its source path is free by then, and a crash before that move
    /// leaves a single file at the displaced path that state agrees
    /// with; a rescan reconciles the tags. A failed or refused rename
    /// never leaves state and disk disagreeing: the atomic replace is
    /// the first physical step, so a permission error on the displaced
    /// file's directory fails the rename before anything moves. A
    /// refusal can leave the destination's tag directory pre-created -
    /// the same harmless leak `add_remove_tags` has.
    fn rename_file_onto(
        &mut self,
        old_bn: &str,
        new_bn: &str,
        old_base: &BTreeSet<String>,
        new_base: &BTreeSet<String>,
        root: &Path,
    ) -> std::io::Result<()> {
        let entry = self
            .files
            .get(old_bn)
            .ok_or_else(|| std::io::Error::from_raw_os_error(libc::ENOENT))?;
        let old_ffn = entry.ffn.clone();
        let old_tags = entry.tags.clone();
        let displaced = self
            .files
            .get(new_bn)
            .ok_or_else(|| std::io::Error::from_raw_os_error(libc::ENOENT))?;
        let displaced_ffn = displaced.ffn.clone();
        let displaced_tags = displaced.tags.clone();

        let final_tags = FsState::survivor_tags(&old_tags, old_base, new_base);

        // The survivor's final home: the directory of its tag set,
        // created when new.
        let dir = self.get_dir_for_tags(&final_tags, root)?;
        let final_ffn = Self::ffn_in_dir(&dir, new_bn);

        let full_old = root.join(&old_ffn);
        let full_displaced = root.join(&displaced_ffn);
        let full_final = root.join(&final_ffn);

        // Refuse to clobber a physical file state does not know about -
        // unless it is the survivor itself (a scanner-suffixed duplicate
        // can have its ffn equal to the rename target's path; the
        // replace below moves the survivor away, freeing it) or the
        // displaced file's own path (the replace's target).
        if full_final.exists() && full_final != full_old && full_final != full_displaced {
            return Err(std::io::Error::from_raw_os_error(libc::EEXIST));
        }

        // Replace the displaced file atomically: one rename(2), so the
        // replacement either happened or nothing did. A permission
        // error on the displaced file's directory fails here, with state
        // untouched and the survivor unmoved.
        std::fs::rename(&full_old, &full_displaced)?;

        // The displaced file dies: tag membership, state, inode. Its
        // tags die with it.
        self.files.remove(new_bn);
        for tag in &displaced_tags {
            if let Some(set) = self.by_tags.get_mut(tag) {
                set.remove(new_bn);
            }
        }
        self.inode_table.remove_file(new_bn);

        // The survivor stands at the displaced file's path under the new
        // basename, carrying its final tag set.
        let mut entry = self.files.remove(old_bn).unwrap();
        entry.ffn = displaced_ffn.clone();
        entry.tags = final_tags.clone();
        self.files.insert(new_bn.to_string(), entry);
        for tag in &old_tags {
            if let Some(set) = self.by_tags.get_mut(tag) {
                set.remove(old_bn);
            }
        }
        for tag in &final_tags {
            self.by_tags
                .entry(tag.clone())
                .or_default()
                .insert(new_bn.to_string());
        }

        // The displaced inode number dies with the file (`next_inode`
        // never reuses numbers); the survivor keeps its number under the
        // new name (ADR 0001).
        self.inode_table.rename_file(old_bn, new_bn);

        log::debug!(
            "tag change: {} deleted [{}]",
            new_bn,
            fmt_tags(&displaced_tags)
        );
        log::debug!(
            "tag change: {} renamed to {} [{}]",
            old_bn,
            new_bn,
            fmt_tags(&final_tags)
        );

        // Move the survivor on when its final home differs from the
        // displaced file's path. The source path is free now, and a
        // crash before this leaves a single file at the displaced path
        // that state agrees with.
        if final_ffn != displaced_ffn {
            std::fs::rename(&full_displaced, &full_final)?;
            self.files
                .get_mut(new_bn)
                .expect("survivor committed above")
                .ffn = final_ffn;
        }

        Ok(())
    }

    /// Add and/or remove tags from a file by moving it physically.
    fn add_remove_tags(
        &mut self,
        bn: &str,
        tags_to_add: &BTreeSet<String>,
        tags_to_remove: &BTreeSet<String>,
        root: &Path,
    ) -> std::io::Result<()> {
        let entry = self
            .files
            .get(bn)
            .ok_or_else(|| std::io::Error::from_raw_os_error(libc::ENOENT))?;
        let old_ffn = entry.ffn.clone();
        let old_tags = entry.tags.clone();

        // Compute new tags
        let mut new_tags = old_tags.clone();
        for tag in tags_to_add {
            new_tags.insert(tag.clone());
        }
        for tag in tags_to_remove {
            new_tags.remove(tag);
        }

        // Get or create target directory
        let dir = self.get_dir_for_tags(&new_tags, root)?;

        // Build new ffn
        let new_ffn = Self::ffn_in_dir(&dir, bn);

        // Check physical destination doesn't exist (unless it's the same file)
        if new_ffn != old_ffn {
            let full_new = root.join(&new_ffn);
            if full_new.exists() {
                return Err(std::io::Error::from_raw_os_error(libc::EEXIST));
            }

            // Physical move
            let full_old = root.join(&old_ffn);
            std::fs::rename(&full_old, &full_new)?;
        }

        // Update files map
        let entry = self.files.get_mut(bn).unwrap();
        entry.ffn = new_ffn;
        entry.tags = new_tags.clone();

        // Update by_tags: add
        for tag in tags_to_add {
            self.by_tags
                .entry(tag.clone())
                .or_default()
                .insert(bn.to_string());
        }
        // Update by_tags: remove
        for tag in tags_to_remove {
            if let Some(set) = self.by_tags.get_mut(tag) {
                set.remove(bn);
            }
        }

        if new_tags != old_tags {
            log::debug!(
                "tag change: {} [{}] -> [{}]",
                bn,
                fmt_tags(&old_tags),
                fmt_tags(&new_tags)
            );
        }

        Ok(())
    }

    /// Replace every component of a relative path equal to `old_tag` with
    /// `new_tag`. This is the canonical rule for the directory paths a tag
    /// rename moves in state (tagdirs); the physical renames in `rename_tag`
    /// must touch the same components. File ffns keep their basename -
    /// see [`replace_tag_in_ffn`].
    fn replace_tag_in_path(path: &Path, old_tag: &str, new_tag: &str) -> PathBuf {
        let components: Vec<String> = path
            .components()
            .map(|c| {
                let s = c.as_os_str().to_string_lossy().to_string();
                if s == old_tag {
                    new_tag.to_string()
                } else {
                    s
                }
            })
            .collect();
        if components.is_empty() {
            PathBuf::new()
        } else {
            components.iter().collect()
        }
    }

    /// Replace every component of a file's ffn equal to `old_tag` with
    /// `new_tag`, except the basename.
    ///
    /// A file's tags come from its parent directories, so every component
    /// above the basename is a tag component and follows the
    /// [`replace_tag_in_path`] rule. The basename is the file's on-disk
    /// name, and a tag rename moves directories, never files, so it must
    /// survive: rewriting it left the ffn pointing at a path no file
    /// occupies - the file stayed listed under its tags but unreadable.
    fn replace_tag_in_ffn(ffn: &Path, old_tag: &str, new_tag: &str) -> PathBuf {
        let basename = ffn.file_name().unwrap_or(ffn.as_os_str());
        let parent = ffn.parent().unwrap_or(Path::new(""));
        Self::replace_tag_in_path(parent, old_tag, new_tag).join(basename)
    }

    /// Rename a tag across the entire filesystem.
    fn rename_tag(&mut self, old_tag: &str, new_tag: &str, root: &Path) -> std::io::Result<()> {
        if old_tag == new_tag {
            return Ok(());
        }

        // Reject names that would collide with existing entries: the special
        // directories `_all`/`_untagged` (EINVAL), or an existing file
        // basename (EEXIST). A name that is already a tag is rejected below.
        if !valid_tag_name(new_tag) {
            return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
        }
        if self.files.contains_key(new_tag) {
            return Err(std::io::Error::from_raw_os_error(libc::EEXIST));
        }
        if self.by_tags.contains_key(new_tag) {
            return Err(std::io::Error::from_raw_os_error(libc::EEXIST));
        }

        // Collect the unique directory rename operations needed.
        //
        // A path can carry old_tag in more than one component: the scanner
        // dedups tag sets, so `rock/rock` holds the tag `rock` once but has
        // two components. Every occurrence gets its own rename point, so the
        // physical tree ends up exactly where replace_tag_in_path says it is
        // in state - and where a rescan of the renamed tree would find it.
        // Stopping at the first component left inner occurrences on disk
        // under the old name while state recorded them renamed: files listed
        // under their tags but unreadable.
        //
        // A rename point is the path prefix up to and including one old_tag
        // component, with that component replaced: "music/rock" renaming
        // "music" renames "music"; "rock/rock" renaming "rock" renames
        // "rock" and "rock/rock".
        let mut rename_points: HashSet<(PathBuf, PathBuf)> = HashSet::new();
        for (tag_set, paths) in &self.tagdirs {
            if tag_set.contains(old_tag) {
                for p in paths {
                    let mut prefix = PathBuf::new();
                    for component in p.components() {
                        let s = component.as_os_str().to_string_lossy();
                        prefix.push(component);
                        if s == old_tag {
                            let mut new_prefix =
                                prefix.parent().map(|p| p.to_path_buf()).unwrap_or_default();
                            new_prefix.push(new_tag);
                            rename_points.insert((prefix.clone(), new_prefix));
                        }
                    }
                }
            }
        }

        // Deepest first: a nested occurrence is renamed in place before an
        // ancestor rename carries it along. The other order would move the
        // ancestor out from under the recorded child path, the child rename
        // would find nothing to rename, and disk would desync from state.
        let mut rename_list: Vec<(PathBuf, PathBuf)> = rename_points.into_iter().collect();
        rename_list.sort_by(|a, b| {
            let ac = a.0.components().count();
            let bc = b.0.components().count();
            bc.cmp(&ac)
        });

        // Execute physical renames
        for (old_path, new_path) in &rename_list {
            let full_old = root.join(old_path);
            let full_new = root.join(new_path);
            if full_old.exists() && !full_new.exists() {
                std::fs::rename(&full_old, &full_new)?;
            }
        }

        // Update tagdirs: replace old_tag with new_tag in keys and paths
        let old_tagdirs: Vec<(BTreeSet<String>, HashSet<PathBuf>)> = self.tagdirs.drain().collect();
        for (mut tag_set, paths) in old_tagdirs {
            if tag_set.contains(old_tag) {
                tag_set.remove(old_tag);
                tag_set.insert(new_tag.to_string());
                let new_paths: HashSet<PathBuf> = paths
                    .iter()
                    .map(|p| Self::replace_tag_in_path(p, old_tag, new_tag))
                    .collect();
                self.tagdirs.entry(tag_set).or_default().extend(new_paths);
            } else {
                self.tagdirs.entry(tag_set).or_default().extend(paths);
            }
        }

        // tagdirs was rebuilt wholesale above, so redo the index from it.
        self.rebuild_tag_index();

        // Move the dir inode numbers to the new tag set, orphan keys
        // included (InodeTable::rename_tag documents why).
        self.inode_table.rename_tag(old_tag, new_tag);

        // Update by_tags
        let file_set = self.by_tags.remove(old_tag).unwrap_or_default();
        self.by_tags.insert(new_tag.to_string(), file_set);

        // Update files: swap the tag in the tags set and the ffn (basename
        // kept - replace_tag_in_ffn).
        for (bn, entry) in self.files.iter_mut() {
            if entry.tags.contains(old_tag) {
                let old_tags = entry.tags.clone();
                entry.tags.remove(old_tag);
                entry.tags.insert(new_tag.to_string());
                entry.ffn = Self::replace_tag_in_ffn(&entry.ffn, old_tag, new_tag);
                log::debug!(
                    "tag change: {} [{}] -> [{}]",
                    bn,
                    fmt_tags(&old_tags),
                    fmt_tags(&entry.tags)
                );
            }
        }

        Ok(())
    }
}

/// A directory's entries, plus the physical paths still to be stat'ed given
/// as (index into entries, path).
type DirPlan = (Vec<SnapEntry>, Vec<(usize, PathBuf)>);

/// One directory entry, held in an open directory's snapshot.
/// Carries the attributes too, so readdirplus needs no further stat.
struct SnapEntry {
    inode: u64,
    kind: FileType,
    name: OsString,
    attr: FileAttr,
}

pub struct TagFs {
    root: PathBuf,
    state: RwLock<FsState>,
    /// Entry list per open directory handle, built once in opendir.
    ///
    /// readdir is paged: the kernel re-calls it with a growing offset, and
    /// rebuilding the list per call meant O(entries) work and one stat per
    /// file *per page*, so a full listing cost O(entries * pages) stats -
    /// ~400 rebuilds and 5s for 40k files locally, far worse over a network
    /// mount. Snapshotting at open makes that one build per listing and a
    /// page a slice. Entries added or removed mid-listing are not reflected,
    /// which is normal readdir behaviour.
    dir_handles: Mutex<HashMap<u64, Arc<Vec<SnapEntry>>>>,
    next_fh: AtomicU64,
}

impl TagFs {
    pub fn new(root: PathBuf, scan: ScanResult) -> Self {
        Self {
            root,
            state: RwLock::new(FsState::new(scan.files, scan.tagdirs, scan.by_tags)),
            dir_handles: Mutex::new(HashMap::new()),
            // fuse3 reads fh 0 as "stateless", so hand out handles from 1.
            next_fh: AtomicU64::new(1),
        }
    }

    /// Build the full entry list for a directory, in stable order.
    ///
    /// Two phases on purpose. Planning touches only memory and runs under the
    /// state lock; the stats then run with no lock held. Doing the stats under
    /// the lock meant a listing of N files blocked every other operation on
    /// the filesystem for N stats - on a network-backed source, N round trips.
    fn build_dir_entries(&self, inode: u64) -> FuseResult<Vec<SnapEntry>> {
        let (mut entries, pending) = {
            let mut state = self.state.write().unwrap();
            self.plan_dir_entries(inode, &mut state)?
        };

        for (idx, path) in pending {
            match Self::stat_attr(entries[idx].inode, &path) {
                Ok(attr) => {
                    entries[idx].kind = attr.kind;
                    entries[idx].attr = attr;
                }
                Err(e) => log::debug!(
                    "readdir: cannot stat {:?}: {:?}, listing as placeholder",
                    path,
                    e
                ),
            }
        }
        Ok(entries)
    }

    /// Plan a directory's entries without touching the disk.
    ///
    /// Returns the entries plus the physical paths still to be stat'ed, as
    /// (index into entries, path). File entries come back holding placeholder
    /// attributes, which is also what they keep if the stat later fails.
    fn plan_dir_entries(&self, inode: u64, state: &mut FsState) -> FuseResult<DirPlan> {
        let inode_entry = state.inode_table.get(inode).cloned();
        let mut entries = Vec::new();
        let mut pending = Vec::new();

        entries.push(SnapEntry {
            inode,
            kind: FileType::Directory,
            name: OsString::from("."),
            attr: self.dir_attr(inode, state),
        });
        // ".." points at the root for simplicity: a tag set has no one parent.
        entries.push(SnapEntry {
            inode: ROOT_INODE,
            kind: FileType::Directory,
            name: OsString::from(".."),
            attr: self.dir_attr(ROOT_INODE, state),
        });

        match inode_entry {
            Some(InodeEntry::Dir(ref tags)) => {
                let is_root = inode == ROOT_INODE;
                let avail_tags = state.get_avail_tags(tags);

                if is_root {
                    for (ino, name) in [
                        (ALL_INODE, SPECIAL_ALL_NAME),
                        (UNTAGGED_INODE, SPECIAL_UNTAGGED_NAME),
                    ] {
                        entries.push(SnapEntry {
                            inode: ino,
                            kind: FileType::Directory,
                            name: OsString::from(name),
                            attr: self.dir_attr(ino, state),
                        });
                    }
                }

                // Non-root: the matching files decide which names are taken.
                // A file visible here wins its name over a same-named tag
                // dir - the bulk form of the rule FsState::denotation
                // encodes for lookup and rename; the root never shows files.
                let matching = if is_root {
                    HashSet::new()
                } else {
                    state.get_matching_files(tags)
                };

                // Available tags as subdirectories (BTreeSet, already ordered).
                for tag in &avail_tags {
                    if matching.contains(tag) {
                        continue;
                    }
                    let mut child_tags = tags.clone();
                    child_tags.insert(tag.clone());
                    let child_ino = state.inode_table.get_or_alloc_dir(&child_tags);
                    entries.push(SnapEntry {
                        inode: child_ino,
                        kind: FileType::Directory,
                        name: OsString::from(tag),
                        attr: self.dir_attr(child_ino, state),
                    });
                }

                if !is_root {
                    for basename in sorted_names(&matching) {
                        self.plan_file_entry(&mut entries, &mut pending, basename, state);
                    }
                }
            }
            Some(InodeEntry::SpecialDir(ref kind)) => {
                let file_set = match kind {
                    SpecialKind::All => state.get_matching_files(&BTreeSet::new()),
                    SpecialKind::Untagged => state.get_untagged_files(),
                };
                for basename in sorted_names(&file_set) {
                    self.plan_file_entry(&mut entries, &mut pending, basename, state);
                }
            }
            _ => return Err(libc::ENOTDIR.into()),
        }

        Ok((entries, pending))
    }

    /// Append one file entry and queue its stat for after the lock is dropped.
    ///
    /// A file we know about but cannot stat - deleted or made unreachable
    /// behind our back - keeps the placeholder attributes set here. We know
    /// the name is there, so hiding it would turn a source problem into a
    /// silently short listing. Opening it will fail with the real error.
    fn plan_file_entry(
        &self,
        entries: &mut Vec<SnapEntry>,
        pending: &mut Vec<(usize, PathBuf)>,
        basename: &str,
        state: &mut FsState,
    ) {
        let ino = state.inode_table.get_or_alloc_file(basename);
        let Some(entry) = state.files.get(basename) else {
            return;
        };
        pending.push((entries.len(), self.root.join(&entry.ffn)));
        entries.push(SnapEntry {
            inode: ino,
            kind: FileType::RegularFile,
            name: OsString::from(basename),
            attr: self.placeholder_file_attr(ino),
        });
    }

    /// Attributes for a file that could not be stat'ed. Zero size and epoch
    /// times for the same reason tag directories use them: report nothing
    /// rather than invent something plausible.
    fn placeholder_file_attr(&self, ino: u64) -> FileAttr {
        FileAttr {
            ino,
            size: 0,
            blocks: 0,
            atime: UNIX_EPOCH.into(),
            mtime: UNIX_EPOCH.into(),
            ctime: UNIX_EPOCH.into(),
            kind: FileType::RegularFile,
            perm: 0o644,
            nlink: 1,
            uid: unsafe { libc::getuid() },
            gid: unsafe { libc::getgid() },
            rdev: 0,
            blksize: 4096,
        }
    }

    /// Entry list for a directory being read: the snapshot taken by opendir,
    /// or a fresh build if the kernel reads without a handle of ours.
    fn dir_entries(&self, inode: u64, fh: u64) -> FuseResult<Arc<Vec<SnapEntry>>> {
        if let Some(snap) = self.dir_handles.lock().unwrap().get(&fh) {
            return Ok(Arc::clone(snap));
        }
        Ok(Arc::new(self.build_dir_entries(inode)?))
    }

    /// Synthetic directory attributes. `size` is the number of files visible
    /// in that directory, i.e. matching its whole tag path.
    ///
    /// `size` counts the files readdir lists: every matching file, including
    /// one whose basename equals an available tag. A visible file wins the
    /// name over the tag dir, so such a file is listed, not hidden, and the
    /// count matches the listing.
    fn dir_attr(&self, ino: u64, state: &FsState) -> FileAttr {
        let size = match state.inode_table.get(ino) {
            Some(InodeEntry::Dir(tags)) => state.count_matching_files(tags),
            Some(InodeEntry::SpecialDir(SpecialKind::All)) => state.files.len(),
            Some(InodeEntry::SpecialDir(SpecialKind::Untagged)) => {
                state.files.values().filter(|e| e.tags.is_empty()).count()
            }
            _ => 0,
        } as u64;
        FileAttr {
            ino,
            size,
            blocks: 0,
            // Tag directories are synthetic and have no modification time, so
            // report the epoch rather than invent one. This used to be
            // SystemTime::now(), evaluated per request, so every stat returned
            // a different mtime and nothing could tell "changed" from "asked
            // again" - it broke make, rsync and backup tools and made the attr
            // TTL pointless. Anything stable fixes that; the epoch is the
            // option that does not also lie. It shows up as "Jan 1 1970" in
            // ls -l, which is the intended tell. The informative alternative
            // is the mtime of the backing dir in tagdirs, one stat per call.
            atime: UNIX_EPOCH.into(),
            mtime: UNIX_EPOCH.into(),
            ctime: UNIX_EPOCH.into(),
            kind: FileType::Directory,
            perm: 0o755,
            // Convention is 2 + subdirectory count, and 2 therefore claims
            // "leaf directory, no subdirs" - a lie for every tag dir. find(1)
            // and friends use that to skip descending (hence its -noleaf flag).
            // A count below 2 is the accepted "unreliable, do not optimize"
            // signal, used by btrfs and various network filesystems, so tools
            // just descend normally. The honest count would be
            // get_avail_tags(tags).len() + 2, but get_avail_tags scans every
            // key in tagdirs - per directory, times every child in a readdir.
            nlink: 1,
            uid: unsafe { libc::getuid() },
            gid: unsafe { libc::getgid() },
            rdev: 0,
            blksize: 4096,
        }
    }

    /// File attributes from the physical file, with our inode number.
    fn file_attr(&self, ino: u64, basename: &str, state: &FsState) -> FuseResult<FileAttr> {
        let entry = state
            .files
            .get(basename)
            .ok_or_else(|| Errno::from(libc::ENOENT))?;
        let full_path = self.root.join(&entry.ffn);
        Self::stat_attr(ino, &full_path)
    }

    /// Attributes of one physical path. Takes no state, so callers holding the
    /// lock can resolve the path first and stat after releasing it.
    fn stat_attr(ino: u64, full_path: &Path) -> FuseResult<FileAttr> {
        // Use symlink_metadata (lstat) like Python does
        let meta = std::fs::symlink_metadata(full_path)
            .map_err(|e| Errno::from(e.raw_os_error().unwrap_or(libc::EIO)))?;

        let kind = if meta.file_type().is_symlink() {
            FileType::Symlink
        } else {
            FileType::RegularFile
        };

        let ctime_secs = meta.ctime();
        let ctime_nsecs = meta.ctime_nsec();

        Ok(FileAttr {
            ino,
            size: meta.size(),
            blocks: meta.blocks(),
            atime: meta.accessed().unwrap_or(UNIX_EPOCH).into(),
            mtime: meta.modified().unwrap_or(UNIX_EPOCH).into(),
            ctime: Timestamp::new(ctime_secs, ctime_nsecs as u32),
            kind,
            perm: (meta.mode() & 0o7777) as u16,
            nlink: meta.nlink() as u32,
            uid: meta.uid(),
            gid: meta.gid(),
            rdev: meta.rdev() as u32,
            blksize: meta.blksize() as u32,
        })
    }

    /// Resolve a file inode to its physical path.
    fn resolve_file_path(&self, basename: &str, state: &FsState) -> FuseResult<PathBuf> {
        let entry = state
            .files
            .get(basename)
            .ok_or_else(|| Errno::from(libc::ENOENT))?;
        Ok(self.root.join(&entry.ffn))
    }

    /// Shared body of `rename` and `rename2`. `replace` decides what a
    /// destination denoting a visible file means: POSIX `rename(2)`
    /// replaces it; RENAME_NOREPLACE refuses with EEXIST.
    fn rename_common(
        &self,
        parent: u64,
        name: &OsStr,
        new_parent: u64,
        new_name: &OsStr,
        replace: bool,
    ) -> FuseResult<()> {
        block_in_place(|| {
            let name_str = name.to_string_lossy().to_string();
            let new_name_str = new_name.to_string_lossy().to_string();
            log::debug!(
                "rename: parent={} name={:?} -> new_parent={} new_name={:?} replace={}",
                parent,
                name_str,
                new_parent,
                new_name_str,
                replace
            );

            let mut state = self.state.write().unwrap();

            // A retag moves the file from the source parent's tag set to
            // the destination's. Both endpoints address the file by
            // `name_str`, not `new_name_str`: the target set is read
            // before the physical rename, when the file is still under
            // its source name.
            let old_tags = state.retag_baseline(parent, &name_str)?;
            let new_tags = state.retag_baseline(new_parent, &name_str)?;

            // What (parent, name) denotes decides tag rename vs file
            // rename, and gates the file branch: a basename that exists
            // somewhere is not enough - the parent must denote the file.
            // Deciding from the global maps instead misdirects renames to
            // objects the user did not address.
            match state.denotation(parent, &name_str) {
                Some(Denotation::TagDir(_)) => {
                    // Tag rename: the name denotes a tag dir under this parent.
                    state
                        .rename_tag(&name_str, &new_name_str, &self.root)
                        .map_err(|e| Errno::from(e.raw_os_error().unwrap_or(libc::EIO)))?;
                    return Ok(());
                }
                Some(Denotation::File) => {}
                None => return Err(libc::ENOENT.into()),
            }

            // File rename/retag

            if name_str != new_name_str {
                // The destination decides what a taken name means here,
                // by the same denotation rule lookup uses:
                //
                // - a visible file: replace it, POSIX rename(2) style -
                //   the displaced file dies and the survivor takes its
                //   name, its place, and the destination's tags, keeping
                //   the memberships outside the source directory that a
                //   plain rename would keep;
                // - a tag dir: EISDIR - letting the rename through would
                //   hand the name to a file and shadow the tag dir;
                // - nothing: the basename namespace is global, so a name
                //   taken elsewhere but not visible here is refused with
                //   EEXIST, the rule `create` applies, rather than
                //   destroying a file the caller cannot see. A
                //   caller-side no-clobber guard cannot catch this: stat
                //   on the name answers ENOENT.
                match state.denotation(new_parent, &new_name_str) {
                    Some(Denotation::File) => {
                        if !replace {
                            // RENAME_NOREPLACE: the destination is taken.
                            return Err(libc::EEXIST.into());
                        }
                        state
                            .rename_file_onto(
                                &name_str,
                                &new_name_str,
                                &old_tags,
                                &new_tags,
                                &self.root,
                            )
                            .map_err(|e| Errno::from(e.raw_os_error().unwrap_or(libc::EIO)))?;
                        return Ok(());
                    }
                    Some(Denotation::TagDir(_)) => return Err(libc::EISDIR.into()),
                    None => {
                        if state.files.contains_key(&new_name_str) {
                            return Err(libc::EEXIST.into());
                        }
                    }
                }
            }

            // The survivor's final tag set: the destination's tag set added,
            // the source's removed, and the memberships outside the two
            // surviving - the difference both rename paths apply (ADR 0002).
            let final_tags =
                FsState::survivor_tags(&state.files[&name_str].tags, &old_tags, &new_tags);

            // One relocation: every guard runs before the first physical
            // step and the state commit only after it, so a refused rename
            // leaves the file exactly where it was. The plain path used to
            // commit twice - rename the basename, then retag - and a retag
            // refusal after the first commit left the file renamed but not
            // moved. The overwrite path above keeps its own ordering: its
            // atomic replace has to be the first physical step (ADR 0002).
            //
            // A same-name rename with no tag difference is a no-op: the
            // file is its own destination and can never collide with itself.
            if name_str != new_name_str || final_tags != state.files[&name_str].tags {
                state
                    .relocate_file(&name_str, &new_name_str, &final_tags, &self.root)
                    .map_err(|e| Errno::from(e.raw_os_error().unwrap_or(libc::EIO)))?;
            }

            Ok(())
        })
    }
}

impl Filesystem for TagFs {
    async fn init(&self, _req: Request) -> FuseResult<ReplyInit> {
        log::info!("Filesystem initialized");
        Ok(ReplyInit::new(NonZeroU32::new(16 * 1024).unwrap()))
    }

    async fn destroy(&self, _req: Request) {
        log::info!("Filesystem destroyed");
    }

    async fn lookup(&self, _req: Request, parent: u64, name: &OsStr) -> FuseResult<ReplyEntry> {
        block_in_place(|| {
            let name_str = name.to_string_lossy().to_string();
            let state = self.state.read().unwrap();

            // At root, check for special directory names first.
            if parent == ROOT_INODE {
                if name_str == SPECIAL_ALL_NAME {
                    let attr = self.dir_attr(ALL_INODE, &state);
                    return Ok(ReplyEntry {
                        ttl: TTL,
                        attr,
                        generation: 0,
                    });
                }
                if name_str == SPECIAL_UNTAGGED_NAME {
                    let attr = self.dir_attr(UNTAGGED_INODE, &state);
                    return Ok(ReplyEntry {
                        ttl: TTL,
                        attr,
                        generation: 0,
                    });
                }
            }

            match state.denotation(parent, &name_str) {
                Some(Denotation::File) => {
                    drop(state);
                    let mut state = self.state.write().unwrap();
                    let ino = state.inode_table.get_or_alloc_file(&name_str);
                    let attr = self.file_attr(ino, &name_str, &state)?;
                    log::debug!(
                        "lookup: parent={} name={:?} -> file inode {}",
                        parent,
                        name_str,
                        ino
                    );
                    Ok(ReplyEntry {
                        ttl: TTL,
                        attr,
                        generation: 0,
                    })
                }
                Some(Denotation::TagDir(child_tags)) => {
                    drop(state);
                    let mut state = self.state.write().unwrap();
                    let ino = state.inode_table.get_or_alloc_dir(&child_tags);
                    let attr = self.dir_attr(ino, &state);
                    log::debug!(
                        "lookup: parent={} name={:?} -> dir inode {}",
                        parent,
                        name_str,
                        ino
                    );
                    Ok(ReplyEntry {
                        ttl: TTL,
                        attr,
                        generation: 0,
                    })
                }
                None => {
                    log::debug!("lookup: parent={} name={:?} -> ENOENT", parent, name_str);
                    Err(libc::ENOENT.into())
                }
            }
        })
    }

    async fn getattr(
        &self,
        _req: Request,
        inode: u64,
        _fh: Option<u64>,
        _flags: u32,
    ) -> FuseResult<ReplyAttr> {
        block_in_place(|| {
            let state = self.state.read().unwrap();
            match state.inode_table.get(inode) {
                Some(InodeEntry::Dir(_)) | Some(InodeEntry::SpecialDir(_)) => {
                    log::debug!("getattr: inode {} -> dir", inode);
                    Ok(ReplyAttr {
                        ttl: TTL,
                        attr: self.dir_attr(inode, &state),
                    })
                }
                Some(InodeEntry::File(basename)) => {
                    log::debug!("getattr: inode {} -> file {:?}", inode, basename);
                    let basename = basename.clone();
                    let attr = self.file_attr(inode, &basename, &state)?;
                    Ok(ReplyAttr { ttl: TTL, attr })
                }
                None => Err(libc::ENOENT.into()),
            }
        })
    }

    async fn setattr(
        &self,
        _req: Request,
        inode: u64,
        _fh: Option<u64>,
        set_attr: SetAttr,
    ) -> FuseResult<ReplyAttr> {
        block_in_place(|| {
            let state = self.state.read().unwrap();
            match state.inode_table.get(inode) {
                Some(InodeEntry::Dir(_)) | Some(InodeEntry::SpecialDir(_)) => {
                    // For directories, return synthetic attrs unchanged
                    Ok(ReplyAttr {
                        ttl: TTL,
                        attr: self.dir_attr(inode, &state),
                    })
                }
                Some(InodeEntry::File(basename)) => {
                    let basename = basename.clone();
                    let full_path = self.resolve_file_path(&basename, &state)?;

                    // Hold the read guard across the metadata syscalls below,
                    // as open does: a replace rename serializes against the
                    // write guard, so chmod/chown/truncate/utimensat land on
                    // the file this inode denoted - never a different file
                    // that took its path in between.

                    let path_c = std::ffi::CString::new(full_path.as_os_str().as_encoded_bytes())
                        .map_err(|_| Errno::from(libc::EINVAL))?;

                    if let Some(mode) = set_attr.mode {
                        let ret = unsafe { libc::chmod(path_c.as_ptr(), mode) };
                        if ret != 0 {
                            return Err(Errno::from(
                                std::io::Error::last_os_error()
                                    .raw_os_error()
                                    .unwrap_or(libc::EIO),
                            ));
                        }
                    }

                    if set_attr.uid.is_some() || set_attr.gid.is_some() {
                        let uid = set_attr.uid.unwrap_or(u32::MAX);
                        let gid = set_attr.gid.unwrap_or(u32::MAX);
                        let ret = unsafe { libc::chown(path_c.as_ptr(), uid, gid) };
                        if ret != 0 {
                            return Err(Errno::from(
                                std::io::Error::last_os_error()
                                    .raw_os_error()
                                    .unwrap_or(libc::EIO),
                            ));
                        }
                    }

                    if let Some(size) = set_attr.size {
                        let ret = unsafe { libc::truncate(path_c.as_ptr(), size as libc::off_t) };
                        if ret != 0 {
                            return Err(Errno::from(
                                std::io::Error::last_os_error()
                                    .raw_os_error()
                                    .unwrap_or(libc::EIO),
                            ));
                        }
                    }

                    if set_attr.atime.is_some() || set_attr.mtime.is_some() {
                        let to_timespec = |ts: Option<Timestamp>| -> libc::timespec {
                            match ts {
                                Some(t) => libc::timespec {
                                    tv_sec: t.sec,
                                    tv_nsec: t.nsec as i64,
                                },
                                None => libc::timespec {
                                    tv_sec: 0,
                                    tv_nsec: libc::UTIME_OMIT,
                                },
                            }
                        };
                        let times = [to_timespec(set_attr.atime), to_timespec(set_attr.mtime)];
                        let ret = unsafe {
                            libc::utimensat(libc::AT_FDCWD, path_c.as_ptr(), times.as_ptr(), 0)
                        };
                        if ret != 0 {
                            return Err(Errno::from(
                                std::io::Error::last_os_error()
                                    .raw_os_error()
                                    .unwrap_or(libc::EIO),
                            ));
                        }
                    }

                    let attr = self.file_attr(inode, &basename, &state)?;
                    Ok(ReplyAttr { ttl: TTL, attr })
                }
                None => Err(libc::ENOENT.into()),
            }
        })
    }

    async fn readdir(
        &self,
        _req: Request,
        inode: u64,
        fh: u64,
        offset: i64,
    ) -> FuseResult<ReplyDirectory<impl Stream<Item = FuseResult<DirectoryEntry>> + Send + '_>>
    {
        // Serving a page is pure memory; only the rebuild path can block.
        let snap = block_in_place(|| self.dir_entries(inode, fh))?;
        let (start, len) = (offset.max(0) as usize, snap.len());
        log::debug!(
            "readdir: inode {} fh {} offset {} of {}",
            inode,
            fh,
            offset,
            len
        );

        // Entries are cloned as the consumer pulls them, so serving a page
        // costs the page, not the whole directory.
        Ok(ReplyDirectory {
            entries: stream::iter(start..len).map(move |i| {
                let e = &snap[i];
                Ok(DirectoryEntry {
                    inode: e.inode,
                    kind: e.kind,
                    name: e.name.clone(),
                    offset: i as i64 + 1,
                })
            }),
        })
    }

    async fn readdirplus(
        &self,
        _req: Request,
        parent: u64,
        fh: u64,
        offset: u64,
        _lock_owner: u64,
    ) -> FuseResult<
        ReplyDirectoryPlus<impl Stream<Item = FuseResult<DirectoryEntryPlus>> + Send + '_>,
    > {
        let snap = block_in_place(|| self.dir_entries(parent, fh))?;
        let (start, len) = (offset as usize, snap.len());
        log::debug!(
            "readdirplus: inode {} fh {} offset {} of {}",
            parent,
            fh,
            offset,
            len
        );

        Ok(ReplyDirectoryPlus {
            entries: stream::iter(start..len).map(move |i| {
                let e = &snap[i];
                Ok(DirectoryEntryPlus {
                    inode: e.inode,
                    generation: 0,
                    kind: e.kind,
                    name: e.name.clone(),
                    offset: i as i64 + 1,
                    attr: e.attr,
                    entry_ttl: TTL,
                    attr_ttl: TTL,
                })
            }),
        })
    }

    async fn open(&self, _req: Request, inode: u64, flags: u32) -> FuseResult<ReplyOpen> {
        block_in_place(|| {
            let state = self.state.read().unwrap();
            let basename = match state.inode_table.get(inode) {
                Some(InodeEntry::File(bn)) => bn.clone(),
                Some(InodeEntry::Dir(_)) | Some(InodeEntry::SpecialDir(_)) => {
                    return Err(libc::EISDIR.into())
                }
                None => return Err(libc::ENOENT.into()),
            };

            let full_path = self.resolve_file_path(&basename, &state)?;

            log::debug!("open: {:?} -> {:?}", basename, full_path);

            let path_c = std::ffi::CString::new(full_path.as_os_str().as_encoded_bytes())
                .map_err(|_| Errno::from(libc::EINVAL))?;

            // Pass through flags, but strip O_CREAT, O_EXCL, O_NOCTTY
            let open_flags = (flags as i32) & !(libc::O_CREAT | libc::O_EXCL | libc::O_NOCTTY);

            // Hold the read guard across the open: a replace rename
            // serializes against the write guard, so the fd refers to
            // the file this inode denoted - never a different file that
            // took its path in between.
            let fd = unsafe { libc::open(path_c.as_ptr(), open_flags) };
            drop(state);
            if fd < 0 {
                let err = std::io::Error::last_os_error();
                return Err(Errno::from(err.raw_os_error().unwrap_or(libc::EIO)));
            }

            Ok(ReplyOpen {
                fh: fd as u64,
                flags: 0,
            })
        })
    }

    async fn read(
        &self,
        _req: Request,
        _inode: u64,
        fh: u64,
        offset: u64,
        size: u32,
    ) -> FuseResult<ReplyData> {
        block_in_place(|| {
            let mut buf = vec![0u8; size as usize];
            let n = unsafe {
                libc::pread(
                    fh as i32,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    size as usize,
                    offset as i64,
                )
            };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                return Err(Errno::from(err.raw_os_error().unwrap_or(libc::EIO)));
            }
            buf.truncate(n as usize);
            Ok(ReplyData {
                data: Bytes::from(buf),
            })
        })
    }

    async fn write(
        &self,
        _req: Request,
        _inode: u64,
        fh: u64,
        offset: u64,
        data: &[u8],
        _write_flags: u32,
        _flags: u32,
    ) -> FuseResult<ReplyWrite> {
        block_in_place(|| {
            let n = unsafe {
                libc::pwrite(
                    fh as i32,
                    data.as_ptr() as *const libc::c_void,
                    data.len(),
                    offset as i64,
                )
            };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                return Err(Errno::from(err.raw_os_error().unwrap_or(libc::EIO)));
            }
            Ok(ReplyWrite { written: n as u32 })
        })
    }

    async fn release(
        &self,
        _req: Request,
        _inode: u64,
        fh: u64,
        _flags: u32,
        _lock_owner: u64,
        _flush: bool,
    ) -> FuseResult<()> {
        block_in_place(|| {
            unsafe { libc::close(fh as i32) };
            Ok(())
        })
    }

    async fn flush(&self, _req: Request, _inode: u64, fh: u64, _lock_owner: u64) -> FuseResult<()> {
        block_in_place(|| {
            let ret = unsafe { libc::fsync(fh as i32) };
            if ret != 0 {
                let err = std::io::Error::last_os_error();
                return Err(Errno::from(err.raw_os_error().unwrap_or(libc::EIO)));
            }
            Ok(())
        })
    }

    async fn fsync(&self, _req: Request, _inode: u64, fh: u64, datasync: bool) -> FuseResult<()> {
        block_in_place(|| {
            let ret = if datasync {
                unsafe { libc::fdatasync(fh as i32) }
            } else {
                unsafe { libc::fsync(fh as i32) }
            };
            if ret != 0 {
                let err = std::io::Error::last_os_error();
                return Err(Errno::from(err.raw_os_error().unwrap_or(libc::EIO)));
            }
            Ok(())
        })
    }

    async fn readlink(&self, _req: Request, inode: u64) -> FuseResult<ReplyData> {
        block_in_place(|| {
            let state = self.state.read().unwrap();
            let basename = match state.inode_table.get(inode) {
                Some(InodeEntry::File(bn)) => bn.clone(),
                _ => return Err(libc::EINVAL.into()),
            };

            let full_path = self.resolve_file_path(&basename, &state)?;

            log::debug!("readlink: {:?}", basename);
            // Hold the read guard across read_link, as open does: a replace
            // rename serializes against the write guard, so the target read
            // belongs to the file this inode denoted.
            let target = std::fs::read_link(&full_path)
                .map_err(|e| Errno::from(e.raw_os_error().unwrap_or(libc::EIO)))?;
            Ok(ReplyData {
                data: Bytes::from(target.into_os_string().into_encoded_bytes()),
            })
        })
    }

    async fn access(&self, _req: Request, inode: u64, mask: u32) -> FuseResult<()> {
        block_in_place(|| {
            log::debug!("access: inode {} mask {}", inode, mask);
            let state = self.state.read().unwrap();
            match state.inode_table.get(inode) {
                // Directories are virtual tag containers with no single
                // on-disk location, so inode-table membership is the check.
                Some(InodeEntry::Dir(_)) | Some(InodeEntry::SpecialDir(_)) => Ok(()),
                Some(InodeEntry::File(basename)) => {
                    let full_path = self.resolve_file_path(basename, &state)?;
                    let path_c = std::ffi::CString::new(full_path.as_os_str().as_encoded_bytes())
                        .map_err(|_| Errno::from(libc::EINVAL))?;
                    // faccessat is blocking, so the read guard is held across
                    // it (as in open/setattr): a replace rename serializes
                    // against the write guard, so the check lands on the file
                    // this inode denotes, not a different one that took its
                    // path in between. A file deleted from the source tree
                    // after the scan surfaces as ENOENT instead of a false Ok.
                    let ret =
                        unsafe { libc::faccessat(libc::AT_FDCWD, path_c.as_ptr(), mask as i32, 0) };
                    if ret != 0 {
                        let err = std::io::Error::last_os_error();
                        return Err(Errno::from(err.raw_os_error().unwrap_or(libc::EIO)));
                    }
                    Ok(())
                }
                None => Err(libc::ENOENT.into()),
            }
        })
    }

    async fn statfs(&self, _req: Request, _inode: u64) -> FuseResult<ReplyStatFs> {
        block_in_place(|| {
            let path_bytes = self.root.as_os_str().as_encoded_bytes();
            let path_c =
                std::ffi::CString::new(path_bytes).map_err(|_| Errno::from(libc::EINVAL))?;

            let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
            let ret = unsafe { libc::statvfs(path_c.as_ptr(), &mut stat) };
            if ret != 0 {
                let err = std::io::Error::last_os_error();
                return Err(Errno::from(err.raw_os_error().unwrap_or(libc::EIO)));
            }

            Ok(ReplyStatFs {
                bsize: stat.f_bsize as u32,
                frsize: stat.f_frsize as u32,
                blocks: stat.f_blocks,
                bfree: stat.f_bfree,
                bavail: stat.f_bavail,
                files: stat.f_files,
                ffree: stat.f_ffree,
                namelen: stat.f_namemax as u32,
            })
        })
    }

    async fn opendir(&self, _req: Request, inode: u64, _flags: u32) -> FuseResult<ReplyOpen> {
        block_in_place(|| {
            let entries = self.build_dir_entries(inode)?;

            let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
            log::debug!(
                "opendir: inode {} -> fh {} ({} entries)",
                inode,
                fh,
                entries.len()
            );
            self.dir_handles
                .lock()
                .unwrap()
                .insert(fh, Arc::new(entries));
            Ok(ReplyOpen { fh, flags: 0 })
        })
    }

    async fn releasedir(&self, _req: Request, _inode: u64, fh: u64, _flags: u32) -> FuseResult<()> {
        self.dir_handles.lock().unwrap().remove(&fh);
        log::debug!("releasedir: fh {}", fh);
        Ok(())
    }

    async fn unlink(&self, _req: Request, parent: u64, name: &OsStr) -> FuseResult<()> {
        block_in_place(|| {
            let name_str = name.to_string_lossy().to_string();
            log::debug!("unlink: parent={} name={:?}", parent, name_str);

            let mut state = self.state.write().unwrap();

            // The parent must denote the file, the rule lookup applies:
            // deciding from the global files map instead lets a caller
            // that bypasses the kernel's pre-op lookup delete a file the
            // addressed parent cannot see. Denotation::File implies the
            // file is in state, so the lookup below cannot fail.
            if !matches!(state.denotation(parent, &name_str), Some(Denotation::File)) {
                return Err(libc::ENOENT.into());
            }

            // Verify file exists
            let entry = state
                .files
                .get(&name_str)
                .ok_or_else(|| Errno::from(libc::ENOENT))?;
            let ffn = entry.ffn.clone();
            let tags = entry.tags.clone();

            // Physical delete
            let full_path = self.root.join(&ffn);
            std::fs::remove_file(&full_path)
                .map_err(|e| Errno::from(e.raw_os_error().unwrap_or(libc::EIO)))?;

            // Update state
            state.files.remove(&name_str);
            for tag in &tags {
                if let Some(set) = state.by_tags.get_mut(tag) {
                    set.remove(&name_str);
                }
            }
            state.inode_table.remove_file(&name_str);

            log::debug!("tag change: {} deleted [{}]", name_str, fmt_tags(&tags));

            Ok(())
        })
    }

    async fn rmdir(&self, _req: Request, parent: u64, name: &OsStr) -> FuseResult<()> {
        block_in_place(|| {
            let name_str = name.to_string_lossy().to_string();
            log::debug!("rmdir: parent={} name={:?}", parent, name_str);

            let mut state = self.state.write().unwrap();

            // Disallow on special dirs
            if is_reserved_name(&name_str) {
                return Err(libc::EPERM.into());
            }

            // Compute child tag set. _all/_untagged hold no tag dirs, so
            // rmdir there is EPERM, like mkdir. Deliberately not
            // FsState::retag_baseline: special dirs refuse with EPERM
            // here, not resolve a baseline.
            let parent_tags = match state.inode_table.get(parent) {
                Some(InodeEntry::SpecialDir(_)) => return Err(libc::EPERM.into()),
                Some(InodeEntry::Dir(tags)) => tags.clone(),
                _ => return Err(libc::ENOENT.into()),
            };
            let mut child_tags = parent_tags;
            child_tags.insert(name_str.clone());

            // The tag set must be a real directory. A name can be visible
            // and lookup-able without being one: the root lists every tag
            // from the index, so a tag that lives only inside a larger set
            // (e.g. `rock` under `music/`) is denoted at the root while
            // `{rock}` is not a tagdirs key. Removing nothing and returning
            // Ok would leave the entry listed; report ENOENT instead.
            let Some(dirs) = state.tagdirs.get(&child_tags).cloned() else {
                return Err(libc::ENOENT.into());
            };

            // Remove physical dirs
            for dir in dirs {
                let full_path = self.root.join(&dir);
                if full_path.exists() {
                    std::fs::remove_dir(&full_path)
                        .map_err(|e| Errno::from(e.raw_os_error().unwrap_or(libc::EIO)))?;
                }
            }

            // Remove from state
            state.remove_tagdir(&child_tags);
            state.inode_table.remove_dir(&child_tags);

            Ok(())
        })
    }

    async fn mkdir(
        &self,
        _req: Request,
        parent: u64,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
    ) -> FuseResult<ReplyEntry> {
        block_in_place(|| {
            let name_str = name.to_string_lossy().to_string();
            log::debug!("mkdir: parent={} name={:?}", parent, name_str);

            // A tag with a special name would collide with the special
            // directories at the root.
            if !valid_tag_name(&name_str) {
                return Err(libc::EINVAL.into());
            }

            let mut state = self.state.write().unwrap();

            // Disallow inside _all or _untagged
            match state.inode_table.get(parent) {
                Some(InodeEntry::SpecialDir(_)) => return Err(libc::EPERM.into()),
                Some(InodeEntry::Dir(_)) => {}
                _ => return Err(libc::ENOENT.into()),
            }

            // Compute child tag set. Deliberately not
            // FsState::retag_baseline: the guard above refuses special
            // dirs with EPERM; the helper would resolve a baseline
            // there instead.
            let parent_tags = match state.inode_table.get(parent) {
                Some(InodeEntry::Dir(tags)) => tags.clone(),
                _ => return Err(libc::ENOENT.into()),
            };
            let mut child_tags = parent_tags;
            child_tags.insert(name_str.clone());

            // Create physical directory via helper
            state
                .get_dir_for_tags(&child_tags, &self.root)
                .map_err(|e| Errno::from(e.raw_os_error().unwrap_or(libc::EIO)))?;

            // Allocate inode
            let ino = state.inode_table.get_or_alloc_dir(&child_tags);
            let attr = self.dir_attr(ino, &state);

            Ok(ReplyEntry {
                ttl: TTL,
                attr,
                generation: 0,
            })
        })
    }

    async fn create(
        &self,
        _req: Request,
        parent: u64,
        name: &OsStr,
        mode: u32,
        flags: u32,
    ) -> FuseResult<ReplyCreated> {
        block_in_place(|| {
            let name_str = name.to_string_lossy().to_string();
            log::debug!(
                "create: parent={} name={:?} mode={:o} flags={}",
                parent,
                name_str,
                mode,
                flags
            );

            let mut state = self.state.write().unwrap();

            // Disallow inside _all or _untagged. Deliberately not
            // FsState::retag_baseline: special dirs refuse with EPERM
            // here, not resolve a baseline.
            let tags = match state.inode_table.get(parent) {
                Some(InodeEntry::SpecialDir(_)) => return Err(libc::EPERM.into()),
                Some(InodeEntry::Dir(t)) => {
                    if parent == ROOT_INODE {
                        BTreeSet::new()
                    } else {
                        t.clone()
                    }
                }
                _ => return Err(libc::ENOENT.into()),
            };

            // Check for collision
            if state.files.contains_key(&name_str) {
                return Err(libc::EEXIST.into());
            }

            // A name that denotes a tag dir under this parent is taken
            // too, even when no file carries it: the file would win its
            // name over the tag dir (denotation's rule) and shadow it.
            // The kernel's pre-create lookup normally refuses the name
            // first, but a raw FUSE client bypassing kernel path
            // resolution reaches this handler. Same EEXIST as the
            // basename check above.
            if state.tag_available(&tags, &name_str) {
                return Err(libc::EEXIST.into());
            }

            // Get or create physical directory
            let dir = state
                .get_dir_for_tags(&tags, &self.root)
                .map_err(|e| Errno::from(e.raw_os_error().unwrap_or(libc::EIO)))?;

            // Build physical path
            let ffn = FsState::ffn_in_dir(&dir, &name_str);
            let full_path = self.root.join(&ffn);

            // Physical create
            let path_c = std::ffi::CString::new(full_path.as_os_str().as_encoded_bytes())
                .map_err(|_| Errno::from(libc::EINVAL))?;
            let open_flags = (flags as i32) | libc::O_CREAT | libc::O_EXCL;
            let fd = unsafe { libc::open(path_c.as_ptr(), open_flags, mode) };
            if fd < 0 {
                let err = std::io::Error::last_os_error();
                return Err(Errno::from(err.raw_os_error().unwrap_or(libc::EIO)));
            }

            // Update state
            for tag in &tags {
                state
                    .by_tags
                    .entry(tag.clone())
                    .or_default()
                    .insert(name_str.clone());
            }
            log::debug!("tag change: {} created [{}]", name_str, fmt_tags(&tags));
            state
                .files
                .insert(name_str.clone(), FileEntry { ffn, tags });
            let ino = state.inode_table.get_or_alloc_file(&name_str);
            let attr = self.file_attr(ino, &name_str, &state)?;

            Ok(ReplyCreated {
                ttl: TTL,
                attr,
                generation: 0,
                fh: fd as u64,
                flags: 0,
            })
        })
    }

    async fn rename(
        &self,
        _req: Request,
        parent: u64,
        name: &OsStr,
        new_parent: u64,
        new_name: &OsStr,
    ) -> FuseResult<()> {
        self.rename_common(parent, name, new_parent, new_name, true)
    }

    /// renameat2(2) with flags. The kernel sends FUSE_RENAME2 only when
    /// the daemon answers it (fuse3 negotiates minor 31; on ENOSYS the
    /// kernel falls back to EINVAL and stops asking). RENAME_NOREPLACE
    /// is the atomic no-clobber primitive callers build policy on, so it
    /// maps to "refuse a taken destination"; a flagless call is a plain
    /// rename (the Linux kernel does not route it here, but answering
    /// it keeps the contract total); RENAME_EXCHANGE (swap two names)
    /// and RENAME_WHITEOUT (overlayfs) have no meaning here and are
    /// EINVAL.
    async fn rename2(
        &self,
        _req: Request,
        parent: u64,
        name: &OsStr,
        new_parent: u64,
        new_name: &OsStr,
        flags: u32,
    ) -> FuseResult<()> {
        match flags {
            0 => self.rename_common(parent, name, new_parent, new_name, true),
            libc::RENAME_NOREPLACE => self.rename_common(parent, name, new_parent, new_name, false),
            _ => Err(libc::EINVAL.into()),
        }
    }

    // Tags belong to files; directories have no xattrs. Answering ENODATA and
    // an empty list rather than ENOSYS matters: one ENOSYS and the kernel
    // stops sending xattr requests for the whole mount.

    async fn listxattr(&self, _req: Request, inode: u64, size: u32) -> FuseResult<ReplyXAttr> {
        let state = self.state.read().unwrap();
        let mut data = Vec::new();
        match state.inode_table.get(inode) {
            Some(InodeEntry::File(basename)) => {
                let tags = &state
                    .files
                    .get(basename)
                    .ok_or(Errno::from(libc::ENOENT))?
                    .tags;
                for tag in tags {
                    data.extend_from_slice(XATTR_TAG_PREFIX.as_bytes());
                    data.extend_from_slice(tag.as_bytes());
                    data.push(0);
                }
                if !tags.is_empty() {
                    data.extend_from_slice(XATTR_XDG_TAGS.as_bytes());
                    data.push(0);
                }
            }
            Some(_) => {}
            None => return Err(libc::ENOENT.into()),
        }
        xattr_reply(data, size)
    }

    async fn getxattr(
        &self,
        _req: Request,
        inode: u64,
        name: &OsStr,
        size: u32,
    ) -> FuseResult<ReplyXAttr> {
        let state = self.state.read().unwrap();
        let tags = match state.inode_table.get(inode) {
            Some(InodeEntry::File(basename)) => {
                &state
                    .files
                    .get(basename)
                    .ok_or(Errno::from(libc::ENOENT))?
                    .tags
            }
            Some(_) => return Err(libc::ENODATA.into()),
            None => return Err(libc::ENOENT.into()),
        };
        let data = match parse_xattr_name(&name.to_string_lossy()) {
            XattrName::Tag(tag) if tags.contains(tag) => Vec::new(),
            XattrName::XdgTags if !tags.is_empty() => tags
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(",")
                .into_bytes(),
            _ => return Err(libc::ENODATA.into()),
        };
        xattr_reply(data, size)
    }

    async fn setxattr(
        &self,
        _req: Request,
        inode: u64,
        name: &OsStr,
        _value: &[u8],
        flags: u32,
        _position: u32,
    ) -> FuseResult<()> {
        block_in_place(|| {
            let name_str = name.to_string_lossy();
            log::debug!("setxattr: inode={} name={:?}", inode, name_str);

            let mut state = self.state.write().unwrap();
            let basename = match state.inode_table.get(inode) {
                Some(InodeEntry::File(bn)) => bn.clone(),
                Some(_) => return Err(libc::ENOTSUP.into()),
                None => return Err(libc::ENOENT.into()),
            };
            let tag = match parse_xattr_name(&name_str) {
                XattrName::Tag(tag) => tag,
                XattrName::XdgTags => return Err(libc::EPERM.into()),
                XattrName::Other => return Err(libc::ENOTSUP.into()),
            };
            if !valid_tag_name(tag) {
                return Err(libc::EINVAL.into());
            }

            let has_tag = state
                .files
                .get(&basename)
                .ok_or(Errno::from(libc::ENOENT))?
                .tags
                .contains(tag);
            if has_tag {
                if flags & libc::XATTR_CREATE as u32 != 0 {
                    return Err(libc::EEXIST.into());
                }
                return Ok(());
            }
            if flags & libc::XATTR_REPLACE as u32 != 0 {
                return Err(libc::ENODATA.into());
            }

            let to_add = BTreeSet::from([tag.to_string()]);
            state
                .add_remove_tags(&basename, &to_add, &BTreeSet::new(), &self.root)
                .map_err(|e| Errno::from(e.raw_os_error().unwrap_or(libc::EIO)))
        })
    }

    async fn removexattr(&self, _req: Request, inode: u64, name: &OsStr) -> FuseResult<()> {
        block_in_place(|| {
            let name_str = name.to_string_lossy();
            log::debug!("removexattr: inode={} name={:?}", inode, name_str);

            let mut state = self.state.write().unwrap();
            let basename = match state.inode_table.get(inode) {
                Some(InodeEntry::File(bn)) => bn.clone(),
                Some(_) => return Err(libc::ENODATA.into()),
                None => return Err(libc::ENOENT.into()),
            };
            let tag = match parse_xattr_name(&name_str) {
                XattrName::Tag(tag) => tag,
                XattrName::XdgTags => return Err(libc::EPERM.into()),
                XattrName::Other => return Err(libc::ENODATA.into()),
            };

            let has_tag = state
                .files
                .get(&basename)
                .ok_or(Errno::from(libc::ENOENT))?
                .tags
                .contains(tag);
            if !has_tag {
                return Err(libc::ENODATA.into());
            }

            let to_remove = BTreeSet::from([tag.to_string()]);
            state
                .add_remove_tags(&basename, &BTreeSet::new(), &to_remove, &self.root)
                .map_err(|e| Errno::from(e.raw_os_error().unwrap_or(libc::EIO)))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scanner::FileEntry;
    use std::fs;
    use tempfile::tempdir;

    // --- InodeTable tests ---

    #[test]
    fn inode_table_new_has_root() {
        let tbl = InodeTable::new();
        match tbl.get(ROOT_INODE) {
            Some(InodeEntry::Dir(tags)) => assert!(tags.is_empty()),
            other => panic!("Expected Dir({{}}), got {:?}", other),
        }
    }

    #[test]
    fn inode_table_alloc_dir() {
        let mut tbl = InodeTable::new();
        let tags = BTreeSet::from(["a".to_string()]);
        let ino = tbl.get_or_alloc_dir(&tags);
        assert!(ino >= 4);
        match tbl.get(ino) {
            Some(InodeEntry::Dir(t)) => assert_eq!(t, &tags),
            other => panic!("Expected Dir({{a}}), got {:?}", other),
        }
    }

    #[test]
    fn inode_table_alloc_dir_idempotent() {
        let mut tbl = InodeTable::new();
        let tags = BTreeSet::from(["a".to_string()]);
        let ino1 = tbl.get_or_alloc_dir(&tags);
        let ino2 = tbl.get_or_alloc_dir(&tags);
        assert_eq!(ino1, ino2);
    }

    #[test]
    fn inode_table_alloc_file() {
        let mut tbl = InodeTable::new();
        let ino = tbl.get_or_alloc_file("f.txt");
        assert!(ino >= 4);
        match tbl.get(ino) {
            Some(InodeEntry::File(bn)) => assert_eq!(bn, "f.txt"),
            other => panic!("Expected File(\"f.txt\"), got {:?}", other),
        }
    }

    #[test]
    fn inode_table_alloc_file_idempotent() {
        let mut tbl = InodeTable::new();
        let ino1 = tbl.get_or_alloc_file("f.txt");
        let ino2 = tbl.get_or_alloc_file("f.txt");
        assert_eq!(ino1, ino2);
    }

    #[test]
    fn inode_table_dir_file_distinct() {
        let mut tbl = InodeTable::new();
        let dir_ino = tbl.get_or_alloc_dir(&BTreeSet::from(["a".to_string()]));
        let file_ino = tbl.get_or_alloc_file("a");
        assert_ne!(dir_ino, file_ino);
    }

    #[test]
    fn inode_table_get_nonexistent() {
        let tbl = InodeTable::new();
        assert!(tbl.get(9999).is_none());
    }

    #[test]
    fn inode_table_remove_file() {
        let mut tbl = InodeTable::new();
        let ino = tbl.get_or_alloc_file("f.txt");
        tbl.remove_file("f.txt");
        assert!(tbl.get(ino).is_none());
        assert!(!tbl.file_to_inode.contains_key("f.txt"));
    }

    #[test]
    fn inode_table_remove_dir() {
        let mut tbl = InodeTable::new();
        let tags = BTreeSet::from(["a".to_string()]);
        let ino = tbl.get_or_alloc_dir(&tags);
        tbl.remove_dir(&tags);
        assert!(tbl.get(ino).is_none());
        assert!(!tbl.dir_to_inode.contains_key(&tags));
    }

    #[test]
    fn inode_table_rename_file_moves_number() {
        let mut tbl = InodeTable::new();
        let ino = tbl.get_or_alloc_file("f.txt");
        tbl.rename_file("f.txt", "g.txt");
        assert_eq!(*tbl.file_to_inode.get("g.txt").unwrap(), ino);
        assert!(!tbl.file_to_inode.contains_key("f.txt"));
        match tbl.get(ino) {
            Some(InodeEntry::File(bn)) => assert_eq!(bn, "g.txt"),
            other => panic!("Expected File(\"g.txt\"), got {:?}", other),
        }
    }

    #[test]
    fn inode_table_rename_file_unallocated_is_noop() {
        let mut tbl = InodeTable::new();
        let next = tbl.next_inode;
        tbl.rename_file("never.txt", "other.txt");
        assert_eq!(tbl.next_inode, next);
        assert!(!tbl.file_to_inode.contains_key("other.txt"));
    }

    #[test]
    fn inode_table_rename_tag_rekeys_every_key() {
        let mut tbl = InodeTable::new();
        let real = BTreeSet::from(["a".to_string(), "b".to_string()]);
        let orphan = BTreeSet::from(["a".to_string()]);
        let ino_real = tbl.get_or_alloc_dir(&real);
        let ino_orphan = tbl.get_or_alloc_dir(&orphan);
        let next = tbl.next_inode;

        tbl.rename_tag("a", "c");

        let new_real = BTreeSet::from(["b".to_string(), "c".to_string()]);
        let new_orphan = BTreeSet::from(["c".to_string()]);
        assert_eq!(tbl.dir_to_inode.get(&new_real), Some(&ino_real));
        assert_eq!(tbl.dir_to_inode.get(&new_orphan), Some(&ino_orphan));
        assert!(!tbl.dir_to_inode.contains_key(&real));
        assert!(!tbl.dir_to_inode.contains_key(&orphan));
        // The re-key allocates nothing.
        assert_eq!(tbl.next_inode, next);
    }

    #[test]
    fn inode_table_rename_tag_noop_when_nothing_allocated() {
        let mut tbl = InodeTable::new();
        let next = tbl.next_inode;
        let before = tbl.dir_to_inode.clone();
        tbl.rename_tag("a", "c");
        assert_eq!(tbl.next_inode, next);
        assert_eq!(tbl.dir_to_inode, before);
    }

    // --- Helper to build a test FsState ---

    /// Write the standard test directory layout into `root` and return FsState via scan_tree.
    fn write_test_layout(root: &std::path::Path) {
        fs::create_dir_all(root.join("music/rock")).unwrap();
        fs::create_dir_all(root.join("photos")).unwrap();
        fs::write(root.join("music/song.mp3"), "song data").unwrap();
        fs::write(root.join("music/rock/heavy.mp3"), "heavy data").unwrap();
        fs::write(root.join("photos/pic.jpg"), "pic data").unwrap();
        fs::write(root.join("readme.txt"), "readme data").unwrap();
    }

    fn scan_to_state(root: &std::path::Path) -> FsState {
        let scan = crate::scanner::scan_tree(root, false).unwrap();
        FsState::new(scan.files, scan.tagdirs, scan.by_tags)
    }

    fn make_test_state() -> FsState {
        let dir = tempdir().unwrap();
        write_test_layout(dir.path());
        scan_to_state(dir.path())
    }

    // --- paged readdir ---

    /// Read a directory the way the kernel does: repeated calls, each one
    /// continuing from the offset of the last entry of the previous batch.
    /// A small page size forces many rounds, which is what exposes an
    /// entry order that is not stable across calls.
    async fn readdir_paged(fs: &TagFs, inode: u64, page: usize) -> Vec<String> {
        use futures_util::StreamExt;

        let req = Request {
            unique: 0,
            uid: 0,
            gid: 0,
            pid: 0,
        };
        let mut names = Vec::new();
        let mut offset: i64 = 0;
        // Bound the loop so a paging bug fails the assert rather than hanging.
        for _ in 0..1000 {
            let reply = fs.readdir(req, inode, 0, offset).await.unwrap();
            let batch: Vec<DirectoryEntry> =
                reply.entries.take(page).map(|e| e.unwrap()).collect().await;
            let Some(last) = batch.last() else {
                return names;
            };
            offset = last.offset;
            names.extend(batch.iter().map(|e| e.name.to_string_lossy().to_string()));
        }
        panic!("readdir did not terminate");
    }

    /// Full entry list of a directory, in one page.
    async fn readdir_entries(fs: &TagFs, inode: u64) -> Vec<DirectoryEntry> {
        use futures_util::StreamExt;

        let req = Request {
            unique: 0,
            uid: 0,
            gid: 0,
            pid: 0,
        };
        fs.readdir(req, inode, 0, 0)
            .await
            .unwrap()
            .entries
            .map(|e| e.unwrap())
            .collect()
            .await
    }

    /// 60 files, read 7 at a time. Before the fix each call rebuilt the entry
    /// list from a fresh HashSet with its own hash seed, so every page was cut
    /// out of a differently ordered list: entries were skipped and repeated.
    #[tokio::test(flavor = "multi_thread")]
    async fn readdir_paging_returns_every_entry_exactly_once() {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("music")).unwrap();
        let expected: BTreeSet<String> = (0..60)
            .map(|i| {
                let name = format!("track{i:02}.mp3");
                fs::write(dir.path().join("music").join(&name), "x").unwrap();
                name
            })
            .collect();

        let scan = crate::scanner::scan_tree(dir.path(), false).unwrap();
        let fs = TagFs::new(dir.path().to_path_buf(), scan);
        let music_ino = fs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["music".to_string()]));

        for (label, ino) in [("music", music_ino), ("_all", ALL_INODE)] {
            let names = readdir_paged(&fs, ino, 7).await;
            let files: Vec<&String> = names.iter().filter(|n| n.ends_with(".mp3")).collect();
            let unique: BTreeSet<String> = files.iter().map(|n| (*n).clone()).collect();
            assert_eq!(unique, expected, "{label}: wrong set of files");
            assert_eq!(files.len(), expected.len(), "{label}: duplicated entries");
            assert_eq!(&names[..2], &[".".to_string(), "..".to_string()]);
        }
    }

    /// The paged reads above go through fh 0, which rebuilds. This covers the
    /// real path: opendir snapshots, readdir serves slices of it, releasedir
    /// drops it.
    #[tokio::test(flavor = "multi_thread")]
    async fn opendir_snapshot_serves_pages_then_is_released() {
        use futures_util::StreamExt;

        let dir = tempdir().unwrap();
        write_test_layout(dir.path());
        let scan = crate::scanner::scan_tree(dir.path(), false).unwrap();
        let fs = TagFs::new(dir.path().to_path_buf(), scan);
        let req = Request {
            unique: 0,
            uid: 0,
            gid: 0,
            pid: 0,
        };

        let fh = fs.opendir(req, ALL_INODE, 0).await.unwrap().fh;
        assert_ne!(fh, 0, "fh 0 means stateless to fuse3");
        assert_eq!(fs.dir_handles.lock().unwrap().len(), 1);

        let mut names = Vec::new();
        let mut offset = 0i64;
        loop {
            let batch: Vec<DirectoryEntry> = fs
                .readdir(req, ALL_INODE, fh, offset)
                .await
                .unwrap()
                .entries
                .take(2)
                .map(|e| e.unwrap())
                .collect()
                .await;
            let Some(last) = batch.last() else { break };
            offset = last.offset;
            names.extend(batch.iter().map(|e| e.name.to_string_lossy().to_string()));
        }
        assert_eq!(names, readdir_paged(&fs, ALL_INODE, 2).await);

        fs.releasedir(req, ALL_INODE, fh, 0).await.unwrap();
        assert!(fs.dir_handles.lock().unwrap().is_empty(), "handle leaked");
    }

    /// Entry order must not depend on the hash seed of a freshly built set.
    #[tokio::test(flavor = "multi_thread")]
    async fn readdir_order_is_stable_across_calls() {
        let dir = tempdir().unwrap();
        write_test_layout(dir.path());
        let scan = crate::scanner::scan_tree(dir.path(), false).unwrap();
        let fs = TagFs::new(dir.path().to_path_buf(), scan);

        let first = readdir_paged(&fs, ALL_INODE, 100).await;
        for _ in 0..5 {
            assert_eq!(readdir_paged(&fs, ALL_INODE, 100).await, first);
        }
    }

    /// tag_index is derived state, so a mutation path that forgets to update
    /// it would silently make get_avail_tags list tags that no longer exist,
    /// or hide ones that do. Check it against a rebuild after each mutation.
    #[test]
    fn tag_index_stays_consistent_with_tagdirs() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        let check = |state: &mut FsState, what: &str| {
            let live = state.tag_index.clone();
            state.rebuild_tag_index();
            assert_eq!(live, state.tag_index, "tag_index stale after {what}");
        };
        check(&mut state, "scan");

        let jazz = BTreeSet::from(["jazz".to_string()]);
        state.get_dir_for_tags(&jazz, &root).unwrap();
        check(&mut state, "get_dir_for_tags");

        state.rename_tag("jazz", "blues", &root).unwrap();
        check(&mut state, "rename_tag");
        assert!(state.get_avail_tags(&BTreeSet::new()).contains("blues"));

        state.remove_tagdir(&BTreeSet::from(["blues".to_string()]));
        check(&mut state, "remove_tagdir");
        assert!(!state.get_avail_tags(&BTreeSet::new()).contains("blues"));

        state
            .add_remove_tags(
                "song.mp3",
                &BTreeSet::from(["live".to_string()]),
                &BTreeSet::new(),
                &root,
            )
            .unwrap();
        check(&mut state, "add_remove_tags");
    }

    // --- get_avail_tags tests ---

    #[test]
    fn avail_tags_at_root() {
        let state = make_test_state();
        let tags = state.get_avail_tags(&BTreeSet::new());
        assert_eq!(
            tags,
            BTreeSet::from([
                "music".to_string(),
                "rock".to_string(),
                "photos".to_string()
            ])
        );
    }

    #[test]
    fn avail_tags_single() {
        let state = make_test_state();
        let tags = state.get_avail_tags(&BTreeSet::from(["music".to_string()]));
        assert_eq!(tags, BTreeSet::from(["rock".to_string()]));
    }

    #[test]
    fn avail_tags_full() {
        let state = make_test_state();
        let tags = state.get_avail_tags(&BTreeSet::from(["music".to_string(), "rock".to_string()]));
        assert!(tags.is_empty());
    }

    #[test]
    fn avail_tags_nonexistent() {
        let state = make_test_state();
        let tags = state.get_avail_tags(&BTreeSet::from(["nonexistent".to_string()]));
        assert!(tags.is_empty());
    }

    #[test]
    fn avail_tags_partial() {
        let state = make_test_state();
        let tags = state.get_avail_tags(&BTreeSet::from(["photos".to_string()]));
        assert!(tags.is_empty());
    }

    // --- get_matching_files tests ---

    #[test]
    fn matching_files_root() {
        let state = make_test_state();
        let files = state.get_matching_files(&BTreeSet::new());
        assert_eq!(files.len(), 4);
        assert!(files.contains("song.mp3"));
        assert!(files.contains("heavy.mp3"));
        assert!(files.contains("pic.jpg"));
        assert!(files.contains("readme.txt"));
    }

    #[test]
    fn matching_files_single_tag() {
        let state = make_test_state();
        let files = state.get_matching_files(&BTreeSet::from(["music".to_string()]));
        assert_eq!(files.len(), 2);
        assert!(files.contains("song.mp3"));
        assert!(files.contains("heavy.mp3"));
    }

    #[test]
    fn matching_files_two_tags() {
        let state = make_test_state();
        let files =
            state.get_matching_files(&BTreeSet::from(["music".to_string(), "rock".to_string()]));
        assert_eq!(files.len(), 1);
        assert!(files.contains("heavy.mp3"));
    }

    #[test]
    fn matching_files_nonexistent() {
        let state = make_test_state();
        let files = state.get_matching_files(&BTreeSet::from(["nonexistent".to_string()]));
        assert!(files.is_empty());
    }

    /// count_matching_files must agree with get_matching_files everywhere,
    /// including its O(1) shortcuts for zero and one tag.
    #[test]
    fn count_matching_files_matches_get() {
        let state = make_test_state();
        let mut tag_sets = vec![
            BTreeSet::new(),
            BTreeSet::from(["nonexistent".to_string()]),
            BTreeSet::from(["music".to_string(), "nonexistent".to_string()]),
        ];
        for tag in state.by_tags.keys() {
            tag_sets.push(BTreeSet::from([tag.clone()]));
            for other in state.by_tags.keys() {
                tag_sets.push(BTreeSet::from([tag.clone(), other.clone()]));
            }
        }
        for tags in tag_sets {
            assert_eq!(
                state.count_matching_files(&tags),
                state.get_matching_files(&tags).len(),
                "tags {tags:?}"
            );
        }
    }

    #[test]
    fn matching_files_photos() {
        let state = make_test_state();
        let files = state.get_matching_files(&BTreeSet::from(["photos".to_string()]));
        assert_eq!(files.len(), 1);
        assert!(files.contains("pic.jpg"));
    }

    // --- Edge case tests ---

    #[test]
    fn file_and_tag_same_name() {
        let mut files = HashMap::new();
        files.insert(
            "music".to_string(),
            FileEntry {
                ffn: PathBuf::from("rock/music"),
                tags: BTreeSet::from(["rock".to_string()]),
            },
        );
        files.insert(
            "song.mp3".to_string(),
            FileEntry {
                ffn: PathBuf::from("music/song.mp3"),
                tags: BTreeSet::from(["music".to_string()]),
            },
        );

        let mut tagdirs: HashMap<BTreeSet<String>, HashSet<PathBuf>> = HashMap::new();
        tagdirs
            .entry(BTreeSet::from(["music".to_string()]))
            .or_default()
            .insert(PathBuf::from("music"));
        tagdirs
            .entry(BTreeSet::from(["rock".to_string()]))
            .or_default()
            .insert(PathBuf::from("rock"));

        let mut by_tags: HashMap<String, HashSet<String>> = HashMap::new();
        by_tags
            .entry("music".to_string())
            .or_default()
            .insert("song.mp3".to_string());
        by_tags
            .entry("rock".to_string())
            .or_default()
            .insert("music".to_string());

        let state = FsState::new(files, tagdirs, by_tags);

        // "music" file should be findable via matching_files
        let rock_files = state.get_matching_files(&BTreeSet::from(["rock".to_string()]));
        assert!(rock_files.contains("music"));

        // "music" tag should appear in avail_tags at root
        let root_tags = state.get_avail_tags(&BTreeSet::new());
        assert!(root_tags.contains("music"));
    }

    #[test]
    fn empty_filesystem() {
        let state = FsState::new(HashMap::new(), HashMap::new(), HashMap::new());

        assert!(state.get_avail_tags(&BTreeSet::new()).is_empty());
        assert!(state.get_matching_files(&BTreeSet::new()).is_empty());
    }

    #[test]
    fn single_file_no_tags() {
        let mut files = HashMap::new();
        files.insert(
            "lonely.txt".to_string(),
            FileEntry {
                ffn: PathBuf::from("lonely.txt"),
                tags: BTreeSet::new(),
            },
        );

        let state = FsState::new(files, HashMap::new(), HashMap::new());

        let root_files = state.get_matching_files(&BTreeSet::new());
        assert_eq!(root_files.len(), 1);
        assert!(root_files.contains("lonely.txt"));

        assert!(state.get_avail_tags(&BTreeSet::new()).is_empty());
    }

    #[test]
    fn many_tags_deep() {
        let mut files = HashMap::new();
        files.insert(
            "file.txt".to_string(),
            FileEntry {
                ffn: PathBuf::from("a/b/c/d/e/file.txt"),
                tags: BTreeSet::from([
                    "a".to_string(),
                    "b".to_string(),
                    "c".to_string(),
                    "d".to_string(),
                    "e".to_string(),
                ]),
            },
        );

        let all_tags: BTreeSet<String> = ["a", "b", "c", "d", "e"]
            .iter()
            .map(|s| s.to_string())
            .collect();

        let mut tagdirs: HashMap<BTreeSet<String>, HashSet<PathBuf>> = HashMap::new();
        tagdirs
            .entry(all_tags.clone())
            .or_default()
            .insert(PathBuf::from("a/b/c/d/e"));

        let mut by_tags: HashMap<String, HashSet<String>> = HashMap::new();
        for t in &all_tags {
            by_tags
                .entry(t.clone())
                .or_default()
                .insert("file.txt".to_string());
        }

        let state = FsState::new(files, tagdirs, by_tags);

        // At root, all 5 tags available
        let root_avail = state.get_avail_tags(&BTreeSet::new());
        assert_eq!(root_avail.len(), 5);

        // After selecting {a}, remaining are {b,c,d,e}
        let after_a = state.get_avail_tags(&BTreeSet::from(["a".to_string()]));
        assert_eq!(after_a.len(), 4);
        assert!(!after_a.contains("a"));

        // After selecting {a,b,c,d}, only {e} left
        let after_abcd = state.get_avail_tags(&BTreeSet::from([
            "a".to_string(),
            "b".to_string(),
            "c".to_string(),
            "d".to_string(),
        ]));
        assert_eq!(after_abcd, BTreeSet::from(["e".to_string()]));

        // After selecting all 5, no more tags
        let after_all = state.get_avail_tags(&all_tags);
        assert!(after_all.is_empty());
    }

    #[test]
    fn tag_order_canonical_inode() {
        let mut state = make_test_state();

        // Insert {a, b} in one order
        let tags1 = BTreeSet::from(["a".to_string(), "b".to_string()]);
        let ino1 = state.inode_table.get_or_alloc_dir(&tags1);

        // BTreeSet is always sorted, so this is the same set
        let mut tags2 = BTreeSet::new();
        tags2.insert("b".to_string());
        tags2.insert("a".to_string());
        let ino2 = state.inode_table.get_or_alloc_dir(&tags2);

        assert_eq!(ino1, ino2);
    }

    // --- Special directory tests ---

    #[test]
    fn inode_table_has_special_dirs() {
        let tbl = InodeTable::new();
        match tbl.get(ALL_INODE) {
            Some(InodeEntry::SpecialDir(kind)) => assert_eq!(*kind, SpecialKind::All),
            other => panic!("Expected SpecialDir(All), got {:?}", other),
        }
        match tbl.get(UNTAGGED_INODE) {
            Some(InodeEntry::SpecialDir(kind)) => assert_eq!(*kind, SpecialKind::Untagged),
            other => panic!("Expected SpecialDir(Untagged), got {:?}", other),
        }
    }

    #[test]
    fn dynamic_inodes_start_after_reserved() {
        let mut tbl = InodeTable::new();
        let ino = tbl.get_or_alloc_dir(&BTreeSet::from(["x".to_string()]));
        assert!(ino >= 4, "Dynamic inode {} should be >= 4", ino);
    }

    #[test]
    fn get_untagged_files_basic() {
        let state = make_test_state();
        let untagged = state.get_untagged_files();
        assert_eq!(untagged.len(), 1);
        assert!(untagged.contains("readme.txt"));
    }

    #[test]
    fn get_untagged_files_none() {
        let mut files = HashMap::new();
        files.insert(
            "song.mp3".to_string(),
            FileEntry {
                ffn: PathBuf::from("music/song.mp3"),
                tags: BTreeSet::from(["music".to_string()]),
            },
        );
        let state = FsState::new(files, HashMap::new(), HashMap::new());
        assert!(state.get_untagged_files().is_empty());
    }

    #[test]
    fn get_untagged_files_all_untagged() {
        let mut files = HashMap::new();
        files.insert(
            "a.txt".to_string(),
            FileEntry {
                ffn: PathBuf::from("a.txt"),
                tags: BTreeSet::new(),
            },
        );
        files.insert(
            "b.txt".to_string(),
            FileEntry {
                ffn: PathBuf::from("b.txt"),
                tags: BTreeSet::new(),
            },
        );
        let state = FsState::new(files, HashMap::new(), HashMap::new());
        let untagged = state.get_untagged_files();
        assert_eq!(untagged.len(), 2);
        assert!(untagged.contains("a.txt"));
        assert!(untagged.contains("b.txt"));
    }

    #[test]
    fn empty_filesystem_untagged() {
        let state = FsState::new(HashMap::new(), HashMap::new(), HashMap::new());
        assert!(state.get_untagged_files().is_empty());
    }

    // --- FsState mutation tests ---

    #[test]
    fn get_dir_for_tags_existing() {
        let mut state = make_test_state();
        let root = PathBuf::from("/tmp/nonexistent");
        let tags = BTreeSet::from(["music".to_string()]);
        let dir = state.get_dir_for_tags(&tags, &root).unwrap();
        assert_eq!(dir, PathBuf::from("music"));
    }

    #[test]
    fn get_dir_for_tags_empty() {
        let mut state = make_test_state();
        let root = PathBuf::from("/tmp/nonexistent");
        let tags = BTreeSet::new();
        let dir = state.get_dir_for_tags(&tags, &root).unwrap();
        assert_eq!(dir, PathBuf::from(""));
    }

    #[test]
    fn replace_tag_in_path_basic() {
        let path = PathBuf::from("music/rock");
        let result = FsState::replace_tag_in_path(&path, "rock", "metal");
        assert_eq!(result, PathBuf::from("music/metal"));
    }

    #[test]
    fn replace_tag_in_path_first() {
        let path = PathBuf::from("rock/heavy.mp3");
        let result = FsState::replace_tag_in_path(&path, "rock", "metal");
        assert_eq!(result, PathBuf::from("metal/heavy.mp3"));
    }

    #[test]
    fn replace_tag_in_path_no_match() {
        let path = PathBuf::from("music/jazz");
        let result = FsState::replace_tag_in_path(&path, "rock", "metal");
        assert_eq!(result, PathBuf::from("music/jazz"));
    }

    #[test]
    fn replace_tag_in_ffn_keeps_basename() {
        // Directory components follow the every-component rule; the
        // basename is the file's on-disk name and never changes.
        let ffn = PathBuf::from("a/rock/b/rock");
        let result = FsState::replace_tag_in_ffn(&ffn, "rock", "metal");
        assert_eq!(result, PathBuf::from("a/metal/b/rock"));
    }

    // --- Physical I/O mutation tests (using tempdir) ---

    /// Create a physical file and matching FsState for mutation testing.
    fn make_physical_state(root: &std::path::Path) -> FsState {
        write_test_layout(root);
        scan_to_state(root)
    }

    // --- relocate_file tests ---

    #[test]
    fn relocate_file_basic() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        // A basename-only rename: the final tag set is the file's own.
        let final_tags = BTreeSet::from(["music".to_string()]);
        state
            .relocate_file("song.mp3", "track.mp3", &final_tags, &root)
            .unwrap();

        // Physical file moved
        assert!(!root.join("music/song.mp3").exists());
        assert!(root.join("music/track.mp3").exists());
        assert_eq!(
            fs::read_to_string(root.join("music/track.mp3")).unwrap(),
            "song data"
        );

        // State updated
        assert!(!state.files.contains_key("song.mp3"));
        assert!(state.files.contains_key("track.mp3"));
        assert_eq!(
            state.files["track.mp3"].ffn,
            PathBuf::from("music/track.mp3")
        );
        assert_eq!(
            state.files["track.mp3"].tags,
            BTreeSet::from(["music".to_string()])
        );

        // by_tags updated
        assert!(state.by_tags["music"].contains("track.mp3"));
        assert!(!state.by_tags["music"].contains("song.mp3"));
    }

    #[test]
    fn relocate_file_nonexistent() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        let err = state
            .relocate_file("nope.txt", "new.txt", &BTreeSet::new(), &root)
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENOENT));
    }

    #[test]
    fn relocate_file_untagged() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        state
            .relocate_file("readme.txt", "notes.txt", &BTreeSet::new(), &root)
            .unwrap();

        assert!(!root.join("readme.txt").exists());
        assert!(root.join("notes.txt").exists());
        assert!(state.files.contains_key("notes.txt"));
        assert!(state.files["notes.txt"].tags.is_empty());
    }

    /// A physical file state does not know under the destination basename
    /// sits at the final home: the relocation refuses with EEXIST before
    /// the first physical step. The old two-step plain path committed the
    /// basename rename first, and the retag refusal after it left the
    /// file renamed but not moved.
    #[test]
    fn relocate_file_refuses_occupied_final_home() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        // Untracked data at the final home, unknown to state under that name.
        fs::write(root.join("photos/new.mp3"), "stranger").unwrap();

        let final_tags = BTreeSet::from(["photos".to_string()]);
        let err = state
            .relocate_file("song.mp3", "new.mp3", &final_tags, &root)
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EEXIST));

        // Nothing moved: source and state untouched.
        assert!(root.join("music/song.mp3").exists());
        assert!(!root.join("music/new.mp3").exists());
        assert!(state.files.contains_key("song.mp3"));
        assert!(!state.files.contains_key("new.mp3"));
        assert_eq!(state.files["song.mp3"].ffn, PathBuf::from("music/song.mp3"));
        assert_eq!(
            fs::read_to_string(root.join("photos/new.mp3")).unwrap(),
            "stranger"
        );
    }

    // --- add_remove_tags tests ---

    #[test]
    fn add_tag_to_file() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        let to_add = BTreeSet::from(["rock".to_string()]);
        let to_remove = BTreeSet::new();
        state
            .add_remove_tags("song.mp3", &to_add, &to_remove, &root)
            .unwrap();

        // File should now be in music/rock/
        assert!(!root.join("music/song.mp3").exists());
        assert!(root.join("music/rock/song.mp3").exists());
        assert_eq!(
            state.files["song.mp3"].tags,
            BTreeSet::from(["music".to_string(), "rock".to_string()])
        );
        assert!(state.by_tags["rock"].contains("song.mp3"));
    }

    #[test]
    fn remove_tag_from_file() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        let to_add = BTreeSet::new();
        let to_remove = BTreeSet::from(["rock".to_string()]);
        state
            .add_remove_tags("heavy.mp3", &to_add, &to_remove, &root)
            .unwrap();

        // File should now be in music/ only
        assert!(!root.join("music/rock/heavy.mp3").exists());
        assert!(root.join("music/heavy.mp3").exists());
        assert_eq!(
            state.files["heavy.mp3"].tags,
            BTreeSet::from(["music".to_string()])
        );
        assert!(!state.by_tags["rock"].contains("heavy.mp3"));
        assert!(state.by_tags["music"].contains("heavy.mp3"));
    }

    #[test]
    fn remove_all_tags_from_file() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        let to_add = BTreeSet::new();
        let to_remove = BTreeSet::from(["music".to_string()]);
        state
            .add_remove_tags("song.mp3", &to_add, &to_remove, &root)
            .unwrap();

        // File should be at source root (untagged)
        assert!(!root.join("music/song.mp3").exists());
        assert!(root.join("song.mp3").exists());
        assert!(state.files["song.mp3"].tags.is_empty());
        assert!(!state.by_tags["music"].contains("song.mp3"));
    }

    #[test]
    fn swap_tags_on_file() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        let to_add = BTreeSet::from(["photos".to_string()]);
        let to_remove = BTreeSet::from(["music".to_string()]);
        state
            .add_remove_tags("song.mp3", &to_add, &to_remove, &root)
            .unwrap();

        assert!(!root.join("music/song.mp3").exists());
        assert!(root.join("photos/song.mp3").exists());
        assert_eq!(
            state.files["song.mp3"].tags,
            BTreeSet::from(["photos".to_string()])
        );
        assert!(!state.by_tags["music"].contains("song.mp3"));
        assert!(state.by_tags["photos"].contains("song.mp3"));
    }

    #[test]
    fn add_tags_creates_new_dir() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        // Add a brand new tag that doesn't exist yet
        let to_add = BTreeSet::from(["jazz".to_string()]);
        let to_remove = BTreeSet::from(["music".to_string()]);
        state
            .add_remove_tags("song.mp3", &to_add, &to_remove, &root)
            .unwrap();

        assert!(root.join("jazz").is_dir());
        assert!(root.join("jazz/song.mp3").exists());
        assert_eq!(
            state.files["song.mp3"].tags,
            BTreeSet::from(["jazz".to_string()])
        );
        assert!(state.by_tags.contains_key("jazz"));
        assert!(state.by_tags["jazz"].contains("song.mp3"));
    }

    #[test]
    fn add_remove_tags_noop() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        // No adds, no removes = no-op
        state
            .add_remove_tags("song.mp3", &BTreeSet::new(), &BTreeSet::new(), &root)
            .unwrap();

        assert!(root.join("music/song.mp3").exists());
        assert_eq!(
            state.files["song.mp3"].tags,
            BTreeSet::from(["music".to_string()])
        );
    }

    // --- rename_tag tests ---

    #[test]
    fn rename_tag_basic() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        state.rename_tag("music", "audio", &root).unwrap();

        // Physical dirs renamed
        assert!(!root.join("music").exists());
        assert!(root.join("audio").is_dir());
        assert!(root.join("audio/rock").is_dir());

        // Files moved
        assert!(root.join("audio/song.mp3").exists());
        assert!(root.join("audio/rock/heavy.mp3").exists());
        assert_eq!(
            fs::read_to_string(root.join("audio/song.mp3")).unwrap(),
            "song data"
        );

        // State: files updated
        assert_eq!(
            state.files["song.mp3"].tags,
            BTreeSet::from(["audio".to_string()])
        );
        assert_eq!(state.files["song.mp3"].ffn, PathBuf::from("audio/song.mp3"));
        assert_eq!(
            state.files["heavy.mp3"].tags,
            BTreeSet::from(["audio".to_string(), "rock".to_string()])
        );
        assert_eq!(
            state.files["heavy.mp3"].ffn,
            PathBuf::from("audio/rock/heavy.mp3")
        );

        // State: by_tags updated
        assert!(!state.by_tags.contains_key("music"));
        assert!(state.by_tags.contains_key("audio"));
        assert!(state.by_tags["audio"].contains("song.mp3"));
        assert!(state.by_tags["audio"].contains("heavy.mp3"));

        // State: tagdirs updated
        assert!(state
            .tagdirs
            .contains_key(&BTreeSet::from(["audio".to_string()])));
        assert!(state
            .tagdirs
            .contains_key(&BTreeSet::from(["audio".to_string(), "rock".to_string()])));
        assert!(!state
            .tagdirs
            .contains_key(&BTreeSet::from(["music".to_string()])));
    }

    #[test]
    fn rename_tag_collision() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        // Renaming to an existing tag should fail
        let err = state.rename_tag("music", "rock", &root).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EEXIST));
    }

    // Renaming a tag to a special name collides with the special
    // directories and must be rejected with EINVAL.
    #[test]
    fn rename_tag_to_special_name_is_rejected() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        let err = state.rename_tag("rock", "_all", &root).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EINVAL));

        // Nothing should have changed: the "rock" tag and its files are intact.
        assert!(state.by_tags.contains_key("rock"));
        assert_eq!(
            state.files["heavy.mp3"].tags,
            BTreeSet::from(["music".to_string(), "rock".to_string()])
        );
        assert!(root.join("music/rock").exists());
    }

    // Renaming a tag to a name already used by a file basename must be
    // rejected with EEXIST (the tag dir would collide with that file).
    #[test]
    fn rename_tag_to_file_basename_is_eexist() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        // "song.mp3" is an existing file basename in the fixture.
        let err = state.rename_tag("rock", "song.mp3", &root).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EEXIST));

        // Nothing should have changed.
        assert!(state.by_tags.contains_key("rock"));
        assert!(!state.by_tags.contains_key("song.mp3"));
    }

    #[test]
    fn rename_tag_noop_same_name() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        state.rename_tag("music", "music", &root).unwrap();
        // Nothing should change
        assert!(root.join("music/song.mp3").exists());
    }

    #[test]
    fn rename_tag_leaf() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        state.rename_tag("rock", "metal", &root).unwrap();

        // Physical
        assert!(!root.join("music/rock").exists());
        assert!(root.join("music/metal").is_dir());
        assert!(root.join("music/metal/heavy.mp3").exists());

        // State
        assert_eq!(
            state.files["heavy.mp3"].tags,
            BTreeSet::from(["music".to_string(), "metal".to_string()])
        );
        assert_eq!(
            state.files["heavy.mp3"].ffn,
            PathBuf::from("music/metal/heavy.mp3")
        );
        assert!(!state.by_tags.contains_key("rock"));
        assert!(state.by_tags["metal"].contains("heavy.mp3"));

        // song.mp3 unaffected (only has "music" tag)
        assert_eq!(
            state.files["song.mp3"].tags,
            BTreeSet::from(["music".to_string()])
        );
    }

    // --- get_dir_for_tags with physical creation ---

    #[test]
    fn get_dir_for_tags_creates_new() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        let tags = BTreeSet::from(["jazz".to_string()]);
        let result = state.get_dir_for_tags(&tags, &root).unwrap();

        assert_eq!(result, PathBuf::from("jazz"));
        assert!(root.join("jazz").is_dir());
        assert!(state.tagdirs.contains_key(&tags));
        assert!(state.by_tags.contains_key("jazz"));
    }

    #[test]
    fn get_dir_for_tags_creates_multi() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        let tags = BTreeSet::from(["alpha".to_string(), "beta".to_string()]);
        let result = state.get_dir_for_tags(&tags, &root).unwrap();

        assert_eq!(result, PathBuf::from("alpha/beta"));
        assert!(root.join("alpha/beta").is_dir());
    }

    // --- Integration-style: rename + retag in one step ---

    #[test]
    fn rename_and_retag_file() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        // Rename song.mp3 -> track.mp3 and move from music to photos in
        // one relocation.
        let final_tags = BTreeSet::from(["photos".to_string()]);
        state
            .relocate_file("song.mp3", "track.mp3", &final_tags, &root)
            .unwrap();

        assert!(!root.join("music/song.mp3").exists());
        assert!(!root.join("music/track.mp3").exists());
        assert!(root.join("photos/track.mp3").exists());
        assert_eq!(
            state.files["track.mp3"].tags,
            BTreeSet::from(["photos".to_string()])
        );
    }

    // --- Simulate unlink state changes ---

    #[test]
    fn unlink_state_cleanup() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        let ffn = state.files["song.mp3"].ffn.clone();
        let tags = state.files["song.mp3"].tags.clone();

        // Physical delete
        fs::remove_file(root.join(&ffn)).unwrap();

        // State cleanup (mirrors what the FUSE unlink method does)
        state.files.remove("song.mp3");
        for tag in &tags {
            if let Some(set) = state.by_tags.get_mut(tag) {
                set.remove("song.mp3");
            }
        }
        state.inode_table.get_or_alloc_file("song.mp3"); // alloc first so we can remove
        state.inode_table.remove_file("song.mp3");

        assert!(!state.files.contains_key("song.mp3"));
        assert!(!state.by_tags["music"].contains("song.mp3"));
        // heavy.mp3 still in music
        assert!(state.by_tags["music"].contains("heavy.mp3"));

        // Matching files should no longer include song.mp3
        let music_files = state.get_matching_files(&BTreeSet::from(["music".to_string()]));
        assert!(!music_files.contains("song.mp3"));
        assert!(music_files.contains("heavy.mp3"));
    }

    // --- Simulate mkdir state changes ---

    #[test]
    fn mkdir_creates_tag_dir() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        let child_tags = BTreeSet::from(["jazz".to_string()]);
        state.get_dir_for_tags(&child_tags, &root).unwrap();
        state.inode_table.get_or_alloc_dir(&child_tags);

        assert!(root.join("jazz").is_dir());
        assert!(state.tagdirs.contains_key(&child_tags));
        let avail = state.get_avail_tags(&BTreeSet::new());
        assert!(avail.contains("jazz"));
    }

    #[test]
    fn mkdir_nested_creates_tag_dir() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        // Create a nested tag dir: music + jazz
        let child_tags = BTreeSet::from(["music".to_string(), "jazz".to_string()]);
        state.get_dir_for_tags(&child_tags, &root).unwrap();

        assert!(root.join("jazz/music").is_dir());
        assert!(state.tagdirs.contains_key(&child_tags));
    }

    // --- Simulate rmdir state changes ---

    #[test]
    fn rmdir_removes_empty_tag_dir() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        // First move the file out of photos so the dir is empty
        let to_add = BTreeSet::from(["music".to_string()]);
        let to_remove = BTreeSet::from(["photos".to_string()]);
        state
            .add_remove_tags("pic.jpg", &to_add, &to_remove, &root)
            .unwrap();

        // Now rmdir photos
        let photos_tags = BTreeSet::from(["photos".to_string()]);
        if let Some(dirs) = state.tagdirs.get(&photos_tags) {
            for d in dirs.clone() {
                fs::remove_dir(root.join(&d)).unwrap();
            }
        }
        state.tagdirs.remove(&photos_tags);
        state.inode_table.remove_dir(&photos_tags);

        assert!(!root.join("photos").exists());
        assert!(!state.tagdirs.contains_key(&photos_tags));
    }

    // --- Simulate create state changes ---

    #[test]
    fn create_file_with_tags() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        let tags = BTreeSet::from(["music".to_string()]);
        let dir_path = state.get_dir_for_tags(&tags, &root).unwrap();
        let ffn = dir_path.join("new_song.mp3");
        fs::write(root.join(&ffn), "new song data").unwrap();

        state.files.insert(
            "new_song.mp3".to_string(),
            FileEntry {
                ffn,
                tags: tags.clone(),
            },
        );
        for tag in &tags {
            state
                .by_tags
                .entry(tag.clone())
                .or_default()
                .insert("new_song.mp3".to_string());
        }

        assert!(root.join("music/new_song.mp3").exists());
        assert!(state.files.contains_key("new_song.mp3"));
        assert!(state.by_tags["music"].contains("new_song.mp3"));

        let music_files = state.get_matching_files(&BTreeSet::from(["music".to_string()]));
        assert!(music_files.contains("new_song.mp3"));
    }

    #[test]
    fn create_file_untagged() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        let tags = BTreeSet::new();
        let dir_path = state.get_dir_for_tags(&tags, &root).unwrap();
        let ffn = if dir_path.as_os_str().is_empty() {
            PathBuf::from("new.txt")
        } else {
            dir_path.join("new.txt")
        };
        fs::write(root.join(&ffn), "new data").unwrap();

        state.files.insert(
            "new.txt".to_string(),
            FileEntry {
                ffn,
                tags: tags.clone(),
            },
        );

        assert!(root.join("new.txt").exists());
        assert!(state.files["new.txt"].tags.is_empty());
        assert!(state.get_untagged_files().contains("new.txt"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_in_all_dir_is_rejected() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let err = tagfs
            .create(req(), ALL_INODE, OsStr::new("x.txt"), 0o644, 0)
            .await
            .unwrap_err();
        assert_eq!(err, Errno::from(libc::EPERM));

        // No file leaked into the source root, and state is untouched.
        assert!(!root.join("x.txt").exists(), "file leaked into source root");
        assert!(!tagfs.state.read().unwrap().files.contains_key("x.txt"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_in_untagged_dir_is_rejected() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let err = tagfs
            .create(req(), UNTAGGED_INODE, OsStr::new("y.txt"), 0o644, 0)
            .await
            .unwrap_err();
        assert_eq!(err, Errno::from(libc::EPERM));

        // No file leaked into the source root, and state is untouched.
        assert!(!root.join("y.txt").exists(), "file leaked into source root");
        assert!(!tagfs.state.read().unwrap().files.contains_key("y.txt"));
    }

    /// A raw FUSE client can create a file whose name lookup denotes as a
    /// tag dir: the kernel's pre-create lookup refuses the name first, but
    /// a client bypassing kernel path resolution reaches the handler. The
    /// file would win its name over the tag dir and shadow it, so create
    /// refuses with EEXIST. The tag dir has no physical directory under
    /// the parent's path here, or the O_EXCL open would refuse the name
    /// anyway and the test would pass without the check.
    #[tokio::test(flavor = "multi_thread")]
    async fn create_on_available_tag_is_rejected() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        // The {music, rock} tag dir lives at rock/music, so music/rock
        // does not exist on disk: nothing but the check stops the create.
        fs::create_dir_all(root.join("music")).unwrap();
        fs::create_dir_all(root.join("rock/music")).unwrap();
        fs::write(root.join("music/song.mp3"), "song data").unwrap();
        fs::write(root.join("rock/music/heavy.mp3"), "heavy data").unwrap();
        let scan = crate::scanner::scan_tree(&root, false).unwrap();
        let tagfs = TagFs::new(root.to_path_buf(), scan);

        let music_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["music".to_string()]));

        let err = tagfs
            .create(req(), music_ino, OsStr::new("rock"), 0o644, 0)
            .await
            .unwrap_err();
        assert_eq!(err, Errno::from(libc::EEXIST));

        // Nothing leaked: no physical file, no state entry.
        assert!(!root.join("music/rock").exists(), "file leaked under music");
        assert!(!tagfs.state.read().unwrap().files.contains_key("rock"));

        // The tag dir still denotes its name.
        let entry = tagfs
            .lookup(req(), music_ino, OsStr::new("rock"))
            .await
            .unwrap();
        assert!(
            matches!(entry.attr.kind, FileType::Directory),
            "lookup denotes a file"
        );
    }

    /// At the root, lookup denotes tag dirs only, so a name a tag carries
    /// is taken there too: a file created under it would surface only in
    /// _untagged while the root keeps denoting the tag dir. Same EEXIST
    /// as under a tag dir.
    #[tokio::test(flavor = "multi_thread")]
    async fn create_tag_name_at_root_is_rejected() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        // The tag "rock" exists, but only as part of {x, rock, y}: no
        // root-level "rock" directory exists on disk, so nothing but the
        // check stops the create.
        fs::create_dir_all(root.join("x/rock/y")).unwrap();
        fs::write(root.join("x/rock/y/heavy.mp3"), "heavy data").unwrap();
        let scan = crate::scanner::scan_tree(&root, false).unwrap();
        let tagfs = TagFs::new(root.to_path_buf(), scan);

        let err = tagfs
            .create(req(), ROOT_INODE, OsStr::new("rock"), 0o644, 0)
            .await
            .unwrap_err();
        assert_eq!(err, Errno::from(libc::EEXIST));

        assert!(!root.join("rock").exists(), "file leaked into source root");
        assert!(!tagfs.state.read().unwrap().files.contains_key("rock"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rmdir_in_all_dir_is_rejected() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let err = tagfs
            .rmdir(req(), ALL_INODE, OsStr::new("music"))
            .await
            .unwrap_err();
        assert_eq!(err, Errno::from(libc::EPERM));

        // The "music" tag dir is untouched.
        assert!(root.join("music").is_dir(), "music dir was removed");
        assert!(tagfs
            .state
            .read()
            .unwrap()
            .tagdirs
            .contains_key(&BTreeSet::from(["music".to_string()])));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rmdir_in_untagged_dir_is_rejected() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let err = tagfs
            .rmdir(req(), UNTAGGED_INODE, OsStr::new("music"))
            .await
            .unwrap_err();
        assert_eq!(err, Errno::from(libc::EPERM));

        // The "music" tag dir is untouched.
        assert!(root.join("music").is_dir(), "music dir was removed");
        assert!(tagfs
            .state
            .read()
            .unwrap()
            .tagdirs
            .contains_key(&BTreeSet::from(["music".to_string()])));
    }

    /// A tag that lives only inside a larger set is visible and lookup-able at
    /// the root - the root lists every tag from the index - but `{rock}` is not
    /// a tagdirs key. `rmdir` there must report ENOENT, not a silent Ok that
    /// leaves the entry listed and still showing its matching files.
    /// (Reached via `rmdir /mnt/rock` on a real mount.)
    #[tokio::test(flavor = "multi_thread")]
    async fn rmdir_of_tag_only_inside_larger_set_is_enoent() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        // Precondition: "rock" exists only inside {music, rock} and is still
        // listed at the root.
        let names: BTreeSet<String> = readdir_entries(&tagfs, ROOT_INODE)
            .await
            .iter()
            .map(|e| e.name.to_string_lossy().to_string())
            .collect();
        assert!(names.contains("rock"), "precondition: rock listed at root");

        let err = tagfs
            .rmdir(req(), ROOT_INODE, OsStr::new("rock"))
            .await
            .unwrap_err();
        assert_eq!(err, Errno::from(libc::ENOENT));

        // Nothing changed: the real {music, rock} dir is untouched and the tag
        // is still listed at the root.
        {
            let state = tagfs.state.read().unwrap();
            assert!(
                state
                    .tagdirs
                    .contains_key(&BTreeSet::from(["music".to_string(), "rock".to_string()])),
                "the real music/rock dir was removed"
            );
        }
        assert!(root.join("music/rock").is_dir());

        let names: BTreeSet<String> = readdir_entries(&tagfs, ROOT_INODE)
            .await
            .iter()
            .map(|e| e.name.to_string_lossy().to_string())
            .collect();
        assert!(names.contains("rock"), "rock vanished from the root");
    }

    // Renaming a tag to a special name collides with the special directories
    // and must be rejected with EINVAL (reachable via `mv` on a real mount).
    #[tokio::test(flavor = "multi_thread")]
    async fn rename_to_special_name_is_rejected() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let music_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["music".to_string()]));

        let err = tagfs
            .rename(
                req(),
                music_ino,
                OsStr::new("rock"),
                music_ino,
                OsStr::new("_all"),
            )
            .await
            .unwrap_err();
        assert_eq!(err, Errno::from(libc::EINVAL));

        // The "rock" tag is untouched; no physical dir was renamed.
        assert!(root.join("music/rock").is_dir(), "rock dir was renamed");
        assert!(tagfs.state.read().unwrap().by_tags.contains_key("rock"));
    }

    // Creating a tag with a special name collides with the special
    // directories at the root and must be rejected with EINVAL (reachable
    // via `mkdir` on a real mount).
    #[tokio::test(flavor = "multi_thread")]
    async fn mkdir_to_special_name_is_rejected() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let music_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["music".to_string()]));

        for special in ["_all", "_untagged"] {
            let err = tagfs
                .mkdir(req(), music_ino, OsStr::new(special), 0o755, 0)
                .await
                .unwrap_err();
            assert_eq!(err, Errno::from(libc::EINVAL), "mkdir {special}");

            // No tag registered and no physical dir created: a tag named
            // "_all" would sort before "music" and escape to src/_all/music/.
            let state = tagfs.state.read().unwrap();
            assert!(!state
                .tagdirs
                .contains_key(&BTreeSet::from(["music".to_string(), special.to_string()])));
            assert!(!state.by_tags.contains_key(special));
            assert!(!root.join(special).exists(), "{special} dir was created");
        }
    }

    // --- Edge case & write operation tests ---

    /// Helper: build state with "rock" at two independent locations:
    /// rock/a.txt (tags={rock}) and pop/rock/b.txt (tags={pop, rock}).
    fn make_multi_location_state(root: &std::path::Path) -> FsState {
        fs::create_dir_all(root.join("rock")).unwrap();
        fs::create_dir_all(root.join("pop/rock")).unwrap();
        fs::write(root.join("rock/a.txt"), "a data").unwrap();
        fs::write(root.join("pop/rock/b.txt"), "b data").unwrap();
        fs::write(root.join("readme.txt"), "readme").unwrap();

        scan_to_state(root)
    }

    #[test]
    fn rename_tag_multiple_independent_locations() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_multi_location_state(&root);

        state.rename_tag("rock", "metal", &root).unwrap();

        // Physical dirs renamed
        assert!(!root.join("rock").exists());
        assert!(root.join("metal").is_dir());
        assert!(!root.join("pop/rock").exists());
        assert!(root.join("pop/metal").is_dir());

        // Files moved
        assert!(root.join("metal/a.txt").exists());
        assert!(root.join("pop/metal/b.txt").exists());
        assert_eq!(
            fs::read_to_string(root.join("metal/a.txt")).unwrap(),
            "a data"
        );
        assert_eq!(
            fs::read_to_string(root.join("pop/metal/b.txt")).unwrap(),
            "b data"
        );

        // State: files updated
        assert_eq!(
            state.files["a.txt"].tags,
            BTreeSet::from(["metal".to_string()])
        );
        assert_eq!(state.files["a.txt"].ffn, PathBuf::from("metal/a.txt"));
        assert_eq!(
            state.files["b.txt"].tags,
            BTreeSet::from(["metal".to_string(), "pop".to_string()])
        );
        assert_eq!(state.files["b.txt"].ffn, PathBuf::from("pop/metal/b.txt"));

        // State: by_tags updated
        assert!(!state.by_tags.contains_key("rock"));
        assert!(state.by_tags["metal"].contains("a.txt"));
        assert!(state.by_tags["metal"].contains("b.txt"));
        assert!(state.by_tags["pop"].contains("b.txt"));

        // State: tagdirs updated
        assert!(state
            .tagdirs
            .contains_key(&BTreeSet::from(["metal".to_string()])));
        assert!(state
            .tagdirs
            .contains_key(&BTreeSet::from(["metal".to_string(), "pop".to_string()])));
        assert!(!state
            .tagdirs
            .contains_key(&BTreeSet::from(["rock".to_string()])));

        // Untagged file untouched
        assert_eq!(state.files["readme.txt"].ffn, PathBuf::from("readme.txt"));
        assert!(state.files["readme.txt"].tags.is_empty());
    }

    // Rename across a repeated tag component: every `rock` occurrence is
    // renamed, so the ffn still resolves on disk. Rationale:
    // FsState::rename_tag.
    #[test]
    fn rename_tag_repeated_component() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        fs::create_dir_all(root.join("rock/rock")).unwrap();
        fs::write(root.join("rock/rock/x.mp3"), "x data").unwrap();
        fs::write(root.join("rock/plain.mp3"), "p data").unwrap();
        let mut state = scan_to_state(&root);

        state.rename_tag("rock", "jazz", &root).unwrap();

        // Every `rock` component renamed on disk, at both nesting levels.
        assert!(!root.join("rock").exists());
        assert!(root.join("jazz/jazz/x.mp3").exists());
        assert!(root.join("jazz/plain.mp3").exists());

        // State agrees with the disk: the ffn resolves to a readable file.
        assert_eq!(state.files["x.mp3"].ffn, PathBuf::from("jazz/jazz/x.mp3"));
        assert_eq!(
            fs::read_to_string(root.join(&state.files["x.mp3"].ffn)).unwrap(),
            "x data"
        );
        assert_eq!(
            state.files["x.mp3"].tags,
            BTreeSet::from(["jazz".to_string()])
        );

        // Every tagdirs path for the new tag exists on disk.
        let jazz = BTreeSet::from(["jazz".to_string()]);
        for d in &state.tagdirs[&jazz] {
            assert!(
                root.join(d).is_dir(),
                "tagdirs path {} missing on disk",
                d.display()
            );
        }
    }

    // Rename a tag that is also a file's basename: the file's on-disk name
    // must survive, so only the directory component of the ffn is rewritten.
    // Rationale: FsState::replace_tag_in_ffn.
    #[test]
    fn rename_tag_basename_equals_tag() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        fs::create_dir_all(root.join("rock")).unwrap();
        fs::write(root.join("rock/rock"), "y data").unwrap();
        let mut state = scan_to_state(&root);

        state.rename_tag("rock", "jazz", &root).unwrap();

        // The directory is renamed on disk; the file keeps its name.
        assert!(!root.join("rock").exists());
        assert!(root.join("jazz/rock").exists());
        assert!(!root.join("jazz/jazz").exists());

        // State agrees with the disk: the ffn resolves to a readable file.
        assert_eq!(state.files["rock"].ffn, PathBuf::from("jazz/rock"));
        assert_eq!(
            fs::read_to_string(root.join(&state.files["rock"].ffn)).unwrap(),
            "y data"
        );
        assert_eq!(
            state.files["rock"].tags,
            BTreeSet::from(["jazz".to_string()])
        );

        // Every tagdirs path for the new tag exists on disk.
        let jazz = BTreeSet::from(["jazz".to_string()]);
        for d in &state.tagdirs[&jazz] {
            assert!(
                root.join(d).is_dir(),
                "tagdirs path {} missing on disk",
                d.display()
            );
        }
    }

    #[test]
    fn add_remove_tags_preserves_superset() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        // heavy.mp3 has {music, rock}. Remove only {music} (simulating move from /music/ level).
        let to_add = BTreeSet::new();
        let to_remove = BTreeSet::from(["music".to_string()]);
        state
            .add_remove_tags("heavy.mp3", &to_add, &to_remove, &root)
            .unwrap();

        // "rock" tag should be preserved
        assert_eq!(
            state.files["heavy.mp3"].tags,
            BTreeSet::from(["rock".to_string()])
        );
        // File should now be at rock/heavy.mp3 (not music/rock/heavy.mp3)
        assert_eq!(
            state.files["heavy.mp3"].ffn,
            PathBuf::from("rock/heavy.mp3")
        );
        assert!(!root.join("music/rock/heavy.mp3").exists());
        assert!(root.join("rock/heavy.mp3").exists());
        assert_eq!(
            fs::read_to_string(root.join("rock/heavy.mp3")).unwrap(),
            "heavy data"
        );

        // by_tags: removed from music, still in rock
        assert!(!state.by_tags["music"].contains("heavy.mp3"));
        assert!(state.by_tags["rock"].contains("heavy.mp3"));
    }

    #[test]
    fn add_remove_tags_strip_all_tags() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        // heavy.mp3 has {music, rock}. Remove both.
        let to_add = BTreeSet::new();
        let to_remove = BTreeSet::from(["music".to_string(), "rock".to_string()]);
        state
            .add_remove_tags("heavy.mp3", &to_add, &to_remove, &root)
            .unwrap();

        // File should be at source root with no tags
        assert!(state.files["heavy.mp3"].tags.is_empty());
        assert_eq!(state.files["heavy.mp3"].ffn, PathBuf::from("heavy.mp3"));
        assert!(!root.join("music/rock/heavy.mp3").exists());
        assert!(root.join("heavy.mp3").exists());
        assert_eq!(
            fs::read_to_string(root.join("heavy.mp3")).unwrap(),
            "heavy data"
        );

        // by_tags updated
        assert!(!state.by_tags["music"].contains("heavy.mp3"));
        assert!(!state.by_tags["rock"].contains("heavy.mp3"));

        // Should now show as untagged
        assert!(state.get_untagged_files().contains("heavy.mp3"));
    }

    #[test]
    fn add_tags_to_untagged_file() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        // readme.txt is untagged at root. Add {photos}.
        let to_add = BTreeSet::from(["photos".to_string()]);
        let to_remove = BTreeSet::new();
        state
            .add_remove_tags("readme.txt", &to_add, &to_remove, &root)
            .unwrap();

        // File should now be in photos/
        assert!(!root.join("readme.txt").exists());
        assert!(root.join("photos/readme.txt").exists());
        assert_eq!(
            state.files["readme.txt"].tags,
            BTreeSet::from(["photos".to_string()])
        );
        assert_eq!(
            state.files["readme.txt"].ffn,
            PathBuf::from("photos/readme.txt")
        );
        assert!(state.by_tags["photos"].contains("readme.txt"));

        // No longer untagged
        assert!(!state.get_untagged_files().contains("readme.txt"));
    }

    #[test]
    fn rename_file_and_retag_combined() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        // Change basename AND tags: heavy.mp3 -> riff.mp3, from {music,rock} to {photos}
        let final_tags = BTreeSet::from(["photos".to_string()]);
        state
            .relocate_file("heavy.mp3", "riff.mp3", &final_tags, &root)
            .unwrap();

        // Physical: old gone, new exists
        assert!(!root.join("music/rock/heavy.mp3").exists());
        assert!(!root.join("music/rock/riff.mp3").exists());
        assert!(root.join("photos/riff.mp3").exists());
        assert_eq!(
            fs::read_to_string(root.join("photos/riff.mp3")).unwrap(),
            "heavy data"
        );

        // State
        assert!(!state.files.contains_key("heavy.mp3"));
        assert_eq!(
            state.files["riff.mp3"].tags,
            BTreeSet::from(["photos".to_string()])
        );
        assert_eq!(
            state.files["riff.mp3"].ffn,
            PathBuf::from("photos/riff.mp3")
        );
        assert!(state.by_tags["photos"].contains("riff.mp3"));
        assert!(!state.by_tags["music"].contains("riff.mp3"));
        assert!(!state.by_tags["rock"].contains("riff.mp3"));
    }

    #[test]
    fn unlink_last_file_with_tag() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        // pic.jpg is the only file with "photos" tag. Unlink it.
        let ffn = state.files["pic.jpg"].ffn.clone();
        let tags = state.files["pic.jpg"].tags.clone();
        fs::remove_file(root.join(&ffn)).unwrap();
        state.files.remove("pic.jpg");
        for tag in &tags {
            if let Some(set) = state.by_tags.get_mut(tag) {
                set.remove("pic.jpg");
            }
        }
        state.inode_table.remove_file("pic.jpg");

        // by_tags["photos"] is now empty but still exists
        assert!(state.by_tags.contains_key("photos"));
        assert!(state.by_tags["photos"].is_empty());

        // No files match the "photos" tag
        let photos_files = state.get_matching_files(&BTreeSet::from(["photos".to_string()]));
        assert!(photos_files.is_empty());

        // Tag still visible in avail_tags because tagdirs still has {photos}
        let avail = state.get_avail_tags(&BTreeSet::new());
        assert!(avail.contains("photos"));
    }

    #[test]
    fn create_then_unlink_lifecycle() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        // Create a new file with tags
        let tags = BTreeSet::from(["music".to_string(), "rock".to_string()]);
        let dir_path = state.get_dir_for_tags(&tags, &root).unwrap();
        let ffn = dir_path.join("new.mp3");
        fs::write(root.join(&ffn), "new data").unwrap();
        state.files.insert(
            "new.mp3".to_string(),
            FileEntry {
                ffn: ffn.clone(),
                tags: tags.clone(),
            },
        );
        for tag in &tags {
            state
                .by_tags
                .entry(tag.clone())
                .or_default()
                .insert("new.mp3".to_string());
        }
        state.inode_table.get_or_alloc_file("new.mp3");

        // Verify creation
        assert!(root.join(&ffn).exists());
        assert!(state.files.contains_key("new.mp3"));
        assert!(state.by_tags["music"].contains("new.mp3"));
        assert!(state.by_tags["rock"].contains("new.mp3"));
        let matching =
            state.get_matching_files(&BTreeSet::from(["music".to_string(), "rock".to_string()]));
        assert!(matching.contains("new.mp3"));

        // Now unlink
        fs::remove_file(root.join(&ffn)).unwrap();
        state.files.remove("new.mp3");
        for tag in &tags {
            if let Some(set) = state.by_tags.get_mut(tag) {
                set.remove("new.mp3");
            }
        }
        state.inode_table.remove_file("new.mp3");

        // Verify cleanup
        assert!(!root.join(&ffn).exists());
        assert!(!state.files.contains_key("new.mp3"));
        assert!(!state.by_tags["music"].contains("new.mp3"));
        assert!(!state.by_tags["rock"].contains("new.mp3"));
        let matching =
            state.get_matching_files(&BTreeSet::from(["music".to_string(), "rock".to_string()]));
        assert!(!matching.contains("new.mp3"));
        // heavy.mp3 still there
        assert!(matching.contains("heavy.mp3"));
    }

    #[test]
    fn mkdir_then_rmdir_lifecycle() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        // mkdir: create "jazz" tag dir
        let child_tags = BTreeSet::from(["jazz".to_string()]);
        state.get_dir_for_tags(&child_tags, &root).unwrap();
        state.inode_table.get_or_alloc_dir(&child_tags);

        // Verify mkdir
        assert!(root.join("jazz").is_dir());
        assert!(state.tagdirs.contains_key(&child_tags));
        let avail = state.get_avail_tags(&BTreeSet::new());
        assert!(avail.contains("jazz"));

        // rmdir: remove "jazz" tag dir
        if let Some(dirs) = state.tagdirs.get(&child_tags) {
            for d in dirs.clone() {
                fs::remove_dir(root.join(&d)).unwrap();
            }
        }
        state.remove_tagdir(&child_tags);
        state.inode_table.remove_dir(&child_tags);

        // Verify rmdir
        assert!(!root.join("jazz").exists());
        assert!(!state.tagdirs.contains_key(&child_tags));
        let avail = state.get_avail_tags(&BTreeSet::new());
        assert!(!avail.contains("jazz"));
    }

    #[test]
    fn rename_tag_empty_tag_no_files() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        // Create an empty "jazz" tag dir (no files have this tag)
        let jazz_tags = BTreeSet::from(["jazz".to_string()]);
        state.get_dir_for_tags(&jazz_tags, &root).unwrap();
        // by_tags["jazz"] exists (from get_dir_for_tags) but has no files

        state.rename_tag("jazz", "blues", &root).unwrap();

        // Physical dir renamed
        assert!(!root.join("jazz").exists());
        assert!(root.join("blues").is_dir());

        // State: tagdirs updated
        assert!(!state
            .tagdirs
            .contains_key(&BTreeSet::from(["jazz".to_string()])));
        assert!(state
            .tagdirs
            .contains_key(&BTreeSet::from(["blues".to_string()])));

        // State: by_tags updated
        assert!(!state.by_tags.contains_key("jazz"));
        assert!(state.by_tags.contains_key("blues"));
        assert!(state.by_tags["blues"].is_empty());

        // No files were affected
        assert_eq!(
            state.files["song.mp3"].tags,
            BTreeSet::from(["music".to_string()])
        );
        assert_eq!(
            state.files["heavy.mp3"].tags,
            BTreeSet::from(["music".to_string(), "rock".to_string()])
        );
    }

    #[test]
    fn add_remove_tags_dest_physical_collision() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        // Create a physical file at the destination that isn't tracked by state
        fs::write(root.join("photos/song.mp3"), "collision").unwrap();

        // Try to move song.mp3 from music to photos — should fail with EEXIST
        let to_add = BTreeSet::from(["photos".to_string()]);
        let to_remove = BTreeSet::from(["music".to_string()]);
        let err = state
            .add_remove_tags("song.mp3", &to_add, &to_remove, &root)
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EEXIST));

        // Original file unchanged
        assert!(root.join("music/song.mp3").exists());
        assert_eq!(state.files["song.mp3"].ffn, PathBuf::from("music/song.mp3"));
        assert_eq!(
            state.files["song.mp3"].tags,
            BTreeSet::from(["music".to_string()])
        );
    }

    #[test]
    fn rename_tag_untagged_files_unaffected() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        let old_ffn = state.files["readme.txt"].ffn.clone();
        let old_tags = state.files["readme.txt"].tags.clone();

        state.rename_tag("music", "audio", &root).unwrap();

        // readme.txt (untagged) completely untouched
        assert_eq!(state.files["readme.txt"].ffn, old_ffn);
        assert_eq!(state.files["readme.txt"].tags, old_tags);
        assert!(state.files["readme.txt"].tags.is_empty());
        assert!(root.join("readme.txt").exists());
    }

    // --- Corner case: error/edge paths for add_remove_tags ---

    #[test]
    fn add_remove_tags_nonexistent_file() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        let err = state
            .add_remove_tags(
                "ghost.txt",
                &BTreeSet::from(["music".to_string()]),
                &BTreeSet::new(),
                &root,
            )
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENOENT));
    }

    #[test]
    fn add_remove_tags_add_already_present_tag() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        let old_ffn = state.files["song.mp3"].ffn.clone();
        let old_tags = state.files["song.mp3"].tags.clone();

        // "music" is already on song.mp3
        state
            .add_remove_tags(
                "song.mp3",
                &BTreeSet::from(["music".to_string()]),
                &BTreeSet::new(),
                &root,
            )
            .unwrap();

        // File should be unchanged (new_ffn == old_ffn guard skips rename)
        assert_eq!(state.files["song.mp3"].ffn, old_ffn);
        assert_eq!(state.files["song.mp3"].tags, old_tags);
        assert!(root.join("music/song.mp3").exists());
    }

    #[test]
    fn add_remove_tags_remove_nonexistent_tag() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        let old_ffn = state.files["song.mp3"].ffn.clone();
        let old_tags = state.files["song.mp3"].tags.clone();

        // Remove a tag that song.mp3 doesn't have
        state
            .add_remove_tags(
                "song.mp3",
                &BTreeSet::new(),
                &BTreeSet::from(["nonexistent".to_string()]),
                &root,
            )
            .unwrap();

        // File unchanged
        assert_eq!(state.files["song.mp3"].ffn, old_ffn);
        assert_eq!(state.files["song.mp3"].tags, old_tags);
        assert!(root.join("music/song.mp3").exists());
    }

    #[test]
    fn add_remove_tags_simultaneous_add_and_remove_same_tag() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        // Pass "music" in both add and remove. Insert then remove on BTreeSet → net removed.
        state
            .add_remove_tags(
                "song.mp3",
                &BTreeSet::from(["music".to_string()]),
                &BTreeSet::from(["music".to_string()]),
                &root,
            )
            .unwrap();

        // Net effect: "music" tag removed. File goes to root, tags empty.
        assert!(state.files["song.mp3"].tags.is_empty());
        assert_eq!(state.files["song.mp3"].ffn, PathBuf::from("song.mp3"));
        assert!(root.join("song.mp3").exists());
        assert!(!root.join("music/song.mp3").exists());
    }

    #[test]
    fn add_remove_tags_round_trip_root_file() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        // Tag readme.txt (untagged) with "photos"
        state
            .add_remove_tags(
                "readme.txt",
                &BTreeSet::from(["photos".to_string()]),
                &BTreeSet::new(),
                &root,
            )
            .unwrap();
        assert_eq!(
            state.files["readme.txt"].ffn,
            PathBuf::from("photos/readme.txt")
        );
        assert!(root.join("photos/readme.txt").exists());

        // Remove "photos" → back to root
        state
            .add_remove_tags(
                "readme.txt",
                &BTreeSet::new(),
                &BTreeSet::from(["photos".to_string()]),
                &root,
            )
            .unwrap();

        // ffn should be "readme.txt" (not "./readme.txt")
        assert_eq!(state.files["readme.txt"].ffn, PathBuf::from("readme.txt"));
        assert!(state.files["readme.txt"].tags.is_empty());
        assert!(root.join("readme.txt").exists());
    }

    // --- Multi-step mutation sequences ---

    #[test]
    fn rename_file_then_rename_tag() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        let final_tags = BTreeSet::from(["music".to_string()]);
        state
            .relocate_file("song.mp3", "track.mp3", &final_tags, &root)
            .unwrap();
        state.rename_tag("music", "audio", &root).unwrap();

        assert_eq!(
            state.files["track.mp3"].ffn,
            PathBuf::from("audio/track.mp3")
        );
        assert_eq!(
            state.files["track.mp3"].tags,
            BTreeSet::from(["audio".to_string()])
        );
        assert!(root.join("audio/track.mp3").exists());
        assert!(state.by_tags["audio"].contains("track.mp3"));
        assert!(!state.by_tags.contains_key("music"));
    }

    #[test]
    fn rename_tag_then_add_remove_tags() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        state.rename_tag("music", "audio", &root).unwrap();
        state
            .add_remove_tags(
                "song.mp3",
                &BTreeSet::new(),
                &BTreeSet::from(["audio".to_string()]),
                &root,
            )
            .unwrap();

        // song.mp3 now untagged at root
        assert!(state.files["song.mp3"].tags.is_empty());
        assert_eq!(state.files["song.mp3"].ffn, PathBuf::from("song.mp3"));
        assert!(root.join("song.mp3").exists());
    }

    #[test]
    fn unlink_then_rename_tag() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        // Unlink song.mp3
        let ffn = state.files["song.mp3"].ffn.clone();
        let tags = state.files["song.mp3"].tags.clone();
        fs::remove_file(root.join(&ffn)).unwrap();
        state.files.remove("song.mp3");
        for tag in &tags {
            if let Some(set) = state.by_tags.get_mut(tag) {
                set.remove("song.mp3");
            }
        }
        state.inode_table.remove_file("song.mp3");

        // Now rename "music" → "audio"
        state.rename_tag("music", "audio", &root).unwrap();

        // by_tags["audio"] should have only heavy.mp3
        assert!(state.by_tags.contains_key("audio"));
        assert!(state.by_tags["audio"].contains("heavy.mp3"));
        assert!(!state.by_tags["audio"].contains("song.mp3"));
        assert_eq!(state.by_tags["audio"].len(), 1);
    }

    #[test]
    fn rename_tag_twice_sequential() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        state.rename_tag("rock", "metal", &root).unwrap();
        state.rename_tag("metal", "heavy_tag", &root).unwrap();

        assert_eq!(
            state.files["heavy.mp3"].tags,
            BTreeSet::from(["music".to_string(), "heavy_tag".to_string()])
        );
        assert_eq!(
            state.files["heavy.mp3"].ffn,
            PathBuf::from("music/heavy_tag/heavy.mp3")
        );

        // No stale entries
        assert!(!state.by_tags.contains_key("rock"));
        assert!(!state.by_tags.contains_key("metal"));
        assert!(state.by_tags.contains_key("heavy_tag"));
        assert!(!state
            .tagdirs
            .contains_key(&BTreeSet::from(["rock".to_string()])));
        assert!(!state
            .tagdirs
            .contains_key(&BTreeSet::from(["metal".to_string()])));
        assert!(!state
            .tagdirs
            .contains_key(&BTreeSet::from(["music".to_string(), "rock".to_string()])));
        assert!(!state
            .tagdirs
            .contains_key(&BTreeSet::from(["music".to_string(), "metal".to_string()])));
        assert!(state.tagdirs.contains_key(&BTreeSet::from([
            "music".to_string(),
            "heavy_tag".to_string()
        ])));

        // Physical
        assert!(root.join("music/heavy_tag/heavy.mp3").exists());
        assert!(!root.join("music/rock").exists());
        assert!(!root.join("music/metal").exists());
    }

    #[test]
    fn create_file_then_retag() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        // Create file in "music" dir
        let tags = BTreeSet::from(["music".to_string()]);
        let dir_path = state.get_dir_for_tags(&tags, &root).unwrap();
        let ffn = dir_path.join("new_song.mp3");
        fs::write(root.join(&ffn), "new song data").unwrap();
        state.files.insert(
            "new_song.mp3".to_string(),
            FileEntry {
                ffn,
                tags: tags.clone(),
            },
        );
        for tag in &tags {
            state
                .by_tags
                .entry(tag.clone())
                .or_default()
                .insert("new_song.mp3".to_string());
        }

        // Now retag: move from music to rock
        state
            .add_remove_tags(
                "new_song.mp3",
                &BTreeSet::from(["rock".to_string()]),
                &BTreeSet::from(["music".to_string()]),
                &root,
            )
            .unwrap();

        assert_eq!(
            state.files["new_song.mp3"].tags,
            BTreeSet::from(["rock".to_string()])
        );
        assert!(state.by_tags["rock"].contains("new_song.mp3"));
        assert!(!state.by_tags["music"].contains("new_song.mp3"));
        assert!(root.join("rock/new_song.mp3").exists());
        assert!(!root.join("music/new_song.mp3").exists());
    }

    // --- Inode consistency ---

    #[test]
    fn relocate_file_inode_consistency() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        let ino = state.inode_table.get_or_alloc_file("song.mp3");
        let final_tags = BTreeSet::from(["music".to_string()]);
        state
            .relocate_file("song.mp3", "track.mp3", &final_tags, &root)
            .unwrap();

        // The number survives the rename, keyed by the new basename with
        // the payload updated — stale kernel references keep resolving.
        assert_eq!(
            *state.inode_table.file_to_inode.get("track.mp3").unwrap(),
            ino
        );
        match state.inode_table.get(ino) {
            Some(InodeEntry::File(bn)) => assert_eq!(bn, "track.mp3"),
            other => panic!("Expected File(\"track.mp3\"), got {:?}", other),
        }
        assert!(!state.inode_table.file_to_inode.contains_key("song.mp3"));

        // Re-allocating the old name gives a fresh, different inode:
        // numbers are never reused.
        let fresh_ino = state.inode_table.get_or_alloc_file("song.mp3");
        assert_ne!(fresh_ino, ino);
    }

    #[test]
    fn relocate_file_unallocated_source_allocates_nothing() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        // song.mp3 was never looked up: no inode exists for it.
        let next = state.inode_table.next_inode;
        let final_tags = BTreeSet::from(["music".to_string()]);
        state
            .relocate_file("song.mp3", "track.mp3", &final_tags, &root)
            .unwrap();

        assert_eq!(state.inode_table.next_inode, next);
        assert!(!state.inode_table.file_to_inode.contains_key("track.mp3"));
        // The rename itself happened.
        assert!(state.files.contains_key("track.mp3"));
        assert!(!state.files.contains_key("song.mp3"));
    }

    #[test]
    fn rename_tag_preserves_dir_inode() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        // Simulates the kernel resolving /music/rock before the rename.
        let music_rock = BTreeSet::from(["music".to_string(), "rock".to_string()]);
        let ino = state.inode_table.get_or_alloc_dir(&music_rock);

        state.rename_tag("rock", "alternative", &root).unwrap();

        // The number moved to the new tag set, payload updated.
        let music_alt = BTreeSet::from(["music".to_string(), "alternative".to_string()]);
        assert_eq!(state.inode_table.dir_to_inode.get(&music_alt), Some(&ino));
        match state.inode_table.get(ino) {
            Some(InodeEntry::Dir(t)) => assert_eq!(t, &music_alt),
            other => panic!("Expected Dir({{music,alternative}}), got {:?}", other),
        }
        assert!(!state.inode_table.dir_to_inode.contains_key(&music_rock));
    }

    #[test]
    fn rename_tag_rekeys_orphan_dir_inode() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        // A root lookup of "rock" — a tag that exists only under music/ —
        // allocates {rock} even though it is not a tagdirs key.
        let rock = BTreeSet::from(["rock".to_string()]);
        assert!(!state.tagdirs.contains_key(&rock));
        let ino = state.inode_table.get_or_alloc_dir(&rock);

        state.rename_tag("rock", "pop", &root).unwrap();

        // The orphan follows the tag: {pop} keeps the number.
        let pop = BTreeSet::from(["pop".to_string()]);
        assert_eq!(state.inode_table.dir_to_inode.get(&pop), Some(&ino));
        match state.inode_table.get(ino) {
            Some(InodeEntry::Dir(t)) => assert_eq!(t, &pop),
            other => panic!("Expected Dir({{pop}}), got {:?}", other),
        }
    }

    #[test]
    fn rename_onto_old_tag_name_does_not_reuse_orphan_number() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let mut state = make_physical_state(&root);

        // The scenario from ADR 0001: an orphan {rock} number must never be
        // handed to a later, different rock tag.
        let rock = BTreeSet::from(["rock".to_string()]);
        let orphan_ino = state.inode_table.get_or_alloc_dir(&rock);
        let music_rock = BTreeSet::from(["music".to_string(), "rock".to_string()]);
        let music_ino = state.inode_table.get_or_alloc_dir(&music_rock);
        let photos = BTreeSet::from(["photos".to_string()]);
        let photos_ino = state.inode_table.get_or_alloc_dir(&photos);

        state.rename_tag("rock", "pop", &root).unwrap();
        state.rename_tag("photos", "rock", &root).unwrap();

        // The new {rock} carries photos' old number, not the orphan's.
        assert_eq!(state.inode_table.dir_to_inode.get(&rock), Some(&photos_ino));
        // The orphan's number now belongs to {pop}, and {music,rock} to
        // {music,pop}.
        let pop = BTreeSet::from(["pop".to_string()]);
        assert_eq!(state.inode_table.dir_to_inode.get(&pop), Some(&orphan_ino));
        let music_pop = BTreeSet::from(["music".to_string(), "pop".to_string()]);
        assert_eq!(
            state.inode_table.dir_to_inode.get(&music_pop),
            Some(&music_ino)
        );

        // No two inode numbers share a payload.
        let payloads: Vec<&InodeEntry> = state.inode_table.inodes.values().collect();
        for (i, a) in payloads.iter().enumerate() {
            for b in &payloads[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rename_then_getattr_old_inode_succeeds() {
        let dir = tempdir().unwrap();
        let tagfs = make_test_tagfs(dir.path());

        // The kernel resolves the path before renaming, so the file has an
        // inode by the time rename arrives.
        let ino = file_ino(&tagfs, "song.mp3");
        let music_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["music".to_string()]));

        tagfs
            .rename(
                req(),
                music_ino,
                OsStr::new("song.mp3"),
                music_ino,
                OsStr::new("track.mp3"),
            )
            .await
            .unwrap();

        // GETATTR on the old number resolves to the renamed file.
        tagfs.getattr(req(), ino, None, 0).await.unwrap();

        let state = tagfs.state.read().unwrap();
        match state.inode_table.get(ino) {
            Some(InodeEntry::File(bn)) => assert_eq!(bn, "track.mp3"),
            other => panic!("Expected File(\"track.mp3\"), got {:?}", other),
        }
    }

    // --- POSIX overwrite-on-rename ---
    //
    // `rename(2)` replaces an existing regular-file destination; the
    // kernel forwards `mv a b` with b present as one RENAME request and
    // expects the filesystem to do the replace. The destination is judged
    // by denotation, the same rule lookup uses: a file visible there is
    // replaced, and the survivor takes the destination's tags (a retag).
    // The displaced file dies - state, tag membership, physical file,
    // inode number (ADR 0001's overwrite shape).

    /// Cross-directory replace: the survivor's final path is the
    /// displaced file's, so one rename(2) does it atomically. The
    /// survivor's inode number moves to the destination basename; the
    /// displaced inode dies, answering ENOENT like any unlinked file.
    #[tokio::test(flavor = "multi_thread")]
    async fn rename_onto_visible_file_replaces_it() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        // The kernel resolves both endpoints before the rename arrives.
        let song_ino = file_ino(&tagfs, "song.mp3");
        let displaced_ino = file_ino(&tagfs, "pic.jpg");
        let music_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["music".to_string()]));
        let photos_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["photos".to_string()]));

        tagfs
            .rename(
                req(),
                music_ino,
                OsStr::new("song.mp3"),
                photos_ino,
                OsStr::new("pic.jpg"),
            )
            .await
            .unwrap();

        // The displaced file was replaced in place: the destination's ffn
        // now holds the survivor's content.
        assert!(!root.join("music/song.mp3").exists());
        assert_eq!(
            fs::read_to_string(root.join("photos/pic.jpg")).unwrap(),
            "song data"
        );

        // Inode numbers: the survivor's moved to the destination name,
        // the displaced file's is gone (ENOENT, as after unlink).
        tagfs.getattr(req(), song_ino, None, 0).await.unwrap();
        assert!(tagfs.getattr(req(), displaced_ino, None, 0).await.is_err());

        // The survivor carries the destination's name, tags, and file;
        // the inode table agrees.
        let state = tagfs.state.read().unwrap();
        assert!(!state.files.contains_key("song.mp3"));
        let pic = &state.files["pic.jpg"];
        assert_eq!(pic.tags, BTreeSet::from(["photos".to_string()]));
        assert_eq!(pic.ffn, PathBuf::from("photos/pic.jpg"));
        assert!(state.by_tags["photos"].contains("pic.jpg"));
        assert!(!state.by_tags["music"].contains("song.mp3"));
        match state.inode_table.get(song_ino) {
            Some(InodeEntry::File(bn)) => assert_eq!(bn, "pic.jpg"),
            other => panic!("Expected File(\"pic.jpg\"), got {:?}", other),
        }
    }

    /// The atomic-save case: temp file and target in the same tag dir.
    /// The replace is one rename(2) onto the target's own path.
    #[tokio::test(flavor = "multi_thread")]
    async fn rename_onto_same_dir_file_replaces_it() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let music_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["music".to_string()]));
        tagfs
            .create(req(), music_ino, OsStr::new("other.mp3"), 0o644, 0)
            .await
            .unwrap();
        let displaced_ino = file_ino(&tagfs, "other.mp3");
        let song_ino = file_ino(&tagfs, "song.mp3");

        tagfs
            .rename(
                req(),
                music_ino,
                OsStr::new("song.mp3"),
                music_ino,
                OsStr::new("other.mp3"),
            )
            .await
            .unwrap();

        assert_eq!(
            fs::read_to_string(root.join("music/other.mp3")).unwrap(),
            "song data"
        );

        tagfs.getattr(req(), song_ino, None, 0).await.unwrap();
        assert!(tagfs.getattr(req(), displaced_ino, None, 0).await.is_err());

        let state = tagfs.state.read().unwrap();
        assert!(!state.files.contains_key("song.mp3"));
        assert_eq!(
            state.files["other.mp3"].tags,
            BTreeSet::from(["music".to_string()])
        );
    }

    /// Non-atomic placement: the survivor's final directory differs from
    /// the displaced file's, so the replace lands the survivor at the
    /// displaced file's path first and state commits before a second
    /// rename moves it to its final home - a crash anywhere leaves one
    /// file, never a loss of both. The retag still lands the survivor on
    /// the destination's tag set.
    #[tokio::test(flavor = "multi_thread")]
    async fn rename_onto_file_in_other_dir_replaces_then_moves() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let music_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["music".to_string()]));
        let rock_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["rock".to_string()]));
        let song_ino = file_ino(&tagfs, "song.mp3");
        let displaced_ino = file_ino(&tagfs, "heavy.mp3");

        tagfs
            .rename(
                req(),
                music_ino,
                OsStr::new("song.mp3"),
                rock_ino,
                OsStr::new("heavy.mp3"),
            )
            .await
            .unwrap();

        // The displaced file is gone from its old physical home; the
        // survivor sits in the destination tag set's directory.
        assert!(!root.join("music/rock/heavy.mp3").exists());
        assert_eq!(
            fs::read_to_string(root.join("rock/heavy.mp3")).unwrap(),
            "song data"
        );

        tagfs.getattr(req(), song_ino, None, 0).await.unwrap();
        assert!(tagfs.getattr(req(), displaced_ino, None, 0).await.is_err());

        let state = tagfs.state.read().unwrap();
        assert!(!state.files.contains_key("song.mp3"));
        let heavy = &state.files["heavy.mp3"];
        assert_eq!(heavy.tags, BTreeSet::from(["rock".to_string()]));
        assert_eq!(heavy.ffn, PathBuf::from("rock/heavy.mp3"));
        assert!(state.by_tags["rock"].contains("heavy.mp3"));
        assert!(!state.by_tags["music"].contains("song.mp3"));
        assert!(!state.by_tags["music"].contains("heavy.mp3"));
        match state.inode_table.get(song_ino) {
            Some(InodeEntry::File(bn)) => assert_eq!(bn, "heavy.mp3"),
            other => panic!("Expected File(\"heavy.mp3\"), got {:?}", other),
        }
    }

    /// A plain rename whose destination basename is free, but whose final
    /// home holds a physical file state does not know under that name,
    /// must refuse with EEXIST before the first physical step. The shape
    /// comes from a scanner-suffixed duplicate: the duplicate keeps its
    /// suffixed basename while its ffn stays put, so a physical file sits
    /// at the rename target. The plain path used to commit the basename
    /// rename first and then let the retag fail, leaving the file renamed
    /// but not moved.
    #[tokio::test(flavor = "multi_thread")]
    async fn plain_rename_to_occupied_final_home_is_eexist() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let music_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["music".to_string()]));
        let photos_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["photos".to_string()]));

        // Simulate the scanner's suffixing: the file at photos/new.mp3
        // carries the basename new.__1.mp3 in state, while its physical
        // path is the rename target.
        fs::write(root.join("photos/new.mp3"), "duplicate").unwrap();
        {
            let mut state = tagfs.state.write().unwrap();
            state.files.insert(
                "new.__1.mp3".to_string(),
                FileEntry {
                    ffn: PathBuf::from("photos/new.mp3"),
                    tags: BTreeSet::from(["photos".to_string()]),
                },
            );
            state
                .by_tags
                .entry("photos".to_string())
                .or_default()
                .insert("new.__1.mp3".to_string());
        }

        let err = tagfs
            .rename(
                req(),
                music_ino,
                OsStr::new("song.mp3"),
                photos_ino,
                OsStr::new("new.mp3"),
            )
            .await
            .unwrap_err();
        assert_eq!(err, Errno::from(libc::EEXIST));

        // The refused rename leaves the source file alone: disk and state.
        assert_eq!(
            fs::read_to_string(root.join("music/song.mp3")).unwrap(),
            "song data"
        );
        assert!(!root.join("music/new.mp3").exists());
        let state = tagfs.state.read().unwrap();
        assert_eq!(state.files["song.mp3"].ffn, PathBuf::from("music/song.mp3"));
        assert!(!state.files.contains_key("new.mp3"));
        // The untracked file at the final home is untouched.
        assert_eq!(
            fs::read_to_string(root.join("photos/new.mp3")).unwrap(),
            "duplicate"
        );
    }

    /// A same-name rename under a different parent is a pure retag: the
    /// file moves to the destination tag set's directory and keeps its
    /// basename, its inode number, and the memberships outside the two
    /// tag sets.
    #[tokio::test(flavor = "multi_thread")]
    async fn rename_same_name_cross_dir_retags() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let music_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["music".to_string()]));
        let photos_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["photos".to_string()]));
        let ino = file_ino(&tagfs, "song.mp3");

        tagfs
            .rename(
                req(),
                music_ino,
                OsStr::new("song.mp3"),
                photos_ino,
                OsStr::new("song.mp3"),
            )
            .await
            .unwrap();

        // The file landed in the destination tag set's directory.
        assert!(root.join("photos/song.mp3").exists());
        assert!(!root.join("music/song.mp3").exists());

        let state = tagfs.state.read().unwrap();
        let song = &state.files["song.mp3"];
        assert_eq!(song.tags, BTreeSet::from(["photos".to_string()]));
        assert_eq!(song.ffn, PathBuf::from("photos/song.mp3"));
        assert!(state.by_tags["photos"].contains("song.mp3"));
        assert!(!state.by_tags["music"].contains("song.mp3"));
        // The inode number survived the move.
        match state.inode_table.get(ino) {
            Some(InodeEntry::File(bn)) => assert_eq!(bn, "song.mp3"),
            other => panic!("Expected File(\"song.mp3\"), got {:?}", other),
        }
    }

    /// A plain rename that leaves the tag set unchanged keeps the file in
    /// its current directory. `rock/` and `rock/rock/` are both the tag set
    /// `{rock}`, and `get_dir_for_tags` returns the first registered
    /// directory for a set - so a file physically in `rock/rock/` must not be
    /// pulled to `rock/` by an in-place rename that does not change its tags.
    #[tokio::test(flavor = "multi_thread")]
    async fn plain_rename_with_unchanged_tags_keeps_the_directory() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        // Repeated-component layout: rock/ and rock/rock/ carry the same tag
        // set {rock}; the file lives physically in rock/rock/.
        fs::create_dir_all(root.join("rock/rock")).unwrap();
        fs::write(root.join("rock/rock/x.mp3"), "x data").unwrap();
        let scan = crate::scanner::scan_tree(&root, false).unwrap();
        let tagfs = TagFs::new(root.clone(), scan);

        let rock_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["rock".to_string()]));

        tagfs
            .rename(
                req(),
                rock_ino,
                OsStr::new("x.mp3"),
                rock_ino,
                OsStr::new("y.mp3"),
            )
            .await
            .unwrap();

        // The tag set is unchanged, so the file keeps its directory.
        assert!(root.join("rock/rock/y.mp3").exists());
        assert!(!root.join("rock/y.mp3").exists());
        assert!(!root.join("rock/rock/x.mp3").exists());
        let state = tagfs.state.read().unwrap();
        assert_eq!(state.files["y.mp3"].ffn, PathBuf::from("rock/rock/y.mp3"));
        assert_eq!(
            state.files["y.mp3"].tags,
            BTreeSet::from(["rock".to_string()])
        );
    }

    /// A physical file at the survivor's final path that state does not
    /// know about would be clobbered by the move; the rename refuses
    /// with EEXIST instead, and nothing is moved or removed.
    #[tokio::test(flavor = "multi_thread")]
    async fn rename_onto_untracked_physical_collision_is_eexist() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let music_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["music".to_string()]));
        let rock_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["rock".to_string()]));

        // An external file at the survivor's final path, unknown to state.
        fs::create_dir_all(root.join("rock")).unwrap();
        fs::write(root.join("rock/heavy.mp3"), "stranger").unwrap();

        let err = tagfs
            .rename(
                req(),
                music_ino,
                OsStr::new("song.mp3"),
                rock_ino,
                OsStr::new("heavy.mp3"),
            )
            .await
            .unwrap_err();
        assert_eq!(err, Errno::from(libc::EEXIST));

        // Nothing moved: source and displaced file are both intact.
        assert_eq!(
            fs::read_to_string(root.join("music/song.mp3")).unwrap(),
            "song data"
        );
        assert_eq!(
            fs::read_to_string(root.join("music/rock/heavy.mp3")).unwrap(),
            "heavy data"
        );
        assert_eq!(
            fs::read_to_string(root.join("rock/heavy.mp3")).unwrap(),
            "stranger"
        );
        let state = tagfs.state.read().unwrap();
        assert!(state.files.contains_key("song.mp3"));
        assert_eq!(
            state.files["heavy.mp3"].ffn,
            PathBuf::from("music/rock/heavy.mp3")
        );
    }

    /// The destination basename exists globally but is not visible under
    /// the destination parent (the root never shows files): the rename
    /// refuses with EEXIST - the same rule `create` applies to the global
    /// basename namespace - rather than silently destroying a file the
    /// caller cannot see. A no-clobber guard in the caller cannot help:
    /// `stat` on the name answers ENOENT, so the guard passes.
    #[tokio::test(flavor = "multi_thread")]
    async fn rename_onto_invisible_basename_is_eexist() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let music_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["music".to_string()]));

        let err = tagfs
            .rename(
                req(),
                music_ino,
                OsStr::new("song.mp3"),
                ROOT_INODE,
                OsStr::new("pic.jpg"),
            )
            .await
            .unwrap_err();
        assert_eq!(err, Errno::from(libc::EEXIST));

        // Both files are untouched.
        assert_eq!(
            fs::read_to_string(root.join("music/song.mp3")).unwrap(),
            "song data"
        );
        assert_eq!(
            fs::read_to_string(root.join("photos/pic.jpg")).unwrap(),
            "pic data"
        );
        let state = tagfs.state.read().unwrap();
        assert!(state.files.contains_key("song.mp3"));
        assert!(state.files.contains_key("pic.jpg"));
    }

    /// The destination name denotes a tag dir (the root lists "rock":
    /// heavy.mp3 carries it). Renaming a file onto a directory is EISDIR,
    /// as everywhere else; letting the rename through would hand the name
    /// to a file and shadow the tag dir in every listing.
    #[tokio::test(flavor = "multi_thread")]
    async fn rename_onto_tag_dir_is_eisdir() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let music_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["music".to_string()]));

        let err = tagfs
            .rename(
                req(),
                music_ino,
                OsStr::new("song.mp3"),
                ROOT_INODE,
                OsStr::new("rock"),
            )
            .await
            .unwrap_err();
        assert_eq!(err, Errno::from(libc::EISDIR));

        // The tag dir and the file are both untouched.
        assert!(root.join("music/rock").is_dir());
        let state = tagfs.state.read().unwrap();
        assert!(state.files.contains_key("song.mp3"));
        assert!(!state.files.contains_key("rock"));
        assert!(state
            .tagdirs
            .contains_key(&BTreeSet::from(["music".to_string(), "rock".to_string()])));
    }

    // --- rename2: RENAME_NOREPLACE ---
    //
    // The kernel sends FUSE_RENAME2 for renameat2(2) with flags once the
    // daemon answers rename2 (fuse3 negotiates minor 31; on ENOSYS the
    // kernel falls back to EINVAL and stops asking). RENAME_NOREPLACE is
    // the atomic no-clobber primitive callers build policy on: the
    // destination is never replaced, and the check races nothing because
    // the whole rename runs under the state write lock.

    #[tokio::test(flavor = "multi_thread")]
    async fn rename2_noreplace_onto_existing_file_is_eexist() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let music_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["music".to_string()]));
        let photos_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["photos".to_string()]));

        let err = tagfs
            .rename2(
                req(),
                music_ino,
                OsStr::new("song.mp3"),
                photos_ino,
                OsStr::new("pic.jpg"),
                libc::RENAME_NOREPLACE,
            )
            .await
            .unwrap_err();
        assert_eq!(err, Errno::from(libc::EEXIST));

        // Neither file moved.
        assert_eq!(
            fs::read_to_string(root.join("music/song.mp3")).unwrap(),
            "song data"
        );
        assert_eq!(
            fs::read_to_string(root.join("photos/pic.jpg")).unwrap(),
            "pic data"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rename2_noreplace_to_free_name_renames() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let music_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["music".to_string()]));
        let song_ino = file_ino(&tagfs, "song.mp3");

        tagfs
            .rename2(
                req(),
                music_ino,
                OsStr::new("song.mp3"),
                music_ino,
                OsStr::new("track.mp3"),
                libc::RENAME_NOREPLACE,
            )
            .await
            .unwrap();

        assert!(!root.join("music/song.mp3").exists());
        assert_eq!(
            fs::read_to_string(root.join("music/track.mp3")).unwrap(),
            "song data"
        );
        tagfs.getattr(req(), song_ino, None, 0).await.unwrap();

        let state = tagfs.state.read().unwrap();
        assert!(!state.files.contains_key("song.mp3"));
        assert_eq!(
            state.files["track.mp3"].tags,
            BTreeSet::from(["music".to_string()])
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rename2_rejects_unsupported_flags() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let music_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["music".to_string()]));

        // RENAME_EXCHANGE (swap two names) and RENAME_WHITEOUT
        // (overlayfs) have no meaning here; any combination beyond bare
        // RENAME_NOREPLACE is EINVAL.
        for flags in [
            libc::RENAME_EXCHANGE,
            libc::RENAME_WHITEOUT,
            libc::RENAME_NOREPLACE | libc::RENAME_WHITEOUT,
        ] {
            let err = tagfs
                .rename2(
                    req(),
                    music_ino,
                    OsStr::new("song.mp3"),
                    music_ino,
                    OsStr::new("track.mp3"),
                    flags,
                )
                .await
                .unwrap_err();
            assert_eq!(err, Errno::from(libc::EINVAL), "flags {flags:#x}");
        }

        // Nothing moved.
        assert!(root.join("music/song.mp3").exists());
        assert!(!root.join("music/track.mp3").exists());
    }

    /// A flagless rename2 is a plain rename. The Linux kernel never sends
    /// it (a rename without flags arrives as FUSE_RENAME), but answering
    /// it as a replace keeps the contract total if a kernel ever routes
    /// it here.
    #[tokio::test(flavor = "multi_thread")]
    async fn rename2_zero_flags_renames_like_plain() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let music_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["music".to_string()]));
        let photos_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["photos".to_string()]));

        // Free name: renames.
        tagfs
            .rename2(
                req(),
                music_ino,
                OsStr::new("song.mp3"),
                music_ino,
                OsStr::new("track.mp3"),
                0,
            )
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(root.join("music/track.mp3")).unwrap(),
            "song data"
        );

        // Taken name: replaces, like the plain rename path.
        tagfs
            .rename2(
                req(),
                music_ino,
                OsStr::new("track.mp3"),
                photos_ino,
                OsStr::new("pic.jpg"),
                0,
            )
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(root.join("photos/pic.jpg")).unwrap(),
            "song data"
        );
        assert!(!root.join("music/track.mp3").exists());
    }

    /// An overwrite rename must not drop memberships a plain rename
    /// keeps: the survivor's final tag set is the same difference the
    /// plain path applies, so tags outside the source and destination
    /// directories survive and the survivor lands in the directory of
    /// the resulting tag set.
    #[tokio::test(flavor = "multi_thread")]
    async fn rename_onto_multi_tag_survivor_keeps_extra_memberships() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let music_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["music".to_string()]));
        let photos_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["photos".to_string()]));

        let survivor_ino = file_ino(&tagfs, "heavy.mp3");
        let displaced_ino = file_ino(&tagfs, "pic.jpg");

        // heavy.mp3 carries {music, rock}; the destination's tag set is
        // {photos}, so the survivor's final set is {rock, photos}.
        tagfs
            .rename(
                req(),
                music_ino,
                OsStr::new("heavy.mp3"),
                photos_ino,
                OsStr::new("pic.jpg"),
            )
            .await
            .unwrap();

        assert!(!root.join("music/rock/heavy.mp3").exists());
        assert!(!root.join("photos/pic.jpg").exists());
        assert_eq!(
            fs::read_to_string(root.join("photos/rock/pic.jpg")).unwrap(),
            "heavy data"
        );

        // Inode numbers: the survivor's moved to the destination name,
        // the displaced file's is gone.
        tagfs.getattr(req(), survivor_ino, None, 0).await.unwrap();
        assert!(tagfs.getattr(req(), displaced_ino, None, 0).await.is_err());

        let state = tagfs.state.read().unwrap();
        let pic = &state.files["pic.jpg"];
        assert_eq!(
            pic.tags,
            BTreeSet::from(["rock".to_string(), "photos".to_string()])
        );
        assert_eq!(pic.ffn, PathBuf::from("photos/rock/pic.jpg"));
        assert!(state.by_tags["rock"].contains("pic.jpg"));
        assert!(state.by_tags["photos"].contains("pic.jpg"));
        assert!(!state.by_tags["music"].contains("pic.jpg"));
        match state.inode_table.get(survivor_ino) {
            Some(InodeEntry::File(bn)) => assert_eq!(bn, "pic.jpg"),
            other => panic!("Expected File(\"pic.jpg\"), got {:?}", other),
        }
    }

    /// A physical failure during the replace must leave state and disk
    /// untouched: the atomic replace is the first physical step, so an
    /// unwritable displaced directory fails the rename before anything
    /// moves. Skipped as root: root bypasses the permission bits.
    #[tokio::test(flavor = "multi_thread")]
    async fn rename_onto_replace_failure_leaves_state_and_disk_untouched() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let music_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["music".to_string()]));

        // The displaced file lives in a read-only directory: replacing
        // it needs write permission there.
        fs::set_permissions(root.join("music/rock"), fs::Permissions::from_mode(0o555)).unwrap();

        let err = tagfs
            .rename(
                req(),
                music_ino,
                OsStr::new("song.mp3"),
                music_ino,
                OsStr::new("heavy.mp3"),
            )
            .await
            .unwrap_err();
        assert_eq!(err, Errno::from(libc::EACCES));

        fs::set_permissions(root.join("music/rock"), fs::Permissions::from_mode(0o755)).unwrap();

        // Nothing moved: the survivor is still where it was, the
        // displaced file is intact, and no copy appeared at the final
        // path.
        assert_eq!(
            fs::read_to_string(root.join("music/song.mp3")).unwrap(),
            "song data"
        );
        assert_eq!(
            fs::read_to_string(root.join("music/rock/heavy.mp3")).unwrap(),
            "heavy data"
        );
        assert!(!root.join("music/heavy.mp3").exists());
        let state = tagfs.state.read().unwrap();
        assert_eq!(state.files["song.mp3"].ffn, PathBuf::from("music/song.mp3"));
        assert_eq!(
            state.files["heavy.mp3"].ffn,
            PathBuf::from("music/rock/heavy.mp3")
        );
    }

    /// A scanner-suffixed duplicate keeps its physical name: state says
    /// `song.__1.mp3` but the file sits at `music/song.mp3`. Renaming
    /// it onto the name `song.mp3` must not EEXIST on the survivor's
    /// own path - the atomic replace moves the survivor away first,
    /// freeing the path.
    #[tokio::test(flavor = "multi_thread")]
    async fn rename_onto_scanner_suffixed_file_can_take_its_own_ffn() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let music_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["music".to_string()]));

        let survivor_ino = file_ino(&tagfs, "song.mp3");

        // Simulate the scanner's suffixing: the file at music/song.mp3
        // carries the basename song.__1.mp3 while its ffn stays put.
        {
            let mut state = tagfs.state.write().unwrap();
            let entry = state.files.remove("song.mp3").unwrap();
            state.files.insert("song.__1.mp3".to_string(), entry);
            let music = state.by_tags.get_mut("music").unwrap();
            music.remove("song.mp3");
            music.insert("song.__1.mp3".to_string());
            state.inode_table.rename_file("song.mp3", "song.__1.mp3");
        }

        // The displaced file: basename song.mp3 at a different ffn,
        // still visible under music - like the first copy the scanner
        // found and kept the name for.
        fs::rename(
            root.join("music/rock/heavy.mp3"),
            root.join("music/rock/song.mp3"),
        )
        .unwrap();
        {
            let mut state = tagfs.state.write().unwrap();
            let mut entry = state.files.remove("heavy.mp3").unwrap();
            entry.ffn = PathBuf::from("music/rock/song.mp3");
            state.files.insert("song.mp3".to_string(), entry);
            for tag in ["music", "rock"] {
                let set = state.by_tags.get_mut(tag).unwrap();
                set.remove("heavy.mp3");
                set.insert("song.mp3".to_string());
            }
            state.inode_table.rename_file("heavy.mp3", "song.mp3");
        }
        let displaced_ino = file_ino(&tagfs, "song.mp3");

        tagfs
            .rename(
                req(),
                music_ino,
                OsStr::new("song.__1.mp3"),
                music_ino,
                OsStr::new("song.mp3"),
            )
            .await
            .unwrap();

        // The survivor took the name and its own former ffn.
        assert_eq!(
            fs::read_to_string(root.join("music/song.mp3")).unwrap(),
            "song data"
        );
        assert!(!root.join("music/rock/song.mp3").exists());

        tagfs.getattr(req(), survivor_ino, None, 0).await.unwrap();
        assert!(tagfs.getattr(req(), displaced_ino, None, 0).await.is_err());

        let state = tagfs.state.read().unwrap();
        let song = &state.files["song.mp3"];
        assert_eq!(song.tags, BTreeSet::from(["music".to_string()]));
        assert_eq!(song.ffn, PathBuf::from("music/song.mp3"));
        assert!(!state.files.contains_key("song.__1.mp3"));
        assert!(state.by_tags["music"].contains("song.mp3"));
        assert!(!state.by_tags["rock"].contains("song.mp3"));
        match state.inode_table.get(survivor_ino) {
            Some(InodeEntry::File(bn)) => assert_eq!(bn, "song.mp3"),
            other => panic!("Expected File(\"song.mp3\"), got {:?}", other),
        }
    }

    // --- File/tag basename collisions ---
    //
    // A file's basename and a tag can share one name: the scanner allows a
    // file named like a tag, and `touch` can create one wherever the name
    // is not visible. What `(parent, name)` denotes must then agree across
    // lookup, readdir and rename, and lookup is the reference: a file
    // visible in the parent wins the name over a same-named tag dir, and
    // the root never shows files. A rename decides from that, not from the
    // global maps - otherwise `mv` of a tag can silently hit an unrelated
    // file that happens to carry the same basename.

    /// `mv /mnt/music /mnt/audio` with a file `photos/music` present must
    /// rename the tag: the kernel resolved the root's "music" through
    /// lookup to the tag dir, and the file is a different object the user
    /// did not address.
    #[tokio::test(flavor = "multi_thread")]
    async fn tag_rename_ignores_same_named_file() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        // "music" is not visible under photos, so the kernel lets the file
        // through; it collides with the tag name only in the global maps.
        let photos_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["photos".to_string()]));
        tagfs
            .create(req(), photos_ino, OsStr::new("music"), 0o644, 0)
            .await
            .unwrap();

        tagfs
            .rename(
                req(),
                ROOT_INODE,
                OsStr::new("music"),
                ROOT_INODE,
                OsStr::new("audio"),
            )
            .await
            .unwrap();

        {
            let state = tagfs.state.read().unwrap();
            // The tag moved, everywhere.
            assert!(state.by_tags.contains_key("audio"));
            assert!(!state.by_tags.contains_key("music"));
            assert_eq!(
                state.files["song.mp3"].tags,
                BTreeSet::from(["audio".to_string()])
            );
            assert_eq!(
                state.files["heavy.mp3"].tags,
                BTreeSet::from(["audio".to_string(), "rock".to_string()])
            );

            // The same-named file is untouched.
            assert_eq!(
                state.files["music"].tags,
                BTreeSet::from(["photos".to_string()])
            );
            assert_eq!(state.files["music"].ffn, PathBuf::from("photos/music"));
        }
        assert!(root.join("audio").is_dir());
        assert!(!root.join("music").exists());
        assert!(root.join("photos/music").is_file());

        // The root listing reflects the rename.
        let names: BTreeSet<String> = readdir_entries(&tagfs, ROOT_INODE)
            .await
            .iter()
            .map(|e| e.name.to_string_lossy().to_string())
            .collect();
        assert!(names.contains("audio"));
        assert!(!names.contains("music"));
    }

    /// The file side of the same collision: with `photos/music` present, a
    /// rename of the file - the kernel resolved photos' "music" to it -
    /// moves the file and leaves the same-named tag alone.
    #[tokio::test(flavor = "multi_thread")]
    async fn file_rename_ignores_same_named_tag() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let photos_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["photos".to_string()]));
        tagfs
            .create(req(), photos_ino, OsStr::new("music"), 0o644, 0)
            .await
            .unwrap();

        tagfs
            .rename(
                req(),
                photos_ino,
                OsStr::new("music"),
                photos_ino,
                OsStr::new("tune"),
            )
            .await
            .unwrap();

        let state = tagfs.state.read().unwrap();
        assert!(state.files.contains_key("tune"));
        assert!(!state.files.contains_key("music"));
        assert_eq!(
            state.files["tune"].tags,
            BTreeSet::from(["photos".to_string()])
        );
        assert_eq!(state.files["tune"].ffn, PathBuf::from("photos/tune"));
        // The tag of the same name is untouched.
        assert!(state.by_tags.contains_key("music"));
        assert!(!state.by_tags.contains_key("tune"));
        assert!(root.join("photos/tune").is_file());
        assert!(root.join("music").is_dir());
    }

    /// readdir, lookup and rename must denote the same object when a file
    /// and a tag dir are both visible under one parent. A file carrying
    /// {music, rock} is visible under /music, where "rock" is also an
    /// available tag: lookup denotes the file, so the listing must show
    /// the file - not the tag dir - and a rename of the name must move
    /// the file, while the tag dir stays reachable through the root.
    #[tokio::test(flavor = "multi_thread")]
    async fn file_wins_name_clash_under_tag_dir() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let photos_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["photos".to_string()]));
        let music_rock_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["music".to_string(), "rock".to_string()]));

        // "rock" is not an available tag under photos, so the kernel lets
        // the file through; retagging it into {music, rock} makes it
        // visible under /music, where the tag dir {music, rock} lives too.
        tagfs
            .create(req(), photos_ino, OsStr::new("rock"), 0o644, 0)
            .await
            .unwrap();
        tagfs
            .rename(
                req(),
                photos_ino,
                OsStr::new("rock"),
                music_rock_ino,
                OsStr::new("rock"),
            )
            .await
            .unwrap();
        assert_eq!(
            tagfs.state.read().unwrap().files["rock"].tags,
            BTreeSet::from(["music".to_string(), "rock".to_string()])
        );

        let music_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["music".to_string()]));

        // The listing denotes the file...
        let entries = readdir_entries(&tagfs, music_ino).await;
        let rock = entries
            .iter()
            .find(|e| e.name == "rock")
            .expect("rock not listed");
        assert_eq!(
            rock.kind,
            FileType::RegularFile,
            "readdir shows a directory where lookup shows a file"
        );
        // ...and so does lookup: the same inode.
        let reply = tagfs
            .lookup(req(), music_ino, OsStr::new("rock"))
            .await
            .unwrap();
        assert_eq!(reply.attr.ino, rock.inode);

        // And the rename moves the file; the tag survives under its other
        // view.
        tagfs
            .rename(
                req(),
                music_ino,
                OsStr::new("rock"),
                music_ino,
                OsStr::new("stony"),
            )
            .await
            .unwrap();
        {
            let state = tagfs.state.read().unwrap();
            assert!(state.files.contains_key("stony"));
            assert!(!state.files.contains_key("rock"));
            assert!(state.by_tags["rock"].contains("heavy.mp3"));
        }
        assert!(root.join("music/rock/stony").is_file());

        let names: BTreeSet<String> = readdir_entries(&tagfs, ROOT_INODE)
            .await
            .iter()
            .map(|e| e.name.to_string_lossy().to_string())
            .collect();
        assert!(names.contains("rock"), "the tag dir vanished from the root");
    }

    /// Special dirs denote files only: a rename of a tag name from `_all`
    /// does not denote the tag dir, so it is ENOENT and the tag is
    /// untouched. The kernel never lists tag names under `_all`, so only a
    /// raw client can reach this, but the handler must not rename what the
    /// parent does not denote.
    #[tokio::test(flavor = "multi_thread")]
    async fn tag_rename_from_special_dir_is_enoent() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let err = tagfs
            .rename(
                req(),
                ALL_INODE,
                OsStr::new("music"),
                ALL_INODE,
                OsStr::new("audio"),
            )
            .await
            .unwrap_err();
        assert_eq!(err, Errno::from(libc::ENOENT));

        let state = tagfs.state.read().unwrap();
        assert!(state.by_tags.contains_key("music"));
        assert!(!state.by_tags.contains_key("audio"));
        assert!(root.join("music").is_dir());
    }

    /// The root shows no files, so a file basename there denotes nothing:
    /// renaming "pic.jpg" from the root is ENOENT even though a file with
    /// that basename exists elsewhere. Deciding from the global map would
    /// silently rename photos/pic.jpg, which the user never addressed.
    #[tokio::test(flavor = "multi_thread")]
    async fn file_rename_from_root_is_enoent() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let err = tagfs
            .rename(
                req(),
                ROOT_INODE,
                OsStr::new("pic.jpg"),
                ROOT_INODE,
                OsStr::new("picture.jpg"),
            )
            .await
            .unwrap_err();
        assert_eq!(err, Errno::from(libc::ENOENT));

        let state = tagfs.state.read().unwrap();
        assert_eq!(
            state.files["pic.jpg"].tags,
            BTreeSet::from(["photos".to_string()])
        );
        assert_eq!(state.files["pic.jpg"].ffn, PathBuf::from("photos/pic.jpg"));
        assert!(!state.files.contains_key("picture.jpg"));
        assert!(root.join("photos/pic.jpg").is_file());
    }

    /// The same rule under a tag dir: "pic.jpg" carries {photos}, so the
    /// {music} dir does not show it - lookup says ENOENT - and a rename of
    /// the name must not touch it. Only a stale dentry or a raw client gets
    /// the kernel here, but the handler must not rename what the parent
    /// does not denote.
    #[tokio::test(flavor = "multi_thread")]
    async fn file_rename_under_parent_that_does_not_show_it_is_enoent() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let music_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["music".to_string()]));

        let err = tagfs
            .rename(
                req(),
                music_ino,
                OsStr::new("pic.jpg"),
                music_ino,
                OsStr::new("picture.jpg"),
            )
            .await
            .unwrap_err();
        assert_eq!(err, Errno::from(libc::ENOENT));

        let state = tagfs.state.read().unwrap();
        assert!(state.files.contains_key("pic.jpg"));
        assert!(!state.files.contains_key("picture.jpg"));
        assert_eq!(
            state.files["pic.jpg"].tags,
            BTreeSet::from(["photos".to_string()])
        );
        assert_eq!(state.files["pic.jpg"].ffn, PathBuf::from("photos/pic.jpg"));
        assert!(root.join("photos/pic.jpg").is_file());
    }

    /// `_untagged` shows untagged files only, so a tagged file is not
    /// denoted there and renaming it is ENOENT - while an untagged file is
    /// denoted, and its rename goes through.
    #[tokio::test(flavor = "multi_thread")]
    async fn tagged_file_rename_from_untagged_dir_is_enoent() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        // "song.mp3" carries {music}: not denoted under _untagged.
        let err = tagfs
            .rename(
                req(),
                UNTAGGED_INODE,
                OsStr::new("song.mp3"),
                UNTAGGED_INODE,
                OsStr::new("tune.mp3"),
            )
            .await
            .unwrap_err();
        assert_eq!(err, Errno::from(libc::ENOENT));

        // "readme.txt" is untagged: denoted, so the rename goes through.
        tagfs
            .rename(
                req(),
                UNTAGGED_INODE,
                OsStr::new("readme.txt"),
                UNTAGGED_INODE,
                OsStr::new("notes.txt"),
            )
            .await
            .unwrap();

        let state = tagfs.state.read().unwrap();
        assert!(state.files.contains_key("song.mp3"));
        assert!(!state.files.contains_key("tune.mp3"));
        assert!(state.files.contains_key("notes.txt"));
        assert_eq!(
            state.files["song.mp3"].tags,
            BTreeSet::from(["music".to_string()])
        );
        assert!(state.files["notes.txt"].tags.is_empty());
        assert!(root.join("notes.txt").is_file());
    }

    /// The non-root half of the collision rule: under /music the name
    /// "rock" denotes the tag dir even though a file named "rock" exists
    /// elsewhere (tagged {photos}, not visible under {music}). The rename
    /// takes the tag branch and leaves the file alone.
    #[tokio::test(flavor = "multi_thread")]
    async fn tag_rename_under_tag_dir_ignores_unrelated_same_named_file() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        // "rock" is not visible under photos, so the kernel lets the file
        // through; it collides with the tag name only in the global maps.
        let photos_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["photos".to_string()]));
        tagfs
            .create(req(), photos_ino, OsStr::new("rock"), 0o644, 0)
            .await
            .unwrap();

        let music_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["music".to_string()]));
        tagfs
            .rename(
                req(),
                music_ino,
                OsStr::new("rock"),
                music_ino,
                OsStr::new("pop"),
            )
            .await
            .unwrap();

        let state = tagfs.state.read().unwrap();
        // The tag moved, everywhere; the same-named file is untouched.
        assert!(state.by_tags.contains_key("pop"));
        assert!(!state.by_tags.contains_key("rock"));
        assert_eq!(
            state.files["heavy.mp3"].tags,
            BTreeSet::from(["music".to_string(), "pop".to_string()])
        );
        assert_eq!(
            state.files["rock"].tags,
            BTreeSet::from(["photos".to_string()])
        );
        assert_eq!(state.files["rock"].ffn, PathBuf::from("photos/rock"));
        assert!(root.join("music/pop/heavy.mp3").is_file());
        assert!(root.join("photos/rock").is_file());
    }

    #[test]
    fn rmdir_nonempty_fails() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let state = make_physical_state(&root);

        // Try to rmdir "photos" which contains pic.jpg
        let photos_tags = BTreeSet::from(["photos".to_string()]);
        let dirs = state.tagdirs.get(&photos_tags).unwrap().clone();
        let result = dirs
            .iter()
            .map(|d| fs::remove_dir(root.join(d)))
            .find(|r| r.is_err());

        // Should fail because directory is not empty
        assert!(result.is_some());
        let err = result.unwrap().unwrap_err();
        // On Linux this is ENOTEMPTY
        assert!(
            err.raw_os_error() == Some(libc::ENOTEMPTY) || err.raw_os_error() == Some(libc::EEXIST), // Some systems use EEXIST
            "Expected ENOTEMPTY or EEXIST, got {:?}",
            err
        );

        // Directory still exists, state unchanged
        assert!(root.join("photos").exists());
        assert!(root.join("photos/pic.jpg").exists());
        assert!(state.tagdirs.contains_key(&photos_tags));
    }

    // --- External source directory changes ---
    // These tests document behavior when files/dirs are changed outside FUSE.
    // The filesystem is snapshot-based: scanner runs once at mount, never rescans.

    fn make_test_tagfs(root: &std::path::Path) -> TagFs {
        write_test_layout(root);
        let scan = crate::scanner::scan_tree(root, false).unwrap();
        TagFs::new(root.to_path_buf(), scan)
    }

    // --- 1. File deleted from source ---

    #[test]
    fn external_delete_file_still_in_state() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let state = make_physical_state(&root);

        fs::remove_file(root.join("music/song.mp3")).unwrap();

        assert!(state.files.contains_key("song.mp3"));
        assert!(state.by_tags["music"].contains("song.mp3"));
    }

    #[test]
    fn external_delete_file_attr_fails() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let ino = {
            let mut state = tagfs.state.write().unwrap();
            state.inode_table.get_or_alloc_file("song.mp3")
        };

        fs::remove_file(root.join("music/song.mp3")).unwrap();

        let state = tagfs.state.read().unwrap();
        let result = tagfs.file_attr(ino, "song.mp3", &state);
        assert!(result.is_err());
    }

    /// `access` must check the physical file, not just inode-table
    /// membership: a file deleted from the source after the scan has to
    /// surface as ENOENT so `test -r` / `os.access` stop reporting it.
    #[tokio::test(flavor = "multi_thread")]
    async fn external_delete_access_reports_enoent() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);
        let song_ino = file_ino(&tagfs, "song.mp3");

        // Sanity: an existing file passes access.
        assert!(tagfs
            .access(req(), song_ino, libc::R_OK as u32)
            .await
            .is_ok());

        fs::remove_file(root.join("music/song.mp3")).unwrap();

        let err = tagfs
            .access(req(), song_ino, libc::R_OK as u32)
            .await
            .unwrap_err();
        assert_eq!(err, libc::ENOENT.into());
    }

    /// A file deleted behind our back is still listed, with placeholder
    /// attributes: we know the name is there, and dropping it would make the
    /// listing silently short.
    #[tokio::test(flavor = "multi_thread")]
    async fn external_delete_still_lists_file() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);
        let music_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["music".to_string()]));

        fs::remove_file(root.join("music/song.mp3")).unwrap();

        let entries = readdir_entries(&tagfs, music_ino).await;
        let song = entries.iter().find(|e| e.name == "song.mp3");
        assert!(song.is_some(), "deleted file dropped from listing");
        assert_eq!(song.unwrap().kind, FileType::RegularFile);
    }

    #[test]
    fn external_delete_resolve_path_still_works() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        fs::remove_file(root.join("music/song.mp3")).unwrap();

        // resolve_file_path only queries in-memory state
        let state = tagfs.state.read().unwrap();
        let result = tagfs.resolve_file_path("song.mp3", &state);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), root.join("music/song.mp3"));
    }

    #[test]
    fn external_delete_avail_tags_unchanged() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let state = make_physical_state(&root);

        fs::remove_file(root.join("music/song.mp3")).unwrap();

        let tags = state.get_avail_tags(&BTreeSet::new());
        assert!(tags.contains("music"));
        assert!(tags.contains("rock"));
        assert!(tags.contains("photos"));
    }

    #[test]
    fn external_delete_all_files_in_tag_still_shows_tag() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let state = make_physical_state(&root);

        // pic.jpg is the only file in photos; delete it
        fs::remove_file(root.join("photos/pic.jpg")).unwrap();

        let tags = state.get_avail_tags(&BTreeSet::new());
        assert!(tags.contains("photos"));
    }

    // --- 2. File added to source ---

    #[test]
    fn external_add_file_invisible() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let state = make_physical_state(&root);

        fs::write(root.join("music/new_track.mp3"), "new data").unwrap();

        assert!(!state.files.contains_key("new_track.mp3"));
        let matching = state.get_matching_files(&BTreeSet::from(["music".to_string()]));
        assert!(!matching.contains("new_track.mp3"));
    }

    #[test]
    fn external_add_file_in_new_dir_invisible() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let state = make_physical_state(&root);

        fs::create_dir_all(root.join("jazz")).unwrap();
        fs::write(root.join("jazz/tune.mp3"), "jazz data").unwrap();

        assert!(!state.files.contains_key("tune.mp3"));
        let tags = state.get_avail_tags(&BTreeSet::new());
        assert!(!tags.contains("jazz"));
    }

    #[test]
    fn external_add_untagged_file_invisible() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let state = make_physical_state(&root);

        fs::write(root.join("newfile.txt"), "new data").unwrap();

        let untagged = state.get_untagged_files();
        assert!(!untagged.contains("newfile.txt"));
    }

    // --- 3. File renamed in source ---

    #[test]
    fn external_rename_old_name_still_in_state() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let state = make_physical_state(&root);

        fs::rename(root.join("music/song.mp3"), root.join("music/track.mp3")).unwrap();

        assert!(state.files.contains_key("song.mp3"));
        assert_eq!(state.files["song.mp3"].ffn, PathBuf::from("music/song.mp3"));
    }

    #[test]
    fn external_rename_old_name_file_attr_fails() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let ino = {
            let mut state = tagfs.state.write().unwrap();
            state.inode_table.get_or_alloc_file("song.mp3")
        };

        fs::rename(root.join("music/song.mp3"), root.join("music/track.mp3")).unwrap();

        let state = tagfs.state.read().unwrap();
        let result = tagfs.file_attr(ino, "song.mp3", &state);
        assert!(result.is_err());
    }

    #[test]
    fn external_rename_new_name_invisible() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let state = make_physical_state(&root);

        fs::rename(root.join("music/song.mp3"), root.join("music/track.mp3")).unwrap();

        let matching = state.get_matching_files(&BTreeSet::from(["music".to_string()]));
        assert!(matching.contains("song.mp3"));
        assert!(!matching.contains("track.mp3"));
    }

    #[test]
    fn external_rename_by_tags_stale() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let state = make_physical_state(&root);

        fs::rename(root.join("music/song.mp3"), root.join("music/track.mp3")).unwrap();

        assert!(state.by_tags["music"].contains("song.mp3"));
        assert!(!state.by_tags["music"].contains("track.mp3"));
    }

    // --- 4. File content modified ---

    #[test]
    fn external_modify_file_attr_reflects_new_size() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let ino = {
            let mut state = tagfs.state.write().unwrap();
            state.inode_table.get_or_alloc_file("song.mp3")
        };

        let new_content = "much longer song data content here";
        fs::write(root.join("music/song.mp3"), new_content).unwrap();

        let state = tagfs.state.read().unwrap();
        let attr = tagfs.file_attr(ino, "song.mp3", &state).unwrap();
        assert_eq!(attr.size, new_content.len() as u64);
    }

    #[test]
    fn external_modify_state_unchanged() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let state = make_physical_state(&root);

        fs::write(root.join("music/song.mp3"), "different content").unwrap();

        assert_eq!(state.files["song.mp3"].ffn, PathBuf::from("music/song.mp3"));
        assert_eq!(
            state.files["song.mp3"].tags,
            BTreeSet::from(["music".to_string()])
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn external_modify_keeps_file_listed_as_regular() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);
        let music_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["music".to_string()]));

        fs::write(root.join("music/song.mp3"), "different content").unwrap();

        let entries = readdir_entries(&tagfs, music_ino).await;
        let song = entries.iter().find(|e| e.name == "song.mp3").unwrap();
        assert_eq!(song.kind, FileType::RegularFile);
    }

    // --- 5. Directory deleted from source ---

    #[test]
    fn external_delete_dir_tags_still_available() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let state = make_physical_state(&root);

        fs::remove_dir_all(root.join("music")).unwrap();

        let tags = state.get_avail_tags(&BTreeSet::new());
        assert!(tags.contains("music"));
        assert!(tags.contains("rock"));
    }

    #[test]
    fn external_delete_dir_files_still_in_state() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let state = make_physical_state(&root);

        fs::remove_dir_all(root.join("photos")).unwrap();

        assert!(state.files.contains_key("pic.jpg"));
        assert_eq!(state.files["pic.jpg"].ffn, PathBuf::from("photos/pic.jpg"));
    }

    #[test]
    fn external_delete_dir_file_attr_fails() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let ino = {
            let mut state = tagfs.state.write().unwrap();
            state.inode_table.get_or_alloc_file("pic.jpg")
        };

        fs::remove_dir_all(root.join("photos")).unwrap();

        let state = tagfs.state.read().unwrap();
        let result = tagfs.file_attr(ino, "pic.jpg", &state);
        assert!(result.is_err());
    }

    // --- 6. Directory added to source ---

    #[test]
    fn external_add_dir_invisible() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let state = make_physical_state(&root);

        fs::create_dir(root.join("jazz")).unwrap();

        let tags = state.get_avail_tags(&BTreeSet::new());
        assert!(!tags.contains("jazz"));
    }

    #[test]
    fn external_add_dir_with_files_invisible() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let state = make_physical_state(&root);

        fs::create_dir_all(root.join("jazz")).unwrap();
        fs::write(root.join("jazz/smooth.mp3"), "smooth data").unwrap();

        let tags = state.get_avail_tags(&BTreeSet::new());
        assert!(!tags.contains("jazz"));
        assert!(!state.files.contains_key("smooth.mp3"));
    }

    #[test]
    fn external_add_nested_dir_invisible() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let state = make_physical_state(&root);

        fs::create_dir_all(root.join("music/jazz")).unwrap();

        let music_tags = BTreeSet::from(["music".to_string()]);
        let avail = state.get_avail_tags(&music_tags);
        assert!(!avail.contains("jazz"));
    }

    // --- 7. Cross-cutting edge cases ---

    #[test]
    fn external_delete_then_fuse_unlink() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let state = make_physical_state(&root);

        fs::remove_file(root.join("music/song.mp3")).unwrap();

        // File still in state
        assert!(state.files.contains_key("song.mp3"));

        // Simulate what FUSE unlink would do: try physical delete
        let ffn = state.files["song.mp3"].ffn.clone();
        let result = fs::remove_file(root.join(&ffn));
        assert!(result.is_err());
    }

    #[test]
    fn external_replace_file_in_place() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let ino = {
            let mut state = tagfs.state.write().unwrap();
            state.inode_table.get_or_alloc_file("song.mp3")
        };

        // Delete and recreate with different content
        let new_content = "brand new song data with more bytes";
        fs::remove_file(root.join("music/song.mp3")).unwrap();
        fs::write(root.join("music/song.mp3"), new_content).unwrap();

        let state = tagfs.state.read().unwrap();
        let attr = tagfs.file_attr(ino, "song.mp3", &state).unwrap();
        assert_eq!(attr.size, new_content.len() as u64);
    }

    #[test]
    fn external_delete_and_recreate_dir() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        let ino = {
            let mut state = tagfs.state.write().unwrap();
            state.inode_table.get_or_alloc_file("pic.jpg")
        };

        // rm -rf photos/, recreate empty
        fs::remove_dir_all(root.join("photos")).unwrap();
        fs::create_dir(root.join("photos")).unwrap();

        let state = tagfs.state.read().unwrap();
        assert!(state.files.contains_key("pic.jpg"));

        let result = tagfs.file_attr(ino, "pic.jpg", &state);
        assert!(result.is_err());
    }

    // --- xattrs ---

    fn req() -> Request {
        Request {
            unique: 0,
            uid: 0,
            gid: 0,
            pid: 0,
        }
    }

    fn file_ino(tagfs: &TagFs, bn: &str) -> u64 {
        tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_file(bn)
    }

    fn xattr_data(reply: ReplyXAttr) -> Vec<u8> {
        match reply {
            ReplyXAttr::Data(d) => d.to_vec(),
            ReplyXAttr::Size(n) => panic!("expected data, got size {n}"),
        }
    }

    async fn list_names(tagfs: &TagFs, ino: u64) -> Vec<String> {
        let data = xattr_data(tagfs.listxattr(req(), ino, 4096).await.unwrap());
        data.split(|b| *b == 0)
            .filter(|n| !n.is_empty())
            .map(|n| String::from_utf8(n.to_vec()).unwrap())
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn listxattr_lists_every_tag_and_xdg_tags() {
        let dir = tempdir().unwrap();
        let tagfs = make_test_tagfs(dir.path());
        let ino = file_ino(&tagfs, "heavy.mp3");

        let names = list_names(&tagfs, ino).await;
        assert_eq!(names, ["user.tag.music", "user.tag.rock", "user.xdg.tags"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn listxattr_untagged_file_is_empty() {
        let dir = tempdir().unwrap();
        let tagfs = make_test_tagfs(dir.path());
        let ino = file_ino(&tagfs, "readme.txt");

        assert!(list_names(&tagfs, ino).await.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn listxattr_dir_is_empty() {
        let dir = tempdir().unwrap();
        let tagfs = make_test_tagfs(dir.path());

        assert!(list_names(&tagfs, ROOT_INODE).await.is_empty());
        assert!(list_names(&tagfs, ALL_INODE).await.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn listxattr_size_probe_returns_length() {
        let dir = tempdir().unwrap();
        let tagfs = make_test_tagfs(dir.path());
        let ino = file_ino(&tagfs, "song.mp3");

        let reply = tagfs.listxattr(req(), ino, 0).await.unwrap();
        let expected = "user.tag.music\0user.xdg.tags\0".len() as u32;
        assert!(matches!(reply, ReplyXAttr::Size(n) if n == expected));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn listxattr_small_buffer_is_erange() {
        let dir = tempdir().unwrap();
        let tagfs = make_test_tagfs(dir.path());
        let ino = file_ino(&tagfs, "song.mp3");

        let err = tagfs.listxattr(req(), ino, 3).await.unwrap_err();
        assert_eq!(err, libc::ERANGE.into());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn getxattr_present_tag_has_empty_value() {
        let dir = tempdir().unwrap();
        let tagfs = make_test_tagfs(dir.path());
        let ino = file_ino(&tagfs, "heavy.mp3");

        let name = OsStr::new("user.tag.rock");
        let reply = tagfs.getxattr(req(), ino, name, 4096).await.unwrap();
        assert!(xattr_data(reply).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn getxattr_size_probe_returns_size() {
        let dir = tempdir().unwrap();
        let tagfs = make_test_tagfs(dir.path());
        let ino = file_ino(&tagfs, "heavy.mp3");

        let name = OsStr::new("user.xdg.tags");
        let reply = tagfs.getxattr(req(), ino, name, 0).await.unwrap();
        let len = "music,rock".len() as u32;
        assert!(matches!(reply, ReplyXAttr::Size(n) if n == len));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn getxattr_missing_tag_is_enodata() {
        let dir = tempdir().unwrap();
        let tagfs = make_test_tagfs(dir.path());
        let ino = file_ino(&tagfs, "song.mp3");

        let name = OsStr::new("user.tag.rock");
        let err = tagfs.getxattr(req(), ino, name, 0).await.unwrap_err();
        assert_eq!(err, libc::ENODATA.into());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn getxattr_xdg_tags_is_comma_joined() {
        let dir = tempdir().unwrap();
        let tagfs = make_test_tagfs(dir.path());
        let ino = file_ino(&tagfs, "heavy.mp3");

        let name = OsStr::new("user.xdg.tags");
        let reply = tagfs.getxattr(req(), ino, name, 4096).await.unwrap();
        assert_eq!(xattr_data(reply), b"music,rock");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn getxattr_xdg_tags_on_untagged_file_is_enodata() {
        let dir = tempdir().unwrap();
        let tagfs = make_test_tagfs(dir.path());
        let ino = file_ino(&tagfs, "readme.txt");

        let name = OsStr::new("user.xdg.tags");
        let err = tagfs.getxattr(req(), ino, name, 0).await.unwrap_err();
        assert_eq!(err, libc::ENODATA.into());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn getxattr_small_buffer_is_erange() {
        let dir = tempdir().unwrap();
        let tagfs = make_test_tagfs(dir.path());
        let ino = file_ino(&tagfs, "heavy.mp3");

        let name = OsStr::new("user.xdg.tags");
        let err = tagfs.getxattr(req(), ino, name, 3).await.unwrap_err();
        assert_eq!(err, libc::ERANGE.into());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn getxattr_unknown_name_is_enodata() {
        let dir = tempdir().unwrap();
        let tagfs = make_test_tagfs(dir.path());
        let ino = file_ino(&tagfs, "song.mp3");

        let name = OsStr::new("user.mime_type");
        let err = tagfs.getxattr(req(), ino, name, 0).await.unwrap_err();
        assert_eq!(err, libc::ENODATA.into());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn getxattr_on_dir_is_enodata() {
        let dir = tempdir().unwrap();
        let tagfs = make_test_tagfs(dir.path());

        let name = OsStr::new("user.tag.music");
        let err = tagfs
            .getxattr(req(), ROOT_INODE, name, 0)
            .await
            .unwrap_err();
        assert_eq!(err, libc::ENODATA.into());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn getxattr_unknown_inode_is_enoent() {
        let dir = tempdir().unwrap();
        let tagfs = make_test_tagfs(dir.path());

        let name = OsStr::new("user.tag.music");
        let err = tagfs.getxattr(req(), 9999, name, 0).await.unwrap_err();
        assert_eq!(err, libc::ENOENT.into());
    }

    fn file_tags(tagfs: &TagFs, bn: &str) -> BTreeSet<String> {
        tagfs.state.read().unwrap().files[bn].tags.clone()
    }

    fn tagset(tags: &[&str]) -> BTreeSet<String> {
        tags.iter().map(|t| t.to_string()).collect()
    }

    async fn set_tag(tagfs: &TagFs, ino: u64, name: &str, flags: u32) -> FuseResult<()> {
        tagfs
            .setxattr(req(), ino, OsStr::new(name), b"", flags, 0)
            .await
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn setxattr_adds_tag_and_moves_file() {
        let dir = tempdir().unwrap();
        let tagfs = make_test_tagfs(dir.path());
        let ino = file_ino(&tagfs, "song.mp3");

        set_tag(&tagfs, ino, "user.tag.rock", 0).await.unwrap();

        assert_eq!(file_tags(&tagfs, "song.mp3"), tagset(&["music", "rock"]));
        assert!(dir.path().join("music/rock/song.mp3").exists());
        assert!(!dir.path().join("music/song.mp3").exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn setxattr_new_tag_creates_it() {
        let dir = tempdir().unwrap();
        let tagfs = make_test_tagfs(dir.path());
        let ino = file_ino(&tagfs, "readme.txt");

        set_tag(&tagfs, ino, "user.tag.docs", 0).await.unwrap();

        assert_eq!(file_tags(&tagfs, "readme.txt"), tagset(&["docs"]));
        assert!(dir.path().join("docs/readme.txt").exists());
        let state = tagfs.state.read().unwrap();
        assert!(state.get_avail_tags(&BTreeSet::new()).contains("docs"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn setxattr_existing_tag_is_noop() {
        let dir = tempdir().unwrap();
        let tagfs = make_test_tagfs(dir.path());
        let ino = file_ino(&tagfs, "song.mp3");

        set_tag(&tagfs, ino, "user.tag.music", 0).await.unwrap();

        assert_eq!(file_tags(&tagfs, "song.mp3"), tagset(&["music"]));
        assert!(dir.path().join("music/song.mp3").exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn setxattr_create_flag_on_existing_tag_is_eexist() {
        let dir = tempdir().unwrap();
        let tagfs = make_test_tagfs(dir.path());
        let ino = file_ino(&tagfs, "song.mp3");

        let flags = libc::XATTR_CREATE as u32;
        let err = set_tag(&tagfs, ino, "user.tag.music", flags)
            .await
            .unwrap_err();
        assert_eq!(err, libc::EEXIST.into());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn setxattr_replace_flag_on_missing_tag_is_enodata() {
        let dir = tempdir().unwrap();
        let tagfs = make_test_tagfs(dir.path());
        let ino = file_ino(&tagfs, "song.mp3");

        let flags = libc::XATTR_REPLACE as u32;
        let err = set_tag(&tagfs, ino, "user.tag.rock", flags)
            .await
            .unwrap_err();
        assert_eq!(err, libc::ENODATA.into());
        assert_eq!(file_tags(&tagfs, "song.mp3"), tagset(&["music"]));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn setxattr_invalid_tag_name_is_einval() {
        let dir = tempdir().unwrap();
        let tagfs = make_test_tagfs(dir.path());
        let ino = file_ino(&tagfs, "song.mp3");

        for name in [
            "user.tag.",
            "user.tag.a/b",
            "user.tag..",
            "user.tag...",
            "user.tag._all",
            "user.tag._untagged",
        ] {
            let err = set_tag(&tagfs, ino, name, 0).await.unwrap_err();
            assert_eq!(err, libc::EINVAL.into(), "{name}");
        }
        assert_eq!(file_tags(&tagfs, "song.mp3"), tagset(&["music"]));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn setxattr_xdg_tags_is_eperm() {
        let dir = tempdir().unwrap();
        let tagfs = make_test_tagfs(dir.path());
        let ino = file_ino(&tagfs, "song.mp3");

        let err = set_tag(&tagfs, ino, "user.xdg.tags", 0).await.unwrap_err();
        assert_eq!(err, libc::EPERM.into());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn setxattr_unknown_name_is_enotsup() {
        let dir = tempdir().unwrap();
        let tagfs = make_test_tagfs(dir.path());
        let ino = file_ino(&tagfs, "song.mp3");

        let err = set_tag(&tagfs, ino, "user.comment", 0).await.unwrap_err();
        assert_eq!(err, libc::ENOTSUP.into());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn setxattr_on_dir_is_enotsup() {
        let dir = tempdir().unwrap();
        let tagfs = make_test_tagfs(dir.path());

        let err = set_tag(&tagfs, ROOT_INODE, "user.tag.music", 0)
            .await
            .unwrap_err();
        assert_eq!(err, libc::ENOTSUP.into());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn removexattr_removes_tag_and_moves_file() {
        let dir = tempdir().unwrap();
        let tagfs = make_test_tagfs(dir.path());
        let ino = file_ino(&tagfs, "heavy.mp3");

        tagfs
            .removexattr(req(), ino, OsStr::new("user.tag.music"))
            .await
            .unwrap();

        assert_eq!(file_tags(&tagfs, "heavy.mp3"), tagset(&["rock"]));
        assert!(dir.path().join("rock/heavy.mp3").exists());
        assert!(!dir.path().join("music/rock/heavy.mp3").exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn removexattr_last_tag_makes_file_untagged() {
        let dir = tempdir().unwrap();
        let tagfs = make_test_tagfs(dir.path());
        let ino = file_ino(&tagfs, "pic.jpg");

        tagfs
            .removexattr(req(), ino, OsStr::new("user.tag.photos"))
            .await
            .unwrap();

        assert!(file_tags(&tagfs, "pic.jpg").is_empty());
        assert!(dir.path().join("pic.jpg").exists());
        let state = tagfs.state.read().unwrap();
        assert!(state.get_untagged_files().contains("pic.jpg"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn removexattr_missing_tag_is_enodata() {
        let dir = tempdir().unwrap();
        let tagfs = make_test_tagfs(dir.path());
        let ino = file_ino(&tagfs, "song.mp3");

        let err = tagfs
            .removexattr(req(), ino, OsStr::new("user.tag.rock"))
            .await
            .unwrap_err();
        assert_eq!(err, libc::ENODATA.into());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn removexattr_xdg_tags_is_eperm() {
        let dir = tempdir().unwrap();
        let tagfs = make_test_tagfs(dir.path());
        let ino = file_ino(&tagfs, "song.mp3");

        let err = tagfs
            .removexattr(req(), ino, OsStr::new("user.xdg.tags"))
            .await
            .unwrap_err();
        assert_eq!(err, libc::EPERM.into());
    }

    // --- setattr / readlink handlers ---

    #[tokio::test(flavor = "multi_thread")]
    async fn setattr_mode_changes_the_physical_file() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);
        let ino = file_ino(&tagfs, "song.mp3");

        let reply = tagfs
            .setattr(
                req(),
                ino,
                None,
                SetAttr {
                    mode: Some(0o600),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(reply.attr.perm, 0o600);
        let meta = fs::symlink_metadata(root.join("music/song.mp3")).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o600);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn setattr_truncate_changes_the_physical_file() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);
        let ino = file_ino(&tagfs, "song.mp3");

        let reply = tagfs
            .setattr(
                req(),
                ino,
                None,
                SetAttr {
                    size: Some(3),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(reply.attr.size, 3);
        let meta = fs::symlink_metadata(root.join("music/song.mp3")).unwrap();
        assert_eq!(meta.size(), 3);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn readlink_returns_target_of_inode_file() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        write_test_layout(&root);
        std::os::unix::fs::symlink("readme.txt", root.join("link.txt")).unwrap();
        let scan = crate::scanner::scan_tree(&root, false).unwrap();
        let tagfs = TagFs::new(root.to_path_buf(), scan);
        let ino = file_ino(&tagfs, "link.txt");

        let reply = tagfs.readlink(req(), ino).await.unwrap();
        assert_eq!(std::str::from_utf8(&reply.data).unwrap(), "readme.txt");
    }

    // --- unlink: parent visibility ---

    /// The kernel's pre-op lookup keeps standard tools away from a
    /// (parent, name) pair whose lookup failed, but a raw client can
    /// address any pair: unlink has to apply the same visibility rule
    /// lookup does, or a file the parent cannot see is deletable
    /// through it.
    #[tokio::test(flavor = "multi_thread")]
    async fn unlink_through_a_parent_that_cannot_see_the_file_is_enoent() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);
        let photos_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["photos".to_string()]));

        // song.mp3 carries {music}: neither the photos dir nor the root
        // (which shows no files) denotes it.
        let err = tagfs
            .unlink(req(), photos_ino, OsStr::new("song.mp3"))
            .await
            .unwrap_err();
        assert_eq!(err, Errno::from(libc::ENOENT));
        let err = tagfs
            .unlink(req(), ROOT_INODE, OsStr::new("song.mp3"))
            .await
            .unwrap_err();
        assert_eq!(err, Errno::from(libc::ENOENT));

        // The file survives, on disk and in state.
        assert!(root.join("music/song.mp3").exists());
        assert!(tagfs.state.read().unwrap().files.contains_key("song.mp3"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unlink_under_special_dirs_follows_their_rules() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);

        // _untagged denotes only untagged files: song.mp3 carries {music}.
        let err = tagfs
            .unlink(req(), UNTAGGED_INODE, OsStr::new("song.mp3"))
            .await
            .unwrap_err();
        assert_eq!(err, Errno::from(libc::ENOENT));

        // _all denotes every file.
        tagfs
            .unlink(req(), ALL_INODE, OsStr::new("song.mp3"))
            .await
            .unwrap();
        assert!(!root.join("music/song.mp3").exists());
        {
            let state = tagfs.state.read().unwrap();
            assert!(!state.files.contains_key("song.mp3"));
            assert!(!state.by_tags["music"].contains("song.mp3"));
        }

        // And the untagged file deletes through _untagged.
        tagfs
            .unlink(req(), UNTAGGED_INODE, OsStr::new("readme.txt"))
            .await
            .unwrap();
        assert!(!root.join("readme.txt").exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unlink_under_a_tag_dir_that_sees_the_file_deletes_it() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let tagfs = make_test_tagfs(&root);
        let music_ino = tagfs
            .state
            .write()
            .unwrap()
            .inode_table
            .get_or_alloc_dir(&BTreeSet::from(["music".to_string()]));

        tagfs
            .unlink(req(), music_ino, OsStr::new("song.mp3"))
            .await
            .unwrap();

        assert!(!root.join("music/song.mp3").exists());
        let state = tagfs.state.read().unwrap();
        assert!(!state.files.contains_key("song.mp3"));
        assert!(!state.by_tags["music"].contains("song.mp3"));
        // heavy.mp3 shares the tag but has its own name.
        assert!(state.by_tags["music"].contains("heavy.mp3"));
    }
}
