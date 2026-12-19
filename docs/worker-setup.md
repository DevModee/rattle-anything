# Worker setup

Proofs need a real Rattle build. Without one, only the fake toolchain is available and everything is SIMULATED.

## Requirements

- x86-64 Linux with AVX2 and the rest of x86-64-v3 (AVX, BMI1, BMI2, F16C, FMA, LZCNT, MOVBE, XSAVE), which Rattle's code generator assumes and nothing checks at run time.
- About 10 GB of free disk under `workdir`, network access, `gcc`, `git`, `flock`, `nproc`, `sha256sum`, `tar` and `realpath`, and [Bazelisk](https://github.com/bazelbuild/bazelisk) installed as `bazel`, so the Bazel 9.3.1 that Rattle's `.bazelversion` names is the one that runs.
- Rattle's build assumes 12 cores; fewer work, only more slowly.
- 16 GiB RAM to run builds; 32 GiB and roughly 4-6 hours to bootstrap Rattle. See [Rattle's README](https://github.com/anthropics/rattle/blob/main/rattle/README.md) for the authoritative requirements.
- A checkout of Rattle on the worker. `rattle_root` is the folder containing Rattle's `MODULE.bazel`: in Rattle's repository that is its `rattle` folder (for example `/home/rattle/rattle/rattle`), which reads `antt` and `x86-model` beside it. `rattle_root` must be the top level of a Git checkout or that `rattle` folder. A proved build needs the whole checkout clean: `git status --porcelain --untracked-files=all`, run at its top level, must print nothing, so the pinned revision names every checked-in build input. Ignored files, such as the bootstrapped `build/rattle` and `user.bazelrc`, are not covered by the revision: a proved build records the compiler's sha256 (pin it with `rattle_sha256`), and refuses a `user.bazelrc` with a line naming `//bazel:` (Rattle's flags, which can swap the compiler), `override_module`, `override_repository` or `registry`. With `checked = "take"`, it also records one sha256 over `build/checked/*.tar`.

## Safety

Use a disposable machine. Unproved builds can corrupt memory, and the worker runs code from your project. Never put secrets on it. The original function and expected answers stay on your machine; only Rattle builds, port runs and verdicts are remote.

Staging tars an allowlist of regular files, checks the sha256 remotely and unpacks into a new read-only `workdir/<project>-<sha>-<nonce>/`, used once.

## Configuration

A `[worker]` table in `rattle-anything.toml`, or in `~/.config/rattle-anything/config.toml`:

```toml
[worker]
kind = "ssh"
host = "builder"
rattle_root = "/home/build/rattle/rattle"
workdir = "/home/build/work"
rattle_rev = "<full 40- or 64-digit commit hash>"
# rattle_sha256 = "<sha256 of build/rattle, as doctor prints it>"
timeout_s = 300
build_timeout_s = 3600
checked = "off"
```

| Field | Meaning |
| --- | --- |
| `kind` | `ssh`, `local` or `fake` |
| `host` | ssh host, optionally with login name |
| `rattle_root` | folder holding Rattle's `MODULE.bazel` |
| `workdir` | directory for staged builds |
| `rattle_rev` | full 40- or 64-digit commit hash of the Rattle checkout, compared ignoring case; required for a proved build, which runs the `doctor` checks first and refuses on any failure, a different revision or a dirty checkout. Missing or abbreviated, `gate`, `prove`, `compare --proved` and `doctor` exit 2 before anything is staged |
| `rattle_sha256` | optional sha256 of the bootstrapped `build/rattle`. The revision does not cover that file, since Git ignores it; `doctor` prints its digest and a proved build records it in `contracts.toml` and the gate's verdict line. Set, a different compiler fails the checks |
| `timeout_s` | timeout in seconds of the checks, staging and replay, default 300, at most 86400; a replayed case gets at most 10 s |
| `build_timeout_s` | timeout in seconds of one Bazel build or trial, default 3600, at most 86400. The first build on a worker compiles AnTT and checks Rattle's logic and standard library, about 5 minutes on 12 cores by Rattle's own estimate, before it gets to the port |
| `checked` | `off` (default) or `take`; `take` trusts prechecked proofs and the verdict says so |

Paths must be absolute, match `[A-Za-z0-9._/-]` and contain no `..`; staged paths must also resolve under `workdir`, while `rattle_root` may live elsewhere. For ssh, `host`, `rattle_root` and `workdir` are required; for local, `rattle_root` is required and `workdir` defaults to the system temporary directory. Without a `workdir`, the local Bazel disk cache is `rattle-anything-disk-cache-UID` there; it is created `0700`, and a cache you do not own or that others can write is refused.

### Build caches

Every staged build gets a fresh Bazel output base, deleted with the stage, but they all share one Bazel disk cache under `workdir` (`rattle-anything-disk-cache`), so AnTT's compilation and the checks of Rattle's logic and standard library are paid once per worker; later builds still start a Bazel server and analyze. A trial (`prove --only`) also keeps AnTT's cache for each project in `workdir/rattle-anything-dev-state/dev-<project>/`, created `0700` and passed to Rattle's `.dev` target as `RATTLE_DEV_STATE`, so later trials skip what has not changed. No build reads that cache, so no verdict rests on it.

To warm a new worker before the first real build, run any proved build, for example `rattle-anything prove` on the `examples/max` copy that `scripts/worker/demo-real.sh` makes.

### Named profiles

Either file may also hold `[workers.NAME]` tables with the same fields. The backend names `ssh`, `local` and `fake` are reserved: a `[workers.fake]` (or `local`, `ssh`) table is rejected, so `--worker fake` always means the fake toolchain. For example:

```toml
[workers.fast]
kind = "local"
rattle_root = "/home/build/rattle/rattle"
workdir = "/home/build/work"
```

### Selecting a worker

`--worker` and `RATTLE_ANYTHING_WORKER` take a name. A name selects the `[workers.NAME]` profile from the project file, then the user file. If no profile has that name and it is a backend name (`ssh`, `local` or `fake`), it selects a `[worker]` table of that kind, or that backend with default settings (a `local` worker has none that work, since it needs `rattle_root`). Any other name fails with `unknown worker`. The ssh `host` is not a worker name. `--worker fake` needs no configuration and runs the fake toolchain.

### Precedence

`--worker` > `RATTLE_ANYTHING_WORKER` > project config > user config. An empty `RATTLE_ANYTHING_WORKER` counts as unset. With no name and no `[worker]` table, commands that need a worker exit 2.

## Check it

```sh
rattle-anything doctor
```

`doctor` names the worker, how it was selected and the file that defined it, then checks local tools and the worker: reachability, an x86-64-v3 CPU, RAM, cores (a warning only), the tools above, 10 GB free under `workdir`, `bazel --version` run in `rattle_root` printing `bazel 9.3.1`, the Rattle revision against `rattle_rev`, a clean checkout whose top level, or its `rattle` folder, is `rattle_root`, and the bootstrapped compiler `build/rattle`, whose sha256 it prints. With `checked = "take"` it also needs `build/checked/*.tar` and prints how many there are and one sha256 over them. A failed check exits 3; a missing or abbreviated `rattle_rev` exits 2.

A build is the port's failure only when Bazel exits 1, a failed target. Any other Bazel exit code (a bad command line, an interruption, running out of memory, an environment or internal error), a build stopped by a signal, and a missing input file such as an absent `build/rattle` exit 3 instead, and `prove` leaves `contracts.toml` as it was.
