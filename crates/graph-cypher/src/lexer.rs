//! Line/column span-tracking lexer for the supported Cypher subset.

use graph_core::{GraphError, Result};
use serde::{Deserialize, Serialize};
use std::fmt;

/// 1-based source location of a token in the Cypher input string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Span {
    /// 1-based line number.
    pub line: usize,
    /// 1-based column number (counted in Unicode scalar values).
    pub column: usize,
}

impl Span {
    /// Creates a new `Span`.
    #[inline]
    pub const fn new(line: usize, column: usize) -> Self {
        Self { line, column }
    }
}

/// A lexical token tagged with its starting source [`Span`].
#[derive(Debug, Clone, PartialEq)]
pub struct Token {
    /// Syntactic kind and payload of the token.
    pub kind: TokenKind,
    /// 1-based line and column where the token starts.
    pub span: Span,
}

/// Internal token representation paired with its byte range in the original source
/// so contextual names (labels, relationship types, property keys) preserve original casing.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RawToken {
    pub(crate) token: Token,
    pub(crate) start: usize,
    pub(crate) end: usize,
}

/// Lexical token kinds for the supported Cypher subset.
#[derive(Debug, Clone, PartialEq)]
pub enum TokenKind {
    // --- Case-insensitive keywords ---
    /// `CREATE`
    Create,
    /// `MATCH`
    Match,
    /// `WHERE`
    Where,
    /// `RETURN`
    Return,
    /// `SET`
    Set,
    /// `DELETE`
    Delete,
    /// `DETACH`
    Detach,
    /// `AND`
    And,
    /// `OR`
    Or,
    /// `XOR`
    Xor,
    /// `NOT`
    Not,
    /// `IS`
    Is,
    /// `NULL`
    Null,
    /// `TRUE`
    True,
    /// `FALSE`
    False,
    /// `AS`
    As,
    /// `DISTINCT`
    Distinct,
    /// `ORDER`
    Order,
    /// `BY`
    By,
    /// `ASC`
    Asc,
    /// `ASCENDING`
    Ascending,
    /// `DESC`
    Desc,
    /// `DESCENDING`
    Descending,
    /// `SKIP`
    Skip,
    /// `LIMIT`
    Limit,
    /// `IN`
    In,
    /// `CONTAINS`
    Contains,
    /// `STARTS`
    Starts,
    /// `ENDS`
    Ends,
    /// `WITH`
    With,
    /// `OPTIONAL`
    Optional,
    /// `UNWIND`
    Unwind,
    /// `MERGE`
    Merge,
    /// `ON`
    On,
    /// `REMOVE`
    Remove,
    /// `UNION`
    Union,
    /// `ALL`
    All,
    /// `EXPLAIN`
    Explain,
    /// `CASE`
    Case,
    /// `WHEN`
    When,
    /// `THEN`
    Then,
    /// `ELSE`
    Else,
    /// `END`
    End,
    /// `EXISTS`
    Exists,
    /// `ANY`
    Any,
    /// `NONE`
    None,
    /// `SINGLE`
    Single,
    /// `INDEX`
    Index,
    /// `DROP`
    Drop,
    /// `FOR`
    For,
    /// `IF`
    If,
    /// `SHORTESTPATH`
    ShortestPath,
    /// `ALLSHORTESTPATHS`
    AllShortestPaths,
    /// `PROFILE`
    Profile,
    /// `FOREACH`
    Foreach,
    /// `CALL`
    Call,
    /// `SHOW`
    Show,
    /// `INDEXES`
    Indexes,
    /// `LABELS`
    Labels,
    /// `RELATIONSHIP`
    Relationship,
    /// `TYPES`
    Types,
    /// `REDUCE`
    Reduce,
    /// `YIELD`
    Yield,
    /// `RANGE`
    Range,
    /// `CONSTRAINT`
    Constraint,
    /// `CONSTRAINTS`
    Constraints,
    /// `REQUIRE`
    Require,
    /// `UNIQUE`
    Unique,
    /// `BEGIN`
    Begin,
    /// `COMMIT`
    Commit,
    /// `ROLLBACK`
    Rollback,
    /// `TRANSACTION`
    Transaction,
    /// `TRANSACTIONS`
    Transactions,
    /// `TERMINATE`
    Terminate,

    // --- Identifiers, parameters & literals ---
    /// Unquoted or backtick-escaped identifier.
    Ident(String),
    /// Query parameter name (`$name`, `` $`quoted param` ``), stored without the leading `$`.
    Param(String),
    /// 64-bit signed integer literal.
    Int(i64),
    /// 64-bit floating-point literal.
    Float(f64),
    /// Single- or double-quoted string literal (unescaped).
    String(String),

    // --- Operators & delimiters ---
    /// `->`
    ArrowRight,
    /// `<-`
    ArrowLeft,
    /// `-`
    Minus,
    /// `(`
    LParen,
    /// `)`
    RParen,
    /// `[`
    LBracket,
    /// `]`
    RBracket,
    /// `{`
    LBrace,
    /// `}`
    RBrace,
    /// `:`
    Colon,
    /// `|`
    Pipe,
    /// `,`
    Comma,
    /// `;`
    Semicolon,
    /// `.`
    Dot,
    /// `..`
    DotDot,
    /// `*`
    Star,
    /// `=`
    Eq,
    /// `=~`
    RegexMatch,
    /// `<>` or `!=`
    NotEq,
    /// `<`
    Lt,
    /// `<=`
    LtEq,
    /// `>`
    Gt,
    /// `>=`
    GtEq,
    /// `+`
    Plus,
    /// `+=`
    PlusEq,
    /// `/`
    Slash,
    /// `%`
    Percent,
    /// `^`
    Caret,

    /// Synthetic end-of-input marker.
    Eof,
}

