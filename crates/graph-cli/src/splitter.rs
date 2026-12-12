//! Lexical helpers for splitting semicolon-separated Cypher scripts and detecting
//! multi-line REPL continuation boundaries without misinterpreting strings or comments.

use graph_cypher::{tokenize, Token, TokenKind};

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
    /// Net count of unclosed `{` braces outside strings and comments (subquery & map blocks).
    pub brace_depth: isize,
    /// True if the last significant token outside strings/comments is `;` at top-level delimiter depth.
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
            || self.brace_depth > 0
            || self.ends_with_backslash
    }
}

/// Splits a Cypher script containing zero or more semicolon-separated statements.
///
/// Semicolons inside single-quoted strings, double-quoted strings, backtick identifiers,
/// `// ...` line comments, `/* ... */` block comments, and `{ ... }` subquery/map blocks
/// are ignored as top-level delimiters. Empty or comment-only segments are omitted, while
/// unterminated block comments, strings, or `{ ... }` blocks are preserved so the Cypher
/// parser reports the exact diagnostic.
pub fn split_statements(input: &str) -> Vec<String> {
    let mut statements = Vec::new();
    let mut mode = ScanMode::Normal;
    let mut brace_depth = 0usize;
    let mut stmt_start = 0usize;
    let mut chars = input.char_indices().peekable();

    while let Some((idx, ch)) = chars.next() {
        match mode {
            ScanMode::Normal => match ch {
                '{' => brace_depth = brace_depth.saturating_add(1),
                '}' => brace_depth = brace_depth.saturating_sub(1),
                ';' if brace_depth == 0 => {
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

/// Scans `input` to determine unclosed literals/comments, delimiter/brace balance, and
/// whether it ends with a top-level `;` or `\`.
pub fn analyze_buffer(input: &str) -> BufferState {
    let mut mode = ScanMode::Normal;
    let mut open_delimiters: isize = 0;
    let mut brace_depth: isize = 0;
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
                    '(' | '[' => {
                        open_delimiters += 1;
                        last_significant = Some(ch);
                    }
                    '{' => {
                        open_delimiters += 1;
                        brace_depth += 1;
                        last_significant = Some(ch);
                    }
                    ')' | ']' => {
                        open_delimiters -= 1;
                        last_significant = Some(ch);
                    }
                    '}' => {
                        open_delimiters -= 1;
                        brace_depth -= 1;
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
    let ends_with_semicolon = !unclosed_string
        && !unclosed_block_comment
        && open_delimiters <= 0
        && brace_depth <= 0
        && last_significant == Some(';');
    let ends_with_backslash =
        !unclosed_string && !unclosed_block_comment && last_significant == Some('\\');

    BufferState {
        unclosed_string,
        unclosed_block_comment,
        open_delimiters,
        brace_depth,
        ends_with_semicolon,
        ends_with_backslash,
    }
}

fn has_top_level_terminating_clause(tokens: &[Token]) -> bool {
    let mut brace_depth = 0usize;
    for tok in tokens {
        match tok.kind {
            TokenKind::LBrace => brace_depth = brace_depth.saturating_add(1),
            TokenKind::RBrace => brace_depth = brace_depth.saturating_sub(1),
            TokenKind::Return
            | TokenKind::Create
            | TokenKind::Merge
            | TokenKind::Set
            | TokenKind::Remove
            | TokenKind::Delete
            | TokenKind::Detach
            | TokenKind::Foreach
            | TokenKind::Semicolon
                if brace_depth == 0 =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn find_top_level_token(tokens: &[Token], target: &TokenKind) -> Option<usize> {
    let mut brace_depth = 0usize;
    for (idx, tok) in tokens.iter().enumerate() {
        match tok.kind {
            TokenKind::LBrace => brace_depth = brace_depth.saturating_add(1),
            TokenKind::RBrace => brace_depth = brace_depth.saturating_sub(1),
            _ if brace_depth == 0 && &tok.kind == target => return Some(idx),
            _ => {}
        }
    }
    None
}

fn ends_with_top_level_semicolon(tokens: &[Token]) -> bool {
    let mut brace_depth = 0usize;
    let mut last_top_level: Option<&TokenKind> = None;
    for tok in tokens {
        match tok.kind {
            TokenKind::LBrace => brace_depth = brace_depth.saturating_add(1),
            TokenKind::RBrace => brace_depth = brace_depth.saturating_sub(1),
            _ if brace_depth == 0 => last_top_level = Some(&tok.kind),
            _ => {}
        }
    }
    matches!(last_top_level, Some(TokenKind::Semicolon))
}

/// Returns `true` if a single input line starts with a `MATCH` clause (optionally prefixed
/// with `EXPLAIN`, `PROFILE`, or `OPTIONAL`, and optionally followed by `WHERE ...`) without
/// any top-level terminating clause (`RETURN`, `CREATE`, `MERGE`, `SET`, `REMOVE`, `DELETE`,
/// `DETACH`, `FOREACH`, or `;`) outside `{ ... }` subquery blocks.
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
    let Ok(mut tokens) = tokenize(line) else {
        return false;
    };
    while matches!(tokens.last().map(|tok| &tok.kind), Some(TokenKind::Eof)) {
        tokens.pop();
    }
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
    !has_top_level_terminating_clause(&tokens[idx..])
}

/// Returns `true` if a single input line is an obviously incomplete multi-line Cypher statement
/// prefix that should accumulate subsequent lines in the REPL buffer until terminated.
///
/// Handles:
/// - `[OPTIONAL] MATCH ...` without a top-level terminating clause (ignoring `RETURN` inside `{ ... }`)
/// - `WITH ...` / `UNWIND ...` without a top-level terminating clause
/// - `CALL ... YIELD ...` without a top-level terminating clause, bare `CALL`, or returning `CALL { ... }`
/// - `CREATE/DROP [RANGE] INDEX ...` before `ON (<var>.<prop>)`
/// - `CREATE/DROP CONSTRAINT ...` before `REQUIRE <var>.<prop> IS UNIQUE`
pub fn is_incomplete_statement_prefix(line: &str) -> bool {
    let Ok(mut tokens) = tokenize(line) else {
        return false;
    };
    while matches!(tokens.last().map(|tok| &tok.kind), Some(TokenKind::Eof)) {
        tokens.pop();
    }
    let mut idx = 0usize;
    if matches!(
        tokens.get(idx).map(|tok| &tok.kind),
        Some(TokenKind::Explain | TokenKind::Profile)
    ) {
        idx += 1;
    }
    let Some(rest) = tokens.get(idx..) else {
        return false;
    };
    if rest.is_empty() || ends_with_top_level_semicolon(rest) {
        return false;
    }

    match &rest[0].kind {
        TokenKind::Optional => {
            matches!(rest.get(1).map(|t| &t.kind), Some(TokenKind::Match))
                && !has_top_level_terminating_clause(&rest[1..])
        }
        TokenKind::Match | TokenKind::With | TokenKind::Unwind => {
            !has_top_level_terminating_clause(rest)
        }
        TokenKind::Call => is_incomplete_call_prefix(rest),
        TokenKind::Create => is_incomplete_ddl_prefix(rest, false),
        TokenKind::Drop => is_incomplete_ddl_prefix(rest, true),
        _ => false,
    }
}

fn is_incomplete_call_prefix(rest: &[Token]) -> bool {
    let Some(second) = rest.get(1) else {
        // Bare `CALL` waiting for `{ ... }` or `<proc.name>(...)` on next line.
        return true;
    };

    if matches!(second.kind, TokenKind::LBrace) {
        // `CALL { ... }`: complete if a top-level terminating clause follows `}`, or if it's
        // a unit mutation subquery (contains no `RETURN` inside `{ ... }`).
        if has_top_level_terminating_clause(&rest[1..]) {
            return false;
        }
        return rest[1..]
            .iter()
            .any(|tok| matches!(tok.kind, TokenKind::Return));
    }

    // Procedure call `CALL <proc.name>(...) [YIELD ... [WHERE ...]]`:
    // Incomplete if the argument list `(` hasn't started yet, or if `YIELD` is present without
    // a top-level terminating clause (`RETURN`, mutation, or `;`).
    if find_top_level_token(rest, &TokenKind::LParen).is_none() {
        return true;
    }
    if find_top_level_token(rest, &TokenKind::Yield).is_some() {
        return !has_top_level_terminating_clause(rest);
    }

    false
}

fn is_incomplete_ddl_prefix(rest: &[Token], is_drop: bool) -> bool {
    match rest.get(1).map(|t| &t.kind) {
        Some(TokenKind::Range) => {
            // `CREATE/DROP RANGE` alone or `CREATE/DROP RANGE INDEX ...`
            match rest.get(2).map(|t| &t.kind) {
                None => true,
                Some(TokenKind::Index) => is_incomplete_index_ddl(&rest[3..]),
                _ => false,
            }
        }
        Some(TokenKind::Index) => is_incomplete_index_ddl(&rest[2..]),
        Some(TokenKind::Constraint) => is_incomplete_constraint_ddl(&rest[2..], is_drop),
        _ => false,
    }
}

fn is_incomplete_index_ddl(after_index: &[Token]) -> bool {
    let Some(for_pos) = find_top_level_token(after_index, &TokenKind::For) else {
        return true;
    };
    let tail = &after_index[for_pos + 1..];
    let Some(on_pos) = find_top_level_token(tail, &TokenKind::On) else {
        return true;
    };
    on_pos + 1 >= tail.len()
}

fn is_incomplete_constraint_ddl(after_constraint: &[Token], is_drop: bool) -> bool {
    let Some(for_pos) = find_top_level_token(after_constraint, &TokenKind::For) else {
        return true;
    };
    let tail = &after_constraint[for_pos + 1..];
    if let Some(req_pos) = find_top_level_token(tail, &TokenKind::Require) {
        return find_top_level_token(&tail[req_pos + 1..], &TokenKind::Unique).is_none();
    }
    if is_drop {
        if let Some(on_pos) = find_top_level_token(tail, &TokenKind::On) {
            let after_on = &tail[on_pos + 1..];
            if after_on.is_empty() {
                return true;
            }
            return matches!(after_on.last().map(|t| &t.kind), Some(TokenKind::Is));
        }
    }
    true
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
        assert!(!is_incomplete_match_prefix(
            "MATCH (n:Person) REMOVE n.temp"
        ));
        assert!(!is_incomplete_match_prefix("INVALID CYPHER"));
    }

    #[test]
    fn splits_multiline_subqueries_ddl_and_call_yield_respecting_brace_depth() {
        let script = r#"
            CREATE RANGE INDEX
              FOR (p:Person)
              ON (p.age);
            CREATE CONSTRAINT
              FOR (p:Person)
              REQUIRE p.email IS UNIQUE;
            CREATE (n:Note {text: '{unclosed brace; in string'});
            CALL {
                MATCH (p:Person)
                WHERE EXISTS {
                    MATCH (p)-[:KNOWS]->(f:Person)
                    RETURN f;
                }
                RETURN p;
            }
            RETURN p.name;
            CALL algo.pageRank('Person', 'KNOWS', 10, 0.85)
            YIELD node, score
            RETURN node.name, score ORDER BY score DESC;
        "#;
        let stmts = split_statements(script);
        assert_eq!(stmts.len(), 5);
        assert!(stmts[0].starts_with("CREATE RANGE INDEX"));
        assert!(stmts[0].contains("ON (p.age)"));
        assert!(stmts[1].starts_with("CREATE CONSTRAINT"));
        assert!(stmts[1].contains("IS UNIQUE"));
        assert!(stmts[2].contains("'{unclosed brace; in string'"));
        assert!(stmts[3].starts_with("CALL {"));
        assert!(stmts[3].contains("EXISTS {"));
        assert!(stmts[3].ends_with("RETURN p.name"));
        assert!(stmts[4].starts_with("CALL algo.pageRank"));
        assert!(stmts[4].contains("YIELD node, score"));
    }

    #[test]
    fn tracks_brace_depth_and_incomplete_phase6_prefixes() {
        let open_sub =
            analyze_buffer("MATCH (p:Person) WHERE EXISTS {\n  MATCH (p)-[:KNOWS]->(f);");
        assert_eq!(open_sub.brace_depth, 1);
        assert!(open_sub.needs_continuation());
        assert!(!open_sub.ends_with_semicolon);

        let closed_sub = analyze_buffer(
            "MATCH (p:Person) WHERE EXISTS { MATCH (p)-[:KNOWS]->(f) } RETURN p.name;",
        );
        assert_eq!(closed_sub.brace_depth, 0);
        assert!(!closed_sub.needs_continuation());
        assert!(closed_sub.ends_with_semicolon);

        let str_brace = analyze_buffer("CREATE (n:Note {text: '{'});");
        assert_eq!(str_brace.brace_depth, 0);
        assert!(!str_brace.needs_continuation());
        assert!(str_brace.ends_with_semicolon);

        // Brace-depth-aware MATCH prefix detection (ignores inner RETURN inside `{ ... }`)
        assert!(is_incomplete_match_prefix(
            "MATCH (p:Person) WHERE EXISTS { MATCH (p)-[:KNOWS]->(f) RETURN f }"
        ));
        assert!(!is_incomplete_match_prefix(
            "MATCH (p:Person) WHERE EXISTS { MATCH (p)-[:KNOWS]->(f) RETURN f } RETURN p.name"
        ));

        // CALL ... YIELD ... and CALL { ... }
        assert!(is_incomplete_statement_prefix("CALL"));
        assert!(is_incomplete_statement_prefix(
            "CALL algo.pageRank('Person', 'KNOWS') YIELD node, score"
        ));
        assert!(is_incomplete_statement_prefix(
            "CALL algo.pageRank('Person', 'KNOWS') YIELD node, score WHERE score > 0.1"
        ));
        assert!(!is_incomplete_statement_prefix(
            "CALL algo.pageRank('Person', 'KNOWS') YIELD node, score RETURN node.name, score"
        ));
        assert!(!is_incomplete_statement_prefix(
            "CALL algo.pageRank('Person', 'KNOWS') YIELD node, score;"
        ));
        assert!(!is_incomplete_statement_prefix("CALL db.stats()"));
        assert!(!is_incomplete_statement_prefix("CALL algo.pageRank()"));
        assert!(is_incomplete_statement_prefix(
            "CALL { MATCH (p:Person) RETURN p }"
        ));
        assert!(!is_incomplete_statement_prefix(
            "CALL { MATCH (p:Person) RETURN p } RETURN p.name"
        ));
        assert!(!is_incomplete_statement_prefix("CALL { CREATE (x:Audit) }"));

        // CREATE / DROP [RANGE] INDEX
        assert!(is_incomplete_statement_prefix("CREATE RANGE"));
        assert!(is_incomplete_statement_prefix("CREATE RANGE INDEX"));
        assert!(is_incomplete_statement_prefix(
            "CREATE RANGE INDEX FOR (p:Person)"
        ));
        assert!(is_incomplete_statement_prefix(
            "CREATE RANGE INDEX FOR (p:Person) ON"
        ));
        assert!(!is_incomplete_statement_prefix(
            "CREATE RANGE INDEX FOR (p:Person) ON (p.age)"
        ));
        assert!(is_incomplete_statement_prefix(
            "CREATE INDEX FOR (p:Person)"
        ));
        assert!(!is_incomplete_statement_prefix(
            "CREATE INDEX FOR (p:Person) ON (p.uid)"
        ));
        assert!(is_incomplete_statement_prefix(
            "DROP RANGE INDEX FOR (p:Person)"
        ));
        assert!(!is_incomplete_statement_prefix(
            "DROP RANGE INDEX FOR (p:Person) ON (p.age)"
        ));
        assert!(!is_incomplete_statement_prefix(
            "CREATE (p:Person {name: 'Alice'})"
        ));

        // CREATE / DROP CONSTRAINT
        assert!(is_incomplete_statement_prefix("CREATE CONSTRAINT"));
        assert!(is_incomplete_statement_prefix(
            "CREATE CONSTRAINT person_email IF NOT EXISTS"
        ));
        assert!(is_incomplete_statement_prefix(
            "CREATE CONSTRAINT FOR (p:Person)"
        ));
        assert!(is_incomplete_statement_prefix(
            "CREATE CONSTRAINT FOR (p:Person) REQUIRE p.email"
        ));
        assert!(is_incomplete_statement_prefix(
            "CREATE CONSTRAINT FOR (p:Person) REQUIRE p.email IS"
        ));
        assert!(!is_incomplete_statement_prefix(
            "CREATE CONSTRAINT FOR (p:Person) REQUIRE p.email IS UNIQUE"
        ));
        assert!(is_incomplete_statement_prefix(
            "DROP CONSTRAINT FOR (p:Person)"
        ));
        assert!(!is_incomplete_statement_prefix(
            "DROP CONSTRAINT FOR (p:Person) REQUIRE p.email IS UNIQUE"
        ));
    }
}
