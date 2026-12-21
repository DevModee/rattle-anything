//! An SSH worker stages a hash-checked snapshot and runs Bazel and the harness remotely.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use anyhow::{Context, Result, ensure};

use super::{
    BAZEL_STARTUP, BAZEL_UNAVAILABLE, BUILD_DEADLINE, BuildMode, BuildReport, COMPILER_CHANGED,
    DEV_STATE, DISK_CACHE, HARNESS_MISSING, PortOutcome, Runtime, Staged, TempDir, Toolchain,
    WORKER_NOTE, WorkerUnavailable, capture, case_timeout, nonce, project_slug, replay, snapshot,
    worker_failure, worker_script_failure,
};
use crate::manifest::{WorkerConfig, WorkerKind, sha256};
use crate::model::ScalarType;

/// Time past `build_timeout_s` the client waits for the worker to stop a build itself.
const BUILD_GRACE: Duration = Duration::from_secs(60);

/// Environment variable that replaces the SSH executable.
pub const SSH_ENV: &str = "RATTLE_ANYTHING_SSH";

/// An SSH backend using the configured OpenSSH-compatible executable.
pub struct Ssh {
    config: WorkerConfig,
    connection: Connection,
}

impl Ssh {
    /// Validates the worker and resolves the SSH executable.
    pub fn new(config: &WorkerConfig) -> Result<Self> {
        config.validate()?;
        ensure!(config.kind == WorkerKind::Ssh, "expected an SSH worker");
        Ok(Self {
            config: config.clone(),
            connection: Connection {
                binary: env::var_os(SSH_ENV)
                    .filter(|binary| !binary.is_empty())
                    .unwrap_or_else(|| "ssh".into()),
                host: config.host.clone().context("SSH worker needs host")?,
                timeout: Duration::from_secs(config.timeout_s),
            },
        })
    }

    pub(crate) fn probe(&self, script: &str) -> Result<Output> {
        self.connection.capture(&self.connection.argv(script), None)
    }

    fn plan(&self, workspace: &Path) -> Result<SshPlan> {
        let rattle_root = self
            .config
            .rattle_root
            .as_deref()
            .context("SSH worker needs rattle_root")?;
        let workdir = self
            .config
            .workdir
            .clone()
            .context("SSH worker needs workdir")?;
        let temporary = TempDir::new_in(None)?;
        let source = temporary.path.join("source");
        let paths = snapshot(workspace, &source, rattle_root)?;
        // The archive goes to a file and is read whole: captured output is cut at a limit
        // meant for diagnostics, and a cut archive would be digested and sent as if complete.
        let archive_path = temporary.path.join("archive.tar");
        let mut tar = Command::new("tar");
        tar.env("COPYFILE_DISABLE", "1")
            .arg("-cf")
            .arg(&archive_path)
            .arg("-C")
            .arg(&source)
            .arg("--")
            .args(paths);
        let output = capture(&mut tar, self.connection.timeout, None)?;
        ensure!(
            output.status.success(),
            "tar failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        let archive = fs::read(&archive_path)
            .with_context(|| format!("reading {}", archive_path.display()))?;

        let digest = sha256(&archive);
        let slug = project_slug(workspace);
        let name = format!("{slug}-{digest}-{}", nonce());
        let remote_dir = workdir.join(&name);
        Ok(SshPlan {
            remote_dir,
            workdir,
            rattle_root: rattle_root.to_owned(),
            build_timeout: Duration::from_secs(self.config.build_timeout_s),
            name,
            slug,
            checked: self.config.checked,
            connection: self.connection.clone(),
            archive,
            digest,
        })
    }
}

impl Toolchain for Ssh {
    fn stage(&self, workspace: &Path) -> Result<Box<dyn Staged>> {
        let mut plan = self.plan(workspace)?;
        let argv = plan.stage_argv();
        let archive = std::mem::take(&mut plan.archive);
        let output = plan.connection.capture(&argv, Some(archive))?;
        if !output.status.success() {
            return Err(WorkerUnavailable(format!(
                "SSH staging {} failed ({}): {}",
                plan.remote_dir.display(),
                output.status,
                String::from_utf8_lossy(&output.stderr).trim(),
            ))
            .into());
        }
        Ok(Box::new(SshStage {
            plan,
            config: self.config.clone(),
            mode: None,
        }))
    }
}

/// Prepares the allowlisted archive and exact SSH commands without contacting the worker.
pub fn plan(config: &WorkerConfig, workspace: &Path) -> Result<SshPlan> {
    Ssh::new(config)?.plan(workspace)
}

/// Shell-free client argv and the archive payload for one unique remote staging directory.
pub struct SshPlan {
    /// The requested per-stage directory beneath the worker's workdir.
    pub remote_dir: PathBuf,
    workdir: PathBuf,
    rattle_root: PathBuf,
    build_timeout: Duration,
    name: String,
    slug: String,
    checked: crate::manifest::Checked,
    connection: Connection,
    archive: Vec<u8>,
    digest: String,
}

const RESOLVE_WORKDIR: &str = r#"set -eu
base=$(realpath -- "$workdir")
test -d "$base"
dir="${base%/}/$name"
"#;

const STAGE_ARCHIVE: &str = r#"umask 077
mkdir -- "$dir"
trap 'chmod -R u+w "$dir"; rm -rf -- "$dir"' EXIT
test "$(realpath -- "$dir")" = "$dir"
mkdir -- "$dir/source" "$dir/build"
archive="$dir/archive.tar"
cat > "$archive"
printf '%s  %s\n' "$digest" "$archive" | sha256sum --check --status -
tar --extract --file "$archive" --directory "$dir/source" --no-same-owner --no-same-permissions
rm -- "$archive"
chmod -R a-w "$dir/source"
trap - EXIT"#;

// Bazel copies `build/rattle` into its outputs before the rules run it; a copy may be left
// there, or the build may have reused cached results made from a file with the same sha256.
// An unmatched pattern stays literal and is skipped.
const CHECK_COMPILER: &str = r#"for file in "$rattle_root/build/rattle" "$dir"/build/bazel-output/execroot/_main/bazel-out/*/bin/external/rattle[+~]/rattle; do
    case $file in *'*'*) continue ;; esac
    found=$(sha256sum < "$file" | cut -d ' ' -f 1) || found=
    test "$found" = "$compiler" || { echo "@NOTE@ $file has sha256 ${found:-unreadable}, not the $compiler the checks found before the build" >&2; exit @CODE@; }
