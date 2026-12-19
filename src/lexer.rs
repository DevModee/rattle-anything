//! The one Rust lexer behind the port's source checks and the fake toolchain.
//!
//! It follows rustc's lexer wherever a check depends on it: whitespace is rustc's
//! Pattern_White_Space set, block comments nest and separate tokens, `'r` before a quote is a
//! lifetime, a raw string closes only on its own number of hashes, and `r#name` is the
//! identifier `name`. Input rustc rejects, or that this lexer cannot classify, is an error and
//! is never skipped. Non-ASCII characters outside comments and literals are kept, so a caller
//! can refuse them outside `requires` and `ensures` clauses.

use std::fmt;
use std::ops::Range;

/// What a token is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// An identifier or keyword, as in `max` or `fn`.
    Ident,
    /// A raw identifier such as `r#max`; [`Token::name`] drops the `r#`.
    RawIdent,
    /// A lifetime or loop label such as `'a`.
    Lifetime,
    /// An integer or float literal with any suffix.
    Number,
    /// A character or byte literal.
    Char,
    /// A string, byte string or C string literal, raw or not.
    Str,
    /// Punctuation. `::`, `=>`, `==`, `!=`, `->`, `<=`, `>=`, `..`, `&&` and `||` are one token.
    Punct,
    /// A non-ASCII character that is not whitespace, such as `≡` in a clause.
    NonAscii,
}

/// One token with its place in the source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token<'a> {
    pub kind: Kind,
    /// The token exactly as written.
    pub text: &'a str,
    /// Byte offset of the token in the source.
    pub offset: usize,
    /// One-based line on which the token starts.
    pub line: usize,
    /// The decoded value of a string or character literal.
    pub value: Option<String>,
}

impl<'a> Token<'a> {
    /// Byte offset just past the token.
    pub fn end(&self) -> usize {
        self.offset + self.text.len()
    }

    /// The identifier, with a raw identifier's `r#` removed.
    pub fn name(&self) -> Option<&'a str> {
        match self.kind {
            Kind::Ident => Some(self.text),
            Kind::RawIdent => Some(&self.text[2..]),
            _ => None,
        }
    }

    /// Whether this is the keyword or plain identifier `word`, not written as `r#word`.
    pub fn is_keyword(&self, word: &str) -> bool {
        self.kind == Kind::Ident && self.text == word
    }

    /// Whether this is the punctuation `text`.
    pub fn is_punct(&self, text: &str) -> bool {
        self.kind == Kind::Punct && self.text == text
    }
}

/// A non-ASCII character outside comments and literals, whitespace or not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NonAscii {
    pub offset: usize,
    pub line: usize,
    pub character: char,
}

/// Input the lexer refuses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LexError {
    /// One-based line of the problem.
    pub line: usize,
    pub message: String,
}

impl fmt::Display for LexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for LexError {}

/// A lexed source file.
#[derive(Clone, Debug)]
pub struct Lexed<'a> {
    pub tokens: Vec<Token<'a>>,
    /// Every non-ASCII character outside comments and literals, in source order.
    pub non_ascii: Vec<NonAscii>,
}

impl Lexed<'_> {
    /// Non-ASCII characters outside the bodies of `requires` and `ensures` clauses.
    pub fn stray_non_ascii(&self) -> Result<Vec<NonAscii>, LexError> {
        let bodies: Vec<_> = clauses(&self.tokens)?
            .into_iter()
            .map(|clause| self.tokens[clause.open].offset..self.tokens[clause.close].end())
            .collect();
        Ok(self
            .non_ascii
            .iter()
            .filter(|found| !bodies.iter().any(|body| body.contains(&found.offset)))
            .copied()
            .collect())
    }
}

/// An attribute `#[...]` or `#![...]`, as token indices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attribute {
    /// The `#`.
    pub hash: usize,
    /// The `[`.
    pub open: usize,
    /// The matching `]`.
    pub close: usize,
    /// Whether this is an inner attribute `#![...]`.
    pub inner: bool,
}

