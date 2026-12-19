# What the statuses mean

Reports carry two separate statuses.

## behavior

- `pass`: the port matched the original on every recorded case and every held-out input that was checked, under the outcome matrix. This is testing, not proof. Held-out coverage is exhaustive only when the domain is at most 2^20 inputs.
- `fail`: some input disagreed.

## verification

- `proved`: a full proved `//harness:harness` build succeeded on a local or ssh worker that passed the `doctor` checks just before it, with the Rattle checkout at the full commit hash in `rattle_rev`, and left the harness binary behind. From a plain `gate`, it also means the recording and sources checks passed, the contracts are frozen and that binary was the one replayed; only then does it mean Rattle proved the accepted contracts for the port. `compare --proved` and `prove` print `proved` for the build alone, without those conditions, and only when at least one accepted clause exists.
- `built`: as `proved`, but no clause was accepted, so there was nothing to prove. Printed as `BUILT — no accepted clause, nothing was proved`.
- `trial`: `prove --only` ran a development target. Printed as `TRIAL — no verdict`, and on the fake also `SIMULATED — nothing was proved`.
- `simulated`: the fake toolchain was used, whether or not its build succeeded, or `gate --simulated` was requested (on any worker). Printed as `SIMULATED — nothing was proved`. `gate --simulated` writes no status.
- `unproved`: a real worker ran an unproved build, as `compare` without `--proved` does. Printed as `UNPROVED — no proof was attempted`.
- `failed`: a proved build was requested and did not succeed on a real worker.

## Never claimed

- That a proved contract is equivalent to the original function. Every report prints `not proved: equivalence with the original`.
- That recorded cases establish a contract. They only suggest candidates; a human accepts them.
- That the fake toolchain proved anything.
- That Rattle's frontend is sound. It is trusted and has known holes; see upstream's [threat model](https://github.com/anthropics/rattle/blob/main/rattle/docs/THREAT_MODEL.md).
- That inference is complete, or that a clause is strong. Each clause shows its support count, and pinning (recorded inputs where the accepted clauses admit exactly one result) is reported; hand-written clauses are `opaque`.
- With `checked = take`, that proofs were rechecked here; the verdict states the mode.
- That the worker is honest. The `doctor` checks and the build run on the worker and trust what it reports. The gate's verdict line names the worker, where it was configured (a project's own `[worker]` outranks the user config) and the Rattle revision, so check them.
- Total correctness. An accepted `ensures` holds only if the function returns; the port template sets neither `#![total]` nor `#![never_panics]`, so a proved port may still panic or loop on inputs the gate never sampled.
- That a `proved` label in `contracts.toml` is authentic. It is bound to a hash of `rattle/port/` and drops to `accepted` when the port changes, but anyone who edits the file can write it. The gate's verdict never reads it.