done"#;

// The worker enforces `build_timeout_s` itself, so a build outlives neither its deadline nor a
// lost connection: `timeout` stops Bazel's whole process group, which `bazel.pid` names while
// the build runs, and a stage removed before the build ended stops that group first.
const RUN_BUILD: &str = r#"command -v timeout >/dev/null 2>&1 || { echo 'timeout is missing' >&2; exit @UNAVAILABLE@; }
started=$(date +%s)
timeout -k 30 "$limit" "$@" &
printf '%s\n' "$!" > "$dir/build/bazel.pid"
status=0
wait "$!" || status=$?
rm -f -- "$dir/build/bazel.pid"
if { test "$status" -eq 124 || test "$status" -eq 137; } && test "$(($(date +%s) - started))" -ge "$limit"; then
    echo "@NOTE@ the build ran past build_timeout_s ($limit s), so the worker stopped it" >&2
    exit @DEADLINE@
fi
test "$status" -eq 0 || exit "$status""#;

// Removes the read-only stage directory unless it was replaced by a link elsewhere, after
// stopping a build still running in it.
const REMOVE_STAGE: &str = r#"test "$(realpath -- "$dir")" = "$dir" || exit 0
pid=$(cat -- "$dir/build/bazel.pid" 2>/dev/null) || pid=
case $pid in
    '' | *[!0-9]*) ;;
    *) kill -KILL -- "-$pid" 2>/dev/null || kill -KILL "$pid" 2>/dev/null || : ;;
esac
chmod -R u+w "$dir"
rm -rf -- "$dir""#;

const CHECK_STAGED: &str = r#"test "$(realpath -- "$dir")" = "$dir"
test -d "$dir/source" && test "$(realpath -- "$dir/source")" = "$dir/source" || exit 125
test -d "$dir/build" && test "$(realpath -- "$dir/build")" = "$dir/build" || exit 125
"#;

// The remote deadline also kills a hung harness if disconnecting the client leaves
// its SSH session alive. The proxy forwards the harness lines without adding a protocol.
const RUN_HARNESS: &str = r#"test -x "$binary" || exit 127
coproc PORT { exec "$binary"; }
pid=$PORT_PID
trap 'kill -KILL "$pid" 2>/dev/null || :; wait "$pid" 2>/dev/null || :' EXIT
exec {send}>&"${PORT[1]}" {receive}<&"${PORT[0]}"
while IFS= read -r case_line; do
    if ! printf '%s\n' "$case_line" >&"$send"; then
        wait "$pid"
        exit 0
    fi
    if IFS= read -r -t "$limit" answer <&"$receive"; then
        printf '%s\n' "$answer"
    else
        status=$?
        if test "$status" -gt 128; then exit 124; fi
        wait "$pid"
        exit 0
    fi
done"#;

impl SshPlan {
    /// Returns argv including the SSH binary. The archive is supplied on stdin.
    pub fn stage_argv(&self) -> Vec<OsString> {
        self.argv(
            &format!("digest={}\n{STAGE_ARCHIVE}", shell_quote(&self.digest)),
            false,
        )
    }

