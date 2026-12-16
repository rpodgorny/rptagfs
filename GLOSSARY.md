# rptagfs

A FUSE filesystem that presents a plain directory tree as a flat,
multi-dimensional view: every file is visible under each combination of its
tags, and directories are identified by the tags they carry.

## Language

**basename**:
A file's name without directories, unique across the whole filesystem — the
key every file is addressed by. The scanner resolves collisions at import
time so two files can never share one.
_Avoid_: filename, file name, name

**tag set**:
The tags a directory or file carries, treated as unordered: `/music/rock`
and `/rock/music` are one tag set, one directory inode.
_Avoid_: tagset, tag combination, key

**ffn**:
A file's path relative to the source root (`music/rock/heavy.mp3`) — the only
place a file's physical location lives.
_Avoid_: full path, physical path, real path

**source root**:
The plain directory tree on disk that the mount presents; every path inside
the mount maps to a location under it.
_Avoid_: backend, origin, host dir

**special dir**:
`_all` (every file) and `_untagged` (files with no tags) — the two fixed
directories at the mount root. They hold no tags of their own.
_Avoid_: virtual dir, pseudo dir

**tag index**:
tag → the tag sets that contain it. Doubles as the list of tags that exist,
which is what the root lists.
_Avoid_: tag map, index

**denotation**:
What `(parent, name)` resolves to: a tag dir, a file, or nothing. Lookup,
rename and the listing all follow one rule: the root denotes no files, a
visible file wins its name over a same-named tag dir, and special dirs
denote files only.
_Avoid_: resolution, visibility

**orphan dir inode**:
A directory inode whose tag set has no physical directory anywhere —
allocated when a tag that exists only inside a larger tag set is looked up at
the root (`{rock}` when only `{music, rock}` does). Renames re-key these too;
left behind they hand their number to a different tag later (ADR 0001).
_Avoid_: zombie inode, phantom dir, stray inode

**tag rename**:
Changing a tag's name everywhere at once — every physical directory, every
file's tag set, and every dir inode moves together. There is no per-location
rename.
_Avoid_: retag, mv (ambiguous — `mv` of a tag path *is* a tag rename)

**retag**:
Changing which tags a single file carries, moving it between physical
directories. Distinct from a tag rename, which moves every file at once.
_Avoid_: rename (when speaking of a file's tags)