impl TokenKind {
    /// Returns `true` if this token is a Cypher keyword.
    #[inline]
    pub const fn is_keyword(&self) -> bool {
        matches!(
            self,
            Self::Create
                | Self::Match
                | Self::Where
                | Self::Return
                | Self::Set
                | Self::Delete
                | Self::Detach
                | Self::And
                | Self::Or
                | Self::Xor
                | Self::Not
                | Self::Is
                | Self::Null
                | Self::True
                | Self::False
                | Self::As
                | Self::Distinct
                | Self::Order
                | Self::By
                | Self::Asc
                | Self::Ascending
                | Self::Desc
                | Self::Descending
                | Self::Skip
                | Self::Limit
                | Self::In
                | Self::Contains
                | Self::Starts
                | Self::Ends
                | Self::With
                | Self::Optional
                | Self::Unwind
                | Self::Merge
                | Self::On
                | Self::Remove
                | Self::Union
                | Self::All
                | Self::Explain
                | Self::Case
                | Self::When
                | Self::Then
                | Self::Else
                | Self::End
                | Self::Exists
                | Self::Any
                | Self::None
                | Self::Single
                | Self::Index
                | Self::Drop
                | Self::For
                | Self::If
                | Self::ShortestPath
                | Self::AllShortestPaths
                | Self::Profile
                | Self::Foreach
                | Self::Call
                | Self::Show
                | Self::Indexes
                | Self::Labels
                | Self::Relationship
                | Self::Types
                | Self::Reduce
                | Self::Yield
                | Self::Range
                | Self::Constraint
                | Self::Constraints
                | Self::Require
                | Self::Unique
                | Self::Begin
                | Self::Commit
                | Self::Rollback
                | Self::Transaction
                | Self::Transactions
                | Self::Terminate
        )
    }
}

impl fmt::Display for TokenKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Create => write!(f, "CREATE"),
            Self::Match => write!(f, "MATCH"),
            Self::Where => write!(f, "WHERE"),
            Self::Return => write!(f, "RETURN"),
            Self::Set => write!(f, "SET"),
            Self::Delete => write!(f, "DELETE"),
            Self::Detach => write!(f, "DETACH"),
            Self::And => write!(f, "AND"),
            Self::Or => write!(f, "OR"),
            Self::Xor => write!(f, "XOR"),
            Self::Not => write!(f, "NOT"),
            Self::Is => write!(f, "IS"),
            Self::Null => write!(f, "NULL"),
            Self::True => write!(f, "TRUE"),
            Self::False => write!(f, "FALSE"),
            Self::As => write!(f, "AS"),
            Self::Distinct => write!(f, "DISTINCT"),
            Self::Order => write!(f, "ORDER"),
            Self::By => write!(f, "BY"),
            Self::Asc => write!(f, "ASC"),
            Self::Ascending => write!(f, "ASCENDING"),
            Self::Desc => write!(f, "DESC"),
            Self::Descending => write!(f, "DESCENDING"),
            Self::Skip => write!(f, "SKIP"),
            Self::Limit => write!(f, "LIMIT"),
            Self::In => write!(f, "IN"),
            Self::Contains => write!(f, "CONTAINS"),
            Self::Starts => write!(f, "STARTS"),
            Self::Ends => write!(f, "ENDS"),
            Self::With => write!(f, "WITH"),
            Self::Optional => write!(f, "OPTIONAL"),
            Self::Unwind => write!(f, "UNWIND"),
            Self::Merge => write!(f, "MERGE"),
            Self::On => write!(f, "ON"),
            Self::Remove => write!(f, "REMOVE"),
            Self::Union => write!(f, "UNION"),
            Self::All => write!(f, "ALL"),
            Self::Explain => write!(f, "EXPLAIN"),
            Self::Case => write!(f, "CASE"),
            Self::When => write!(f, "WHEN"),
            Self::Then => write!(f, "THEN"),
            Self::Else => write!(f, "ELSE"),
            Self::End => write!(f, "END"),
            Self::Exists => write!(f, "EXISTS"),
            Self::Any => write!(f, "ANY"),
            Self::None => write!(f, "NONE"),
            Self::Single => write!(f, "SINGLE"),
            Self::Index => write!(f, "INDEX"),
            Self::Drop => write!(f, "DROP"),
            Self::For => write!(f, "FOR"),
            Self::If => write!(f, "IF"),
            Self::ShortestPath => write!(f, "SHORTESTPATH"),
            Self::AllShortestPaths => write!(f, "ALLSHORTESTPATHS"),
            Self::Profile => write!(f, "PROFILE"),
            Self::Foreach => write!(f, "FOREACH"),
            Self::Call => write!(f, "CALL"),
            Self::Show => write!(f, "SHOW"),
            Self::Indexes => write!(f, "INDEXES"),
            Self::Labels => write!(f, "LABELS"),
            Self::Relationship => write!(f, "RELATIONSHIP"),
            Self::Types => write!(f, "TYPES"),
            Self::Reduce => write!(f, "REDUCE"),
            Self::Yield => write!(f, "YIELD"),
            Self::Range => write!(f, "RANGE"),
            Self::Constraint => write!(f, "CONSTRAINT"),
            Self::Constraints => write!(f, "CONSTRAINTS"),
            Self::Require => write!(f, "REQUIRE"),
            Self::Unique => write!(f, "UNIQUE"),
            Self::Begin => write!(f, "BEGIN"),
            Self::Commit => write!(f, "COMMIT"),
            Self::Rollback => write!(f, "ROLLBACK"),
            Self::Transaction => write!(f, "TRANSACTION"),
            Self::Transactions => write!(f, "TRANSACTIONS"),
            Self::Terminate => write!(f, "TERMINATE"),
            Self::Ident(name) => write!(f, "identifier '{name}'"),
            Self::Param(name) => write!(f, "parameter '${name}'"),
            Self::Int(v) => write!(f, "integer '{v}'"),
            Self::Float(v) => write!(f, "float '{v}'"),
            Self::String(s) => write!(f, "string \"{s}\""),
            Self::ArrowRight => write!(f, "'->'"),
            Self::ArrowLeft => write!(f, "'<-'"),
            Self::Minus => write!(f, "'-'"),
            Self::LParen => write!(f, "'('"),
            Self::RParen => write!(f, "')'"),
            Self::LBracket => write!(f, "'['"),
            Self::RBracket => write!(f, "']'"),
            Self::LBrace => write!(f, "'{{'"),
            Self::RBrace => write!(f, "'}}'"),
            Self::Colon => write!(f, "':'"),
            Self::Pipe => write!(f, "'|'"),
            Self::Comma => write!(f, "','"),
            Self::Semicolon => write!(f, "';'"),
            Self::Dot => write!(f, "'.'"),
            Self::DotDot => write!(f, "'..'"),
            Self::Star => write!(f, "'*'"),
            Self::Eq => write!(f, "'='"),
            Self::RegexMatch => write!(f, "'=~'"),
            Self::NotEq => write!(f, "'<>'"),
            Self::Lt => write!(f, "'<'"),
            Self::LtEq => write!(f, "'<='"),
            Self::Gt => write!(f, "'>'"),
            Self::GtEq => write!(f, "'>='"),
            Self::Plus => write!(f, "'+'"),
            Self::PlusEq => write!(f, "'+='"),
            Self::Slash => write!(f, "'/'"),
            Self::Percent => write!(f, "'%'"),
            Self::Caret => write!(f, "'^'"),
            Self::Eof => write!(f, "end of input"),
        }
    }
}

