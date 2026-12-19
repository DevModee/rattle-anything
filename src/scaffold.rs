//! Generates the `rattle/` workspace: the user's port, the guard and the replay harness.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail, ensure};

use crate::cli::{EXIT_PASS, EXIT_USAGE, Global, ScaffoldArgs};
use crate::manifest::{Manifest, PortOptions};
use crate::model::{
    CONTRACTS_FILE, ClauseKind, ClauseStatus, ContractSet, Parameter, ScalarType, Sig, write_atomic,
};

/// Workspace directory relative to the project directory.
pub const WORKSPACE_DIR: &str = "rattle";
/// Placeholder for the worker's Rattle module root, substituted at staging.
pub const RATTLE_ROOT: &str = "@RATTLE_ROOT@";
/// Bazel version pinned by the workspace.
pub const BAZEL_VERSION: &str = "9.3.1";
/// The `auto` opt-in for a crate's `proofs/Lib.antt`.
pub const AUTO_LIB_ANTT: &str = include_str!("../templates/auto.Lib.antt.tmpl");

/// The port's root module, relative to the workspace.
pub const PORT_LIB: &str = "port/src/lib.rt";
/// The port's proof opt-in, relative to the workspace.
pub const PORT_PROOFS_LIB: &str = "port/proofs/Lib.antt";
/// The generated guard module, relative to the workspace.
pub const GUARD_LIB: &str = "guard/src/lib.rt";

const MODULE_BAZEL: &str = include_str!("../templates/MODULE.bazel.tmpl");
const BAZELRC: &str = include_str!("../templates/bazelrc.tmpl");
const BAZELVERSION: &str = include_str!("../templates/bazelversion.tmpl");
const PORT_BUILD: &str = include_str!("../templates/port.BUILD.tmpl");
const GUARD_BUILD: &str = include_str!("../templates/guard.BUILD.tmpl");
const HARNESS_BUILD: &str = include_str!("../templates/harness.BUILD.tmpl");
const LIB_RT: &str = include_str!("../templates/lib.rt.tmpl");
const GUARD_RT: &str = include_str!("../templates/guard.rt.tmpl");
const HARNESS_MAIN: &str = include_str!("../templates/harness_main.rs.tmpl");

