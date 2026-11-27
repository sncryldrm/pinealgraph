//! Lexical helpers for splitting semicolon-separated Cypher scripts and detecting
//! multi-line REPL continuation boundaries without misinterpreting strings or comments.

use graph_cypher::{tokenize, TokenKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanMode {
    Normal,
    SingleQuote,
    DoubleQuote,
    Backtick,
    LineComment,
    BlockComment,
}

/// Summary of the lexical completeness of an accumulated REPL input buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferState {
    /// True if the buffer ended inside a single-quoted, double-quoted, or backtick literal.
    pub unclosed_string: bool,
    /// True if the buffer ended inside a `/* ... */` block comment.
    pub unclosed_block_comment: bool,
    /// Net count of unclosed `(`, `[`, `{` delimiters outside strings and comments.
    pub open_delimiters: isize,
    /// True if the last significant token outside strings/comments is `;`.
    pub ends_with_semicolon: bool,
    /// True if the last significant character outside strings/comments is `\`.
    pub ends_with_backslash: bool,
}

impl BufferState {
    /// Returns `true` when the input is obviously unfinished lexically (unclosed string,
    /// unclosed block comment, unclosed brackets/parens/braces, or trailing `\`).
    #[inline]
    pub const fn needs_continuation(&self) -> bool {
        self.unclosed_string
            || self.unclosed_block_comment
            || self.open_delimiters > 0
            || self.ends_with_backslash
    }
}

/// Splits a Cypher script containing zero or more semicolon-separated statements.
///
/// Semicolons inside single-quoted strings, double-quoted strings, backtick identifiers,
/// `// ...` line comments, and `/* ... */` block comments are ignored as delimiters.
/// Empty or comment-only segments are omitted, while unterminated block comments or strings
/// are preserved so the Cypher parser reports the exact diagnostic.
pub fn split_statements(input: &str) -> Vec<String> {
    let mut statements = Vec::new();
    let mut mode = ScanMode::Normal;
    let mut stmt_start = 0usize;
    let mut chars = input.char_indices().peekable();

    while let Some((idx, ch)) = chars.next() {
        match mode {
            ScanMode::Normal => match ch {
                ';' => {
                    let segment = &input[stmt_start..idx];
                    if has_non_comment_content(segment) {
                        statements.push(segment.trim().to_owned());
                    }
                    stmt_start = idx + ch.len_utf8();
                }
                '\'' => mode = ScanMode::SingleQuote,
                '"' => mode = ScanMode::DoubleQuote,
                '`' => mode = ScanMode::Backtick,
                '/' => {
                    if let Some(&(_, next_ch)) = chars.peek() {
                        if next_ch == '/' {
                            chars.next();
                            mode = ScanMode::LineComment;
                        } else if next_ch == '*' {
                            chars.next();
                            mode = ScanMode::BlockComment;
                        }
                    }
                }
                _ => {}
            },
            ScanMode::SingleQuote => {
                if ch == '\\' {
                    chars.next();
                } else if ch == '\'' {
                    mode = ScanMode::Normal;
                }
            }
            ScanMode::DoubleQuote => {
                if ch == '\\' {
                    chars.next();
                } else if ch == '"' {
                    mode = ScanMode::Normal;
                }
            }
            ScanMode::Backtick => {
                if ch == '`' {
                    if let Some(&(_, '`')) = chars.peek() {
                        chars.next();
                    } else {
                        mode = ScanMode::Normal;
                    }
                }
            }
            ScanMode::LineComment => {
                if ch == '\n' || ch == '\r' {
                    mode = ScanMode::Normal;
                }
            }
            ScanMode::BlockComment => {
                if ch == '*' {
                    if let Some(&(_, '/')) = chars.peek() {
                        chars.next();
                        mode = ScanMode::Normal;
                    }
                }
            }
        }
    }

    let tail = &input[stmt_start..];
    if has_non_comment_content(tail) {
        statements.push(tail.trim().to_owned());
    }

    statements
}

