#!/usr/bin/env bash
# e2e-tests/cases/files.sh - contract items 4 and 5: create and unlink.

files_create_at_root_is_untagged() {
	if ! touch "$MNT/new.txt"; then
		tap_fail "create at root is untagged" "touch failed"
		return
	fi
	assert_src_count "create at root makes one physical file" "new.txt" 1
	assert_ls "the new root file appears under _untagged" "$MNT/_untagged" "new.txt readme.txt"
	assert_xattr_absent "the new root file carries no tags" "$MNT/_untagged/new.txt" "user.xdg.tags"
}

files_create_under_tag_gets_tags() {
	if ! touch "$MNT/photos/new.jpg"; then
		tap_fail "create under a tag gets that tag" "touch failed"
		return
	fi
	assert_src_count "create under a tag makes one physical file" "new.jpg" 1
	assert_xattr_eq "create under a tag sets the tag" "$MNT/photos/new.jpg" "user.xdg.tags" "photos"
	assert_ls "the new file appears under its tag dir" "$MNT/photos" "new.jpg pic.jpg"
}

files_create_under_nested_tag() {
	if ! touch "$MNT/music/rock/new.mp3"; then
		tap_fail "create under a nested tag" "touch failed"
		return
	fi
	assert_xattr_eq "a nested create carries both tags" "$MNT/music/rock/new.mp3" "user.xdg.tags" "music,rock"
}

files_create_collision_is_eexist() {
	# song.mp3 exists (tags {music}); creating it under /photos must fail EEXIST.
	assert_errno "create onto an existing basename is EEXIST" EEXIST touch "$MNT/photos/song.mp3"
}

files_create_in_special_is_eperm() {
	assert_errno "create inside _all is EPERM" EPERM touch "$MNT/_all/new.txt"
}

files_create_in_untagged_is_eperm() {
	assert_errno "create inside _untagged is EPERM" EPERM touch "$MNT/_untagged/new.txt"
}

files_unlink_removes_from_all_views() {
	if ! rm "$MNT/_all/song.mp3"; then
		tap_fail "unlink removes from every view" "rm failed"
		return
	fi
	assert_src_count "unlink removes the physical file" "song.mp3" 0
	assert_absent "unlink removes from every view" "$MNT/music/song.mp3" "song.mp3 still under /music"
}

files_unlink_via_tag_dir() {
	if ! rm "$MNT/music/rock/heavy.mp3"; then
		tap_fail "unlink via a tag dir" "rm failed"
		return
	fi
	assert_src_count "unlink via a tag dir removes the physical file" "heavy.mp3" 0
	assert_absent "unlink via a tag dir removes from all views" "$MNT/rock/heavy.mp3" "heavy.mp3 still under /rock"
}

files_unlink_nonexistent_is_enoent() {
	assert_errno "unlink of a missing file is ENOENT" ENOENT rm "$MNT/photos/nope"
}

add_test files_create_at_root_is_untagged
add_test files_create_under_tag_gets_tags
add_test files_create_under_nested_tag
add_test files_create_collision_is_eexist
add_test files_create_in_special_is_eperm
add_test files_create_in_untagged_is_eperm
add_test files_unlink_removes_from_all_views
add_test files_unlink_via_tag_dir
add_test files_unlink_nonexistent_is_enoent