const FLAG_HELPER: &str = "
fn flag(word: &str) -> bool {
    match word {
        \"1\" | \"true\" => true,
        \"0\" | \"false\" => false,
        _ => panic!(\"expected 0 or 1\"),
    }
}
";

/// Whether a workspace-relative path belongs to the user and is never overwritten.
///
/// That is the port's `src/**/*.rt`, `specs/**` and `proofs/**`.
pub fn is_user_owned(path: &str) -> bool {
    (path.starts_with("port/src/") && path.ends_with(".rt"))
        || path.starts_with("port/specs/")
        || path.starts_with("port/proofs/")
}

/// Renders every workspace file, keyed by its path relative to `rattle/`.
///
/// The output depends only on the arguments. Accepted and proved clauses appear in the
/// port skeleton and the guard; candidates are ignored. `@RATTLE_ROOT@` is left in place.
pub fn render(
    func: &str,
    sig: &Sig,
    port: &PortOptions,
    contracts: &ContractSet,
) -> Result<BTreeMap<String, String>> {
    let installed = installed_clauses(contracts);
    // Every crate that depends on the port has to list the port's axioms too.
    let axioms = if port.axioms.is_empty() {
        String::new()
    } else {
        let quoted: Vec<String> = port.axioms.iter().map(|a| format!("\"{a}\"")).collect();
        format!("    axioms = [{}],\n", quoted.join(", "))
    };
    let mut port_attrs = axioms.clone();
    if port.const_eval {
        port_attrs.push_str("    const_eval = True,\n");
    }
    let params = rust_params(sig);
    let result = sig.result().to_string();
    let mut clauses = String::new();
    for (kind, text) in &installed {
        clauses.push_str(&format!("    {} {{ {text} }}\n", kind.as_str()));
    }
    // Arguments get generated names, so a parameter such as `stdout` or `flag` cannot
    // shadow the harness's own locals and helper.
    let mut parse = String::new();
    let mut harness_args = Vec::new();
    for (index, param) in sig.params().iter().enumerate() {
        let read = match param.ty {
            ScalarType::Bool => "flag(words.next().unwrap())".to_owned(),
            ty => format!("words.next().unwrap().parse::<{ty}>().unwrap()"),
        };
        parse.push_str(&format!("        let arg{index} = {read};\n"));
        harness_args.push(format!("arg{index}"));
    }
    let harness_args = harness_args.join(", ");
    let helpers = if sig.params().iter().any(|p| p.ty == ScalarType::Bool) {
        FLAG_HELPER
    } else {
        ""
    };
    let values = [
        ("FN", func),
        ("PARAMS", params.as_str()),
        ("ARGS", harness_args.as_str()),
        ("RESULT", result.as_str()),
        ("CLAUSES", clauses.as_str()),
        ("PARSE", parse.as_str()),
        ("HELPERS", helpers),
        ("AXIOMS", axioms.as_str()),
        ("PORT_ATTRS", port_attrs.as_str()),
    ];
    let mut files = BTreeMap::new();
    for (path, template) in [
        ("MODULE.bazel", MODULE_BAZEL),
        (".bazelrc", BAZELRC),
        (".bazelversion", BAZELVERSION),
        ("port/BUILD.bazel", PORT_BUILD),
        (PORT_LIB, LIB_RT),
        ("guard/BUILD.bazel", GUARD_BUILD),
        ("guard/proofs/Lib.antt", AUTO_LIB_ANTT),
        ("harness/BUILD.bazel", HARNESS_BUILD),
        ("harness/src/main.rs", HARNESS_MAIN),
    ] {
        files.insert(path.to_owned(), fill(template, &values)?);
    }
    files.insert(GUARD_LIB.to_owned(), render_guard(func, sig, contracts)?);
    if !installed.is_empty() {
        files.insert(PORT_PROOFS_LIB.to_owned(), AUTO_LIB_ANTT.to_owned());
    }
    Ok(files)
}

/// Renders `guard/src/lib.rt`: a wrapper that tests the accepted `requires` clauses.
pub fn render_guard(func: &str, sig: &Sig, contracts: &ContractSet) -> Result<String> {
    let mut conditions = Vec::new();
    for (kind, text) in installed_clauses(contracts) {
        if kind == ClauseKind::Requires {
            let condition = guard_condition(text, sig)
                .with_context(|| format!("the guard cannot test `requires {{ {text} }}`"))?;
            conditions.push(condition);
        }
    }
    let condition = match conditions.len() {
        0 => "true".to_owned(),
        1 => conditions.remove(0),
        _ => conditions
            .iter()
            .map(|c| format!("({c})"))
            .collect::<Vec<_>>()
            .join(" && "),
    };
    let (params, args, result) = (rust_params(sig), rust_args(sig), sig.result().to_string());
    fill(
        GUARD_RT,
        &[
            ("FN", func),
            ("PARAMS", params.as_str()),
            ("ARGS", args.as_str()),
            ("RESULT", result.as_str()),
            ("CONDITION", condition.as_str()),
        ],
    )
}

/// Implements the `scaffold` subcommand.
pub fn run(g: &Global, a: &ScaffoldArgs) -> Result<i32> {
    let dir = g.dir.clone().unwrap_or_else(|| PathBuf::from("."));
    match scaffold(&dir, a.force) {
        Ok(Written::Refused(conflicts)) => {
            eprintln!(
                "error: {} already has generated files that differ; rerun with --force to replace them:",
                dir.join(WORKSPACE_DIR).display()
            );
            for path in conflicts {
                eprintln!("  {WORKSPACE_DIR}/{path}");
            }
            Ok(EXIT_USAGE)
        }
        Ok(Written::Done { written, kept }) => {
            let root = dir.join(WORKSPACE_DIR);
            if g.json {
                println!(
                    "{}",
                    serde_json::json!({"workspace": root, "written": written, "kept": kept})
                );
            } else {
                println!(
                    "Generated {} ({} files written)",
                    root.display(),
                    written.len()
                );
                for path in kept {
                    println!("Kept {WORKSPACE_DIR}/{path} (yours)");
                }
            }
            Ok(EXIT_PASS)
        }
        Err(e) => {
            eprintln!("error: {e:#}");
            Ok(EXIT_USAGE)
        }
    }
}

enum Written {
    Refused(Vec<String>),
    Done {
        written: Vec<String>,
        kept: Vec<String>,
    },
}

fn scaffold(dir: &Path, force: bool) -> Result<Written> {
    let manifest = Manifest::load(dir)?;
    let contracts = if dir.join(CONTRACTS_FILE).exists() {
        ContractSet::load(dir)?
    } else {
        ContractSet::default()
    };
    let files = render(&manifest.func, &manifest.sig, &manifest.port, &contracts)?;
    let root = dir.join(WORKSPACE_DIR);
    let mut conflicts = Vec::new();
    for (path, content) in &files {
        let target = root.join(path);
        let exists = target.symlink_metadata().is_ok();
        if exists
            && !is_user_owned(path)
            && fs::read(&target).ok().as_deref() != Some(content.as_bytes())
        {
            conflicts.push(path.clone());
        }
    }
    if !conflicts.is_empty() && !force {
        return Ok(Written::Refused(conflicts));
    }
    let (mut written, mut kept) = (Vec::new(), Vec::new());
    for (path, content) in &files {
        let target = root.join(path);
        if is_user_owned(path) && target.symlink_metadata().is_ok() {
            kept.push(path.clone());
            continue;
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        write_atomic(&target, content.as_bytes())?;
        written.push(path.clone());
    }
    Ok(Written::Done { written, kept })
}

fn installed_clauses(contracts: &ContractSet) -> Vec<(ClauseKind, &str)> {
    let installed = |kind| {
        contracts
            .clauses
            .iter()
            .filter(move |c| c.kind() == kind && c.status() != ClauseStatus::Candidate)
            .map(move |c| (kind, c.text()))
    };
    installed(ClauseKind::Requires)
        .chain(installed(ClauseKind::Ensures))
        .collect()
}

fn rust_params(sig: &Sig) -> String {
    sig.params()
        .iter()
        .map(|p| format!("{}: {}", p.name, p.ty))
        .collect::<Vec<_>>()
        .join(", ")
}

fn rust_args(sig: &Sig) -> String {
    sig.params()
        .iter()
        .map(|p| p.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Replaces each `@KEY@`; any other `@WORD@` but `@RATTLE_ROOT@` is a template bug.
fn fill(template: &str, values: &[(&str, &str)]) -> Result<String> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find('@') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let key_len = after
            .find(|c: char| !(c.is_ascii_uppercase() || c == '_'))
            .unwrap_or(after.len());
        if key_len > 0 && after[key_len..].starts_with('@') {
            let key = &after[..key_len];
            if let Some((_, value)) = values.iter().find(|(k, _)| *k == key) {
                out.push_str(value);
            } else {
                ensure!(
                    format!("@{key}@") == RATTLE_ROOT,
                    "template placeholder @{key}@ has no value"
                );
                out.push_str(RATTLE_ROOT);
            }
            rest = &after[key_len + 1..];
        } else {
            out.push('@');
            rest = after;
        }
    }
    out.push_str(rest);
    Ok(out)
}

// A `requires` proposition the guard can test: comparisons of parameters and natural
// literals joined by `×` (and) or `⊎` (or). Rattle's comparisons on unsigned integers and
// `bool` are lawful and agree with their meaning on ℕ, so the test is exact.

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Open,
    Close,
    And,
    Or,
    Cmp(Cmp),
    Word(String),
    Number(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cmp {
    Eq,
    Ne,
    Le,
    Lt,
}

impl Cmp {
    fn rust(self) -> &'static str {
        match self {
            Self::Eq => "==",
            Self::Ne => "!=",
            Self::Le => "<=",
            Self::Lt => "<",
        }
    }
}

fn tokenize(text: &str) -> Result<Vec<Token>> {
    let mut tokens = Vec::new();
    let mut chars = text.char_indices().peekable();
    while let Some((start, c)) = chars.next() {
        let token = match c {
            c if c.is_whitespace() => continue,
            '(' => Token::Open,
            ')' => Token::Close,
            '×' => Token::And,
            '⊎' => Token::Or,
            '≡' => Token::Cmp(Cmp::Eq),
            '≢' => Token::Cmp(Cmp::Ne),
            '≤' => Token::Cmp(Cmp::Le),
            '<' => Token::Cmp(Cmp::Lt),
            c if c.is_ascii_alphanumeric() || c == '_' => {
                let mut end = start + c.len_utf8();
                while let Some(&(i, next)) = chars.peek() {
                    if !(next.is_ascii_alphanumeric() || next == '_') {
                        break;
                    }
                    end = i + next.len_utf8();
                    chars.next();
                }
                let word = &text[start..end];
                if word.bytes().all(|b| b.is_ascii_digit()) {
                    Token::Number(
                        word.parse()
                            .with_context(|| format!("literal {word} does not fit u64"))?,
                    )
                } else {
                    Token::Word(word.to_owned())
                }
            }
            other => bail!("unsupported symbol {other:?}"),
        };
        tokens.push(token);
    }
    Ok(tokens)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operand<'a> {
    Param(&'a Parameter),
    Number(u64),
    Bool(bool),
}

struct Parser<'a> {
    tokens: Vec<Token>,
    pos: usize,
    sig: &'a Sig,
}

impl<'a> Parser<'a> {
    fn next(&mut self) -> Option<Token> {
        let token = self.tokens.get(self.pos).cloned();
        self.pos += 1;
        token
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    // A group joins its parts with one connective; mixing `×` and `⊎` needs parentheses.
    fn group(&mut self) -> Result<String> {
        let mut parts = vec![self.atom()?];
        let mut joiner: Option<Token> = None;
        while let Some(token @ (Token::And | Token::Or)) = self.peek().cloned() {
            self.pos += 1;
            match &joiner {
                Some(previous) if *previous != token => {
                    bail!("mixes × and ⊎ without parentheses")
                }
                _ => joiner = Some(token),
            }
            parts.push(self.atom()?);
        }
        Ok(match joiner {
            Some(Token::Or) => parts.join(" || "),
            _ => parts.join(" && "),
        })
    }

    fn atom(&mut self) -> Result<String> {
        if self.peek() == Some(&Token::Open) {
            self.pos += 1;
            let inner = self.group()?;
            ensure!(self.next() == Some(Token::Close), "unbalanced parentheses");
            return Ok(format!("({inner})"));
        }
        let left = self.operand()?;
        let Some(Token::Cmp(cmp)) = self.next() else {
            bail!("expected ≡, ≢, ≤ or < after an operand");
        };
        let right = self.operand()?;
        check_comparison(left, cmp, right)?;
        Ok(format!("{} {} {}", show(left), cmp.rust(), show(right)))
    }

    fn operand(&mut self) -> Result<Operand<'a>> {
        match self.next() {
            Some(Token::Number(n)) => Ok(Operand::Number(n)),
            Some(Token::Word(word)) => match word.as_str() {
                "true" => Ok(Operand::Bool(true)),
                "false" => Ok(Operand::Bool(false)),
                name => self
                    .sig
                    .params()
                    .iter()
                    .find(|p| p.name == name)
                    .map(Operand::Param)
                    .ok_or_else(|| anyhow!("{name} is not a parameter")),
            },
            _ => bail!("expected a parameter or a literal"),
        }
    }
}

fn show(operand: Operand<'_>) -> String {
    match operand {
        Operand::Param(p) => p.name.clone(),
        Operand::Number(n) => n.to_string(),
        Operand::Bool(b) => b.to_string(),
    }
}

fn fits(n: u64, ty: ScalarType) -> bool {
    match ty {
        ScalarType::U8 => u8::try_from(n).is_ok(),
        ScalarType::U16 => u16::try_from(n).is_ok(),
        ScalarType::U32 => u32::try_from(n).is_ok(),
        ScalarType::U64 => true,
        ScalarType::Bool => false,
    }
}

fn check_comparison(left: Operand<'_>, cmp: Cmp, right: Operand<'_>) -> Result<()> {
    let ordered = matches!(cmp, Cmp::Le | Cmp::Lt);
    match (left, right) {
        (Operand::Param(a), Operand::Param(b)) => {
            ensure!(
                a.ty == b.ty,
                "{} ({}) and {} ({}) have different types",
                a.name,
                a.ty,
                b.name,
                b.ty
            );
            ensure!(
                !(ordered && a.ty == ScalarType::Bool),
                "booleans have no order"
            );
        }
        (Operand::Param(p), Operand::Number(n)) | (Operand::Number(n), Operand::Param(p)) => {
            ensure!(
                fits(n, p.ty),
                "literal {n} does not fit {} ({})",
                p.name,
                p.ty
            );
        }
        (Operand::Param(p), Operand::Bool(_)) | (Operand::Bool(_), Operand::Param(p)) => {
            ensure!(
                p.ty == ScalarType::Bool && !ordered,
                "{} ({}) compared with a boolean",
                p.name,
                p.ty
            );
        }
        (Operand::Number(_), Operand::Number(_)) => {}
        (Operand::Bool(_), Operand::Bool(_)) => ensure!(!ordered, "booleans have no order"),
        _ => bail!("compares a number with a boolean"),
    }
    Ok(())
}

/// Translates one `requires` proposition into a Rattle boolean expression.
fn guard_condition(text: &str, sig: &Sig) -> Result<String> {
    let mut parser = Parser {
        tokens: tokenize(text)?,
        pos: 0,
        sig,
    };
    ensure!(!parser.tokens.is_empty(), "empty clause");
    let condition = parser.group()?;
    ensure!(
        parser.peek().is_none(),
        "unexpected text after the proposition"
    );
    Ok(condition)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::SourceLang;
    use crate::model::Clause;

    fn sig(text: &str) -> Sig {
        text.parse().unwrap()
    }

    fn accepted(id: &str, kind: ClauseKind, text: &str) -> Clause {
        let mut clause = Clause::candidate(id, kind, text, 256);
        clause.accept();
        clause
    }

    fn max_contracts() -> ContractSet {
        ContractSet {
            clauses: vec![
                accepted("max-eq", ClauseKind::Ensures, "result ≡ max x y"),
                Clause::candidate("x-le", ClauseKind::Ensures, "x ≤ result", 256),
            ],
            ..ContractSet::default()
        }
    }

    fn div_contracts() -> ContractSet {
        ContractSet {
            clauses: vec![accepted("y-ne-0", ClauseKind::Requires, "y ≢ 0")],
            ..ContractSet::default()
        }
    }

    fn golden_dir(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/golden/scaffold")
            .join(name)
    }

    fn read_tree(root: &Path) -> BTreeMap<String, String> {
        fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(root, &path, out);
                } else {
                    let rel = path.strip_prefix(root).unwrap();
                    let key = rel.to_str().unwrap().replace('\\', "/");
                    out.insert(key, fs::read_to_string(&path).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(root, root, &mut out);
        out
    }

    // Set RATTLE_ANYTHING_UPDATE_GOLDEN=1 to rewrite the golden trees from `render`.
    fn check_golden(name: &str, files: &BTreeMap<String, String>) {
        let dir = golden_dir(name);
        if std::env::var_os("RATTLE_ANYTHING_UPDATE_GOLDEN").is_some() {
            let _ = fs::remove_dir_all(&dir);
            for (path, content) in files {
                let target = dir.join(path);
                fs::create_dir_all(target.parent().unwrap()).unwrap();
                fs::write(target, content).unwrap();
            }
        }
        let golden = read_tree(&dir);
        assert_eq!(
            golden.keys().collect::<Vec<_>>(),
            files.keys().collect::<Vec<_>>(),
            "{name}: file list"
        );
        for (path, content) in files {
            assert_eq!(&golden[path], content, "{name}: {path}");
        }
    }

    #[test]
    fn golden_max() {
        let files = render(
            "max",
            &sig("(x: u8, y: u8) -> u8"),
            &PortOptions::default(),
            &max_contracts(),
        )
        .unwrap();
        check_golden("max", &files);
    }

    #[test]
    fn golden_div() {
        let files = render(
            "div",
            &sig("(x: u8, y: u8) -> u8"),
            &PortOptions::default(),
            &div_contracts(),
        )
        .unwrap();
        check_golden("div", &files);
    }

    #[test]
    fn render_is_deterministic_and_ignores_candidates() {
        let s = sig("(x: u8, y: u8) -> u8");
        let a = render("max", &s, &PortOptions::default(), &max_contracts()).unwrap();
        assert_eq!(
            a,
            render("max", &s, &PortOptions::default(), &max_contracts()).unwrap()
        );
        assert!(a[PORT_LIB].contains("    ensures { result ≡ max x y }\n"));
        assert!(!a[PORT_LIB].contains("x ≤ result"));
        let bare = render("max", &s, &PortOptions::default(), &ContractSet::default()).unwrap();
        assert!(!bare.contains_key(PORT_PROOFS_LIB));
        assert!(bare[GUARD_LIB].contains("if true {"));
    }

    #[test]
    fn workspace_layout_and_placeholders() {
        let files = render(
            "max",
            &sig("(x: u8, y: u8) -> u8"),
            &PortOptions::default(),
            &max_contracts(),
        )
        .unwrap();
        assert_eq!(files[".bazelversion"].trim(), BAZEL_VERSION);
        assert!(files["MODULE.bazel"].contains("path = \"@RATTLE_ROOT@\""));
        assert!(files[".bazelrc"].contains("try-import @RATTLE_ROOT@/user.bazelrc"));
        for (path, content) in &files {
            let without_root = content.replace(RATTLE_ROOT, "");
            assert!(
                !without_root
                    .split('@')
                    .skip(1)
                    .step_by(2)
                    .any(|w| !w.is_empty() && w.chars().all(|c| c.is_ascii_uppercase() || c == '_')),
                "{path} has an unfilled placeholder"
            );
        }
        for dir in ["port/", "guard/", "harness/"] {
            assert!(files.contains_key(&format!("{dir}BUILD.bazel")));
        }
        assert!(files["guard/proofs/Lib.antt"].contains("as default_tactic"));
        assert!(files["harness/BUILD.bazel"].contains("name = \"harness.fast\""));
    }

    #[test]
    fn port_options_reach_every_crate_that_needs_them() {
        let port = PortOptions {
            const_eval: true,
            axioms: vec!["Prim.Axiom.lem".into(), "Prim.Axiom.ac".into()],
        };
        let files = render("max", &sig("(x: u8, y: u8) -> u8"), &port, &max_contracts()).unwrap();
        let axioms = "    axioms = [\"Prim.Axiom.lem\", \"Prim.Axiom.ac\"],\n";
        assert!(files["port/BUILD.bazel"].ends_with(&format!(
            "    name = \"port\",\n{axioms}    const_eval = True,\n)\n"
        )));
        assert!(files["guard/BUILD.bazel"].ends_with(&format!("[\"//port\"],\n{axioms})\n")));
        assert!(!files["guard/BUILD.bazel"].contains("const_eval"));
        assert_eq!(files["harness/BUILD.bazel"].matches(axioms).count(), 2);
        // Without options the BUILD files are the plain ones the goldens hold.
        let plain = render(
            "max",
            &sig("(x: u8, y: u8) -> u8"),
            &PortOptions::default(),
            &max_contracts(),
        )
        .unwrap();
        assert!(plain["port/BUILD.bazel"].ends_with("    name = \"port\",\n)\n"));
    }

    #[test]
    fn root_module_pins_antts_toolchain_and_rattles_options() {
        let files = render(
            "max",
            &sig("(x: u8, y: u8) -> u8"),
            &PortOptions::default(),
            &max_contracts(),
        )
        .unwrap();
        let module = &files["MODULE.bazel"];
        assert!(module.contains("bazel_dep(name = \"rules_rust\", version = \"0.74.0\")"));
        assert!(module.contains("versions = [\"nightly/2026-08-15\"]"));
        assert!(module.contains("register_toolchains(\"@rust_toolchains//:all\")"));
        // Options come before the worker's user.bazelrc, which can only refine them.
        let rc = &files[".bazelrc"];
        let import = rc.find("try-import").unwrap();
        for option in [
            "build --@rules_rust//rust/toolchain/channel=nightly\n",
            "build --incompatible_strict_action_env\n",
            "build --sandbox_default_allow_network=false\n",
            "build --keep_going\n",
        ] {
            assert!(rc.find(option).is_some_and(|at| at < import), "{option}");
        }
    }

    #[test]
    fn harness_calls_only_the_guard() {
        for (func, contracts) in [("max", max_contracts()), ("div", div_contracts())] {
            let files = render(
                func,
                &sig("(x: u8, y: u8) -> u8"),
                &PortOptions::default(),
                &contracts,
            )
            .unwrap();
            let main = &files["harness/src/main.rs"];
            assert!(main.contains(&format!("guard::{func}(arg0, arg1)")));
            assert!(!main.contains("port::"));
            assert!(!main.contains("requires") && !main.contains("ensures"));
            let guard = &files[GUARD_LIB];
            assert!(guard.contains(&format!("port::{func}(x, y)")));
            assert!(!guard.contains("requires {") && !guard.contains("ensures {"));
        }
    }

    #[test]
    fn harness_reads_each_type() {
        let files = render(
            "pick",
            &sig("(a: u64, b: bool, c: u16) -> bool"),
            &PortOptions::default(),
            &ContractSet::default(),
        )
        .unwrap();
        let main = &files["harness/src/main.rs"];
        assert!(main.contains("let arg0 = words.next().unwrap().parse::<u64>().unwrap();"));
        assert!(main.contains("let arg1 = flag(words.next().unwrap());"));
        assert!(main.contains("let arg2 = words.next().unwrap().parse::<u16>().unwrap();"));
        assert!(main.contains("guard::pick(arg0, arg1, arg2)"));
        assert!(main.contains("fn flag(word: &str) -> bool"));
        assert!(main.ends_with("}\n"));
        let max = render(
            "max",
            &sig("(x: u8, y: u8) -> u8"),
            &PortOptions::default(),
            &ContractSet::default(),
        )
        .unwrap();
        assert!(!max["harness/src/main.rs"].contains("fn flag"));
    }

    #[test]
    fn guard_tests_requires_with_lawful_operators() {
        let s = sig("(x: u8, y: u8, b: bool) -> u8");
        for (text, rust) in [
            ("y ≢ 0", "y != 0"),
            ("x ≤ y", "x <= y"),
            ("0 < y × x ≡ 3", "0 < y && x == 3"),
            (
                "x ≡ 1 ⊎ (y ≤ 2 × b ≡ true)",
                "x == 1 || (y <= 2 && b == true)",
            ),
            ("(x ≢ y)", "(x != y)"),
        ] {
            assert_eq!(guard_condition(text, &s).unwrap(), rust, "{text}");
        }
        for text in [
            "x ≤ y ⊎ y ≤ x × x ≡ 1",
            "x ≥ y",
            "max x y ≡ 1",
            "z ≡ 1",
            "x ≡ 256",
            "b ≤ true",
            "x ≡ true",
            "(x ≡ 1",
            "x ≡ 1)",
            "",
            "y / 2 ≡ 1",
        ] {
            assert!(guard_condition(text, &s).is_err(), "{text}");
        }
        let mixed = sig("(x: u8, y: u16) -> u8");
        assert!(guard_condition("x ≤ y", &mixed).is_err());
    }

    #[test]
    fn guard_joins_requires_and_refuses_untestable_ones() {
        let s = sig("(x: u8, y: u8) -> u8");
        let contracts = ContractSet {
            clauses: vec![
                accepted("a", ClauseKind::Requires, "y ≢ 0"),
                accepted("b", ClauseKind::Requires, "x ≡ 1 ⊎ x ≡ 2"),
                Clause::candidate("c", ClauseKind::Requires, "x ≡ 9", 3),
            ],
            ..ContractSet::default()
        };
        let guard = render_guard("f", &s, &contracts).unwrap();
        assert!(guard.contains("if (y != 0) && (x == 1 || x == 2) {"));
        assert!(guard.contains("        None\n"));
        let bad = ContractSet {
            clauses: vec![accepted("a", ClauseKind::Requires, "specs.ok x")],
            ..ContractSet::default()
        };
        assert!(render("f", &s, &PortOptions::default(), &bad).is_err());
    }

    #[test]
    fn templates_carry_no_upstream_text() {
        for template in [
            MODULE_BAZEL,
            BAZELRC,
            BAZELVERSION,
            PORT_BUILD,
            GUARD_BUILD,
            HARNESS_BUILD,
            LIB_RT,
            GUARD_RT,
            AUTO_LIB_ANTT,
            HARNESS_MAIN,
        ] {
            for marker in ["Anthropic", "SPDX", "Copyright", "Apache"] {
                assert!(!template.contains(marker), "{marker} in {template}");
            }
        }
    }

    #[test]
    fn user_owned_paths() {
        for path in [
            PORT_LIB,
            "port/src/a/b.rt",
            "port/specs/Lib.antt",
            PORT_PROOFS_LIB,
        ] {
            assert!(is_user_owned(path), "{path}");
        }
        for path in [
            "port/BUILD.bazel",
            "port/src/x.rs",
            GUARD_LIB,
            "MODULE.bazel",
        ] {
            assert!(!is_user_owned(path), "{path}");
        }
    }

    fn project(contracts: Option<&ContractSet>) -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        let manifest = Manifest {
            lang: SourceLang::Python,
            file: PathBuf::from("max.py"),
            func: "max".to_owned(),
            sig: sig("(x: u8, y: u8) -> u8"),
            port: Default::default(),
            worker: None,
            workers: BTreeMap::new(),
        };
        manifest.create(temp.path()).unwrap();
        if let Some(contracts) = contracts {
            contracts.save(&temp.path().join(CONTRACTS_FILE)).unwrap();
        }
        temp
    }

    fn global(dir: &Path) -> Global {
        Global {
            dir: Some(dir.to_owned()),
            worker: None,
            json: false,
        }
    }

    #[test]
    fn run_writes_the_workspace() {
        let temp = project(Some(&max_contracts()));
        let g = global(temp.path());
        assert_eq!(run(&g, &ScaffoldArgs { force: false }).unwrap(), EXIT_PASS);
        let tree = read_tree(&temp.path().join(WORKSPACE_DIR));
        let expected = render(
            "max",
            &sig("(x: u8, y: u8) -> u8"),
            &PortOptions::default(),
            &max_contracts(),
        )
        .unwrap();
        assert_eq!(tree, expected);
        // A rerun with nothing changed overwrites nothing and succeeds.
        assert_eq!(run(&g, &ScaffoldArgs { force: false }).unwrap(), EXIT_PASS);
    }

    #[test]
    fn run_refuses_to_overwrite_without_force() {
        let temp = project(None);
        let g = global(temp.path());
        assert_eq!(run(&g, &ScaffoldArgs { force: false }).unwrap(), EXIT_PASS);
        let root = temp.path().join(WORKSPACE_DIR);
        let guard = root.join(GUARD_LIB);
        fs::write(&guard, "edited\n").unwrap();
        assert_eq!(run(&g, &ScaffoldArgs { force: false }).unwrap(), EXIT_USAGE);
        assert_eq!(fs::read_to_string(&guard).unwrap(), "edited\n");
        assert_eq!(run(&g, &ScaffoldArgs { force: true }).unwrap(), EXIT_PASS);
        assert_ne!(fs::read_to_string(&guard).unwrap(), "edited\n");
    }

    #[test]
    fn force_never_touches_user_files() {
        let temp = project(Some(&max_contracts()));
        let g = global(temp.path());
        let root = temp.path().join(WORKSPACE_DIR);
        let user = [
            (PORT_LIB, "pub fn max(x: u8, y: u8) -> u8 { x }\n"),
            (PORT_PROOFS_LIB, "-- mine\n"),
            ("port/specs/Lib.antt", "-- spec\n"),
        ];
        for (path, content) in user {
            let target = root.join(path);
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::write(target, content).unwrap();
        }
        fs::write(root.join("MODULE.bazel"), "stale\n").unwrap();
        assert_eq!(run(&g, &ScaffoldArgs { force: false }).unwrap(), EXIT_USAGE);
        assert_eq!(run(&g, &ScaffoldArgs { force: true }).unwrap(), EXIT_PASS);
        for (path, content) in user {
            assert_eq!(
                fs::read_to_string(root.join(path)).unwrap(),
                content,
                "{path}"
            );
        }
        assert!(
            fs::read_to_string(root.join("MODULE.bazel"))
                .unwrap()
                .contains(RATTLE_ROOT)
        );
    }

    #[test]
    fn user_port_alone_is_not_a_conflict() {
        let temp = project(None);
        let root = temp.path().join(WORKSPACE_DIR);
        fs::create_dir_all(root.join("port/src")).unwrap();
        fs::write(root.join(PORT_LIB), "mine\n").unwrap();
        let g = global(temp.path());
        assert_eq!(run(&g, &ScaffoldArgs { force: false }).unwrap(), EXIT_PASS);
        assert_eq!(fs::read_to_string(root.join(PORT_LIB)).unwrap(), "mine\n");
        assert!(root.join(GUARD_LIB).is_file());
    }

    #[test]
    fn run_without_manifest_is_a_usage_error() {
        let temp = tempfile::tempdir().unwrap();
        let g = global(temp.path());
        assert_eq!(run(&g, &ScaffoldArgs { force: false }).unwrap(), EXIT_USAGE);
        assert!(!temp.path().join(WORKSPACE_DIR).exists());
    }
}