/// Returns `true` if `input` contains any non-whitespace characters outside completed
/// `//` line comments and `/* ... */` block comments, or an unterminated block comment.
pub fn has_non_comment_content(input: &str) -> bool {
    let mut mode = ScanMode::Normal;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match mode {
            ScanMode::Normal => {
                if ch.is_whitespace() {
                    continue;
                }
                if ch == '/' {
                    if let Some(&next_ch) = chars.peek() {
                        if next_ch == '/' {
                            chars.next();
                            mode = ScanMode::LineComment;
                            continue;
                        }
                        if next_ch == '*' {
                            chars.next();
                            mode = ScanMode::BlockComment;
                            continue;
                        }
                    }
                }
                return true;
            }
            ScanMode::LineComment => {
                if ch == '\n' || ch == '\r' {
                    mode = ScanMode::Normal;
                }
            }
            ScanMode::BlockComment => {
                if ch == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    mode = ScanMode::Normal;
                }
            }
            ScanMode::SingleQuote | ScanMode::DoubleQuote | ScanMode::Backtick => return true,
        }
    }

    matches!(mode, ScanMode::BlockComment)
}

/// Scans `input` to determine unclosed literals/comments, delimiter balance, and
/// whether it ends with `;` or `\`.
pub fn analyze_buffer(input: &str) -> BufferState {
    let mut mode = ScanMode::Normal;
    let mut open_delimiters: isize = 0;
    let mut last_significant: Option<char> = None;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match mode {
            ScanMode::Normal => {
                if ch.is_whitespace() {
                    continue;
                }
                if ch == '/' {
                    if let Some(&next_ch) = chars.peek() {
                        if next_ch == '/' {
                            chars.next();
                            mode = ScanMode::LineComment;
                            continue;
                        }
                        if next_ch == '*' {
                            chars.next();
                            mode = ScanMode::BlockComment;
                            continue;
                        }
                    }
                }
                match ch {
                    '\'' => {
                        mode = ScanMode::SingleQuote;
                        last_significant = Some(ch);
                    }
                    '"' => {
                        mode = ScanMode::DoubleQuote;
                        last_significant = Some(ch);
                    }
                    '`' => {
                        mode = ScanMode::Backtick;
                        last_significant = Some(ch);
                    }
                    '(' | '[' | '{' => {
                        open_delimiters += 1;
                        last_significant = Some(ch);
                    }
                    ')' | ']' | '}' => {
                        open_delimiters -= 1;
                        last_significant = Some(ch);
                    }
                    other => {
                        last_significant = Some(other);
                    }
                }
            }
            ScanMode::SingleQuote => {
                if ch == '\\' {
                    chars.next();
                } else if ch == '\'' {
                    mode = ScanMode::Normal;
                    last_significant = Some('\'');
                }
            }
            ScanMode::DoubleQuote => {
                if ch == '\\' {
                    chars.next();
                } else if ch == '"' {
                    mode = ScanMode::Normal;
                    last_significant = Some('"');
                }
            }
            ScanMode::Backtick => {
                if ch == '`' {
                    if chars.peek() == Some(&'`') {
                        chars.next();
                    } else {
                        mode = ScanMode::Normal;
                        last_significant = Some('`');
                    }
                }
            }
            ScanMode::LineComment => {
                if ch == '\n' || ch == '\r' {
                    mode = ScanMode::Normal;
                }
            }
            ScanMode::BlockComment => {
                if ch == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    mode = ScanMode::Normal;
                }
            }
        }
    }

    let unclosed_string = matches!(
        mode,
        ScanMode::SingleQuote | ScanMode::DoubleQuote | ScanMode::Backtick
    );
    let unclosed_block_comment = matches!(mode, ScanMode::BlockComment);
    let ends_with_semicolon =
        !unclosed_string && !unclosed_block_comment && last_significant == Some(';');
    let ends_with_backslash =
        !unclosed_string && !unclosed_block_comment && last_significant == Some('\\');

    BufferState {
        unclosed_string,
        unclosed_block_comment,
        open_delimiters,
        ends_with_semicolon,
        ends_with_backslash,
    }
}

