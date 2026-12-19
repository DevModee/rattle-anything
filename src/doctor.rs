//! Tool and worker diagnostics.

use std::path::Path;
use std::process::{Command, Output};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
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
else
    printf 'revision\t\n'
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
    } else {
        EXIT_WORKER
    })
}

/// Runs the doctor's worker checks before a proved build and returns the Rattle revision.
///
/// A proved build needs `rattle_rev` set to the full commit hash of the checkout, and every
/// check (x86-64 Linux with AVX2, RAM, Bazel, revision) to pass. Failed checks are reported
/// as [`WorkerUnavailable`].
pub(crate) fn preflight(config: &WorkerConfig) -> Result<String> {
    let pin = config
        .rattle_rev
        .as_deref()
        .context("a proved build needs rattle_rev, the full commit hash of the Rattle checkout")?;
    ensure!(
        matches!(pin.len(), 40 | 64) && pin.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "a proved build needs rattle_rev as a full 40- or 64-digit commit hash, got {pin:?}"
    );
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
    let expected = config.rattle_rev.as_deref();
    let revision_ok = !revision.is_empty()
        && expected.is_none_or(|pin| {
            pin == revision
                || (pin.len() >= 7
                    && pin.bytes().all(|byte| byte.is_ascii_hexdigit())
                    && revision.starts_with(pin))
        });
    let revision_detail = if revision.is_empty() {
        "Rattle checkout or Git revision unavailable".to_owned()
    } else if let Some(pin) = expected.filter(|_| !revision_ok) {
        format!("expected {pin}, found {revision}")
    } else {
        revision.to_owned()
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
    ]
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
avx2=yes ram=33554432 bazel='bazel 9.3.1' revision=abcdef123456
case "$W06_SSH_SCENARIO" in
  avx2) avx2=no ;;
  ram) ram=1024 ;;
  ram16) ram=16303000 ;;
  bazel) bazel= ;;
  revision) revision=badf00d12345 ;;
esac
printf 'avx2\t%s\nram\t%s\nbazel\t%s\nrevision\t%s\n' "$avx2" "$ram" "$bazel" "$revision"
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
rattle_rev = "abcdef123456"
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
                "expected abcdef123456",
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
