#!/bin/sh
# Runs an example (max(u8, u8) unless --example names another) end to end against a real Rattle
# worker and keeps every command, its output and exit code as evidence. Run it on your own
# machine, from anywhere in this repository, once the worker shows ~/bootstrap.DONE:
#
#   scripts/worker/demo-real.sh [--out DIR] [--example NAME] [--rev REV] [--sha256 SHA] LOGIN@HOST
#
# It writes a [workers.hetzner] profile into a copy of examples/NAME, so `--worker hetzner` picks
# it over RATTLE_ANYTHING_WORKER and any user configuration, runs doctor, record, scaffold,
# compare, infer, accept --all, prove and gate, and stops at the first command that fails. Outputs
# are saved as printed; nothing is rewritten afterwards. The folder ends with SHA256SUMS.
#
# Commands run from the repository or the output folder and name no path outside them. HOST is
# printed as given: an ssh alias (see docs/worker-setup.md) keeps the server's address out.
set -eu

usage() {
    printf '%s\n' "usage: $0 [--out DIR] [--example NAME] [--rev REV] [--sha256 SHA] LOGIN@HOST" >&2
    exit 2
}

root=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
out= rev= sha= host= example=max
while [ $# -gt 0 ]; do
    case $1 in
        --out) [ $# -ge 2 ] || usage; out=$2; shift 2 ;;
        --example) [ $# -ge 2 ] || usage; example=$2; shift 2 ;;
        --rev) [ $# -ge 2 ] || usage; rev=$2; shift 2 ;;
        --sha256) [ $# -ge 2 ] || usage; sha=$2; shift 2 ;;
        -*) usage ;;
        *) [ -z "$host" ] || usage; host=$1; shift ;;
    esac
done
[ -n "$host" ] || usage
case $example in
    '' | *[!a-z0-9_]*) printf '%s\n' "example must match [a-z0-9_]+" >&2; exit 2 ;;
esac
[ -f "$root/examples/$example/rattle-anything.toml" ] || {
    printf '%s\n' "examples/$example/rattle-anything.toml not found" >&2
    exit 2
}
case $host in
    -* | *[!A-Za-z0-9._@-]*) printf '%s\n' "host must match [A-Za-z0-9._@-]+" >&2; exit 2 ;;
esac
if printf '%s\n' "$host" | grep -Eq '(^|@)[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$'; then
    printf '%s\n' "note: the evidence will name $host; an ssh alias keeps the address out of it" >&2
fi

# sha256: sha256sum's output, from whichever tool this machine has.
if command -v sha256sum > /dev/null 2>&1; then
    sha256() { sha256sum "$@"; }
elif command -v shasum > /dev/null 2>&1; then
    sha256() { shasum -a 256 "$@"; }
else
    printf '%s\n' "neither sha256sum nor shasum is available, so SHA256SUMS cannot be written" >&2
    exit 2
fi
command -v ssh > /dev/null 2>&1 || { printf '%s\n' "ssh is not available" >&2; exit 2; }
# rattle-anything runs the same ssh as this script, which the evidence records.
unset RATTLE_ANYTHING_SSH

profile=hetzner
out=${out:-$PWD/rattle-real-demo-$(date -u +%Y%m%dT%H%M%SZ)}
if [ -e "$out" ]; then
    printf '%s\n' "$out already exists; pick a new --out" >&2
    exit 2
fi
mkdir -p "$out"
out=$(CDPATH= cd -- "$out" && pwd)
transcript=$out/transcript.txt
summary=$out/summary.txt
: > "$transcript"
: > "$summary"
# The binary and scratch files stay outside the evidence.
scratch=$(mktemp -d)

note() {
    printf '%s\n' "$*" | tee -a "$transcript"
}

# Writes SHA256SUMS over every other file, or fails without leaving a partial one.
write_sums() (
    cd "$out" || exit 1
    find . -type f ! -name SHA256SUMS ! -name SHA256SUMS.part | LC_ALL=C sort > "$scratch/files" || exit 1
    : > SHA256SUMS.part || exit 1
    while IFS= read -r file; do
        sha256 "${file#./}" >> SHA256SUMS.part || exit 1
    done < "$scratch/files"
    [ "$(wc -l < SHA256SUMS.part)" -eq "$(wc -l < "$scratch/files")" ] || exit 1
    mv SHA256SUMS.part SHA256SUMS
)

finish() {
    status=$?
    rm -f "$out/.rc"
    if [ "$status" -eq 0 ]; then
        note "== every step exited 0"
    else
        note "== stopped with exit $status; see the last step above"
    fi
    if write_sums; then
        if [ "$status" -eq 0 ]; then
            printf '%s\n' "demo finished: every step exited 0"
        fi
        printf '%s\n' "evidence: $out"
    else
        rm -f "$out/SHA256SUMS.part"
        printf '%s\n' "SHA256SUMS could not be written, so the evidence in $out is incomplete" >&2
        [ "$status" -ne 0 ] || status=1
    fi
    rm -rf "$scratch"
    exit "$status"
}
trap finish 0
trap 'exit 1' HUP INT TERM

