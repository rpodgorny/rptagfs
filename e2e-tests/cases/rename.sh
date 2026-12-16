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

# --- tracker #18: rename onto an existing file -----------------------------
# Intended: POSIX-style overwrite - the destination is replaced. Today the
# rename fails EEXIST.
check_18_rename_overwrites() {
	local err ino_before ino_after
	ino_before=$(ino "$MNT/music/song.mp3")
	if err=$(mv "$MNT/music/song.mp3" "$MNT/photos/pic.jpg" 2>&1); then
		# Intended: POSIX overwrite. The destination now holds the
		# source's content, the old name is gone, and the source inode
		# survives (contract 8 applies to overwrite renames too).
		[ "$(cat "$MNT/photos/pic.jpg")" = "song content" ] || return 2
		test ! -e "$MNT/music/song.mp3" || return 2
		ino_after=$(ino "$MNT/photos/pic.jpg")
		[ -n "$ino_before" ] && [ "$ino_before" = "$ino_after" ] || return 2
		return 0
	fi
	case "$err" in
	*"File exists"*) return 1 ;;
	*) return 2 ;;
	esac
}

rename_onto_existing_file() {
	tap_expect "rename onto an existing file overwrites (#18)" "#18" check_18_rename_overwrites
}

add_test rename_file_same_dir
add_test rename_file_cross_dir_new_name
add_test rename_file_cross_dir_same_name
add_test rename_tag_renames_everywhere
add_test rename_onto_existing_file
