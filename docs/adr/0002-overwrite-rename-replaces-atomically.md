# Rename onto an existing file replaces it; the survivor keeps its extra tag memberships

`rename(2)` onto an existing basename used to fail with `EEXIST`:
`FsState::rename_file` refused any rename whose target basename was
already taken, so `mv`-overwrite and atomic saves - write a temp file,
rename it over the target - broke. It now replaces, POSIX-style: the
displaced file dies, content, name, tag memberships and inode, and the
survivor takes the destination's name and place. What the destination
denotes decides, exactly as `lookup` decides: a visible file is
replaced; a tag dir is `EISDIR`; a basename taken globally but
invisible under the destination parent is `EEXIST`, mirroring `create`
- a caller-side no-clobber guard cannot catch that case, because `stat`
on the name answers ENOENT. A same-name rename skips the decision
entirely: it is a pure retag and the file is its own destination.
`rename2(2)` honours `RENAME_NOREPLACE` as "refuse a taken
destination"; a flagless call is a plain rename; `RENAME_EXCHANGE` and
`RENAME_WHITEOUT` answer `EINVAL`.

The survivor's final tag set is the difference the plain rename path
applies: its actual tags outside the source and destination tag sets
survive, and the destination's tag set is added. An overwrite rename
keeps exactly the memberships a rename to a free name keeps, so tag
behaviour never depends on whether the destination existed; the
displaced file's tags die with it and never merge. Under the
visibility invariant - a file visible at a directory has a tag set
that is a superset of it - this is equivalent to applying
`add_remove_tags`' add/remove difference.

Physical ordering is crash-first. One `rename(2)` atomically replaces
the displaced file with the survivor at the displaced file's path: the
only destructive physical step, and it comes first, so a permission
error on the displaced directory fails the rename with state and disk
untouched. State commits only after the replace - the displaced entry
dies in the files map, tag membership and inode table, and the
survivor is recorded at the displaced path under the new basename -
and when the survivor's final home, the directory of its final tag
set, differs from that path, a second `rename(2)` moves it there. A
crash anywhere leaves one file: between replace and commit it sits at
the displaced path, where a rescan reconciles; between commit and the
second move, state already describes it.

Before the replace, an untracked-data guard refuses with `EEXIST`
when a physical file state does not know about sits at the survivor's
final path - unless that path is the survivor's own ffn or the
displaced file's path, which the replace frees or targets. The
scanner suffixes basenames but never moves files, so a suffixed
duplicate's ffn can equal the rename target; refusing there would
break the natural cleanup move. The check-then-replace window against
outside writers is accepted: the daemon is the sole writer of the
source tree, the assumption the plain paths already make.

Inode numbers follow ADR 0001: the displaced number dies and is never
reused; the survivor's number is re-keyed under the destination
basename. The re-key requires the target basename to be inode-free,
so the displaced file's inode entry is removed first.

## Considered Options

- **Survivor takes exactly the destination's tag set.** Simpler, but
  it drops memberships a plain rename keeps: moving a file in
  {music, rock} out of `music/` onto `photos/pic.jpg` would silently
  lose `{rock}`, making tag behaviour depend on whether the
  destination existed.
- **Move-then-remove ordering**, the first cut of this fix: move the
  survivor to its final home first, then remove the displaced file.
  State and disk diverge when the removal fails - the survivor sits
  at its final path, the displaced file remains, and the rename
  cannot be retried cleanly. And a crash between the two physical
  steps leaves the displaced file alive next to the survivor: the
  replacement never became the single atomic step that justifies
  doing it first.
- **Replacing onto a basename taken globally but invisible at the
  destination.** The caller cannot guard against it - `stat` on that
  name answers ENOENT, so a no-clobber check passes - and the rename
  would destroy a file no view shows. `EEXIST`, mirroring `create`,
  is the only answer that does not destroy data the caller cannot
  see.

## Consequences

- A multi-membership survivor needs two physical renames, the replace
  and the move to its final home; a survivor whose final home is the
  displaced file's path needs one.
- A refused rename can leave the final tag set's directory
  pre-created - the same harmless leak `add_remove_tags` has.
- `open` holds the state read guard across ffn resolution and the
  `open` syscall: the replace serializes against the write guard, so
  a descriptor cannot silently come to refer to a different file's
  content. `setattr` and `readlink` share the resolve-then-act shape
  and await the same guard.
