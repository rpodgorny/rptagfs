#!/usr/bin/env bash
# e2e-tests/lib.sh - shared harness for the rptagfs end-to-end conformance suite.
#
# Sourced by run.sh. Provides TAP13 reporting, a fresh fixture + mount per
# test, and assertions that only use what is visible from the mount: exit
# statuses, listings, inode numbers, xattr values, and the physical source
# tree. Nothing here inspects implementation internals. The tests assert
# the tag filesystem contract.

# How long the timing tests sleep before asserting server-side resolution.
# The reference implementation caches dentries and attributes for one second
# (TTL in src/tagfs.rs); sleeping well past that forces real round-trips so
# slow machines produce true results instead of false failures.
E2E_TTL_SLEEP=${E2E_TTL_SLEEP:-3}

# --------------------------------------------------------------------------
# TAP counters. File-backed so a test running in its own subshell can still
# increment the run-wide totals.
# --------------------------------------------------------------------------

ctr_init() {
	RUNDIR=$(mktemp -d "${TMPDIR:-/tmp}/rptagfs-e2e.XXXXXX")
	for c in n pass fail todo xpass; do
		echo 0 >"$RUNDIR/ctr_$c"
	done
	REGISTRY="$RUNDIR/registry"
	PLAIN_REGISTRY="$RUNDIR/plain-registry"
	: >"$REGISTRY"
	: >"$PLAIN_REGISTRY"
}

_ctr() { cat "$RUNDIR/ctr_$1"; }

_inc() {
	local v
	v=$(_ctr "$1")
	echo $((v + 1)) >"$RUNDIR/ctr_$1"
}

# --------------------------------------------------------------------------
# TAP13 result lines.
# --------------------------------------------------------------------------

tap_ok() {
	_inc n
	_inc pass
	echo "ok $(_ctr n) - $1"
}

tap_fail() {
	_inc n
	_inc fail
	echo "not ok $(_ctr n) - $1"
	if [ -n "${2:-}" ]; then
		echo "# $2"
	fi
}

# The known-deviation helpers below (tap_todo, tap_xpass, tap_expect) have no
# callers in cases/ yet: they are prepared for future TAP13 use, marking a
# test as a known gap until its fix lands. Leave them in place; do not prune
# them as deadweight.

# A known deviation: expected to fail, tagged with the tracker entry number.
# Reported but not counted against the run.
tap_todo() {
	_inc n
	_inc todo
	echo "not ok $(_ctr n) - $1 # TODO $2"
}

# A TODO test that unexpectedly passed: reported, and its marker should come
# off once the fix lands.
tap_xpass() {
	_inc n
	_inc xpass
	echo "ok $(_ctr n) - $1 # TODO $2"
	echo "# XPASS: tracker $2 looks fixed; remove the TODO marker"
}

# tap_expect desc tracker check_fn
# Runs check_fn with its output swallowed. The check distinguishes three
# outcomes through its exit status: 0 = the intended (fixed) behavior was
# observed, an XPASS; 1 = the known deviation is still present, a TODO; any
# other status = behavior that is neither the gap nor the fix, a hard failure,
# so a new regression is never masked as the known gap.
tap_expect() {
	local desc=$1 tracker=$2 fn=$3 rc
	"$fn" >/dev/null 2>&1
	rc=$?
	case "$rc" in
	0) tap_xpass "$desc" "$tracker" ;;
	1) tap_todo "$desc" "$tracker" ;;
	*) tap_fail "$desc" "behavior is neither the intended fix nor the known gap $tracker" ;;
	esac
}

# --------------------------------------------------------------------------
# Default fixture, mirroring the in-crate fixture.
# --------------------------------------------------------------------------

default_fixture() {
	mkdir -p "$SRC/music/rock" "$SRC/photos"
	echo "heavy metal content" >"$SRC/music/rock/heavy.mp3"
	echo "song content" >"$SRC/music/song.mp3"
	echo "picture content" >"$SRC/photos/pic.jpg"
	echo "readme content" >"$SRC/readme.txt"
}

