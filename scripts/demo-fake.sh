#!/bin/sh
set -eu
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"
cargo build --locked
binary="${CARGO_TARGET_DIR:-$root/target}/debug/rattle-anything"
case "$binary" in /*) ;; *) binary="$root/$binary" ;; esac
project=$(mktemp -d "${TMPDIR:-/tmp}/rattle-demo.XXXXXX")
trap 'rm -rf "$project"' 0
trap 'exit 1' HUP INT TERM
"$binary" init "$project" --lang python --file original/max.py --fn max --sig '(x: u8, y: u8) -> u8' --worker fake
mkdir -p "$project/original" "$project/rattle/port/src"
cp "$root/examples/max/original/max.py" "$project/original/max.py"
cp "$root/examples/max/rattle/port/src/lib.rt" "$project/rattle/port/src/lib.rt"
for command in record scaffold compare infer; do
    "$binary" -C "$project" --worker fake "$command"
done
"$binary" -C "$project" --worker fake accept --all
"$binary" -C "$project" --worker fake gate --simulated
