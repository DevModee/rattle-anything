#!/bin/sh
# Copies a worker's bootstrapped Rattle compiler, build/rattle, to this machine and checks its
# sha256 against the worker's ~/bootstrap.DONE, so a later worker can restore it instead of
# bootstrapping for hours (see RATTLE_COMPILER_SHA256 in hetzner-cloud-init.yaml):
#
#   scripts/worker/save-compiler.sh LOGIN@HOST DIR
#
# It writes DIR/rattle-REV and DIR/rattle-REV.sha256, in sha256sum's format. Upstream trusts a
# given compiler as it is, so keep the copy where only you can change it.
set -eu

[ $# -eq 2 ] || { printf '%s\n' "usage: $0 LOGIN@HOST DIR" >&2; exit 2; }
host=$1
dir=$2
case $host in
    -* | *[!A-Za-z0-9._@-]*) printf '%s\n' "host must match [A-Za-z0-9._@-]+" >&2; exit 2 ;;
esac

marker=$(ssh -o BatchMode=yes -o ConnectTimeout=30 -- "$host" cat /home/rattle/bootstrap.DONE)
field() {
    printf '%s\n' "$marker" | sed -n "s/^$1=//p" | head -n 1
}
rev=$(field rev)
sha=$(field compiler_sha256)
rattle_root=$(field rattle_root)
case $rev$sha in
    *[!0-9a-f]* | '') printf '%s\n' "the worker's bootstrap.DONE has no revision or sha256" >&2; exit 1 ;;
esac

mkdir -p "$dir"
file=$dir/rattle-$rev
if [ -e "$file" ]; then
    printf '%s\n' "$file already exists" >&2
    exit 1
fi
scp -q -o BatchMode=yes -- "$host:$rattle_root/build/rattle" "$file.part"
got=$(shasum -a 256 "$file.part" | cut -d ' ' -f 1)
if [ "$got" != "$sha" ]; then
    rm -f "$file.part"
    printf '%s\n' "the copy has sha256 $got, but the worker recorded $sha" >&2
    exit 1
fi
chmod 755 "$file.part"
mv "$file.part" "$file"
printf '%s  %s\n' "$sha" "rattle-$rev" > "$file.sha256"
printf '%s\n' "saved $file (Rattle $rev, sha256 $sha)"
