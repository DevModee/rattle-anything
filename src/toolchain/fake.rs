//! The simulated backend compiles a Rust-compatible subset and runs the real harness.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};

use super::{
    BuildMode, BuildReport, GUARD, HARNESS, PORT, PortOutcome, Runtime, Staged, TempDir, Toolchain,
    capture, case_timeout, checked_tree, read_workspace_file, replay, workspace_root,
};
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
        // The port is its own core-only crate, as on Rattle, so it cannot reach std.
        // Every `port/src/**/*.rt` becomes the matching `.rs` module file.
        let mut ports = vec![PathBuf::from(PORT)];
        checked_tree(&workspace, Path::new("port/src"), "rt", &mut ports)?;
        ports.sort();
        ports.dedup();
        for path in &ports {
            let relative = path
                .strip_prefix("port/src")
                .expect("port sources live under port/src");
            let mut text = strip(&read(path.to_str().context("port path is not UTF-8")?)?)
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
            binary: None,
        }))
    }
}

struct FakeStage {
    stage: TempDir,
    source: PathBuf,
    timeout: Duration,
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
        let compile = |command: &mut Command| {
            capture(
                command.args([
                    "--edition=2024",
                    "-C",
                    "overflow-checks=yes",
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

#[derive(Clone, Copy)]
struct Token<'a> {
    start: usize,
    text: &'a str,
}

impl Token<'_> {
    fn end(self) -> usize {
        self.start + self.text.len()
    }
}

// Only remove recognized attributes and clauses in function signatures. Keeping the
// line breaks gives rustc useful diagnostics, and rustc rejects the remaining syntax.
fn strip(source: &str) -> Result<String> {
    let tokens = tokenize(source)?;
    let mut removed = Vec::new();
    let mut signature = false;
    let mut has_clause = false;
    let mut index = 0;
    while let Some(token) = tokens.get(index) {
        let text = |offset| {
            tokens
                .get(index + offset)
                .map(|token: &Token<'_>| token.text)
        };
        let end = match token.text {
            "#" if text(1) == Some("[") && text(2) == Some("total") => {
                ensure!(text(3) == Some("]"), "unsupported total attribute");
                Some(index + 3)
            }
            "#" if text(1) == Some("!") && text(2) == Some("[") && text(3) == Some("total") => {
                ensure!(text(4) == Some("]"), "unsupported total attribute");
                Some(index + 4)
            }
            "#" if text(1) == Some("!") && text(2) == Some("[") && text(3) == Some("dialect") => {
                ensure!(text(4) == Some("("), "expected dialect(...)");
                let end = close_group(&tokens, index + 4, "(", ")")? + 1;
                ensure!(
                    tokens.get(end).is_some_and(|token| token.text == "]"),
                    "invalid dialect attribute"
                );
                Some(end)
            }
            "requires" | "ensures" if signature => {
                ensure!(
                    text(1) == Some("{"),
                    "expected a braced {} clause",
                    token.text
                );
                has_clause = true;
                Some(close_group(&tokens, index + 1, "{", "}")?)
            }
            "fn" if text(2) == Some("(") => {
                signature = true;
                index = close_group(&tokens, index + 2, "(", ")")? + 1;
                continue;
            }
            "(" | "[" if signature => {
                let close = if token.text == "(" { ")" } else { "]" };
                index = close_group(&tokens, index, token.text, close)? + 1;
                continue;
            }
            "{" | ";" if signature => {
                ensure!(
                    !has_clause || token.text == "{",
                    "contract without a function body"
                );
                signature = false;
                has_clause = false;
                None
            }
            _ => None,
        };
        if let Some(end) = end {
            removed.push(token.start..tokens[end].end());
            index = end + 1;
        } else {
            index += 1;
        }
    }
    ensure!(!has_clause, "contract without a function body");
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

fn close_group(tokens: &[Token<'_>], index: usize, open: &str, close: &str) -> Result<usize> {
    let mut depth = 0;
    for (offset, token) in tokens[index..].iter().enumerate() {
        if token.text == open {
            depth += 1;
        } else if token.text == close {
            depth -= 1;
            if depth == 0 {
                return Ok(index + offset);
            }
        }
    }
    bail!("unclosed {open} group")
}

fn tokenize(source: &str) -> Result<Vec<Token<'_>>> {
    let mut tokens = Vec::new();
    let mut start = 0;
    while start < source.len() {
        let rest = &source[start..];
        let first = rest.chars().next().expect("nonempty source");
        let length = if first.is_whitespace() {
            first.len_utf8()
        } else if rest.starts_with("//") {
            rest.find('\n').unwrap_or(rest.len())
        } else if rest.starts_with("/*") {
            block_comment(rest)?
        } else {
            let length = if let Some(length) = literal(rest)? {
                length
            } else if word(first) {
                let word_start =
                    usize::from(rest.starts_with("r#") && rest[2..].starts_with(word)) * 2;
                rest[word_start..]
                    .find(|character| !word(character))
                    .map_or(rest.len(), |end| word_start + end)
            } else {
                first.len_utf8()
            };
            tokens.push(Token {
                start,
                text: &rest[..length],
            });
            length
        };
        start += length;
    }
    Ok(tokens)
}

fn word(character: char) -> bool {
    character == '_' || character.is_alphanumeric()
}

fn block_comment(rest: &str) -> Result<usize> {
    let mut depth = 0;
    let mut cursor = 0;
    let bytes = rest.as_bytes();
    while let Some(pair) = bytes.get(cursor..cursor + 2) {
        match pair {
            b"/*" => depth += 1,
            b"*/" => {
                depth -= 1;
                if depth == 0 {
                    return Ok(cursor + 2);
                }
            }
            _ => {
                cursor += 1;
                continue;
            }
        }
        cursor += 2;
    }
    bail!("unclosed block comment")
}

fn literal(rest: &str) -> Result<Option<usize>> {
    let prefix = usize::from(rest.starts_with(['b', 'c']));
    let body = &rest[prefix..];
    if let Some(raw) = body.strip_prefix('r') {
        let hashes = raw.bytes().take_while(|byte| *byte == b'#').count();
        if raw.as_bytes().get(hashes) == Some(&b'"') {
            let quote = format!("\"{}", &raw[..hashes]);
            let content = &raw[hashes + 1..];
            let end = content.find(&quote).context("unclosed raw string")?;
            return Ok(Some(prefix + 2 + hashes + end + quote.len()));
        }
    }
    if let Some(body) = body.strip_prefix('"') {
        let mut escaped = false;
        for (index, byte) in body.bytes().enumerate() {
            if !escaped && byte == b'"' {
                return Ok(Some(prefix + index + 2));
            }
            escaped = !escaped && byte == b'\\';
        }
        bail!("unclosed string");
    }
    if let Some(body) = body.strip_prefix('\'') {
        // A lifetime starts with the same quote, but has no closing quote.
        let end = if let Some(escaped) = body.strip_prefix('\\') {
            escaped
                .find('\'')
                .map(|end| end + 1 + usize::from(escaped.starts_with('\'')))
        } else {
            body.chars().next().map(char::len_utf8)
        };
        if let Some(end) = end
            && body.as_bytes().get(end) == Some(&b'\'')
        {
            return Ok(Some(prefix + end + 2));
        }
    }
    Ok(None)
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
        let workspace = fixture(
            r#"
#![dialect(Rust)]
#[total]
pub fn f(x: u8) -> u8
    requires { x ≢ 0 }
    ensures { result ≡ x + 1 }
{
    if x == 5 { panic!("port panicked"); }
    x + 1
}
"#,
        );
        let mut staged = Fake::new(&WorkerConfig::new(WorkerKind::Fake))
            .unwrap()
            .stage(workspace.path())
            .unwrap();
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
                // Arithmetic overflow panics, which a Rattle build turns into SIGILL.
                Outcome::Abort,
                Outcome::Ok(Value::UInt(10)),
            ]
        );

        let trial = staged.build(BuildMode::Trial { only: "f".into() }).unwrap();
        assert!(trial.success && !trial.real_proved);
        assert!(staged.run_cases(&cases, ScalarType::U8).is_err());
    }

    fn scaffolded(func: &str, sig: &str, requires: Option<&str>, port: &str) -> tempfile::TempDir {
        let mut contracts = ContractSet::default();
        if let Some(text) = requires {
            let mut clause = Clause::candidate("pre", ClauseKind::Requires, text, 1);
            clause.accept();
            contracts.clauses.push(clause);
        }
        let workspace = tempfile::tempdir().unwrap();
        let files = scaffold::render(func, &sig.parse().unwrap(), &contracts).unwrap();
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
