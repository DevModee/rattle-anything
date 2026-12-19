#!/bin/bash
# Prepares a disposable x86-64 Ubuntu 24.04 server as a rattle-anything worker, then builds Rattle's
# compiler or restores a saved one. hetzner-cloud-init.yaml installs this file and runs it; it is
# safe to run again, for example after a reboot.
#
#   bootstrap-rattle.sh system   as root: preflight, swapfile, Bazelisk, rustup, clone, start the service
#   bootstrap-rattle.sh          as the worker user (the service): checkout check, compiler, first build
#
# Settings come from the environment; a setting the environment lacks comes from
# /etc/rattle-worker.env, which holds plain KEY=value lines (RATTLE_ENV_FILE names another file):
#   RATTLE_REV              full commit of Rattle to check out
#   RATTLE_REPO             Rattle's Git URL
#   RATTLE_USER             the worker's login, which owns the checkout (default rattle)
#   RATTLE_COMPILER_SHA256  restore a saved build/rattle with this sha256 instead of bootstrapping
#   RATTLE_COMPILER_URL     where to download it; unset, wait for ~/restore/rattle to be copied in
#   RESTORE_WAIT_S          how long to wait for that copy (default 7200)
#   SWAP_GB                 swapfile size on machines under 48 GiB of RAM (default 16, 0 for none)
#   DRY_RUN=1               stop before cloning and bootstrapping
#
# Results, in the worker user's home: bootstrap.log, and bootstrap.DONE or bootstrap.FAILED with
# the timings. bootstrap.compiler keeps the sha256 and Rattle revision of a compiler this script
# built or restored; a later run reuses that compiler only for the same revision.
set -euo pipefail

ENV_FILE=${RATTLE_ENV_FILE:-/etc/rattle-worker.env}

# Exports each KEY=value line of the file whose KEY the environment does not set. The file is
# read, not run, and its values are taken as written, as systemd's EnvironmentFile takes them.
load_env_file() {
    local line key
    [ -r "$ENV_FILE" ] || return 0
    while IFS= read -r line || [ -n "$line" ]; do
        [[ $line =~ ^([A-Za-z_][A-Za-z0-9_]*)=(.*)$ ]] || continue
        key=${BASH_REMATCH[1]}
        [ -n "${!key+set}" ] || export "$key=${BASH_REMATCH[2]}"
    done < "$ENV_FILE"
}
load_env_file

