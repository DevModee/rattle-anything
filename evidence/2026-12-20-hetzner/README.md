# Real Rattle runs, 2026-12-20

Each folder is the untouched output of

```sh
scripts/worker/demo-real.sh --out DIR --example NAME rattle-worker
```

run from rattle-anything commit `1e88aca` with a clean tree, against a temporary Hetzner worker.
`transcript.txt` has every command, its output and exit code, `summary.txt` the exit code and time
of each step, and `SHA256SUMS` covers every other file. Check a folder with
`shasum -a 256 -c SHA256SUMS` (or `sha256sum -c SHA256SUMS`).

## Worker

- Hetzner CCX43: 16 dedicated AMD EPYC-Milan cores, 61 GiB RAM, no swap, Ubuntu 24.04.5, Linux 6.8.
- Rattle `3237c1496bb7566637d2bacf51c67d8c984d4e56`, Bazel 9.3.1, a clean checkout.
- `build/rattle` bootstrapped on the worker from that commit: sha256
  `f33002fbf311d44a0c1d4df229dbcbed5bdb06e401a992fb12f615fdc35747e0`. The bootstrap took 2 h 32 min,
  and the first proved build about 3.5 min. These runs came after it, so Bazel reused its cache
  and each took about a minute.
- Set up with `scripts/worker/hetzner-cloud-init.yaml`; see `docs/worker-setup.md`. The server was
  deleted afterwards.

## Results

| Example | Signature | Accepted clauses, all `[proved]` | Gate replay |
|---|---|---|---|
| [`max`](max/transcript.txt) | `(u8, u8) -> u8` | `result ≡ max x y`, `x ≤ result`, `y ≤ result`, `result ≡ x ⊎ result ≡ y` | 256 recorded + 65,280 held-out: every input in the domain |
| [`max64`](max64/transcript.txt) | `(u64, u64) -> u64` | the same four | 256 recorded + 10,000 held-out (random seed, boundaries and ±1) |
| [`div`](div/transcript.txt) | `(u8, u8) -> u8` | `requires { y ≢ 0 }`, `ensures { result ≤ x }` | 256 recorded + 65,280 held-out: every input in the domain, `y = 0` included |

Every run ends with `behavior: pass`, `verification: proved` and
`not proved: equivalence with the original`.

What this does and does not show:

- Rattle proved the accepted clauses for the port, and the gate replayed the proved binary
  against the original Python. A proved `ensures` is partial correctness: it holds whenever the
  port returns.
- For `max` and `div` the replay covers all 65,536 inputs, so on this build the port and the
  original agree everywhere. For `max64` it is a sample of 2^128 inputs; the proof covers the
  clauses, not equivalence.
- `div`'s clauses are weak: they pin the result on 7 of 250 recorded non-error cases. The gate
  reports that number. A stronger clause such as `result ≡ x / y` is outside `infer`'s templates.
- The verdict trusts what the worker reports. The transcript names the worker, the Rattle commit
  and the compiler's sha256 so a reader can check them.