/// Tokenizes a Cypher query string into a vector of [`Token`]s ending with [`TokenKind::Eof`].
pub fn tokenize(input: &str) -> Result<Vec<Token>> {
    let raw = tokenize_with_ranges(input)?;
    Ok(raw.into_iter().map(|r| r.token).collect())
}

pub(crate) fn tokenize_with_ranges(input: &str) -> Result<Vec<RawToken>> {
    let mut lexer = Lexer::new(input);
    lexer.lex_all()
}

/// Stateful Cypher lexer tracking byte position and 1-based `(line, column)` coordinates.
#[derive(Debug)]
pub struct Lexer<'a> {
    input: &'a str,
    pos: usize,
    line: usize,
    column: usize,
}

impl<'a> Lexer<'a> {
    /// Creates a new lexer positioned at line 1, column 1 of `input`.
    pub const fn new(input: &'a str) -> Self {
        Self {
            input,
            pos: 0,
            line: 1,
            column: 1,
        }
    }

    /// Scans the entire input into a list of raw tokens terminated by [`TokenKind::Eof`].
    pub(crate) fn lex_all(&mut self) -> Result<Vec<RawToken>> {
        let mut tokens = Vec::new();
        loop {
            self.skip_whitespace_and_comments()?;
            let start = self.pos;
            let span = self.current_span();

            let Some(ch) = self.peek_char() else {
                tokens.push(RawToken {
                    token: Token {
                        kind: TokenKind::Eof,
                        span,
                    },
                    start,
                    end: start,
                });
                return Ok(tokens);
            };

            let kind = match ch {
                '(' => {
                    self.advance();
                    TokenKind::LParen
                }
                ')' => {
                    self.advance();
                    TokenKind::RParen
                }
                '[' => {
                    self.advance();
                    TokenKind::LBracket
                }
                ']' => {
                    self.advance();
                    TokenKind::RBracket
                }
                '{' => {
                    self.advance();
                    TokenKind::LBrace
                }
                '}' => {
                    self.advance();
                    TokenKind::RBrace
                }
                ':' => {
                    self.advance();
                    TokenKind::Colon
                }
                '|' => {
                    self.advance();
                    TokenKind::Pipe
                }
                ',' => {
                    self.advance();
                    TokenKind::Comma
                }
                ';' => {
                    self.advance();
                    TokenKind::Semicolon
                }
                '*' => {
                    self.advance();
                    TokenKind::Star
                }
                '=' => {
                    self.advance();
                    if self.peek_char() == Some('~') {
                        self.advance();
                        TokenKind::RegexMatch
                    } else {
                        TokenKind::Eq
                    }
                }
                '+' => {
                    self.advance();
                    if self.peek_char() == Some('=') {
                        self.advance();
                        TokenKind::PlusEq
                    } else {
                        TokenKind::Plus
                    }
                }
                '/' => {
                    self.advance();
                    TokenKind::Slash
                }
                '%' => {
                    self.advance();
                    TokenKind::Percent
                }
                '^' => {
                    self.advance();
                    TokenKind::Caret
                }
                '$' => self.lex_param(span)?,
                '-' => {
                    self.advance();
                    if self.peek_char() == Some('>') {
                        self.advance();
                        TokenKind::ArrowRight
                    } else {
                        TokenKind::Minus
                    }
                }
                '<' => {
                    self.advance();
                    match self.peek_char() {
                        Some('-') => {
                            self.advance();
                            TokenKind::ArrowLeft
                        }
                        Some('>') => {
                            self.advance();
                            TokenKind::NotEq
                        }
                        Some('=') => {
                            self.advance();
                            TokenKind::LtEq
                        }
                        _ => TokenKind::Lt,
                    }
                }
                '>' => {
                    self.advance();
                    if self.peek_char() == Some('=') {
                        self.advance();
                        TokenKind::GtEq
                    } else {
                        TokenKind::Gt
                    }
                }
                '!' => {
                    self.advance();
                    if self.peek_char() == Some('=') {
                        self.advance();
                        TokenKind::NotEq
                    } else {
                        return Err(GraphError::Parse {
                            line: span.line,
                            column: span.column,
                            message: "unexpected character '!' (use '!=' or 'NOT')".to_owned(),
                        });
                    }
                }
                '.' => {
                    self.advance();
                    if self.peek_char() == Some('.') {
                        self.advance();
                        TokenKind::DotDot
                    } else {
                        TokenKind::Dot
                    }
                }
                '\'' | '"' => self.lex_string(ch, span)?,
                '`' => self.lex_backtick_ident(span)?,
                '0'..='9' => self.lex_number(span)?,
                c if is_ident_start(c) => self.lex_ident_or_keyword(),
                other => {
                    return Err(GraphError::Parse {
                        line: span.line,
                        column: span.column,
                        message: format!("unexpected character '{other}'"),
                    });
                }
            };

            let end = self.pos;
            tokens.push(RawToken {
                token: Token { kind, span },
                start,
                end,
            });
        }
    }

    #[inline]
    const fn current_span(&self) -> Span {
        Span::new(self.line, self.column)
    }