/// A `requires { ... }` or `ensures { ... }` clause in a function signature, as token indices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Clause {
    /// The `requires` or `ensures` keyword.
    pub keyword: usize,
    /// The `{`.
    pub open: usize,
    /// The matching `}`.
    pub close: usize,
}

const JOINED: [&str; 10] = ["::", "=>", "==", "!=", "->", "<=", ">=", "..", "&&", "||"];
const PUNCTUATION: &str = ";,.(){}[]@#~?:$=!<>-&|+*/^%";

/// Splits `source` into tokens, dropping whitespace and comments.
///
/// Fails on what rustc would not lex, such as an unterminated literal or comment, an unknown
/// escape, a reserved prefix like `x"..."`, an unbalanced delimiter, or a stray character.
pub fn lex(source: &str) -> Result<Lexed<'_>, LexError> {
    let mut lexer = Lexer {
        source,
        offset: 0,
        line: 1,
        tokens: Vec::new(),
        non_ascii: Vec::new(),
    };
    while lexer.offset < source.len() {
        lexer.step()?;
    }
    check_balanced(&lexer.tokens)?;
    Ok(Lexed {
        tokens: lexer.tokens,
        non_ascii: lexer.non_ascii,
    })
}

/// The index of the delimiter closing the one at `open` in balanced `tokens`.
pub fn close(tokens: &[Token<'_>], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate().skip(open) {
        if token.kind != Kind::Punct {
            continue;
        }
        match token.text {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

/// Every attribute in `tokens`, outer and inner, in source order.
/// The line of the first `#![dialect(Rust)]`, which makes Rattle check a module's arithmetic.
pub fn rust_dialect(tokens: &[Token<'_>]) -> Option<usize> {
    attributes(tokens).into_iter().find_map(|attribute| {
        let content = &tokens[attribute.open + 1..attribute.close];
        (attribute.inner
            && content
                .first()
                .is_some_and(|name| name.is_keyword("dialect"))
            && content.iter().any(|token| token.is_keyword("Rust")))
        .then(|| tokens[attribute.hash].line)
    })
}

pub fn attributes(tokens: &[Token<'_>]) -> Vec<Attribute> {
    let mut found = Vec::new();
    for (hash, token) in tokens.iter().enumerate() {
        if !token.is_punct("#") {
            continue;
        }
        let inner = tokens.get(hash + 1).is_some_and(|next| next.is_punct("!"));
        let open = hash + 1 + usize::from(inner);
        if tokens.get(open).is_some_and(|next| next.is_punct("["))
            && let Some(close) = close(tokens, open)
        {
            found.push(Attribute {
                hash,
                open,
                close,
                inner,
            });
        }
    }
    found
}

/// Every `use` item, from the `use` keyword through its `;`, as token index ranges.
pub fn use_items(tokens: &[Token<'_>]) -> Vec<Range<usize>> {
    tokens
        .iter()
        .enumerate()
        .filter(|(_, token)| token.is_keyword("use"))
        .map(|(start, _)| {
            let end = tokens[start..]
                .iter()
                .position(|token| token.is_punct(";"))
                .map_or(tokens.len(), |semicolon| start + semicolon + 1);
            start..end
        })
        .collect()
}

/// The `requires` and `ensures` clauses between a `fn NAME(...)` and its body.
///
/// A clause must be braced, and a function with a clause must have a body.
pub fn clauses(tokens: &[Token<'_>]) -> Result<Vec<Clause>, LexError> {
    let error = |index: usize, message: &str| LexError {
        line: tokens
            .get(index)
            .or(tokens.last())
            .map_or(1, |token| token.line),
        message: message.to_owned(),
    };
    let group = |index: usize| close(tokens, index).ok_or_else(|| error(index, "unclosed group"));
    let mut found = Vec::new();
    let mut signature = false;
    let mut has_clause = false;
    let mut index = 0;
    while let Some(token) = tokens.get(index) {
        if token.is_keyword("fn") && tokens.get(index + 2).is_some_and(|t| t.is_punct("(")) {
            signature = true;
            index = group(index + 2)? + 1;
            continue;
        }
        if signature {
            if token.is_keyword("requires") || token.is_keyword("ensures") {
                if !tokens.get(index + 1).is_some_and(|t| t.is_punct("{")) {
                    return Err(error(
                        index,
                        &format!("expected a braced {} clause", token.text),
                    ));
                }
                let close = group(index + 1)?;
                found.push(Clause {
                    keyword: index,
                    open: index + 1,
                    close,
                });
                has_clause = true;
                index = close + 1;
                continue;
            }
            if token.is_punct("(") || token.is_punct("[") {
                index = group(index)? + 1;
                continue;
            }
            if token.is_punct("{") || token.is_punct(";") {
                if has_clause && token.is_punct(";") {
                    return Err(error(index, "contract without a function body"));
                }
                signature = false;
                has_clause = false;
            }
        }
        index += 1;
    }
    if has_clause {
        return Err(error(tokens.len(), "contract without a function body"));
    }
    Ok(found)
}

struct Lexer<'a> {
    source: &'a str,
    offset: usize,
    line: usize,
    tokens: Vec<Token<'a>>,
    non_ascii: Vec<NonAscii>,
}

impl<'a> Lexer<'a> {
    fn error<T>(&self, message: impl Into<String>) -> Result<T, LexError> {
        Err(LexError {
            line: self.line,
            message: message.into(),
        })
    }

    fn skip(&mut self, len: usize) {
        let text = &self.source[self.offset..self.offset + len];
        self.line += text.bytes().filter(|&b| b == b'\n').count();
        self.offset += len;
    }

    fn push(&mut self, kind: Kind, len: usize, value: Option<String>) {
        let text = &self.source[self.offset..self.offset + len];
        self.tokens.push(Token {
            kind,
            text,
            offset: self.offset,
            line: self.line,
            value,
        });
        self.skip(len);
    }

    fn step(&mut self) -> Result<(), LexError> {
        let rest = &self.source[self.offset..];
        let first = rest.chars().next().expect("source remaining");
        if is_whitespace(first) {
            if !first.is_ascii() {
                self.note_non_ascii(first);
            }
            self.skip(first.len_utf8());
        } else if rest.starts_with("//") {
            self.skip(rest.find('\n').unwrap_or(rest.len()));
        } else if rest.starts_with("/*") {
            let Some(len) = block_comment(rest) else {
                return self.error("unterminated block comment");
            };
            self.skip(len);
        } else if first.is_ascii_digit() {
            let len = number(rest);
            self.push(Kind::Number, len, None);
        } else if first == '\'' {
            self.quote(rest)?;
        } else if first == '"' {
            self.quoted(rest, 0)?;
        } else if first.is_ascii_alphabetic() || first == '_' {
            self.word(rest)?;
        } else if !first.is_ascii() {
            self.note_non_ascii(first);
            self.push(Kind::NonAscii, first.len_utf8(), None);
        } else if PUNCTUATION.contains(first) {
            if first == '#' && rest[1..].starts_with(['#', '"']) {
                return self.error("`##` and `#\"` are reserved");
            }
            let len = if JOINED.iter().any(|joined| rest.starts_with(joined)) {
                2
            } else {
                1
            };
            self.push(Kind::Punct, len, None);
        } else {
            return self.error(format!("unexpected character {first:?}"));
        }
        Ok(())
    }

    fn note_non_ascii(&mut self, character: char) {
        self.non_ascii.push(NonAscii {
            offset: self.offset,
            line: self.line,
            character,
        });
    }

    // An identifier, a keyword, a raw identifier, or the prefix of a literal.
    fn word(&mut self, rest: &str) -> Result<(), LexError> {
        let len = identifier_len(rest);
        let next = rest[len..].chars().next();
        match (&rest[..len], next) {
            ("r", Some('#'))
                if rest[2..].starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') =>
            {
                let name_len = identifier_len(&rest[2..]);
                let name = &rest[2..2 + name_len];
                if matches!(name, "_" | "crate" | "self" | "super" | "Self") {
                    return self.error(format!("`r#{name}` is not a raw identifier"));
                }
                self.after_word(&rest[2 + name_len..])?;
                self.push(Kind::RawIdent, 2 + name_len, None);
            }
            ("r" | "br" | "cr", Some('"' | '#')) => self.raw_string(rest, len)?,
            ("b" | "c", Some('"')) => self.quoted(rest, len)?,
            ("b", Some('\'')) => self.char_literal(rest, 1)?,
            _ => {
                self.after_word(&rest[len..])?;
                self.push(Kind::Ident, len, None);
            }
        }
        Ok(())
    }

    // An identifier directly followed by a quote or `#` is a reserved prefix.
    fn after_word(&self, after: &str) -> Result<(), LexError> {
        if after.starts_with(['"', '\'', '#']) {
            return self.error("an identifier directly before a quote or `#` is a reserved prefix");
        }
        Ok(())
    }

    // A quote starts a lifetime or a character literal, decided as rustc does.
    fn quote(&mut self, rest: &str) -> Result<(), LexError> {
        let mut chars = rest[1..].chars();
        let Some(first) = chars.next() else {
            return self.error("unterminated character literal");
        };
        let second = chars.next();
        let can_be_lifetime =
            second != Some('\'') && (first.is_ascii_alphanumeric() || first == '_');
        if !can_be_lifetime {
            return self.char_literal(rest, 0);
        }
        if first.is_ascii_digit() {
            return self.error("a lifetime cannot start with a digit");
        }
        let raw = first == 'r'
            && second == Some('#')
            && rest[3..].starts_with(|c: char| c.is_ascii_alphabetic() || c == '_');
        let len = if raw {
            3 + identifier_len(&rest[3..])
        } else {
            1 + identifier_len(&rest[1..])
        };
        if rest[len..].starts_with('\'') {
            return self.error("a character literal holds one character");
        }
        self.push(Kind::Lifetime, len, None);
        Ok(())
    }

    // `'x'` or `b'x'`; `prefix` is the length of the `b`.
    fn char_literal(&mut self, rest: &str, prefix: usize) -> Result<(), LexError> {
        let body = &rest[prefix + 1..];
        let mut chars = body.char_indices();
        let first = chars.next().map(|(_, c)| c);
        let second = chars.next().map(|(_, c)| c);
        let content_len = if second == Some('\'') && first != Some('\\') {
            first.map_or(0, char::len_utf8)
        } else {
            let mut cursor = body.char_indices().peekable();
            loop {
                match cursor.next() {
                    Some((at, '\'')) => break at,
                    Some((_, '\\')) => {
                        cursor.next();
                    }
                    Some((_, '/' | '\n')) | None => {
                        return self.error("unterminated character literal");
                    }
                    Some(_) => {}
                }
            }
        };
        let content = &body[..content_len];
        let value = match decode(content) {
            Ok(value) if value.chars().count() == 1 => value,
            Ok(_) => return self.error("a character literal holds one character"),
            Err(message) => return self.error(message),
        };
        let len = prefix + 1 + content_len + 1;
        self.no_suffix(&rest[len..])?;
        self.push(Kind::Char, len, Some(value));
        Ok(())
    }

    // `"..."`, `b"..."` or `c"..."`; `prefix` is the length of the `b` or `c`.
    fn quoted(&mut self, rest: &str, prefix: usize) -> Result<(), LexError> {
        let body = &rest[prefix + 1..];
        let mut chars = body.char_indices();
        let content_len = loop {
            match chars.next() {
                Some((at, '"')) => break at,
                Some((_, '\\')) => {
                    chars.next();
                }
                Some(_) => {}
                None => return self.error("unterminated string literal"),
            }
        };
        let value = match decode(&body[..content_len]) {
            Ok(value) => value,
            Err(message) => return self.error(message),
        };
        let len = prefix + 1 + content_len + 1;
        self.no_suffix(&rest[len..])?;
        self.push(Kind::Str, len, Some(value));
        Ok(())
    }

    // `r"..."`, `r#"..."#`, `br"..."` or `cr"..."`; `prefix` covers the letters.
    fn raw_string(&mut self, rest: &str, prefix: usize) -> Result<(), LexError> {
        let after = &rest[prefix..];
        let hashes = after.bytes().take_while(|&b| b == b'#').count();
        if !after[hashes..].starts_with('"') {
            return self.error("expected `\"` to start a raw string");
        }
        let closing = format!("\"{}", "#".repeat(hashes));
        let body = &after[hashes + 1..];
        let Some(end) = body.find(&closing) else {
            return self.error("unterminated raw string");
        };
        let len = prefix + hashes + 1 + end + closing.len();
        self.no_suffix(&rest[len..])?;
        self.push(Kind::Str, len, Some(body[..end].to_owned()));
        Ok(())
    }

    fn no_suffix(&self, after: &str) -> Result<(), LexError> {
        if after.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '#') {
            return self.error("a suffix on a string or character literal is not allowed");
        }
        Ok(())
    }
}

// rustc's Pattern_White_Space.
fn is_whitespace(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n'
            | '\u{0B}'
            | '\u{0C}'
            | '\r'
            | ' '
            | '\u{85}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{2028}'
            | '\u{2029}'
    )
}

fn identifier_len(text: &str) -> usize {
    text.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(text.len())
}

// Length of a nested block comment, or `None` when it is not closed.
fn block_comment(rest: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    let mut depth = 0usize;
    let mut cursor = 0;
    while let Some(pair) = bytes.get(cursor..cursor + 2) {
        match pair {
            b"/*" => depth += 1,
            b"*/" => {
                depth -= 1;
                if depth == 0 {
                    return Some(cursor + 2);
                }
            }
            _ => {
                cursor += 1;
                continue;
            }
        }
        cursor += 2;
    }
    None
}

// An integer or float with its suffix, as rustc splits it: `1.max(2)` and `1..2` keep the
// `1` apart, while `1.5e-3f64` is one literal.
fn number(rest: &str) -> usize {
    let bytes = rest.as_bytes();
    let alphanumeric = |at: usize| {
        bytes[at..]
            .iter()
            .position(|&b| !(b.is_ascii_alphanumeric() || b == b'_'))
            .map_or(bytes.len(), |end| at + end)
    };
    if bytes[0] == b'0' && matches!(bytes.get(1), Some(b'x' | b'o' | b'b')) {
        return alphanumeric(2);
    }
    let digits = |at: usize| {
        bytes[at..]
            .iter()
            .position(|&b| !(b.is_ascii_digit() || b == b'_'))
            .map_or(bytes.len(), |end| at + end)
    };
    let mut end = digits(0);
    if bytes.get(end) == Some(&b'.')
        && !bytes
            .get(end + 1)
            .is_some_and(|&b| b == b'.' || b.is_ascii_alphabetic() || b == b'_')
    {
        end = digits(end + 1);
    }
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
        if bytes
            .get(end + 1 + sign)
            .is_some_and(|&b| b.is_ascii_digit() || b == b'_')
        {
            end = digits(end + 1 + sign);
        }
    }
    alphanumeric(end)
}

// Decodes the escapes of a non-raw string or character literal.
fn decode(content: &str) -> Result<String, String> {
    let mut value = String::with_capacity(content.len());
    let mut chars = content.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            value.push(c);
            continue;
        }
        let escaped = chars.next().ok_or("unterminated escape")?;
        match escaped {
            'n' => value.push('\n'),
            'r' => value.push('\r'),
            't' => value.push('\t'),
            '\\' | '\'' | '"' => value.push(escaped),
            '0' => value.push('\0'),
            'x' => {
                let digits: String = chars.by_ref().take(2).collect();
                let byte = (digits.len() == 2)
                    .then(|| u8::from_str_radix(&digits, 16).ok())
                    .flatten()
                    .ok_or("invalid `\\x` escape")?;
                value.push(char::from(byte));
            }
            'u' => {
                if chars.next() != Some('{') {
                    return Err("invalid `\\u` escape".into());
                }
                let mut digits = String::new();
                loop {
                    match chars.next() {
                        Some('}') => break,
                        Some('_') => {}
                        Some(digit) if digit.is_ascii_hexdigit() && digits.len() < 6 => {
                            digits.push(digit);
                        }
                        _ => return Err("invalid `\\u` escape".into()),
                    }
                }
                let character = u32::from_str_radix(&digits, 16)
                    .ok()
                    .and_then(char::from_u32)
                    .ok_or("invalid `\\u` escape")?;
                value.push(character);
            }
            '\n' | '\r' => {
                while chars
                    .next_if(|c| matches!(c, ' ' | '\t' | '\n' | '\r'))
                    .is_some()
                {}
            }
            other => return Err(format!("unknown escape `\\{other}`")),
        }
    }
    Ok(value)
}

fn check_balanced(tokens: &[Token<'_>]) -> Result<(), LexError> {
    let mut open: Vec<&Token<'_>> = Vec::new();
    for token in tokens.iter().filter(|token| token.kind == Kind::Punct) {
        let expected = match token.text {
            "(" | "[" | "{" => {
                open.push(token);
                continue;
            }
            ")" => "(",
            "]" => "[",
            "}" => "{",
            _ => continue,
        };
        if open.pop().map(|opener| opener.text) != Some(expected) {
            return Err(LexError {
                line: token.line,
                message: format!("unexpected closing delimiter `{}`", token.text),
            });
        }
    }
    match open.pop() {
        Some(opener) => Err(LexError {
            line: opener.line,
            message: format!("unclosed delimiter `{}`", opener.text),
        }),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(source: &str) -> Vec<&str> {
        lex(source)
            .unwrap()
            .tokens
            .iter()
            .map(|token| token.text)
            .collect()
    }

    fn kinds(source: &str) -> Vec<Kind> {
        lex(source)
            .unwrap()
            .tokens
            .iter()
            .map(|token| token.kind)
            .collect()
    }

    #[test]
    fn a_lifetime_before_a_string_is_not_a_raw_string() {
        let source = "stringify!('r\"\\\"\");\npub fn max() {} // \")";
        assert_eq!(
            texts(source),
            [
                "stringify",
                "!",
                "(",
                "'r",
                "\"\\\"\"",
                ")",
                ";",
                "pub",
                "fn",
                "max",
                "(",
                ")",
                "{",
                "}"
            ]
        );
        let tokens = lex(source).unwrap().tokens;
        assert_eq!(tokens[3].kind, Kind::Lifetime);
        assert_eq!(tokens[4].value.as_deref(), Some("\""));
        assert_eq!(tokens[7].line, 2);
        assert_eq!(kinds("'r#loop: loop {}")[0], Kind::Lifetime);
        assert_eq!(kinds("'a'")[0], Kind::Char);
        assert_eq!(kinds("'\\''")[0], Kind::Char);
        assert_eq!(kinds("'static")[0], Kind::Lifetime);
        assert!(lex("'ab'").is_err());
        assert!(lex("'\\q'").is_err());
        assert_eq!(kinds("'x"), [Kind::Lifetime]);
    }

    #[test]
    fn comments_nest_and_separate_tokens() {
        assert_eq!(texts("fn/**/max"), ["fn", "max"]);
        assert_eq!(texts("a /* /* */ b */ c // d\ne"), ["a", "c", "e"]);
        assert_eq!(texts("include_str /* x */ !"), ["include_str", "!"]);
        assert!(lex("/* /* */").is_err());
    }

    #[test]
    fn unicode_pattern_whitespace_separates_tokens_and_is_reported() {
        let source = "pub fn\u{200E}max #[ cfg\u{200F}(any())] \u{2028}x\u{85}y";
        let lexed = lex(source).unwrap();
        let texts: Vec<_> = lexed.tokens.iter().map(|token| token.text).collect();
        assert_eq!(
            texts,
            [
                "pub", "fn", "max", "#", "[", "cfg", "(", "any", "(", ")", ")", "]", "x", "y"
            ]
        );
        let found: Vec<_> = lexed.non_ascii.iter().map(|n| n.character).collect();
        assert_eq!(found, ['\u{200E}', '\u{200F}', '\u{2028}', '\u{85}']);
        let other = lex("let é = 1;").unwrap();
        assert_eq!(other.tokens[1].kind, Kind::NonAscii);
        assert_eq!(other.non_ascii.len(), 1);
    }

    #[test]
    fn raw_strings_bytes_and_raw_identifiers() {
        let lexed =
            lex(r####"r#"a "quote" "#  br##"b"#c"## c"\u{2e}" b'x' r#max r#if"####).unwrap();
        let values: Vec<_> = lexed
            .tokens
            .iter()
            .map(|token| (token.kind, token.value.as_deref(), token.name()))
            .collect();
        assert_eq!(
            values,
            [
                (Kind::Str, Some("a \"quote\" "), None),
                (Kind::Str, Some("b\"#c"), None),
                (Kind::Str, Some("."), None),
                (Kind::Char, Some("x"), None),
                (Kind::RawIdent, None, Some("max")),
                (Kind::RawIdent, None, Some("if")),
            ]
        );
        assert!(!lexed.tokens[5].is_keyword("if"));
        assert!(lex("r#\"open").is_err());
        assert!(lex("r#_").is_err());
    }

    #[test]
    fn decodes_escapes_and_refuses_unknown_ones() {
        let lexed = lex(r#""cases\u{2e}jsonl" "a\x41\n\
                          b" b"\xff""#)
        .unwrap();
        let values: Vec<_> = lexed
            .tokens
            .iter()
            .map(|token| token.value.clone().unwrap())
            .collect();
        assert_eq!(values, ["cases.jsonl", "aA\nb", "\u{ff}"]);
        assert!(lex(r#""\q""#).is_err());
        assert!(lex(r#""\u{110000}""#).is_err());
        assert!(lex("\"open").is_err());
    }

    #[test]
    fn refuses_reserved_prefixes_suffixes_and_stray_characters() {
        for bad in [
            "f\"x\"",
            "k'x'",
            "x#y",
            "##",
            "#\"x\"#",
            "\"a\"suffix",
            "\\",
            "`",
            "\u{0}",
            "(]",
            "{",
            "}",
        ] {
            assert!(lex(bad).is_err(), "{bad:?}");
        }
        assert_eq!(
            texts("#![total] #[x]"),
            ["#", "!", "[", "total", "]", "#", "[", "x", "]"]
        );
    }

    #[test]
    fn numbers_keep_methods_and_ranges_apart() {
        assert_eq!(texts("1.max(2)"), ["1", ".", "max", "(", "2", ")"]);
        assert_eq!(texts("0..=9"), ["0", "..", "=", "9"]);
        assert_eq!(
            texts("1.5e-3f64 0x_FFu8 4_u8 1e10"),
            ["1.5e-3f64", "0x_FFu8", "4_u8", "1e10"]
        );
        assert_eq!(
            texts("x == (42) => a::b"),
            ["x", "==", "(", "42", ")", "=>", "a", "::", "b"]
        );
    }

    #[test]
    fn finds_attributes_and_signature_clauses() {
        let source = "#![total]\n#[inline]\npub fn f(x: u8) -> u8\n    requires { x ≢ 0 }\n    ensures { result ≡ { x } }\n{\n    x\n}\n";
        let lexed = lex(source).unwrap();
        let tokens = &lexed.tokens;
        let found = attributes(tokens);
        assert_eq!(found.len(), 2);
        assert!(found[0].inner && !found[1].inner);
        assert_eq!(tokens[found[1].open + 1].text, "inline");
        let found = clauses(tokens).unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(tokens[found[0].keyword].text, "requires");
        assert_eq!(tokens[found[1].close + 1].text, "{");
        assert!(lexed.stray_non_ascii().unwrap().is_empty());

        let outside = lex("fn f() { let x = 1 ≡ 2; }").unwrap();
        assert_eq!(outside.stray_non_ascii().unwrap().len(), 1);
        assert!(clauses(&lex("fn f() requires true {}").unwrap().tokens).is_err());
        assert!(clauses(&lex("fn f() requires { true };").unwrap().tokens).is_err());
    }
}