# --------------------------------------------------------------------------
# Daemon + mount lifecycle.
# --------------------------------------------------------------------------

# wait_mounted pid path: block until path is a mount point (return 0), or
# until pid exits first (return 1: the mount failed). Bounded so a hung
# daemon cannot stall the run.
wait_mounted() {
	local pid=$1 path=$2 i
	for ((i = 0; i < 50; i++)); do
		mountpoint -q "$path" && return 0
		kill -0 "$pid" 2>/dev/null || return 1
		sleep 0.1
	done
	mountpoint -q "$path"
}

start_daemon() {
	DAEMON_LOG="$WORK/daemon.log"
	"$RPTAGFS_BIN" "$SRC" "$MNT" >"$DAEMON_LOG" 2>&1 &
	DAEMON_PID=$!
	wait_mounted "$DAEMON_PID" "$MNT"
}

# start_daemon_or_fail DESC: start_daemon plus the failure path shared by the
# mounted runner and self-managed tests that mount their own fixture: dump
# the daemon log into the TAP stream, emit one TAP fail under DESC, and exit.
# Tests run inside a subshell with an EXIT trap, so the exit ends the test
# and the trap tears the mount down; nothing after a failed mount can run.
start_daemon_or_fail() {
	if ! start_daemon; then
		echo "# daemon failed to mount; log:"
		sed 's/^/# /' "$WORK/daemon.log" 2>/dev/null
		tap_fail "$1" "daemon did not mount"
		exit 1
	fi
}

teardown() {
	if [ -n "${MNT:-}" ] && mountpoint -q "$MNT" 2>/dev/null; then
		fusermount3 -u "$MNT" 2>/dev/null || fusermount3 -uz "$MNT" 2>/dev/null || true
	fi
	if [ -n "${DAEMON_PID:-}" ]; then
		kill "$DAEMON_PID" 2>/dev/null || true
		wait "$DAEMON_PID" 2>/dev/null || true
	fi
	if [ -n "${WORK:-}" ] && [ -d "$WORK" ]; then
		rm -rf "$WORK"
	fi
}

# --------------------------------------------------------------------------
# Assertions. Each emits exactly one TAP line.
# --------------------------------------------------------------------------

# assert_eq desc expected actual
assert_eq() {
	if [ "$2" = "$3" ]; then
		tap_ok "$1"
	else
		tap_fail "$1" "expected [$2] got [$3]"
	fi
}

# assert_absent desc path [detail]   (path must not exist)
assert_absent() {
	if [ -e "$2" ]; then
		tap_fail "$1" "${3:-$2 still exists}"
	else
		tap_ok "$1"
	fi
}

_norm_list() { LC_ALL=C sort | tr '\n' ' ' | sed 's/ *$//'; }

# assert_ls desc path expected   (expected: space-separated names)
assert_ls() {
	local desc=$1 path=$2 expected=$3 actual exp
	actual=$(LC_ALL=C ls -1 "$path" 2>/dev/null | _norm_list)
	exp=$(printf '%s\n' $expected | _norm_list)
	if [ "$actual" = "$exp" ]; then
		tap_ok "$desc"
	else
		tap_fail "$desc" "expected [$exp] got [$actual]"
	fi
}

# strerror text as the relevant tools print it. getfattr and setfattr render
# ENODATA as "No such attribute"; coreutils uses the C library string.
err_text() {
	case "$1" in
	ENOENT) echo "No such file or directory" ;;
	EEXIST) echo "File exists" ;;
	EPERM) echo "Operation not permitted" ;;
	ENODATA) echo "No such attribute" ;;
	ENOTSUP) echo "Operation not supported" ;;
	ENOTEMPTY) echo "Directory not empty" ;;
	EINVAL) echo "Invalid argument" ;;
	*) echo "$1" ;;
	esac
}

