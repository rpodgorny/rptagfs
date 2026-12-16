#!/usr/bin/env bash
# e2e-tests/cases/dirs.sh - contract items 6 and 7: mkdir and rmdir.

dirs_mkdir_creates_tag_dir() {
	if ! mkdir "$MNT/jazz"; then
		tap_fail "mkdir creates a tag dir" "mkdir failed"
		return
	fi
	assert_ls "the new tag appears at the root" "$MNT" "_all _untagged jazz music photos rock"
	if [ -d "$SRC/jazz" ]; then
		tap_ok "mkdir creates the physical dir"
	else
		tap_fail "mkdir creates the physical dir" "src/jazz missing"
	fi
	if [ -z "$(LC_ALL=C ls -A "$MNT/jazz" 2>/dev/null)" ]; then
		tap_ok "the new tag dir starts empty"
	else
		tap_fail "the new tag dir starts empty" "not empty"
	fi
}

dirs_mkdir_nested() {
	if ! mkdir "$MNT/music/jazz"; then
		tap_fail "mkdir nested creates a tag dir" "mkdir failed"
		return
	fi
	assert_ls "the nested tag appears under its parent" "$MNT/music" "heavy.mp3 jazz rock song.mp3"
	local n
	n=$(find "$SRC" -type d -name jazz 2>/dev/null | wc -l)
	if [ "$n" -ge 1 ]; then
		tap_ok "nested mkdir creates a physical dir"
	else
		tap_fail "nested mkdir creates a physical dir" "no physical jazz dir"
	fi
}

dirs_mkdir_existing_is_eexist() {
	assert_errno "mkdir onto an existing tag is EEXIST" EEXIST mkdir "$MNT/music"
}

dirs_mkdir_special_is_eexist() {
	# The kernel's pre-create lookup finds _all already present, so the
	# handler's EINVAL surfaces mount-visible as EEXIST.
	assert_errno "mkdir _all is EEXIST" EEXIST mkdir "$MNT/_all"
}

dirs_mkdir_untagged_special_is_eexist() {
	# _untagged is a special dir too, so mkdir onto it is EEXIST as well.
	assert_errno "mkdir _untagged is EEXIST" EEXIST mkdir "$MNT/_untagged"
}

dirs_mkdir_in_special_is_eperm() {
	assert_errno "mkdir inside _all is EPERM" EPERM mkdir "$MNT/_all/foo"
}

dirs_rmdir_removes_tag_dir() {
	if ! mkdir "$MNT/jazz"; then
		tap_fail "rmdir removes a tag dir" "mkdir failed"
		return
	fi
	if ! rmdir "$MNT/jazz"; then
		tap_fail "rmdir removes a tag dir" "rmdir failed"
		return
	fi
	assert_ls "rmdir removes the tag from the root" "$MNT" "_all _untagged music photos rock"
	assert_absent "rmdir removes the physical dir" "$SRC/jazz" "src/jazz still present"
}

dirs_rmdir_nonempty_is_enotempty() {
	# /music still holds rock, so rmdir must fail ENOTEMPTY.
	assert_errno "rmdir of a non-empty tag dir is ENOTEMPTY" ENOTEMPTY rmdir "$MNT/music"
}

dirs_rmdir_special_is_eperm() {
	assert_errno "rmdir _all is EPERM" EPERM rmdir "$MNT/_all"
}

dirs_rmdir_untagged_is_eperm() {
	assert_errno "rmdir _untagged is EPERM" EPERM rmdir "$MNT/_untagged"
}

# --- tracker #5: rmdir of a tag with no physical directory -----------------
# Intended: rmdir of a tag that exists only inside a larger one, seen at the
# root, fails ENOENT. Today it returns success having removed nothing.
check_5_rmdir_orphan_is_enoent() {
	local err rc
	err=$(rmdir "$MNT/rock" 2>&1)
	rc=$?
	if [ "$rc" -eq 0 ]; then
		# Known gap #5: rmdir reports success having removed nothing.
		return 1
	fi
	if printf '%s' "$err" | LC_ALL=C grep -q "No such file or directory"; then
		# Intended: the orphan tag is ENOENT at the root.
		return 0
	fi
	# Neither the known gap nor the intended failure.
	return 2
}

dirs_rmdir_orphan_tag() {
	tap_expect "rmdir of an orphan tag is ENOENT (#5)" "#5" check_5_rmdir_orphan_is_enoent
}

add_test dirs_mkdir_creates_tag_dir
add_test dirs_mkdir_nested
add_test dirs_mkdir_existing_is_eexist
add_test dirs_mkdir_special_is_eexist
add_test dirs_mkdir_untagged_special_is_eexist
add_test dirs_mkdir_in_special_is_eperm
add_test dirs_rmdir_removes_tag_dir
add_test dirs_rmdir_nonempty_is_enotempty
add_test dirs_rmdir_special_is_eperm
add_test dirs_rmdir_untagged_is_eperm
add_test dirs_rmdir_orphan_tag
