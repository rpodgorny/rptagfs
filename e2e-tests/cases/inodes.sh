#!/usr/bin/env bash
# e2e-tests/cases/inodes.sh - contract item 9: inode numbers survive.
#
# Inode numbers are asserted only for relative stability, never pinned to
# absolute values, so the suite stays portable across implementations.

inodes_stable_across_ops() {
	local i1 i2 i3
	i1=$(ino "$MNT/music/rock/heavy.mp3")
	ls "$MNT/music/rock" >/dev/null 2>&1
	stat "$MNT/music/rock/heavy.mp3" >/dev/null 2>&1
	cat "$MNT/music/rock/heavy.mp3" >/dev/null 2>&1
	i2=$(ino "$MNT/music/rock/heavy.mp3")
	ls "$MNT" >/dev/null 2>&1
	i3=$(ino "$MNT/music/rock/heavy.mp3")
	if [ "$i1" = "$i2" ] && [ "$i2" = "$i3" ]; then
		tap_ok "inode number is stable across ls, stat, and cat"
	else
		tap_fail "inode number is stable across ls, stat, and cat" "[$i1] [$i2] [$i3]"
	fi
}

inodes_orphan_dir_rekey() {
	# /rock is an orphan dir: the tag set {rock} exists only inside
	# {music,rock}. Its number, and the number of /music/rock, must both
	# survive the tag rename. See docs/adr/0001-rename-moves-inode-numbers.md.
	local n1 n2 a1 a2
	n1=$(ino "$MNT/rock")
	n2=$(ino "$MNT/music/rock")
	mv "$MNT/rock" "$MNT/hardrock"
	a1=$(ino "$MNT/hardrock")
	a2=$(ino "$MNT/music/hardrock")
	assert_ino_eq "orphan dir inode survives the tag rename" "$n1" "$a1"
	assert_ino_eq "nested dir inode survives the tag rename" "$n2" "$a2"
}

add_test inodes_stable_across_ops
add_test inodes_orphan_dir_rekey
