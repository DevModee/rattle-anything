---
name: rattle-anything
description: Drive the rattle-anything workflow to port a pure function to Rattle, compare it against the original, infer and accept contracts, and gate the result honestly. Use when asked to port, compare or prove a small pure function with rattle-anything.
---

# rattle-anything

Unofficial; not affiliated with or endorsed by Anthropic. This skill drives the `rattle-anything` CLI. For writing Rattle itself, use Rattle's own skills: https://github.com/anthropics/rattle/tree/main/skills. Nothing is copied from them here.

## Workflow

1. `rattle-anything doctor` to see what is available.
2. `rattle-anything init <dir> --lang python --file <file> --fn <name> --sig "(x: u8, y: u8) -> u8"`.
3. `rattle-anything -C <dir> record`, then `scaffold`.
4. Write the port in `<dir>/rattle/port/src/lib.rt` by hand, without clauses.
5. `compare`, then `infer`.
6. Show the candidates to the user. Run `accept <id...>` only for ids the user approves.
7. `prove`, then `gate` (or `gate --simulated` without a real worker).

Run every step after `init <dir>` with `-C <dir>`. Without a configured worker, `doctor`, `compare` and `gate` exit 2; add `--worker fake` (or set `[worker] kind = "fake"` in `<dir>/rattle-anything.toml`) to run the pipeline on the fake toolchain. Everything it reports is SIMULATED.

Add `--json` for machine-readable output. Exit codes: 0 pass, 1 check failed, 2 usage or config, 3 worker unavailable.

## Rules

- Never weaken, delete or edit an accepted contract, `contracts.toml`, `cases.jsonl`, the lock, the original, or generated files to make a gate pass. If a check fails, fix the port or report the failure.
- Never hard-code recorded answers in the port; the `tables` and `held-out` checks exist to catch this.
- Never claim a function is proved without a real `verification: proved` verdict from a plain `gate` on a real worker. `SIMULATED` and `TRIAL` are not proved.
- Never say a proved contract means the port is equivalent to the original.
- Report open goals from `prove` as they are; do not invent proofs.
- Use a disposable worker and keep secrets off it.
