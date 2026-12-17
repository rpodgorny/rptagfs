#!/usr/bin/env bash
# e2e-tests/cases/rename.sh - contract items 8 and 9: file and tag rename.

rename_file_same_dir() {
	local ino_before ino_after
	ino_before=$(ino "$MNT/music/song.mp3")
	if ! mv "$MNT/music/song.mp3" "$MNT/music/track.mp3"; then
		tap_fail "file rename within a dir" "mv failed"
		return
	fi
	ino_after=$(ino "$MNT/music/track.mp3")
	assert_ino_eq "file rename preserves the inode number" "$ino_before" "$ino_after"
	assert_xattr_eq "file rename keeps the tags" "$MNT/music/track.mp3" "user.xdg.tags" "music"
	assert_absent "file rename removes the old name" "$MNT/music/song.mp3" "song.mp3 still present"
}

rename_file_cross_dir_new_name() {
	# pic.jpg moves from /photos to /music under a new basename: the inode is
	# preserved and the tag set becomes the destination's.
	local ino_before ino_after
	ino_before=$(ino "$MNT/photos/pic.jpg")
	if ! mv "$MNT/photos/pic.jpg" "$MNT/music/photo.jpg"; then
		tap_fail "cross-dir rename with a new name" "mv failed"
		return
	fi
	ino_after=$(ino "$MNT/music/photo.jpg")
	assert_ino_eq "cross-dir rename preserves the inode number" "$ino_before" "$ino_after"
	assert_xattr_eq "cross-dir rename retags to the destination" "$MNT/music/photo.jpg" "user.xdg.tags" "music"
	assert_src_count "cross-dir rename moves the physical file" "photo.jpg" 1
	assert_absent "cross-dir rename moves the physical file" "$SRC/photos/pic.jpg" "still under src/photos"
}

rename_file_cross_dir_same_name() {
	# Same basename, different parent: a pure retag, inode unchanged.
	local ino_before ino_after
	ino_before=$(ino "$MNT/photos/pic.jpg")
	if ! mv "$MNT/photos/pic.jpg" "$MNT/music/pic.jpg"; then
		tap_fail "cross-dir rename, same name" "mv failed"
		return
	fi
	ino_after=$(ino "$MNT/music/pic.jpg")
	assert_ino_eq "same-name cross-dir rename preserves the inode" "$ino_before" "$ino_after"
	assert_xattr_eq "same-name cross-dir rename retags" "$MNT/music/pic.jpg" "user.xdg.tags" "music"
}

rename_tag_renames_everywhere() {
	local dir_ino_before dir_ino_after
	dir_ino_before=$(ino "$MNT/music")
	if ! mv "$MNT/music" "$MNT/audio"; then
		tap_fail "tag rename" "mv failed"
		return
	fi
	dir_ino_after=$(ino "$MNT/audio")
	assert_ino_eq "tag rename preserves the dir inode number" "$dir_ino_before" "$dir_ino_after"
	assert_ls "the renamed tag lists its files" "$MNT/audio" "heavy.mp3 rock song.mp3"
	assert_xattr_eq "tag rename retags the files" "$MNT/audio/heavy.mp3" "user.xdg.tags" "audio,rock"
	assert_absent "tag rename removes the old tag" "$MNT/music" "music still present"
	assert_absent "tag rename moves the physical dir" "$SRC/music" "src/music still present"
}

# --- POSIX overwrite-on-rename ----------------------------------------------
# rename(2) replaces an existing regular-file destination: the displaced
# file dies, the survivor takes the destination's name, place, and tags,
# and keeps its own inode number.
rename_onto_existing_file() {
	local ino_before ino_after
	ino_before=$(ino "$MNT/music/song.mp3")
	if ! mv "$MNT/music/song.mp3" "$MNT/photos/pic.jpg"; then
		tap_fail "rename onto an existing file overwrites" "mv failed"
		return
	fi
	assert_eq "overwrite puts the source content at the destination" \
		"song content" "$(cat "$MNT/photos/pic.jpg")"
	assert_absent "overwrite removes the source name" \
		"$MNT/music/song.mp3" "song.mp3 still present"
	ino_after=$(ino "$MNT/photos/pic.jpg")
	assert_ino_eq "overwrite rename preserves the inode number" \
		"$ino_before" "$ino_after"
	assert_xattr_eq "overwrite retags the survivor to the destination" \
		"$MNT/photos/pic.jpg" "user.xdg.tags" "photos"
	assert_src_count "overwrite replaces exactly one physical file" "pic.jpg" 1
}

