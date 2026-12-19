//! Atomic installation and freezing of accepted contract clauses.

use std::collections::HashSet;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Serialize;

use crate::cli::{AcceptArgs, EXIT_PASS, EXIT_USAGE, Global};
use crate::manifest::{self, Manifest};
use crate::model::{CONTRACTS_FILE, ClauseKind, ClauseStatus, ContractSet, Sig, write_atomic};
use crate::report::NOT_PROVED;
use crate::scaffold::{self, AUTO_LIB_ANTT, GUARD_LIB, PORT_LIB, PORT_PROOFS_LIB, WORKSPACE_DIR};

/// Port specs directory relative to `rattle/`.
pub const PORT_SPECS_DIR: &str = "port/specs";

/// Port sources directory relative to `rattle/`.
const PORT_SRC_DIR: &str = "port/src";

/// Summary of an `accept` run for human and JSON output.
#[derive(Debug, Clone, Serialize)]
pub struct AcceptReport {
    /// Function name from the manifest.
    pub func: String,
    /// Identifiers of all installed (accepted or proved) clauses in emission order.
    pub installed_ids: Vec<String>,
    /// Installed clause lines written into `rattle/port/src/lib.rt`.
    pub clauses: Vec<String>,
    /// Frozen SHA-256 over accepted and proved clauses.
    pub clauses_sha256: String,
    /// Frozen SHA-256 over `rattle/port/specs/`.
    pub specs_sha256: String,
    /// Whether any file on disk changed during this run.
    pub changed: bool,
    /// Required honesty notices.
    pub honesty: Vec<&'static str>,
}

impl AcceptReport {
    /// Writes a human-readable or JSON report followed by a trailing newline.
    pub fn write(&self, mut writer: impl Write, json: bool) -> io::Result<()> {
        if json {
            serde_json::to_writer(&mut writer, self)?;
            return writeln!(writer);
        }
        writeln!(
            writer,
            "Accepted {} clause(s) for {}:",
            self.clauses.len(),
            self.func
        )?;
        for line in &self.clauses {
            writeln!(writer, "{line}")?;
        }
        writeln!(writer, "clauses_sha256: {}", self.clauses_sha256)?;
        writeln!(writer, "specs_sha256: {}", self.specs_sha256)?;
        for notice in &self.honesty {
            writeln!(writer, "{notice}")?;
        }
        Ok(())
    }
}

/// Implements the `accept` subcommand.
pub fn accept(g: &Global, a: &AcceptArgs) -> Result<i32> {
    let dir = g
        .dir
        .as_deref()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    match accept_project(&dir, a) {
        Ok(report) => {
            report
                .write(io::stdout().lock(), g.json)
                .context("writing accept report")?;
            Ok(EXIT_PASS)
        }
        Err(err) => {
            eprintln!("error: {err:#}");
            Ok(EXIT_USAGE)
        }
    }
}

/// Atomically installs and freezes the selected clauses for a project directory.
pub fn accept_project(dir: &Path, args: &AcceptArgs) -> Result<AcceptReport> {
    accept_with_writer(dir, args, write_atomic)
}

/// Computes the frozen SHA-256 of `rattle/port/specs/`.
///
/// A missing `specs/` directory hashes identically to an empty directory (`sha256(b"")`).
/// If the path exists it must be a regular directory whose contents are hashed with
/// [`manifest::tree_sha256`].
pub fn specs_sha256(specs_dir: &Path) -> Result<String> {
    match fs::symlink_metadata(specs_dir) {
        Ok(meta) if meta.is_dir() => manifest::tree_sha256(specs_dir),
        Ok(_) => bail!("{} is not a directory", specs_dir.display()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(manifest::sha256(b"")),
        Err(err) => Err(err).with_context(|| format!("inspecting {}", specs_dir.display())),
    }
}

/// Verifies that frozen contract hashes and `rattle/port/src/lib.rt` match `contracts.toml`.
///
/// Used by `gate` and `prove` to detect edited accepted clauses or modified `specs/` files.
pub fn verify_frozen(dir: &Path) -> Result<()> {
    let manifest = Manifest::load(dir)?;
    let contracts = ContractSet::load(dir)?;

    let frozen_clauses = contracts
        .clauses_sha256
        .as_deref()
        .context("contracts are not frozen; run `rattle-anything accept`")?;
    let frozen_specs = contracts
        .specs_sha256
        .as_deref()
        .context("specs are not frozen; run `rattle-anything accept`")?;

    let expected_lines = expected_clause_lines(&contracts);
    ensure!(
        !expected_lines.is_empty(),
        "no accepted clauses in {CONTRACTS_FILE}"
    );

    let actual_clauses = contracts.accepted_clauses_sha256();
    ensure!(
        actual_clauses == frozen_clauses,
        "accepted clauses in {CONTRACTS_FILE} do not match frozen clauses_sha256"
    );

    let specs_dir = dir.join(WORKSPACE_DIR).join(PORT_SPECS_DIR);
    let actual_specs = specs_sha256(&specs_dir)?;
    ensure!(
        actual_specs == frozen_specs,
        "{WORKSPACE_DIR}/{PORT_SPECS_DIR} does not match frozen specs_sha256"
    );

    let lib_path = dir.join(WORKSPACE_DIR).join(PORT_LIB);
    let lib_text =
        fs::read_to_string(&lib_path).with_context(|| format!("reading {}", lib_path.display()))?;
    let parsed = parse_target_fn(&lib_text, &manifest.func, &manifest.sig)
        .with_context(|| format!("checking {}", lib_path.display()))?;
    check_single_definition(dir, &manifest.func)?;

    ensure!(
        parsed.clause_lines == expected_lines,
        "clauses on `pub fn {}` in {WORKSPACE_DIR}/{PORT_LIB} do not match frozen {CONTRACTS_FILE}",
        manifest.func
    );

    Ok(())
}

struct StagedWrite {
    path: PathBuf,
    new_bytes: Vec<u8>,
    original: Option<Vec<u8>>,
}

fn accept_with_writer<W>(dir: &Path, args: &AcceptArgs, mut writer: W) -> Result<AcceptReport>
where
    W: FnMut(&Path, &[u8]) -> Result<()>,
{
    ensure!(
        args.all ^ !args.ids.is_empty(),
        "pass either one or more clause ids or --all"
    );

    let manifest = Manifest::load(dir)?;
    let existing = ContractSet::load(dir)?;
    ensure!(
        !existing.clauses.is_empty(),
        "no clauses found in {CONTRACTS_FILE}; run `rattle-anything infer` first"
    );

    let selected: HashSet<&str> = if args.all {
        existing.clauses.iter().map(|c| c.id.as_str()).collect()
    } else {
        let mut set = HashSet::with_capacity(args.ids.len());
        for id in &args.ids {
            ensure!(
                existing.clauses.iter().any(|c| c.id == *id),
                "unknown clause id {id:?} in {CONTRACTS_FILE}"
            );
            set.insert(id.as_str());
        }
        set
    };

    let mut updated = existing.clone();
    for clause in &mut updated.clauses {
        if selected.contains(clause.id.as_str()) {
            clause.accept();
        }
    }
    let new_clauses_sha = updated.accepted_clauses_sha256();

    let workspace = dir.join(WORKSPACE_DIR);
    let specs_sha = specs_sha256(&workspace.join(PORT_SPECS_DIR))?;
    // Proofs hold only for the frozen clauses and specs, so any change to either demotes all.
    let clauses_changed = existing
        .clauses_sha256
        .as_ref()
        .is_some_and(|frozen| *frozen != new_clauses_sha);
    let specs_changed = existing
        .specs_sha256
        .as_ref()
        .is_some_and(|frozen| *frozen != specs_sha);
    if clauses_changed || specs_changed {
        for clause in &mut updated.clauses {
            clause.demote();
        }
    }
    updated.clauses_sha256 = Some(new_clauses_sha.clone());
    updated.specs_sha256 = Some(specs_sha.clone());

    let clause_lines = expected_clause_lines(&updated);
    ensure!(
        !clause_lines.is_empty(),
        "no clauses selected for installation"
    );

    // Stage every file's complete new content in memory before touching disk.
    let lib_path = workspace.join(PORT_LIB);
    let lib_original = fs::read(&lib_path).with_context(|| {
        format!(
            "reading {} (create or scaffold the port first)",
            lib_path.display()
        )
    })?;
    let lib_text = String::from_utf8(lib_original.clone())
        .with_context(|| format!("{} is not valid UTF-8", lib_path.display()))?;
    let lib_new = rewrite_port_clauses(&lib_text, &manifest.func, &manifest.sig, &clause_lines)
        .with_context(|| format!("refusing to edit {}", lib_path.display()))?;
    check_single_definition(dir, &manifest.func)
        .with_context(|| format!("refusing to edit {}", lib_path.display()))?;

    let guard_path = workspace.join(GUARD_LIB);
    let guard_original = read_optional(&guard_path)?;
    let guard_new = scaffold::render_guard(&manifest.func, &manifest.sig, &updated)?;

    let proofs_path = workspace.join(PORT_PROOFS_LIB);
    let proofs_original = read_optional(&proofs_path)?;
    let proofs_new = ensure_auto_opt_in(proofs_original.as_deref())?;

    let contracts_path = dir.join(CONTRACTS_FILE);
    let contracts_original = Some(
        fs::read(&contracts_path)
            .with_context(|| format!("reading {}", contracts_path.display()))?,
    );
    let contracts_new = encode_contracts(&updated)?;

    let staged = vec![
        StagedWrite {
            path: lib_path,
            new_bytes: lib_new.into_bytes(),
            original: Some(lib_original),
        },
        StagedWrite {
            path: proofs_path,
            new_bytes: proofs_new,
            original: proofs_original,
        },
        StagedWrite {
            path: guard_path,
            new_bytes: guard_new.into_bytes(),
            original: guard_original,
        },
        StagedWrite {
            path: contracts_path,
            new_bytes: contracts_new,
            original: contracts_original,
        },
    ];

    let changed = commit_staged(&staged, &mut writer)?;

    let installed_ids = installed_clause_ids(&updated);

    Ok(AcceptReport {
        func: manifest.func,
        installed_ids,
        clauses: clause_lines,
        clauses_sha256: new_clauses_sha,
        specs_sha256: specs_sha,
        changed,
        honesty: vec![NOT_PROVED],
    })
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("reading {}", path.display())),
    }
}

