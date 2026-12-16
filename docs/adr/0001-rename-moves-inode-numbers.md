# Rename moves inode numbers; dir re-keys include orphan keys

`rename` used to destroy inode numbers (`remove_file` + `get_or_alloc_file` in
`FsState::rename_file`, `remove_dir` + lazy re-alloc in `FsState::rename_tag`),
so every kernel reference to the old number — cached dentries within the TTL,
open fds, `readdirplus` snapshots — answered ENOENT after `mv`. Inode numbers
now move with the rename: `InodeTable::rename_file` / `InodeTable::rename_tag`
re-key their tables in place and rewrite the `InodeEntry` payload. The dir side
re-keys *every* `dir_to_inode` key containing the old tag, including keys that
are not in `tagdirs` — a root `lookup` can allocate a tag set that only exists
inside a larger one (`{rock}` when only `{music, rock}` does).

## Considered Options

- **Minimal transfer (tagdirs keys only).** Leaves orphan keys behind.
  They reuse numbers: `rename_tag` drops the old tag from `by_tags`, so a
  later rename *to* that name passes the `EEXIST` guard, and
  `get_or_alloc_dir` hands the orphan's number to the new tag — a stale number
  taking on a new identity. This aliasing exists today, pre-fix.
- **Reap orphans (delete their inodes on rename).** Kills numbers the kernel
  may still hold from a previous root lookup.
- **Kernel-side dentry invalidation instead of moving numbers.** Cannot fix
  GETATTR/OPEN on the old number, and the kernel's `d_move` already handles
  the dentry side of the rename.

## Consequences

- The invariant *"every tag in a `dir_to_inode` key also has a `by_tags`
  entry"* is now load-bearing: it is what makes `rename_tag`'s `EEXIST` guard
  prove the re-key collision-free. Two groups maintain it: `by_tags` is
  populated by the scanner, `get_dir_for_tags`, and `add_remove_tags`, while
  the `dir_to_inode` allocators — `lookup` and `readdir` (both allocating for
  `get_avail_tags` children) and `mkdir` (through `get_dir_for_tags` first) —
  inherit the invariant because their tag sets derive from `tagdirs` and
  `tag_index`. `InodeTable::rename_tag` re-keys every key containing the old
  tag before `FsState::rename_tag` drops the tag from `by_tags`; `rmdir`
  never removes `by_tags` keys (a quirk that keeps the invariant intact).
- Renames do not pre-allocate: a source that was never looked up gets no
  inode (the table grows lazily, as `InodeTable`'s doc says).
- POSIX overwrite-on-rename builds on this shape: remove the destination's
  inode, then re-key the source number under the destination name.
