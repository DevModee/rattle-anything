//! The simulated backend compiles a Rust-compatible subset and runs the real harness.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use anyhow::{Context, Result, ensure};

use super::{
    BuildMode, BuildReport, GUARD, HARNESS, PORT, PortOutcome, Runtime, Staged, TempDir, Toolchain,
    capture, case_timeout, checked_tree, read_workspace_file, replay, workspace_root,
};
use crate::lexer;
use crate::manifest::{WorkerConfig, WorkerKind};
use crate::model::ScalarType;

/// Always-available backend for behavior replay with a local Rust compiler.
pub struct Fake {
    timeout: Duration,
}

impl Fake {
    /// Validates the fake worker configuration.
    pub fn new(config: &WorkerConfig) -> Result<Self> {
        config.validate()?;
        ensure!(config.kind == WorkerKind::Fake, "expected a fake worker");
        Ok(Self {
            timeout: Duration::from_secs(config.timeout_s),
        })
    }
}

pub(crate) fn rustc() -> Command {
    Command::new(env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
}

impl Toolchain for Fake {
    fn stage(&self, workspace: &Path) -> Result<Box<dyn Staged>> {
        let workspace = workspace_root(workspace)?;
        let read = |path: &str| -> Result<String> {
            Ok(String::from_utf8(read_workspace_file(
                &workspace,
                Path::new(path),
            )?)?)
        };
        let guard = strip(&read(GUARD)?).context("fake toolchain cannot strip the guard")?;
        let harness = strip(&read(HARNESS)?).context("fake toolchain cannot strip the harness")?;
        let stage = TempDir::new_in(None)?;
        // The port is its own core-only crate, as on Rattle. `extern crate std`, `#[path]` and
        // `include*!` could still reach outside it; the gate's `sources` check refuses them.
        // Every `port/src/**/*.rt` becomes the matching `.rs` module file.
        let mut ports = vec![PathBuf::from(PORT)];
        checked_tree(&workspace, Path::new("port/src"), "rt", &mut ports)?;
        ports.sort();
        ports.dedup();
        // Plain Rattle checks no arithmetic at run time, so the fake wraps, as rustc does
        // without overflow checks. `#![dialect(Rust)]` modules panic instead; rustc applies one
        // setting to the whole crate, so any such module turns the checks on for the port.
        let mut rust_dialect = false;
        for path in &ports {
            let source = read(path.to_str().context("port path is not UTF-8")?)?;
            let declared = declares_rust_dialect(&source)
                .with_context(|| format!("fake toolchain cannot read {}", path.display()))?;
            // A Rust-dialect root is unconfined, and the confined guard could not call it.
            ensure!(
                !(declared && path == Path::new(PORT)),
                "{PORT} declares #![dialect(Rust)], so Rattle could not call the port from the \
                 guard; keep the root plain and put the attribute in a submodule's file"
            );
            rust_dialect |= declared;
            let relative = path
                .strip_prefix("port/src")
                .expect("port sources live under port/src");
            let mut text = strip(&source)
                .with_context(|| format!("fake toolchain cannot strip {}", path.display()))?;
            if path == Path::new(PORT) {
                // On the first line, so rustc's line numbers still match the port.
                text.insert_str(0, "#![no_std] ");
            }
            let target = stage.path.join("port").join(relative.with_extension("rs"));
            fs::create_dir_all(target.parent().expect("port file has a parent"))?;
            fs::write(&target, text)?;
        }
        // Separate module files keep each file's leading `//!` docs and inner attributes valid.
        let source = stage.path.join("main.rs");
        fs::write(stage.path.join("guard.rs"), guard)?;
        fs::write(&source, format!("{harness}\nmod guard;\n"))?;
        Ok(Box::new(FakeStage {
            stage,
            source,
            timeout: self.timeout,
            overflow_checks: rust_dialect,
            binary: None,
        }))
    }
}

struct FakeStage {
    stage: TempDir,
    source: PathBuf,
    timeout: Duration,
    overflow_checks: bool,
    binary: Option<PathBuf>,
}

impl Staged for FakeStage {
    fn build(&mut self, mode: BuildMode) -> Result<BuildReport> {
        self.binary = None;
        let binary = self
            .stage
            .path
            .join(format!("harness{}", env::consts::EXE_SUFFIX));
        let library = self.stage.path.join("libport.rlib");
        let overflow_checks = if self.overflow_checks {
            "overflow-checks=yes"
        } else {
            "overflow-checks=no"
        };
        let compile = |command: &mut Command| {
            capture(
                command.args([
                    "--edition=2024",
                    "-C",
                    overflow_checks,
                    "-C",
                    "panic=unwind",
                ]),
                self.timeout,
                None,
            )
        };
        let mut output = compile(
            rustc()
                .args(["--crate-type=rlib", "--crate-name=port"])
                .arg(self.stage.path.join("port/lib.rs"))
                .arg("-o")
                .arg(&library),
        )?;
        if output.status.success() {
            let harness = compile(
                rustc()
                    .arg("--extern")
                    .arg(format!("port={}", library.display()))
                    .arg(&self.source)
                    .arg("-o")
                    .arg(&binary),
            )?;
            output = Output {
                status: harness.status,
                stdout: [output.stdout, harness.stdout].concat(),
                stderr: [output.stderr, harness.stderr].concat(),
            };
        }
        let report = BuildReport::new(&output, &mode, &self.stage.id, None, None);
        if report.success && !matches!(mode, BuildMode::Trial { .. }) {
            self.binary = Some(binary);
        }
        Ok(report)
    }

    fn run_cases(&self, lines: &[String], result: ScalarType) -> Result<Vec<PortOutcome>> {
        let binary = self
            .binary
            .as_ref()
            .context("build a runnable harness first")?;
        replay(
            || Command::new(binary),
            lines,
            result,
            case_timeout(self.timeout),
            Runtime::Fake,
        )
    }
}

// Whether a module declares `#![dialect(Rust)]`, which makes Rattle check its arithmetic.
fn declares_rust_dialect(source: &str) -> Result<bool> {
    Ok(lexer::rust_dialect(&lexer::lex(source)?.tokens).is_some())
}

// Only remove recognized attributes and clauses in function signatures. Keeping the
// line breaks gives rustc useful diagnostics, and rustc rejects the remaining syntax.
fn strip(source: &str) -> Result<String> {
    let tokens = lexer::lex(source)?.tokens;
    let clauses = lexer::clauses(&tokens)?;
    let mut removed: Vec<_> = clauses
        .iter()
        .map(|clause| tokens[clause.keyword].offset..tokens[clause.close].end())
        .collect();
    let in_clause = |index: usize| {
        clauses
            .iter()
            .any(|clause| (clause.keyword..=clause.close).contains(&index))
    };
    for attribute in lexer::attributes(&tokens) {
        if in_clause(attribute.hash) {
            continue;
        }
        let content = &tokens[attribute.open + 1..attribute.close];
        let Some(name) = content.first() else {
            continue;
        };
        if name.is_keyword("total") {
            ensure!(content.len() == 1, "unsupported total attribute");
        } else if attribute.inner && name.is_keyword("dialect") {
            ensure!(
                content.get(1).is_some_and(|token| token.is_punct("("))
                    && lexer::close(&tokens, attribute.open + 2) == Some(attribute.close - 1),
                "invalid dialect attribute"
            );
        } else {
            continue;
        }
        removed.push(tokens[attribute.hash].offset..tokens[attribute.close].end());
    }
    removed.sort_by_key(|range| range.start);
    let mut stripped = String::with_capacity(source.len());
    let mut previous = 0;
    for range in removed {
        stripped.push_str(&source[previous..range.start]);
        stripped.extend(source[range.clone()].bytes().map(
            |byte| {
                if byte == b'\n' { '\n' } else { ' ' }
            },
        ));
        previous = range.end;
    }
    stripped.push_str(&source[previous..]);
    Ok(stripped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Clause, ClauseKind, ContractSet, Outcome, Value, wire_args};
    use crate::scaffold;

    #[test]
    fn strips_attributes_and_nested_clauses_without_rewriting_literals() {
        let input = r###"
#![dialect(Rust)]
#[total]
pub fn f(x: u8) -> u8
    requires { x ≢ 0 /* } /* { */ } */ }
    ensures { result ≡ { x } }
{
    let _ = ("requires {", r#"#[total] }"#, b'}', '\'');
    x
}
"###;
        let result = strip(input).unwrap();
        assert!(result.contains(r###"("requires {", r#"#[total] }"#, b'}', '\'')"###));
        assert!(!result.contains("dialect"));
        assert!(!result.contains("≢"));
        assert_eq!(result.lines().count(), input.lines().count());
        assert!(strip("fn f() requires { true").is_err());
        assert!(strip("fn f() requires { true };").is_err());
        assert!(strip("fn f() requires true {}").is_err());
        // A lifetime before a string must not hide the clause that follows from the stripper.
        let desync = "const S: &str = stringify!('r\"\\\"\");\npub fn f(x: u8) -> u8\n    requires { x ≢ 0 } // \")\n{\n    x\n}\n";
        let result = strip(desync).unwrap();
        assert!(!result.contains("≢"), "{result}");
        assert!(result.contains("stringify!('r\"\\\"\")"));
    }

    fn fixture(port: &str) -> tempfile::TempDir {
        let workspace = tempfile::tempdir().unwrap();
        for (path, content) in [
            (PORT, port),
            (
                GUARD,
                "pub fn f(x: u8) -> Option<u8> { (x != 0).then(|| port::f(x)) }",
            ),
            (
                HARNESS,
                r#"
use std::io::{self, BufRead, Write};

fn main() {
    for line in io::stdin().lock().lines() {
        match guard::f(line.unwrap().parse().unwrap()) {
            Some(value) => println!("ok {value}"),
            None => println!("skip"),
        }
        io::stdout().flush().unwrap();
}
}
"#,
            ),
        ] {
            let path = workspace.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        workspace
    }

    #[test]
    fn compiles_and_runs_the_harness_without_verification() {
        // Rattle's pattern for Rust-dialect code: a plain root and a submodule with the attribute.
        let dialect = r#"#![dialect(Rust)]
#[total]
pub fn f(x: u8) -> u8
    requires { x ≢ 0 }
    ensures { result ≡ x + 1 }
{
    if x == 5 { panic!("port panicked"); }
    x + 1
}
"#;
        let workspace = fixture("mod all;\npub use all::*;\n");
        fs::write(workspace.path().join("port/src/all.rt"), dialect).unwrap();
        let fake = Fake::new(&WorkerConfig::new(WorkerKind::Fake)).unwrap();
        let mut staged = fake.stage(workspace.path()).unwrap();
        let report = staged.build(BuildMode::Proved).unwrap();
        assert!(report.success, "{}", report.log);
        assert!(!report.real_proved);
        assert_eq!(report.checked, None);
        let cases = ["1", "0", "5", "7", "255", "9"].map(str::to_owned);
        assert_eq!(
            staged.run_cases(&cases, ScalarType::U8).unwrap(),
            [
                Outcome::Ok(Value::UInt(2)),
                Outcome::Skip,
                Outcome::Abort,
                Outcome::Ok(Value::UInt(8)),
                // `#![dialect(Rust)]` code panics on overflow, which Rattle turns into SIGILL.
                Outcome::Abort,
                Outcome::Ok(Value::UInt(10)),
            ]
        );

        let trial = staged.build(BuildMode::Trial { only: "f".into() }).unwrap();
        assert!(trial.success && !trial.real_proved);
        assert!(staged.run_cases(&cases, ScalarType::U8).is_err());

        // On the root, the attribute would leave the port unconfined.
        fs::write(workspace.path().join(PORT), dialect).unwrap();
        let error = fake.stage(workspace.path()).err().unwrap();
        assert!(format!("{error:#}").contains("submodule"), "{error:#}");
    }

    fn scaffolded(func: &str, sig: &str, requires: Option<&str>, port: &str) -> tempfile::TempDir {
        let mut contracts = ContractSet::default();
        if let Some(text) = requires {
            let mut clause = Clause::candidate("pre", ClauseKind::Requires, text, 1);
            clause.accept();
            contracts.clauses.push(clause);
        }
        let workspace = tempfile::tempdir().unwrap();
        let files =
            scaffold::render(func, &sig.parse().unwrap(), &Default::default(), &contracts).unwrap();
        for (path, content) in files {
            let path = workspace.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        fs::write(workspace.path().join(PORT), port).unwrap();
        workspace
    }

    fn replay_scaffolded(
        workspace: &tempfile::TempDir,
        cases: &[&[Value]],
        result: ScalarType,
    ) -> Vec<Outcome> {
        let mut staged = Fake::new(&WorkerConfig::new(WorkerKind::Fake))
            .unwrap()
            .stage(workspace.path())
            .unwrap();
        let report = staged.build(BuildMode::Unproved).unwrap();
        assert!(report.success, "{}", report.log);
        let lines: Vec<_> = cases.iter().map(|args| wire_args(args)).collect();
        staged.run_cases(&lines, result).unwrap()
    }

    #[test]
    fn replays_scaffolded_workspaces() {
        let max = scaffolded(
            "max",
            "(x: u8, y: u8) -> u8",
            None,
            "//! The port.\n\npub fn max(x: u8, y: u8) -> u8\n    ensures { result ≡ max x y }\n{\n    if x < y { y } else { x }\n}\n",
        );
        let cases: Vec<[Value; 2]> = (0..=255u64)
            .map(|x| [Value::UInt(x), Value::UInt(255 - x)])
            .collect();
        let cases: Vec<&[Value]> = cases.iter().map(|case| case.as_slice()).collect();
        let outcomes = replay_scaffolded(&max, &cases, ScalarType::U8);
        for (case, outcome) in cases.iter().zip(outcomes) {
            let [Value::UInt(x), Value::UInt(y)] = case else {
                unreachable!()
            };
            assert_eq!(outcome, Outcome::Ok(Value::UInt(*x.max(y))));
        }

        let div = scaffolded(
            "div",
            "(x: u8, y: u8) -> u8",
            Some("y ≢ 0"),
            "//! The port.\n\npub fn div(x: u8, y: u8) -> u8\n    requires { y ≢ 0 }\n{\n    x / y\n}\n",
        );
        assert_eq!(
            replay_scaffolded(
                &div,
                &[
                    &[Value::UInt(7), Value::UInt(2)],
                    &[Value::UInt(7), Value::UInt(0)]
                ],
                ScalarType::U8,
            ),
            [Outcome::Ok(Value::UInt(3)), Outcome::Skip]
        );

        let flag = scaffolded(
            "both",
            "(x: u8, f: bool) -> bool",
            None,
            "//! The port.\n\npub fn both(x: u8, f: bool) -> bool {\n    f && x > 3\n}\n",
        );
        assert_eq!(
            replay_scaffolded(
                &flag,
                &[
                    &[Value::UInt(4), Value::Bool(true)],
                    &[Value::UInt(4), Value::Bool(false)],
                    &[Value::UInt(3), Value::Bool(true)],
                ],
                ScalarType::Bool,
            ),
            [
                Outcome::Ok(Value::Bool(true)),
                Outcome::Ok(Value::Bool(false)),
                Outcome::Ok(Value::Bool(false)),
            ]
        );
    }

    #[test]
    fn builds_the_port_as_a_core_only_crate_from_every_source_file() {
        let fake = Fake::new(&WorkerConfig::new(WorkerKind::Fake)).unwrap();
        let split =
            fixture("//! Split.\n#![total]\nmod helper;\npub fn f(x: u8) -> u8 { helper::g(x) }\n");
        fs::write(
            split.path().join("port/src/helper.rt"),
            "#[total]\npub fn g(x: u8) -> u8 { x / 2 }\n",
        )
        .unwrap();
        let mut staged = fake.stage(split.path()).unwrap();
        let report = staged.build(BuildMode::Unproved).unwrap();
        assert!(report.success, "{}", report.log);
        assert_eq!(
            staged.run_cases(&["9".into()], ScalarType::U8).unwrap(),
            [Outcome::Ok(Value::UInt(4))]
        );

        let escape =
            fixture("pub fn f(x: u8) -> u8 { let _ = std::process::Command::new(\"true\"); x }\n");
        let mut staged = fake.stage(escape.path()).unwrap();
        let report = staged.build(BuildMode::Unproved).unwrap();
        assert!(!report.success, "{}", report.log);
    }

    #[test]
    fn parameters_named_like_harness_locals_still_build() {
        let workspace = scaffolded(
            "pick",
            "(stdout: u8, words: u8, flag: bool) -> u8",
            None,
            "pub fn pick(stdout: u8, words: u8, flag: bool) -> u8 { if flag { stdout } else { words } }\n",
        );
        assert_eq!(
            replay_scaffolded(
                &workspace,
                &[&[Value::UInt(1), Value::UInt(2), Value::Bool(true)]],
                ScalarType::U8
            ),
            [Outcome::Ok(Value::UInt(1))]
        );
    }

    #[test]
    fn plain_rattle_arithmetic_wraps_on_the_fake() {
        let plain = fixture("pub fn f(x: u8) -> u8 { x + 1 }\n");
        let mut staged = Fake::new(&WorkerConfig::new(WorkerKind::Fake))
            .unwrap()
            .stage(plain.path())
            .unwrap();
        let report = staged.build(BuildMode::Unproved).unwrap();
        assert!(report.success, "{}", report.log);
        assert_eq!(
            staged
                .run_cases(&["255".into(), "4".into()], ScalarType::U8)
                .unwrap(),
            [Outcome::Ok(Value::UInt(0)), Outcome::Ok(Value::UInt(5))]
        );
    }

    #[test]
    fn a_stack_overflow_is_overflow_not_abort() {
        let deep =
            fixture("pub fn f(x: u8) -> u8 { if x == 3 { f(x).wrapping_add(1) } else { x } }\n");
        let mut staged = Fake::new(&WorkerConfig::new(WorkerKind::Fake))
            .unwrap()
            .stage(deep.path())
            .unwrap();
        let report = staged.build(BuildMode::Unproved).unwrap();
        assert!(report.success, "{}", report.log);
        assert_eq!(
            staged
                .run_cases(&["3".into(), "4".into()], ScalarType::U8)
                .unwrap(),
            [Outcome::Overflow, Outcome::Ok(Value::UInt(4))]
        );
    }

    #[test]
    fn refuses_invalid_clauses_and_unsupported_dialect_code() {
        let fake = Fake::new(&WorkerConfig::new(WorkerKind::Fake)).unwrap();
        let invalid = fixture("pub fn f(x: u8) -> u8 requires { x ≢ 0");
        assert!(fake.stage(invalid.path()).is_err());

        let unsupported = fixture("pub fn f(x: u8) -> u8 { ghost value = x; x }");
        let mut staged = fake.stage(unsupported.path()).unwrap();
        let report = staged.build(BuildMode::Unproved).unwrap();
        assert!(!report.success && !report.real_proved);
        assert!(!report.log.is_empty());
        assert!(staged.run_cases(&["2".into()], ScalarType::U8).is_err());
    }
}