    #[inline]
    fn peek_char(&self) -> Option<char> {
        self.input.get(self.pos..)?.chars().next()
    }

    #[inline]
    fn peek_second_char(&self) -> Option<char> {
        let mut chars = self.input.get(self.pos..)?.chars();
        chars.next()?;
        chars.next()
    }

    fn advance(&mut self) -> Option<char> {
        let ch = self.peek_char()?;
        self.pos += ch.len_utf8();
        if ch == '\n' {
            self.line += 1;
            self.column = 1;
        } else if ch == '\r' {
            if self.peek_char() != Some('\n') {
                self.line += 1;
                self.column = 1;
            }
        } else {
            self.column += 1;
        }
        Some(ch)
    }

    fn skip_whitespace_and_comments(&mut self) -> Result<()> {
        loop {
            while let Some(ch) = self.peek_char() {
                if ch.is_whitespace() {
                    self.advance();
                } else {
                    break;
                }
            }

            if self.peek_char() == Some('/') {
                match self.peek_second_char() {
                    Some('/') => {
                        self.advance();
                        self.advance();
                        while let Some(ch) = self.peek_char() {
                            if ch == '\n' || ch == '\r' {
                                break;
                            }
                            self.advance();
                        }
                        continue;
                    }
                    Some('*') => {
                        let start_span = self.current_span();
                        self.advance();
                        self.advance();
                        let mut closed = false;
                        while let Some(ch) = self.advance() {
                            if ch == '*' && self.peek_char() == Some('/') {
                                self.advance();
                                closed = true;
                                break;
                            }
                        }
                        if !closed {
                            return Err(GraphError::Parse {
                                line: start_span.line,
                                column: start_span.column,
                                message: "unterminated block comment".to_owned(),
                            });
                        }
                        continue;
                    }
                    _ => {}
                }
            }
            break;
        }
        Ok(())
    }

    fn lex_string(&mut self, quote: char, start_span: Span) -> Result<TokenKind> {
        // Consume opening quote.
        self.advance();
        let mut value = String::new();
        while let Some(ch) = self.advance() {
            if ch == quote {
                return Ok(TokenKind::String(value));
            }
            if ch == '\\' {
                let esc_span = self.current_span();
                let Some(escaped) = self.advance() else {
                    return Err(GraphError::Parse {
                        line: start_span.line,
                        column: start_span.column,
                        message: "unterminated string literal".to_owned(),
                    });
                };
                match escaped {
                    'n' => value.push('\n'),
                    't' => value.push('\t'),
                    'r' => value.push('\r'),
                    '\\' => value.push('\\'),
                    '\'' => value.push('\''),
                    '"' => value.push('"'),
                    'b' => value.push('\u{0008}'),
                    'f' => value.push('\u{000C}'),
                    'u' => {
                        let mut hex = String::with_capacity(4);
                        for _ in 0..4 {
                            let Some(h) = self.advance() else {
                                return Err(GraphError::Parse {
                                    line: esc_span.line,
                                    column: esc_span.column,
                                    message: "incomplete unicode escape sequence".to_owned(),
                                });
                            };
                            hex.push(h);
                        }
                        let code =
                            u32::from_str_radix(&hex, 16).map_err(|_| GraphError::Parse {
                                line: esc_span.line,
                                column: esc_span.column,
                                message: format!("invalid unicode escape '\\u{hex}'"),
                            })?;
                        let decoded = char::from_u32(code).ok_or_else(|| GraphError::Parse {
                            line: esc_span.line,
                            column: esc_span.column,
                            message: format!("invalid unicode scalar value '\\u{hex}'"),
                        })?;
                        value.push(decoded);
                    }
                    other => {
                        return Err(GraphError::Parse {
                            line: esc_span.line,
                            column: esc_span.column,
                            message: format!("unknown escape sequence '\\{other}'"),
                        });
                    }
                }
            } else {
                value.push(ch);
            }
        }
        Err(GraphError::Parse {
            line: start_span.line,
            column: start_span.column,
            message: "unterminated string literal".to_owned(),
        })
    }

    fn lex_backtick_ident(&mut self, start_span: Span) -> Result<TokenKind> {
        let ident = self.lex_backtick_name(start_span)?;
        Ok(TokenKind::Ident(ident))
    }

    fn lex_backtick_name(&mut self, start_span: Span) -> Result<String> {
        // Consume opening backtick.
        self.advance();
        let mut ident = String::new();
        while let Some(ch) = self.advance() {
            if ch == '`' {
                if self.peek_char() == Some('`') {
                    self.advance();
                    ident.push('`');
                    continue;
                }
                if ident.is_empty() {
                    return Err(GraphError::Parse {
                        line: start_span.line,
                        column: start_span.column,
                        message: "empty backtick-escaped identifier".to_owned(),
                    });
                }
                return Ok(ident);
            }
            ident.push(ch);
        }
        Err(GraphError::Parse {
            line: start_span.line,
            column: start_span.column,
            message: "unterminated backtick-escaped identifier".to_owned(),
        })
    }

    fn lex_param(&mut self, start_span: Span) -> Result<TokenKind> {
        // Consume leading '$'.
        self.advance();
        match self.peek_char() {
            Some('`') => {
                let backtick_span = self.current_span();
                let name = self.lex_backtick_name(backtick_span)?;
                Ok(TokenKind::Param(name))
            }
            Some(c) if is_ident_start(c) => {
                let start = self.pos;
                self.advance();
                while matches!(self.peek_char(), Some(ch) if is_ident_continue(ch)) {
                    self.advance();
                }
                let name = self.input[start..self.pos].to_owned();
                Ok(TokenKind::Param(name))
            }
            _ => Err(GraphError::Parse {
                line: start_span.line,
                column: start_span.column,
                message: "expected parameter name after '$'".to_owned(),
            }),
        }
    }

