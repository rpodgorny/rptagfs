# rptagfs

A tag-based virtual filesystem. `rptagfs` mounts a FUSE filesystem that
re-presents a plain source directory as a navigable tree of **tags**, where
each directory level in the source becomes a tag on the files it contains.

Built on [`fuse3`](https://crates.io/crates/fuse3).

## Concept

In the source directory, a file's tags are simply the directory components of
its path. A file stored at:

```
music/rock/live/song.mp3
```

is tagged `music`, `rock`, and `live`. Tags are a **set** — order does not
matter and duplicates collapse (`rock/rock/x` → `{rock}`).

The mounted filesystem lets you browse by those tags instead of by physical
layout:

- The **root** lists every tag as a directory, plus two special directories
  (`_all`, `_untagged`).
- Entering a tag directory **filters** to the files carrying that tag and shows
  the remaining co-occurring tags as further subdirectories. Drilling deeper
  intersects tags (logical **AND**): `rock/live/` shows files tagged with both
  `rock` and `live`.
- Matching files appear as entries inside each tag directory.

### Special directories

| Name        | Contents                                  |
|-------------|-------------------------------------------|
| `_all`      | Every file, as a flat list.               |
| `_untagged` | Files that live at the source root (no tags). |

Because the root lists every tag as a directory, a source directory named
`_all` or `_untagged` at any depth would create a tag colliding with one of
the special directories, so mounting such a source tree is refused with an
error naming the offending directories — rename them first.

### Example

Source directory — note that `rock` appears under both `music` and `photos`,
so it becomes a tag shared across a track and a photo:

```
src/
├── music/
│   ├── rock/
│   │   └── thunder.mp3
│   └── jazz/
│       └── smooth.mp3
├── photos/
│   ├── rock/
│   │   └── concert.jpg
│   └── beach.jpg
└── readme.txt
```

Mounted view:

```
mnt/
├── _all/
│   ├── thunder.mp3
│   ├── smooth.mp3
│   ├── concert.jpg
│   ├── beach.jpg
│   └── readme.txt
├── _untagged/
│   └── readme.txt
├── jazz/
│   └── smooth.mp3
├── music/
│   ├── jazz/
│   │   └── smooth.mp3
│   ├── rock/
│   │   └── thunder.mp3
│   ├── smooth.mp3
│   └── thunder.mp3
├── photos/
│   ├── rock/
│   │   └── concert.jpg
│   ├── beach.jpg
│   └── concert.jpg
└── rock/                    # shared by music AND photos
    ├── music/
    │   └── thunder.mp3
    ├── photos/
    │   └── concert.jpg
    ├── concert.jpg
    └── thunder.mp3
```

Because `rock` is a tag in its own right, `rock/` collects both `thunder.mp3`
and `concert.jpg`. Drilling further intersects tags: `rock/music/` narrows to
just `thunder.mp3`, and `music/rock/` is the same set reached the other way
around.

When two files in different directories share a name, the second one gets a
`.__N` suffix inserted before its extension (e.g. `thunder.mp3` →
`thunder.__1.mp3`) so every file has a unique name in the flat views.

## Build

Requires a Rust toolchain and FUSE (`libfuse` / `fuse3` + the `fusermount3`
helper) installed on the system. Mounting uses the unprivileged FUSE path, so
no root is needed.

```sh
cargo build --release
```

The binary is produced at `target/release/rptagfs`.

## Usage

```sh
rptagfs <SOURCE_DIR> <MOUNT_POINT> [--show-hidden] [--debug]
```

| Argument / flag   | Description                                          |
|-------------------|------------------------------------------------------|
| `SOURCE_DIR`      | Existing directory to expose by tags.                |
| `MOUNT_POINT`     | Empty directory to mount the tag view onto.          |
| `--show-hidden`   | Include dot-files and dot-directories in the scan.   |
| `--debug`         | Verbose debug logging (default level is `info`).     |

Example:

```sh
mkdir /tmp/mnt
rptagfs ~/files /tmp/mnt
```

Unmount with `Ctrl-C` in the foreground process, or from another shell:

```sh
fusermount3 -u /tmp/mnt
```

## Modifying tags

The filesystem is writable, and edits are reflected back onto the real files in
the source directory:

- **Tag / retag a file** — move it between tag directories. Moving `_all/x` into
  `rock/` adds the `rock` tag; moving it back out removes it. Under the hood the
  file is physically moved within the source tree.
- **Create a tag** — `mkdir` a new directory; it becomes an available tag.
- **Rename a tag** — rename a tag directory to rename the tag everywhere.
- **Rename a file** — rename it within a tag directory.
- **Delete** — `unlink` a file or `rmdir` a tag.

Files and tags inside the special `_all` / `_untagged` directories cannot be
created there directly.

## Tags as extended attributes

A file seen inside one tag directory doesn't tell you its other tags. Every
file therefore exposes its full tag set as xattrs, wherever it is viewed from:
one `user.tag.<tag>` attribute (empty value) per tag, plus a read-only,
comma-joined `user.xdg.tags` (the name KDE/Dolphin uses).

```sh
$ getfattr rolling_stones/gimme.mp3          # list tags
user.tag.live
user.tag.london
user.tag.rolling_stones
user.xdg.tags

$ setfattr -n user.tag.music rolling_stones/gimme.mp3   # add a tag
$ setfattr -x user.tag.live  rolling_stones/gimme.mp3   # remove a tag
$ setfattr -n user.tag.music _all/*.mp3                 # tag many files
```

`getfattr`/`setfattr` come with the `attr` package. Adding or removing a tag
moves the file in the source tree, exactly like moving it between tag
directories. Removing a tag the file doesn't have fails with `ENODATA`; tag
names containing `/`, `.`, `..`, `_all` and `_untagged` are rejected.
Directories have no xattrs.

### Midnight Commander

mc has no xattr support of its own, but its user menu (`F2`) can drive
`getfattr`/`setfattr` on the current or selected files. Add to
`~/.config/mc/menu`:

```
t       Show tags
	getfattr --absolute-names %s | sed -n 's/^user\.tag\.//p'

a       Add tag to selected files
	setfattr -n "user.tag.%{Tag to add}" %s

r       Remove tag from selected files
	setfattr -x "user.tag.%{Tag to remove}" %s
```

Removing the tag of the directory you're in makes the file leave the panel;
`Ctrl-R` refreshes it.

## Development

The [`Justfile`](./Justfile) wraps the common tasks:

```sh
just check     # fmt --check, clippy, tests
just test      # cargo test
just nextest # cargo nextest run (install: cargo install cargo-nextest)
just clippy    # cargo clippy
just audit     # cargo audit
just e2e-tests # build + the real-mount conformance suite
```

The codebase is split into:

- `src/scanner.rs` — walks the source tree and builds the tag/file index.
- `src/tagfs.rs` — the FUSE filesystem implementation and inode bookkeeping.
- `src/main.rs` — CLI parsing and mount setup.

It ships with an extensive unit/integration test suite (`cargo test`).

## Notes & limitations

- The source tree is scanned **once at mount time**. Changes made directly to
  the source directory while mounted are not picked up until remount; changes
  made *through* the mounted filesystem are kept consistent in both the live
  view and on disk.
- Symlinked directories are listed as tag directories but are **not** recursed
  into (avoiding symlink loops); broken symlinks are skipped.

## License

rptagfs is free software: you can redistribute it and/or modify it under the
terms of the GNU General Public License as published by the Free Software
Foundation, version 3 of the License. See [LICENSE](LICENSE) for the full text.

Copyright (C) 2019-2026 Radek Podgorny
