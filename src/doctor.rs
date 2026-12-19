//! Tool and worker diagnostics.

use std::path::Path;
use std::process::{Command, Output};
use std::time::Duration;

use anyhow::{Result, bail};
use serde::Serialize;

use crate::cli::{DoctorArgs, EXIT_PASS, EXIT_USAGE, EXIT_WORKER, Global};
use crate::manifest::{WorkerConfig, WorkerKind, load_worker};
use crate::toolchain::{WorkerUnavailable, capture, fake, ssh::Ssh, ssh::shell_quote};

/// Lowest accepted `MemTotal`. The kernel reserves part of installed RAM, so a 16 GiB
/// machine reports roughly 15.5 GiB; 15 GiB accepts it and still refuses an 8 GiB one.
const MIN_RAM_KIB: u64 = 15 * 1024 * 1024;

const WORKER_CHECKS: &str = r#"if test "$(uname -s)" = Linux && test "$(uname -m)" = x86_64 &&
   grep -Eq '^flags[[:space:]]*:.*[[:space:]]avx2([[:space:]]|$)' /proc/cpuinfo; then
    printf 'avx2\tyes\n'
else
    printf 'avx2\tno\n'
fi
ram=$(awk '/^MemTotal:/ { print $2; exit }' /proc/meminfo 2>/dev/null)
printf 'ram\t%s\n' "$ram"
if command -v bazel >/dev/null 2>&1; then
    version=$(bazel --version 2>/dev/null) || version=
    printf 'bazel\t%s\n' "$version"
else
    printf 'bazel\t\n'
fi
if test -n "$rattle_root" && test -f "$rattle_root/MODULE.bazel"; then
    revision=$(git -C "$rattle_root" rev-parse HEAD 2>/dev/null) || revision=
    printf 'revision\t%s\n' "$revision"
    root=$(cd -- "$rattle_root" 2>/dev/null && pwd -P) || root=
    top=$(git -C "$rattle_root" rev-parse --show-toplevel 2>/dev/null) || top=
    if test -n "$top"; then
        top=$(cd -- "$top" 2>/dev/null && pwd -P) || top=
    fi
    # Rattle's module is the `rattle` folder of its repository, which also holds the `antt`
    # and `x86-model` folders the build reads, so the whole checkout must be clean.
    if test -z "$top" || { test "$top" != "$root" && test "$top/rattle" != "$root"; }; then
        printf 'checkout\tneither the top of a Git checkout nor its rattle folder (top level: %s)\n' "${top:-none}"
    elif changes=$(git -C "$top" status --porcelain --untracked-files=all 2>/dev/null); then
        changes=$(printf '%s' "$changes" | head -n 5 | tr '\n' ' ')
        if test -z "$changes"; then
            printf 'checkout\tclean\n'
        else
            printf 'checkout\tmodified or untracked files: %s\n' "$changes"
        fi
    else
        printf 'checkout\tgit status failed\n'
    fi
else
    printf 'revision\t\n'
    printf 'checkout\t\n'
fi"#;

#[derive(Serialize)]
struct Check {
    name: &'static str,
    ok: bool,
    detail: String,
}

impl Check {
    fn new(name: &'static str, ok: bool, detail: impl Into<String>) -> Self {
        Self {
            name,
            ok,
            detail: detail.into(),
        }
    }
}