    fn lex_number(&mut self, start_span: Span) -> Result<TokenKind> {
        let start = self.pos;
        while matches!(self.peek_char(), Some('0'..='9')) {
            self.advance();
        }

        let mut is_float = false;
        // Only consume '.' as decimal point when followed by a digit so `1..3` lexes as `1`, `..`, `3`.
        if self.peek_char() == Some('.') && matches!(self.peek_second_char(), Some('0'..='9')) {
            is_float = true;
            self.advance();
            while matches!(self.peek_char(), Some('0'..='9')) {
                self.advance();
            }
        }

        if matches!(self.peek_char(), Some('e' | 'E')) {
            is_float = true;
            self.advance();
            if matches!(self.peek_char(), Some('+' | '-')) {
                self.advance();
            }
            let exp_start = self.pos;
            while matches!(self.peek_char(), Some('0'..='9')) {
                self.advance();
            }
            if self.pos == exp_start {
                return Err(GraphError::Parse {
                    line: start_span.line,
                    column: start_span.column,
                    message: "invalid floating-point exponent".to_owned(),
                });
            }
        }

        if let Some(next) = self.peek_char() {
            if is_ident_start(next) {
                return Err(GraphError::Parse {
                    line: self.line,
                    column: self.column,
                    message: format!("unexpected character '{next}' immediately after number"),
                });
            }
        }

        let slice = &self.input[start..self.pos];
        if is_float {
            let value = slice.parse::<f64>().map_err(|_| GraphError::Parse {
                line: start_span.line,
                column: start_span.column,
                message: format!("invalid float literal '{slice}'"),
            })?;
            if !value.is_finite() {
                return Err(GraphError::Parse {
                    line: start_span.line,
                    column: start_span.column,
                    message: format!("float literal out of range '{slice}'"),
                });
            }
            Ok(TokenKind::Float(value))
        } else {
            let value = slice.parse::<i64>().map_err(|_| GraphError::Parse {
                line: start_span.line,
                column: start_span.column,
                message: format!("integer literal out of range '{slice}'"),
            })?;
            Ok(TokenKind::Int(value))
        }
    }

    fn lex_ident_or_keyword(&mut self) -> TokenKind {
        let start = self.pos;
        self.advance();
        while matches!(self.peek_char(), Some(c) if is_ident_continue(c)) {
            self.advance();
        }
        let text = &self.input[start..self.pos];
        match_keyword(text).unwrap_or_else(|| TokenKind::Ident(text.to_owned()))
    }
}

#[inline]
fn is_ident_start(ch: char) -> bool {
    ch == '_' || ch.is_alphabetic()
}

#[inline]
fn is_ident_continue(ch: char) -> bool {
    ch == '_' || ch.is_alphanumeric()
}

