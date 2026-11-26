//! Recursive-descent parser turning a Cypher token stream into an AST [`Query`].

use crate::ast::{
    BinaryOp, Clause, Expr, LengthRange, NodePattern, OrderByItem, Pattern, Query, RelPattern,
    ReturnClause, ReturnItem, SetItem, SortDirection, UnaryOp,
};
use crate::lexer::{tokenize_with_ranges, RawToken, Span, TokenKind};
use graph_core::{Direction, GraphError, PropertyValue, Result};

/// Maximum expression nesting depth to guard against stack overflow on malformed input.
const MAX_EXPR_DEPTH: usize = 64;

/// Parses a Cypher query string into a [`Query`] AST.
///
/// All lexical and syntactic errors are reported as [`GraphError::Parse`] with 1-based
/// `(line, column)` source coordinates.
pub fn parse_query(input: &str) -> Result<Query> {
    let tokens = tokenize_with_ranges(input)?;
    let mut parser = Parser::new(input, tokens);
    parser.parse_query()
}

/// Recursive-descent Cypher parser.
#[derive(Debug)]
struct Parser<'a> {
    input: &'a str,
    tokens: Vec<RawToken>,
    pos: usize,
    expr_depth: usize,
}

impl<'a> Parser<'a> {
    const fn new(input: &'a str, tokens: Vec<RawToken>) -> Self {
        Self {
            input,
            tokens,
            pos: 0,
            expr_depth: 0,
        }
    }

    fn parse_query(&mut self) -> Result<Query> {
        let mut clauses = Vec::new();
        while !self.is_eof() && !self.check(&TokenKind::Semicolon) {
            let clause = self.parse_clause()?;
            let is_return = matches!(clause, Clause::Return(_));
            clauses.push(clause);
            if is_return {
                break;
            }
        }

        if clauses.is_empty() {
            let span = self.current_span();
            return Err(GraphError::Parse {
                line: span.line,
                column: span.column,
                message: "empty query".to_owned(),
            });
        }

        // Optional single trailing semicolon.
        self.eat(&TokenKind::Semicolon);

        if !self.is_eof() {
            let span = self.current_span();
            let found = self.current_kind().clone();
            return Err(GraphError::Parse {
                line: span.line,
                column: span.column,
                message: format!("unexpected token {found} after query"),
            });
        }

        Ok(Query { clauses })
    }

    fn parse_clause(&mut self) -> Result<Clause> {
        match self.current_kind() {
            TokenKind::Create => self.parse_create_clause(),
            TokenKind::Match => self.parse_match_clause(),
            TokenKind::Set => self.parse_set_clause(),
            TokenKind::Delete | TokenKind::Detach => self.parse_delete_clause(),
            TokenKind::Return => self.parse_return_clause(),
            TokenKind::Where => {
                let span = self.current_span();
                Err(GraphError::Parse {
                    line: span.line,
                    column: span.column,
                    message: "WHERE clause must immediately follow MATCH".to_owned(),
                })
            }
            other => {
                let span = self.current_span();
                let found = other.clone();
                Err(GraphError::Parse {
                    line: span.line,
                    column: span.column,
                    message: format!(
                        "expected clause (CREATE, MATCH, SET, DELETE, DETACH DELETE, or RETURN), found {found}"
                    ),
                })
            }
        }
    }

    fn parse_create_clause(&mut self) -> Result<Clause> {
        self.expect(&TokenKind::Create)?;
        let patterns = self.parse_pattern_list()?;
        Ok(Clause::Create(patterns))
    }

    fn parse_match_clause(&mut self) -> Result<Clause> {
        self.expect(&TokenKind::Match)?;
        let patterns = self.parse_pattern_list()?;
        let where_clause = if self.eat(&TokenKind::Where) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(Clause::Match {
            patterns,
            where_clause,
        })
    }

