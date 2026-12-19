#!/bin/sh
# Prints hetzner-cloud-init.yaml with your ssh public key in place of the key placeholder on its
# ssh_authorized_keys line, and every other line unchanged:
#
#   scripts/worker/user-data.sh KEYFILE > user-data.yaml
#
# KEYFILE must hold exactly one public key line, as ssh-keygen writes it; otherwise this prints
# nothing and exits non-zero. The key goes in YAML single quotes, so any comment is safe.
set -eu

fail() {
    printf '%s\n' "$*" >&2
    exit 1
}

[ $# -eq 1 ] || fail "usage: $0 KEYFILE > user-data.yaml"
keyfile=$1
yaml=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)/hetzner-cloud-init.yaml
[ -f "$keyfile" ] && [ -s "$keyfile" ] || fail "$keyfile is missing or empty."
[ "$(grep -c '' "$keyfile")" -eq 1 ] || fail "$keyfile must hold exactly one line, one public key."
key=$(cat "$keyfile")
printf '%s\n' "$key" |
    grep -Eq '^(ssh-[a-z0-9]+|ecdsa-sha2-nistp[0-9]+|sk-[^ ]+) AAAA[A-Za-z0-9+/]+=*( [^[:cntrl:]]*)?$' ||
    fail "$keyfile does not hold a public key line such as 'ssh-ed25519 <key> <comment>'."
command -v ssh-keygen > /dev/null 2>&1 || fail "ssh-keygen is needed to check $keyfile."
ssh-keygen -l -f "$keyfile" > /dev/null 2>&1 || fail "ssh-keygen does not read $keyfile as a public key."

out=$(mktemp)
trap 'rm -f "$out"' EXIT
# The line must appear exactly once; YAML single quotes double a quote and escape nothing else.
KEY=$key awk '
    $0 == "      - <SSH_PUBLIC_KEY>" {
        key = ENVIRON["KEY"]
        gsub(/\047/, "\047\047", key)
        print "      - \047" key "\047"
        count++
        next
    }
    { print }
    END { if (count != 1) exit 1 }
' "$yaml" > "$out" || fail "$yaml does not have exactly one '      - <SSH_PUBLIC_KEY>' line."
cat "$out"