fn match_keyword(text: &str) -> Option<TokenKind> {
    if text.eq_ignore_ascii_case("CREATE") {
        Some(TokenKind::Create)
    } else if text.eq_ignore_ascii_case("MATCH") {
        Some(TokenKind::Match)
    } else if text.eq_ignore_ascii_case("WHERE") {
        Some(TokenKind::Where)
    } else if text.eq_ignore_ascii_case("RETURN") {
        Some(TokenKind::Return)
    } else if text.eq_ignore_ascii_case("SET") {
        Some(TokenKind::Set)
    } else if text.eq_ignore_ascii_case("DELETE") {
        Some(TokenKind::Delete)
    } else if text.eq_ignore_ascii_case("DETACH") {
        Some(TokenKind::Detach)
    } else if text.eq_ignore_ascii_case("AND") {
        Some(TokenKind::And)
    } else if text.eq_ignore_ascii_case("OR") {
        Some(TokenKind::Or)
    } else if text.eq_ignore_ascii_case("XOR") {
        Some(TokenKind::Xor)
    } else if text.eq_ignore_ascii_case("NOT") {
        Some(TokenKind::Not)
    } else if text.eq_ignore_ascii_case("IS") {
        Some(TokenKind::Is)
    } else if text.eq_ignore_ascii_case("NULL") {
        Some(TokenKind::Null)
    } else if text.eq_ignore_ascii_case("TRUE") {
        Some(TokenKind::True)
    } else if text.eq_ignore_ascii_case("FALSE") {
        Some(TokenKind::False)
    } else if text.eq_ignore_ascii_case("AS") {
        Some(TokenKind::As)
    } else if text.eq_ignore_ascii_case("DISTINCT") {
        Some(TokenKind::Distinct)
    } else if text.eq_ignore_ascii_case("ORDER") {
        Some(TokenKind::Order)
    } else if text.eq_ignore_ascii_case("BY") {
        Some(TokenKind::By)
    } else if text.eq_ignore_ascii_case("ASC") {
        Some(TokenKind::Asc)
    } else if text.eq_ignore_ascii_case("ASCENDING") {
        Some(TokenKind::Ascending)
    } else if text.eq_ignore_ascii_case("DESC") {
        Some(TokenKind::Desc)
    } else if text.eq_ignore_ascii_case("DESCENDING") {
        Some(TokenKind::Descending)
    } else if text.eq_ignore_ascii_case("SKIP") {
        Some(TokenKind::Skip)
    } else if text.eq_ignore_ascii_case("LIMIT") {
        Some(TokenKind::Limit)
    } else if text.eq_ignore_ascii_case("IN") {
        Some(TokenKind::In)
    } else if text.eq_ignore_ascii_case("CONTAINS") {
        Some(TokenKind::Contains)
    } else if text.eq_ignore_ascii_case("STARTS") {
        Some(TokenKind::Starts)
    } else if text.eq_ignore_ascii_case("ENDS") {
        Some(TokenKind::Ends)
    } else if text.eq_ignore_ascii_case("WITH") {
        Some(TokenKind::With)
    } else if text.eq_ignore_ascii_case("OPTIONAL") {
        Some(TokenKind::Optional)
    } else if text.eq_ignore_ascii_case("UNWIND") {
        Some(TokenKind::Unwind)
    } else if text.eq_ignore_ascii_case("MERGE") {
        Some(TokenKind::Merge)
    } else if text.eq_ignore_ascii_case("ON") {
        Some(TokenKind::On)
    } else if text.eq_ignore_ascii_case("REMOVE") {
        Some(TokenKind::Remove)
    } else if text.eq_ignore_ascii_case("UNION") {
        Some(TokenKind::Union)
    } else if text.eq_ignore_ascii_case("ALL") {
        Some(TokenKind::All)
    } else if text.eq_ignore_ascii_case("EXPLAIN") {
        Some(TokenKind::Explain)
    } else if text.eq_ignore_ascii_case("CASE") {
        Some(TokenKind::Case)
    } else if text.eq_ignore_ascii_case("WHEN") {
        Some(TokenKind::When)
    } else if text.eq_ignore_ascii_case("THEN") {
        Some(TokenKind::Then)
    } else if text.eq_ignore_ascii_case("ELSE") {
        Some(TokenKind::Else)
    } else if text.eq_ignore_ascii_case("END") {
        Some(TokenKind::End)
    } else if text.eq_ignore_ascii_case("EXISTS") {
        Some(TokenKind::Exists)
    } else if text.eq_ignore_ascii_case("ANY") {
        Some(TokenKind::Any)
    } else if text.eq_ignore_ascii_case("NONE") {
        Some(TokenKind::None)
    } else if text.eq_ignore_ascii_case("SINGLE") {
        Some(TokenKind::Single)
    } else if text.eq_ignore_ascii_case("INDEX") {
        Some(TokenKind::Index)
    } else if text.eq_ignore_ascii_case("DROP") {
        Some(TokenKind::Drop)
    } else if text.eq_ignore_ascii_case("FOR") {
        Some(TokenKind::For)
    } else if text.eq_ignore_ascii_case("IF") {
        Some(TokenKind::If)
    } else if text.eq_ignore_ascii_case("SHORTESTPATH") {
        Some(TokenKind::ShortestPath)
    } else if text.eq_ignore_ascii_case("ALLSHORTESTPATHS") {
        Some(TokenKind::AllShortestPaths)
    } else if text.eq_ignore_ascii_case("PROFILE") {
        Some(TokenKind::Profile)
    } else if text.eq_ignore_ascii_case("FOREACH") {
        Some(TokenKind::Foreach)
    } else if text.eq_ignore_ascii_case("CALL") {
        Some(TokenKind::Call)
    } else if text.eq_ignore_ascii_case("SHOW") {
        Some(TokenKind::Show)
    } else if text.eq_ignore_ascii_case("INDEXES") {
        Some(TokenKind::Indexes)
    } else if text.eq_ignore_ascii_case("LABELS") {
        Some(TokenKind::Labels)
    } else if text.eq_ignore_ascii_case("RELATIONSHIP") {
        Some(TokenKind::Relationship)
    } else if text.eq_ignore_ascii_case("TYPES") {
        Some(TokenKind::Types)
    } else if text.eq_ignore_ascii_case("REDUCE") {
        Some(TokenKind::Reduce)
    } else if text.eq_ignore_ascii_case("YIELD") {
        Some(TokenKind::Yield)
    } else if text.eq_ignore_ascii_case("RANGE") {
        Some(TokenKind::Range)
    } else if text.eq_ignore_ascii_case("CONSTRAINT") {
        Some(TokenKind::Constraint)
    } else if text.eq_ignore_ascii_case("CONSTRAINTS") {
        Some(TokenKind::Constraints)
    } else if text.eq_ignore_ascii_case("REQUIRE") {
        Some(TokenKind::Require)
    } else if text.eq_ignore_ascii_case("UNIQUE") {
        Some(TokenKind::Unique)
    } else if text.eq_ignore_ascii_case("BEGIN") {
        Some(TokenKind::Begin)
    } else if text.eq_ignore_ascii_case("COMMIT") {
        Some(TokenKind::Commit)
    } else if text.eq_ignore_ascii_case("ROLLBACK") {
        Some(TokenKind::Rollback)
    } else if text.eq_ignore_ascii_case("TRANSACTION") {
        Some(TokenKind::Transaction)
    } else if text.eq_ignore_ascii_case("TRANSACTIONS") {
        Some(TokenKind::Transactions)
    } else if text.eq_ignore_ascii_case("TERMINATE") {
        Some(TokenKind::Terminate)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lex_ok(input: &str) -> Vec<Token> {
        match tokenize(input) {
            Ok(tokens) => tokens,
            Err(err) => panic!("expected lexing to succeed for {input:?}, got {err}"),
        }
    }

    fn lex_err(input: &str) -> (usize, usize, String) {
        match tokenize(input) {
            Ok(tokens) => panic!("expected lex error for {input:?}, got {tokens:?}"),
            Err(GraphError::Parse {
                line,
                column,
                message,
            }) => (line, column, message),
            Err(other) => panic!("expected GraphError::Parse for {input:?}, got {other:?}"),
        }
    }

    #[test]
    fn lexes_all_keywords_case_insensitively() {
        let input = "create MaTcH where RETURN set DELETE detach and OR xOr not IS null True false \
                     as DISTINCT order by asc ASCENDING DESC descending skip limit in CONTAINS \
                     starts ends with optional UNWIND merge ON remove UNION all EXPLAIN case WHEN \
                     then ELSE end EXISTS any NONE single INDEX drop FOR if shortestPath \
                     allShortestPaths PROFILE foreach CALL show INDEXES labels RELATIONSHIP types REDUCE \
                     yield RANGE constraint CoNsTrAiNtS require UNIQUE";
        let tokens = lex_ok(input);
        let kinds: Vec<TokenKind> = tokens.into_iter().map(|t| t.kind).collect();
        let expected = vec![
            TokenKind::Create,
            TokenKind::Match,
            TokenKind::Where,
            TokenKind::Return,
            TokenKind::Set,
            TokenKind::Delete,
            TokenKind::Detach,
            TokenKind::And,
            TokenKind::Or,
            TokenKind::Xor,
            TokenKind::Not,
            TokenKind::Is,
            TokenKind::Null,
            TokenKind::True,
            TokenKind::False,
            TokenKind::As,
            TokenKind::Distinct,
            TokenKind::Order,
            TokenKind::By,
            TokenKind::Asc,
            TokenKind::Ascending,
            TokenKind::Desc,
            TokenKind::Descending,
            TokenKind::Skip,
            TokenKind::Limit,
            TokenKind::In,
            TokenKind::Contains,
            TokenKind::Starts,
            TokenKind::Ends,
            TokenKind::With,
            TokenKind::Optional,
            TokenKind::Unwind,
            TokenKind::Merge,
            TokenKind::On,
            TokenKind::Remove,
            TokenKind::Union,
            TokenKind::All,
            TokenKind::Explain,
            TokenKind::Case,
            TokenKind::When,
            TokenKind::Then,
            TokenKind::Else,
            TokenKind::End,
            TokenKind::Exists,
            TokenKind::Any,
            TokenKind::None,
            TokenKind::Single,
            TokenKind::Index,
            TokenKind::Drop,
            TokenKind::For,
            TokenKind::If,
            TokenKind::ShortestPath,
            TokenKind::AllShortestPaths,
            TokenKind::Profile,
            TokenKind::Foreach,
            TokenKind::Call,
            TokenKind::Show,
            TokenKind::Indexes,
            TokenKind::Labels,
            TokenKind::Relationship,
            TokenKind::Types,
            TokenKind::Reduce,
            TokenKind::Yield,
            TokenKind::Range,
            TokenKind::Constraint,
            TokenKind::Constraints,
            TokenKind::Require,
            TokenKind::Unique,
            TokenKind::Eof,
        ];
        assert_eq!(expected.len() - 1, 68);
        assert_eq!(kinds, expected);
        for kind in &kinds[..kinds.len() - 1] {
            assert!(kind.is_keyword(), "expected {kind} to report is_keyword()");
            assert!(!kind.to_string().is_empty());
        }
        assert_eq!(TokenKind::Yield.to_string(), "YIELD");
        assert_eq!(TokenKind::Range.to_string(), "RANGE");
        assert_eq!(TokenKind::Constraint.to_string(), "CONSTRAINT");
        assert_eq!(TokenKind::Constraints.to_string(), "CONSTRAINTS");
        assert_eq!(TokenKind::Require.to_string(), "REQUIRE");
        assert_eq!(TokenKind::Unique.to_string(), "UNIQUE");
        assert!(!TokenKind::Eof.is_keyword());
        assert!(!TokenKind::Caret.is_keyword());
        assert!(!TokenKind::Param("x".to_owned()).is_keyword());
    }

    #[test]
    fn lexes_operators_delimiters_and_ranges() {
        let input = "-> <- - ( ) [ ] { } : | , ; . .. * = =~ <> != < <= > >= + += / % ^ 2^3 1..3 xs[1..3] xs[..2] xs[1..]";
        let kinds: Vec<TokenKind> = lex_ok(input).into_iter().map(|t| t.kind).collect();
        assert_eq!(
            kinds,
            vec![
                TokenKind::ArrowRight,
                TokenKind::ArrowLeft,
                TokenKind::Minus,
                TokenKind::LParen,
                TokenKind::RParen,
                TokenKind::LBracket,
                TokenKind::RBracket,
                TokenKind::LBrace,
                TokenKind::RBrace,
                TokenKind::Colon,
                TokenKind::Pipe,
                TokenKind::Comma,
                TokenKind::Semicolon,
                TokenKind::Dot,
                TokenKind::DotDot,
                TokenKind::Star,
                TokenKind::Eq,
                TokenKind::RegexMatch,
                TokenKind::NotEq,
                TokenKind::NotEq,
                TokenKind::Lt,
                TokenKind::LtEq,
                TokenKind::Gt,
                TokenKind::GtEq,
                TokenKind::Plus,
                TokenKind::PlusEq,
                TokenKind::Slash,
                TokenKind::Percent,
                TokenKind::Caret,
                TokenKind::Int(2),
                TokenKind::Caret,
                TokenKind::Int(3),
                TokenKind::Int(1),
                TokenKind::DotDot,
                TokenKind::Int(3),
                TokenKind::Ident("xs".to_owned()),
                TokenKind::LBracket,
                TokenKind::Int(1),
                TokenKind::DotDot,
                TokenKind::Int(3),
                TokenKind::RBracket,
                TokenKind::Ident("xs".to_owned()),
                TokenKind::LBracket,
                TokenKind::DotDot,
                TokenKind::Int(2),
                TokenKind::RBracket,
                TokenKind::Ident("xs".to_owned()),
                TokenKind::LBracket,
                TokenKind::Int(1),
                TokenKind::DotDot,
                TokenKind::RBracket,
                TokenKind::Eof,
            ]
        );
        assert_eq!(TokenKind::Caret.to_string(), "'^'");
    }

    #[test]
    fn lexes_query_parameters() {
        let input = "$name $min_age $_x1 $limit $SHOW $`quoted param` $`a``b` $şehir";
        let tokens = lex_ok(input);
        assert_eq!(tokens[0].span, Span::new(1, 1));
        assert_eq!(tokens[1].span, Span::new(1, 7));
        let kinds: Vec<TokenKind> = tokens.into_iter().map(|t| t.kind).collect();
        assert_eq!(
            kinds,
            vec![
                TokenKind::Param("name".to_owned()),
                TokenKind::Param("min_age".to_owned()),
                TokenKind::Param("_x1".to_owned()),
                TokenKind::Param("limit".to_owned()),
                TokenKind::Param("SHOW".to_owned()),
                TokenKind::Param("quoted param".to_owned()),
                TokenKind::Param("a`b".to_owned()),
                TokenKind::Param("şehir".to_owned()),
                TokenKind::Eof,
            ]
        );
        assert_eq!(
            TokenKind::Param("min_age".to_owned()).to_string(),
            "parameter '$min_age'"
        );
    }

    #[test]
    fn lexes_identifiers_and_backtick_escapes() {
        let input = "foo _bar123 `MATCH` `hello world` `a``b` şehir";
        let kinds: Vec<TokenKind> = lex_ok(input).into_iter().map(|t| t.kind).collect();
        assert_eq!(
            kinds,
            vec![
                TokenKind::Ident("foo".to_owned()),
                TokenKind::Ident("_bar123".to_owned()),
                TokenKind::Ident("MATCH".to_owned()),
                TokenKind::Ident("hello world".to_owned()),
                TokenKind::Ident("a`b".to_owned()),
                TokenKind::Ident("şehir".to_owned()),
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn lexes_numbers_and_scientific_notation() {
        let input = "0 42 9223372036854775807 12.75 0.5 1e5 2.5E-3 4e+2";
        let kinds: Vec<TokenKind> = lex_ok(input).into_iter().map(|t| t.kind).collect();
        assert_eq!(
            kinds,
            vec![
                TokenKind::Int(0),
                TokenKind::Int(42),
                TokenKind::Int(i64::MAX),
                TokenKind::Float(12.75),
                TokenKind::Float(0.5),
                TokenKind::Float(1e5),
                TokenKind::Float(2.5e-3),
                TokenKind::Float(4e2),
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn lexes_strings_and_escape_sequences() {
        let input = r#"'hello\nworld\t\\\'\"' "double\"quote\r\u0041""#;
        let kinds: Vec<TokenKind> = lex_ok(input).into_iter().map(|t| t.kind).collect();
        assert_eq!(
            kinds,
            vec![
                TokenKind::String("hello\nworld\t\\'\"".to_owned()),
                TokenKind::String("double\"quote\rA".to_owned()),
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn tracks_multiline_spans_and_skips_comments() {
        let input = "MATCH (a)\n  // line comment\n  /* block\n     comment */ RETURN a\r\nLIMIT 5";
        let tokens = lex_ok(input);
        assert_eq!(tokens[0].span, Span::new(1, 1)); // MATCH
        assert_eq!(tokens[1].span, Span::new(1, 7)); // (
        assert_eq!(tokens[2].span, Span::new(1, 8)); // a
        assert_eq!(tokens[3].span, Span::new(1, 9)); // )
        assert_eq!(tokens[4].kind, TokenKind::Return);
        assert_eq!(tokens[4].span, Span::new(4, 17)); // RETURN
        assert_eq!(tokens[5].span, Span::new(4, 24)); // a
        assert_eq!(tokens[6].kind, TokenKind::Limit);
        assert_eq!(tokens[6].span, Span::new(5, 1)); // LIMIT
        assert_eq!(tokens[7].span, Span::new(5, 7)); // 5
    }

    #[test]
    fn reports_accurate_lexer_error_coordinates() {
        let (line, col, msg) = lex_err("MATCH (a)\nWHERE a.x = 'unterminated");
        assert_eq!((line, col), (2, 13));
        assert!(msg.contains("unterminated string"));

        let (line, col, msg) = lex_err("MATCH (a) WHERE a.x = 'bad\\q'");
        assert_eq!((line, col), (1, 28));
        assert!(msg.contains("unknown escape"));

        let (line, col, msg) = lex_err("MATCH (a)\n  WHERE !a.ok");
        assert_eq!((line, col), (2, 9));
        assert!(msg.contains('!'));

        let (line, col, msg) = lex_err("MATCH (a) WHERE a.x = `unclosed");
        assert_eq!((line, col), (1, 23));
        assert!(msg.contains("unterminated backtick"));

        let (line, col, msg) = lex_err("MATCH (``)");
        assert_eq!((line, col), (1, 8));
        assert!(msg.contains("empty backtick"));

        let (line, col, msg) = lex_err("/* unclosed\ncomment");
        assert_eq!((line, col), (1, 1));
        assert!(msg.contains("unterminated block comment"));

        let (line, col, msg) = lex_err("RETURN 99999999999999999999999");
        assert_eq!((line, col), (1, 8));
        assert!(msg.contains("out of range"));

        let (line, col, msg) = lex_err("RETURN 123abc");
        assert_eq!((line, col), (1, 11));
        assert!(msg.contains("immediately after number"));

        let (line, col, msg) = lex_err("RETURN 1.5e");
        assert_eq!((line, col), (1, 8));
        assert!(msg.contains("exponent"));

        let (line, col, msg) = lex_err("MATCH (a) @");
        assert_eq!((line, col), (1, 11));
        assert!(msg.contains('@'));

        let (line, col, msg) = lex_err("MATCH (a) WHERE a.x ~ 'foo'");
        assert_eq!((line, col), (1, 21));
        assert!(msg.contains('~'));

        let (line, col, msg) = lex_err("RETURN $");
        assert_eq!((line, col), (1, 8));
        assert!(msg.contains("parameter name"));

        let (line, col, msg) = lex_err("RETURN $ name");
        assert_eq!((line, col), (1, 8));
        assert!(msg.contains("parameter name"));

        let (line, col, msg) = lex_err("RETURN $123");
        assert_eq!((line, col), (1, 8));
        assert!(msg.contains("parameter name"));

        let (line, col, msg) = lex_err("RETURN $``");
        assert_eq!((line, col), (1, 9));
        assert!(msg.contains("empty backtick"));

        let (line, col, msg) = lex_err("RETURN $`unclosed");
        assert_eq!((line, col), (1, 9));
        assert!(msg.contains("unterminated backtick"));
    }

    #[test]
    fn lexes_phase7_transaction_keywords_case_insensitively() {
        let tokens = lex_ok("begin BEGIN Commit cOmMiT rollback ROLLBACK transaction TrAnSaCtIoN");
        let kinds: Vec<TokenKind> = tokens.into_iter().map(|t| t.kind).collect();
        assert_eq!(
            kinds,
            vec![
                TokenKind::Begin,
                TokenKind::Begin,
                TokenKind::Commit,
                TokenKind::Commit,
                TokenKind::Rollback,
                TokenKind::Rollback,
                TokenKind::Transaction,
                TokenKind::Transaction,
                TokenKind::Eof,
            ]
        );
        assert!(TokenKind::Begin.is_keyword());
        assert!(TokenKind::Commit.is_keyword());
        assert!(TokenKind::Rollback.is_keyword());
        assert!(TokenKind::Transaction.is_keyword());
        assert_eq!(TokenKind::Begin.to_string(), "BEGIN");
        assert_eq!(TokenKind::Commit.to_string(), "COMMIT");
        assert_eq!(TokenKind::Rollback.to_string(), "ROLLBACK");
        assert_eq!(TokenKind::Transaction.to_string(), "TRANSACTION");
    }
}
