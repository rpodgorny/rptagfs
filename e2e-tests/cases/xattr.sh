#!/usr/bin/env bash
# e2e-tests/cases/xattr.sh - contract item 11: xattr semantics.
#
# setfattr -n user.tag.<name> adds a tag; setfattr -x removes it;
# user.xdg.tags is the comma-joined, read-only view. Directories carry none.

xattr_tagged_file_lists_tags_and_xdg() {
	local out ok=1
	out=$(getfattr -d "$MNT/music/rock/heavy.mp3" 2>/dev/null)
	printf '%s\n' "$out" | grep -q 'user.tag.music=""' || ok=0
	printf '%s\n' "$out" | grep -q 'user.tag.rock=""' || ok=0
	printf '%s\n' "$out" | grep -q 'user.xdg.tags="music,rock"' || ok=0
	if [ "$ok" = 1 ]; then
		tap_ok "a tagged file lists each tag and the joined xdg value"
	else
		tap_fail "a tagged file lists each tag and the joined xdg value" "got: $(printf '%s' "$out" | tr '\n' ';')"
	fi
}

xattr_get_present_tag_empty_value() {
	assert_xattr_eq "a held tag reads back empty" "$MNT/music/rock/heavy.mp3" "user.tag.music" ""
}

xattr_get_missing_tag_enodata() {
	assert_xattr_absent "an unheld tag reads ENODATA" "$MNT/music/rock/heavy.mp3" "user.tag.jazz"
}

xattr_get_xdg_joined() {
	assert_xattr_eq "user.xdg.tags is the comma-joined tag set" "$MNT/music/rock/heavy.mp3" "user.xdg.tags" "music,rock"
}

xattr_single_tag_file() {
	assert_xattr_eq "a single-tag file reports it" "$MNT/music/song.mp3" "user.xdg.tags" "music"
	assert_xattr_absent "a single-tag file lacks the other tag" "$MNT/music/song.mp3" "user.tag.rock"
}

xattr_untagged_file() {
	local out rc
	out=$(getfattr -d "$MNT/_untagged/readme.txt" 2>/dev/null)
	rc=$?
	if [ "$rc" -eq 0 ] && ! printf '%s\n' "$out" | grep -q '^user\.'; then
		tap_ok "an untagged file has an empty xattr list"
	else
		tap_fail "an untagged file has an empty xattr list" "rc=$rc out=[$out]"
	fi
	assert_xattr_absent "an untagged file has no xdg tags" "$MNT/_untagged/readme.txt" "user.xdg.tags"
}

xattr_dir_has_no_xattrs() {
	local out rc
	out=$(getfattr -d "$MNT/music" 2>/dev/null)
	rc=$?
	if [ "$rc" -eq 0 ] && ! printf '%s\n' "$out" | grep -q '^user\.'; then
		tap_ok "a directory has an empty xattr list"
	else
		tap_fail "a directory has an empty xattr list" "rc=$rc out=[$out]"
	fi
	assert_xattr_absent "a directory xdg read is ENODATA" "$MNT/music" "user.xdg.tags"
}

xattr_dir_remove_enodata() {
	# Removing an xattr from a directory is ENODATA: directories hold none.
	assert_errno "removing an xattr on a directory is ENODATA" ENODATA setfattr -x user.tag.music "$MNT/music"
}

xattr_set_adds_tag() {
	if ! setfattr -n user.tag.jazz -v x "$MNT/music/song.mp3"; then
		tap_fail "setfattr adds a tag" "setfattr failed"
		return
	fi
	assert_xattr_eq "setfattr adds the tag to the xdg view" "$MNT/jazz/song.mp3" "user.xdg.tags" "jazz,music"
	assert_ls "the file appears under the new tag" "$MNT/jazz" "music song.mp3"
	assert_src_count "the file moved exactly once" "song.mp3" 1
}

xattr_set_existing_tag_noop() {
	# song.mp3 already carries music; setting it again is a no-op success.
	if setfattr -n user.tag.music -v x "$MNT/music/song.mp3"; then
		tap_ok "setting a held tag is a no-op success"
	else
		tap_fail "setting a held tag is a no-op success" "setfattr failed"
	fi
	assert_xattr_eq "the tag set is unchanged" "$MNT/music/song.mp3" "user.xdg.tags" "music"
}

xattr_set_reserved_einval() {
	assert_errno "setting a reserved tag name is EINVAL" EINVAL setfattr -n user.tag._all -v x "$MNT/music/song.mp3"
}

xattr_set_xdg_eperm() {
	assert_errno "setting user.xdg.tags is EPERM" EPERM setfattr -n user.xdg.tags -v x "$MNT/music/song.mp3"
}

xattr_set_on_dir_enotsup() {
	assert_errno "setting an xattr on a directory is ENOTSUP" ENOTSUP setfattr -n user.tag.jazz -v x "$MNT/music"
}

xattr_remove_removes_tag() {
	if ! setfattr -n user.tag.jazz -v x "$MNT/music/song.mp3"; then
		tap_fail "removexattr removes a tag" "setup setfattr failed"
		return
	fi
	if ! setfattr -x user.tag.jazz "$MNT/music/song.mp3"; then
		tap_fail "removexattr removes a tag" "setfattr -x failed"
		return
	fi
	assert_xattr_eq "the tag is gone from the xdg view" "$MNT/music/song.mp3" "user.xdg.tags" "music"
	assert_absent "the file leaves the removed tag's view" "$MNT/jazz/song.mp3" "still under /jazz"
}

xattr_remove_missing_enodata() {
	# jazz was never set on song.mp3.
	assert_errno "removing an unheld tag is ENODATA" ENODATA setfattr -x user.tag.jazz "$MNT/music/song.mp3"
}

xattr_remove_xdg_eperm() {
	assert_errno "removing user.xdg.tags is EPERM" EPERM setfattr -x user.xdg.tags "$MNT/music/song.mp3"
}

add_test xattr_tagged_file_lists_tags_and_xdg
add_test xattr_get_present_tag_empty_value
add_test xattr_get_missing_tag_enodata
add_test xattr_get_xdg_joined
add_test xattr_single_tag_file
add_test xattr_untagged_file
add_test xattr_dir_has_no_xattrs
add_test xattr_dir_remove_enodata
add_test xattr_set_adds_tag
add_test xattr_set_existing_tag_noop
add_test xattr_set_reserved_einval
add_test xattr_set_xdg_eperm
add_test xattr_set_on_dir_enotsup
add_test xattr_remove_removes_tag
add_test xattr_remove_missing_enodata
add_test xattr_remove_xdg_eperm