/// Returns `true` if a single input line starts with a `MATCH` clause (optionally prefixed
/// with `EXPLAIN`, `PROFILE`, or `OPTIONAL`, and optionally followed by `WHERE ...`) without
/// any terminating clause (`RETURN`, `CREATE`, `MERGE`, `SET`, `REMOVE`, `DELETE`, `DETACH`,
/// `FOREACH`, or `;`).
///
/// This lets REPL users type idiomatic multi-line queries like:
/// ```cypher
/// MATCH (n:Person)
/// WHERE n.age > 25
/// RETURN n.name;
/// ```
/// while still executing single-line queries (`CREATE ...`, `MATCH ... RETURN ...`, or
/// invalid syntax) immediately without requiring a trailing semicolon.
pub fn is_incomplete_match_prefix(line: &str) -> bool {
    let Ok(tokens) = tokenize(line) else {
        return false;
    };
    let mut idx = 0usize;
    if matches!(
        tokens.get(idx).map(|tok| &tok.kind),
        Some(TokenKind::Explain | TokenKind::Profile)
    ) {
        idx += 1;
    }
    if matches!(
        tokens.get(idx).map(|tok| &tok.kind),
        Some(TokenKind::Optional)
    ) {
        idx += 1;
    }
    if !matches!(tokens.get(idx).map(|tok| &tok.kind), Some(TokenKind::Match)) {
        return false;
    }
    !tokens[idx..].iter().any(|tok| {
        matches!(
            tok.kind,
            TokenKind::Return
                | TokenKind::Create
                | TokenKind::Merge
                | TokenKind::Set
                | TokenKind::Remove
                | TokenKind::Delete
                | TokenKind::Detach
                | TokenKind::Foreach
                | TokenKind::Semicolon
        )
    })
}

/// Strips a single trailing backslash continuation marker (and trailing whitespace after it).
pub fn strip_trailing_backslash(line: &str) -> &str {
    let trimmed = line.trim_end();
    trimmed.strip_suffix('\\').unwrap_or(trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_multiple_statements_respecting_quotes_and_comments() {
        let script = r#"
            // leading comment; ignored
            CREATE (a:Person {name: 'Alice;Bob', bio: "semi;colon;\"escaped\""});
            /* block ; comment */
            CREATE (`weird;var`:Tag {k: 1});
            MATCH (n:Person) RETURN n.name;
            // trailing comment
        "#;
        let stmts = split_statements(script);
        assert_eq!(stmts.len(), 3);
        assert!(stmts[0].contains("'Alice;Bob'"));
        assert!(stmts[1].contains("`weird;var`"));
        assert_eq!(stmts[2], "MATCH (n:Person) RETURN n.name");
    }

    #[test]
    fn preserves_unterminated_block_comment_for_parser_error() {
        let stmts = split_statements("/* unterminated comment");
        assert_eq!(stmts.len(), 1);
        assert_eq!(stmts[0], "/* unterminated comment");
    }

    #[test]
    fn detects_multiline_and_singleline_buffers() {
        assert!(analyze_buffer("CREATE (a:Person {").needs_continuation());
        assert!(analyze_buffer("CREATE (a:Person {name: 'unclosed").needs_continuation());
        assert!(analyze_buffer("MATCH (n) \\").needs_continuation());
        assert!(analyze_buffer("MATCH (n) RETURN n;").ends_with_semicolon);
        assert!(!analyze_buffer("MATCH (n) RETURN n").needs_continuation());
        assert!(is_incomplete_match_prefix("MATCH (n:Person)"));
        assert!(is_incomplete_match_prefix(
            "MATCH (n:Person) WHERE n.age > 20"
        ));
        assert!(is_incomplete_match_prefix("PROFILE MATCH (n:Person)"));
        assert!(is_incomplete_match_prefix("OPTIONAL MATCH (n:Person)"));
        assert!(!is_incomplete_match_prefix("MATCH (n:Person) RETURN n"));
        assert!(!is_incomplete_match_prefix(
            "PROFILE MATCH (n:Person) RETURN n"
        ));
        assert!(!is_incomplete_match_prefix("MATCH (n:Person) REMOVE n.temp"));
        assert!(!is_incomplete_match_prefix("INVALID CYPHER"));
    }
}