/// Prints the selected worker and checks that its toolchain is available.
pub fn run(global: &Global, _args: &DoctorArgs) -> Result<i32> {
    let dir = global.dir.as_deref().unwrap_or_else(|| Path::new("."));
    let worker = match load_worker(dir, global.worker.as_deref()) {
        Ok(worker) => worker,
        Err(error) => {
            if global.json {
                println!("{}", serde_json::json!({ "error": format!("{error:#}") }));
            } else {
                eprintln!("error: {error:#}");
            }
            return Ok(EXIT_USAGE);
        }
    };
    let mut checks = Vec::new();
    let config = &worker.config;
    let timeout = Duration::from_secs(config.timeout_s);
    match config.kind {
        WorkerKind::Fake => checks.push(tool("rustc", fake::rustc().arg("--version"), timeout)),
        WorkerKind::Local => {
            let probe = capture(
                Command::new("bash").args(["-c", &probe_script(config)]),
                timeout,
                None,
            );
            checks.extend(worker_checks(probe, config, "local worker"));
        }
        WorkerKind::Ssh => {
            checks.push(tool("tar", Command::new("tar").arg("--version"), timeout));
            let probe = Ssh::new(config)?.probe(&probe_script(config));
            checks.extend(worker_checks(probe, config, "SSH reachability"));
        }
    }
    if global.json {
        println!(
            "{}",
            serde_json::json!({
                "worker": {
                    "name": worker.name,
                    "kind": config.kind,
                    "source": worker.source.to_string(),
                    "file": worker.file,
                    "host": config.host,
                    "rattle_root": config.rattle_root,
                },
                "checks": checks,
            })
        );
    } else {
        println!("{worker}");
        for check in &checks {
            let status = if check.ok { "ok" } else { "failed" };
            println!("{}: {status} ({})", check.name, check.detail);
        }
    }
    Ok(if checks.iter().all(|check| check.ok) {
        EXIT_PASS
    } else if config.kind != WorkerKind::Fake && config.proof_pin().is_err() {
        // A missing or short pin is a configuration error, as in `gate`, `prove` and
        // `compare --proved`.
        EXIT_USAGE
    } else {
        EXIT_WORKER
    })
}

/// Runs the doctor's worker checks before a proved build and returns the Rattle revision.
///
/// A proved build needs `rattle_rev` set to the full commit hash of the checkout, and every
/// check (x86-64 Linux with AVX2, RAM, Bazel, revision, a clean checkout whose top level or
/// `rattle` folder is `rattle_root`) to pass. Failed checks are reported
/// as [`WorkerUnavailable`].
pub(crate) fn preflight(config: &WorkerConfig) -> Result<String> {
    let pin = config.proof_pin()?;
    let timeout = Duration::from_secs(config.timeout_s);
    let probe = match config.kind {
        WorkerKind::Local => capture(
            Command::new("bash").args(["-c", &probe_script(config)]),
            timeout,
            None,
        ),
        WorkerKind::Ssh => Ssh::new(config)?.probe(&probe_script(config)),
        WorkerKind::Fake => bail!("the fake worker cannot run a proved build"),
    };
    let checks = worker_checks(probe, config, "worker probe");
    let failed: Vec<_> = checks
        .iter()
        .filter(|check| !check.ok)
        .map(|check| format!("{}: {}", check.name, check.detail))
        .collect();
    if !failed.is_empty() {
        return Err(WorkerUnavailable(format!(
            "refusing a proved build; the worker fails `rattle-anything doctor`: {}",
            failed.join("; ")
        ))
        .into());
    }
    let revision = checks
        .iter()
        .find(|check| check.name == "Rattle revision")
        .map(|check| check.detail.clone())
        .unwrap_or_default();
    if !revision.eq_ignore_ascii_case(pin) {
        return Err(WorkerUnavailable(format!(
            "refusing a proved build; Rattle checkout is at {revision}, rattle_rev is {pin}"
        ))
        .into());
    }
    Ok(revision)
}

