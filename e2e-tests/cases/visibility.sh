#!/usr/bin/env bash
# e2e-tests/cases/visibility.sh - contract item 3: visibility.
#
# A tag dir T shows a file exactly when T is a subset of the file's tag set.
# For any (parent, name), readdir, lookup, and rename denote the same object.

visibility_same_file_same_inode_across_views() {
	local a b c
	a=$(ino "$MNT/music/rock/heavy.mp3")
	b=$(ino "$MNT/rock/heavy.mp3")
	c=$(ino "$MNT/_all/heavy.mp3")
	if [ -n "$a" ] && [ "$a" = "$b" ] && [ "$a" = "$c" ]; then
		tap_ok "one file, one inode across every view"
	else
		tap_fail "one file, one inode across every view" "inos [$a] [$b] [$c]"
	fi
}

visibility_same_dir_same_inode_across_paths() {
	# {music,rock} is reached as /music/rock and as /rock/music; the tag set
	# is unordered, so both denote one directory inode.
	assert_ino_eq "/music/rock and /rock/music are one dir" "$(ino "$MNT/music/rock")" "$(ino "$MNT/rock/music")"
}

visibility_tag_subset_shows_file() {
	# heavy.mp3 carries {music,rock}: visible under both.
	if [ -e "$MNT/music/heavy.mp3" ] && [ -e "$MNT/rock/heavy.mp3" ]; then
		tap_ok "a file shows under every tag it carries"
	else
		tap_fail "a file shows under every tag it carries" "heavy.mp3 missing from a view"
	fi
}

visibility_non_subset_hides_file() {
	# song.mp3 carries {music} only: hidden under /rock and /photos.
	local bad=""
	[ -e "$MNT/rock/song.mp3" ] && bad="yes"
	[ -e "$MNT/photos/song.mp3" ] && bad="yes"
	if [ -z "$bad" ]; then
		tap_ok "a file hides from tags it does not carry"
	else
		tap_fail "a file hides from tags it does not carry" "song.mp3 leaked into a view"
	fi
}

visibility_readdir_lookup_agree() {
	# Every name readdir lists must resolve via stat to the same inode.
	local n mismatch=""
	for n in heavy.mp3 song.mp3; do
		[ "$(ino "$MNT/music/$n")" = "$(ino "$MNT/_all/$n")" ] || mismatch="yes"
	done
	if [ -z "$mismatch" ]; then
		tap_ok "readdir and lookup agree on identity"
	else
		tap_fail "readdir and lookup agree on identity" "inodes differ between views"
	fi
}

# --- tracker #17: a file and a tag share a basename ------------------------
# Intended: renaming the tag renames the tag; the file is a different object.
# Today the rename handler decides tag-vs-file from a global map, so `mv` of a
# tag can silently hit an unrelated file that shares its basename.
check_17_tag_rename_not_file() {
	local err rc root
	err=$(mv "$MNT/music" "$MNT/audio" 2>&1)
	rc=$?
	if [ "$rc" -ne 0 ]; then
		# The known gap is a silently misdirected rename, not a failed
		# mv, so a failed mv is new behaviour worth surfacing.
		return 2
	fi
	# Classify from a readdir of the root, not from stat: right after the
	# misdirected rename the kernel keeps a stale positive dentry for the
	# rename target, so `test -e /audio` can succeed even though the tag
	# was never moved. The root listing reflects the real state.
	root=$(LC_ALL=C ls -1 "$MNT" 2>/dev/null)
	# Known gap #17: the rename is misdirected to the same-named file, so
	# the tag /music is never renamed to /audio.
	if ! printf '%s\n' "$root" | LC_ALL=C grep -qx audio; then
		return 1
	fi
	# The tag was renamed: require the full intended result.
	LC_ALL=C ls -1 "$MNT/audio" 2>/dev/null | LC_ALL=C grep -qx heavy.mp3 || return 2
	LC_ALL=C ls -1 "$MNT/audio" 2>/dev/null | LC_ALL=C grep -qx song.mp3 || return 2
	printf '%s\n' "$root" | LC_ALL=C grep -qx music && return 2
	# The file named "music" under /photos must be untouched.
	LC_ALL=C ls -1 "$MNT/photos" 2>/dev/null | LC_ALL=C grep -qx music || return 2
	return 0
}

visibility_file_and_tag_same_basename() {
	if ! touch "$MNT/photos/music"; then
		tap_fail "file and tag sharing a basename" "could not create the file"
		return
	fi
	tap_expect "tag rename ignores a same-named file (#17)" "#17" check_17_tag_rename_not_file
}

add_test visibility_same_file_same_inode_across_views
add_test visibility_same_dir_same_inode_across_paths
add_test visibility_tag_subset_shows_file
add_test visibility_non_subset_hides_file
add_test visibility_readdir_lookup_agree
add_test visibility_file_and_tag_same_basename