fn encode_contracts(contracts: &ContractSet) -> Result<Vec<u8>> {
    let mut text = toml::to_string(contracts).context("serializing contracts.toml")?;
    if !text.ends_with('\n') {
        text.push('\n');
    }
    Ok(text.into_bytes())
}

fn ensure_auto_opt_in(existing: Option<&[u8]>) -> Result<Vec<u8>> {
    let Some(bytes) = existing else {
        return Ok(AUTO_LIB_ANTT.as_bytes().to_vec());
    };
    let text = std::str::from_utf8(bytes)
        .with_context(|| format!("{WORKSPACE_DIR}/{PORT_PROOFS_LIB} is not valid UTF-8"))?;
    let has_default_tactic = text.lines().any(|line| {
        let trimmed = line.trim_start();
        !trimmed.starts_with("--") && trimmed.contains("default_tactic")
    });
    if has_default_tactic {
        return Ok(bytes.to_vec());
    }
    let mut out = text.to_owned();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(AUTO_LIB_ANTT);
    Ok(out.into_bytes())
}

/// Ensures `dir` exists and appends every directory newly created to `created_dirs`.
fn create_dirs_tracked(dir: &Path, created_dirs: &mut Vec<PathBuf>) -> Result<()> {
    let mut missing = Vec::new();
    let mut cursor = dir;
    while !cursor.exists() {
        missing.push(cursor.to_path_buf());
        match cursor.parent() {
            Some(parent) => cursor = parent,
            None => break,
        }
    }
    for dir_to_create in missing.into_iter().rev() {
        fs::create_dir(&dir_to_create)
            .with_context(|| format!("creating {}", dir_to_create.display()))?;
        created_dirs.push(dir_to_create);
    }
    Ok(())
}

fn commit_staged<W>(staged: &[StagedWrite], writer: &mut W) -> Result<bool>
where
    W: FnMut(&Path, &[u8]) -> Result<()>,
{
    let mut written_indices = Vec::new();
    let mut created_dirs = Vec::new();

    for (index, entry) in staged.iter().enumerate() {
        if entry.original.as_deref() == Some(entry.new_bytes.as_slice()) {
            continue;
        }
        let step_result: Result<()> = (|| {
            if let Some(parent) = entry.path.parent() {
                create_dirs_tracked(parent, &mut created_dirs)?;
            }
            writer(&entry.path, &entry.new_bytes)?;
            Ok(())
        })();
        if let Err(err) = step_result {
            let failures = rollback(staged, &written_indices, &created_dirs);
            if failures.is_empty() {
                return Err(err);
            }
            return Err(err.context(format!(
                "rolling back also failed, the tree is partly installed: {}",
                failures.join("; ")
            )));
        }
        written_indices.push(index);
    }

    Ok(!written_indices.is_empty())
}

/// Restores every written file and removes created directories; returns what could not be undone.
fn rollback(
    staged: &[StagedWrite],
    written_indices: &[usize],
    created_dirs: &[PathBuf],
) -> Vec<String> {
    let mut failures = Vec::new();
    for &index in written_indices.iter().rev() {
        let entry = &staged[index];
        let restored = match &entry.original {
            Some(old_bytes) => write_atomic(&entry.path, old_bytes),
            None => fs::remove_file(&entry.path).map_err(anyhow::Error::from),
        };
        if let Err(error) = restored {
            failures.push(format!("{}: {error:#}", entry.path.display()));
        }
    }
    for dir in created_dirs.iter().rev() {
        if let Err(error) = fs::remove_dir(dir) {
            failures.push(format!("{}: {error}", dir.display()));
        }
    }
    failures
}

