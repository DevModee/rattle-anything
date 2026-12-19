# What the statuses mean

Reports carry two separate statuses.

## behavior

- `pass`: the port matched the original on every recorded case and every held-out input that was checked, under the outcome matrix. This is testing, not proof. Held-out coverage is exhaustive only when the domain is at most 2^20 inputs.
- `fail`: some input disagreed.

## verification

- `proved`: a full proved `//harness:harness` build on a real worker succeeded, the contracts are frozen, and that binary was the one replayed. It means Rattle proved the accepted contracts for the port.
- `trial`: `prove --only` ran a development target. Printed as `TRIAL — no verdict`.
- `simulated`: the fake toolchain was used. Printed as `SIMULATED — nothing was proved`. `gate --simulated` writes no status.
- `failed`: the proved build did not succeed.

## Never claimed

- That a proved contract is equivalent to the original function. Every report prints `not proved: equivalence with the original`.
- That recorded cases establish a contract. They only suggest candidates; a human accepts them.
- That the fake toolchain proved anything.
- That Rattle's frontend is sound. It is trusted and has known holes; see upstream's [threat model](https://github.com/anthropics/rattle/blob/main/rattle/docs/THREAT_MODEL.md).
- That inference is complete, or that a clause is strong. Each clause shows its support count, and pinning (recorded inputs where the accepted clauses admit exactly one result) is reported; hand-written clauses are `opaque`.
- With `checked = take`, that proofs were rechecked here; the verdict states the mode.