RATTLE_REV=${RATTLE_REV:-3237c1496bb7566637d2bacf51c67d8c984d4e56}
RATTLE_REPO=${RATTLE_REPO:-https://github.com/anthropics/rattle.git}
RATTLE_USER=${RATTLE_USER:-rattle}
RATTLE_COMPILER_SHA256=${RATTLE_COMPILER_SHA256:-}
RATTLE_COMPILER_URL=${RATTLE_COMPILER_URL:-}
RESTORE_WAIT_S=${RESTORE_WAIT_S:-7200}
SWAP_GB=${SWAP_GB:-16}
DRY_RUN=${DRY_RUN:-0}
CPUINFO=${CPUINFO:-/proc/cpuinfo}
MEMINFO=${MEMINFO:-/proc/meminfo}

# Pinned downloads, each checked against its sha256 before it runs.
BAZELISK_VERSION=v1.31.0
BAZELISK_SHA256=37c6c243a5a0d2cb6a16a74012c108c47ae9eb5c0455251881e66e7f393a4ce1
RUSTUP_VERSION=1.29.4
RUSTUP_SHA256=dd881cd289f588cae10e098b675fe77e2dc66cba7246a2ef2381f33a0f363c13
# The Bazel that Rattle's .bazelversion names, which Bazelisk downloads and checks against the
# sha256 of the official bazel-9.3.1-linux-x86_64 release file.
BAZEL_VERSION=9.3.1
BAZEL_SHA256=7f775b54bbec487efaf0f49ccda1d2ed02cd34f582edfdd6aeeec76e39ef585c

# The x86-64-v3 features Rattle's code generator assumes, as `rattle-anything doctor` checks them.
CPU_FLAGS="avx avx2 bmi1 bmi2 f16c fma abm movbe xsave"
# MemTotal floors in KiB: the kernel keeps part of the installed RAM.
BOOTSTRAP_RAM_KIB=$((30 * 1024 * 1024))
BUILD_RAM_KIB=$((15 * 1024 * 1024))
SWAP_BELOW_KIB=$((48 * 1024 * 1024))

user_home=$(getent passwd "$RATTLE_USER" | cut -d : -f 6 || true)
home=${user_home:-${HOME:-/root}}
checkout=$home/rattle
rattle_root=$checkout/rattle
workdir=$home/work
done_file=$home/bootstrap.DONE
failed_file=$home/bootstrap.FAILED
compiler_file=$home/bootstrap.compiler
phase=start
part=user
log_hint=$home/bootstrap.log
started=$(date -u +%Y-%m-%dT%H:%M:%SZ)
timings=

say() {
    printf '[%s] %s\n' "$(date -u +%H:%M:%S)" "$*"
}

die() {
    printf '\n==== RATTLE WORKER SETUP FAILED (%s) ====\n%s\n\n' "$phase" "$*" >&2
    exit 1
}

# Writes the FAILED marker on any error, as the owner of the home folder.
on_exit() {
    local status=$?
    if [ "$status" -ne 0 ] && [ -d "$home" ]; then
        {
            echo "status=failed"
            echo "part=$part"
            echo "phase=$phase"
            echo "exit=$status"
            echo "rev=$RATTLE_REV"
            echo "started=$started"
            echo "failed=$(date -u +%Y-%m-%dT%H:%M:%SZ)"
            printf '%s' "$timings"
            echo "log=$log_hint"
        } > "$failed_file.tmp" && mv "$failed_file.tmp" "$failed_file"
        if [ "$(id -u)" -eq 0 ]; then
            chown "$RATTLE_USER:" "$failed_file" 2> /dev/null || true
        fi
    fi
}
trap on_exit EXIT

# timed NAME COMMAND...: runs COMMAND and adds NAME's duration in seconds to the timings.
timed() {
    local name=$1 begin
    shift
    phase=$name
    begin=$(date +%s)
    say "begin $name"
    "$@"
    timings="${timings}seconds_$name=$(($(date +%s) - begin))"$'\n'
    say "end $name after $(($(date +%s) - begin)) s"
}

restoring() {
    [ -n "$RATTLE_COMPILER_SHA256" ]
}

check_settings() {
    [[ $RATTLE_REV =~ ^[0-9a-f]{40}$ ]] || die "RATTLE_REV must be a full 40-digit commit hash, not '$RATTLE_REV'."
    if restoring; then
        [[ $RATTLE_COMPILER_SHA256 =~ ^[0-9a-f]{64}$ ]] || die "RATTLE_COMPILER_SHA256 must be 64 lowercase hex digits."
    fi
    [[ $SWAP_GB =~ ^[0-9]+$ ]] || die "SWAP_GB must be a whole number."
    [[ $RESTORE_WAIT_S =~ ^[0-9]+$ ]] || die "RESTORE_WAIT_S must be a whole number of seconds."
    [ -z "$RATTLE_COMPILER_URL" ] || [[ $RATTLE_COMPILER_URL == https://* ]] ||
        die "RATTLE_COMPILER_URL must be an https URL."
}

preflight() {
    local flags missing= flag ram need
    [ "$(uname -m)" = x86_64 ] || die "Rattle needs x86-64 Linux; this machine is $(uname -m)."
    flags=" $(grep -m 1 '^flags' "$CPUINFO" | cut -d : -f 2 | tr '\t' ' ' || true) "
    for flag in $CPU_FLAGS; do
        [[ $flags == *" $flag "* ]] || missing="$missing $flag"
    done
    [ -z "$missing" ] || die "The CPU lacks x86-64-v3 features Rattle assumes:$missing. Pick another server type."
    ram=$(awk '/^MemTotal:/ { print $2; exit }' "$MEMINFO")
    if restoring; then need=$BUILD_RAM_KIB; else need=$BOOTSTRAP_RAM_KIB; fi
    [ "$ram" -ge "$need" ] || die "MemTotal is $((ram / 1024)) MiB; $( restoring && echo 'builds need 16 GiB' || echo 'bootstrapping needs 32 GiB')."
    say "preflight ok: x86-64-v3, MemTotal $((ram / 1024)) MiB, $(nproc) cores"
}

# Upstream caps only stage 1 at MemAvailable / 4.3 GB parallel jobs, which swap does not change;
# stage 2 is not capped by memory, and its optimizing steps run up to one job per core. One step
# needs about 17 GB by itself, so a swapfile keeps a 32 GB machine from killing it.
add_swap() {
    local ram
    ram=$(awk '/^MemTotal:/ { print $2; exit }' "$MEMINFO")
    if [ "$SWAP_GB" -eq 0 ] || [ "$ram" -ge "$SWAP_BELOW_KIB" ] || restoring; then
        say "no swapfile needed"
        return
    fi
    if swapon --show=NAME --noheadings | grep -qx /swapfile; then
        say "swapfile already on"
        return
    fi
    if [ "$DRY_RUN" = 1 ]; then
        say "DRY_RUN: would add a ${SWAP_GB} GiB /swapfile"
        return
    fi
    [ -f /swapfile ] || fallocate -l "${SWAP_GB}G" /swapfile
    chmod 600 /swapfile
    mkswap /swapfile > /dev/null
    swapon /swapfile
    grep -q '^/swapfile ' /etc/fstab || echo '/swapfile none swap sw 0 0' >> /etc/fstab
    say "added a ${SWAP_GB} GiB swapfile"
}

# sha_of FILE: prints FILE's sha256.
sha_of() {
    sha256sum < "$1" | cut -d ' ' -f 1
}

# fetch URL SHA256 FILE: downloads URL into FILE only if its sha256 is SHA256.
fetch() {
    local tmp
    tmp=$(mktemp)
    curl --proto '=https' --tlsv1.2 -fsSL --retry 5 -o "$tmp" "$1"
    if [ "$(sha_of "$tmp")" != "$2" ]; then
        rm -f "$tmp"
        die "$1 does not have the pinned sha256 $2."
    fi
    install -m 755 "$tmp" "$3"
    rm -f "$tmp"
}

install_bazelisk() {
    if [ -x /usr/local/bin/bazel ] && [ "$(sha_of /usr/local/bin/bazel)" = "$BAZELISK_SHA256" ]; then
        say "Bazelisk $BAZELISK_VERSION already installed"
        return
    fi
    fetch "https://github.com/bazelbuild/bazelisk/releases/download/$BAZELISK_VERSION/bazelisk-linux-amd64" \
        "$BAZELISK_SHA256" /usr/local/bin/bazel
    say "installed Bazelisk $BAZELISK_VERSION as /usr/local/bin/bazel"
}

# Bazelisk reads ~/.bazeliskrc in the service and in ssh sessions alike, so every Bazel it
# downloads for the worker user is checked.
pin_bazel() {
    local tmp
    tmp=$(mktemp)
    printf 'BAZELISK_VERIFY_SHA256=%s\n' "$BAZEL_SHA256" > "$tmp"
    install -m 644 -o "$RATTLE_USER" -g "$(id -gn "$RATTLE_USER")" "$tmp" "$home/.bazeliskrc"
    rm -f "$tmp"
    say "Bazelisk will check Bazel $BAZEL_VERSION against sha256 $BAZEL_SHA256"
}

install_rustup() {
    local init
    if [ -x "$home/.cargo/bin/rustup" ]; then
        say "rustup already installed for $RATTLE_USER"
    else
        init=$(mktemp -d)/rustup-init
        fetch "https://static.rust-lang.org/rustup/archive/$RUSTUP_VERSION/x86_64-unknown-linux-gnu/rustup-init" \
            "$RUSTUP_SHA256" "$init"
        chmod 755 "$(dirname "$init")"
        runuser -u "$RATTLE_USER" -- env HOME="$home" "$init" -y --no-modify-path --profile minimal --default-toolchain none -q
        rm -rf "$(dirname "$init")"
        say "installed rustup $RUSTUP_VERSION for $RATTLE_USER"
    fi
    # The pinned rustup stays the one that runs.
    runuser -u "$RATTLE_USER" -- env HOME="$home" "$home/.cargo/bin/rustup" set auto-self-update disable
}

as_user() {
    runuser -u "$RATTLE_USER" -- env HOME="$home" "$@"
}

clone() {
    if [ -d "$checkout/.git" ] && [ "$(as_user git -C "$checkout" rev-parse HEAD)" = "$RATTLE_REV" ]; then
        say "checkout already at $RATTLE_REV"
        return
    fi
    # A clone that an earlier run left without a commit is redone.
    if [ -d "$checkout/.git" ] && ! as_user git -C "$checkout" rev-parse -q --verify HEAD > /dev/null; then
        rm -rf "$checkout"
    fi
    [ ! -e "$checkout" ] || die "$checkout exists but is not Rattle at $RATTLE_REV; move it away first."
    as_user git init -q "$checkout"
    as_user git -C "$checkout" remote add origin "$RATTLE_REPO"
    if ! as_user git -C "$checkout" fetch -q --depth 1 origin "$RATTLE_REV"; then
        say "shallow fetch by hash refused; fetching the whole history"
        as_user git -C "$checkout" fetch -q origin
    fi
    as_user git -C "$checkout" -c advice.detachedHead=false checkout -q --detach "$RATTLE_REV"
    [ "$(as_user git -C "$checkout" rev-parse HEAD)" = "$RATTLE_REV" ] || die "The checkout is not at $RATTLE_REV."
    say "checked out Rattle $RATTLE_REV"
}

# The unit counts as started once the script runs, so neither `systemctl start` nor booting waits
# hours for the bootstrap; bootstrap.DONE or bootstrap.FAILED says how it ended.
start_service() {
    cat > /etc/systemd/system/rattle-bootstrap.service << EOF
[Unit]
Description=Build or restore Rattle's compiler for rattle-anything
Wants=network-online.target
After=network-online.target

[Service]
Type=exec
User=$RATTLE_USER
EnvironmentFile=$ENV_FILE
Environment=BAZELISK_VERIFY_SHA256=$BAZEL_SHA256
ExecStart=/usr/local/bin/bootstrap-rattle.sh
StandardOutput=append:$home/bootstrap.log
StandardError=append:$home/bootstrap.log

[Install]
WantedBy=multi-user.target
EOF
    systemctl daemon-reload
    systemctl enable rattle-bootstrap.service
    systemctl start --no-block rattle-bootstrap.service
    say "started rattle-bootstrap.service; follow $home/bootstrap.log"
}

# The user data must have given the worker user a public key. The placeholder is spelled in two
# parts here, so replacing it everywhere in hetzner-cloud-init.yaml leaves this check intact.
check_login() {
    local keys=$home/.ssh/authorized_keys
    if grep -qsF '<SSH_PUBLIC''_KEY>' "$keys"; then
        die "$keys still holds the key placeholder, so nobody can log in as $RATTLE_USER. Render the user data with scripts/worker/user-data.sh."
    fi
    grep -qsE '^(ssh-|ecdsa-|sk-)' "$keys" ||
        die "$keys holds no public key, so nobody can log in as $RATTLE_USER. Render the user data with scripts/worker/user-data.sh."
}

system_main() {
    part=system
    # cloud-init keeps the first boot's output; a rerun by hand prints to its terminal.
    log_hint=/var/log/cloud-init-output.log
    [ "$(id -u)" -eq 0 ] || die "'system' runs as root."
    getent passwd "$RATTLE_USER" > /dev/null || die "There is no user $RATTLE_USER."
    rm -f "$failed_file"
    timed settings check_settings
    timed login check_login
    timed preflight preflight
    timed swap add_swap
    timed bazelisk install_bazelisk
    timed bazel_pin pin_bazel
    timed rustup install_rustup
    install -d -m 700 -o "$RATTLE_USER" -g "$(id -gn "$RATTLE_USER")" "$workdir" "$home/restore"
    [ -e "$home/bootstrap.log" ] || install -m 644 -o "$RATTLE_USER" -g "$(id -gn "$RATTLE_USER")" /dev/null "$home/bootstrap.log"
    if [ "$DRY_RUN" = 1 ]; then
        say "DRY_RUN: stopping before the clone and the bootstrap"
        return
    fi
    timed clone clone
    start_service
}

# ---- The worker user's part

check_checkout() {
    local top
    top=$(git -C "$rattle_root" rev-parse --show-toplevel)
    [ "$(git -C "$top" rev-parse HEAD)" = "$RATTLE_REV" ] || die "$top is not at $RATTLE_REV."
    if [ -n "$(git -C "$top" status --porcelain --untracked-files=all)" ]; then
        git -C "$top" status --short --untracked-files=all | head -n 20 >&2
        die "The checkout at $top is not clean, so rattle-anything would refuse every proved build."
    fi
}

compiler_sha() {
    sha_of "$rattle_root/build/rattle"
}

# Records the compiler now in build/rattle as built or restored for RATTLE_REV.
record_compiler() {
    printf '%s %s\n' "$(compiler_sha)" "$RATTLE_REV" > "$compiler_file"
}

# The compiler from an earlier run of this script, if it is still there unchanged, was made
# for RATTLE_REV and, when restoring, is the one asked for.
have_compiler() {
    local sha
    [ -x "$rattle_root/build/rattle" ] && [ -s "$compiler_file" ] || return 1
    sha=$(compiler_sha)
    [ "$(cat "$compiler_file")" = "$sha $RATTLE_REV" ] || return 1
    ! restoring || [ "$sha" = "$RATTLE_COMPILER_SHA256" ]
}

# bootstrap.DONE counts only if it names RATTLE_REV and the compiler now in build/rattle.
done_is_current() {
    [ -f "$done_file" ] && have_compiler &&
        grep -qx "rev=$RATTLE_REV" "$done_file" &&
        grep -qx "compiler_sha256=$(compiler_sha)" "$done_file"
}

bootstrap() {
    # As upstream's README says: AnTT's toolchain, which its rust-toolchain.toml names, needs the
    # musl target, then ./bootstrap.sh. The toolchain is installed first, since newer rustup
    # releases may not install one implicitly.
    (cd "$checkout/antt" && rustup toolchain install && rustup target add x86_64-unknown-linux-musl)
    (cd "$rattle_root" && ./bootstrap.sh)
    record_compiler
}

restore() {
    local saved=$home/restore/rattle deadline
    if [ -n "$RATTLE_COMPILER_URL" ]; then
        # A download is checked once: another file fails now, not after RESTORE_WAIT_S.
        fetch "$RATTLE_COMPILER_URL" "$RATTLE_COMPILER_SHA256" "$saved"
    else
        deadline=$(($(date +%s) + RESTORE_WAIT_S))
        # A copy still arriving has another sha256, so this waits until the whole file is there.
        until [ -f "$saved" ] && [ "$(sha_of "$saved")" = "$RATTLE_COMPILER_SHA256" ]; do
            [ "$(date +%s)" -lt "$deadline" ] || die "No compiler with sha256 $RATTLE_COMPILER_SHA256 at $saved after $RESTORE_WAIT_S s."
            say "waiting for $saved with sha256 $RATTLE_COMPILER_SHA256"
            sleep 30
        done
    fi
    install -D -m 755 "$saved" "$rattle_root/build/rattle"
    [ "$(compiler_sha)" = "$RATTLE_COMPILER_SHA256" ] || die "The installed compiler has another sha256."
    record_compiler
}

# As upstream's README says, the first build checks Rattle's logic and standard library. It proves
# and runs a program that copies its input. Upstream's command leaves the lock file mode at its
# default, which may rewrite MODULE.bazel.lock; error mode reads the checked-in lock file the
# same way but fails instead of writing it, so the checkout stays clean and a stale lock file is
# reported rather than hidden.
first_build() {
    local output
    (cd "$rattle_root" && bazel --version)
    output=$(cd "$rattle_root" && echo hello | bazel run --lockfile_mode=error //tests/programs/cat)
    [ "$output" = hello ] || die "//tests/programs/cat printed '$output', not 'hello'."
    (cd "$rattle_root" && bazel shutdown)
}

user_main() {
    local mode
    export PATH=$home/.cargo/bin:$PATH
    export BAZELISK_VERIFY_SHA256=$BAZEL_SHA256
    if done_is_current; then
        say "already done; see $done_file"
        return
    fi
    rm -f "$failed_file" "$done_file" "$compiler_file.stale"
    if [ -f "$compiler_file" ] && ! have_compiler; then
        # Another revision's or a changed compiler is never reused or stamped with this one.
        mv "$compiler_file" "$compiler_file.stale"
        say "not reusing the compiler from an earlier run; see $compiler_file.stale"
    fi
    say "rattle-anything worker setup at Rattle $RATTLE_REV"
    timed settings check_settings
    timed preflight preflight
    timed checkout check_checkout
    if have_compiler; then
        mode=kept
        say "keeping the compiler from an earlier run"
    elif restoring; then
        mode=restored
        timed restore restore
    else
        mode=bootstrapped
        timed bootstrap bootstrap
    fi
    timed checkout_after check_checkout
    timed first_build first_build
    timed checkout_final check_checkout
    {
        echo "status=done"
        echo "rev=$RATTLE_REV"
        echo "compiler=$mode"
        echo "compiler_sha256=$(compiler_sha)"
        echo "rattle_root=$rattle_root"
        echo "workdir=$workdir"
        echo "started=$started"
        echo "finished=$(date -u +%Y-%m-%dT%H:%M:%SZ)"
        printf '%s' "$timings"
        echo "cores=$(nproc)"
        echo "mem_total_kib=$(awk '/^MemTotal:/ { print $2; exit }' "$MEMINFO")"
    } > "$done_file.tmp"
    mv "$done_file.tmp" "$done_file"
    say "done: $(grep '^compiler_sha256=' "$done_file")"
}

# Sourced, as the tests do, this file only defines its functions.
if [ "${BASH_SOURCE[0]}" = "$0" ]; then
    case "${1:-}" in
        system) system_main ;;
        "") user_main ;;
        *) die "usage: $0 [system]" ;;
    esac
fi
