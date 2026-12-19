# AGENTS.md

Notes for coding agents working on this repository.

- Language: Rust (edition 2024). Tests also need `python3` and `rustc` on `PATH`.
- Before committing, run every gate CI runs:

  ```sh
  cargo fmt --all -- --check
  cargo clippy --locked --all-targets -- -D warnings
  cargo test --locked
  cargo run -q --locked -- selftest
  sh scripts/demo-fake.sh
  sh scripts/check-notices.sh
  ```

- The fake toolchain must never report `proved`, and every cheat in `examples/cheats/` must keep failing the gate. Weakening either is a bug even when tests pass.
- Code adapted from another project needs a header naming its source and license, plus a row in `THIRD_PARTY_NOTICES.md`.
- To use the tool rather than change it, see `skills/rattle-anything/SKILL.md` and `llms.txt`.