    fn parse_set_clause(&mut self) -> Result<Clause> {
        self.expect(&TokenKind::Set)?;
        let mut items = Vec::new();
        loop {
            let variable = self.parse_variable("in SET clause")?;
            if self.eat(&TokenKind::Dot) {
                let property = self.parse_symbolic_name("property name in SET clause")?;
                self.expect(&TokenKind::Eq)?;
                let value = self.parse_expr()?;
                items.push(SetItem::Property {
                    variable,
                    property,
                    value,
                });
            } else if self.check(&TokenKind::Colon) {
                while self.eat(&TokenKind::Colon) {
                    let label = self.parse_symbolic_name("label name in SET clause")?;
                    items.push(SetItem::AddLabel {
                        variable: variable.clone(),
                        label,
                    });
                }
            } else {
                let span = self.current_span();
                let found = self.current_kind().clone();
                return Err(GraphError::Parse {
                    line: span.line,
                    column: span.column,
                    message: format!(
                        "expected '.' or ':' after variable '{variable}' in SET clause, found {found}"
                    ),
                });
            }

            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        Ok(Clause::Set(items))
    }

    fn parse_delete_clause(&mut self) -> Result<Clause> {
        let detach = self.eat(&TokenKind::Detach);
        self.expect(&TokenKind::Delete)?;
        let mut exprs = Vec::new();
        loop {
            exprs.push(self.parse_expr()?);
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        Ok(Clause::Delete { detach, exprs })
    }

    fn parse_return_clause(&mut self) -> Result<Clause> {
        self.expect(&TokenKind::Return)?;
        let distinct = self.eat(&TokenKind::Distinct);

        let mut items = Vec::new();
        loop {
            let expr = self.parse_expr()?;
            let alias = if self.eat(&TokenKind::As) {
                Some(self.parse_symbolic_name("alias after AS")?)
            } else {
                None
            };
            items.push(ReturnItem { expr, alias });
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }

        let mut order_by = Vec::new();
        if self.eat(&TokenKind::Order) {
            self.expect(&TokenKind::By)?;
            loop {
                let expr = self.parse_expr()?;
                let direction = if self.eat(&TokenKind::Asc) {
                    SortDirection::Asc
                } else if self.eat(&TokenKind::Desc) {
                    SortDirection::Desc
                } else {
                    SortDirection::Asc
                };
                order_by.push(OrderByItem { expr, direction });
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }

        let skip = if self.eat(&TokenKind::Skip) {
            Some(self.parse_non_negative_usize("SKIP")?)
        } else {
            None
        };

        let limit = if self.eat(&TokenKind::Limit) {
            Some(self.parse_non_negative_usize("LIMIT")?)
        } else {
            None
        };

        Ok(Clause::Return(ReturnClause {
            distinct,
            items,
            order_by,
            skip,
            limit,
        }))
    }

    fn parse_pattern_list(&mut self) -> Result<Vec<Pattern>> {
        let mut patterns = Vec::new();
        loop {
            patterns.push(self.parse_pattern()?);
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        Ok(patterns)
    }

    fn parse_pattern(&mut self) -> Result<Pattern> {
        let path_var = if matches!(self.current_kind(), TokenKind::Ident(_))
            && matches!(self.peek_kind(1), TokenKind::Eq)
        {
            let name = self.parse_variable("for path variable")?;
            self.expect(&TokenKind::Eq)?;
            Some(name)
        } else {
            None
        };

        let start = self.parse_node_pattern()?;
        let mut segments = Vec::new();
        while matches!(self.current_kind(), TokenKind::Minus | TokenKind::ArrowLeft) {
            let rel = self.parse_rel_pattern()?;
            let next_node = self.parse_node_pattern()?;
            segments.push((rel, next_node));
        }

        Ok(Pattern {
            path_var,
            start,
            segments,
        })
    }

    fn parse_node_pattern(&mut self) -> Result<NodePattern> {
        self.expect(&TokenKind::LParen)?;

        let variable = if matches!(self.current_kind(), TokenKind::Ident(_)) {
            Some(self.parse_variable("for node pattern")?)
        } else {
            None
        };

        let mut labels = Vec::new();
        while self.eat(&TokenKind::Colon) {
            labels.push(self.parse_symbolic_name("node label")?);
        }

        let properties = if self.check(&TokenKind::LBrace) {
            self.parse_property_map()?
        } else {
            Vec::new()
        };

        self.expect(&TokenKind::RParen)?;
        Ok(NodePattern {
            variable,
            labels,
            properties,
        })
    }

    fn parse_rel_pattern(&mut self) -> Result<RelPattern> {
        let has_left = match self.current_kind() {
            TokenKind::ArrowLeft => {
                self.advance();
                true
            }
            TokenKind::Minus => {
                self.advance();
                false
            }
            other => {
                let span = self.current_span();
                let found = other.clone();
                return Err(GraphError::Parse {
                    line: span.line,
                    column: span.column,
                    message: format!("expected '-' or '<-' to start relationship pattern, found {found}"),
                });
            }
        };

        let mut variable = None;
        let mut rel_types = Vec::new();
        let mut length = None;
        let mut properties = Vec::new();

        if self.eat(&TokenKind::LBracket) {
            if matches!(self.current_kind(), TokenKind::Ident(_)) {
                variable = Some(self.parse_variable("for relationship pattern")?);
            }

            if self.eat(&TokenKind::Colon) {
                rel_types.push(self.parse_symbolic_name("relationship type")?);
                while self.eat(&TokenKind::Pipe) {
                    // Cypher permits both `:A|B` and `:A|:B`.
                    self.eat(&TokenKind::Colon);
                    rel_types.push(self.parse_symbolic_name("relationship type after '|'")?);
                }
            }

            if self.eat(&TokenKind::Star) {
                length = Some(self.parse_length_range()?);
            }

            if self.check(&TokenKind::LBrace) {
                properties = self.parse_property_map()?;
            }

            self.expect(&TokenKind::RBracket)?;
        }

        let has_right = match self.current_kind() {
            TokenKind::ArrowRight => {
                self.advance();
                true
            }
            TokenKind::Minus => {
                self.advance();
                false
            }
            other => {
                let span = self.current_span();
                let found = other.clone();
                return Err(GraphError::Parse {
                    line: span.line,
                    column: span.column,
                    message: format!("expected '-' or '->' to close relationship pattern, found {found}"),
                });
            }
        };

        let direction = match (has_left, has_right) {
            (false, true) => Direction::Outgoing,
            (true, false) => Direction::Incoming,
            (false, false) | (true, true) => Direction::Both,
        };

        Ok(RelPattern {
            variable,
            rel_types,
            direction,
            length,
            properties,
        })
    }

    fn parse_length_range(&mut self) -> Result<LengthRange> {
        let range_span = self.current_span();

        if self.eat(&TokenKind::DotDot) {
            // `*..3` or `*..`
            let max = if matches!(self.current_kind(), TokenKind::Int(_)) {
                Some(self.parse_non_negative_usize("variable-length upper bound")?)
            } else {
                None
            };
            return Ok(LengthRange { min: None, max });
        }

        if matches!(self.current_kind(), TokenKind::Int(_)) {
            let first = self.parse_non_negative_usize("variable-length bound")?;
            if self.eat(&TokenKind::DotDot) {
                // `*1..3` or `*2..`
                let max = if matches!(self.current_kind(), TokenKind::Int(_)) {
                    let upper = self.parse_non_negative_usize("variable-length upper bound")?;
                    if first > upper {
                        return Err(GraphError::Parse {
                            line: range_span.line,
                            column: range_span.column,
                            message: format!(
                                "variable-length range min ({first}) cannot exceed max ({upper})"
                            ),
                        });
                    }
                    Some(upper)
                } else {
                    None
                };
                return Ok(LengthRange {
                    min: Some(first),
                    max,
                });
            }
            // Exact length `*2`
            return Ok(LengthRange {
                min: Some(first),
                max: Some(first),
            });
        }

        // Unbounded `*`
        Ok(LengthRange {
            min: None,
            max: None,
        })
    }

    fn parse_property_map(&mut self) -> Result<Vec<(String, Expr)>> {
        self.expect(&TokenKind::LBrace)?;
        let mut props = Vec::new();
        if !self.check(&TokenKind::RBrace) {
            loop {
                let key = self.parse_symbolic_name("property key")?;
                self.expect(&TokenKind::Colon)?;
                let value = self.parse_expr()?;
                props.push((key, value));
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }
        self.expect(&TokenKind::RBrace)?;
        Ok(props)
    }

    // --- Expressions (precedence lowest -> highest) ---
    //
    // 1. OR
    // 2. XOR
    // 3. AND
    // 4. NOT (prefix)
    // 5. Comparisons (=, <>, !=, <, <=, >, >=)
    // 6. String/List/Null predicates (IS [NOT] NULL, IN, CONTAINS, STARTS WITH, ENDS WITH)
    // 7. Additive (+, -)
    // 8. Multiplicative (*, /, %)
    // 9. Unary (-)
    // 10. Postfix (.prop, :Label) & Primary (literals, variables, lists, function calls, parens)

    fn parse_expr(&mut self) -> Result<Expr> {
        if self.expr_depth >= MAX_EXPR_DEPTH {
            let span = self.current_span();
            return Err(GraphError::Parse {
                line: span.line,
                column: span.column,
                message: "expression nesting exceeds maximum depth".to_owned(),
            });
        }
        self.expr_depth += 1;
        let result = self.parse_or();
        self.expr_depth -= 1;
        result
    }

    fn parse_or(&mut self) -> Result<Expr> {
        let mut expr = self.parse_xor()?;
        while self.eat(&TokenKind::Or) {
            let right = self.parse_xor()?;
            expr = Expr::Binary {
                left: Box::new(expr),
                op: BinaryOp::Or,
                right: Box::new(right),
            };
        }
        Ok(expr)
    }

    fn parse_xor(&mut self) -> Result<Expr> {
        let mut expr = self.parse_and()?;
        while self.eat(&TokenKind::Xor) {
            let right = self.parse_and()?;
            expr = Expr::Binary {
                left: Box::new(expr),
                op: BinaryOp::Xor,
                right: Box::new(right),
            };
        }
        Ok(expr)
    }

    fn parse_and(&mut self) -> Result<Expr> {
        let mut expr = self.parse_not()?;
        while self.eat(&TokenKind::And) {
            let right = self.parse_not()?;
            expr = Expr::Binary {
                left: Box::new(expr),
                op: BinaryOp::And,
                right: Box::new(right),
            };
        }
        Ok(expr)
    }

    fn parse_not(&mut self) -> Result<Expr> {
        if self.eat(&TokenKind::Not) {
            if self.expr_depth >= MAX_EXPR_DEPTH {
                let span = self.current_span();
                return Err(GraphError::Parse {
                    line: span.line,
                    column: span.column,
                    message: "expression nesting exceeds maximum depth".to_owned(),
                });
            }
            self.expr_depth += 1;
            let expr = self.parse_not();
            self.expr_depth -= 1;
            return Ok(Expr::Unary {
                op: UnaryOp::Not,
                expr: Box::new(expr?),
            });
        }
        self.parse_comparison()
    }

    fn parse_comparison(&mut self) -> Result<Expr> {
        let mut expr = self.parse_predicate()?;
        loop {
            let op = match self.current_kind() {
                TokenKind::Eq => BinaryOp::Eq,
                TokenKind::NotEq => BinaryOp::NotEq,
                TokenKind::Lt => BinaryOp::Lt,
                TokenKind::LtEq => BinaryOp::LtEq,
                TokenKind::Gt => BinaryOp::Gt,
                TokenKind::GtEq => BinaryOp::GtEq,
                _ => break,
            };
            self.advance();
            let right = self.parse_predicate()?;
            expr = Expr::Binary {
                left: Box::new(expr),
                op,
                right: Box::new(right),
            };
        }
        Ok(expr)
    }

    fn parse_predicate(&mut self) -> Result<Expr> {
        let mut expr = self.parse_additive()?;
        loop {
            if self.eat(&TokenKind::Is) {
                let negated = self.eat(&TokenKind::Not);
                self.expect(&TokenKind::Null)?;
                expr = Expr::IsNull {
                    expr: Box::new(expr),
                    negated,
                };
            } else if self.eat(&TokenKind::In) {
                let right = self.parse_additive()?;
                expr = Expr::Binary {
                    left: Box::new(expr),
                    op: BinaryOp::In,
                    right: Box::new(right),
                };
            } else if self.eat(&TokenKind::Contains) {
                let right = self.parse_additive()?;
                expr = Expr::Binary {
                    left: Box::new(expr),
                    op: BinaryOp::Contains,
                    right: Box::new(right),
                };
            } else if self.eat(&TokenKind::Starts) {
                self.expect(&TokenKind::With)?;
                let right = self.parse_additive()?;
                expr = Expr::Binary {
                    left: Box::new(expr),
                    op: BinaryOp::StartsWith,
                    right: Box::new(right),
                };
            } else if self.eat(&TokenKind::Ends) {
                self.expect(&TokenKind::With)?;
                let right = self.parse_additive()?;
                expr = Expr::Binary {
                    left: Box::new(expr),
                    op: BinaryOp::EndsWith,
                    right: Box::new(right),
                };
            } else {
                break;
            }
        }
        Ok(expr)
    }

    fn parse_additive(&mut self) -> Result<Expr> {
        let mut expr = self.parse_multiplicative()?;
        loop {
            let op = match self.current_kind() {
                TokenKind::Plus => BinaryOp::Add,
                TokenKind::Minus => BinaryOp::Sub,
                _ => break,
            };
            self.advance();
            let right = self.parse_multiplicative()?;
            expr = Expr::Binary {
                left: Box::new(expr),
                op,
                right: Box::new(right),
            };
        }
        Ok(expr)
    }

    fn parse_multiplicative(&mut self) -> Result<Expr> {
        let mut expr = self.parse_unary()?;
        loop {
            let op = match self.current_kind() {
                TokenKind::Star => BinaryOp::Mul,
                TokenKind::Slash => BinaryOp::Div,
                TokenKind::Percent => BinaryOp::Mod,
                _ => break,
            };
            self.advance();
            let right = self.parse_unary()?;
            expr = Expr::Binary {
                left: Box::new(expr),
                op,
                right: Box::new(right),
            };
        }
        Ok(expr)
    }

    fn parse_unary(&mut self) -> Result<Expr> {
        if self.eat(&TokenKind::Minus) {
            if self.expr_depth >= MAX_EXPR_DEPTH {
                let span = self.current_span();
                return Err(GraphError::Parse {
                    line: span.line,
                    column: span.column,
                    message: "expression nesting exceeds maximum depth".to_owned(),
                });
            }
            self.expr_depth += 1;
            let expr = self.parse_unary();
            self.expr_depth -= 1;
            return Ok(Expr::Unary {
                op: UnaryOp::Neg,
                expr: Box::new(expr?),
            });
        }
        self.parse_postfix()
    }

    fn parse_postfix(&mut self) -> Result<Expr> {
        let mut expr = self.parse_primary()?;
        loop {
            if self.eat(&TokenKind::Dot) {
                let key = self.parse_symbolic_name("property name after '.'")?;
                expr = Expr::Property {
                    expr: Box::new(expr),
                    key,
                };
            } else if self.eat(&TokenKind::Colon) {
                let first_label = self.parse_symbolic_name("label name after ':'")?;
                if self.check(&TokenKind::Colon) {
                    // Chained label checks `n:Person:Admin` desugar to `n:Person AND n:Admin`.
                    let base = expr;
                    let mut combined = Expr::HasLabel {
                        expr: Box::new(base.clone()),
                        label: first_label,
                    };
                    while self.eat(&TokenKind::Colon) {
                        let next_label = self.parse_symbolic_name("label name after ':'")?;
                        combined = Expr::Binary {
                            left: Box::new(combined),
                            op: BinaryOp::And,
                            right: Box::new(Expr::HasLabel {
                                expr: Box::new(base.clone()),
                                label: next_label,
                            }),
                        };
                    }
                    expr = combined;
                } else {
                    expr = Expr::HasLabel {
                        expr: Box::new(expr),
                        label: first_label,
                    };
                }
                break;
            } else {
                break;
            }
        }
        Ok(expr)
    }

    fn parse_primary(&mut self) -> Result<Expr> {
        let span = self.current_span();
        match self.current_kind().clone() {
            TokenKind::Null => {
                self.advance();
                Ok(Expr::Literal(PropertyValue::Null))
            }
            TokenKind::True => {
                self.advance();
                Ok(Expr::Literal(PropertyValue::Bool(true)))
            }
            TokenKind::False => {
                self.advance();
                Ok(Expr::Literal(PropertyValue::Bool(false)))
            }
            TokenKind::Int(v) => {
                self.advance();
                Ok(Expr::Literal(PropertyValue::Int(v)))
            }
            TokenKind::Float(v) => {
                self.advance();
                Ok(Expr::Literal(PropertyValue::Float(v)))
            }
            TokenKind::String(s) => {
                self.advance();
                Ok(Expr::Literal(PropertyValue::String(s)))
            }
            TokenKind::Ident(name) => {
                self.advance();
                if self.eat(&TokenKind::LParen) {
                    self.parse_function_call(name)
                } else {
                    Ok(Expr::Variable(name))
                }
            }
            TokenKind::LBracket => {
                self.advance();
                let mut elements = Vec::new();
                if !self.check(&TokenKind::RBracket) {
                    loop {
                        elements.push(self.parse_expr()?);
                        if !self.eat(&TokenKind::Comma) {
                            break;
                        }
                    }
                }
                self.expect(&TokenKind::RBracket)?;
                Ok(Expr::List(elements))
            }
            TokenKind::LParen => {
                self.advance();
                let expr = self.parse_expr()?;
                self.expect(&TokenKind::RParen)?;
                Ok(expr)
            }
            found => Err(GraphError::Parse {
                line: span.line,
                column: span.column,
                message: format!("expected expression, found {found}"),
            }),
        }
    }

    fn parse_function_call(&mut self, name: String) -> Result<Expr> {
        if self.check(&TokenKind::Star) {
            let star_span = self.current_span();
            if name.eq_ignore_ascii_case("count") {
                self.advance();
                self.expect(&TokenKind::RParen)?;
                return Ok(Expr::CountStar);
            }
            return Err(GraphError::Parse {
                line: star_span.line,
                column: star_span.column,
                message: format!("'*' argument is only valid in COUNT(*), not {name}(*)"),
            });
        }

        let distinct = self.eat(&TokenKind::Distinct);
        let mut args = Vec::new();
        if self.check(&TokenKind::RParen) {
            if distinct {
                let span = self.current_span();
                return Err(GraphError::Parse {
                    line: span.line,
                    column: span.column,
                    message: "DISTINCT requires at least one function argument".to_owned(),
                });
            }
        } else {
            loop {
                args.push(self.parse_expr()?);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }

        self.expect(&TokenKind::RParen)?;
        Ok(Expr::FunctionCall {
            name,
            distinct,
            args,
        })
    }

    // --- Token stream helpers ---

    fn parse_variable(&mut self, context: &str) -> Result<String> {
        let span = self.current_span();
        match self.current_kind().clone() {
            TokenKind::Ident(name) => {
                self.advance();
                Ok(name)
            }
            found => Err(GraphError::Parse {
                line: span.line,
                column: span.column,
                message: format!("expected variable {context}, found {found}"),
            }),
        }
    }

    /// Parses a contextual identifier (labels, relationship types, property keys, aliases).
    /// Accepts both regular/backtick identifiers and keywords while preserving original casing.
    fn parse_symbolic_name(&mut self, context: &str) -> Result<String> {
        let raw = self.current_raw();
        let span = raw.token.span;
        match &raw.token.kind {
            TokenKind::Ident(name) => {
                let owned = name.clone();
                self.advance();
                Ok(owned)
            }
            kind if kind.is_keyword() => {
                let owned = self.input[raw.start..raw.end].to_owned();
                self.advance();
                Ok(owned)
            }
            found => {
                let found = found.clone();
                Err(GraphError::Parse {
                    line: span.line,
                    column: span.column,
                    message: format!("expected {context}, found {found}"),
                })
            }
        }
    }

    fn parse_non_negative_usize(&mut self, context: &str) -> Result<usize> {
        let span = self.current_span();
        match self.current_kind() {
            TokenKind::Int(v) => {
                let value = *v;
                self.advance();
                usize::try_from(value).map_err(|_| GraphError::Parse {
                    line: span.line,
                    column: span.column,
                    message: format!("{context} requires a non-negative integer, got {value}"),
                })
            }
            found => {
                let found = found.clone();
                Err(GraphError::Parse {
                    line: span.line,
                    column: span.column,
                    message: format!("expected non-negative integer for {context}, found {found}"),
                })
            }
        }
    }

    #[inline]
    fn current_raw(&self) -> &RawToken {
        let idx = self.pos.min(self.tokens.len().saturating_sub(1));
        &self.tokens[idx]
    }

    #[inline]
    fn current_kind(&self) -> &TokenKind {
        &self.current_raw().token.kind
    }

    #[inline]
    fn current_span(&self) -> Span {
        self.current_raw().token.span
    }

    #[inline]
    fn peek_kind(&self, offset: usize) -> &TokenKind {
        let idx = (self.pos + offset).min(self.tokens.len().saturating_sub(1));
        &self.tokens[idx].token.kind
    }

    #[inline]
    fn is_eof(&self) -> bool {
        matches!(self.current_kind(), TokenKind::Eof)
    }

    #[inline]
    fn check(&self, expected: &TokenKind) -> bool {
        self.current_kind() == expected
    }

    fn advance(&mut self) {
        if self.pos + 1 < self.tokens.len() {
            self.pos += 1;
        }
    }

    fn eat(&mut self, expected: &TokenKind) -> bool {
        if self.check(expected) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, expected: &TokenKind) -> Result<Span> {
        let span = self.current_span();
        if self.check(expected) {
            self.advance();
            Ok(span)
        } else {
            let found = self.current_kind().clone();
            Err(GraphError::Parse {
                line: span.line,
                column: span.column,
                message: format!("expected {expected}, found {found}"),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};

    fn parse_ok(input: &str) -> Query {
        match parse_query(input) {
            Ok(query) => query,
            Err(err) => panic!("expected parse_query to succeed for {input:?}, got {err}"),
        }
    }

    fn parse_err(input: &str) -> (usize, usize, String) {
        match parse_query(input) {
            Ok(query) => panic!("expected parse error for {input:?}, got {query:?}"),
            Err(GraphError::Parse {
                line,
                column,
                message,
            }) => (line, column, message),
            Err(other) => panic!("expected GraphError::Parse for {input:?}, got {other:?}"),
        }
    }

    fn parse_where_expr(expr_src: &str) -> Expr {
        let query_src = format!("MATCH (a) WHERE {expr_src} RETURN a");
        let query = parse_ok(&query_src);
        match query.clauses.first() {
            Some(Clause::Match {
                where_clause: Some(expr),
                ..
            }) => expr.clone(),
            other => panic!("expected Match with WHERE clause, got {other:?}"),
        }
    }

    fn assert_serde_bounds<T: Serialize + for<'de> Deserialize<'de>>() {}

    #[test]
    fn ast_types_implement_serde() {
        assert_serde_bounds::<Query>();
        assert_serde_bounds::<Clause>();
        assert_serde_bounds::<Pattern>();
        assert_serde_bounds::<NodePattern>();
        assert_serde_bounds::<RelPattern>();
        assert_serde_bounds::<LengthRange>();
        assert_serde_bounds::<SetItem>();
        assert_serde_bounds::<ReturnClause>();
        assert_serde_bounds::<ReturnItem>();
        assert_serde_bounds::<OrderByItem>();
        assert_serde_bounds::<SortDirection>();
        assert_serde_bounds::<UnaryOp>();
        assert_serde_bounds::<BinaryOp>();
        assert_serde_bounds::<Expr>();
        assert_serde_bounds::<Span>();
    }

    #[test]
    fn parses_create_node_and_relationship_chain() {
        let query = parse_ok(
            "CREATE (a:Person:Admin {name: 'Alice', age: 30, tags: ['rust', 'db']})\
             -[r:KNOWS {since: 2021, weight: 1.5}]->\
             (b:Person {name: \"Bob\"});",
        );
        assert_eq!(query.clauses.len(), 1);
        let expected = Clause::Create(vec![Pattern {
            path_var: None,
            start: NodePattern {
                variable: Some("a".to_owned()),
                labels: vec!["Person".to_owned(), "Admin".to_owned()],
                properties: vec![
                    (
                        "name".to_owned(),
                        Expr::Literal(PropertyValue::String("Alice".to_owned())),
                    ),
                    ("age".to_owned(), Expr::Literal(PropertyValue::Int(30))),
                    (
                        "tags".to_owned(),
                        Expr::List(vec![
                            Expr::Literal(PropertyValue::String("rust".to_owned())),
                            Expr::Literal(PropertyValue::String("db".to_owned())),
                        ]),
                    ),
                ],
            },
            segments: vec![(
                RelPattern {
                    variable: Some("r".to_owned()),
                    rel_types: vec!["KNOWS".to_owned()],
                    direction: Direction::Outgoing,
                    length: None,
                    properties: vec![
                        ("since".to_owned(), Expr::Literal(PropertyValue::Int(2021))),
                        (
                            "weight".to_owned(),
                            Expr::Literal(PropertyValue::Float(1.5)),
                        ),
                    ],
                },
                NodePattern {
                    variable: Some("b".to_owned()),
                    labels: vec!["Person".to_owned()],
                    properties: vec![(
                        "name".to_owned(),
                        Expr::Literal(PropertyValue::String("Bob".to_owned())),
                    )],
                },
            )],
        }]);
        assert_eq!(query.clauses[0], expected);
    }

    #[test]
    fn parses_all_relationship_directions_and_shorthands() {
        let query = parse_ok(
            "MATCH (a)-[r1:A]->(b)<-[r2:B]-(c)-[r3:C]-(d)<-[r4:D]->(e)-->(f)<--(g)--(h)<-->(i) RETURN a",
        );
        let Clause::Match { patterns, .. } = &query.clauses[0] else {
            panic!("expected MATCH clause");
        };
        assert_eq!(patterns.len(), 1);
        let segs = &patterns[0].segments;
        assert_eq!(segs.len(), 8);
        assert_eq!(segs[0].0.direction, Direction::Outgoing);
        assert_eq!(segs[1].0.direction, Direction::Incoming);
        assert_eq!(segs[2].0.direction, Direction::Both);
        assert_eq!(segs[3].0.direction, Direction::Both);
        assert_eq!(segs[4].0.direction, Direction::Outgoing);
        assert_eq!(segs[4].0.rel_types, Vec::<String>::new());
        assert_eq!(segs[5].0.direction, Direction::Incoming);
        assert_eq!(segs[6].0.direction, Direction::Both);
        assert_eq!(segs[7].0.direction, Direction::Both);
    }

    #[test]
    fn parses_multi_type_and_all_variable_length_forms() {
        let query = parse_ok(
            "MATCH p = (a)-[:A|B*]->(b)-[:C|:D*2]->(c)-[*1..3]->(d)-[*..3]->(e)-[*2..]->(f)-[*..]->(g) RETURN p",
        );
        let Clause::Match { patterns, .. } = &query.clauses[0] else {
            panic!("expected MATCH clause");
        };
        let pat = &patterns[0];
        assert_eq!(pat.path_var.as_deref(), Some("p"));
        assert_eq!(pat.segments.len(), 6);

        assert_eq!(pat.segments[0].0.rel_types, vec!["A", "B"]);
        assert_eq!(
            pat.segments[0].0.length,
            Some(LengthRange {
                min: None,
                max: None
            })
        );

        assert_eq!(pat.segments[1].0.rel_types, vec!["C", "D"]);
        assert_eq!(
            pat.segments[1].0.length,
            Some(LengthRange {
                min: Some(2),
                max: Some(2)
            })
        );

        assert_eq!(pat.segments[2].0.rel_types, Vec::<String>::new());
        assert_eq!(
            pat.segments[2].0.length,
            Some(LengthRange {
                min: Some(1),
                max: Some(3)
            })
        );

        assert_eq!(
            pat.segments[3].0.length,
            Some(LengthRange {
                min: None,
                max: Some(3)
            })
        );

        assert_eq!(
            pat.segments[4].0.length,
            Some(LengthRange {
                min: Some(2),
                max: None
            })
        );

        assert_eq!(
            pat.segments[5].0.length,
            Some(LengthRange {
                min: None,
                max: None
            })
        );
    }

    #[test]
    fn parses_boolean_and_comparison_precedence() {
        // OR < XOR < AND < NOT < comparison
        let expr = parse_where_expr("a OR b XOR c AND NOT d = 1");
        let expected = Expr::Binary {
            left: Box::new(Expr::Variable("a".to_owned())),
            op: BinaryOp::Or,
            right: Box::new(Expr::Binary {
                left: Box::new(Expr::Variable("b".to_owned())),
                op: BinaryOp::Xor,
                right: Box::new(Expr::Binary {
                    left: Box::new(Expr::Variable("c".to_owned())),
                    op: BinaryOp::And,
                    right: Box::new(Expr::Unary {
                        op: UnaryOp::Not,
                        expr: Box::new(Expr::Binary {
                            left: Box::new(Expr::Variable("d".to_owned())),
                            op: BinaryOp::Eq,
                            right: Box::new(Expr::Literal(PropertyValue::Int(1))),
                        }),
                    }),
                }),
            }),
        };
        assert_eq!(expr, expected);
    }

    #[test]
    fn parses_arithmetic_unary_and_postfix_precedence() {
        // 1 + 2 * -a.x % 3  ==>  1 + ((2 * (-(a.x))) % 3)
        let expr = parse_where_expr("1 + 2 * -a.x % 3 <> 0");
        let expected = Expr::Binary {
            left: Box::new(Expr::Binary {
                left: Box::new(Expr::Literal(PropertyValue::Int(1))),
                op: BinaryOp::Add,
                right: Box::new(Expr::Binary {
                    left: Box::new(Expr::Binary {
                        left: Box::new(Expr::Literal(PropertyValue::Int(2))),
                        op: BinaryOp::Mul,
                        right: Box::new(Expr::Unary {
                            op: UnaryOp::Neg,
                            expr: Box::new(Expr::Property {
                                expr: Box::new(Expr::Variable("a".to_owned())),
                                key: "x".to_owned(),
                            }),
                        }),
                    }),
                    op: BinaryOp::Mod,
                    right: Box::new(Expr::Literal(PropertyValue::Int(3))),
                }),
            }),
            op: BinaryOp::NotEq,
            right: Box::new(Expr::Literal(PropertyValue::Int(0))),
        };
        assert_eq!(expr, expected);

        // Parentheses override precedence and `!=` produces BinaryOp::NotEq.
        let parens = parse_where_expr("(1 + 2) * 3 != 10");
        let expected_parens = Expr::Binary {
            left: Box::new(Expr::Binary {
                left: Box::new(Expr::Binary {
                    left: Box::new(Expr::Literal(PropertyValue::Int(1))),
                    op: BinaryOp::Add,
                    right: Box::new(Expr::Literal(PropertyValue::Int(2))),
                }),
                op: BinaryOp::Mul,
                right: Box::new(Expr::Literal(PropertyValue::Int(3))),
            }),
            op: BinaryOp::NotEq,
            right: Box::new(Expr::Literal(PropertyValue::Int(10))),
        };
        assert_eq!(parens, expected_parens);
    }

    #[test]
    fn parses_null_string_list_and_label_predicates() {
        let expr = parse_where_expr(
            "a.bio IS NULL AND a.name IS NOT NULL AND a.city IN ['Istanbul', 'Ankara'] \
             AND a.name STARTS WITH 'Al' AND a.name ENDS WITH 'ce' AND a.name CONTAINS 'li' \
             AND a:Person:Admin",
        );
        // Verify structure by flattening top-level AND chain.
        let mut parts = Vec::new();
        fn collect_and(e: &Expr, out: &mut Vec<Expr>) {
            if let Expr::Binary {
                left,
                op: BinaryOp::And,
                right,
            } = e
            {
                collect_and(left, out);
                collect_and(right, out);
            } else {
                out.push(e.clone());
            }
        }
        collect_and(&expr, &mut parts);
        assert_eq!(parts.len(), 8);
        assert_eq!(
            parts[0],
            Expr::IsNull {
                expr: Box::new(Expr::Property {
                    expr: Box::new(Expr::Variable("a".to_owned())),
                    key: "bio".to_owned(),
                }),
                negated: false,
            }
        );
        assert_eq!(
            parts[1],
            Expr::IsNull {
                expr: Box::new(Expr::Property {
                    expr: Box::new(Expr::Variable("a".to_owned())),
                    key: "name".to_owned(),
                }),
                negated: true,
            }
        );
        assert!(matches!(
            parts[2],
            Expr::Binary {
                op: BinaryOp::In,
                ..
            }
        ));
        assert!(matches!(
            parts[3],
            Expr::Binary {
                op: BinaryOp::StartsWith,
                ..
            }
        ));
        assert!(matches!(
            parts[4],
            Expr::Binary {
                op: BinaryOp::EndsWith,
                ..
            }
        ));
        assert!(matches!(
            parts[5],
            Expr::Binary {
                op: BinaryOp::Contains,
                ..
            }
        ));
        assert_eq!(
            parts[6],
            Expr::HasLabel {
                expr: Box::new(Expr::Variable("a".to_owned())),
                label: "Person".to_owned(),
            }
        );
        assert_eq!(
            parts[7],
            Expr::HasLabel {
                expr: Box::new(Expr::Variable("a".to_owned())),
                label: "Admin".to_owned(),
            }
        );
    }

    #[test]
    fn parses_functions_count_star_distinct_order_skip_limit() {
        let query = parse_ok(
            "MATCH (a:Person)-[r:KNOWS]->(b:Person) \
             RETURN DISTINCT a.city AS city, COUNT(*) AS total, count(DISTINCT b.name) AS uniq, \
             id(a), labels(a), type(r), toLower(a.name), size(a.tags) \
             ORDER BY total DESC, city ASC, a.age \
             SKIP 5 LIMIT 10",
        );
        assert_eq!(query.clauses.len(), 2);
        let Clause::Return(ret) = &query.clauses[1] else {
            panic!("expected RETURN clause");
        };
        assert!(ret.distinct);
        assert_eq!(ret.items.len(), 8);
        assert_eq!(ret.items[0].alias.as_deref(), Some("city"));
        assert_eq!(ret.items[1].expr, Expr::CountStar);
        assert_eq!(ret.items[1].alias.as_deref(), Some("total"));
        assert_eq!(
            ret.items[2].expr,
            Expr::FunctionCall {
                name: "count".to_owned(),
                distinct: true,
                args: vec![Expr::Property {
                    expr: Box::new(Expr::Variable("b".to_owned())),
                    key: "name".to_owned(),
                }],
            }
        );
        assert_eq!(
            ret.items[3].expr,
            Expr::FunctionCall {
                name: "id".to_owned(),
                distinct: false,
                args: vec![Expr::Variable("a".to_owned())],
            }
        );
        assert_eq!(ret.order_by.len(), 3);
        assert_eq!(ret.order_by[0].direction, SortDirection::Desc);
        assert_eq!(ret.order_by[1].direction, SortDirection::Asc);
        assert_eq!(ret.order_by[2].direction, SortDirection::Asc);
        assert_eq!(ret.skip, Some(5));
        assert_eq!(ret.limit, Some(10));
    }

    #[test]
    fn parses_multi_clause_mutations_set_create_delete_detach() {
        let q1 = parse_ok(
            "MATCH (a:Person {name: 'Alice'}) \
             WHERE a.age >= 20 \
             SET a.age = a.age + 1, a.temp = null, a:VIP:Verified \
             RETURN a.age AS new_age",
        );
        assert_eq!(q1.clauses.len(), 3);
        assert_eq!(
            q1.clauses[1],
            Clause::Set(vec![
                SetItem::Property {
                    variable: "a".to_owned(),
                    property: "age".to_owned(),
                    value: Expr::Binary {
                        left: Box::new(Expr::Property {
                            expr: Box::new(Expr::Variable("a".to_owned())),
                            key: "age".to_owned(),
                        }),
                        op: BinaryOp::Add,
                        right: Box::new(Expr::Literal(PropertyValue::Int(1))),
                    },
                },
                SetItem::Property {
                    variable: "a".to_owned(),
                    property: "temp".to_owned(),
                    value: Expr::Literal(PropertyValue::Null),
                },
                SetItem::AddLabel {
                    variable: "a".to_owned(),
                    label: "VIP".to_owned(),
                },
                SetItem::AddLabel {
                    variable: "a".to_owned(),
                    label: "Verified".to_owned(),
                },
            ])
        );

        let q2 = parse_ok(
            "MATCH (a:Person {name: 'Alice'}), (b:Person {name: 'Bob'}) \
             CREATE (a)-[:KNOWS {since: 2024}]->(b)",
        );
        assert_eq!(q2.clauses.len(), 2);
        assert!(matches!(q2.clauses[0], Clause::Match { .. }));
        assert!(matches!(q2.clauses[1], Clause::Create(_)));

        let q3 = parse_ok("MATCH (a)-[r:KNOWS]->(b) DELETE r, b");
        assert_eq!(
            q3.clauses[1],
            Clause::Delete {
                detach: false,
                exprs: vec![
                    Expr::Variable("r".to_owned()),
                    Expr::Variable("b".to_owned()),
                ],
            }
        );

        let q4 = parse_ok("MATCH (a:Person) WHERE a.inactive = true DETACH DELETE a");
        assert_eq!(
            q4.clauses[1],
            Clause::Delete {
                detach: true,
                exprs: vec![Expr::Variable("a".to_owned())],
            }
        );
    }

    #[test]
    fn parses_case_insensitive_queries_and_contextual_keyword_names() {
        let query = parse_ok(
            "mAtCh (o:Order {limit: 10, in: 'TR'})-[:IN]->(c:`Country Name`) \
             wHeRe o.limit > 5 aNd nOt o.order iS nUlL \
             rEtUrN o.order aS order, c.`Country Name` \
             oRdEr bY o.limit dEsC sKiP 0 lImIt 1;",
        );
        assert_eq!(query.clauses.len(), 2);
        let Clause::Match {
            patterns,
            where_clause,
        } = &query.clauses[0]
        else {
            panic!("expected MATCH clause");
        };
        assert_eq!(patterns[0].start.labels, vec!["Order"]);
        assert_eq!(patterns[0].start.properties[0].0, "limit");
        assert_eq!(patterns[0].start.properties[1].0, "in");
        assert_eq!(patterns[0].segments[0].0.rel_types, vec!["IN"]);
        assert_eq!(patterns[0].segments[0].1.labels, vec!["Country Name"]);
        assert!(where_clause.is_some());

        let Clause::Return(ret) = &query.clauses[1] else {
            panic!("expected RETURN clause");
        };
        assert_eq!(ret.items[0].alias.as_deref(), Some("order"));
        assert_eq!(ret.skip, Some(0));
        assert_eq!(ret.limit, Some(1));
    }

    #[test]
    fn parses_nested_property_empty_list_and_zero_arg_function() {
        let expr = parse_where_expr("a.meta.score >= -0.5 AND [] = [] AND rand() > 0");
        assert!(matches!(
            expr,
            Expr::Binary {
                op: BinaryOp::And,
                ..
            }
        ));
    }

    #[test]
    fn reports_accurate_syntax_error_coordinates() {
        // Empty query
        let (line, col, msg) = parse_err("   \n  ");
        assert_eq!((line, col), (2, 3));
        assert!(msg.contains("empty query"));

        // Standalone WHERE
        let (line, col, msg) = parse_err("WHERE a.x = 1");
        assert_eq!((line, col), (1, 1));
        assert!(msg.contains("MATCH"));

        // Clause after RETURN
        let (line, col, msg) = parse_err("MATCH (a)\nRETURN a\nMATCH (b)");
        assert_eq!((line, col), (3, 1));
        assert!(msg.contains("unexpected token"));

        // Double semicolon
        let (line, col, msg) = parse_err("MATCH (a) RETURN a;;");
        assert_eq!((line, col), (1, 20));
        assert!(msg.contains("unexpected token"));

        // Single-dash arrow `(a)->(b)` is invalid in Cypher
        let (line, col, msg) = parse_err("MATCH (a)->(b) RETURN a");
        assert_eq!((line, col), (1, 10));
        assert!(msg.contains("expected"));

        // Variable-length range with min > max
        let (line, col, msg) = parse_err("MATCH (a)-[:KNOWS*4..2]->(b) RETURN a");
        assert_eq!((line, col), (1, 19));
        assert!(msg.contains("cannot exceed max"));

        // STARTS without WITH
        let (line, col, msg) = parse_err("MATCH (a)\nWHERE a.name STARTS 'A'\nRETURN a");
        assert_eq!((line, col), (2, 21));
        assert!(msg.contains("WITH"));

        // IS without NULL
        let (line, col, msg) = parse_err("MATCH (a) WHERE a.x IS 1 RETURN a");
        assert_eq!((line, col), (1, 24));
        assert!(msg.contains("NULL"));

        // DETACH without DELETE
        let (line, col, msg) = parse_err("MATCH (a)\nDETACH a");
        assert_eq!((line, col), (2, 8));
        assert!(msg.contains("DELETE"));

        // ORDER without BY
        let (line, col, msg) = parse_err("MATCH (a) RETURN a ORDER a.x");
        assert_eq!((line, col), (1, 26));
        assert!(msg.contains("BY"));

        // Negative LIMIT
        let (line, col, msg) = parse_err("MATCH (a) RETURN a LIMIT -5");
        assert_eq!((line, col), (1, 26));
        assert!(msg.contains("non-negative integer"));

        // Non-COUNT(*) wildcard
        let (line, col, msg) = parse_err("MATCH (a) RETURN sum(*)");
        assert_eq!((line, col), (1, 22));
        assert!(msg.contains("COUNT(*)"));

        // DISTINCT with no arguments
        let (line, col, msg) = parse_err("MATCH (a) RETURN count(DISTINCT)");
        assert_eq!((line, col), (1, 32));
        assert!(msg.contains("DISTINCT"));

        // Invalid SET target
        let (line, col, msg) = parse_err("MATCH (a) SET a = 5");
        assert_eq!((line, col), (1, 17));
        assert!(msg.contains("expected '.' or ':'"));

        // Excessive expression nesting depth guard (parentheses & unary chains)
        let deep_parens = format!(
            "MATCH (a) WHERE {}a{} RETURN a",
            "(".repeat(80),
            ")".repeat(80)
        );
        let (_line, _col, msg) = parse_err(&deep_parens);
        assert!(msg.contains("maximum depth"));

        let deep_not = format!("MATCH (a) WHERE {}a RETURN a", "NOT ".repeat(80));
        let (_line, _col, msg) = parse_err(&deep_not);
        assert!(msg.contains("maximum depth"));

        // Invalid relationship patterns & unclosed delimiters
        let (line, col, _msg) = parse_err("MATCH (a)<-(b) RETURN a");
        assert_eq!((line, col), (1, 12));

        let (line, col, _msg) = parse_err("MATCH (a)-[:KNOWS](b) RETURN a");
        assert_eq!((line, col), (1, 19));

        let (line, col, _msg) = parse_err("MATCH (a)-[:KNOWS*-1..3]->(b) RETURN a");
        assert_eq!((line, col), (1, 19));

        let (line, col, _msg) = parse_err("MATCH (a)-[:KNOWS*1..-3]->(b) RETURN a");
        assert_eq!((line, col), (1, 22));

        let (line, col, _msg) = parse_err("MATCH (a:Person {name: 'Alice' RETURN a");
        assert_eq!((line, col), (1, 32));
    }

    #[test]
    fn parses_left_associativity_double_unary_and_anonymous_patterns() {
        // Left-associative subtraction: 10 - 3 - 2 == (10 - 3) - 2
        let sub = parse_where_expr("10 - 3 - 2 = 5");
        let expected_sub = Expr::Binary {
            left: Box::new(Expr::Binary {
                left: Box::new(Expr::Binary {
                    left: Box::new(Expr::Literal(PropertyValue::Int(10))),
                    op: BinaryOp::Sub,
                    right: Box::new(Expr::Literal(PropertyValue::Int(3))),
                }),
                op: BinaryOp::Sub,
                right: Box::new(Expr::Literal(PropertyValue::Int(2))),
            }),
            op: BinaryOp::Eq,
            right: Box::new(Expr::Literal(PropertyValue::Int(5))),
        };
        assert_eq!(sub, expected_sub);

        // Double NOT and double negation
        let dbl = parse_where_expr("NOT NOT a.ok AND --a.x > 0");
        assert!(matches!(
            dbl,
            Expr::Binary {
                left: _,
                op: BinaryOp::And,
                right: _,
            }
        ));

        // Anonymous nodes, empty property map, empty bracket rel, comma-separated CREATE
        let q = parse_ok(
            "CREATE (), (:Person {}), ({k: 1}) \
             MATCH ()-[]->(:Person) WHERE true RETURN 1",
        );
        assert_eq!(q.clauses.len(), 3);
        let Clause::Create(pats) = &q.clauses[0] else {
            panic!("expected CREATE");
        };
        assert_eq!(pats.len(), 3);
        assert_eq!(pats[0].start.variable, None);
        assert!(pats[0].start.labels.is_empty());
        assert!(pats[0].start.properties.is_empty());
        assert_eq!(pats[1].start.labels, vec!["Person"]);
        assert_eq!(pats[2].start.properties.len(), 1);
    }
}
