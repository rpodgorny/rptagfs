#!/usr/bin/env bash
# e2e-tests/cases/listing.sh - contract item 2: the root listing.
#
# The mount root lists every tag in the tag index, plus _all and _untagged.
# Files are never visible at the root.

listing_root_special_and_tags() {
	assert_ls "root lists the special dirs and every tag" "$MNT" "_all _untagged music photos rock"
}

listing_tag_dir_shows_files_and_subtags() {
	assert_ls "a tag dir lists its files and child tags" "$MNT/music" "heavy.mp3 rock song.mp3"
}

listing_leaf_dir_shows_only_files() {
	assert_ls "a leaf tag dir lists only its matching files" "$MNT/music/rock" "heavy.mp3"
}

listing_files_never_at_root() {
	local bad=""
	[ -e "$MNT/song.mp3" ] && bad="yes"
	[ -e "$MNT/heavy.mp3" ] && bad="yes"
	[ -e "$MNT/pic.jpg" ] && bad="yes"
	if [ -z "$bad" ]; then
		tap_ok "files are never visible at the root"
	else
		tap_fail "files are never visible at the root" "a file was visible at the root"
	fi
}

listing_all_lists_every_file() {
	assert_ls "_all lists every file" "$MNT/_all" "heavy.mp3 pic.jpg readme.txt song.mp3"
}

listing_untagged_lists_only_untagged() {
	assert_ls "_untagged lists only the untagged files" "$MNT/_untagged" "readme.txt"
}

add_test listing_root_special_and_tags
add_test listing_tag_dir_shows_files_and_subtags
add_test listing_leaf_dir_shows_only_files
add_test listing_files_never_at_root
add_test listing_all_lists_every_file
add_test listing_untagged_lists_only_untagged
