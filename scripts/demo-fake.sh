#!/bin/sh
set -eu
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"
cargo build --locked
# Cargo picks the binary, whatever target-dir or build target its config sets.
rattle_anything() {
    cargo run -q --locked --manifest-path "$root/Cargo.toml" -- "$@"
}
project=$(mktemp -d "${TMPDIR:-/tmp}/rattle-demo.XXXXXX")
trap 'rm -rf "$project"' 0
trap 'exit 1' HUP INT TERM
rattle_anything init "$project" --lang python --file original/max.py --fn max --sig '(x: u8, y: u8) -> u8' --worker fake
mkdir -p "$project/original" "$project/rattle/port/src"
cp "$root/examples/max/original/max.py" "$project/original/max.py"
cp "$root/examples/max/rattle/port/src/lib.rt" "$project/rattle/port/src/lib.rt"
for command in record scaffold compare infer; do
    rattle_anything -C "$project" --worker fake "$command"
done
rattle_anything -C "$project" --worker fake accept --all
rattle_anything -C "$project" --worker fake gate --simulated