# step NAME COMMAND...: runs COMMAND, showing and saving its output, then stops if it failed.
step() {
    name=$1
    shift
    note ""
    note "== $name"
    note "\$ $*"
    note "started $(date -u +%Y-%m-%dT%H:%M:%SZ)"
    begin=$(date +%s)
    rc_file=$out/.rc
    { rc=0; "$@" 2>&1 || rc=$?; printf '%s\n' "$rc" > "$rc_file"; } | tee -a "$transcript"
    rc=$(cat "$rc_file")
    rm -f "$rc_file"
    elapsed=$(($(date +%s) - begin))
    note "exit $rc after $elapsed s"
    printf '%s\texit %s\t%s s\n' "$name" "$rc" "$elapsed" >> "$summary"
    [ "$rc" -eq 0 ] || exit "$rc"
}

remote() {
    ssh -n -o BatchMode=yes -o ConnectTimeout=30 -o ServerAliveInterval=30 -o ServerAliveCountMax=6 -- "$host" "$@"
}

local_ssh() {
    command -v ssh
    ssh -V 2>&1
}

sha256_of_rattle_anything() {
    sha256 < "$scratch/bin/rattle-anything"
}

note "rattle-anything real-worker demo, $(date -u +%Y-%m-%dT%H:%M:%SZ)"
note "worker: $host (profile $profile)"
cd "$root"
step "rattle-anything source" git log -1 --format='commit %H%n%s'
step "rattle-anything tree state" git status --porcelain --untracked-files=no
step "build" cargo build --locked -q
# Cargo names the binary it built, whatever target-dir or build target its config sets. It runs
# from a folder on PATH, so no command shows where this repository is.
built=$(cargo build --locked -q --message-format=json | sed -n 's/.*"executable":"\([^"]*\)".*/\1/p')
if [ -z "$built" ] || [ "$(printf '%s\n' "$built" | wc -l)" -ne 1 ] || [ ! -x "$built" ]; then
    note "cargo did not name exactly one rattle-anything binary"
    exit 1
fi
mkdir "$scratch/bin"
cp "$built" "$scratch/bin/rattle-anything"
PATH=$scratch/bin:$PATH
export PATH
step "version" rattle-anything --version
step "binary" sha256_of_rattle_anything
step "local ssh" local_ssh

# The worker's marker, in the login's home, names the revision and compiler it set up; both are
# pinned in the profile.
step "worker marker" remote cat bootstrap.DONE
marker=$(remote cat bootstrap.DONE)
field() {
    printf '%s\n' "$marker" | sed -n "s/^$1=//p" | head -n 1
}
worker_rev=$(field rev)
worker_sha=$(field compiler_sha256)
rattle_root=$(field rattle_root)
workdir=$(field workdir)
case $worker_rev in
    *[!0-9a-f]* | '') bad_rev=1 ;;
    *) bad_rev=$(( ${#worker_rev} != 40 && ${#worker_rev} != 64 )) ;;
esac
case $worker_sha in
    *[!0-9a-f]* | '') bad_sha=1 ;;
    *) bad_sha=$(( ${#worker_sha} != 64 )) ;;
esac
if [ "$bad_rev" -ne 0 ] || [ "$bad_sha" -ne 0 ]; then
    note "the worker's bootstrap.DONE has no full revision or compiler sha256"
    exit 1
fi
for path in "$rattle_root" "$workdir"; do
    case $path in
        /*) ;;
        *) note "the worker's bootstrap.DONE has no absolute rattle_root and workdir"; exit 1 ;;
    esac
    case $path in
        *[!A-Za-z0-9._/-]* | *..*) note "the worker's bootstrap.DONE has a path outside [A-Za-z0-9._/-]: $path"; exit 1 ;;
    esac
done
if [ -n "$rev" ] && [ "$rev" != "$worker_rev" ]; then
    note "the worker is at Rattle $worker_rev, not $rev"
    exit 1
fi
if [ -n "$sha" ] && [ "$sha" != "$worker_sha" ]; then
    note "the worker's compiler has sha256 $worker_sha, not $sha"
    exit 1
fi
# shellcheck disable=SC2016
step "worker facts" remote 'uname -srm; . /etc/os-release && echo "$PRETTY_NAME"
echo "cores $(nproc)"; grep -E "^(MemTotal|SwapTotal):" /proc/meminfo
grep -m 1 "^model name" /proc/cpuinfo
df -h "$HOME" | tail -n 1
cd '"$rattle_root"' && bazel --version && git rev-parse HEAD &&
echo "untracked or changed files: $(git -C "$(git rev-parse --show-toplevel)" status --porcelain --untracked-files=all | wc -l)" &&
sha256sum build/rattle'

mkdir -p "$out/project/original" "$out/project/rattle/port/src"
cp "examples/$example/rattle-anything.toml" "$out/project/"
cp -R "examples/$example/original/." "$out/project/original/"
cp -R "examples/$example/rattle/port/src/." "$out/project/rattle/port/src/"
cat >> "$out/project/rattle-anything.toml" << EOF

[workers.$profile]
kind = "ssh"
host = "$host"
rattle_root = "$rattle_root"
workdir = "$workdir"
rattle_rev = "$worker_rev"
rattle_sha256 = "$worker_sha"
build_timeout_s = 7200
EOF
cd "$out"
step "project manifest" cat project/rattle-anything.toml

run() {
    step "$1" rattle-anything -C project --worker "$profile" "$@"
}
run doctor
run record
run scaffold
run compare
run infer
run accept --all
run prove
note ""
note "gate builds the proved harness again, then replays the recorded and held-out inputs on the worker;"
note "the replay sends many inputs per round trip and takes seconds to a few minutes."
run gate
