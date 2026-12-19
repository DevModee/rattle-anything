# Contributing

Thanks for helping. Issues and pull requests are welcome.

## Before you open a pull request

Run the same checks as CI:

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo run -q --locked -- selftest
sh scripts/demo-fake.sh
sh scripts/check-notices.sh
```

The fake toolchain must never report `proved`. A change that lets a cheat in `examples/cheats/` pass the gate is a bug, even if the tests stay green.

## Licensing

By contributing, you agree that your contribution is licensed under the MIT License (see [LICENSE](LICENSE)), the same as the rest of the project.

If you adapt code from another project, add a header naming the source and its license, and list it in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md). `scripts/check-notices.sh` enforces this.