    /// Returns argv including the SSH binary and the exact Bazel command. With `compiler`, the
    /// sha256 the doctor checks found, a build that succeeds also checks that `build/rattle`, and
    /// each copy of it the build left, still has that sha256.
    pub fn build_argv(&self, mode: &BuildMode, compiler: Option<&str>) -> Result<Vec<OsString>> {
        let (verb, args) = mode.bazel_args(self.checked)?;
        let args = args
            .iter()
            .map(|arg| shell_quote(arg))
            .collect::<Vec<_>>()
            .join(" ");
        // A build that exits 0 without leaving the harness binary behind is the worker's failure.
        let binary = mode.binary(Path::new("build")).map_or_else(String::new, |binary| {
            format!(
                "\ntest -x \"$dir/{}\" || {{ echo '{WORKER_NOTE} the build exited 0 but left no harness binary behind' >&2; exit {HARNESS_MISSING}; }}",
                binary.display()
            )
        });
        let compiler = compiler.map_or_else(String::new, |compiler| {
            format!(
                "\ncompiler={}\nrattle_root={}\n{}",
                shell_quote(compiler),
                shell_quote(&self.rattle_root.to_string_lossy()),
                CHECK_COMPILER
                    .replace("@NOTE@", WORKER_NOTE)
                    .replace("@CODE@", &COMPILER_CHANGED.to_string())
            )
        });
        // A trial keeps AnTT's cache in the project's own state folder, as locally.
        let state = match mode {
            BuildMode::Trial { .. } => format!(
                "state=\"${{base%/}}/{DEV_STATE}/dev-{}\"\nmkdir -p -m 700 -- \"${{base%/}}/{DEV_STATE}\" \"$state\"\nexport RATTLE_DEV_STATE=\"$state\"\n",
                self.slug
            ),
            _ => String::new(),
        };
        Ok(self.argv(&format!(
            "{state}cd -- \"$dir/source\"\ncommand -v bazel >/dev/null 2>&1 || {{ echo 'bazel is missing' >&2; exit {BAZEL_UNAVAILABLE}; }}\nunset BAZELRC\nlimit={limit}\nset -- bazel --batch {startup} --output_base=\"$dir/build/bazel-output\" {verb} --disk_cache=\"${{base%/}}/{DISK_CACHE}\" --symlink_prefix=\"$dir/build/bazel-\" {args}\n{run}{binary}{compiler}",
            limit = self.build_timeout.as_secs(),
            startup = BAZEL_STARTUP.join(" "),
            run = RUN_BUILD
                .replace("@UNAVAILABLE@", &BAZEL_UNAVAILABLE.to_string())
                .replace("@NOTE@", WORKER_NOTE)
                .replace("@DEADLINE@", &BUILD_DEADLINE.to_string())
        ), true))
    }

    /// Returns argv that deletes the stage directory; the shared disk cache stays.
    pub fn remove_argv(&self) -> Vec<OsString> {
        self.argv(REMOVE_STAGE, false)
    }

    /// Returns argv for the requested build's harness, or none for a trial.
    pub fn replay_argv(&self, mode: &BuildMode) -> Option<Vec<OsString>> {
        let binary = mode.binary(Path::new("build"))?;
        Some(self.argv(
            &format!(
                "binary=\"$dir/{}\"\nlimit={}\n{RUN_HARNESS}",
                binary.display(),
                case_timeout(self.connection.timeout).as_secs()
            ),
            true,
        ))
    }

    fn argv(&self, body: &str, check_staged: bool) -> Vec<OsString> {
        let workdir = shell_quote(&self.workdir.to_string_lossy());
        let name = shell_quote(&self.name);
        let check = if check_staged { CHECK_STAGED } else { "" };
        self.connection.argv(&format!(
            "workdir={workdir}\nname={name}\n{RESOLVE_WORKDIR}{check}{body}"
        ))
    }
}

pub(crate) fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[derive(Clone)]
struct Connection {
    binary: OsString,
    host: String,
    timeout: Duration,
}

impl Connection {
    fn argv(&self, script: &str) -> Vec<OsString> {
        vec![
            self.binary.clone(),
            "-T".into(),
            "-o".into(),
            "BatchMode=yes".into(),
            "-o".into(),
            format!("ConnectTimeout={}", self.timeout.as_secs()).into(),
            // A connection that stops answering for three minutes is dropped.
            "-o".into(),
            "ServerAliveInterval=30".into(),
            "-o".into(),
            "ServerAliveCountMax=6".into(),
            "--".into(),
            self.host.clone().into(),
            format!("bash -c {}", shell_quote(script)).into(),
        ]
    }

