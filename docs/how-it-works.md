# How it works

## Pipeline

```text
init -> record -> scaffold -> compare -> infer -> accept -> prove -> gate
```

1. **init** writes `rattle-anything.toml`: language (`python` or `cmd`), source file, function name, signature.
2. **record** runs the original and writes `cases.jsonl` (one line per case: `{"fn","args","ok"}` or `{"fn","args","error"}`) plus a lock holding the sha256 of the cases, original, signature, driver and seed. A crash, timeout or nondeterministic original aborts `record`. Change the original or signature and the lock is stale.
3. **scaffold** generates the `rattle/` workspace (below). It never overwrites without `--force`.
4. You write the port in `rattle/port/src/lib.rt`, with no clauses at first.
5. **compare** replays recorded cases against the port.
6. **infer** mines the recording for candidate clauses and writes `contracts.toml`.
7. **accept** installs chosen candidates into the port, freezes them, and regenerates the guard. It is atomic: a failure leaves files untouched.
8. **prove** runs the proved build on the worker and prints open goals. It never synthesises proofs. `--only PREFIX` is a trial.
9. **gate** runs every check.

## Workspace

`rattle/` holds `MODULE.bazel`, `.bazelrc`, `.bazelversion` and three crates:

- `port/` is yours: `src/**/*.rt`, `specs/**/*.antt`, `proofs/**/*.antt`.
- `guard/` is generated: a wrapper per function that tests the accepted `requires` and returns `None` when it does not hold.
- `harness/` is generated: a `harness` binary (and `harness.fast`, which is not proved). It calls only `guard`, never a function with a `requires` directly.

## Outcome matrix

The original gives `ok` or `error`. The port gives `ok`, `skip` (guard refused), `abort` (a panic, arithmetic overflow included: SIGILL), `overflow` (a stack overflow: SIGTRAP) or `timeout`.

- An `ok` matches an equal `ok`.
- An `error` matches `skip` or `abort`.
- Everything else fails. A `requires` that skips an input where the original returned `ok` therefore fails.

Both kinds of case are counted. A lost worker connection exits 3.

## Gate checks

| Check | What it verifies |
| --- | --- |
| `recording` | The lock still matches cases, original, signature, driver and seed. |
| `held-out` | Inputs never recorded: all of them if the domain is at most 2^20, otherwise seeded, boundary and neighbour values. |
| `tables` | No recorded answers spelled out in the port (at least 3 argument-result pairs or 8 consecutive results). Pairs already in the original are excused. A correct truth table over the whole domain, such as `match (a, b)` over four `bool` pairs, is flagged too unless the original spells the same pairs. |
| `sources` | Everything except your `port/` globs is byte-equal to regenerated output; no stray files (Finder's `.DS_Store` is ignored); the port does not name the recording or use `include!`, `include_bytes!`, `include_str!`, `unsafe` or `extern`. |
| `contracts` | Accepted clauses are verbatim on the one `pub fn NAME` in the port and the stored hashes match. Clauses the port adds on its own, such as a vacuous `requires`, fail here; `compare` installs only accepted clauses in the guard, so it does not see them. |
| `verdict` | A real `proved` build exists, and that binary is the one replayed. |

`gate --simulated` checks behavior only, skips the verdict, prints `SIMULATED — nothing was proved`, and records no status. Plain `gate` needs a real `proved` verdict.