fn installed_clauses(contracts: &ContractSet) -> Vec<(ClauseKind, &str, &str)> {
    let by_kind = |kind| {
        contracts
            .clauses
            .iter()
            .filter(move |c| c.kind() == kind && c.status() != ClauseStatus::Candidate)
            .map(move |c| (kind, c.text(), c.id.as_str()))
    };
    by_kind(ClauseKind::Requires)
        .chain(by_kind(ClauseKind::Ensures))
        .collect()
}

fn expected_clause_lines(contracts: &ContractSet) -> Vec<String> {
    installed_clauses(contracts)
        .into_iter()
        .map(|(kind, text, _)| format!("    {} {{ {text} }}", kind.as_str()))
        .collect()
}

fn installed_clause_ids(contracts: &ContractSet) -> Vec<String> {
    installed_clauses(contracts)
        .into_iter()
        .map(|(_, _, id)| id.to_owned())
        .collect()
}

// ---------------------------------------------------------------------------
// Strict `pub fn NAME` parser & clause-only rewriter for `port/src/lib.rt`
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct LineSpan<'a> {
    start: usize,
    end_with_newline: usize,
    text: &'a str,
}

#[derive(Debug)]
struct ParsedTargetFn {
    header_start: usize,
    header_sig: String,
    clause_lines: Vec<String>,
    body_start: usize,
}

fn split_lines(source: &str) -> Vec<LineSpan<'_>> {
    let mut lines = Vec::new();
    let mut offset = 0usize;
    while offset < source.len() {
        let rest = &source[offset..];
        let (text, next_offset) = match rest.find('\n') {
            Some(nl) => (&rest[..nl], offset + nl + 1),
            None => (rest, source.len()),
        };
        let text = text.strip_suffix('\r').unwrap_or(text);
        lines.push(LineSpan {
            start: offset,
            end_with_newline: next_offset,
            text,
        });
        offset = next_offset;
    }
    lines
}

#[derive(Default)]
struct LexState {
    block_comment_depth: usize,
    in_string: bool,
    raw_string_hashes: Option<usize>,
    brace_depth: usize,
}

impl LexState {
    fn is_top_level(&self) -> bool {
        self.block_comment_depth == 0
            && !self.in_string
            && self.raw_string_hashes.is_none()
            && self.brace_depth == 0
    }

    /// Advances over one line, appending its code (without comments, strings and char
    /// literals) to `code` and tracking brace depth.
    fn advance_line(&mut self, line: &str, code: &mut Vec<u8>) {
        let bytes = line.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if self.block_comment_depth > 0 {
                if bytes.get(i..i + 2) == Some(b"/*") {
                    self.block_comment_depth += 1;
                    i += 2;
                } else if bytes.get(i..i + 2) == Some(b"*/") {
                    self.block_comment_depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            if let Some(hashes) = self.raw_string_hashes {
                if bytes[i] == b'"'
                    && bytes[i + 1..]
                        .get(..hashes)
                        .is_some_and(|slice| slice.iter().all(|&b| b == b'#'))
                {
                    self.raw_string_hashes = None;
                    i += 1 + hashes;
                } else {
                    i += 1;
                }
                continue;
            }
            if self.in_string {
                if bytes[i] == b'\\' {
                    i += 2;
                } else if bytes[i] == b'"' {
                    self.in_string = false;
                    i += 1;
                } else {
                    i += 1;
                }
                continue;
            }

            if bytes.get(i..i + 2) == Some(b"//") {
                break;
            }
            if bytes.get(i..i + 2) == Some(b"/*") {
                self.block_comment_depth += 1;
                i += 2;
                continue;
            }
            // Raw string literal: r"...", r#"..."#, br"...", cr#"...".
            let prev_is_ident = i > 0 && is_ident_byte(bytes[i - 1]);
            if !prev_is_ident {
                let prefix_len = usize::from(matches!(bytes[i], b'b' | b'c'));
                if bytes.get(i + prefix_len) == Some(&b'r') {
                    let after_r = i + prefix_len + 1;
                    let hashes = bytes[after_r..].iter().take_while(|&&b| b == b'#').count();
                    if bytes.get(after_r + hashes) == Some(&b'"') {
                        self.raw_string_hashes = Some(hashes);
                        i = after_r + hashes + 1;
                        continue;
                    }
                }
            }
            if bytes[i] == b'"' {
                self.in_string = true;
                i += 1;
                continue;
            }
            if bytes[i] == b'\'' {
                // Skip char literals like `'"'` or `'\''` so they don't toggle string state.
                if let Some(skip) = char_literal_len(&line[i..]) {
                    code.push(b' ');
                    i += skip;
                    continue;
                }
            }
            match bytes[i] {
                b'{' => self.brace_depth += 1,
                b'}' => self.brace_depth = self.brace_depth.saturating_sub(1),
                _ => {}
            }
            code.push(bytes[i]);
            i += 1;
        }
        code.push(b'\n');
    }
}

/// Returns `source` with comments, strings and char literals removed.
fn code_only(source: &str) -> String {
    let mut state = LexState::default();
    let mut code = Vec::with_capacity(source.len());
    for line in split_lines(source) {
        state.advance_line(line.text, &mut code);
    }
    String::from_utf8_lossy(&code).into_owned()
}

/// Splits code into identifier tokens (raw `r#name` reads as `name`) and punctuation bytes.
fn code_tokens(code: &str) -> Vec<&str> {
    let bytes = code.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
        } else if is_ident_byte(b) || b >= 0x80 {
            if bytes[i..].starts_with(b"r#") && bytes.get(i + 2).is_some_and(|&n| is_ident_byte(n))
            {
                i += 2;
            }
            let start = i;
            while i < bytes.len() && (is_ident_byte(bytes[i]) || bytes[i] >= 0x80) {
                i += 1;
            }
            tokens.push(&code[start..i]);
        } else {
            tokens.push(&code[i..i + 1]);
            i += 1;
        }
    }
    tokens
}

/// Rust keywords that may precede `!` without starting a macro call, as in `if !(a)`.
const KEYWORDS: &[&str] = &[
    "as", "async", "await", "box", "break", "const", "continue", "crate", "dyn", "else", "enum",
    "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move",
    "mut", "pub", "ref", "return", "self", "Self", "static", "struct", "super", "trait", "true",
    "type", "unsafe", "use", "where", "while", "yield",
];

