#!/bin/sh
# Copies a worker's bootstrapped Rattle compiler, build/rattle, to this machine and checks its
# sha256 against the worker's ~/bootstrap.DONE, so a later worker can restore it instead of
# bootstrapping for hours (see RATTLE_COMPILER_SHA256 in hetzner-cloud-init.yaml):
#
#   scripts/worker/save-compiler.sh LOGIN@HOST DIR
#
# It writes DIR/rattle-REV and DIR/rattle-REV.sha256, in sha256sum's format. Run again after an
# interruption, it checks a copy already saved and writes its .sha256. Upstream trusts a given
# compiler as it is, so keep the copy where only you can change it.
set -eu

fail() {
    printf '%s\n' "$*" >&2
    exit 1
}

[ $# -eq 2 ] || { printf '%s\n' "usage: $0 LOGIN@HOST DIR" >&2; exit 2; }
host=$1
dir=$2
case $host in
    -* | *[!A-Za-z0-9._@-]*) printf '%s\n' "host must match [A-Za-z0-9._@-]+" >&2; exit 2 ;;
esac
if command -v sha256sum > /dev/null 2>&1; then
    digest() { sha256sum | cut -d ' ' -f 1; }
elif command -v shasum > /dev/null 2>&1; then
    digest() { shasum -a 256 | cut -d ' ' -f 1; }
else
    printf '%s\n' "neither sha256sum nor shasum is available" >&2
    exit 2
fi

# The marker is in the login's home, wherever that is.
marker=$(ssh -n -o BatchMode=yes -o ConnectTimeout=30 -- "$host" cat bootstrap.DONE)
field() {
    printf '%s\n' "$marker" | sed -n "s/^$1=//p" | head -n 1
}
rev=$(field rev)
sha=$(field compiler_sha256)
rattle_root=$(field rattle_root)
case $rev in
    *[!0-9a-f]* | '') fail "the worker's bootstrap.DONE has no revision" ;;
esac
[ ${#rev} -eq 40 ] || [ ${#rev} -eq 64 ] || fail "the worker's bootstrap.DONE has no full revision: $rev"
case $sha in
    *[!0-9a-f]* | '') fail "the worker's bootstrap.DONE has no compiler sha256" ;;
esac
[ ${#sha} -eq 64 ] || fail "the worker's bootstrap.DONE has no full compiler sha256: $sha"
case $rattle_root in
    /*) ;;
    *) fail "the worker's bootstrap.DONE has no absolute rattle_root" ;;
esac
case $rattle_root in
    *[!A-Za-z0-9._/-]* | *..*) fail "the worker's rattle_root is outside [A-Za-z0-9._/-]: $rattle_root" ;;
esac

mkdir -p "$dir"
file=$dir/rattle-$rev
trap 'rm -f "$file.part" "$file.sha256.part"' 0
trap 'exit 1' HUP INT TERM

sidecar() {
    printf '%s  %s\n' "$sha" "rattle-$rev" > "$file.sha256.part"
    mv "$file.sha256.part" "$file.sha256"
}

if [ -e "$file" ]; then
    got=$(digest < "$file")
    [ "$got" = "$sha" ] || fail "$file already exists with sha256 $got, but the worker recorded $sha"
    sidecar
    printf '%s\n' "already saved: $file (Rattle $rev, sha256 $sha)"
    exit 0
fi
scp -q -o BatchMode=yes -o ConnectTimeout=30 -- "$host:$rattle_root/build/rattle" "$file.part"
got=$(digest < "$file.part")
[ "$got" = "$sha" ] || fail "the copy has sha256 $got, but the worker recorded $sha"
chmod 755 "$file.part"
mv "$file.part" "$file"
sidecar
printf '%s\n' "saved $file (Rattle $rev, sha256 $sha)"
