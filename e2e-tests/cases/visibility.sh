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

# --- A file and a tag share a basename -------------------------------------
# Renaming the tag renames the tag everywhere; a file that happens to share
# the basename is a different object and stays put. The rename handler must
# decide tag-vs-file the way the kernel did: through lookup, per parent.
visibility_file_and_tag_same_basename() {
	# "music" is not visible under photos, so the kernel lets the file
	# through; it collides with the tag name only in the handler's view.
	if ! touch "$MNT/photos/music"; then
		tap_fail "file and tag sharing a basename" "could not create the file"
		return
	fi
	if ! mv "$MNT/music" "$MNT/audio"; then
		tap_fail "tag rename ignores a same-named file" "mv failed"
		return
	fi
	# Classify from a readdir of the root, not from stat: should the
	# rename ever hit the wrong object again, the kernel still moves the
	# dentry, so `test -e /audio` can succeed even though the tag was
	# never moved. A fresh listing of the root reflects the real state.
	local root
	root=$(LC_ALL=C ls -1 "$MNT" 2>/dev/null)
	if ! printf '%s\n' "$root" | LC_ALL=C grep -qx audio \
		|| printf '%s\n' "$root" | LC_ALL=C grep -qx music; then
		tap_fail "the root listing reflects the rename" "listing: $root"
		return
	fi
	tap_ok "the root listing reflects the rename"
	assert_ls "the renamed tag lists its files" "$MNT/audio" "heavy.mp3 rock song.mp3"
	assert_xattr_eq "tag rename retags the files" "$MNT/audio/heavy.mp3" "user.xdg.tags" "audio,rock"
	# The file named "music" under /photos is untouched.
	assert_ls "the same-named file stays put" "$MNT/photos" "music pic.jpg"
	assert_src_count "the same-named file is still physical" "music" 1
}

# --- A file and a tag dir clash under one parent ---------------------------
# Retagging a file into a tag set makes it visible where the tag dir of that
# name lives too: /music holds both the file "rock" and the tag dir
# {music, rock}. readdir, lookup and rename must denote the same object -
# the file wins the name, exactly like lookup.
visibility_file_wins_name_clash_under_tag_dir() {
	# "rock" is not an available tag under photos, so the kernel lets the
	# file through; moving it into the {music, rock} tag dir retags it
	# into {music, rock}, visible under /music.
	if ! touch "$MNT/photos/rock"; then
		tap_fail "file/tag clash under a tag dir" "could not create the file"
		return
	fi
	if ! mv "$MNT/photos/rock" "$MNT/music/rock/rock"; then
		tap_fail "file/tag clash under a tag dir" "retag mv failed"
		return
	fi
	# ls -F marks directories with "/" straight from readdir's entry type,
	# without stat'ing: the listing must show the file, like lookup.
	local listing
	listing=$(LC_ALL=C ls -F "$MNT/music" 2>/dev/null)
	if printf '%s\n' "$listing" | LC_ALL=C grep -qx 'rock/' \
		|| ! printf '%s\n' "$listing" | LC_ALL=C grep -qx 'rock'; then
		tap_fail "readdir agrees with lookup on a name clash" "listing: $listing"
	else
		tap_ok "readdir agrees with lookup on a name clash"
	fi
	# The tag dir is not lost: it stays reachable through the root.
	assert_ls "the tag dir stays reachable" "$MNT/rock" "heavy.mp3 music rock"
}

add_test visibility_same_file_same_inode_across_views
add_test visibility_same_dir_same_inode_across_paths
add_test visibility_tag_subset_shows_file
add_test visibility_non_subset_hides_file
add_test visibility_readdir_lookup_agree
add_test visibility_file_and_tag_same_basename
add_test visibility_file_wins_name_clash_under_tag_dir