/// Refuses code that can compile the contracted function out or define it out of sight:
/// any `cfg` or `cfg_attr`, any macro definition, and any macro call that names `func`.
fn check_no_hidden_definition(tokens: &[&str], func: &str, shown: &str) -> Result<()> {
    for (index, &token) in tokens.iter().enumerate() {
        ensure!(
            !matches!(token, "cfg" | "cfg_attr"),
            "{shown}: `{token}` is not allowed in the port; conditional code is neither checked nor proved"
        );
        ensure!(
            !matches!(token, "macro_rules" | "macro"),
            "{shown}: macro definitions are not allowed in the port"
        );
        let starts_call = token.bytes().all(is_ident_byte)
            && !KEYWORDS.contains(&token)
            && tokens.get(index + 1) == Some(&"!")
            && matches!(tokens.get(index + 2), Some(&("(" | "[" | "{")));
        if starts_call {
            let mut depth = 0usize;
            for &inner in &tokens[index + 2..] {
                match inner {
                    "(" | "[" | "{" => depth += 1,
                    ")" | "]" | "}" => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => ensure!(
                        inner != func,
                        "{shown}: the macro call `{token}!` must not name `{func}`"
                    ),
                }
            }
        }
    }
    Ok(())
}

/// Refuses port sources unless `fn <func>` is defined exactly once across
/// `rattle/port/src/**/*.rt`, no `use` item brings another `<func>` into scope, and no
/// `cfg` or macro can hide or replace the definition.
fn check_single_definition(dir: &Path, func: &str) -> Result<()> {
    let src_dir = dir.join(WORKSPACE_DIR).join(PORT_SRC_DIR);
    let mut files = Vec::new();
    collect_rt_files(&src_dir, &mut files)?;
    let mut definitions = 0usize;
    for path in &files {
        let source =
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let code = code_only(&source);
        let tokens = code_tokens(&code);
        let shown = path.strip_prefix(dir).unwrap_or(path).display();
        check_no_hidden_definition(&tokens, func, &shown.to_string())?;
        for (index, pair) in tokens.windows(2).enumerate() {
            if pair == ["fn", func] {
                definitions += 1;
            }
            if pair[0] == "use" {
                let statement = tokens[index + 1..].iter().take_while(|&&t| t != ";");
                ensure!(
                    !statement.into_iter().any(|&t| t == func),
                    "{shown}: `use` items naming `{func}` are not allowed"
                );
            }
        }
    }
    ensure!(
        definitions == 1,
        "expected exactly one `fn {func}` across {WORKSPACE_DIR}/{PORT_SRC_DIR}/**/*.rt, found {definitions}"
    );
    Ok(())
}

fn collect_rt_files(dir: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    let mut entries = fs::read_dir(dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_rt_files(&path, files)?;
        } else if path.extension().is_some_and(|ext| ext == "rt") {
            files.push(path);
        }
    }
    Ok(())
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn char_literal_len(rest: &str) -> Option<usize> {
    let body = rest.strip_prefix('\'')?;
    if let Some(escaped) = body.strip_prefix('\\') {
        let mut chars = escaped.char_indices();
        let (_, first) = chars.next()?;
        let after_escape = if first == '\'' || first == '\\' || first == '"' {
            1
        } else {
            escaped.find('\'')?
        };
        if escaped.as_bytes().get(after_escape) == Some(&b'\'') {
            return Some(2 + after_escape + 1);
        }
        None
    } else {
        let ch = body.chars().next()?;
        let len = ch.len_utf8();
        if body.as_bytes().get(len) == Some(&b'\'') {
            Some(1 + len + 1)
        } else {
            None
        }
    }
}

/// Checks if a top-level line declares `pub fn <func>` (with exact identifier boundary).
fn starts_pub_fn(line: &str, func: &str) -> Option<usize> {
    let after_pub = line.strip_prefix("pub fn ")?;
    let after_name = after_pub.strip_prefix(func)?;
    if after_name
        .as_bytes()
        .first()
        .is_some_and(|&b| is_ident_byte(b))
    {
        return None;
    }
    Some("pub fn ".len() + func.len())
}

/// Validates a single-line `requires { ... }` or `ensures { ... }` clause between signature and `{`.
fn is_valid_clause_line(line: &str) -> bool {
    let trimmed = line.trim();
    let rest = if let Some(r) = trimmed.strip_prefix("requires") {
        r
    } else if let Some(r) = trimmed.strip_prefix("ensures") {
        r
    } else {
        return false;
    };
    if !rest.starts_with(char::is_whitespace) {
        return false;
    }
    let braced = rest.trim_start();
    if !braced.starts_with('{') || !braced.ends_with('}') {
        return false;
    }
    // Verify the opening `{` matches the final `}` (rejecting `requires { a } ensures { b }` or `{ body }`).
    let mut depth = 0usize;
    for (idx, ch) in braced.char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return idx + ch.len_utf8() == braced.len();
                }
            }
            _ => {}
        }
    }
    false
}

fn parse_target_fn(source: &str, func: &str, expected_sig: &Sig) -> Result<ParsedTargetFn> {
    let lines = split_lines(source);
    let mut state = LexState::default();
    let mut matches = Vec::new();
    let mut code = Vec::new();

    for (idx, line) in lines.iter().enumerate() {
        if state.is_top_level()
            && let Some(sig_offset) = starts_pub_fn(line.text, func)
        {
            matches.push((idx, sig_offset));
        }
        state.advance_line(line.text, &mut code);
    }

    ensure!(
        !matches.is_empty(),
        "expected top-level `pub fn {func}(...) -> ...` in {WORKSPACE_DIR}/{PORT_LIB}"
    );
    ensure!(
        matches.len() == 1,
        "found multiple definitions of `pub fn {func}` in {WORKSPACE_DIR}/{PORT_LIB}"
    );

    let (header_idx, sig_offset) = matches[0];
    let attributes = lines[..header_idx]
        .iter()
        .rev()
        .map(|line| line.text.trim())
        .take_while(|text| text.starts_with("#["));
    for attribute in attributes {
        ensure!(
            !attribute.starts_with("#[cfg"),
            "`pub fn {func}` must not be conditionally compiled ({attribute})"
        );
    }
    let header_line = &lines[header_idx];
    let after_name = &header_line.text[sig_offset..];
    ensure!(
        after_name.starts_with('('),
        "unexpected function shape for `pub fn {func}`: expected `(` immediately after name"
    );

    let trimmed_after = after_name.trim_end();
    let (sig_str, same_line_brace) = if let Some(before_brace) = trimmed_after.strip_suffix('{') {
        (before_brace.trim_end(), true)
    } else {
        (trimmed_after, false)
    };

    let parsed_sig: Sig = sig_str.parse().map_err(|err| {
        anyhow!(
            "unexpected function shape for `pub fn {func}`: cannot parse signature {sig_str:?}: {err}"
        )
    })?;
    ensure!(
        parsed_sig == *expected_sig,
        "signature of `pub fn {func}` ({parsed_sig}) does not match manifest ({expected_sig})"
    );

    let header_sig = format!("pub fn {func}{sig_str}");

    let (clause_lines, body_start) = if same_line_brace {
        (Vec::new(), header_line.end_with_newline)
    } else {
        let mut cursor = header_idx + 1;
        let mut clauses = Vec::new();
        let brace_idx = loop {
            let Some(line) = lines.get(cursor) else {
                bail!("unexpected function shape for `pub fn {func}`: missing opening `{{`");
            };
            if line.text.trim() == "{" {
                break cursor;
            }
            ensure!(
                is_valid_clause_line(line.text),
                "unexpected function shape for `pub fn {func}`: unexpected line {:?} before `{{`",
                line.text
            );
            clauses.push(line.text.to_owned());
            cursor += 1;
        };
        (clauses, lines[brace_idx].end_with_newline)
    };

    ensure!(
        !source[body_start..].trim().is_empty(),
        "unexpected function shape for `pub fn {func}`: missing function body"
    );

    Ok(ParsedTargetFn {
        header_start: header_line.start,
        header_sig,
        clause_lines,
        body_start,
    })
}