# --- plain rename to an occupied final home ---------------------------------
# The destination basename is free, but a physical file the filesystem does
# not know sits at the destination path (written into the source behind the
# daemon). The rename must refuse with EEXIST and leave the source file
# alone: committing the basename rename before the retag refusal leaves the
# file renamed but not moved.
rename_to_occupied_destination_is_refused() {
	echo "stranger content" >"$SRC/photos/new.mp3"
	assert_errno "plain rename to an occupied destination is refused" EEXIST \
		mv "$MNT/music/song.mp3" "$MNT/photos/new.mp3"
	assert_eq "the refused rename leaves the source readable" \
		"song content" "$(cat "$MNT/music/song.mp3")"
	assert_absent "the refused rename leaves no partial rename" \
		"$MNT/music/new.mp3" "new.mp3 appeared under music"
	assert_eq "the untracked file is untouched" \
		"stranger content" "$(cat "$SRC/photos/new.mp3")"
	assert_absent "the source tree keeps the original file" \
		"$SRC/music/new.mp3" "src/music/new.mp3 appeared"
}

# --- tag rename with a repeated component ------------------------------------
# A source path can repeat a tag name: `rock/rock` is one tag spread over
# two components. The rename must touch every occurrence; if any is left
# behind, the file stays listed but becomes unreadable.
tag_rename_repeated_component() {
	mkdir -p "$SRC/rock/rock"
	echo "x content" >"$SRC/rock/rock/x.mp3"
	start_daemon_or_fail "tag rename with a repeated component"
	if ! mv "$MNT/rock" "$MNT/jazz"; then
		tap_fail "tag rename with a repeated component" "mv failed"
		return
	fi
	assert_eq "the repeated-component file is readable after the tag rename" \
		"x content" "$(cat "$MNT/_all/x.mp3")"
	assert_eq "the repeated-component file is readable under the new tag" \
		"x content" "$(cat "$MNT/jazz/x.mp3")"
	assert_absent "the old tag is gone" "$MNT/rock" "rock still present"
	assert_eq "the physical tree renames every repeated component" \
		"jazz/jazz/x.mp3" "$(cd "$SRC" && find . -name '*.mp3' | sed 's|^\./||')"
}

# --- tag rename with a basename equal to the tag -----------------------------
# A file's basename can equal one of its own tags: `rock/rock` is a file
# named `rock` inside directory `rock`. A tag rename moves directories, never
# files, so the on-disk name must survive; if state rewrites it, the file is
# listed but becomes unreadable.
tag_rename_basename_equals_tag() {
	mkdir -p "$SRC/rock"
	echo "y content" >"$SRC/rock/rock"
	start_daemon_or_fail "tag rename with a basename equal to the tag"
	if ! mv "$MNT/rock" "$MNT/jazz"; then
		tap_fail "tag rename with a basename equal to the tag" "mv failed"
		return
	fi
	assert_eq "the basename-equals-tag file is readable after the tag rename" \
		"y content" "$(cat "$MNT/_all/rock")"
	assert_eq "the basename-equals-tag file is readable under the new tag" \
		"y content" "$(cat "$MNT/jazz/rock")"
	assert_absent "the old tag is gone" "$MNT/rock" "rock still present"
	assert_eq "the physical tree keeps the file's on-disk name" \
		"jazz/rock" "$(cd "$SRC" && find . -type f | sed 's|^\./||')"
}

add_test rename_file_same_dir
add_test rename_file_cross_dir_new_name
add_test rename_file_cross_dir_same_name
add_test rename_tag_renames_everywhere
add_test rename_onto_existing_file
add_test rename_to_occupied_destination_is_refused
add_plain_test tag_rename_repeated_component
add_plain_test tag_rename_basename_equals_tag
