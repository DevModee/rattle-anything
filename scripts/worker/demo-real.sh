#!/bin/sh
# Runs the max(u8, u8) example end to end against a real Rattle worker and keeps every command,
# its output and exit code as evidence. Run it on your own machine, from anywhere in this
# repository, once the worker shows ~/bootstrap.DONE:
#
#   scripts/worker/demo-real.sh [--out DIR] [--rev REV] [--sha256 SHA] LOGIN@HOST
#
# It writes a [workers.hetzner] profile into a copy of examples/max, so `--worker hetzner` picks
# it over RATTLE_ANYTHING_WORKER and any user configuration, runs doctor, record, scaffold,
# compare, infer, accept --all, prove and gate, and stops at the first command that fails. Outputs
# are saved as printed; nothing is rewritten afterwards. The folder ends with SHA256SUMS.
set -eu

usage() {
    printf '%s\n' "usage: $0 [--out DIR] [--rev REV] [--sha256 SHA] LOGIN@HOST" >&2
    exit 2
}

root=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
out= rev= sha= host=
while [ $# -gt 0 ]; do
    case $1 in
        --out) [ $# -ge 2 ] || usage; out=$2; shift 2 ;;
        --rev) [ $# -ge 2 ] || usage; rev=$2; shift 2 ;;
        --sha256) [ $# -ge 2 ] || usage; sha=$2; shift 2 ;;
        -*) usage ;;
        *) [ -z "$host" ] || usage; host=$1; shift ;;
    esac
done
[ -n "$host" ] || usage
case $host in
    -* | *[!A-Za-z0-9._@-]*) printf '%s\n' "host must match [A-Za-z0-9._@-]+" >&2; exit 2 ;;
esac
profile=hetzner
remote_home=/home/rattle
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

note() {
    printf '%s\n' "$*" | tee -a "$transcript"
}

finish() {
    status=$?
    if [ "$status" -eq 0 ]; then
        note "== demo finished: every step exited 0"
    else
        note "== demo stopped with exit $status; see the last step above"
    fi
    (cd "$out" && find . -type f ! -name SHA256SUMS | LC_ALL=C sort | sed 's|^\./||' |
        while IFS= read -r file; do shasum -a 256 "$file"; done > SHA256SUMS) || true
    printf '%s\n' "evidence: $out"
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
    ssh -o BatchMode=yes -o ConnectTimeout=30 -- "$host" "$@"
}

note "rattle-anything real-worker demo, $(date -u +%Y-%m-%dT%H:%M:%SZ)"
note "worker: $host (profile $profile)"
step "rattle-anything source" git -C "$root" log -1 --format='commit %H%n%s'
step "rattle-anything tree state" git -C "$root" status --porcelain --untracked-files=no
step "build" cargo build --locked --manifest-path "$root/Cargo.toml"
# Cargo picks the binary, whatever target-dir or build target its config sets.
rattle_anything() {
    cargo run -q --locked --manifest-path "$root/Cargo.toml" -- "$@"
}
step "version" rattle_anything --version

# The worker's marker names the revision and compiler it set up; both are pinned in the profile.
step "worker marker" remote cat "$remote_home/bootstrap.DONE"
marker=$(remote cat "$remote_home/bootstrap.DONE")
field() {
    printf '%s\n' "$marker" | sed -n "s/^$1=//p" | head -n 1
}
worker_rev=$(field rev)
worker_sha=$(field compiler_sha256)
rattle_root=$(field rattle_root)
workdir=$(field workdir)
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
cd "$HOME/rattle/rattle" && bazel --version && git rev-parse HEAD &&
echo "untracked or changed files: $(git -C .. status --porcelain --untracked-files=all | wc -l)" &&
sha256sum build/rattle'

project=$out/project
mkdir -p "$project/original" "$project/rattle/port/src"
cp "$root/examples/max/rattle-anything.toml" "$project/"
cp "$root/examples/max/original/max.py" "$project/original/"
cp "$root/examples/max/rattle/port/src/lib.rt" "$project/rattle/port/src/"
cat >> "$project/rattle-anything.toml" << EOF

[workers.$profile]
kind = "ssh"
host = "$host"
rattle_root = "$rattle_root"
workdir = "$workdir"
rattle_rev = "$worker_rev"
rattle_sha256 = "$worker_sha"
build_timeout_s = 7200
EOF
step "project manifest" cat "$project/rattle-anything.toml"

cd "$out"
run() {
    step "$1" rattle_anything -C project --worker "$profile" "$@"
}
run doctor
run record
run scaffold
run compare
run infer
run accept --all
run prove
run gate