fn rewrite_port_clauses(
    source: &str,
    func: &str,
    expected_sig: &Sig,
    clause_lines: &[String],
) -> Result<String> {
    let parsed = parse_target_fn(source, func, expected_sig)?;
    let mut out = String::with_capacity(source.len() + clause_lines.len() * 40);
    out.push_str(&source[..parsed.header_start]);
    out.push_str(&parsed.header_sig);
    out.push('\n');
    for line in clause_lines {
        out.push_str(line);
        out.push('\n');
    }
    out.push_str("{\n");
    out.push_str(&source[parsed.body_start..]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    use crate::cli::{Cli, ScaffoldArgs, dispatch};
    use crate::model::{Clause, ProvedBuild};
    use crate::scaffold;
    use clap::Parser;

    fn copy_dir_all(src: &Path, dst: &Path) {
        fs::create_dir_all(dst).unwrap();
        for entry in fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let ty = entry.file_type().unwrap();
            let target = dst.join(entry.file_name());
            if ty.is_dir() {
                copy_dir_all(&entry.path(), &target);
            } else {
                fs::copy(entry.path(), target).unwrap();
            }
        }
    }

    fn copy_example(name: &str) -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        let src = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("examples")
            .join(name);
        copy_dir_all(&src, temp.path());
        // Scaffold generated workspace files while preserving the example's contract-free port.
        let global = Global {
            dir: Some(temp.path().to_path_buf()),
            worker: None,
            json: false,
        };
        assert_eq!(
            scaffold::run(&global, &ScaffoldArgs { force: false }).unwrap(),
            EXIT_PASS
        );
        temp
    }

    fn write_candidates(dir: &Path, clauses: Vec<Clause>) {
        let set = ContractSet {
            clauses,
            ..ContractSet::default()
        };
        set.save(&dir.join(CONTRACTS_FILE)).unwrap();
    }

    fn snapshot_tree(root: &Path) -> (Vec<String>, BTreeMap<String, Vec<u8>>) {
        fn walk(
            root: &Path,
            dir: &Path,
            dirs: &mut Vec<String>,
            files: &mut BTreeMap<String, Vec<u8>>,
        ) {
            for entry in fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .replace('\\', "/");
                if entry.file_type().unwrap().is_dir() {
                    dirs.push(rel);
                    walk(root, &path, dirs, files);
                } else {
                    files.insert(rel, fs::read(&path).unwrap());
                }
            }
        }
        let mut dirs = Vec::new();
        let mut files = BTreeMap::new();
        walk(root, root, &mut dirs, &mut files);
        dirs.sort();
        (dirs, files)
    }

    #[test]
    fn accept_installs_clauses_opt_in_guard_and_hashes_on_max() {
        let temp = copy_example("max");
        write_candidates(
            temp.path(),
            vec![
                Clause::candidate("max_x_y", ClauseKind::Ensures, "result ≡ max x y", 256),
                Clause::candidate("x_le_result", ClauseKind::Ensures, "x ≤ result", 256),
            ],
        );

        let args = AcceptArgs {
            ids: vec!["max_x_y".into()],
            all: false,
        };
        let report = accept_project(temp.path(), &args).unwrap();
        assert!(report.changed);
        assert_eq!(report.installed_ids, vec!["max_x_y"]);

        let lib = fs::read_to_string(temp.path().join(WORKSPACE_DIR).join(PORT_LIB)).unwrap();
        assert_eq!(
            lib,
            concat!(
                "//! Port of the Python `max` over two unsigned bytes.\n",
                "\n",
                "pub fn max(x: u8, y: u8) -> u8\n",
                "    ensures { result ≡ max x y }\n",
                "{\n",
                "    if x < y { y } else { x }\n",
                "}\n",
            )
        );

        let proofs =
            fs::read_to_string(temp.path().join(WORKSPACE_DIR).join(PORT_PROOFS_LIB)).unwrap();
        assert_eq!(proofs, AUTO_LIB_ANTT);

        let guard = fs::read_to_string(temp.path().join(WORKSPACE_DIR).join(GUARD_LIB)).unwrap();
        assert!(guard.contains("if true {"));

        let saved = ContractSet::load(temp.path()).unwrap();
        assert_eq!(saved.clauses[0].status(), ClauseStatus::Accepted);
        assert_eq!(saved.clauses[1].status(), ClauseStatus::Candidate);
        assert_eq!(
            saved.clauses_sha256.as_deref(),
            Some(saved.accepted_clauses_sha256().as_str())
        );
        assert_eq!(
            saved.specs_sha256.as_deref(),
            Some(manifest::sha256(b"").as_str())
        );

        verify_frozen(temp.path()).unwrap();
    }

    #[test]
    fn accept_on_div_updates_guard_with_requires() {
        let temp = copy_example("div");
        write_candidates(
            temp.path(),
            vec![
                Clause::candidate("req_y_ne_0", ClauseKind::Requires, "y ≢ 0", 256),
                Clause::candidate("result_le_x", ClauseKind::Ensures, "result ≤ x", 255),
            ],
        );

        let args = AcceptArgs {
            ids: Vec::new(),
            all: true,
        };
        let report = accept_project(temp.path(), &args).unwrap();
        assert!(report.changed);

        let lib = fs::read_to_string(temp.path().join(WORKSPACE_DIR).join(PORT_LIB)).unwrap();
        assert!(lib.contains("    requires { y ≢ 0 }\n    ensures { result ≤ x }\n{\n"));

        let guard = fs::read_to_string(temp.path().join(WORKSPACE_DIR).join(GUARD_LIB)).unwrap();
        assert!(guard.contains("if y != 0 {"), "{guard}");

        verify_frozen(temp.path()).unwrap();
    }

    #[test]
    fn rerun_changes_nothing_and_is_byte_identical() {
        let temp = copy_example("max");
        write_candidates(
            temp.path(),
            vec![Clause::candidate(
                "max_x_y",
                ClauseKind::Ensures,
                "result ≡ max x y",
                256,
            )],
        );

        let args = AcceptArgs {
            ids: Vec::new(),
            all: true,
        };
        let first = accept_project(temp.path(), &args).unwrap();
        assert!(first.changed);
        let before = snapshot_tree(temp.path());

        let second = accept_project(temp.path(), &args).unwrap();
        assert!(!second.changed);
        let after = snapshot_tree(temp.path());
        assert_eq!(before, after);

        // Rerunning after a clause was proved also preserves Proved status and bytes.
        let mut set = ContractSet::load(temp.path()).unwrap();
        let build = ProvedBuild::real_worker("real-build-1", temp.path()).unwrap();
        set.clauses[0].mark_proved(&build).unwrap();
        set.save(&temp.path().join(CONTRACTS_FILE)).unwrap();

        let before_proved = snapshot_tree(temp.path());
        let third = accept_project(temp.path(), &args).unwrap();
        assert!(!third.changed);
        assert_eq!(before_proved, snapshot_tree(temp.path()));
        assert_eq!(
            ContractSet::load(temp.path()).unwrap().clauses[0].status(),
            ClauseStatus::Proved
        );
    }

    #[test]
    fn injected_write_failure_restores_tree_byte_identically() {
        // Test failing on each of the 4 staged writes (lib.rt, Lib.antt, guard, contracts.toml).
        for fail_on_write in 0..4 {
            let temp = copy_example("div");
            write_candidates(
                temp.path(),
                vec![Clause::candidate(
                    "req_y_ne_0",
                    ClauseKind::Requires,
                    "y ≢ 0",
                    256,
                )],
            );

            let before = snapshot_tree(temp.path());
            let mut calls = 0usize;
            let result = accept_with_writer(
                temp.path(),
                &AcceptArgs {
                    ids: Vec::new(),
                    all: true,
                },
                |path, bytes| {
                    let current = calls;
                    calls += 1;
                    if current == fail_on_write {
                        bail!(
                            "injected write failure at step {current} for {}",
                            path.display()
                        );
                    }
                    write_atomic(path, bytes)
                },
            );
            assert!(result.is_err(), "step {fail_on_write} must fail");
            let after = snapshot_tree(temp.path());
            assert_eq!(
                before, after,
                "tree differed after injected failure at write step {fail_on_write}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn failed_rollback_is_reported_with_the_original_error() {
        use std::os::unix::fs::PermissionsExt;

        let temp = copy_example("div");
        write_candidates(
            temp.path(),
            vec![Clause::candidate(
                "req_y_ne_0",
                ClauseKind::Requires,
                "y ≢ 0",
                256,
            )],
        );
        let mut first: Option<PathBuf> = None;
        let result = accept_with_writer(
            temp.path(),
            &AcceptArgs {
                ids: Vec::new(),
                all: true,
            },
            |path, bytes| {
                let Some(first) = &first else {
                    first = Some(path.to_path_buf());
                    return write_atomic(path, bytes);
                };
                // The restore of the first file cannot create its temporary file.
                let parent = first.parent().unwrap();
                fs::set_permissions(parent, fs::Permissions::from_mode(0o500))?;
                bail!("injected write failure for {}", path.display())
            },
        );
        let parent = first.as_ref().unwrap().parent().unwrap();
        fs::set_permissions(parent, fs::Permissions::from_mode(0o755)).unwrap();
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("rolling back also failed"), "{error}");
        assert!(error.contains("injected write failure"), "{error}");
    }

    #[test]
    fn unexpected_function_shapes_are_refused_with_exit_two() {
        let bad_ports = [
            // Missing `pub`
            "fn max(x: u8, y: u8) -> u8 {\n    if x < y { y } else { x }\n}\n",
            // Wrong name
            "pub fn maximum(x: u8, y: u8) -> u8 {\n    if x < y { y } else { x }\n}\n",
            // Wrong signature
            "pub fn max(x: u16, y: u16) -> u16 {\n    if x < y { y } else { x }\n}\n",
            // One-liner body on signature line
            "pub fn max(x: u8, y: u8) -> u8 { if x < y { y } else { x } }\n",
            // Multiline signature
            "pub fn max(\n    x: u8,\n    y: u8,\n) -> u8 {\n    if x < y { y } else { x }\n}\n",
            // Generics
            "pub fn max<T>(x: u8, y: u8) -> u8 {\n    if x < y { y } else { x }\n}\n",
            // Where clause
            "pub fn max(x: u8, y: u8) -> u8\n    where u8: Copy\n{\n    if x < y { y } else { x }\n}\n",
            // Duplicate definition
            "pub fn max(x: u8, y: u8) -> u8 {\n    x\n}\npub fn max(x: u8, y: u8) -> u8 {\n    y\n}\n",
            // Indented inside module
            "mod inner {\n    pub fn max(x: u8, y: u8) -> u8 {\n        x\n    }\n}\n",
            // Multiline clause
            "pub fn max(x: u8, y: u8) -> u8\n    ensures {\n        result ≡ max x y\n    }\n{\n    if x < y { y } else { x }\n}\n",
            // Missing body
            "pub fn max(x: u8, y: u8) -> u8;\n",
            // Unindented decoy inside a module next to an unrecognized real definition
            concat!(
                "mod decoy {\n",
                "pub fn max(x: u8, y: u8) -> u8 {\n    x\n}\n",
                "}\n",
                "pub  fn max(x: u8, y: u8) -> u8 { if x < y { y } else { x } }\n",
            ),
            // Decoy at top level beside a crate-visible real definition
            concat!(
                "pub fn max(x: u8, y: u8) -> u8 {\n    x\n}\n",
                "mod real {\n    pub(crate) fn r#max(x: u8, y: u8) -> u8 { x }\n}\n",
            ),
            // Re-export of another definition
            concat!(
                "pub fn max(x: u8, y: u8) -> u8 {\n    x\n}\n",
                "pub use self::other::max as _;\n",
            ),
            // Conditionally compiled target
            "#[cfg(test)]\npub fn max(x: u8, y: u8) -> u8 {\n    x\n}\n",
        ];

        for bad in bad_ports {
            let temp = copy_example("max");
            write_candidates(
                temp.path(),
                vec![Clause::candidate(
                    "max_x_y",
                    ClauseKind::Ensures,
                    "result ≡ max x y",
                    256,
                )],
            );
            fs::write(temp.path().join(WORKSPACE_DIR).join(PORT_LIB), bad).unwrap();
            let before = snapshot_tree(temp.path());

            let cli = Cli::try_parse_from([
                "rattle-anything",
                "-C",
                temp.path().to_str().unwrap(),
                "accept",
                "--all",
            ])
            .unwrap();
            assert_eq!(dispatch(&cli).unwrap(), EXIT_USAGE, "shape:\n{bad}");
            assert_eq!(before, snapshot_tree(temp.path()), "shape:\n{bad}");
        }
    }

    #[test]
    fn verify_frozen_detects_edited_clause_and_edited_specs() {
        let temp = copy_example("max");
        let specs_dir = temp.path().join(WORKSPACE_DIR).join(PORT_SPECS_DIR);
        fs::create_dir_all(&specs_dir).unwrap();
        let spec_file = specs_dir.join("Lib.antt");
        fs::write(&spec_file, "-- initial spec\n").unwrap();

        write_candidates(
            temp.path(),
            vec![Clause::candidate(
                "max_x_y",
                ClauseKind::Ensures,
                "result ≡ max x y",
                256,
            )],
        );

        // Before accept, verify_frozen must fail.
        assert!(verify_frozen(temp.path()).is_err());

        accept_project(
            temp.path(),
            &AcceptArgs {
                ids: Vec::new(),
                all: true,
            },
        )
        .unwrap();
        verify_frozen(temp.path()).unwrap();

        // 1. Editing an accepted clause in lib.rt is detected.
        let lib_path = temp.path().join(WORKSPACE_DIR).join(PORT_LIB);
        let original_lib = fs::read_to_string(&lib_path).unwrap();
        fs::write(
            &lib_path,
            original_lib.replace("result ≡ max x y", "result ≡ min x y"),
        )
        .unwrap();
        assert!(verify_frozen(temp.path()).is_err());

        // Adding a vacuous clause in lib.rt is detected.
        fs::write(
            &lib_path,
            original_lib.replace(
                "    ensures { result ≡ max x y }\n",
                "    requires { 0 ≡ 1 }\n    ensures { result ≡ max x y }\n",
            ),
        )
        .unwrap();
        assert!(verify_frozen(temp.path()).is_err());

        // Restore lib.rt -> passes again.
        fs::write(&lib_path, &original_lib).unwrap();
        verify_frozen(temp.path()).unwrap();

        // 2. Editing a file in port/specs/ is detected.
        fs::write(&spec_file, "-- modified spec\n").unwrap();
        assert!(verify_frozen(temp.path()).is_err());

        // Adding a new file in port/specs/ is detected.
        fs::write(&spec_file, "-- initial spec\n").unwrap();
        verify_frozen(temp.path()).unwrap();
        let extra_spec = specs_dir.join("Extra.antt");
        fs::write(&extra_spec, "-- extra\n").unwrap();
        assert!(verify_frozen(temp.path()).is_err());
        fs::remove_file(&extra_spec).unwrap();
        verify_frozen(temp.path()).unwrap();

        // 3. Editing contracts.toml clause text directly is detected.
        let contracts_path = temp.path().join(CONTRACTS_FILE);
        let original_contracts = fs::read_to_string(&contracts_path).unwrap();
        fs::write(
            &contracts_path,
            original_contracts.replace("result ≡ max x y", "result ≡ x"),
        )
        .unwrap();
        assert!(verify_frozen(temp.path()).is_err());
    }

    #[test]
    fn verify_frozen_refuses_a_second_definition_in_another_source_file() {
        let temp = proved_max();
        verify_frozen(temp.path()).unwrap();
        let extra = temp.path().join(WORKSPACE_DIR).join("port/src/extra.rt");
        fs::write(&extra, "// fn max in a comment is fine\nfn helper() {}\n").unwrap();
        verify_frozen(temp.path()).unwrap();
        fs::write(&extra, "fn max(x: u8, y: u8) -> u8 {\n    x\n}\n").unwrap();
        let error = verify_frozen(temp.path()).unwrap_err();
        assert!(
            format!("{error:#}").contains("exactly one `fn max`"),
            "{error:#}"
        );
    }

    #[test]
    fn verify_frozen_refuses_cfg_and_macros_that_could_hide_the_port() {
        let temp = proved_max();
        let extra = temp.path().join(WORKSPACE_DIR).join("port/src/extra.rt");
        fs::write(
            &extra,
            "fn helper(x: u8) -> bool { if !(x > 1) { x != 0 } else { false } }\n",
        )
        .unwrap();
        verify_frozen(temp.path()).unwrap();
        for (source, message) in [
            ("#[ cfg(any()) ]\nfn helper() {}\n", "`cfg` is not allowed"),
            ("#[cfg(\nany())]\nfn helper() {}\n", "`cfg` is not allowed"),
            (
                "#[cfg_attr(any(), allow(dead_code))]\nfn helper() {}\n",
                "`cfg_attr` is not allowed",
            ),
            (
                "macro_rules! define { ($n:ident) => { pub fn $n() {} }; }\n",
                "macro definitions",
            ),
            ("fn helper() { wrap!(1, [max]); }\n", "must not name `max`"),
        ] {
            fs::write(&extra, source).unwrap();
            let error = verify_frozen(temp.path()).unwrap_err();
            assert!(
                format!("{error:#}").contains(message),
                "{source}: {error:#}"
            );
        }
    }

    #[test]
    fn ignores_pub_fn_inside_comments_and_strings() {
        let temp = copy_example("max");
        let lib_path = temp.path().join(WORKSPACE_DIR).join(PORT_LIB);
        fs::write(
            &lib_path,
            concat!(
                "//! Comment: pub fn max(x: u8, y: u8) -> u8 {\n",
                "/*\n",
                "pub fn max(x: u8, y: u8) -> u8 {\n",
                "*/\n",
                "#[total]\n",
                "pub fn max(x: u8, y: u8) -> u8 {\n",
                "    let _ = '\"';\n",
                "    if x < y { y } else { x }\n",
                "}\n",
            ),
        )
        .unwrap();
        write_candidates(
            temp.path(),
            vec![Clause::candidate(
                "max_x_y",
                ClauseKind::Ensures,
                "result ≡ max x y",
                256,
            )],
        );

        accept_project(
            temp.path(),
            &AcceptArgs {
                ids: Vec::new(),
                all: true,
            },
        )
        .unwrap();
        verify_frozen(temp.path()).unwrap();
        let updated = fs::read_to_string(&lib_path).unwrap();
        assert!(updated.contains(
            "#[total]\npub fn max(x: u8, y: u8) -> u8\n    ensures { result ≡ max x y }\n{\n"
        ));
    }

    #[test]
    fn adding_new_specs_file_after_accept_without_specs_dir_is_detected() {
        let temp = copy_example("max");
        write_candidates(
            temp.path(),
            vec![Clause::candidate(
                "max_x_y",
                ClauseKind::Ensures,
                "result ≡ max x y",
                256,
            )],
        );
        accept_project(
            temp.path(),
            &AcceptArgs {
                ids: Vec::new(),
                all: true,
            },
        )
        .unwrap();
        verify_frozen(temp.path()).unwrap();

        let specs_dir = temp.path().join(WORKSPACE_DIR).join(PORT_SPECS_DIR);
        fs::create_dir_all(&specs_dir).unwrap();
        fs::write(specs_dir.join("Injected.antt"), "-- planted\n").unwrap();
        assert!(verify_frozen(temp.path()).is_err());
    }

    #[test]
    fn preserves_existing_proofs_when_appending_auto_opt_in() {
        let temp = copy_example("max");
        let proofs_path = temp.path().join(WORKSPACE_DIR).join(PORT_PROOFS_LIB);
        fs::create_dir_all(proofs_path.parent().unwrap()).unwrap();
        fs::write(&proofs_path, "-- user proof file\npub my_lemma = refl\n").unwrap();
        write_candidates(
            temp.path(),
            vec![Clause::candidate(
                "max_x_y",
                ClauseKind::Ensures,
                "result ≡ max x y",
                256,
            )],
        );

        accept_project(
            temp.path(),
            &AcceptArgs {
                ids: Vec::new(),
                all: true,
            },
        )
        .unwrap();
        let proofs = fs::read_to_string(&proofs_path).unwrap();
        assert!(proofs.contains("pub my_lemma = refl"));
        assert!(proofs.contains(AUTO_LIB_ANTT));

        // Rerun is still byte-identical.
        let before = snapshot_tree(temp.path());
        let rerun = accept_project(
            temp.path(),
            &AcceptArgs {
                ids: Vec::new(),
                all: true,
            },
        )
        .unwrap();
        assert!(!rerun.changed);
        assert_eq!(before, snapshot_tree(temp.path()));
    }

    #[test]
    fn rejects_bad_args_unknown_ids_and_untestable_requires_without_modifying_files() {
        let temp = copy_example("div");
        write_candidates(
            temp.path(),
            vec![
                Clause::candidate("req_y_ne_0", ClauseKind::Requires, "y ≢ 0", 256),
                Clause::candidate("opaque_req", ClauseKind::Requires, "specs.ok y", 256),
            ],
        );
        let before = snapshot_tree(temp.path());

        for bad_args in [
            AcceptArgs {
                ids: Vec::new(),
                all: false,
            },
            AcceptArgs {
                ids: vec!["req_y_ne_0".into()],
                all: true,
            },
            AcceptArgs {
                ids: vec!["no_such_id".into()],
                all: false,
            },
            AcceptArgs {
                ids: vec!["opaque_req".into()],
                all: false,
            },
        ] {
            assert!(accept_project(temp.path(), &bad_args).is_err());
            assert_eq!(before, snapshot_tree(temp.path()));
        }
    }

    #[test]
    fn accepting_additional_clause_demotes_previously_proved_clause() {
        let temp = copy_example("max");
        write_candidates(
            temp.path(),
            vec![
                Clause::candidate("max_x_y", ClauseKind::Ensures, "result ≡ max x y", 256),
                Clause::candidate("x_le_result", ClauseKind::Ensures, "x ≤ result", 256),
            ],
        );

        accept_project(
            temp.path(),
            &AcceptArgs {
                ids: vec!["max_x_y".into()],
                all: false,
            },
        )
        .unwrap();
        let mut set = ContractSet::load(temp.path()).unwrap();
        let build = ProvedBuild::real_worker("real-build-7", temp.path()).unwrap();
        set.clauses[0].mark_proved(&build).unwrap();
        set.save(&temp.path().join(CONTRACTS_FILE)).unwrap();

        accept_project(
            temp.path(),
            &AcceptArgs {
                ids: vec!["x_le_result".into()],
                all: false,
            },
        )
        .unwrap();

        let reloaded = ContractSet::load(temp.path()).unwrap();
        assert_eq!(reloaded.clauses[0].status(), ClauseStatus::Accepted);
        assert_eq!(reloaded.clauses[1].status(), ClauseStatus::Accepted);
        verify_frozen(temp.path()).unwrap();
    }

    /// Accepts `max_x_y` on max and records it as proved by a real build.
    fn proved_max() -> tempfile::TempDir {
        let temp = copy_example("max");
        write_candidates(
            temp.path(),
            vec![Clause::candidate(
                "max_x_y",
                ClauseKind::Ensures,
                "result ≡ max x y",
                256,
            )],
        );
        let all = AcceptArgs {
            ids: Vec::new(),
            all: true,
        };
        accept_project(temp.path(), &all).unwrap();
        let mut set = ContractSet::load(temp.path()).unwrap();
        let build = ProvedBuild::real_worker("real-build-7", temp.path()).unwrap();
        set.clauses[0].mark_proved(&build).unwrap();
        set.save(&temp.path().join(CONTRACTS_FILE)).unwrap();
        temp
    }

    fn reaccept_status(dir: &Path) -> ClauseStatus {
        let all = AcceptArgs {
            ids: Vec::new(),
            all: true,
        };
        accept_project(dir, &all).unwrap();
        verify_frozen(dir).unwrap();
        ContractSet::load(dir).unwrap().clauses[0].status()
    }

    #[test]
    fn reaccept_without_changes_keeps_proved_status() {
        let temp = proved_max();
        assert_eq!(reaccept_status(temp.path()), ClauseStatus::Proved);
    }

    #[test]
    fn editing_the_port_after_a_proof_demotes_the_clause_on_load() {
        let temp = proved_max();
        assert_eq!(
            ContractSet::load(temp.path()).unwrap().clauses[0].status(),
            ClauseStatus::Proved
        );
        let contracts_path = temp.path().join(CONTRACTS_FILE);
        let proved = fs::read_to_string(&contracts_path).unwrap();
        let lib = temp.path().join(WORKSPACE_DIR).join(PORT_LIB);
        let source = fs::read_to_string(&lib).unwrap();
        fs::write(&lib, format!("{source}// edited after the proof\n")).unwrap();
        assert_eq!(
            ContractSet::load(temp.path()).unwrap().clauses[0].status(),
            ClauseStatus::Accepted
        );
        fs::write(&lib, source).unwrap();
        assert_eq!(
            ContractSet::load(temp.path()).unwrap().clauses[0].status(),
            ClauseStatus::Proved
        );

        // A proof without a port fingerprint, as hand-written or from an older version.
        let unbound: String = proved
            .lines()
            .filter(|line| !line.starts_with("workspace"))
            .map(|line| format!("{line}\n"))
            .collect();
        assert_ne!(unbound, proved);
        fs::write(&contracts_path, unbound).unwrap();
        assert_eq!(
            ContractSet::load(temp.path()).unwrap().clauses[0].status(),
            ClauseStatus::Accepted
        );
    }

    #[test]
    fn reaccept_after_editing_specs_demotes_proved_clause() {
        let temp = proved_max();
        let specs_dir = temp.path().join(WORKSPACE_DIR).join(PORT_SPECS_DIR);
        fs::create_dir_all(&specs_dir).unwrap();
        fs::write(specs_dir.join("Lib.antt"), "-- new spec\n").unwrap();
        assert!(verify_frozen(temp.path()).is_err());
        assert_eq!(reaccept_status(temp.path()), ClauseStatus::Accepted);
    }

    #[test]
    fn reaccept_after_editing_clause_text_demotes_proved_clause() {
        let temp = proved_max();
        let contracts_path = temp.path().join(CONTRACTS_FILE);
        let original = fs::read_to_string(&contracts_path).unwrap();
        fs::write(
            &contracts_path,
            original.replace("result ≡ max x y", "x ≤ result"),
        )
        .unwrap();
        assert_eq!(reaccept_status(temp.path()), ClauseStatus::Accepted);
    }
}