fn tool(name: &'static str, command: &mut Command, timeout: Duration) -> Check {
    match capture(command, timeout, None) {
        Ok(output) if output.status.success() => {
            let version = String::from_utf8_lossy(&output.stdout);
            Check::new(name, true, version.lines().next().unwrap_or("available"))
        }
        Ok(output) => Check::new(
            name,
            false,
            format!(
                "{} {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ),
        Err(error) => Check::new(name, false, format!("{error:#}")),
    }
}

fn probe_script(config: &WorkerConfig) -> String {
    let root = config
        .rattle_root
        .as_deref()
        .and_then(Path::to_str)
        .unwrap_or_default();
    format!("rattle_root={}\n{WORKER_CHECKS}", shell_quote(root))
}

fn worker_checks(
    output: Result<Output>,
    config: &WorkerConfig,
    reachability: &'static str,
) -> Vec<Check> {
    let output = match output {
        Ok(output) if output.status.success() => output,
        Ok(output) => {
            return vec![Check::new(
                reachability,
                false,
                format!(
                    "worker probe exited with {}: {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            )];
        }
        Err(error) => return vec![Check::new(reachability, false, format!("{error:#}"))],
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let field = |key: &str| {
        text.lines()
            .filter_map(|line| line.split_once('\t'))
            .find_map(|(name, value)| (name == key).then_some(value))
            .unwrap_or_default()
    };
    let avx2 = field("avx2") == "yes";
    let ram = field("ram").parse::<u64>().ok();
    let bazel = field("bazel");
    let revision = field("revision");
    // The same rule as `preflight`: a full pin, compared ignoring case.
    let pin = config.proof_pin();
    let revision_ok = !revision.is_empty()
        && pin
            .as_ref()
            .is_ok_and(|pin| revision.eq_ignore_ascii_case(pin));
    let revision_detail = if revision.is_empty() {
        "Rattle checkout or Git revision unavailable".to_owned()
    } else {
        match &pin {
            Err(error) => format!("{error:#}; the checkout is at {revision}"),
            Ok(pin) if !revision_ok => format!("expected {pin}, found {revision}"),
            Ok(_) => revision.to_owned(),
        }
    };
    vec![
        Check::new(reachability, true, "reachable"),
        Check::new(
            "AVX2",
            avx2,
            if avx2 {
                "x86-64 Linux with AVX2"
            } else {
                "requires x86-64 Linux with AVX2"
            },
        ),
        Check::new(
            "RAM",
            ram.is_some_and(|ram| ram >= MIN_RAM_KIB),
            ram.map_or_else(
                || "could not read total memory".to_owned(),
                |ram| {
                    format!(
                        "{:.1} GiB total, 16 GiB required (at least 15 GiB visible)",
                        ram as f64 / (1024.0 * 1024.0)
                    )
                },
            ),
        ),
        Check::new(
            "bazel",
            !bazel.is_empty(),
            if bazel.is_empty() {
                "missing or failed to start"
            } else {
                bazel
            },
        ),
        Check::new("Rattle revision", revision_ok, revision_detail),
        checkout_check(field("checkout")),
    ]
}

// The revision names the checked-in build inputs only for a clean checkout: `rattle_root` is
// its top level or, as in Rattle's repository, its `rattle` folder, and no file anywhere in
// the checkout is modified or untracked. Ignored files, such as `build/rattle`, are not seen.
fn checkout_check(checkout: &str) -> Check {
    match checkout {
        "clean" => Check::new(
            "Rattle checkout",
            true,
            "clean Git checkout holding rattle_root",
        ),
        "" => Check::new("Rattle checkout", false, "Rattle checkout unavailable"),
        detail => Check::new(
            "Rattle checkout",
            false,
            format!(
                "{}; a proved build needs a clean checkout",
                detail.trim_end()
            ),
        ),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    // Run the CLI in a child of the unit test binary so the test can use an
    // isolated environment and check the actual command's exit status.
    #[test]
    fn doctor_child() {
        if let Some(project) = std::env::var_os("W06_DOCTOR_PROJECT") {
            std::process::exit(crate::cli::run_args([
                "rattle-anything".into(),
                "doctor".into(),
                "-C".into(),
                project,
                "--worker".into(),
                "remote".into(),
                "--json".into(),
            ]));
        }
    }

    #[test]
    fn proved_builds_need_a_pinned_revision_and_passing_checks() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::write(root.join("MODULE.bazel"), "").unwrap();
        let mut config = WorkerConfig::new(WorkerKind::Local);
        config.rattle_root = Some(root);
        config.timeout_s = 10;
        let error = preflight(&config).unwrap_err();
        assert!(format!("{error:#}").contains("rattle_rev"), "{error:#}");
        config.rattle_rev = Some("abcdef1".into());
        let error = preflight(&config).unwrap_err();
        assert!(format!("{error:#}").contains("full 40"), "{error:#}");
        // An empty module that is not a Git checkout fails the revision check on any host.
        config.rattle_rev = Some("0".repeat(40));
        let error = preflight(&config).unwrap_err();
        assert!(error.is::<WorkerUnavailable>(), "{error:#}");
        assert!(
            format!("{error:#}").contains("Rattle revision"),
            "{error:#}"
        );
    }

    fn git(top: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args([
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .arg("-C")
            .arg(top)
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    fn checkout(root: &Path) -> (bool, String) {
        let mut config = WorkerConfig::new(WorkerKind::Local);
        config.rattle_root = Some(root.to_owned());
        let probe = capture(
            Command::new("bash").args(["-c", &probe_script(&config)]),
            Duration::from_secs(20),
            None,
        );
        let checks = worker_checks(probe, &config, "local worker");
        let check = checks
            .into_iter()
            .find(|check| check.name == "Rattle checkout")
            .unwrap();
        (check.ok, check.detail)
    }

    // Rattle's repository: the module is `rattle/`, beside the `antt/` and `x86-model/` it reads.
    #[test]
    fn the_rattle_folder_of_a_clean_checkout_is_accepted() {
        let temp = tempfile::tempdir().unwrap();
        let top = temp.path().canonicalize().unwrap().join("checkout");
        let root = top.join("rattle");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(top.join("antt/lib")).unwrap();
        fs::create_dir_all(top.join("x86-model")).unwrap();
        git(&top, &["init", "-q"]);
        fs::write(root.join("MODULE.bazel"), "module(name = 'rattle')\n").unwrap();
        fs::write(root.join(".gitignore"), "/build\n/user.bazelrc\n").unwrap();
        fs::write(top.join("antt/lib/Prelude.antt"), "-- logic\n").unwrap();
        fs::write(top.join("x86-model/model.txt"), "model\n").unwrap();
        git(&top, &["add", "."]);
        git(&top, &["commit", "-q", "-m", "init"]);
        assert!(checkout(&root).0, "{}", checkout(&root).1);
        // Ignored files are the worker's own: its compiler and its options.
        fs::create_dir(root.join("build")).unwrap();
        fs::write(root.join("build/rattle"), "compiler").unwrap();
        fs::write(root.join("user.bazelrc"), "build --jobs=4\n").unwrap();
        assert!(checkout(&root).0, "{}", checkout(&root).1);

        // The top level holds no module, so it is not a Rattle root.
        let (ok, detail) = checkout(&top);
        assert!(!ok && detail.contains("unavailable"), "{detail}");

        // A change outside the module still changes what the build reads.
        fs::write(top.join("antt/lib/Prelude.antt"), "-- edited\n").unwrap();
        let (ok, detail) = checkout(&root);
        assert!(
            !ok && detail.contains("M antt/lib/Prelude.antt"),
            "{detail}"
        );
        git(&top, &["checkout", "-q", "--", "antt/lib/Prelude.antt"]);
        fs::write(top.join("x86-model/extra.txt"), "new\n").unwrap();
        let (ok, detail) = checkout(&root);
        assert!(!ok && detail.contains("?? x86-model/extra.txt"), "{detail}");
        fs::remove_file(top.join("x86-model/extra.txt")).unwrap();

        // Any other folder below the top level is refused.
        fs::create_dir(root.join("nested")).unwrap();
        fs::write(root.join("nested/MODULE.bazel"), "").unwrap();
        let (ok, detail) = checkout(&root.join("nested"));
        assert!(!ok && detail.contains("neither the top"), "{detail}");
    }

    #[test]
    fn a_module_at_the_top_level_must_be_clean() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap().join("rattle");
        fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q"]);
        fs::write(root.join("MODULE.bazel"), "module(name = 'rattle')\n").unwrap();
        git(&root, &["add", "MODULE.bazel"]);
        git(&root, &["commit", "-q", "-m", "init"]);
        assert!(checkout(&root).0, "{}", checkout(&root).1);

        fs::write(root.join("MODULE.bazel"), "module(name = 'other')\n").unwrap();
        let (ok, detail) = checkout(&root);
        assert!(!ok && detail.contains("M MODULE.bazel"), "{detail}");
        git(&root, &["checkout", "-q", "--", "MODULE.bazel"]);

        // An untracked `user.bazelrc` is a change like any other; Rattle's own checkout
        // ignores it.
        fs::write(root.join("user.bazelrc"), "build --jobs=4\n").unwrap();
        let (ok, detail) = checkout(&root);
        assert!(!ok && detail.contains("?? user.bazelrc"), "{detail}");
    }

    #[test]
    fn mock_ssh_reports_each_worker_failure() {
        let temp = tempfile::tempdir().unwrap();
        let script = temp.path().join("mock ssh");
        fs::write(
            &script,
            r#"#!/bin/sh
case "$W06_SSH_SCENARIO" in
  unreachable) echo 'connection refused' >&2; exit 255 ;;
  timeout) exec sleep 8 ;;
esac
avx2=yes ram=33554432 bazel='bazel 9.3.1' revision=ABCDEF1234567890ABCDEF1234567890ABCDEF12
case "$W06_SSH_SCENARIO" in
  avx2) avx2=no ;;
  ram) ram=1024 ;;
  ram16) ram=16303000 ;;
  bazel) bazel= ;;
  revision) revision=badf00d1234567890abcdef1234567890abcdef1 ;;
  dirty) checkout='modified or untracked files:  M MODULE.bazel ' ;;
esac
printf 'avx2\t%s\nram\t%s\nbazel\t%s\nrevision\t%s\ncheckout\t%s\n' \
  "$avx2" "$ram" "$bazel" "$revision" "${checkout:-clean}"
"#,
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            temp.path().join("rattle-anything.toml"),
            r#"
[workers.remote]
kind = "ssh"
host = "host"
rattle_root = "/opt/rattle"
workdir = "/srv/build"
rattle_rev = "abcdef1234567890abcdef1234567890abcdef12"
timeout_s = 1
"#,
        )
        .unwrap();

        for (scenario, exit, failed_check, detail) in [
            ("ok", EXIT_PASS, "", ""),
            (
                "unreachable",
                EXIT_WORKER,
                "SSH reachability",
                "connection refused",
            ),
            ("timeout", EXIT_WORKER, "SSH reachability", "timed out"),
            (
                "avx2",
                EXIT_WORKER,
                "AVX2",
                "requires x86-64 Linux with AVX2",
            ),
            ("ram", EXIT_WORKER, "RAM", "16 GiB required"),
            ("ram16", EXIT_PASS, "", ""),
            ("bazel", EXIT_WORKER, "bazel", "missing"),
            (
                "revision",
                EXIT_WORKER,
                "Rattle revision",
                "expected abcdef1234567890",
            ),
            (
                "dirty",
                EXIT_WORKER,
                "Rattle checkout",
                "M MODULE.bazel; a proved build needs a clean checkout",
            ),
        ] {
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "doctor::tests::doctor_child", "--nocapture"])
                .env("W06_DOCTOR_PROJECT", temp.path())
                .env("W06_SSH_SCENARIO", scenario)
                .env(crate::toolchain::ssh::SSH_ENV, &script)
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(exit), "{scenario}: {output:?}");
            let stdout = String::from_utf8(output.stdout).unwrap();
            let json = stdout.lines().find(|line| line.starts_with('{')).unwrap();
            let report: serde_json::Value = serde_json::from_str(json).unwrap();
            assert_eq!(report["worker"]["name"], "remote");
            assert_eq!(report["worker"]["source"], "--worker");
            let failures: Vec<_> = report["checks"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|check| check["ok"] == false)
                .collect();
            if exit == EXIT_PASS {
                assert!(failures.is_empty());
            } else {
                assert_eq!(failures.len(), 1, "{report}");
                assert_eq!(failures[0]["name"], failed_check);
                assert!(
                    failures[0]["detail"].as_str().unwrap().contains(detail),
                    "{report}"
                );
            }
        }
    }
}
