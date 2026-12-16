#!/usr/bin/env bash
# e2e-tests/cases/timing.sh - contract item 10: timing edges around rename.
#
# These guard the rename inode-number regression: the kernel keeps old inode
# numbers on cached dentries and open fds, and the server must still answer
# for them after the attr TTL expires. The sleeps run past the reference
# implementation's one-second TTL so the assertions see real round-trips.

timing_renamed_file_readable_immediately() {
	if ! mv "$MNT/music/song.mp3" "$MNT/music/track.mp3"; then
		tap_fail "renamed file readable immediately" "mv failed"
		return
	fi
	assert_eq "the renamed file is readable immediately" "song content" "$(cat "$MNT/music/track.mp3")"
}

timing_renamed_file_readable_after_ttl() {
	mv "$MNT/music/song.mp3" "$MNT/music/track.mp3"
	sleep "$E2E_TTL_SLEEP"
	assert_eq "the renamed file is readable after the TTL" "song content" "$(cat "$MNT/music/track.mp3")"
}

timing_held_fd_inode_preserved() {
	local pid=$BASHPID ino_before ino_after
	exec 3<"$MNT/music/song.mp3"
	ino_before=$(stat -L -c %i "/proc/$pid/fd/3")
	mv "$MNT/music/song.mp3" "$MNT/music/track.mp3"
	sleep "$E2E_TTL_SLEEP"
	ino_after=$(stat -L -c %i "/proc/$pid/fd/3")
	exec 3<&-
	assert_ino_eq "a held fd keeps its inode number across the rename" "$ino_before" "$ino_after"
}

timing_held_fd_read_still_works() {
	local pid=$BASHPID content
	exec 3<"$MNT/music/song.mp3"
	mv "$MNT/music/song.mp3" "$MNT/music/track.mp3"
	sleep "$E2E_TTL_SLEEP"
	content=$(head -c 200 <&3)
	exec 3<&-
	assert_eq "reads through a pre-rename fd keep working" "song content" "$content"
}

timing_renamed_tag_readdir() {
	if ! mv "$MNT/music" "$MNT/audio"; then
		tap_fail "readdir on a just-renamed tag dir" "mv failed"
		return
	fi
	assert_ls "readdir on a just-renamed tag dir succeeds" "$MNT/audio" "heavy.mp3 rock song.mp3"
}

timing_old_name_gone_after_rename() {
	mv "$MNT/music/song.mp3" "$MNT/music/track.mp3"
	sleep "$E2E_TTL_SLEEP"
	assert_errno "the old name is gone after the rename" ENOENT cat "$MNT/music/song.mp3"
}

add_test timing_renamed_file_readable_immediately
add_test timing_renamed_file_readable_after_ttl
add_test timing_held_fd_inode_preserved
add_test timing_held_fd_read_still_works
add_test timing_renamed_tag_readdir
add_test timing_old_name_gone_after_rename
