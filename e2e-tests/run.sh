#!/usr/bin/env bash
# e2e-tests/run.sh - runner for the rptagfs end-to-end conformance suite.
#
# Mounts the implementation and drives it with standard tools only (mv, cat,
# stat, ls, touch, mkdir, rmdir, getfattr, setfattr), then reports TAP13. Any
# implementation that mounts and behaves identically passes the same suite,
# regardless of language. The tests assert the tag filesystem contract.
#
# Usage:
#   ./e2e-tests/run.sh                      # uses target/debug/rptagfs
#   RPTAGFS_BIN=/path/to/bin ./e2e-tests/run.sh

REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)

# --- binary discovery ------------------------------------------------------
RPTAGFS_BIN=${RPTAGFS_BIN:-$REPO/target/debug/rptagfs}
if [ ! -x "$RPTAGFS_BIN" ]; then
	echo "rptagfs binary not found: $RPTAGFS_BIN" >&2
	echo "build it first:  cargo build" >&2
	exit 2
fi
export RPTAGFS_BIN

# --- harness ---------------------------------------------------------------
# Sourced before the namespace probe so the probe can reuse wait_mounted.
. "$REPO/e2e-tests/lib.sh"

# --- namespace self-detection ----------------------------------------------
# Mounting can require a user + mount namespace where the calling shell may
# not mount directly. Probe with a throwaway mount; on failure, re-exec the
# whole suite inside `unshare -Urm` after making the mount tree private, so
# test mounts stay confined to the namespace. On a normal host this is a no-op.
if [ -z "${RPTAGFS_E2E_IN_NS:-}" ]; then
	probe_dir=$(mktemp -d)
	mkdir -p "$probe_dir/src" "$probe_dir/mnt"
	"$RPTAGFS_BIN" "$probe_dir/src" "$probe_dir/mnt" >"$probe_dir/log" 2>&1 &
	probe_pid=$!
	mounted=0
	wait_mounted "$probe_pid" "$probe_dir/mnt" && mounted=1
	if [ "$mounted" = 1 ]; then
		fusermount3 -u "$probe_dir/mnt" 2>/dev/null || fusermount3 -uz "$probe_dir/mnt" 2>/dev/null
	fi
	kill "$probe_pid" 2>/dev/null
	wait "$probe_pid" 2>/dev/null
	rm -rf "$probe_dir"
	if [ "$mounted" != 1 ]; then
		exec unshare -Urm bash -c '
			mount --make-rprivate / 2>/dev/null || true
			export RPTAGFS_E2E_IN_NS=1
			exec bash "$0" "$@"
		' "$REPO/e2e-tests/run.sh" "$@"
	fi
fi

# --- cases -----------------------------------------------------------------
ctr_init

# Fixed order, not a glob, so the suite is deterministic and a new case file
# has to be registered here deliberately.
CASES=(listing visibility files dirs rename inodes xattr timing reserved)
for c in "${CASES[@]}"; do
	. "$REPO/e2e-tests/cases/$c.sh"
done

# --- run -------------------------------------------------------------------
for name in $(cat "$REGISTRY"); do
	run_mounted_test "$name"
done
for name in $(cat "$PLAIN_REGISTRY"); do
	run_plain_test "$name"
done

# --- plan + summary --------------------------------------------------------
n=$(_ctr n)
pass=$(_ctr pass)
fail=$(_ctr fail)
todo=$(_ctr todo)
xpass=$(_ctr xpass)
echo "1..$n"
echo "# summary: $pass passed, $fail failed, $todo expected-failed (TODO), $xpass unexpected-passed (XPASS)"
rm -rf "$RUNDIR"

if [ "$fail" -eq 0 ]; then
	exit 0
else
	exit 1
fi
