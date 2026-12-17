# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

### Changed

### Deprecated

### Removed

### Fixed

- `mv` that fails because the destination path holds a file the filesystem does not know no longer renames the source file.

### Security

## [0.3.1] - 2026-12-17

### Added

- The project is licensed under the GNU General Public License, version 3 (`GPL-3.0-only`).

### Fixed

- `rmdir` of a tag that exists only inside a larger tag set fails with `ENOENT` instead of reporting success.
- Metadata changes (`chmod`, `chown`, `truncate`, timestamps) and `readlink` no longer act on the wrong file when a rename onto an existing file replaces the target mid-operation.
- `test -r` no longer reports a file deleted from the source tree as readable; `access` now answers `ENOENT` for it.
- `create` on a name that is an available tag under the parent fails with `EEXIST` instead of creating a file that shadows the tag dir.
- `mv` of a tag whose name repeats along a source path (e.g. `rock/rock`) no longer leaves the moved files listed but unreadable.
- `mv` of a tag no longer leaves a file named like the tag (e.g. `rock` inside `rock`) listed but unreadable.

## [0.3.0] - 2026-12-16

### Added

- Files expose their full tag set as xattrs: one `user.tag.<tag>` attribute per tag, plus a read-only, comma-joined `user.xdg.tags`.
- Tags can be added and removed by setting and removing the `user.tag.*` xattrs, which moves the file in the source tree exactly like a directory move.

### Fixed

- Renaming a file onto an existing file replaces it (POSIX `rename(2)` semantics) instead of failing.
- Rename preserves a file's inode number.
- `mkdir`, `create`, `rmdir`, and `rename_tag` reject the reserved names `_all` and `_untagged`.
- Mounting a source tree that contains `_all` or `_untagged` directories is rejected.
- `rename_tag` rejects a tag name that is empty, contains `/`, `.`, or `..`, or collides with an existing file.
- Rename, listing, and lookup now agree on basenames shared by a file and a tag; `mv` no longer renames an unrelated file and reports success.

### Security

- Updated `rustix` and `tokio` to address RUSTSEC-2026-0486 and RUSTSEC-2026-0386.

## [0.2.0] - 2026-08-09

### Changed

- Scanning a source tree no longer degrades quadratically when many directories hold same-named files — a tree of 18 000 files with repeated names scans in ~35 ms instead of ~2.9 s — and each entry is stat'ed once instead of twice.
- Lookups no longer slow down linearly with the number of tag sets — a directory lookup on a tree of 3 000 tag sets takes ~80 µs instead of ~500 µs.
- A burst of concurrent requests no longer stalls the mount.

## [0.1.0] - 2026-08-08

### Added

- Initial release: `rptagfs` mounts a plain source directory as a navigable tree of tags — every path component in the source becomes a tag on the files it contains, and tags are sets (order-free, duplicates collapsed).
- The mount lists every tag at the root plus the special directories `_all` (every file, flat) and `_untagged` (files at the source root); entering a tag directory filters to its files, and drilling deeper intersects tags.
- Files are writable through the mount and edits are kept consistent on disk: moving a file between tag directories retags it, `mkdir` creates a tag, renaming a tag renames it everywhere, and files and tags can be created, renamed, and deleted.
- Name collisions in the flat views get a `.__N` suffix so every file keeps a unique name.
- Tag directories report their file count as their size.
- The mount is unprivileged (no root needed) and hides dot-files unless `--show-hidden`.
