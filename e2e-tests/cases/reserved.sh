#!/usr/bin/env bash
# e2e-tests/cases/reserved.sh - contract item 1: mount-time rejection of reserved
# directory names.
#
# A plain test: no mount is ever created, because the implementation must
# refuse to start before any mount exists.

reserved_dirs_rejected_at_mount() {
	local badsrc="$WORK/badsrc"
	local mnt="$WORK/mnt2"
	mkdir -p "$badsrc/_all" "$badsrc/music/_untagged" "$mnt"
	echo x >"$badsrc/_all/x.txt"
	echo y >"$badsrc/music/_untagged/y.txt"

	local err rc
	err=$("$RPTAGFS_BIN" "$badsrc" "$mnt" 2>&1 >/dev/null)
	rc=$?
	if [ "$rc" -eq 0 ]; then
		tap_fail "reserved directories reject the mount" "binary exited 0"
		return
	fi

	local ok=1
	printf '%s' "$err" | grep -q "_all" || ok=0
	printf '%s' "$err" | grep -q "_untagged" || ok=0
	if [ "$ok" = 1 ]; then
		tap_ok "reserved directories reject the mount and name the offenders"
	else
		tap_fail "reserved directories reject the mount and name the offenders" "stderr=[$err]"
	fi
}

add_plain_test reserved_dirs_rejected_at_mount