# assert_errno desc WORD cmd...
# cmd must fail, and its stderr must name WORD's error text.
assert_errno() {
	local desc=$1 word=$2 err rc want
	shift 2
	err=$("$@" 2>&1 >/dev/null)
	rc=$?
	want=$(err_text "$word")
	if [ "$rc" -eq 0 ]; then
		tap_fail "$desc" "command succeeded, expected failure ($word: $want)"
	elif printf '%s' "$err" | LC_ALL=C grep -q -- "$want"; then
		tap_ok "$desc"
	else
		tap_fail "$desc" "expected [$word: $want] got [$err]"
	fi
}

# ino path -> inode number as the kernel sees it
ino() { stat -c %i "$1" 2>/dev/null; }

# assert_ino_eq desc ino_a ino_b
assert_ino_eq() {
	if [ "$2" = "$3" ]; then
		tap_ok "$1"
	else
		tap_fail "$1" "inode mismatch [$2] vs [$3]"
	fi
}

# assert_xattr_eq desc path name expected_value
# Reads via getfattr, which prints name="value"; compares the value.
assert_xattr_eq() {
	local desc=$1 path=$2 name=$3 want=$4 out got
	out=$(getfattr -n "$name" "$path" 2>/dev/null)
	got=$(printf '%s\n' "$out" | sed -n 's/^[^=]*="\(.*\)"$/\1/p' | head -1)
	if [ "$got" = "$want" ]; then
		tap_ok "$desc"
	else
		tap_fail "$desc" "expected $name=[$want] got [$got]"
	fi
}

# assert_xattr_absent desc path name
# getfattr -n name must fail with ENODATA.
assert_xattr_absent() {
	local desc=$1 path=$2 name=$3 err rc want
	err=$(getfattr -n "$name" "$path" 2>&1 >/dev/null)
	rc=$?
	want=$(err_text ENODATA)
	if [ "$rc" -ne 0 ] && printf '%s' "$err" | LC_ALL=C grep -q -- "$want"; then
		tap_ok "$desc"
	else
		tap_fail "$desc" "expected $name absent (ENODATA: $want), got rc=$rc [$err]"
	fi
}

# assert_src_count desc basename count
# Counts physical files with that basename under $SRC.
assert_src_count() {
	local desc=$1 name=$2 want=$3 got
	got=$(find "$SRC" -name "$name" 2>/dev/null | wc -l)
	if [ "$got" = "$want" ]; then
		tap_ok "$desc"
	else
		tap_fail "$desc" "expected $want physical $name, got $got"
	fi
}

# --------------------------------------------------------------------------
# Registration.
# --------------------------------------------------------------------------

# add_test NAME       -> NAME runs against a fresh fixture + mount.
# add_plain_test NAME -> NAME is self-managed; it sets up everything itself.
add_test() { echo "$1" >>"$REGISTRY"; }
add_plain_test() { echo "$1" >>"$PLAIN_REGISTRY"; }

# _test_workdir: fresh workdir with empty src/ and mnt/; sets the per-test
# globals WORK, SRC, MNT and resets DAEMON_PID. Shared by both runners.
_test_workdir() {
	WORK=$(mktemp -d "${TMPDIR:-/tmp}/rptagfs-e2e-test.XXXXXX")
	SRC="$WORK/src"
	MNT="$WORK/mnt"
	DAEMON_PID=""
	mkdir -p "$SRC" "$MNT"
}

# run_mounted_test NAME: fresh workdir + fixture + mount, run NAME, teardown.
# Runs in a subshell so a test that exits or leaves state cannot affect the
# rest of the run; the EXIT trap guarantees cleanup even on mid-test failure.
run_mounted_test() {
	local name=$1
	(
		trap teardown EXIT
		_test_workdir
		default_fixture
		start_daemon_or_fail "$name"
		"$name"
	)
}

# run_plain_test NAME: fresh workdir, no mount; NAME is fully self-managed.
run_plain_test() {
	local name=$1
	(
		trap teardown EXIT
		_test_workdir
		"$name"
	)
}