    fn capture(&self, argv: &[OsString], payload: Option<Vec<u8>>) -> Result<Output> {
        self.capture_within(argv, payload, self.timeout)
    }

    fn capture_within(
        &self,
        argv: &[OsString],
        payload: Option<Vec<u8>>,
        timeout: Duration,
    ) -> Result<Output> {
        let output = capture(&mut command(argv), timeout, payload)
            .with_context(|| format!("SSH worker {}", self.host))?;
        if output.status.code() == Some(255) {
            return Err(WorkerUnavailable(format!(
                "SSH worker {} is unreachable: {}",
                self.host,
                String::from_utf8_lossy(&output.stderr).trim()
            ))
            .into());
        }
        Ok(output)
    }
}

fn command(argv: &[OsString]) -> Command {
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]);
    command
}

struct SshStage {
    plan: SshPlan,
    config: WorkerConfig,
    mode: Option<BuildMode>,
}

impl Staged for SshStage {
    fn build(&mut self, mode: BuildMode) -> Result<BuildReport> {
        self.mode = None;
        let facts = match mode {
            BuildMode::Proved => Some(crate::doctor::preflight(&self.config)?),
            _ => None,
        };
        let argv = self
            .plan
            .build_argv(&mode, facts.as_ref().map(|facts| facts.compiler.as_str()))?;
        // The worker stops the build at `build_timeout_s`; this deadline also covers connecting
        // and the grace `timeout` gives Bazel before killing it.
        let output = self.plan.connection.capture_within(
            &argv,
            None,
            self.plan.build_timeout + BUILD_GRACE,
        )?;
        if output.status.code() == Some(BAZEL_UNAVAILABLE) {
            return Err(WorkerUnavailable(format!(
                "SSH build could not start: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ))
            .into());
        }
        let report = BuildReport::new(
            &output,
            &mode,
            &self.plan.name,
            Some(self.plan.checked),
            facts,
        );
        if let Some(failure) = worker_script_failure(output.status, &report.log)
            .or_else(|| worker_failure(&mode, output.status, &report.log))
        {
            return Err(failure.into());
        }
        if report.success {
            self.mode = Some(mode);
        }
        Ok(report)
    }

    fn run_cases(&self, lines: &[String], result: ScalarType) -> Result<Vec<PortOutcome>> {
        let argv = self
            .mode
            .as_ref()
            .and_then(|mode| self.plan.replay_argv(mode))
            .context("build a runnable harness first")?;
        // The remote loop enforces the per-case limit; this local deadline also covers connecting.
        let timeout = self.plan.connection.timeout + Duration::from_secs(1);
        replay(|| command(&argv), lines, result, timeout, Runtime::Ssh)
    }
}

impl Drop for SshStage {
    fn drop(&mut self) {
        let _ = self.plan.connection.capture(&self.plan.remove_argv(), None);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::manifest::Checked;
    use crate::model::Value;
    use crate::scaffold;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn worker(dir: &Path) -> WorkerConfig {
        let mut config = WorkerConfig::new(WorkerKind::Ssh);
        config.host = Some("user@example.test".into());
        config.workdir = Some(dir.canonicalize().unwrap());
        config.rattle_root = Some("/opt/rattle".into());
        config
    }

    fn workspace(project: &Path) -> PathBuf {
        let workspace = project.join("rattle");
        fs::create_dir_all(project).unwrap();
        fs::write(
            project.join("rattle-anything.toml"),
            "lang = \"python\"\nfile = \"max.py\"\nfn = \"max\"\nsig = \"(x: u8, y: u8) -> u8\"\n",
        )
        .unwrap();
        let generated = scaffold::render(
            "max",
            &"(x: u8, y: u8) -> u8".parse().unwrap(),
            &Default::default(),
            &Default::default(),
        )
        .unwrap();
        let extra = [
            ("port/specs/nested/Fact.antt", "nested spec"),
            ("port/src/secret.py", "must stay local"),
            ("guard/specs/Stray.antt", "not generated"),
            ("cases.jsonl", "must stay local"),
        ];
        for (path, contents) in generated
            .iter()
            .map(|(path, contents)| (path.as_str(), contents.as_str()))
            .chain(extra)
        {
            let file = workspace.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, contents).unwrap();
        }
        workspace
    }

    fn mock_ssh(dir: &Path) -> PathBuf {
        let path = dir.join("mock ssh");
        fs::write(
            &path,
            "#!/bin/sh\nwhile test \"$#\" -gt 1; do shift; done\nexec sh -c \"$1\"\n",
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    // A mock ssh whose worker has `bazel` running `body`, a POSIX shell script.
    fn mock_ssh_with_bazel(dir: &Path, body: &str) -> PathBuf {
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("bazel"), format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(bin.join("bazel"), fs::Permissions::from_mode(0o755)).unwrap();
        // GitHub's macOS runners have no `timeout`, which the worker script requires. Stand in
        // with one that runs the command without a deadline; the deadline test itself skips on
        // such hosts.
        if Command::new("timeout").arg("--version").output().is_err() {
            fs::write(
                bin.join("timeout"),
                "#!/bin/sh\nwhile test \"$#\" -gt 0; do\n  case \"$1\" in\n    -k) shift 2 ;;\n    -*) shift ;;\n    *) break ;;\n  esac\ndone\nshift\nexec \"$@\"\n",
            )
            .unwrap();
            fs::set_permissions(bin.join("timeout"), fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = dir.join("mock ssh");
        fs::write(
            &path,
            format!(
                "#!/bin/sh\nPATH='{}':\"$PATH\"\nexport PATH\nwhile test \"$#\" -gt 1; do shift; done\nexec sh -c \"$1\"\n",
                bin.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    fn can_run_proxy() -> bool {
        // RUN_HARNESS needs both coproc (Bash 4) and named file descriptors (4.1).
        if Command::new("bash")
            .args(["-ec", "coproc true\nexec {send}>&1"])
            .output()
            .is_ok_and(|output| output.status.success())
        {
            return true;
        }
        eprintln!("skipped: SSH replay needs Bash 4.1 or newer");
        false
    }

    #[test]
    fn replay_restarts_the_harness_after_signals_and_timeout() {
        if !can_run_proxy() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let mut config = worker(temp.path());
        config.timeout_s = 2;
        let mut ssh = Ssh::new(&config).unwrap();
        ssh.connection.binary = mock_ssh(temp.path()).into();
        let plan = ssh.plan(&workspace(temp.path())).unwrap();
        let output = plan
            .connection
            .capture(&plan.stage_argv(), Some(plan.archive.clone()))
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let staged = SshStage {
            plan,
            config,
            mode: Some(BuildMode::Unproved),
        };
        let binary = staged
            .plan
            .remote_dir
            .join("build/bazel-bin/harness/harness.fast");
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::write(
            &binary,
            r#"#!/bin/sh
while IFS= read -r input; do
    case "$input" in
        1) kill -ILL "$$" ;;
        2) kill -TRAP "$$" ;;
        3) exec sleep 5 ;;
        *) echo "ok $input" ;;
    esac
done
"#,
        )
        .unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        let cases = ["10", "1", "11", "2", "12", "3", "13"].map(str::to_owned);
        assert_eq!(
            staged.run_cases(&cases, ScalarType::U8).unwrap(),
            [
                PortOutcome::Ok(Value::UInt(10)),
                PortOutcome::Abort,
                PortOutcome::Ok(Value::UInt(11)),
                PortOutcome::Overflow,
                PortOutcome::Ok(Value::UInt(12)),
                PortOutcome::Timeout,
                PortOutcome::Ok(Value::UInt(13)),
            ]
        );

        // A local deadline also yields Timeout. Check the proxy's own exit code.
        let argv = staged.plan.replay_argv(&BuildMode::Unproved).unwrap();
        let output = staged
            .plan
            .connection
            .capture_within(&argv, Some(b"3\n".to_vec()), Duration::from_secs(10))
            .unwrap();
        assert_eq!(output.status.code(), Some(124), "{output:?}");
    }

    #[test]
    fn an_unproved_build_runs_the_harness_bazel_created() {
        if !can_run_proxy() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let mut ssh = Ssh::new(&worker(temp.path())).unwrap();
        let bazel = r#"set -eu
for arg; do
    case $arg in
        --symlink_prefix=*) prefix=${arg#*=} ;;
    esac
done
mkdir -p "${prefix}bin/harness"
binary="${prefix}bin/harness/harness.fast"
cat > "$binary" <<'EOF'
#!/bin/sh
while read -r x y; do echo "ok $((x + y))"; done
EOF
chmod 755 "$binary""#;
        ssh.connection.binary = mock_ssh_with_bazel(temp.path(), bazel).into();
        let mut staged = ssh.stage(&workspace(temp.path())).unwrap();
        let report = staged.build(BuildMode::Unproved).unwrap();
        assert!(report.success, "{report:?}");
        assert_eq!(
            staged.run_cases(&["20 22".into()], ScalarType::U8).unwrap(),
            [PortOutcome::Ok(Value::UInt(42))]
        );
    }

    #[test]
    fn a_build_that_leaves_no_harness_is_the_workers_failure() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = workspace(temp.path());
        let mut ssh = Ssh::new(&worker(temp.path())).unwrap();
        ssh.connection.binary = mock_ssh_with_bazel(temp.path(), "exit 0").into();
        let mut staged = ssh.stage(&workspace).unwrap();
        let error = staged.build(BuildMode::Unproved).unwrap_err();
        assert!(error.is::<WorkerUnavailable>(), "{error:#}");
        assert!(
            format!("{error:#}").contains("left no harness binary behind"),
            "{error:#}"
        );
    }

    #[test]
    fn a_proved_build_reads_no_other_bazelrc_and_rechecks_the_compiler() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = workspace(temp.path());
        let root = temp.path().canonicalize().unwrap().join("rattle-root");
        fs::create_dir_all(root.join("build")).unwrap();
        fs::write(root.join("build/rattle"), "compiler").unwrap();
        let mut config = worker(temp.path());
        config.rattle_root = Some(root.clone());
        let args = temp.path().join("args");
        // The stub records its arguments and BAZELRC, leaves the harness behind, and copies
        // the compiler where Bazel's genrule puts it, or writes `$COPY` there instead.
        let bazel = format!(
            r#"printf '%s\n' "$*" "${{BAZELRC-unset}}" > '{}'
for arg; do
    case $arg in
        --output_base=*) base=${{arg#*=}} ;;
        --symlink_prefix=*) prefix=${{arg#*=}} ;;
    esac
done
mkdir -p "${{prefix}}bin/harness" "$base/execroot/_main/bazel-out/k8-opt-exec/bin/external/rattle+"
printf '#!/bin/sh\n' > "${{prefix}}bin/harness/harness"
chmod 755 "${{prefix}}bin/harness/harness"
if test -f '{copy}'; then cp '{copy}' "$base/execroot/_main/bazel-out/k8-opt-exec/bin/external/rattle+/rattle"
else cp '{root}/build/rattle' "$base/execroot/_main/bazel-out/k8-opt-exec/bin/external/rattle+/rattle"; fi"#,
            args.display(),
            copy = temp.path().join("copy").display(),
            root = root.display(),
        );
        let mut ssh = Ssh::new(&config).unwrap();
        ssh.connection.binary = mock_ssh_with_bazel(temp.path(), &bazel).into();
        let compiler = sha256(b"compiler");
        let build = |expected: &str| {
            let plan = ssh.plan(&workspace).unwrap();
            let staged = plan
                .connection
                .capture(&plan.stage_argv(), Some(plan.archive.clone()))
                .unwrap();
            assert!(staged.status.success(), "{staged:?}");
            let argv = plan.build_argv(&BuildMode::Proved, Some(expected)).unwrap();
            let mut command = command(&argv);
            command.env("BAZELRC", "/tmp/elsewhere.bazelrc");
            let output = capture(&mut command, Duration::from_secs(30), None).unwrap();
            drop(SshStage {
                plan,
                config: config.clone(),
                mode: None,
            });
            output
        };
        let output = build(&compiler);
        assert!(output.status.success(), "{output:?}");
        let recorded = fs::read_to_string(&args).unwrap();
        assert!(
            recorded.starts_with("--batch --nohome_rc --nosystem_rc --output_base="),
            "{recorded}"
        );
        assert!(recorded.ends_with("\nunset\n"), "{recorded}");

        let other = sha256(b"other");
        for (expected, copy) in [(other.as_str(), None), (&compiler, Some("other"))] {
            if let Some(copy) = copy {
                fs::write(temp.path().join("copy"), copy).unwrap();
            }
            let output = build(expected);
            assert_eq!(output.status.code(), Some(COMPILER_CHANGED), "{output:?}");
            let failure =
                worker_script_failure(output.status, &String::from_utf8_lossy(&output.stderr))
                    .unwrap();
            assert!(
                failure.0.contains("the checks found before the build"),
                "{failure}"
            );
        }
    }

    #[test]
    fn the_worker_stops_a_build_at_its_deadline() {
        if Command::new("timeout")
            .arg("1")
            .arg("true")
            .status()
            .is_err()
        {
            eprintln!("skipped: no timeout");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let workspace = workspace(temp.path());
        let mut config = worker(temp.path());
        config.build_timeout_s = 2;
        let child = temp.path().join("child");
        let bazel = format!("sleep 60 &\necho \"$!\" > '{}'\nwait", child.display());
        let mut ssh = Ssh::new(&config).unwrap();
        ssh.connection.binary = mock_ssh_with_bazel(temp.path(), &bazel).into();
        let mut staged = ssh.stage(&workspace).unwrap();
        let begin = std::time::Instant::now();
        let error = staged.build(BuildMode::Unproved).unwrap_err();
        assert!(
            begin.elapsed() < Duration::from_secs(30),
            "{:?}",
            begin.elapsed()
        );
        assert!(error.is::<WorkerUnavailable>(), "{error:#}");
        assert!(
            format!("{error:#}").contains("ran past build_timeout_s (2 s)"),
            "{error:#}"
        );
        // Bazel's children went with it.
        let pid = fs::read_to_string(&child).unwrap();
        let alive = Command::new("kill")
            .args(["-0", pid.trim()])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(!alive.success(), "process {} survived", pid.trim());
    }

    #[test]
    fn removing_a_stage_stops_a_build_still_running_in_it() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        let temp = tempfile::tempdir().unwrap();
        let workspace = workspace(temp.path());
        let mut ssh = Ssh::new(&worker(temp.path())).unwrap();
        ssh.connection.binary = mock_ssh(temp.path()).into();
        let plan = ssh.plan(&workspace).unwrap();
        let staged = plan
            .connection
            .capture(&plan.stage_argv(), Some(plan.archive.clone()))
            .unwrap();
        assert!(staged.status.success(), "{staged:?}");
        // A build the client lost track of, as after a dropped connection.
        let mut build = Command::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap();
        fs::write(
            plan.remote_dir.join("build/bazel.pid"),
            format!("{}\n", build.id()),
        )
        .unwrap();
        let remote_dir = plan.remote_dir.clone();
        drop(SshStage {
            plan,
            config: worker(temp.path()),
            mode: None,
        });
        assert_eq!(build.wait().unwrap().signal(), Some(9));
        assert!(!remote_dir.exists());
    }

    fn planned_script(argv: &[OsString]) -> String {
        let command = argv.last().unwrap().to_str().unwrap();
        let quoted_script = command.strip_prefix("bash -c ").unwrap();
        let output = Command::new("sh")
            .args(["-c", &format!("printf '%s' {quoted_script}")])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    #[test]
    fn plans_exact_commands_with_unique_digested_directories() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = workspace(temp.path());
        let mut config = worker(temp.path());
        let first = plan(&config, &workspace).unwrap();
        let second = plan(&config, &workspace).unwrap();
        assert_ne!(first.remote_dir, second.remote_dir);
        assert!(
            first
                .remote_dir
                .starts_with(config.workdir.as_ref().unwrap())
        );
        assert!(
            first
                .remote_dir
                .file_name()
                .unwrap()
                .to_string_lossy()
                .contains(&first.digest)
        );
        assert_eq!(first.digest, sha256(&first.archive));
        let argv = first.build_argv(&BuildMode::Proved, None).unwrap();
        assert_eq!(argv[0], first.connection.binary);
        assert_eq!(
            argv[1..12],
            [
                "-T",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=300",
                "-o",
                "ServerAliveInterval=30",
                "-o",
                "ServerAliveCountMax=6",
                "--",
                "user@example.test"
            ]
            .map(OsString::from)
        );
        let bazel = planned_script(&argv);
        assert!(
            bazel.contains("'--define' 'checked=off' '//harness:harness'"),
            "{bazel}"
        );
        assert!(
            bazel.contains("--disk_cache=\"${base%/}/rattle-anything-disk-cache\""),
            "{bazel}"
        );
        assert!(
            planned_script(&first.build_argv(&BuildMode::Unproved, None).unwrap())
                .contains("//harness:harness.fast")
        );
        let trial = BuildMode::Trial { only: "max".into() };
        let script = planned_script(&first.build_argv(&trial, None).unwrap());
        assert!(
            script.contains("'//port:port.dev' '--' '--only' 'max'"),
            "{script}"
        );
        let project = project_slug(&workspace);
        assert!(
            script.contains("export RATTLE_DEV_STATE=\"$state\"\n")
                && script.contains(&format!("rattle-anything-dev-state/dev-{project}\"")),
            "{script}"
        );
        assert!(!bazel.contains("RATTLE_DEV_STATE"), "{bazel}");
        assert!(first.replay_argv(&trial).is_none());
        assert!(
            first
                .build_argv(
                    &BuildMode::Trial {
                        only: "bad;value".into()
                    },
                    None
                )
                .is_err()
        );
        let submodule = BuildMode::Trial {
            only: "util-max".into(),
        };
        assert!(
            planned_script(&first.build_argv(&submodule, None).unwrap())
                .contains("'--' '--only' 'util-max'")
        );
        assert!(
            first
                .build_argv(&BuildMode::Trial { only: "-x".into() }, None)
                .is_err()
        );

        config.checked = Checked::Take;
        let take = plan(&config, &workspace).unwrap();
        let argv = take.build_argv(&BuildMode::Proved, None).unwrap();
        assert!(planned_script(&argv).contains("'--define' 'checked=take'"));
    }

    #[test]
    fn a_workspace_larger_than_the_capture_limit_is_archived_whole() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = workspace(temp.path());
        // Past the 64 MiB kept from a command's output, with a distinct last line.
        let mut large = vec![b'/'; 65 * 1024 * 1024];
        large.extend_from_slice(b"\n// the last line\n");
        fs::write(workspace.join("port/src/large.rt"), &large).unwrap();
        let planned = plan(&worker(temp.path()), &workspace).unwrap();
        assert!(planned.archive.len() > large.len());
        assert_eq!(planned.digest, sha256(&planned.archive));
        let listed = temp.path().join("listed");
        fs::create_dir(&listed).unwrap();
        let mut tar = Command::new("tar")
            .args(["-xf", "-", "-C"])
            .arg(&listed)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        std::io::Write::write_all(tar.stdin.as_mut().unwrap(), &planned.archive).unwrap();
        drop(tar.stdin.take());
        assert!(tar.wait().unwrap().success());
        assert_eq!(fs::read(listed.join("port/src/large.rt")).unwrap(), large);
    }

    #[test]
    fn rejects_unsafe_paths_and_nonregular_sources() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = workspace(temp.path());
        let mut config = worker(temp.path());
        for path in ["relative", "/tmp/../worker"] {
            config.workdir = Some(path.into());
            assert!(plan(&config, &workspace).is_err());
        }
        config = worker(temp.path());
        assert!(plan(&config, &workspace.join("../rattle")).is_err());
        let source = workspace.join("port/src/lib.rt");
        fs::remove_file(&source).unwrap();
        symlink(workspace.join("cases.jsonl"), &source).unwrap();
        assert!(plan(&config, &workspace).is_err());

        fs::remove_file(&source).unwrap();
        fs::create_dir(&source).unwrap();
        assert!(plan(&config, &workspace).is_err());
    }

    #[test]
    fn refuses_generated_files_that_differ_from_scaffold() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = workspace(temp.path());
        let config = worker(temp.path());
        assert!(plan(&config, &workspace).is_ok());
        for path in ["harness/BUILD.bazel", "MODULE.bazel", "guard/src/lib.rt"] {
            let file = workspace.join(path);
            let original = fs::read_to_string(&file).unwrap();
            fs::write(&file, format!("{original}\n# edited\n")).unwrap();
            let error = plan(&config, &workspace).err().unwrap().to_string();
            assert!(error.contains(path), "{error}");
            fs::write(&file, original).unwrap();
        }
        fs::remove_file(workspace.join("harness/BUILD.bazel")).unwrap();
        assert!(plan(&config, &workspace).is_err());
    }

    #[test]
    fn stages_readonly_allowlisted_sources_and_checks_digest_and_containment() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = workspace(temp.path());
        let mut ssh = Ssh::new(&worker(temp.path())).unwrap();
        ssh.connection.binary = mock_ssh(temp.path()).into();
        let good = ssh.plan(&workspace).unwrap();
        let output = good
            .connection
            .capture(&good.stage_argv(), Some(good.archive.clone()))
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let source = good.remote_dir.join("source");
        for file in ["MODULE.bazel", ".bazelrc"] {
            let staged = fs::read_to_string(source.join(file)).unwrap();
            assert!(staged.contains("/opt/rattle"), "{staged}");
            assert!(!staged.contains(scaffold::RATTLE_ROOT), "{staged}");
        }
        assert_eq!(
            fs::read_to_string(source.join("port/specs/nested/Fact.antt")).unwrap(),
            "nested spec"
        );
        assert!(source.join("guard/proofs/Lib.antt").is_file());
        assert!(!source.join("port/src/secret.py").exists());
        assert!(!source.join("guard/specs/Stray.antt").exists());
        assert!(!source.join("cases.jsonl").exists());
        assert_eq!(
            fs::metadata(source.join("port/src/lib.rt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o222,
            0
        );
        assert_eq!(
            fs::metadata(&source).unwrap().permissions().mode() & 0o222,
            0
        );
        let remote_dir = good.remote_dir.clone();
        drop(SshStage {
            plan: good,
            config: worker(temp.path()),
            mode: None,
        });
        assert!(!remote_dir.exists());

        let corrupted = ssh.plan(&workspace).unwrap();
        let output = corrupted
            .connection
            .capture(&corrupted.stage_argv(), Some(b"changed payload".to_vec()))
            .unwrap();
        assert!(!output.status.success());
        assert!(!corrupted.remote_dir.exists());

        let escaped = ssh.plan(&workspace).unwrap();
        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), &escaped.remote_dir).unwrap();
        let output = escaped
            .connection
            .capture(&escaped.stage_argv(), Some(escaped.archive.clone()))
            .unwrap();
        assert!(!output.status.success());
        assert!(
            fs::symlink_metadata(&escaped.remote_dir)
                .unwrap()
                .is_symlink()
        );
        assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
    }
}
