//! Recursive-descent parser turning a Cypher token stream into an AST [`Query`].

use crate::ast::{
    BinaryOp, Clause, Expr, IndexKind, LengthRange, ListPredicateKind, MapProjectionItem,
    NodePattern, OrderByItem, Pattern, Query, RelPattern, RemoveItem, ReturnClause, ReturnItem,
    SetItem, ShortestPathMode, ShowKind, SortDirection, UnaryOp, UnionBranch, WithClause,
    YieldItem,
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
        let mut explain = false;
        let mut profile = false;
        if self.eat(&TokenKind::Explain) {
            explain = true;
            if self.check(&TokenKind::Profile) {
                let span = self.current_span();
                return Err(GraphError::Parse {
                    line: span.line,
                    column: span.column,
                    message: "cannot combine EXPLAIN and PROFILE".to_owned(),
                });
            }
            if self.check(&TokenKind::Explain) {
                let span = self.current_span();
                return Err(GraphError::Parse {
                    line: span.line,
                    column: span.column,
                    message: "duplicate EXPLAIN modifier".to_owned(),
                });
            }
        } else if self.eat(&TokenKind::Profile) {
            profile = true;
            if self.check(&TokenKind::Explain) {
                let span = self.current_span();
                return Err(GraphError::Parse {
                    line: span.line,
                    column: span.column,
                    message: "cannot combine EXPLAIN and PROFILE".to_owned(),
                });
            }
            if self.check(&TokenKind::Profile) {
                let span = self.current_span();
                return Err(GraphError::Parse {
                    line: span.line,
                    column: span.column,
                    message: "duplicate PROFILE modifier".to_owned(),
                });
            }
        }

        let query = self.parse_query_body(explain, profile, None)?;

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

        Ok(query)
    }

    fn parse_query_body(
        &mut self,
        explain: bool,
        profile: bool,
        block_context: Option<&str>,
    ) -> Result<Query> {
        let first_clauses = self.parse_branch_clauses(false, block_context)?;

        let mut union_branches: Vec<(bool, Vec<Clause>)> = Vec::new();
        while self.eat(&TokenKind::Union) {
            let all = self.eat(&TokenKind::All);
            let branch_clauses = self.parse_branch_clauses(true, block_context)?;
            union_branches.push((all, branch_clauses));
        }

        let mut tail: Option<Box<UnionBranch>> = None;
        for (all, branch_clauses) in union_branches.into_iter().rev() {
            tail = Some(Box::new(UnionBranch {
                all,
                query: Query {
                    explain: false,
                    profile: false,
                    clauses: branch_clauses,
                    union: tail,
                },
            }));
        }

        Ok(Query {
            explain,
            profile,
            clauses: first_clauses,
            union: tail,
        })
    }

    fn parse_branch_clauses(
        &mut self,
        after_union: bool,
        block_context: Option<&str>,
    ) -> Result<Vec<Clause>> {
        let stop_on_rbrace = block_context.is_some();
        let mut clauses = Vec::new();
        while !self.is_eof()
            && !self.check(&TokenKind::Semicolon)
            && !self.check(&TokenKind::Union)
            && !(stop_on_rbrace && self.check(&TokenKind::RBrace))
        {
            let clause_span = self.current_span();
            let clause = self.parse_clause()?;
            if let Some(ctx) = block_context {
                if matches!(
                    clause,
                    Clause::BeginTransaction
                        | Clause::CommitTransaction
                        | Clause::RollbackTransaction
                ) {
                    return Err(GraphError::Parse {
                        line: clause_span.line,
                        column: clause_span.column,
                        message: format!(
                            "transaction control clauses are not allowed inside {ctx} subqueries"
                        ),
                    });
                }
            }
            let is_return = matches!(clause, Clause::Return(_));
            clauses.push(clause);
            if is_return {
                break;
            }
        }

        if clauses.is_empty() {
            let span = self.current_span();
            let message = if after_union {
                "expected query after UNION".to_owned()
            } else if let Some(ctx) = block_context {
                format!("empty {ctx} subquery")
            } else {
                "empty query".to_owned()
            };
            return Err(GraphError::Parse {
                line: span.line,
                column: span.column,
                message,
            });
        }

        Ok(clauses)
    }

    fn parse_clause(&mut self) -> Result<Clause> {
        match self.current_kind() {
            TokenKind::Create => match self.peek_kind(1) {
                TokenKind::Index | TokenKind::Range => self.parse_create_index_clause(),
                TokenKind::Constraint => self.parse_create_constraint_clause(),
                _ => self.parse_create_clause(),
            },
            TokenKind::Drop => self.parse_drop_clause(),
            TokenKind::Match => self.parse_match_clause(false),
            TokenKind::Optional => self.parse_match_clause(true),
            TokenKind::With => self.parse_with_clause(),
            TokenKind::Unwind => self.parse_unwind_clause(),
            TokenKind::Merge => self.parse_merge_clause(),
            TokenKind::Set => self.parse_set_clause(),
            TokenKind::Remove => self.parse_remove_clause(),
            TokenKind::Delete | TokenKind::Detach => self.parse_delete_clause(),
            TokenKind::Foreach => self.parse_foreach_clause(),
            TokenKind::Call => self.parse_call_clause(),
            TokenKind::Show => self.parse_show_clause(),
            TokenKind::Terminate => self.parse_terminate_clause(),
            TokenKind::Begin => self.parse_transaction_clause(Clause::BeginTransaction),
            TokenKind::Commit => self.parse_transaction_clause(Clause::CommitTransaction),
            TokenKind::Rollback => self.parse_transaction_clause(Clause::RollbackTransaction),
            TokenKind::Return => self.parse_return_clause(),
            _ => self.unexpected_clause_err(),
        }
    }

    fn parse_transaction_clause(&mut self, clause: Clause) -> Result<Clause> {
        self.advance();
        let _ = self.eat(&TokenKind::Transaction);
        Ok(clause)
    }

    fn unexpected_clause_err(&self) -> Result<Clause> {
        let span = self.current_span();
        let message = match self.current_kind() {
            TokenKind::Where => {
                "WHERE clause must immediately follow MATCH, OPTIONAL MATCH, WITH, or CALL ... YIELD"
                    .to_owned()
            }
            TokenKind::On => "ON CREATE/MATCH SET must immediately follow MERGE".to_owned(),
            TokenKind::Explain | TokenKind::Profile => {
                let found = self.current_kind().clone();
                format!("{found} is only allowed at the beginning of a top-level query")
            }
            other => {
                let found = other.clone();
                format!(
                    "expected clause (CREATE, CREATE [RANGE] INDEX, DROP [RANGE] INDEX, \
                     CREATE CONSTRAINT, DROP CONSTRAINT, MATCH, OPTIONAL MATCH, WITH, UNWIND, \
                     MERGE, SET, REMOVE, DELETE, DETACH DELETE, FOREACH, CALL, SHOW, BEGIN, \
                     COMMIT, ROLLBACK, or RETURN), found {found}"
                )
            }
        };
        Err(GraphError::Parse {
            line: span.line,
            column: span.column,
            message,
        })
    }

    fn parse_create_clause(&mut self) -> Result<Clause> {
        self.expect(&TokenKind::Create)?;
        let start_span = self.current_span();
        let patterns = self.parse_pattern_list()?;
        if let Some(mode) = patterns.iter().find_map(|p| p.shortest_path) {
            let fn_name = shortest_path_fn_name(mode);
            return Err(GraphError::Parse {
                line: start_span.line,
                column: start_span.column,
                message: format!("{fn_name} is not allowed in CREATE clauses"),
            });
        }
        if patterns.iter().any(pattern_has_label_disjunction) {
            return Err(GraphError::Parse {
                line: start_span.line,
                column: start_span.column,
                message: "label disjunctions (':A|B') are not allowed in CREATE clauses".to_owned(),
            });
        }
        Ok(Clause::Create(patterns))
    }

    fn parse_foreach_clause(&mut self) -> Result<Clause> {
        self.expect(&TokenKind::Foreach)?;
        if self.expr_depth >= MAX_EXPR_DEPTH {
            let span = self.current_span();
            return Err(GraphError::Parse {
                line: span.line,
                column: span.column,
                message: "expression nesting exceeds maximum depth".to_owned(),
            });
        }
        self.expr_depth += 1;
        let result = self.parse_foreach_body();
        self.expr_depth -= 1;
        result
    }

    fn parse_foreach_body(&mut self) -> Result<Clause> {
        self.expect(&TokenKind::LParen)?;
        let variable = self.parse_variable("in FOREACH clause")?;
        self.expect(&TokenKind::In)?;
        let list = self.parse_expr()?;
        self.expect(&TokenKind::Pipe)?;

        let mut mutations = Vec::new();
        while !self.check(&TokenKind::RParen) && !self.is_eof() {
            let clause = match self.current_kind() {
                TokenKind::Create => {
                    if matches!(
                        self.peek_kind(1),
                        TokenKind::Index | TokenKind::Range | TokenKind::Constraint
                    ) {
                        let span = self.current_span();
                        let what = match self.peek_kind(1) {
                            TokenKind::Constraint => "CREATE CONSTRAINT",
                            TokenKind::Range => "CREATE RANGE INDEX",
                            _ => "CREATE INDEX",
                        };
                        return Err(GraphError::Parse {
                            line: span.line,
                            column: span.column,
                            message: format!("{what} is not allowed inside FOREACH"),
                        });
                    }
                    self.parse_create_clause()?
                }
                TokenKind::Merge => self.parse_merge_clause()?,
                TokenKind::Set => self.parse_set_clause()?,
                TokenKind::Remove => self.parse_remove_clause()?,
                TokenKind::Delete | TokenKind::Detach => self.parse_delete_clause()?,
                TokenKind::Foreach => self.parse_foreach_clause()?,
                other => {
                    let span = self.current_span();
                    let found = other.clone();
                    return Err(GraphError::Parse {
                        line: span.line,
                        column: span.column,
                        message: format!(
                            "only updating clauses (CREATE, MERGE, SET, REMOVE, DELETE, \
                             DETACH DELETE, FOREACH) are allowed inside FOREACH, found {found}"
                        ),
                    });
                }
            };
            mutations.push(clause);
        }

        if mutations.is_empty() {
            let span = self.current_span();
            return Err(GraphError::Parse {
                line: span.line,
                column: span.column,
                message: "FOREACH requires at least one updating clause after '|'".to_owned(),
            });
        }

        self.expect(&TokenKind::RParen)?;
        Ok(Clause::Foreach {
            variable,
            list,
            mutations,
        })
    }

    fn parse_call_clause(&mut self) -> Result<Clause> {
        self.expect(&TokenKind::Call)?;
        if self.expr_depth >= MAX_EXPR_DEPTH {
            let span = self.current_span();
            return Err(GraphError::Parse {
                line: span.line,
                column: span.column,
                message: "expression nesting exceeds maximum depth".to_owned(),
            });
        }
        self.expr_depth += 1;
        let result = if self.check(&TokenKind::LBrace) {
            self.parse_call_subquery_body()
        } else {
            self.parse_call_procedure_body()
        };
        self.expr_depth -= 1;
        result
    }

    fn parse_call_subquery_body(&mut self) -> Result<Clause> {
        self.expect(&TokenKind::LBrace)?;
        let subquery = self.parse_query_body(false, false, Some("CALL"))?;
        self.expect(&TokenKind::RBrace)?;
        Ok(Clause::CallSubquery(Box::new(subquery)))
    }

    fn parse_call_procedure_body(&mut self) -> Result<Clause> {
        let mut name = self.parse_symbolic_name("procedure name or '{' after CALL")?;
        while self.eat(&TokenKind::Dot) {
            let segment = self.parse_symbolic_name("procedure name segment after '.'")?;
            name.push('.');
            name.push_str(&segment);
        }

        self.expect(&TokenKind::LParen)?;
        let mut args = Vec::new();
        if !self.check(&TokenKind::RParen) {
            loop {
                args.push(self.parse_expr()?);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }
        self.expect(&TokenKind::RParen)?;

        let (yield_items, yield_all, where_clause) = self.parse_optional_yield_tail()?;

        Ok(Clause::CallProcedure {
            name,
            args,
            yield_items,
            yield_all,
            where_clause,
        })
    }

    fn parse_optional_yield_tail(&mut self) -> Result<(Vec<YieldItem>, bool, Option<Expr>)> {
        let mut yield_items = Vec::new();
        let mut yield_all = false;
        let mut where_clause = None;

        if self.eat(&TokenKind::Yield) {
            if self.eat(&TokenKind::Star) {
                yield_all = true;
                if self.check(&TokenKind::Comma) {
                    let span = self.current_span();
                    return Err(GraphError::Parse {
                        line: span.line,
                        column: span.column,
                        message: "cannot combine 'YIELD *' with explicit YIELD items".to_owned(),
                    });
                }
            } else {
                loop {
                    if matches!(self.current_kind(), TokenKind::Where | TokenKind::Return) {
                        let span = self.current_span();
                        let found = self.current_kind().clone();
                        return Err(GraphError::Parse {
                            line: span.line,
                            column: span.column,
                            message: format!(
                                "expected column name or '*' in YIELD clause, found {found}"
                            ),
                        });
                    }
                    let col_name = self.parse_symbolic_name("column name in YIELD clause")?;
                    let alias = if self.eat(&TokenKind::As) {
                        Some(self.parse_symbolic_name("alias after AS in YIELD clause")?)
                    } else {
                        None
                    };
                    yield_items.push(YieldItem {
                        name: col_name,
                        alias,
                    });
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
            }

            if self.eat(&TokenKind::Where) {
                where_clause = Some(self.parse_expr()?);
            }
        }

        Ok((yield_items, yield_all, where_clause))
    }

    fn parse_show_clause(&mut self) -> Result<Clause> {
        self.expect(&TokenKind::Show)?;
        match self.current_kind() {
            TokenKind::Indexes => {
                self.advance();
                Ok(Clause::Show(ShowKind::Indexes))
            }
            TokenKind::Constraints => {
                self.advance();
                Ok(Clause::Show(ShowKind::Constraints))
            }
            TokenKind::Labels => {
                self.advance();
                Ok(Clause::Show(ShowKind::Labels))
            }
            TokenKind::Relationship => {
                self.advance();
                self.expect(&TokenKind::Types)?;
                Ok(Clause::Show(ShowKind::RelationshipTypes))
            }
            TokenKind::Transactions | TokenKind::Transaction => {
                self.advance();
                let mut ids = Vec::new();
                if !self.at_tx_clause_tail() {
                    loop {
                        ids.push(self.parse_expr()?);
                        if !self.eat(&TokenKind::Comma) {
                            break;
                        }
                    }
                }
                let (yield_items, yield_all, where_clause) = self.parse_optional_yield_tail()?;
                Ok(Clause::ShowTransactions {
                    ids,
                    yield_items,
                    yield_all,
                    where_clause,
                })
            }
            other => {
                let span = self.current_span();
                let found = other.clone();
                Err(GraphError::Parse {
                    line: span.line,
                    column: span.column,
                    message: format!(
                        "expected INDEXES, CONSTRAINTS, LABELS, RELATIONSHIP TYPES, or TRANSACTIONS after SHOW, found {found}"
                    ),
                })
            }
        }
    }

    fn parse_terminate_clause(&mut self) -> Result<Clause> {
        self.expect(&TokenKind::Terminate)?;
        match self.current_kind() {
            TokenKind::Transactions | TokenKind::Transaction => {
                self.advance();
            }
            other => {
                let span = self.current_span();
                let found = other.clone();
                return Err(GraphError::Parse {
                    line: span.line,
                    column: span.column,
                    message: format!("expected TRANSACTIONS after TERMINATE, found {found}"),
                });
            }
        }
        let mut ids = Vec::new();
        loop {
            ids.push(self.parse_expr()?);
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        let (yield_items, yield_all, where_clause) = self.parse_optional_yield_tail()?;
        Ok(Clause::TerminateTransactions {
            ids,
            yield_items,
            yield_all,
            where_clause,
        })
    }

    fn at_tx_clause_tail(&self) -> bool {
        matches!(
            self.current_kind(),
            TokenKind::Yield
                | TokenKind::Return
                | TokenKind::With
                | TokenKind::Semicolon
                | TokenKind::Union
                | TokenKind::RBrace
                | TokenKind::Eof
                | TokenKind::Match
                | TokenKind::Optional
                | TokenKind::Create
                | TokenKind::Drop
                | TokenKind::Show
                | TokenKind::Terminate
                | TokenKind::Call
                | TokenKind::Unwind
                | TokenKind::Merge
                | TokenKind::Set
                | TokenKind::Remove
                | TokenKind::Delete
                | TokenKind::Detach
                | TokenKind::Foreach
                | TokenKind::Begin
                | TokenKind::Commit
                | TokenKind::Rollback
        )
    }

    fn parse_create_index_clause(&mut self) -> Result<Clause> {
        self.expect(&TokenKind::Create)?;
        let kind = if self.eat(&TokenKind::Range) {
            IndexKind::Range
        } else {
            IndexKind::Exact
        };
        self.expect(&TokenKind::Index)?;

        // Optional index name before `IF NOT EXISTS` or `FOR`.
        let name = self.take_optional_schema_name(false);

        let if_not_exists = if self.eat(&TokenKind::If) {
            self.expect(&TokenKind::Not)?;
            self.expect(&TokenKind::Exists)?;
            true
        } else {
            false
        };

        let ctx = match kind {
            IndexKind::Exact => "CREATE INDEX",
            IndexKind::Range => "CREATE RANGE INDEX",
        };
        let (label, property) = self.parse_index_target(ctx)?;
        Ok(Clause::CreateIndex {
            kind,
            name,
            label,
            property,
            if_not_exists,
        })
    }

    fn parse_create_constraint_clause(&mut self) -> Result<Clause> {
        self.expect(&TokenKind::Create)?;
        self.expect(&TokenKind::Constraint)?;

        // Optional constraint name before `IF NOT EXISTS` or `FOR`.
        let _ = self.take_optional_schema_name(false);

        let if_not_exists = if self.eat(&TokenKind::If) {
            self.expect(&TokenKind::Not)?;
            self.expect(&TokenKind::Exists)?;
            true
        } else {
            false
        };

        let (label, property) = self.parse_constraint_target("CREATE CONSTRAINT", false)?;
        Ok(Clause::CreateConstraint {
            label,
            property,
            if_not_exists,
        })
    }

    fn parse_drop_clause(&mut self) -> Result<Clause> {
        self.expect(&TokenKind::Drop)?;
        match self.current_kind() {
            TokenKind::Index => self.parse_drop_index_body(IndexKind::Exact),
            TokenKind::Range => {
                self.advance();
                self.parse_drop_index_body(IndexKind::Range)
            }
            TokenKind::Constraint => self.parse_drop_constraint_body(),
            other => {
                let span = self.current_span();
                let found = other.clone();
                Err(GraphError::Parse {
                    line: span.line,
                    column: span.column,
                    message: format!(
                        "expected INDEX, RANGE INDEX, or CONSTRAINT after DROP, found {found}"
                    ),
                })
            }
        }
    }

    fn parse_drop_index_body(&mut self, kind: IndexKind) -> Result<Clause> {
        self.expect(&TokenKind::Index)?;

        // Optional index name before `IF EXISTS` or `FOR` (or standalone `DROP INDEX name [IF EXISTS]`).
        let name = self.take_optional_schema_name(true);

        let if_exists = if self.eat(&TokenKind::If) {
            self.expect(&TokenKind::Exists)?;
            true
        } else {
            false
        };

        let ctx = match kind {
            IndexKind::Exact => "DROP INDEX",
            IndexKind::Range => "DROP RANGE INDEX",
        };
        if self.check(&TokenKind::For) {
            let (label, property) = self.parse_index_target(ctx)?;
            Ok(Clause::DropIndex {
                kind,
                label,
                property,
                if_exists,
            })
        } else if let Some(idx_name) = name {
            Ok(Clause::DropNamedIndex {
                name: idx_name,
                if_exists,
            })
        } else {
            let span = self.current_span();
            let found = self.current_kind().clone();
            Err(GraphError::Parse {
                line: span.line,
                column: span.column,
                message: format!("expected index name or FOR in {ctx}, found {found}"),
            })
        }
    }

    fn parse_drop_constraint_body(&mut self) -> Result<Clause> {
        self.expect(&TokenKind::Constraint)?;

        // Optional constraint name before `IF EXISTS` or `FOR`.
        let _ = self.take_optional_schema_name(false);

        let if_exists = if self.eat(&TokenKind::If) {
            self.expect(&TokenKind::Exists)?;
            true
        } else {
            false
        };

        let (label, property) = self.parse_constraint_target("DROP CONSTRAINT", true)?;
        Ok(Clause::DropConstraint {
            label,
            property,
            if_exists,
        })
    }

    fn take_optional_schema_name(&mut self, allow_standalone_drop: bool) -> Option<String> {
        let is_name_before_clause = match self.current_kind() {
            TokenKind::Ident(_) => true,
            kind if kind.is_keyword()
                && !matches!(
                    kind,
                    TokenKind::If | TokenKind::For | TokenKind::On | TokenKind::Require
                ) =>
            {
                matches!(self.peek_kind(1), TokenKind::If | TokenKind::For)
                    || (allow_standalone_drop
                        && matches!(
                            self.peek_kind(1),
                            TokenKind::Semicolon | TokenKind::Eof | TokenKind::RBrace
                        ))
            }
            _ => false,
        };
        if is_name_before_clause {
            self.parse_symbolic_name("schema object name").ok()
        } else {
            None
        }
    }

    fn parse_index_target(&mut self, context: &str) -> Result<(String, String)> {
        self.expect(&TokenKind::For)?;
        self.expect(&TokenKind::LParen)?;
        let for_var = self.parse_variable(&format!("in {context} FOR clause"))?;
        self.expect(&TokenKind::Colon)?;
        let label = self.parse_symbolic_name(&format!("label in {context}"))?;
        self.expect(&TokenKind::RParen)?;

        self.expect(&TokenKind::On)?;
        let property = self.parse_schema_property(&for_var, context, "ON", true)?;
        Ok((label, property))
    }

    fn parse_constraint_target(
        &mut self,
        context: &str,
        allow_on_shorthand: bool,
    ) -> Result<(String, String)> {
        self.expect(&TokenKind::For)?;
        self.expect(&TokenKind::LParen)?;
        let for_var = self.parse_variable(&format!("in {context} FOR clause"))?;
        self.expect(&TokenKind::Colon)?;
        let label = self.parse_symbolic_name(&format!("label in {context}"))?;
        self.expect(&TokenKind::RParen)?;

        if allow_on_shorthand {
            if self.eat(&TokenKind::Require) {
                let property = self.parse_schema_property(&for_var, context, "REQUIRE", false)?;
                self.expect(&TokenKind::Is)?;
                self.expect(&TokenKind::Unique)?;
                return Ok((label, property));
            }
            if self.eat(&TokenKind::On) {
                let property = self.parse_schema_property(&for_var, context, "ON", true)?;
                if self.eat(&TokenKind::Is) {
                    self.expect(&TokenKind::Unique)?;
                }
                return Ok((label, property));
            }
            let span = self.current_span();
            let found = self.current_kind().clone();
            return Err(GraphError::Parse {
                line: span.line,
                column: span.column,
                message: format!("expected REQUIRE or ON in {context}, found {found}"),
            });
        }

        self.expect(&TokenKind::Require)?;
        let property = self.parse_schema_property(&for_var, context, "REQUIRE", false)?;
        self.expect(&TokenKind::Is)?;
        self.expect(&TokenKind::Unique)?;
        Ok((label, property))
    }

    fn parse_schema_property(
        &mut self,
        for_var: &str,
        context: &str,
        clause_kw: &str,
        require_parens: bool,
    ) -> Result<String> {
        let has_parens = if require_parens {
            self.expect(&TokenKind::LParen)?;
            true
        } else {
            self.eat(&TokenKind::LParen)
        };

        let prop_var_span = self.current_span();
        let prop_var = self.parse_variable(&format!("in {context} {clause_kw} clause"))?;
        if prop_var != for_var {
            return Err(GraphError::Parse {
                line: prop_var_span.line,
                column: prop_var_span.column,
                message: format!(
                    "{context} {clause_kw} variable '{prop_var}' must match FOR variable '{for_var}'"
                ),
            });
        }
        self.expect(&TokenKind::Dot)?;
        let property = self.parse_symbolic_name(&format!("property name in {context}"))?;

        if has_parens {
            self.expect(&TokenKind::RParen)?;
        }

        Ok(property)
    }

    fn parse_match_clause(&mut self, optional: bool) -> Result<Clause> {
        if optional {
            self.expect(&TokenKind::Optional)?;
        }
        self.expect(&TokenKind::Match)?;
        let patterns = self.parse_pattern_list()?;
        let where_clause = if self.eat(&TokenKind::Where) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(Clause::Match {
            optional,
            patterns,
            where_clause,
        })
    }

    fn parse_with_clause(&mut self) -> Result<Clause> {
        self.expect(&TokenKind::With)?;
        let (distinct, items, order_by, skip, limit) = self.parse_projection_body()?;
        let where_clause = if self.eat(&TokenKind::Where) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(Clause::With(WithClause {
            distinct,
            items,
            order_by,
            skip,
            limit,
            where_clause,
        }))
    }

    fn parse_unwind_clause(&mut self) -> Result<Clause> {
        self.expect(&TokenKind::Unwind)?;
        let expr = self.parse_expr()?;
        self.expect(&TokenKind::As)?;
        let alias = self.parse_symbolic_name("alias after AS in UNWIND clause")?;
        Ok(Clause::Unwind { expr, alias })
    }

    fn parse_merge_clause(&mut self) -> Result<Clause> {
        self.expect(&TokenKind::Merge)?;
        let pat_span = self.current_span();
        let pattern = self.parse_pattern()?;
        if let Some(mode) = pattern.shortest_path {
            let fn_name = shortest_path_fn_name(mode);
            return Err(GraphError::Parse {
                line: pat_span.line,
                column: pat_span.column,
                message: format!("{fn_name} is not allowed in MERGE clauses"),
            });
        }
        if pattern_has_label_disjunction(&pattern) {
            return Err(GraphError::Parse {
                line: pat_span.line,
                column: pat_span.column,
                message: "label disjunctions (':A|B') are not allowed in MERGE clauses".to_owned(),
            });
        }

        let mut on_create = Vec::new();
        let mut on_match = Vec::new();
        while self.eat(&TokenKind::On) {
            if self.eat(&TokenKind::Create) {
                self.expect(&TokenKind::Set)?;
                on_create.extend(self.parse_set_items()?);
            } else if self.eat(&TokenKind::Match) {
                self.expect(&TokenKind::Set)?;
                on_match.extend(self.parse_set_items()?);
            } else {
                let span = self.current_span();
                let found = self.current_kind().clone();
                return Err(GraphError::Parse {
                    line: span.line,
                    column: span.column,
                    message: format!(
                        "expected CREATE or MATCH after ON in MERGE clause, found {found}"
                    ),
                });
            }
        }

        Ok(Clause::Merge {
            pattern,
            on_create,
            on_match,
        })
    }

    fn parse_set_clause(&mut self) -> Result<Clause> {
        self.expect(&TokenKind::Set)?;
        let items = self.parse_set_items()?;
        Ok(Clause::Set(items))
    }

    fn parse_set_items(&mut self) -> Result<Vec<SetItem>> {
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
            } else if self.eat(&TokenKind::PlusEq) {
                let value = self.parse_expr()?;
                items.push(SetItem::MergeProperties { variable, value });
            } else if self.eat(&TokenKind::Eq) {
                let value = self.parse_expr()?;
                items.push(SetItem::ReplaceProperties { variable, value });
            } else {
                let span = self.current_span();
                let found = self.current_kind().clone();
                return Err(GraphError::Parse {
                    line: span.line,
                    column: span.column,
                    message: format!(
                        "expected '.', ':', '=', or '+=' after variable '{variable}' in SET clause, \
                         found {found}"
                    ),
                });
            }

            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        Ok(items)
    }

    fn parse_remove_clause(&mut self) -> Result<Clause> {
        self.expect(&TokenKind::Remove)?;
        let mut items = Vec::new();
        loop {
            let variable = self.parse_variable("in REMOVE clause")?;
            if self.eat(&TokenKind::Dot) {
                let property = self.parse_symbolic_name("property name in REMOVE clause")?;
                items.push(RemoveItem::Property { variable, property });
            } else if self.check(&TokenKind::Colon) {
                while self.eat(&TokenKind::Colon) {
                    let label = self.parse_symbolic_name("label name in REMOVE clause")?;
                    items.push(RemoveItem::Label {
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
                        "expected '.' or ':' after variable '{variable}' in REMOVE clause, \
                         found {found}"
                    ),
                });
            }

            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        Ok(Clause::Remove(items))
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
        let (distinct, items, order_by, skip, limit) = self.parse_projection_body()?;
        Ok(Clause::Return(ReturnClause {
            distinct,
            items,
            order_by,
            skip,
            limit,
        }))
    }

    #[allow(clippy::type_complexity)]
    fn parse_projection_body(
        &mut self,
    ) -> Result<(
        bool,
        Vec<ReturnItem>,
        Vec<OrderByItem>,
        Option<Expr>,
        Option<Expr>,
    )> {
        let distinct = self.eat(&TokenKind::Distinct);

        let mut items = Vec::new();
        loop {
            if self.eat(&TokenKind::Star) {
                items.push(ReturnItem {
                    expr: Expr::Wildcard,
                    alias: None,
                });
            } else {
                let expr = self.parse_expr()?;
                let alias = if self.eat(&TokenKind::As) {
                    Some(self.parse_symbolic_name("alias after AS")?)
                } else {
                    None
                };
                items.push(ReturnItem { expr, alias });
            }
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }

        let mut order_by = Vec::new();
        if self.eat(&TokenKind::Order) {
            self.expect(&TokenKind::By)?;
            loop {
                let expr = self.parse_expr()?;
                let direction = if self.eat(&TokenKind::Asc) || self.eat(&TokenKind::Ascending) {
                    SortDirection::Asc
                } else if self.eat(&TokenKind::Desc) || self.eat(&TokenKind::Descending) {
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
            Some(self.parse_expr()?)
        } else {
            None
        };

        let limit = if self.eat(&TokenKind::Limit) {
            Some(self.parse_expr()?)
        } else {
            None
        };

        Ok((distinct, items, order_by, skip, limit))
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

        let shortest_mode = match self.current_kind() {
            TokenKind::ShortestPath => Some(ShortestPathMode::Single),
            TokenKind::AllShortestPaths => Some(ShortestPathMode::All),
            _ => None,
        };
        if let Some(mode) = shortest_mode {
            let sp_span = self.current_span();
            self.advance();
            self.expect(&TokenKind::LParen)?;
            let start = self.parse_node_pattern()?;
            let mut segments = Vec::new();
            while matches!(self.current_kind(), TokenKind::Minus | TokenKind::ArrowLeft) {
                let rel = self.parse_rel_pattern()?;
                let next_node = self.parse_node_pattern()?;
                segments.push((rel, next_node));
            }
            self.expect(&TokenKind::RParen)?;
            if segments.is_empty() {
                let fn_name = shortest_path_fn_name(mode);
                return Err(GraphError::Parse {
                    line: sp_span.line,
                    column: sp_span.column,
                    message: format!("{fn_name} requires at least one relationship in the pattern"),
                });
            }
            return Ok(Pattern {
                path_var,
                shortest_path: Some(mode),
                start,
                segments,
            });
        }

        let start = self.parse_node_pattern()?;
        let mut segments = Vec::new();
        while matches!(self.current_kind(), TokenKind::Minus | TokenKind::ArrowLeft) {
            let rel = self.parse_rel_pattern()?;
            let next_node = self.parse_node_pattern()?;
            segments.push((rel, next_node));
        }

        Ok(Pattern {
            path_var,
            shortest_path: None,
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
        let mut label_disjunctions = Vec::new();
        while self.eat(&TokenKind::Colon) {
            let first = self.parse_symbolic_name("node label")?;
            if self.check(&TokenKind::Pipe) {
                let mut alts = vec![first];
                while self.eat(&TokenKind::Pipe) {
                    self.eat(&TokenKind::Colon);
                    let next = self.parse_symbolic_name("node label after '|'")?;
                    if !alts.iter().any(|existing| existing == &next) {
                        alts.push(next);
                    }
                }
                if alts.len() == 1 {
                    if let Some(only) = alts.pop() {
                        labels.push(only);
                    }
                } else {
                    label_disjunctions.push(alts);
                }
            } else {
                labels.push(first);
            }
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
            label_disjunctions,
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
                    message: format!(
                        "expected '-' or '<-' to start relationship pattern, found {found}"
                    ),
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
                    message: format!(
                        "expected '-' or '->' to close relationship pattern, found {found}"
                    ),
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
    // 6. String/List/Null/Regex predicates (IS [NOT] NULL, IN, CONTAINS, STARTS WITH, ENDS WITH, =~)
    // 7. Additive (+, -)
    // 8. Multiplicative (*, /, %)
    // 9. Unary (-)
    // 10. Power (^, left-associative; allows unary `-` on RHS, so `-2^2 == -(2^2)`, `(-2)^2 == 4`,
    //     `2^-1 == 2^(-1)`, and `2^3^2 == (2^3)^2`)
    // 11. Postfix (.prop, [idx], [start..end], { ... }, :Label) & Primary (literals, $params,
    //     variables, lists, list comprehensions, maps, CASE, EXISTS/COUNT/COLLECT subqueries,
    //     list predicates, REDUCE, function calls, parens)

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
            } else if self.eat(&TokenKind::RegexMatch) {
                let right = self.parse_additive()?;
                expr = Expr::Binary {
                    left: Box::new(expr),
                    op: BinaryOp::RegexMatch,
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
        self.parse_power()
    }

    fn parse_power(&mut self) -> Result<Expr> {
        let mut expr = self.parse_postfix()?;
        while self.eat(&TokenKind::Caret) {
            let right = self.parse_power_rhs()?;
            expr = Expr::Binary {
                left: Box::new(expr),
                op: BinaryOp::Pow,
                right: Box::new(right),
            };
        }
        Ok(expr)
    }

    /// Parses the right-hand operand of `^`, allowing unary `-` (e.g. `2 ^ -1`)
    /// while keeping `^` strictly left-associative (`2 ^ 3 ^ 2 == (2 ^ 3) ^ 2`).
    fn parse_power_rhs(&mut self) -> Result<Expr> {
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
            let expr = self.parse_power_rhs();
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
            } else if self.eat(&TokenKind::LBracket) {
                if self.eat(&TokenKind::DotDot) {
                    // `xs[..end]` or `xs[..]`
                    let end = if self.check(&TokenKind::RBracket) {
                        None
                    } else {
                        Some(Box::new(self.parse_expr()?))
                    };
                    self.expect(&TokenKind::RBracket)?;
                    expr = Expr::Slice {
                        expr: Box::new(expr),
                        start: None,
                        end,
                    };
                } else {
                    let first = self.parse_expr()?;
                    if self.eat(&TokenKind::DotDot) {
                        // `xs[start..end]` or `xs[start..]`
                        let end = if self.check(&TokenKind::RBracket) {
                            None
                        } else {
                            Some(Box::new(self.parse_expr()?))
                        };
                        self.expect(&TokenKind::RBracket)?;
                        expr = Expr::Slice {
                            expr: Box::new(expr),
                            start: Some(Box::new(first)),
                            end,
                        };
                    } else {
                        // `xs[index]`
                        self.expect(&TokenKind::RBracket)?;
                        expr = Expr::Index {
                            expr: Box::new(expr),
                            index: Box::new(first),
                        };
                    }
                }
            } else if self.check(&TokenKind::LBrace) {
                let items = self.parse_map_projection_items()?;
                expr = Expr::MapProjection {
                    expr: Box::new(expr),
                    items,
                };
            } else if self.eat(&TokenKind::Colon) {
                // Chained label checks `n:Person:Admin` desugar to `n:Person AND n:Admin`,
                // while `n:A|B` desugars to `n:A OR n:B`.
                let base = expr;
                let mut combined = self.parse_label_disjunction_expr(&base)?;
                while self.eat(&TokenKind::Colon) {
                    let next_group = self.parse_label_disjunction_expr(&base)?;
                    combined = Expr::Binary {
                        left: Box::new(combined),
                        op: BinaryOp::And,
                        right: Box::new(next_group),
                    };
                }
                expr = combined;
                break;
            } else {
                break;
            }
        }
        Ok(expr)
    }

    fn parse_primary(&mut self) -> Result<Expr> {
        match self.current_kind() {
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
                let v = *v;
                self.advance();
                Ok(Expr::Literal(PropertyValue::Int(v)))
            }
            TokenKind::Float(v) => {
                let v = *v;
                self.advance();
                Ok(Expr::Literal(PropertyValue::Float(v)))
            }
            TokenKind::String(_) => self.parse_string_primary(),
            TokenKind::Param(_) => self.parse_param_primary(),
            TokenKind::Case => {
                self.advance();
                self.parse_case_expr()
            }
            TokenKind::Exists => {
                self.advance();
                self.parse_exists_expr()
            }
            TokenKind::All => {
                self.advance();
                self.parse_list_predicate(ListPredicateKind::All)
            }
            TokenKind::Any => {
                self.advance();
                self.parse_list_predicate(ListPredicateKind::Any)
            }
            TokenKind::None => {
                self.advance();
                self.parse_list_predicate(ListPredicateKind::None)
            }
            TokenKind::Single => {
                self.advance();
                self.parse_list_predicate(ListPredicateKind::Single)
            }
            TokenKind::Reduce => {
                self.advance();
                self.parse_reduce_expr()
            }
            TokenKind::Labels | TokenKind::Range if self.peek_kind(1) == &TokenKind::LParen => {
                self.parse_keyword_function_call()
            }
            TokenKind::Ident(_) => self.parse_ident_primary(),
            TokenKind::LBracket => self.parse_list_or_comprehension(),
            TokenKind::LBrace => self.parse_map_literal(),
            TokenKind::LParen => self.parse_paren_expr(),
            _ => self.unexpected_expr_err(),
        }
    }

    fn parse_string_primary(&mut self) -> Result<Expr> {
        let TokenKind::String(s) = self.current_kind().clone() else {
            return self.unexpected_expr_err();
        };
        self.advance();
        Ok(Expr::Literal(PropertyValue::String(s)))
    }

    fn parse_param_primary(&mut self) -> Result<Expr> {
        let TokenKind::Param(name) = self.current_kind().clone() else {
            return self.unexpected_expr_err();
        };
        self.advance();
        Ok(Expr::Parameter(name))
    }

    fn parse_keyword_function_call(&mut self) -> Result<Expr> {
        let raw = self.current_raw();
        let name = self.input[raw.start..raw.end].to_owned();
        self.advance();
        self.advance();
        self.parse_function_call(name)
    }

    fn parse_label_disjunction_expr(&mut self, base: &Expr) -> Result<Expr> {
        let first_label = self.parse_symbolic_name("label name after ':'")?;
        let mut combined = Expr::HasLabel {
            expr: Box::new(base.clone()),
            label: first_label,
        };
        while self.eat(&TokenKind::Pipe) {
            self.eat(&TokenKind::Colon);
            let alt_label = self.parse_symbolic_name("label name after '|'")?;
            combined = Expr::Binary {
                left: Box::new(combined),
                op: BinaryOp::Or,
                right: Box::new(Expr::HasLabel {
                    expr: Box::new(base.clone()),
                    label: alt_label,
                }),
            };
        }
        Ok(combined)
    }

    fn has_dotted_function_call_ahead(&self) -> bool {
        let mut idx = self.pos;
        let mut segments = 0_usize;
        while let Some(raw) = self.tokens.get(idx) {
            if raw.token.kind != TokenKind::Dot {
                break;
            }
            let Some(next_raw) = self.tokens.get(idx + 1) else {
                return false;
            };
            let valid_seg = matches!(next_raw.token.kind, TokenKind::Ident(_))
                || next_raw.token.kind.is_keyword();
            if !valid_seg {
                return false;
            }
            segments += 1;
            idx += 2;
        }
        segments > 0
            && self
                .tokens
                .get(idx)
                .is_some_and(|raw| raw.token.kind == TokenKind::LParen)
    }

    fn parse_ident_primary(&mut self) -> Result<Expr> {
        let raw = self.current_raw();
        let is_backtick = self
            .input
            .get(raw.start..raw.end)
            .is_some_and(|slice| slice.starts_with('`'));
        let TokenKind::Ident(name) = &raw.token.kind else {
            return self.unexpected_expr_err();
        };
        let mut name = name.clone();
        self.advance();
        if self.eat(&TokenKind::LParen) {
            self.parse_function_call(name)
        } else if !is_backtick && self.has_dotted_function_call_ahead() {
            while self.eat(&TokenKind::Dot) {
                let seg = self.parse_symbolic_name("function name segment after '.'")?;
                name.push('.');
                name.push_str(&seg);
            }
            self.expect(&TokenKind::LParen)?;
            self.parse_function_call(name)
        } else if !is_backtick
            && self.check(&TokenKind::LBrace)
            && name.eq_ignore_ascii_case("count")
        {
            let query = self.parse_subquery_expr_block("COUNT", true)?;
            Ok(Expr::CountSubquery(Box::new(query)))
        } else if !is_backtick
            && self.check(&TokenKind::LBrace)
            && name.eq_ignore_ascii_case("collect")
        {
            let query = self.parse_subquery_expr_block("COLLECT", false)?;
            Ok(Expr::CollectSubquery(Box::new(query)))
        } else {
            Ok(Expr::Variable(name))
        }
    }

    fn parse_map_literal(&mut self) -> Result<Expr> {
        let entries = self.parse_property_map()?;
        Ok(Expr::Map(entries))
    }

    fn parse_paren_expr(&mut self) -> Result<Expr> {
        self.advance();
        let expr = self.parse_expr()?;
        self.expect(&TokenKind::RParen)?;
        Ok(expr)
    }

    fn unexpected_expr_err(&self) -> Result<Expr> {
        let span = self.current_span();
        let found = self.current_kind().clone();
        Err(GraphError::Parse {
            line: span.line,
            column: span.column,
            message: format!("expected expression, found {found}"),
        })
    }

    fn parse_case_expr(&mut self) -> Result<Expr> {
        let operand = if self.check(&TokenKind::When) || self.check(&TokenKind::End) {
            None
        } else {
            Some(Box::new(self.parse_expr()?))
        };

        let mut when_clauses = Vec::new();
        while self.eat(&TokenKind::When) {
            let cond = self.parse_expr()?;
            self.expect(&TokenKind::Then)?;
            let result = self.parse_expr()?;
            when_clauses.push((cond, result));
        }

        if when_clauses.is_empty() {
            let span = self.current_span();
            let found = self.current_kind().clone();
            return Err(GraphError::Parse {
                line: span.line,
                column: span.column,
                message: format!("expected WHEN in CASE expression, found {found}"),
            });
        }

        let else_expr = if self.eat(&TokenKind::Else) {
            Some(Box::new(self.parse_expr()?))
        } else {
            None
        };

        self.expect(&TokenKind::End)?;
        Ok(Expr::Case {
            operand,
            when_clauses,
            else_expr,
        })
    }

    fn parse_list_predicate(&mut self, kind: ListPredicateKind) -> Result<Expr> {
        self.expect(&TokenKind::LParen)?;
        let variable = self.parse_variable("in list predicate")?;
        self.expect(&TokenKind::In)?;
        let list = self.parse_expr()?;
        self.expect(&TokenKind::Where)?;
        let predicate = self.parse_expr()?;
        self.expect(&TokenKind::RParen)?;
        Ok(Expr::ListPredicate {
            kind,
            variable,
            list: Box::new(list),
            predicate: Box::new(predicate),
        })
    }

    fn parse_reduce_expr(&mut self) -> Result<Expr> {
        self.expect(&TokenKind::LParen)?;
        let accumulator = self.parse_variable("for accumulator in REDUCE expression")?;
        self.expect(&TokenKind::Eq)?;
        let init = self.parse_expr()?;
        self.expect(&TokenKind::Comma)?;
        let variable = self.parse_variable("for loop variable in REDUCE expression")?;
        self.expect(&TokenKind::In)?;
        let list = self.parse_expr()?;
        self.expect(&TokenKind::Pipe)?;
        let expr = self.parse_expr()?;
        self.expect(&TokenKind::RParen)?;
        Ok(Expr::Reduce {
            accumulator,
            init: Box::new(init),
            variable,
            list: Box::new(list),
            expr: Box::new(expr),
        })
    }

    fn parse_map_projection_items(&mut self) -> Result<Vec<MapProjectionItem>> {
        self.expect(&TokenKind::LBrace)?;
        let mut items = Vec::new();
        if !self.check(&TokenKind::RBrace) {
            loop {
                if self.eat(&TokenKind::Dot) {
                    if self.eat(&TokenKind::Star) {
                        items.push(MapProjectionItem::AllProperties);
                    } else {
                        let prop = self.parse_symbolic_name(
                            "property name or '*' after '.' in map projection",
                        )?;
                        items.push(MapProjectionItem::Property(prop));
                    }
                } else {
                    let key = self.parse_symbolic_name("map projection key or '.'")?;
                    self.expect(&TokenKind::Colon)?;
                    let value = self.parse_expr()?;
                    items.push(MapProjectionItem::Entry { key, value });
                }
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }
        self.expect(&TokenKind::RBrace)?;
        Ok(items)
    }

    fn parse_subquery_expr_block(
        &mut self,
        kind_name: &str,
        allow_pattern_shorthand: bool,
    ) -> Result<Query> {
        if self.expr_depth >= MAX_EXPR_DEPTH {
            let span = self.current_span();
            return Err(GraphError::Parse {
                line: span.line,
                column: span.column,
                message: "expression nesting exceeds maximum depth".to_owned(),
            });
        }
        self.expr_depth += 1;
        let result = self.parse_subquery_expr_block_inner(kind_name, allow_pattern_shorthand);
        self.expr_depth -= 1;
        result
    }

    fn parse_subquery_expr_block_inner(
        &mut self,
        kind_name: &str,
        allow_pattern_shorthand: bool,
    ) -> Result<Query> {
        self.expect(&TokenKind::LBrace)?;

        let is_pattern_shorthand = allow_pattern_shorthand
            && (matches!(
                self.current_kind(),
                TokenKind::LParen | TokenKind::ShortestPath | TokenKind::AllShortestPaths
            ) || (matches!(self.current_kind(), TokenKind::Ident(_))
                && matches!(self.peek_kind(1), TokenKind::Eq)));

        let query = if is_pattern_shorthand {
            let patterns = self.parse_pattern_list()?;
            let where_clause = if self.eat(&TokenKind::Where) {
                Some(self.parse_expr()?)
            } else {
                None
            };
            Query {
                explain: false,
                profile: false,
                clauses: vec![Clause::Match {
                    optional: false,
                    patterns,
                    where_clause,
                }],
                union: None,
            }
        } else {
            self.parse_query_body(false, false, Some(kind_name))?
        };

        self.expect(&TokenKind::RBrace)?;
        Ok(query)
    }

    fn parse_exists_expr(&mut self) -> Result<Expr> {
        if self.check(&TokenKind::LBrace) {
            let query = self.parse_subquery_expr_block("EXISTS", true)?;
            return Ok(Expr::ExistsSubquery(Box::new(query)));
        }
        if !self.eat(&TokenKind::LParen) {
            let span = self.current_span();
            let found = self.current_kind().clone();
            return Err(GraphError::Parse {
                line: span.line,
                column: span.column,
                message: format!("expected '(' or '{{' after EXISTS, found {found}"),
            });
        }

        let may_be_pattern = matches!(
            self.current_kind(),
            TokenKind::LParen | TokenKind::ShortestPath | TokenKind::AllShortestPaths
        ) || (matches!(self.current_kind(), TokenKind::Ident(_))
            && matches!(self.peek_kind(1), TokenKind::Eq)
            && matches!(
                self.peek_kind(2),
                TokenKind::LParen | TokenKind::ShortestPath | TokenKind::AllShortestPaths
            ));

        if may_be_pattern {
            let saved_pos = self.pos;
            let pat_result = self.parse_pattern();
            let pat_end_pos = self.pos;
            match pat_result {
                Ok(pat) if self.check(&TokenKind::RParen) && is_exists_pattern(&pat) => {
                    self.advance();
                    return Ok(Expr::ExistsPattern(Box::new(pat)));
                }
                Ok(pat) if is_strictly_pattern_only(&pat) => {
                    self.expect(&TokenKind::RParen)?;
                    return Ok(Expr::ExistsPattern(Box::new(pat)));
                }
                Ok(_) => {
                    // Could be a parenthesized expression like `EXISTS((a) + 1)` or `EXISTS((a:Person) AND b)`.
                    self.pos = saved_pos;
                }
                Err(pat_err) => {
                    self.pos = saved_pos;
                    return match self.parse_expr() {
                        Ok(expr) => {
                            self.expect(&TokenKind::RParen)?;
                            Ok(Expr::ExistsExpr(Box::new(expr)))
                        }
                        Err(expr_err) => {
                            if pat_end_pos > self.pos {
                                Err(pat_err)
                            } else {
                                Err(expr_err)
                            }
                        }
                    };
                }
            }
        }

        let expr = self.parse_expr()?;
        self.expect(&TokenKind::RParen)?;
        Ok(Expr::ExistsExpr(Box::new(expr)))
    }

    fn parse_list_or_comprehension(&mut self) -> Result<Expr> {
        self.expect(&TokenKind::LBracket)?;
        if self.eat(&TokenKind::RBracket) {
            return Ok(Expr::List(Vec::new()));
        }

        if matches!(self.current_kind(), TokenKind::Ident(_))
            && matches!(self.peek_kind(1), TokenKind::In)
            && self.has_list_comprehension_separator()
        {
            let variable = self.parse_variable("in list comprehension")?;
            self.expect(&TokenKind::In)?;
            let list = self.parse_expr()?;
            let filter = if self.eat(&TokenKind::Where) {
                Some(Box::new(self.parse_expr()?))
            } else {
                None
            };
            let map = if self.eat(&TokenKind::Pipe) {
                Some(Box::new(self.parse_expr()?))
            } else {
                None
            };
            self.expect(&TokenKind::RBracket)?;
            return Ok(Expr::ListComprehension {
                variable,
                list: Box::new(list),
                filter,
                map,
            });
        }

        let mut elements = Vec::new();
        loop {
            elements.push(self.parse_expr()?);
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(&TokenKind::RBracket)?;
        Ok(Expr::List(elements))
    }

    /// Scans forward inside `[ident IN ...]` to check whether a top-level `WHERE` or `|`
    /// separates a list comprehension before any `,` or matching `]`.
    fn has_list_comprehension_separator(&self) -> bool {
        let mut idx = self.pos + 2;
        let mut paren_depth: usize = 0;
        let mut bracket_depth: usize = 0;
        let mut brace_depth: usize = 0;
        let mut case_depth: usize = 0;
        let mut prev_kind = &TokenKind::In;

        while let Some(raw) = self.tokens.get(idx) {
            let kind = &raw.token.kind;
            let at_top =
                paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 && case_depth == 0;
            let is_contextual_name = matches!(prev_kind, TokenKind::Dot | TokenKind::Colon);

            match kind {
                TokenKind::Where if at_top && !is_contextual_name => return true,
                TokenKind::Pipe if at_top => return true,
                TokenKind::RBracket if at_top => return false,
                TokenKind::Comma | TokenKind::Semicolon | TokenKind::Eof if at_top => {
                    return false;
                }
                TokenKind::LParen => paren_depth += 1,
                TokenKind::RParen => {
                    if paren_depth == 0 {
                        return false;
                    }
                    paren_depth -= 1;
                }
                TokenKind::LBracket => bracket_depth += 1,
                TokenKind::RBracket => bracket_depth -= 1,
                TokenKind::LBrace => brace_depth += 1,
                TokenKind::RBrace => {
                    if brace_depth == 0 {
                        return false;
                    }
                    brace_depth -= 1;
                }
                TokenKind::Case if !is_contextual_name => case_depth += 1,
                TokenKind::End if !is_contextual_name => {
                    case_depth = case_depth.saturating_sub(1);
                }
                _ => {}
            }

            prev_kind = kind;
            idx += 1;
        }
        false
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

/// Returns the canonical Cypher function name for a [`ShortestPathMode`].
const fn shortest_path_fn_name(mode: ShortestPathMode) -> &'static str {
    match mode {
        ShortestPathMode::Single => "shortestPath()",
        ShortestPathMode::All => "allShortestPaths()",
    }
}

/// Returns `true` when any node in `pat` specifies a label disjunction (`:A|B`).
fn pattern_has_label_disjunction(pat: &Pattern) -> bool {
    !pat.start.label_disjunctions.is_empty()
        || pat
            .segments
            .iter()
            .any(|(_, node)| !node.label_disjunctions.is_empty())
}

/// Returns `true` when a parsed pattern inside `EXISTS(...)` is unambiguously a graph pattern
/// rather than a bare parenthesized variable like `EXISTS((a))`.
fn is_exists_pattern(pat: &Pattern) -> bool {
    is_strictly_pattern_only(pat)
        || !pat.start.labels.is_empty()
        || !pat.start.label_disjunctions.is_empty()
}

/// Returns `true` when a parsed pattern inside `EXISTS(...)` cannot possibly be a prefix of
/// a valid Cypher expression (e.g., contains a relationship, anonymous node, or inline map).
fn is_strictly_pattern_only(pat: &Pattern) -> bool {
    pat.path_var.is_some()
        || pat.shortest_path.is_some()
        || !pat.segments.is_empty()
        || pat.start.variable.is_none()
        || !pat.start.properties.is_empty()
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
        assert_serde_bounds::<UnionBranch>();
        assert_serde_bounds::<Clause>();
        assert_serde_bounds::<IndexKind>();
        assert_serde_bounds::<YieldItem>();
        assert_serde_bounds::<ShowKind>();
        assert_serde_bounds::<ShortestPathMode>();
        assert_serde_bounds::<Pattern>();
        assert_serde_bounds::<NodePattern>();
        assert_serde_bounds::<RelPattern>();
        assert_serde_bounds::<LengthRange>();
        assert_serde_bounds::<SetItem>();
        assert_serde_bounds::<RemoveItem>();
        assert_serde_bounds::<WithClause>();
        assert_serde_bounds::<ReturnClause>();
        assert_serde_bounds::<ReturnItem>();
        assert_serde_bounds::<OrderByItem>();
        assert_serde_bounds::<SortDirection>();
        assert_serde_bounds::<UnaryOp>();
        assert_serde_bounds::<BinaryOp>();
        assert_serde_bounds::<ListPredicateKind>();
        assert_serde_bounds::<MapProjectionItem>();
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
        assert!(!query.explain);
        assert!(!query.profile);
        assert!(query.union.is_none());
        assert_eq!(query.clauses.len(), 1);
        let expected = Clause::Create(vec![Pattern {
            path_var: None,
            shortest_path: None,
            start: NodePattern {
                variable: Some("a".to_owned()),
                labels: vec!["Person".to_owned(), "Admin".to_owned()],
                label_disjunctions: vec![],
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
                    label_disjunctions: vec![],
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
        let Clause::Match {
            optional, patterns, ..
        } = &query.clauses[0]
        else {
            panic!("expected MATCH clause");
        };
        assert!(!optional);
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
        assert_eq!(pat.shortest_path, None);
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
    fn parses_shortest_path_patterns() {
        let q1 = parse_ok(
            "MATCH p = shortestPath((a:Person {name: 'Alice'})-[:KNOWS*1..5]->(b:Person {name: 'Bob'})) RETURN p",
        );
        let Clause::Match { patterns, .. } = &q1.clauses[0] else {
            panic!("expected MATCH");
        };
        assert_eq!(patterns[0].path_var.as_deref(), Some("p"));
        assert_eq!(patterns[0].shortest_path, Some(ShortestPathMode::Single));
        assert_eq!(patterns[0].segments.len(), 1);
        assert_eq!(
            patterns[0].segments[0].0.length,
            Some(LengthRange {
                min: Some(1),
                max: Some(5)
            })
        );

        let q2 = parse_ok("MATCH SHORTESTPATH((a)-[*..5]->(b)) RETURN a, b");
        let Clause::Match { patterns, .. } = &q2.clauses[0] else {
            panic!("expected MATCH");
        };
        assert_eq!(patterns[0].path_var, None);
        assert_eq!(patterns[0].shortest_path, Some(ShortestPathMode::Single));
        assert_eq!(
            patterns[0].segments[0].0.length,
            Some(LengthRange {
                min: None,
                max: Some(5)
            })
        );
    }

    #[test]
    fn parses_optional_match_and_with_pipeline() {
        let query = parse_ok(
            "MATCH (a:Person) \
             OPTIONAL MATCH (a)-[r:KNOWS]->(b:Person) WHERE b.active = true \
             WITH DISTINCT a, count(b) AS friends ORDER BY friends DESCENDING, a.name ASCENDING \
             SKIP 1 LIMIT 5 + 5 WHERE friends >= 2 \
             RETURN *, a.name AS person_name",
        );
        assert_eq!(query.clauses.len(), 4);

        let Clause::Match { optional, .. } = &query.clauses[0] else {
            panic!("expected MATCH");
        };
        assert!(!optional);

        let Clause::Match {
            optional,
            where_clause,
            ..
        } = &query.clauses[1]
        else {
            panic!("expected OPTIONAL MATCH");
        };
        assert!(*optional);
        assert!(where_clause.is_some());

        let Clause::With(with) = &query.clauses[2] else {
            panic!("expected WITH");
        };
        assert!(with.distinct);
        assert_eq!(with.items.len(), 2);
        assert_eq!(with.items[1].alias.as_deref(), Some("friends"));
        assert_eq!(with.order_by.len(), 2);
        assert_eq!(with.order_by[0].direction, SortDirection::Desc);
        assert_eq!(with.order_by[1].direction, SortDirection::Asc);
        assert_eq!(with.skip, Some(Expr::Literal(PropertyValue::Int(1))));
        assert_eq!(
            with.limit,
            Some(Expr::Binary {
                left: Box::new(Expr::Literal(PropertyValue::Int(5))),
                op: BinaryOp::Add,
                right: Box::new(Expr::Literal(PropertyValue::Int(5))),
            })
        );
        assert!(with.where_clause.is_some());

        let Clause::Return(ret) = &query.clauses[3] else {
            panic!("expected RETURN");
        };
        assert_eq!(ret.items.len(), 2);
        assert_eq!(ret.items[0].expr, Expr::Wildcard);
        assert_eq!(ret.items[0].alias, None);
        assert_eq!(ret.items[1].alias.as_deref(), Some("person_name"));
    }

    #[test]
    fn parses_unwind_merge_remove_and_set_map_ops() {
        let q1 = parse_ok(
            "UNWIND [1, 2, 3] AS num \
             MERGE (n:Number {val: num}) \
             ON CREATE SET n.created = true, n += {source: 'seed'} \
             ON MATCH SET n.seen = n.seen + 1, n:Existing \
             REMOVE n.temp, n:Draft:Pending \
             RETURN n",
        );
        assert_eq!(q1.clauses.len(), 4);
        assert_eq!(
            q1.clauses[0],
            Clause::Unwind {
                expr: Expr::List(vec![
                    Expr::Literal(PropertyValue::Int(1)),
                    Expr::Literal(PropertyValue::Int(2)),
                    Expr::Literal(PropertyValue::Int(3)),
                ]),
                alias: "num".to_owned(),
            }
        );

        let Clause::Merge {
            pattern,
            on_create,
            on_match,
        } = &q1.clauses[1]
        else {
            panic!("expected MERGE");
        };
        assert_eq!(pattern.start.labels, vec!["Number"]);
        assert_eq!(on_create.len(), 2);
        assert!(matches!(
            &on_create[1],
            SetItem::MergeProperties {
                variable,
                value: Expr::Map(_),
            } if variable == "n"
        ));
        assert_eq!(on_match.len(), 2);
        assert!(matches!(
            &on_match[1],
            SetItem::AddLabel { variable, label } if variable == "n" && label == "Existing"
        ));

        assert_eq!(
            q1.clauses[2],
            Clause::Remove(vec![
                RemoveItem::Property {
                    variable: "n".to_owned(),
                    property: "temp".to_owned(),
                },
                RemoveItem::Label {
                    variable: "n".to_owned(),
                    label: "Draft".to_owned(),
                },
                RemoveItem::Label {
                    variable: "n".to_owned(),
                    label: "Pending".to_owned(),
                },
            ])
        );

        // MERGE with ON MATCH before ON CREATE, plus SET n = {k: v} and SET n += {k: v}.
        let q2 = parse_ok(
            "MERGE (a:Person {name: 'Alice'}) \
             ON MATCH SET a.hits = 1 \
             ON CREATE SET a = {name: 'Alice', hits: 0} \
             SET a += {active: true}",
        );
        let Clause::Merge {
            on_create,
            on_match,
            ..
        } = &q2.clauses[0]
        else {
            panic!("expected MERGE");
        };
        assert_eq!(on_match.len(), 1);
        assert_eq!(on_create.len(), 1);
        assert!(matches!(
            &on_create[0],
            SetItem::ReplaceProperties {
                variable,
                value: Expr::Map(_),
            } if variable == "a"
        ));
        assert!(matches!(
            &q2.clauses[1],
            Clause::Set(items) if matches!(
                items.as_slice(),
                [SetItem::MergeProperties { variable, value: Expr::Map(_) }] if variable == "a"
            )
        ));
    }

    #[test]
    fn parses_explain_and_union_chains() {
        let q = parse_ok(
            "EXPLAIN \
             MATCH (a:Person) RETURN a.name AS name \
             UNION ALL \
             MATCH (b:Company) RETURN b.name AS name \
             UNION \
             MATCH (c:City) RETURN c.name AS name;",
        );
        assert!(q.explain);
        assert!(!q.profile);
        assert_eq!(q.clauses.len(), 2);

        let Some(first_union) = q.union.as_deref() else {
            panic!("expected first UNION branch");
        };
        assert!(first_union.all);
        assert!(!first_union.query.explain);
        assert!(!first_union.query.profile);
        assert_eq!(first_union.query.clauses.len(), 2);

        let Some(second_union) = first_union.query.union.as_deref() else {
            panic!("expected second UNION branch");
        };
        assert!(!second_union.all);
        assert!(!second_union.query.explain);
        assert!(!second_union.query.profile);
        assert_eq!(second_union.query.clauses.len(), 2);
        assert!(second_union.query.union.is_none());
    }

    #[test]
    fn parses_create_and_drop_index_clauses() {
        let q1 = parse_ok("CREATE INDEX FOR (n:Person) ON (n.email)");
        assert_eq!(
            q1.clauses,
            vec![Clause::CreateIndex {
                kind: IndexKind::Exact,
                name: None,
                label: "Person".to_owned(),
                property: "email".to_owned(),
                if_not_exists: false,
            }]
        );

        let q2 =
            parse_ok("CREATE INDEX person_email_idx IF NOT EXISTS FOR (n:Person) ON (n.email)");
        assert_eq!(
            q2.clauses,
            vec![Clause::CreateIndex {
                kind: IndexKind::Exact,
                name: Some("person_email_idx".to_owned()),
                label: "Person".to_owned(),
                property: "email".to_owned(),
                if_not_exists: true,
            }]
        );

        let q3 = parse_ok("CREATE INDEX IF NOT EXISTS FOR (n:Order) ON (n.index)");
        assert_eq!(
            q3.clauses,
            vec![Clause::CreateIndex {
                kind: IndexKind::Exact,
                name: None,
                label: "Order".to_owned(),
                property: "index".to_owned(),
                if_not_exists: true,
            }]
        );

        let q4 = parse_ok("DROP INDEX FOR (n:Person) ON (n.email)");
        assert_eq!(
            q4.clauses,
            vec![Clause::DropIndex {
                kind: IndexKind::Exact,
                label: "Person".to_owned(),
                property: "email".to_owned(),
                if_exists: false,
            }]
        );

        let q5 = parse_ok("DROP INDEX IF EXISTS FOR (n:Order) ON (n.end)");
        assert_eq!(
            q5.clauses,
            vec![Clause::DropIndex {
                kind: IndexKind::Exact,
                label: "Order".to_owned(),
                property: "end".to_owned(),
                if_exists: true,
            }]
        );
    }

    #[test]
    fn parses_case_map_index_slice_and_regex() {
        // Simple CASE with ELSE
        let simple_case = parse_where_expr(
            "CASE a.tier WHEN 1 THEN 'gold' WHEN 2 THEN 'silver' ELSE 'std' END = 'gold'",
        );
        let Expr::Binary {
            left,
            op: BinaryOp::Eq,
            ..
        } = simple_case
        else {
            panic!("expected Eq");
        };
        assert_eq!(
            *left,
            Expr::Case {
                operand: Some(Box::new(Expr::Property {
                    expr: Box::new(Expr::Variable("a".to_owned())),
                    key: "tier".to_owned(),
                })),
                when_clauses: vec![
                    (
                        Expr::Literal(PropertyValue::Int(1)),
                        Expr::Literal(PropertyValue::String("gold".to_owned())),
                    ),
                    (
                        Expr::Literal(PropertyValue::Int(2)),
                        Expr::Literal(PropertyValue::String("silver".to_owned())),
                    ),
                ],
                else_expr: Some(Box::new(Expr::Literal(PropertyValue::String(
                    "std".to_owned()
                )))),
            }
        );

        // Searched CASE without ELSE
        let searched_case =
            parse_where_expr("CASE WHEN a.age >= 18 THEN 'adult' ELSE 'minor' END = 'adult'");
        assert!(matches!(
            searched_case,
            Expr::Binary { left, .. }
                if matches!(left.as_ref(), Expr::Case { operand: None, when_clauses, else_expr: Some(_) } if when_clauses.len() == 1)
        ));

        let searched_no_else = parse_where_expr("CASE WHEN a.x > 0 THEN 1 END IS NOT NULL");
        assert!(matches!(
            searched_no_else,
            Expr::IsNull { expr, negated: true }
                if matches!(expr.as_ref(), Expr::Case { operand: None, else_expr: None, .. })
        ));

        // Map literals + index + slice + chained postfix
        let q = parse_ok(
            "MATCH (a) RETURN {name: a.name, nested: {all: true, end: 9}}, \
             a.tags[0], a.tags[-1], a.tags[1..3], a.tags[..2], a.tags[1..], a.tags[..], \
             nodes(p)[0].name, {k: 1}.k, {k: 1}['k']",
        );
        let Clause::Return(ret) = &q.clauses[1] else {
            panic!("expected RETURN");
        };
        assert!(matches!(&ret.items[0].expr, Expr::Map(entries) if entries.len() == 2));
        assert_eq!(
            ret.items[1].expr,
            Expr::Index {
                expr: Box::new(Expr::Property {
                    expr: Box::new(Expr::Variable("a".to_owned())),
                    key: "tags".to_owned(),
                }),
                index: Box::new(Expr::Literal(PropertyValue::Int(0))),
            }
        );
        assert_eq!(
            ret.items[2].expr,
            Expr::Index {
                expr: Box::new(Expr::Property {
                    expr: Box::new(Expr::Variable("a".to_owned())),
                    key: "tags".to_owned(),
                }),
                index: Box::new(Expr::Unary {
                    op: UnaryOp::Neg,
                    expr: Box::new(Expr::Literal(PropertyValue::Int(1))),
                }),
            }
        );
        assert_eq!(
            ret.items[3].expr,
            Expr::Slice {
                expr: Box::new(Expr::Property {
                    expr: Box::new(Expr::Variable("a".to_owned())),
                    key: "tags".to_owned(),
                }),
                start: Some(Box::new(Expr::Literal(PropertyValue::Int(1)))),
                end: Some(Box::new(Expr::Literal(PropertyValue::Int(3)))),
            }
        );
        assert_eq!(
            ret.items[4].expr,
            Expr::Slice {
                expr: Box::new(Expr::Property {
                    expr: Box::new(Expr::Variable("a".to_owned())),
                    key: "tags".to_owned(),
                }),
                start: None,
                end: Some(Box::new(Expr::Literal(PropertyValue::Int(2)))),
            }
        );
        assert_eq!(
            ret.items[5].expr,
            Expr::Slice {
                expr: Box::new(Expr::Property {
                    expr: Box::new(Expr::Variable("a".to_owned())),
                    key: "tags".to_owned(),
                }),
                start: Some(Box::new(Expr::Literal(PropertyValue::Int(1)))),
                end: None,
            }
        );
        assert_eq!(
            ret.items[6].expr,
            Expr::Slice {
                expr: Box::new(Expr::Property {
                    expr: Box::new(Expr::Variable("a".to_owned())),
                    key: "tags".to_owned(),
                }),
                start: None,
                end: None,
            }
        );
        assert!(matches!(
            &ret.items[7].expr,
            Expr::Property { expr, key }
                if key == "name" && matches!(expr.as_ref(), Expr::Index { .. })
        ));
        assert!(matches!(
            &ret.items[8].expr,
            Expr::Property { expr, key }
                if key == "k" && matches!(expr.as_ref(), Expr::Map(_))
        ));
        assert!(matches!(
            &ret.items[9].expr,
            Expr::Index { expr, .. } if matches!(expr.as_ref(), Expr::Map(_))
        ));

        // Regex match operator `=~`
        let regex_expr =
            parse_where_expr(r"a.email =~ '^[a-z]+@example\\.com$' AND NOT a.name =~ 'bot.*'");
        assert!(matches!(
            regex_expr,
            Expr::Binary {
                left,
                op: BinaryOp::And,
                right,
            } if matches!(left.as_ref(), Expr::Binary { op: BinaryOp::RegexMatch, .. })
                && matches!(right.as_ref(), Expr::Unary { op: UnaryOp::Not, expr }
                    if matches!(expr.as_ref(), Expr::Binary { op: BinaryOp::RegexMatch, .. }))
        ));
    }

    #[test]
    fn parses_list_comprehensions_predicates_and_exists() {
        // List comprehension: filter + map, map-only, filter-only, and contextual/CASE list expr
        let lc1 = parse_where_expr("[x IN [1, 2, 3] WHERE x > 1 | x * 2] = [4, 6]");
        let Expr::Binary { left, .. } = lc1 else {
            panic!("expected Eq");
        };
        assert_eq!(
            *left,
            Expr::ListComprehension {
                variable: "x".to_owned(),
                list: Box::new(Expr::List(vec![
                    Expr::Literal(PropertyValue::Int(1)),
                    Expr::Literal(PropertyValue::Int(2)),
                    Expr::Literal(PropertyValue::Int(3)),
                ])),
                filter: Some(Box::new(Expr::Binary {
                    left: Box::new(Expr::Variable("x".to_owned())),
                    op: BinaryOp::Gt,
                    right: Box::new(Expr::Literal(PropertyValue::Int(1))),
                })),
                map: Some(Box::new(Expr::Binary {
                    left: Box::new(Expr::Variable("x".to_owned())),
                    op: BinaryOp::Mul,
                    right: Box::new(Expr::Literal(PropertyValue::Int(2))),
                })),
            }
        );

        let lc2 = parse_where_expr("[x IN a.nums | x + 1] = [2]");
        assert!(matches!(
            lc2,
            Expr::Binary { left, .. }
                if matches!(left.as_ref(), Expr::ListComprehension { filter: None, map: Some(_), .. })
        ));

        let lc3 = parse_where_expr("[x IN a.nums WHERE x > 1] = [2]");
        assert!(matches!(
            lc3,
            Expr::Binary { left, .. }
                if matches!(left.as_ref(), Expr::ListComprehension { filter: Some(_), map: None, .. })
        ));

        let lc4 = parse_where_expr("[x IN a.case WHERE x > 1 | x] = [2]");
        assert!(matches!(
            lc4,
            Expr::Binary { left, .. }
                if matches!(left.as_ref(), Expr::ListComprehension { filter: Some(_), map: Some(_), .. })
        ));

        let lc5 = parse_where_expr(
            "[x IN CASE WHEN a.flag THEN a.xs ELSE a.ys END WHERE x > 0 | x * 2] = [2]",
        );
        assert!(matches!(
            lc5,
            Expr::Binary { left, .. }
                if matches!(left.as_ref(), Expr::ListComprehension { filter: Some(_), map: Some(_), .. })
        ));

        // Disambiguation: `[1 IN [1, 2]]`, `[x IN [1, 2]]`, `[a IN xs, b IN ys]`, `[a IN b.where]`
        // must all remain regular list literals!
        let lit_in_1 = parse_where_expr("[1 IN [1, 2]] = [true]");
        assert!(matches!(
            lit_in_1,
            Expr::Binary { left, .. }
                if matches!(left.as_ref(), Expr::List(elems)
                    if elems.len() == 1 && matches!(elems[0], Expr::Binary { op: BinaryOp::In, .. }))
        ));

        let lit_in_2 = parse_where_expr("[x IN [1, 2]] = [true]");
        assert!(matches!(
            lit_in_2,
            Expr::Binary { left, .. }
                if matches!(left.as_ref(), Expr::List(elems)
                    if elems.len() == 1 && matches!(elems[0], Expr::Binary { op: BinaryOp::In, .. }))
        ));

        let lit_in_3 = parse_where_expr("[a IN xs, b IN ys] = [true, false]");
        assert!(matches!(
            lit_in_3,
            Expr::Binary { left, .. }
                if matches!(left.as_ref(), Expr::List(elems) if elems.len() == 2)
        ));

        let lit_in_4 = parse_where_expr("[a IN b.where] = [true]");
        assert!(matches!(
            lit_in_4,
            Expr::Binary { left, .. }
                if matches!(left.as_ref(), Expr::List(elems) if elems.len() == 1)
        ));

        // List predicates: ALL, ANY, NONE, SINGLE
        let pred_expr = parse_where_expr(
            "ALL(x IN a.scores WHERE x > 0) AND ANY(y IN a.tags WHERE y = 'rust') \
             AND NONE(z IN a.flags WHERE z = 'banned') AND SINGLE(k IN a.roles WHERE k = 'admin')",
        );
        let mut preds = Vec::new();
        fn flatten_and(e: &Expr, out: &mut Vec<Expr>) {
            if let Expr::Binary {
                left,
                op: BinaryOp::And,
                right,
            } = e
            {
                flatten_and(left, out);
                flatten_and(right, out);
            } else {
                out.push(e.clone());
            }
        }
        flatten_and(&pred_expr, &mut preds);
        assert_eq!(preds.len(), 4);
        assert!(matches!(
            preds[0],
            Expr::ListPredicate {
                kind: ListPredicateKind::All,
                ..
            }
        ));
        assert!(matches!(
            preds[1],
            Expr::ListPredicate {
                kind: ListPredicateKind::Any,
                ..
            }
        ));
        assert!(matches!(
            preds[2],
            Expr::ListPredicate {
                kind: ListPredicateKind::None,
                ..
            }
        ));
        assert!(matches!(
            preds[3],
            Expr::ListPredicate {
                kind: ListPredicateKind::Single,
                ..
            }
        ));

        // EXISTS pattern vs EXISTS expr
        let ex_pat = parse_where_expr("EXISTS((a)-[:KNOWS]->(:Person))");
        assert!(matches!(ex_pat, Expr::ExistsPattern(pat) if pat.segments.len() == 1));

        let ex_anon = parse_where_expr("EXISTS((:Person)) AND EXISTS(p = (a)-[:R]->(b))");
        assert!(matches!(
            ex_anon,
            Expr::Binary { left, right, .. }
                if matches!(left.as_ref(), Expr::ExistsPattern(_))
                    && matches!(right.as_ref(), Expr::ExistsPattern(pat) if pat.path_var.as_deref() == Some("p"))
        ));

        let ex_prop = parse_where_expr("EXISTS(a.email)");
        assert_eq!(
            ex_prop,
            Expr::ExistsExpr(Box::new(Expr::Property {
                expr: Box::new(Expr::Variable("a".to_owned())),
                key: "email".to_owned(),
            }))
        );

        let ex_paren_expr = parse_where_expr(
            "EXISTS((a.email)) AND EXISTS((a) - b) AND EXISTS((a:Person) AND (b:Person))",
        );
        assert!(matches!(
            ex_paren_expr,
            Expr::Binary {
                left,
                op: BinaryOp::And,
                right,
            } if matches!(left.as_ref(), Expr::Binary { left: l2, right: r2, .. }
                    if matches!(l2.as_ref(), Expr::ExistsExpr(_)) && matches!(r2.as_ref(), Expr::ExistsExpr(_)))
                && matches!(right.as_ref(), Expr::ExistsExpr(_))
        ));
    }

    #[test]
    fn parses_aggregations_distinct_and_wildcard() {
        let query = parse_ok(
            "MATCH (n:Person) \
             RETURN COUNT(*) AS total, COUNT(DISTINCT n.city) AS cities, \
             COLLECT(DISTINCT n.name) AS names, SUM(n.age) AS sum_age, \
             AVG(n.score) AS avg_score, MIN(n.age) AS min_age, MAX(n.age) AS max_age",
        );
        let Clause::Return(ret) = &query.clauses[1] else {
            panic!("expected RETURN");
        };
        assert_eq!(ret.items.len(), 7);
        assert_eq!(ret.items[0].expr, Expr::CountStar);
        assert!(matches!(
            &ret.items[1].expr,
            Expr::FunctionCall { name, distinct: true, args } if name == "COUNT" && args.len() == 1
        ));
        assert!(matches!(
            &ret.items[2].expr,
            Expr::FunctionCall { name, distinct: true, args } if name == "COLLECT" && args.len() == 1
        ));
        assert!(matches!(
            &ret.items[3].expr,
            Expr::FunctionCall { name, distinct: false, args } if name == "SUM" && args.len() == 1
        ));
        assert!(matches!(
            &ret.items[4].expr,
            Expr::FunctionCall { name, distinct: false, args } if name == "AVG" && args.len() == 1
        ));
        assert!(matches!(
            &ret.items[5].expr,
            Expr::FunctionCall { name, distinct: false, args } if name == "MIN" && args.len() == 1
        ));
        assert!(matches!(
            &ret.items[6].expr,
            Expr::FunctionCall { name, distinct: false, args } if name == "MAX" && args.len() == 1
        ));

        let q_star = parse_ok("MATCH (n) WITH * RETURN DISTINCT *");
        let Clause::With(w) = &q_star.clauses[1] else {
            panic!("expected WITH");
        };
        assert_eq!(
            w.items,
            vec![ReturnItem {
                expr: Expr::Wildcard,
                alias: None
            }]
        );
        let Clause::Return(r) = &q_star.clauses[2] else {
            panic!("expected RETURN");
        };
        assert!(r.distinct);
        assert_eq!(
            r.items,
            vec![ReturnItem {
                expr: Expr::Wildcard,
                alias: None
            }]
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
        assert_eq!(ret.skip, Some(Expr::Literal(PropertyValue::Int(5))));
        assert_eq!(ret.limit, Some(Expr::Literal(PropertyValue::Int(10))));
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
            "mAtCh (o:Order {limit: 10, in: 'TR', end: 99, all: true, index: 1})-[:IN|ON]->(c:`Country Name`) \
             wHeRe o.limit > 5 aNd nOt o.order iS nUlL aNd o.end > 0 aNd o.all = true aNd o.index = 1 \
             rEtUrN o.order aS order, o.end aS end, o.all aS all, o.index aS count, c.`Country Name` \
             oRdEr bY o.limit dEsC sKiP 0 lImIt 1;",
        );
        assert_eq!(query.clauses.len(), 2);
        let Clause::Match {
            optional,
            patterns,
            where_clause,
        } = &query.clauses[0]
        else {
            panic!("expected MATCH clause");
        };
        assert!(!optional);
        assert_eq!(patterns[0].start.labels, vec!["Order"]);
        assert_eq!(patterns[0].start.properties[0].0, "limit");
        assert_eq!(patterns[0].start.properties[1].0, "in");
        assert_eq!(patterns[0].start.properties[2].0, "end");
        assert_eq!(patterns[0].start.properties[3].0, "all");
        assert_eq!(patterns[0].start.properties[4].0, "index");
        assert_eq!(patterns[0].segments[0].0.rel_types, vec!["IN", "ON"]);
        assert_eq!(patterns[0].segments[0].1.labels, vec!["Country Name"]);
        assert!(where_clause.is_some());

        let Clause::Return(ret) = &query.clauses[1] else {
            panic!("expected RETURN clause");
        };
        assert_eq!(ret.items[0].alias.as_deref(), Some("order"));
        assert_eq!(ret.items[1].alias.as_deref(), Some("end"));
        assert_eq!(ret.items[2].alias.as_deref(), Some("all"));
        assert_eq!(ret.items[3].alias.as_deref(), Some("count"));
        assert_eq!(ret.skip, Some(Expr::Literal(PropertyValue::Int(0))));
        assert_eq!(ret.limit, Some(Expr::Literal(PropertyValue::Int(1))));
    }

    #[test]
    fn parses_nested_property_empty_list_and_zero_arg_function() {
        let expr = parse_where_expr("a.meta.score >= -0.5 AND [] = [] AND {} = {} AND rand() > 0");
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
        // Empty query & bare EXPLAIN
        let (line, col, msg) = parse_err("   \n  ");
        assert_eq!((line, col), (2, 3));
        assert!(msg.contains("empty query"));

        let (line, col, msg) = parse_err("EXPLAIN");
        assert_eq!((line, col), (1, 8));
        assert!(msg.contains("empty query"));

        // Trailing UNION without branch
        let (line, col, msg) = parse_err("MATCH (a) RETURN a\nUNION ALL");
        assert_eq!((line, col), (2, 10));
        assert!(msg.contains("UNION"));

        // Standalone WHERE and ON
        let (line, col, msg) = parse_err("WHERE a.x = 1");
        assert_eq!((line, col), (1, 1));
        assert!(msg.contains("MATCH"));

        let (line, col, msg) = parse_err("ON CREATE SET a.x = 1");
        assert_eq!((line, col), (1, 1));
        assert!(msg.contains("MERGE"));

        // OPTIONAL without MATCH
        let (line, col, msg) = parse_err("OPTIONAL RETURN 1");
        assert_eq!((line, col), (1, 10));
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

        // Missing LIMIT expression
        let (line, col, msg) = parse_err("MATCH (a) RETURN a LIMIT");
        assert_eq!((line, col), (1, 25));
        assert!(msg.contains("expected expression"));

        // Non-COUNT(*) wildcard
        let (line, col, msg) = parse_err("MATCH (a) RETURN sum(*)");
        assert_eq!((line, col), (1, 22));
        assert!(msg.contains("COUNT(*)"));

        // DISTINCT with no arguments
        let (line, col, msg) = parse_err("MATCH (a) RETURN count(DISTINCT)");
        assert_eq!((line, col), (1, 32));
        assert!(msg.contains("DISTINCT"));

        // Invalid SET and REMOVE targets
        let (line, col, msg) = parse_err("MATCH (a) SET a 5");
        assert_eq!((line, col), (1, 17));
        assert!(msg.contains("expected '.', ':', '=', or '+='"));

        let (line, col, msg) = parse_err("MATCH (a) REMOVE a");
        assert_eq!((line, col), (1, 19));
        assert!(msg.contains("expected '.' or ':'"));

        // MERGE ON invalid keyword
        let (line, col, msg) = parse_err("MERGE (a:Person) ON DELETE SET a.x = 1");
        assert_eq!((line, col), (1, 21));
        assert!(msg.contains("CREATE or MATCH"));

        // shortestPath errors
        let (line, col, msg) = parse_err("MATCH shortestPath((a)) RETURN a");
        assert_eq!((line, col), (1, 7));
        assert!(msg.contains("at least one relationship"));

        let (line, col, msg) = parse_err("CREATE shortestPath((a)-[:R]->(b))");
        assert_eq!((line, col), (1, 8));
        assert!(msg.contains("not allowed in CREATE"));

        let (line, col, msg) = parse_err("MERGE shortestPath((a)-[:R]->(b))");
        assert_eq!((line, col), (1, 7));
        assert!(msg.contains("not allowed in MERGE"));

        // CREATE/DROP INDEX errors
        let (line, col, msg) = parse_err("CREATE INDEX FOR (n:Person) ON (m.email)");
        assert_eq!((line, col), (1, 33));
        assert!(msg.contains("must match FOR variable"));

        let (line, col, msg) = parse_err("CREATE INDEX IF EXISTS FOR (n:Person) ON (n.email)");
        assert_eq!((line, col), (1, 17));
        assert!(msg.contains("NOT"));

        let (line, col, msg) = parse_err("DROP INDEX IF NOT EXISTS FOR (n:Person) ON (n.email)");
        assert_eq!((line, col), (1, 15));
        assert!(msg.contains("EXISTS"));

        // CASE without WHEN or END
        let (line, col, msg) = parse_err("RETURN CASE END");
        assert_eq!((line, col), (1, 13));
        assert!(msg.contains("WHEN"));

        let (line, col, msg) = parse_err("RETURN CASE a END");
        assert_eq!((line, col), (1, 15));
        assert!(msg.contains("WHEN"));

        let (line, col, msg) = parse_err("RETURN CASE WHEN true THEN 1");
        assert_eq!((line, col), (1, 29));
        assert!(msg.contains("END"));

        // Empty subscript
        let (line, col, msg) = parse_err("RETURN a[]");
        assert_eq!((line, col), (1, 10));
        assert!(msg.contains("expected expression"));

        // List predicate missing WHERE
        let (line, col, msg) = parse_err("RETURN ALL(x IN xs)");
        assert_eq!((line, col), (1, 19));
        assert!(msg.contains("WHERE"));

        // Unclosed EXISTS pattern
        let (line, col, msg) = parse_err("MATCH (a) WHERE EXISTS((a)-[:R]->(b) RETURN a");
        assert_eq!((line, col), (1, 38));
        assert!(msg.contains("expected ')'"));

        // Excessive expression nesting depth guard across old and new recursive forms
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

        let deep_case = format!(
            "RETURN {}1{}",
            "CASE WHEN true THEN ".repeat(80),
            " END".repeat(80)
        );
        let (_line, _col, msg) = parse_err(&deep_case);
        assert!(msg.contains("maximum depth"));

        let deep_map = format!("RETURN {}1{}", "{k: ".repeat(80), "}".repeat(80));
        let (_line, _col, msg) = parse_err(&deep_map);
        assert!(msg.contains("maximum depth"));

        let deep_comp = format!("RETURN {}[1]{}", "[x IN ".repeat(80), " | x]".repeat(80));
        let (_line, _col, msg) = parse_err(&deep_comp);
        assert!(msg.contains("maximum depth"));

        let deep_exists = format!("RETURN {}a.x{}", "EXISTS(".repeat(80), ")".repeat(80));
        let (_line, _col, msg) = parse_err(&deep_exists);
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

    #[test]
    fn parses_profile_and_all_shortest_paths() {
        let q1 = parse_ok(
            "PROFILE MATCH (a:Person) RETURN a.name UNION ALL MATCH (b:Company) RETURN b.name",
        );
        assert!(!q1.explain);
        assert!(q1.profile);
        assert_eq!(q1.clauses.len(), 2);
        let Some(union) = q1.union.as_deref() else {
            panic!("expected UNION branch");
        };
        assert!(union.all);
        assert!(!union.query.explain);
        assert!(!union.query.profile);

        let q2 = parse_ok(
            "MATCH p = allShortestPaths((a:Person {name: 'Alice'})-[:KNOWS*1..5]->(b:Person {name: 'Bob'})) RETURN p",
        );
        let Clause::Match { patterns, .. } = &q2.clauses[0] else {
            panic!("expected MATCH");
        };
        assert_eq!(patterns[0].path_var.as_deref(), Some("p"));
        assert_eq!(patterns[0].shortest_path, Some(ShortestPathMode::All));
        assert_eq!(patterns[0].segments.len(), 1);
        assert_eq!(
            patterns[0].segments[0].0.length,
            Some(LengthRange {
                min: Some(1),
                max: Some(5)
            })
        );

        let q3 = parse_ok("MATCH ALLSHORTESTPATHS((a)-[*..4]->(b)) RETURN a, b");
        let Clause::Match { patterns, .. } = &q3.clauses[0] else {
            panic!("expected MATCH");
        };
        assert_eq!(patterns[0].path_var, None);
        assert_eq!(patterns[0].shortest_path, Some(ShortestPathMode::All));

        let ex_all_sp = parse_where_expr("EXISTS(allShortestPaths((a)-[:R*1..3]->(b)))");
        assert!(matches!(
            ex_all_sp,
            Expr::ExistsPattern(pat) if pat.shortest_path == Some(ShortestPathMode::All)
        ));
    }

    #[test]
    fn parses_show_clauses() {
        let q1 = parse_ok("SHOW INDEXES");
        assert_eq!(q1.clauses, vec![Clause::Show(ShowKind::Indexes)]);

        let q2 = parse_ok("show labels;");
        assert_eq!(q2.clauses, vec![Clause::Show(ShowKind::Labels)]);

        let q3 = parse_ok("ShOw ReLaTiOnShIp TyPeS;");
        assert_eq!(q3.clauses, vec![Clause::Show(ShowKind::RelationshipTypes)]);

        let q4 = parse_ok("EXPLAIN SHOW INDEXES");
        assert!(q4.explain);
        assert!(!q4.profile);
        assert_eq!(q4.clauses, vec![Clause::Show(ShowKind::Indexes)]);

        let q5 = parse_ok("PROFILE SHOW RELATIONSHIP TYPES");
        assert!(!q5.explain);
        assert!(q5.profile);
        assert_eq!(q5.clauses, vec![Clause::Show(ShowKind::RelationshipTypes)]);
    }

    #[test]
    fn parses_foreach_and_nested_foreach() {
        let q1 = parse_ok(
            "MATCH p = (a)-[:KNOWS*1..3]->(b) \
             FOREACH (n IN nodes(p) | \
               SET n.visited = true \
               REMOVE n:Unvisited \
               MERGE (t:Tag {name: n.name}) ON CREATE SET t.count = 1 ON MATCH SET t.count = t.count + 1 \
               CREATE (n)-[:TAGGED]->(t)) \
             RETURN p",
        );
        assert_eq!(q1.clauses.len(), 3);
        let Clause::Foreach {
            variable,
            list,
            mutations,
        } = &q1.clauses[1]
        else {
            panic!("expected FOREACH clause");
        };
        assert_eq!(variable, "n");
        assert!(matches!(
            list,
            Expr::FunctionCall { name, args, .. } if name == "nodes" && args.len() == 1
        ));
        assert_eq!(mutations.len(), 4);
        assert!(matches!(mutations[0], Clause::Set(_)));
        assert!(matches!(mutations[1], Clause::Remove(_)));
        assert!(matches!(mutations[2], Clause::Merge { .. }));
        assert!(matches!(mutations[3], Clause::Create(_)));

        // Nested FOREACH + DELETE / DETACH DELETE + $param list
        let q2 = parse_ok(
            "FOREACH (row IN $matrix | \
               FOREACH (cell IN row | CREATE (:Cell {v: cell})) \
               DETACH DELETE row) \
             FOREACH (r IN $edges | DELETE r)",
        );
        assert_eq!(q2.clauses.len(), 2);
        let Clause::Foreach {
            variable,
            list,
            mutations,
        } = &q2.clauses[0]
        else {
            panic!("expected outer FOREACH");
        };
        assert_eq!(variable, "row");
        assert_eq!(*list, Expr::Parameter("matrix".to_owned()));
        assert_eq!(mutations.len(), 2);
        assert!(matches!(
            &mutations[0],
            Clause::Foreach { variable, mutations: inner, .. }
                if variable == "cell" && inner.len() == 1 && matches!(inner[0], Clause::Create(_))
        ));
        assert!(matches!(&mutations[1], Clause::Delete { detach: true, .. }));
        assert!(matches!(
            &q2.clauses[1],
            Clause::Foreach { mutations, .. }
                if matches!(mutations.as_slice(), [Clause::Delete { detach: false, .. }])
        ));
    }

    #[test]
    fn parses_call_subquery_union_and_nested() {
        let q1 = parse_ok(
            "MATCH (p:Person) WHERE p.active = true \
             CALL { \
               WITH p \
               MATCH (p)-[:KNOWS]->(f:Person) \
               RETURN f ORDER BY f.age DESC LIMIT 3 \
             } \
             RETURN p.name, f.name",
        );
        assert_eq!(q1.clauses.len(), 3);
        let Clause::CallSubquery(sub) = &q1.clauses[1] else {
            panic!("expected CALL subquery");
        };
        assert!(!sub.explain);
        assert!(!sub.profile);
        assert!(sub.union.is_none());
        assert_eq!(sub.clauses.len(), 3);
        assert!(matches!(sub.clauses[0], Clause::With(_)));
        assert!(matches!(sub.clauses[1], Clause::Match { .. }));
        assert!(matches!(sub.clauses[2], Clause::Return(_)));

        // CALL subquery with UNION ALL + UNION
        let q2 = parse_ok(
            "MATCH (p:Person) \
             CALL { \
               WITH p MATCH (p)-[:FRIEND]->(x) RETURN x \
               UNION ALL \
               WITH p MATCH (p)-[:COWORKER]->(x) RETURN x \
               UNION \
               WITH p MATCH (p)-[:MENTOR]->(x) RETURN x \
             } \
             RETURN p, x",
        );
        let Clause::CallSubquery(sub) = &q2.clauses[1] else {
            panic!("expected CALL subquery");
        };
        let Some(u1) = sub.union.as_deref() else {
            panic!("expected first UNION inside CALL");
        };
        assert!(u1.all);
        let Some(u2) = u1.query.union.as_deref() else {
            panic!("expected second UNION inside CALL");
        };
        assert!(!u2.all);
        assert!(u2.query.union.is_none());

        // Unit CALL subquery (mutations only, no RETURN) + nested CALL
        let q3 = parse_ok(
            "UNWIND $names AS name \
             CALL { \
               WITH name \
               CALL { WITH name CREATE (:Person {name: name}) } \
             } \
             RETURN count(*) AS created",
        );
        assert_eq!(q3.clauses.len(), 3);
        let Clause::CallSubquery(outer_sub) = &q3.clauses[1] else {
            panic!("expected outer CALL subquery");
        };
        assert_eq!(outer_sub.clauses.len(), 2);
        assert!(matches!(outer_sub.clauses[1], Clause::CallSubquery(_)));
    }

    #[test]
    fn parses_parameters_and_reduce_expressions() {
        let q = parse_ok(
            "MATCH (p:Person {name: $name}) \
             WHERE p.age >= $min_age AND p.city = $`quoted param` \
             SET p += $extra \
             RETURN $user.name, $items[0], $items[1..3], \
             REDUCE(acc = 0, x IN [1, 2, 3] | acc + x) AS total, \
             reduce(s = '', n IN nodes(p) | s + n.name) AS joined \
             SKIP $skip LIMIT $limit",
        );
        assert_eq!(q.clauses.len(), 3);
        let Clause::Match {
            patterns,
            where_clause,
            ..
        } = &q.clauses[0]
        else {
            panic!("expected MATCH");
        };
        assert_eq!(
            patterns[0].start.properties[0],
            ("name".to_owned(), Expr::Parameter("name".to_owned()))
        );
        assert!(where_clause.is_some());

        let Clause::Set(set_items) = &q.clauses[1] else {
            panic!("expected SET");
        };
        assert_eq!(
            set_items[0],
            SetItem::MergeProperties {
                variable: "p".to_owned(),
                value: Expr::Parameter("extra".to_owned()),
            }
        );

        let Clause::Return(ret) = &q.clauses[2] else {
            panic!("expected RETURN");
        };
        assert_eq!(
            ret.items[0].expr,
            Expr::Property {
                expr: Box::new(Expr::Parameter("user".to_owned())),
                key: "name".to_owned(),
            }
        );
        assert_eq!(
            ret.items[1].expr,
            Expr::Index {
                expr: Box::new(Expr::Parameter("items".to_owned())),
                index: Box::new(Expr::Literal(PropertyValue::Int(0))),
            }
        );
        assert!(matches!(
            &ret.items[2].expr,
            Expr::Slice { expr, .. } if **expr == Expr::Parameter("items".to_owned())
        ));
        assert_eq!(
            ret.items[3].expr,
            Expr::Reduce {
                accumulator: "acc".to_owned(),
                init: Box::new(Expr::Literal(PropertyValue::Int(0))),
                variable: "x".to_owned(),
                list: Box::new(Expr::List(vec![
                    Expr::Literal(PropertyValue::Int(1)),
                    Expr::Literal(PropertyValue::Int(2)),
                    Expr::Literal(PropertyValue::Int(3)),
                ])),
                expr: Box::new(Expr::Binary {
                    left: Box::new(Expr::Variable("acc".to_owned())),
                    op: BinaryOp::Add,
                    right: Box::new(Expr::Variable("x".to_owned())),
                }),
            }
        );
        assert!(matches!(
            &ret.items[4].expr,
            Expr::Reduce { accumulator, variable, .. } if accumulator == "s" && variable == "n"
        ));
        assert_eq!(ret.skip, Some(Expr::Parameter("skip".to_owned())));
        assert_eq!(ret.limit, Some(Expr::Parameter("limit".to_owned())));
    }

    #[test]
    fn parses_map_projections_vs_map_literals_and_patterns() {
        let q = parse_ok(
            "MATCH (p:Person {name: 'Ada'}) \
             WHERE p { .name } = {name: 'Ada'} \
             WITH p { .* } AS full_map, p \
             RETURN {a: 1, b: 2}, \
             p { .name, .age, doubleAge: p.age * 2, friendCount: count(f), .* }, \
             p {}, \
             p { .name }.name, \
             $user { .name, active: true }['name'], \
             [x IN xs | x { .name }], \
             [x IN p { .items }.items WHERE x > 1 | x], \
             [x IN p { .where }]",
        );
        assert_eq!(q.clauses.len(), 3);

        // Pattern property map stays NodePattern.properties
        let Clause::Match {
            patterns,
            where_clause,
            ..
        } = &q.clauses[0]
        else {
            panic!("expected MATCH");
        };
        assert_eq!(patterns[0].start.properties.len(), 1);
        assert_eq!(patterns[0].start.properties[0].0, "name");
        assert_eq!(
            *where_clause,
            Some(Expr::Binary {
                left: Box::new(Expr::MapProjection {
                    expr: Box::new(Expr::Variable("p".to_owned())),
                    items: vec![MapProjectionItem::Property("name".to_owned())],
                }),
                op: BinaryOp::Eq,
                right: Box::new(Expr::Map(vec![(
                    "name".to_owned(),
                    Expr::Literal(PropertyValue::String("Ada".to_owned())),
                )])),
            })
        );

        let Clause::With(with) = &q.clauses[1] else {
            panic!("expected WITH");
        };
        assert_eq!(
            with.items[0].expr,
            Expr::MapProjection {
                expr: Box::new(Expr::Variable("p".to_owned())),
                items: vec![MapProjectionItem::AllProperties],
            }
        );

        let Clause::Return(ret) = &q.clauses[2] else {
            panic!("expected RETURN");
        };
        // Regular map literal still parses as Expr::Map
        assert!(matches!(&ret.items[0].expr, Expr::Map(entries) if entries.len() == 2));
        // Full map projection with .prop, key: expr, and .*
        assert_eq!(
            ret.items[1].expr,
            Expr::MapProjection {
                expr: Box::new(Expr::Variable("p".to_owned())),
                items: vec![
                    MapProjectionItem::Property("name".to_owned()),
                    MapProjectionItem::Property("age".to_owned()),
                    MapProjectionItem::Entry {
                        key: "doubleAge".to_owned(),
                        value: Expr::Binary {
                            left: Box::new(Expr::Property {
                                expr: Box::new(Expr::Variable("p".to_owned())),
                                key: "age".to_owned(),
                            }),
                            op: BinaryOp::Mul,
                            right: Box::new(Expr::Literal(PropertyValue::Int(2))),
                        },
                    },
                    MapProjectionItem::Entry {
                        key: "friendCount".to_owned(),
                        value: Expr::FunctionCall {
                            name: "count".to_owned(),
                            distinct: false,
                            args: vec![Expr::Variable("f".to_owned())],
                        },
                    },
                    MapProjectionItem::AllProperties,
                ],
            }
        );
        // Empty map projection
        assert_eq!(
            ret.items[2].expr,
            Expr::MapProjection {
                expr: Box::new(Expr::Variable("p".to_owned())),
                items: Vec::new(),
            }
        );
        // Chained property / index access on map projection
        assert!(matches!(
            &ret.items[3].expr,
            Expr::Property { expr, key }
                if key == "name" && matches!(expr.as_ref(), Expr::MapProjection { .. })
        ));
        assert!(matches!(
            &ret.items[4].expr,
            Expr::Index { expr, .. }
                if matches!(expr.as_ref(), Expr::MapProjection { expr: inner, .. }
                    if matches!(inner.as_ref(), Expr::Parameter(name) if name == "user"))
        ));
        // List comprehension with map projection vs list literal containing `{ .where }`
        assert!(matches!(
            &ret.items[5].expr,
            Expr::ListComprehension { map: Some(m), .. }
                if matches!(m.as_ref(), Expr::MapProjection { .. })
        ));
        assert!(matches!(
            &ret.items[6].expr,
            Expr::ListComprehension {
                filter: Some(_),
                map: Some(_),
                ..
            }
        ));
        assert!(matches!(
            &ret.items[7].expr,
            Expr::List(elems) if elems.len() == 1
                && matches!(&elems[0], Expr::Binary { op: BinaryOp::In, .. })
        ));
    }

    #[test]
    fn parses_power_precedence_and_associativity() {
        // 2 * 3 ^ 2  ==>  2 * (3 ^ 2)
        let e1 = parse_where_expr("2 * 3 ^ 2 = 18");
        let Expr::Binary { left, .. } = e1 else {
            panic!("expected Eq");
        };
        assert_eq!(
            *left,
            Expr::Binary {
                left: Box::new(Expr::Literal(PropertyValue::Int(2))),
                op: BinaryOp::Mul,
                right: Box::new(Expr::Binary {
                    left: Box::new(Expr::Literal(PropertyValue::Int(3))),
                    op: BinaryOp::Pow,
                    right: Box::new(Expr::Literal(PropertyValue::Int(2))),
                }),
            }
        );

        // -2 ^ 2  ==>  -(2 ^ 2)
        let e2 = parse_where_expr("-2 ^ 2 = -4");
        let Expr::Binary { left, .. } = e2 else {
            panic!("expected Eq");
        };
        assert_eq!(
            *left,
            Expr::Unary {
                op: UnaryOp::Neg,
                expr: Box::new(Expr::Binary {
                    left: Box::new(Expr::Literal(PropertyValue::Int(2))),
                    op: BinaryOp::Pow,
                    right: Box::new(Expr::Literal(PropertyValue::Int(2))),
                }),
            }
        );

        // (-2) ^ 2  ==>  (-2) ^ 2
        let e3 = parse_where_expr("(-2) ^ 2 = 4");
        let Expr::Binary { left, .. } = e3 else {
            panic!("expected Eq");
        };
        assert_eq!(
            *left,
            Expr::Binary {
                left: Box::new(Expr::Unary {
                    op: UnaryOp::Neg,
                    expr: Box::new(Expr::Literal(PropertyValue::Int(2))),
                }),
                op: BinaryOp::Pow,
                right: Box::new(Expr::Literal(PropertyValue::Int(2))),
            }
        );

        // 2 ^ -1  ==>  2 ^ (-1)
        let e4 = parse_where_expr("2 ^ -1 = 0.5");
        let Expr::Binary { left, .. } = e4 else {
            panic!("expected Eq");
        };
        assert_eq!(
            *left,
            Expr::Binary {
                left: Box::new(Expr::Literal(PropertyValue::Int(2))),
                op: BinaryOp::Pow,
                right: Box::new(Expr::Unary {
                    op: UnaryOp::Neg,
                    expr: Box::new(Expr::Literal(PropertyValue::Int(1))),
                }),
            }
        );

        // Left-associative: 2 ^ 3 ^ 2  ==>  (2 ^ 3) ^ 2
        let e5 = parse_where_expr("2 ^ 3 ^ 2 = 64");
        let Expr::Binary { left, .. } = e5 else {
            panic!("expected Eq");
        };
        assert_eq!(
            *left,
            Expr::Binary {
                left: Box::new(Expr::Binary {
                    left: Box::new(Expr::Literal(PropertyValue::Int(2))),
                    op: BinaryOp::Pow,
                    right: Box::new(Expr::Literal(PropertyValue::Int(3))),
                }),
                op: BinaryOp::Pow,
                right: Box::new(Expr::Literal(PropertyValue::Int(2))),
            }
        );

        // Left-associative with unary minus on RHS: 2 ^ -3 ^ 2 ==> (2 ^ (-3)) ^ 2
        let e6 = parse_where_expr("2 ^ -3 ^ 2 > 0");
        let Expr::Binary { left, .. } = e6 else {
            panic!("expected Gt");
        };
        assert_eq!(
            *left,
            Expr::Binary {
                left: Box::new(Expr::Binary {
                    left: Box::new(Expr::Literal(PropertyValue::Int(2))),
                    op: BinaryOp::Pow,
                    right: Box::new(Expr::Unary {
                        op: UnaryOp::Neg,
                        expr: Box::new(Expr::Literal(PropertyValue::Int(3))),
                    }),
                }),
                op: BinaryOp::Pow,
                right: Box::new(Expr::Literal(PropertyValue::Int(2))),
            }
        );

        // 2 * -3 ^ 2  ==>  2 * (-(3 ^ 2))
        let e7 = parse_where_expr("2 * -3 ^ 2 = -18");
        let Expr::Binary { left, .. } = e7 else {
            panic!("expected Eq");
        };
        assert_eq!(
            *left,
            Expr::Binary {
                left: Box::new(Expr::Literal(PropertyValue::Int(2))),
                op: BinaryOp::Mul,
                right: Box::new(Expr::Unary {
                    op: UnaryOp::Neg,
                    expr: Box::new(Expr::Binary {
                        left: Box::new(Expr::Literal(PropertyValue::Int(3))),
                        op: BinaryOp::Pow,
                        right: Box::new(Expr::Literal(PropertyValue::Int(2))),
                    }),
                }),
            }
        );
    }

    #[test]
    fn parses_phase5_contextual_keywords_and_labels_function() {
        let query = parse_ok(
            "MATCH (n:Profile:Show {show: 1, profile: 'ok', types: [], labels: [], call: true}) \
             -[:CALL|RELATIONSHIP|TYPES]->(m:Labels) \
             WHERE n.show = 1 AND n.profile = 'ok' AND n.types = [] AND n.labels = [] \
               AND n.call = true AND n.foreach IS NULL AND n.indexes IS NULL \
               AND n.relationship IS NULL AND n.reduce IS NULL AND n.allShortestPaths IS NULL \
             RETURN labels(n) AS labels, LABELS(m) AS upper_labels, \
               n.reduce AS reduce, n.show AS show, n.profile AS profile, n.call AS call, \
               n.types AS types, n { .show, .profile, .types, .labels, .call, reduce: 42 }",
        );
        let Clause::Match { patterns, .. } = &query.clauses[0] else {
            panic!("expected MATCH");
        };
        assert_eq!(patterns[0].start.labels, vec!["Profile", "Show"]);
        assert_eq!(
            patterns[0].segments[0].0.rel_types,
            vec!["CALL", "RELATIONSHIP", "TYPES"]
        );
        assert_eq!(patterns[0].segments[0].1.labels, vec!["Labels"]);

        let Clause::Return(ret) = &query.clauses[1] else {
            panic!("expected RETURN");
        };
        assert_eq!(
            ret.items[0].expr,
            Expr::FunctionCall {
                name: "labels".to_owned(),
                distinct: false,
                args: vec![Expr::Variable("n".to_owned())],
            }
        );
        assert_eq!(ret.items[0].alias.as_deref(), Some("labels"));
        assert_eq!(
            ret.items[1].expr,
            Expr::FunctionCall {
                name: "LABELS".to_owned(),
                distinct: false,
                args: vec![Expr::Variable("m".to_owned())],
            }
        );
        assert_eq!(ret.items[2].alias.as_deref(), Some("reduce"));
        assert_eq!(ret.items[3].alias.as_deref(), Some("show"));
        assert_eq!(ret.items[4].alias.as_deref(), Some("profile"));
        assert_eq!(ret.items[5].alias.as_deref(), Some("call"));
        assert_eq!(ret.items[6].alias.as_deref(), Some("types"));
        assert!(matches!(
            &ret.items[7].expr,
            Expr::MapProjection { items, .. } if items.len() == 6
        ));

        let idx_q = parse_ok("CREATE INDEX show IF NOT EXISTS FOR (n:Profile) ON (n.types)");
        assert_eq!(
            idx_q.clauses,
            vec![Clause::CreateIndex {
                kind: IndexKind::Exact,
                name: Some("show".to_owned()),
                label: "Profile".to_owned(),
                property: "types".to_owned(),
                if_not_exists: true,
            }]
        );
    }

    #[test]
    fn reports_phase5_syntax_error_coordinates_and_depth_guards() {
        // EXPLAIN / PROFILE conflicts and bare PROFILE
        let (line, col, msg) = parse_err("EXPLAIN PROFILE MATCH (a) RETURN a");
        assert_eq!((line, col), (1, 9));
        assert!(msg.contains("cannot combine EXPLAIN and PROFILE"));

        let (line, col, msg) = parse_err("PROFILE EXPLAIN MATCH (a) RETURN a");
        assert_eq!((line, col), (1, 9));
        assert!(msg.contains("cannot combine EXPLAIN and PROFILE"));

        let (line, col, msg) = parse_err("EXPLAIN EXPLAIN MATCH (a) RETURN a");
        assert_eq!((line, col), (1, 9));
        assert!(msg.contains("duplicate EXPLAIN"));

        let (line, col, msg) = parse_err("PROFILE PROFILE MATCH (a) RETURN a");
        assert_eq!((line, col), (1, 9));
        assert!(msg.contains("duplicate PROFILE"));

        let (line, col, msg) = parse_err("PROFILE");
        assert_eq!((line, col), (1, 8));
        assert!(msg.contains("empty query"));

        let (line, col, msg) = parse_err("MATCH (a) RETURN a\nUNION PROFILE MATCH (b) RETURN b");
        assert_eq!((line, col), (2, 7));
        assert!(msg.contains("PROFILE"));

        // allShortestPaths errors
        let (line, col, msg) = parse_err("MATCH allShortestPaths((a)) RETURN a");
        assert_eq!((line, col), (1, 7));
        assert!(msg.contains("allShortestPaths() requires at least one relationship"));

        let (line, col, msg) = parse_err("CREATE allShortestPaths((a)-[:R]->(b))");
        assert_eq!((line, col), (1, 8));
        assert!(msg.contains("allShortestPaths() is not allowed in CREATE"));

        let (line, col, msg) = parse_err("MERGE allShortestPaths((a)-[:R]->(b))");
        assert_eq!((line, col), (1, 7));
        assert!(msg.contains("allShortestPaths() is not allowed in MERGE"));

        // SHOW errors
        let (line, col, msg) = parse_err("SHOW");
        assert_eq!((line, col), (1, 5));
        assert!(msg.contains("INDEXES, CONSTRAINTS, LABELS, RELATIONSHIP TYPES, or TRANSACTIONS"));

        let (line, col, msg) = parse_err("SHOW FOO");
        assert_eq!((line, col), (1, 6));
        assert!(msg.contains("INDEXES, CONSTRAINTS, LABELS, RELATIONSHIP TYPES, or TRANSACTIONS"));

        let (line, col, msg) = parse_err("SHOW RELATIONSHIP");
        assert_eq!((line, col), (1, 18));
        assert!(msg.contains("TYPES"));

        // FOREACH validation errors
        let (line, col, msg) = parse_err("FOREACH (x IN [1] | RETURN x)");
        assert_eq!((line, col), (1, 21));
        assert!(msg.contains("only updating clauses"));

        let (line, col, msg) = parse_err("FOREACH (x IN [1] |\n  MATCH (n) SET n.x = x)");
        assert_eq!((line, col), (2, 3));
        assert!(msg.contains("only updating clauses"));

        let (line, col, msg) = parse_err("FOREACH (x IN [1] | CREATE INDEX FOR (n:A) ON (n.b))");
        assert_eq!((line, col), (1, 21));
        assert!(msg.contains("CREATE INDEX is not allowed inside FOREACH"));

        let (line, col, msg) = parse_err("FOREACH (x IN [1] | )");
        assert_eq!((line, col), (1, 21));
        assert!(msg.contains("at least one updating clause"));

        // CALL subquery errors
        let (line, col, msg) = parse_err("CALL {}");
        assert_eq!((line, col), (1, 7));
        assert!(msg.contains("empty CALL subquery"));

        let (line, col, msg) = parse_err("CALL { MATCH (a) RETURN a");
        assert_eq!((line, col), (1, 26));
        assert!(msg.contains("expected '}'"));

        let (line, col, msg) = parse_err("CALL { MATCH (a) RETURN a; }");
        assert_eq!((line, col), (1, 26));
        assert!(msg.contains("expected '}'"));

        let (line, col, msg) = parse_err("CALL { EXPLAIN MATCH (a) RETURN a }");
        assert_eq!((line, col), (1, 8));
        assert!(msg.contains("EXPLAIN"));

        let (line, col, msg) = parse_err("CALL { MATCH (a) RETURN a UNION }");
        assert_eq!((line, col), (1, 33));
        assert!(msg.contains("UNION"));

        // REDUCE and MapProjection syntax errors
        let (line, col, msg) = parse_err("RETURN REDUCE(acc = 0, x IN xs)");
        assert_eq!((line, col), (1, 31));
        assert!(msg.contains("'|'"));

        let (line, col, msg) = parse_err("RETURN REDUCE(acc, x IN xs | acc)");
        assert_eq!((line, col), (1, 18));
        assert!(msg.contains("'='"));

        let (line, col, msg) = parse_err("RETURN p { . }");
        assert_eq!((line, col), (1, 14));
        assert!(msg.contains("property name or '*'"));

        let (line, col, msg) = parse_err("RETURN p { name }");
        assert_eq!((line, col), (1, 17));
        assert!(msg.contains("':'"));

        let (line, col, msg) = parse_err("RETURN p { .name");
        assert_eq!((line, col), (1, 17));
        assert!(msg.contains("'}'"));

        let (line, col, msg) = parse_err("RETURN labels");
        assert_eq!((line, col), (1, 8));
        assert!(msg.contains("LABELS"));

        // Depth guards across all Phase 5 recursive constructs
        let deep_reduce = format!(
            "RETURN {}0{}",
            "REDUCE(a = 0, x IN [1] | ".repeat(80),
            ")".repeat(80)
        );
        let (_line, _col, msg) = parse_err(&deep_reduce);
        assert!(msg.contains("maximum depth"));

        let deep_map_proj = format!("RETURN {}p{}", "p { k: ".repeat(80), " }".repeat(80));
        let (_line, _col, msg) = parse_err(&deep_map_proj);
        assert!(msg.contains("maximum depth"));

        let deep_call = format!("{}RETURN 1{}", "CALL { ".repeat(80), " }".repeat(80));
        let (_line, _col, msg) = parse_err(&deep_call);
        assert!(msg.contains("maximum depth"));

        let deep_foreach = format!(
            "{}SET a.x = 1{}",
            "FOREACH (x IN [1] | ".repeat(80),
            ")".repeat(80)
        );
        let (_line, _col, msg) = parse_err(&deep_foreach);
        assert!(msg.contains("maximum depth"));

        let deep_pow_rhs = format!("RETURN 2 ^ {}1", "-".repeat(80));
        let (_line, _col, msg) = parse_err(&deep_pow_rhs);
        assert!(msg.contains("maximum depth"));
    }

    #[test]
    fn parses_range_index_clauses() {
        let q1 = parse_ok("CREATE RANGE INDEX FOR (n:Person) ON (n.age)");
        assert_eq!(
            q1.clauses,
            vec![Clause::CreateIndex {
                kind: IndexKind::Range,
                name: None,
                label: "Person".to_owned(),
                property: "age".to_owned(),
                if_not_exists: false,
            }]
        );

        let q2 =
            parse_ok("create range index person_age_range IF NOT EXISTS FOR (n:Person) ON (n.age)");
        assert_eq!(
            q2.clauses,
            vec![Clause::CreateIndex {
                kind: IndexKind::Range,
                name: Some("person_age_range".to_owned()),
                label: "Person".to_owned(),
                property: "age".to_owned(),
                if_not_exists: true,
            }]
        );

        // Keyword as optional index name, label, and property preserves original casing.
        let q3 = parse_ok("CREATE RANGE INDEX range IF NOT EXISTS FOR (n:Range) ON (n.unique)");
        assert_eq!(
            q3.clauses,
            vec![Clause::CreateIndex {
                kind: IndexKind::Range,
                name: Some("range".to_owned()),
                label: "Range".to_owned(),
                property: "unique".to_owned(),
                if_not_exists: true,
            }]
        );

        let q4 = parse_ok("DROP RANGE INDEX FOR (n:Person) ON (n.age)");
        assert_eq!(
            q4.clauses,
            vec![Clause::DropIndex {
                kind: IndexKind::Range,
                label: "Person".to_owned(),
                property: "age".to_owned(),
                if_exists: false,
            }]
        );

        let q5 = parse_ok("drop range index person_age_range IF EXISTS FOR (n:Person) ON (n.age)");
        assert_eq!(
            q5.clauses,
            vec![Clause::DropIndex {
                kind: IndexKind::Range,
                label: "Person".to_owned(),
                property: "age".to_owned(),
                if_exists: true,
            }]
        );
    }

    #[test]
    fn parses_create_drop_and_show_constraints() {
        let q1 = parse_ok("CREATE CONSTRAINT FOR (n:Person) REQUIRE n.email IS UNIQUE");
        assert_eq!(
            q1.clauses,
            vec![Clause::CreateConstraint {
                label: "Person".to_owned(),
                property: "email".to_owned(),
                if_not_exists: false,
            }]
        );

        let q2 = parse_ok(
            "CREATE CONSTRAINT person_email_uniq IF NOT EXISTS FOR (n:Person) REQUIRE n.email IS UNIQUE",
        );
        assert_eq!(
            q2.clauses,
            vec![Clause::CreateConstraint {
                label: "Person".to_owned(),
                property: "email".to_owned(),
                if_not_exists: true,
            }]
        );

        // Parenthesized REQUIRE (n.prop) IS UNIQUE and contextual keyword names.
        let q3 = parse_ok(
            "create constraint unique if not exists for (n:Range) require (n.constraint) is unique",
        );
        assert_eq!(
            q3.clauses,
            vec![Clause::CreateConstraint {
                label: "Range".to_owned(),
                property: "constraint".to_owned(),
                if_not_exists: true,
            }]
        );

        let q4 = parse_ok("DROP CONSTRAINT FOR (n:Person) REQUIRE n.email IS UNIQUE");
        assert_eq!(
            q4.clauses,
            vec![Clause::DropConstraint {
                label: "Person".to_owned(),
                property: "email".to_owned(),
                if_exists: false,
            }]
        );

        let q5 = parse_ok(
            "DROP CONSTRAINT person_email_uniq IF EXISTS FOR (n:Person) REQUIRE (n.email) IS UNIQUE",
        );
        assert_eq!(
            q5.clauses,
            vec![Clause::DropConstraint {
                label: "Person".to_owned(),
                property: "email".to_owned(),
                if_exists: true,
            }]
        );

        // DROP CONSTRAINT ... ON (n.prop) shorthand.
        let q6 = parse_ok("DROP CONSTRAINT IF EXISTS FOR (n:Person) ON (n.email)");
        assert_eq!(
            q6.clauses,
            vec![Clause::DropConstraint {
                label: "Person".to_owned(),
                property: "email".to_owned(),
                if_exists: true,
            }]
        );

        let q7 = parse_ok("DROP CONSTRAINT uniq_email FOR (n:Person) ON (n.email)");
        assert_eq!(
            q7.clauses,
            vec![Clause::DropConstraint {
                label: "Person".to_owned(),
                property: "email".to_owned(),
                if_exists: false,
            }]
        );

        let q8 = parse_ok("SHOW CONSTRAINTS");
        assert_eq!(q8.clauses, vec![Clause::Show(ShowKind::Constraints)]);

        let q9 = parse_ok("EXPLAIN show constraints;");
        assert!(q9.explain);
        assert_eq!(q9.clauses, vec![Clause::Show(ShowKind::Constraints)]);

        let q10 = parse_ok("PROFILE SHOW CONSTRAINTS");
        assert!(q10.profile);
        assert_eq!(q10.clauses, vec![Clause::Show(ShowKind::Constraints)]);
    }

    #[test]
    fn parses_call_procedures_with_yield_and_where() {
        let q1 = parse_ok(
            "CALL algo.pageRank('Person', 'KNOWS', 10, 0.85) \
             YIELD node, score AS pr \
             WHERE pr > 0.1 \
             RETURN node, pr",
        );
        assert_eq!(q1.clauses.len(), 2);
        assert_eq!(
            q1.clauses[0],
            Clause::CallProcedure {
                name: "algo.pageRank".to_owned(),
                args: vec![
                    Expr::Literal(PropertyValue::String("Person".to_owned())),
                    Expr::Literal(PropertyValue::String("KNOWS".to_owned())),
                    Expr::Literal(PropertyValue::Int(10)),
                    Expr::Literal(PropertyValue::Float(0.85)),
                ],
                yield_items: vec![
                    YieldItem {
                        name: "node".to_owned(),
                        alias: None,
                    },
                    YieldItem {
                        name: "score".to_owned(),
                        alias: Some("pr".to_owned()),
                    },
                ],
                yield_all: false,
                where_clause: Some(Expr::Binary {
                    left: Box::new(Expr::Variable("pr".to_owned())),
                    op: BinaryOp::Gt,
                    right: Box::new(Expr::Literal(PropertyValue::Float(0.1))),
                }),
            }
        );
        assert!(matches!(q1.clauses[1], Clause::Return(_)));

        let q2 = parse_ok("CALL db.stats() YIELD *");
        assert_eq!(
            q2.clauses,
            vec![Clause::CallProcedure {
                name: "db.stats".to_owned(),
                args: Vec::new(),
                yield_items: Vec::new(),
                yield_all: true,
                where_clause: None,
            }]
        );

        let q3 = parse_ok("CALL db.stats() YIELD * WHERE nodeCount > 0 RETURN nodeCount");
        assert_eq!(q3.clauses.len(), 2);
        assert!(matches!(
            &q3.clauses[0],
            Clause::CallProcedure {
                name,
                yield_all: true,
                yield_items,
                where_clause: Some(_),
                ..
            } if name == "db.stats" && yield_items.is_empty()
        ));

        // Contextual keywords in procedure segments (`labels`, `indexes`, `constraints`, `types`, `range`, `count`).
        let q4 = parse_ok("CALL db.labels()");
        assert_eq!(
            q4.clauses,
            vec![Clause::CallProcedure {
                name: "db.labels".to_owned(),
                args: Vec::new(),
                yield_items: Vec::new(),
                yield_all: false,
                where_clause: None,
            }]
        );

        let q5 = parse_ok(
            "CALL db.indexes() YIELD label, property, range AS is_range RETURN label, is_range",
        );
        assert!(matches!(
            &q5.clauses[0],
            Clause::CallProcedure {
                name,
                yield_items,
                yield_all: false,
                ..
            } if name == "db.indexes"
                && yield_items.len() == 3
                && yield_items[2]
                    == YieldItem {
                        name: "range".to_owned(),
                        alias: Some("is_range".to_owned()),
                    }
        ));

        let q6 = parse_ok(
            "CALL db.constraints() YIELD constraint, unique AS uniq \
             CALL db.relationship.types() \
             CALL algo.range($lo, $hi) YIELD count \
             CALL topLevelProc()",
        );
        assert_eq!(q6.clauses.len(), 4);
        assert!(
            matches!(&q6.clauses[0], Clause::CallProcedure { name, .. } if name == "db.constraints")
        );
        assert!(
            matches!(&q6.clauses[1], Clause::CallProcedure { name, .. } if name == "db.relationship.types")
        );
        assert!(
            matches!(&q6.clauses[2], Clause::CallProcedure { name, args, .. } if name == "algo.range" && args.len() == 2)
        );
        assert!(
            matches!(&q6.clauses[3], Clause::CallProcedure { name, args, .. } if name == "topLevelProc" && args.is_empty())
        );

        // Procedure call nested inside a CALL { ... } subquery.
        let q7 = parse_ok("CALL { CALL db.labels() YIELD label RETURN label } RETURN label");
        assert_eq!(q7.clauses.len(), 2);
        let Clause::CallSubquery(sub) = &q7.clauses[0] else {
            panic!("expected CallSubquery");
        };
        assert!(
            matches!(&sub.clauses[0], Clause::CallProcedure { name, .. } if name == "db.labels")
        );
    }

    #[test]
    fn parses_neo4j5_subquery_expressions_exists_count_collect() {
        // EXISTS { MATCH ... }
        let e1 = parse_where_expr("EXISTS { MATCH (a)-[:KNOWS]->(b) WHERE b.age > 20 }");
        let Expr::ExistsSubquery(q) = e1 else {
            panic!("expected ExistsSubquery");
        };
        assert!(!q.explain && !q.profile && q.union.is_none());
        assert_eq!(q.clauses.len(), 1);
        assert!(matches!(
            &q.clauses[0],
            Clause::Match {
                optional: false,
                patterns,
                where_clause: Some(_),
            } if patterns.len() == 1 && patterns[0].segments.len() == 1
        ));

        // EXISTS { (a)-[:KNOWS]->(b) WHERE ... } pattern shorthand wrapped as Match
        let e2 = parse_where_expr("EXISTS { (a)-[:KNOWS]->(b) WHERE b.active = true }");
        let Expr::ExistsSubquery(q) = e2 else {
            panic!("expected ExistsSubquery");
        };
        assert_eq!(q.clauses.len(), 1);
        assert!(matches!(
            &q.clauses[0],
            Clause::Match {
                optional: false,
                patterns,
                where_clause: Some(_),
            } if patterns.len() == 1 && patterns[0].segments.len() == 1
        ));

        // EXISTS pattern shorthand without WHERE, multi-pattern, and path variable
        let e3 = parse_where_expr(
            "exists { (a)-[:A]->(b), (b)-[:B]->(c) } AND EXISTS { p = (a)-[:R*1..3]->(b) WHERE length(p) > 1 }",
        );
        assert!(matches!(
            e3,
            Expr::Binary {
                left,
                op: BinaryOp::And,
                right,
            } if matches!(left.as_ref(), Expr::ExistsSubquery(q)
                    if matches!(&q.clauses[0], Clause::Match { patterns, where_clause: None, .. } if patterns.len() == 2))
                && matches!(right.as_ref(), Expr::ExistsSubquery(q)
                    if matches!(&q.clauses[0], Clause::Match { patterns, where_clause: Some(_), .. }
                        if patterns[0].path_var.as_deref() == Some("p")))
        ));

        // COUNT { (a)-[:R]->() } and COUNT { MATCH ... UNION ALL ... }
        let q_cnt = parse_ok(
            "MATCH (a:Person) \
             WHERE COUNT { (a)-[:KNOWS]->() } > 2 \
             RETURN COUNT { (a)-[:KNOWS]->(b) WHERE b.age > 25 } AS adults, \
                    count { MATCH (a)-[:A]->(x) RETURN x UNION ALL MATCH (a)-[:B]->(x) RETURN x } AS combined, \
                    COUNT(*) AS total, COUNT(DISTINCT a.city) AS cities",
        );
        let Clause::Match {
            where_clause:
                Some(Expr::Binary {
                    left,
                    op: BinaryOp::Gt,
                    ..
                }),
            ..
        } = &q_cnt.clauses[0]
        else {
            panic!("expected MATCH with COUNT subquery predicate");
        };
        assert!(matches!(
            left.as_ref(),
            Expr::CountSubquery(q)
                if matches!(&q.clauses[0], Clause::Match { optional: false, patterns, where_clause: None } if patterns[0].segments.len() == 1)
        ));
        let Clause::Return(ret) = &q_cnt.clauses[1] else {
            panic!("expected RETURN");
        };
        assert!(matches!(
            &ret.items[0].expr,
            Expr::CountSubquery(q)
                if matches!(&q.clauses[0], Clause::Match { where_clause: Some(_), .. })
        ));
        assert!(matches!(
            &ret.items[1].expr,
            Expr::CountSubquery(q) if q.union.as_deref().is_some_and(|u| u.all)
        ));
        // COUNT(*) and COUNT(DISTINCT ...) remain untouched.
        assert_eq!(ret.items[2].expr, Expr::CountStar);
        assert!(matches!(
            &ret.items[3].expr,
            Expr::FunctionCall { name, distinct: true, args } if name == "COUNT" && args.len() == 1
        ));

        // COLLECT { MATCH ... RETURN ... } + postfix index + COLLECT(DISTINCT ...) untouched.
        let q_col = parse_ok(
            "MATCH (a:Person) \
             RETURN COLLECT { MATCH (a)-[:KNOWS]->(b) WHERE b.active = true RETURN b.name ORDER BY b.name LIMIT 5 } AS top_friends, \
                    collect { MATCH (a)-[:A]->(x) RETURN x.id UNION MATCH (a)-[:B]->(x) RETURN x.id }[0] AS first_id, \
                    COLLECT(DISTINCT a.name) AS all_names, \
                    a { .name, deg: COUNT { (a)-[:KNOWS]->() } }, \
                    [x IN xs WHERE COUNT { (x)-[:R]->() } > 0 | x], \
                    `count` { .name }",
        );
        let Clause::Return(ret) = &q_col.clauses[1] else {
            panic!("expected RETURN");
        };
        assert!(matches!(
            &ret.items[0].expr,
            Expr::CollectSubquery(q) if q.clauses.len() == 2 && matches!(q.clauses[1], Clause::Return(_))
        ));
        assert!(matches!(
            &ret.items[1].expr,
            Expr::Index { expr, .. }
                if matches!(expr.as_ref(), Expr::CollectSubquery(q) if q.union.is_some())
        ));
        assert!(matches!(
            &ret.items[2].expr,
            Expr::FunctionCall { name, distinct: true, args } if name == "COLLECT" && args.len() == 1
        ));
        assert!(matches!(
            &ret.items[3].expr,
            Expr::MapProjection { items, .. } if items.len() == 2
        ));
        assert!(matches!(
            &ret.items[4].expr,
            Expr::ListComprehension {
                filter: Some(_),
                map: Some(_),
                ..
            }
        ));
        // Backtick-escaped `count` { .name } still parses as MapProjection on variable `count`.
        assert!(matches!(
            &ret.items[5].expr,
            Expr::MapProjection { expr, items }
                if **expr == Expr::Variable("count".to_owned()) && items.len() == 1
        ));

        // Bare variables named `count` and `collect` still work cleanly.
        let q_vars = parse_ok(
            "MATCH (n) WITH count(n) AS count, collect(n.name) AS collect RETURN count + 1, collect",
        );
        assert_eq!(q_vars.clauses.len(), 3);
        let Clause::Return(ret_vars) = &q_vars.clauses[2] else {
            panic!("expected RETURN");
        };
        assert!(matches!(
            &ret_vars.items[0].expr,
            Expr::Binary { left, op: BinaryOp::Add, .. }
                if **left == Expr::Variable("count".to_owned())
        ));
        assert_eq!(ret_vars.items[1].expr, Expr::Variable("collect".to_owned()));
    }

    #[test]
    fn parses_phase6_contextual_keywords_and_range_function() {
        let q = parse_ok(
            "UNWIND range(1, 5) AS x \
             MATCH (n:Range:Unique:Yield {range: 1, unique: true, yield: 'y', require: 2, constraint: 'c', constraints: []}) \
             -[:RANGE|UNIQUE|YIELD|REQUIRE|CONSTRAINT|CONSTRAINTS]->(m:Require) \
             WHERE n.range = 1 AND n.unique = true AND n.yield = 'y' AND n.require = 2 \
               AND n.constraint = 'c' AND n.constraints = [] \
             RETURN range(1, 10) AS range, RANGE(0, 6, 2) AS upper_range, \
                    [k IN Range(1, 4) WHERE k > 1 | k * 2] AS mapped, \
                    n.unique AS unique, n.yield AS yield, n.require AS require, \
                    n.constraint AS constraint, n.constraints AS constraints, \
                    n { .range, .unique, .yield, .require, .constraint, constraints: $constraints }, \
                    $range, $unique, $yield, $require, $constraint",
        );
        assert_eq!(q.clauses.len(), 3);

        // UNWIND range(1, 5) AS x
        assert_eq!(
            q.clauses[0],
            Clause::Unwind {
                expr: Expr::FunctionCall {
                    name: "range".to_owned(),
                    distinct: false,
                    args: vec![
                        Expr::Literal(PropertyValue::Int(1)),
                        Expr::Literal(PropertyValue::Int(5)),
                    ],
                },
                alias: "x".to_owned(),
            }
        );

        let Clause::Match { patterns, .. } = &q.clauses[1] else {
            panic!("expected MATCH");
        };
        assert_eq!(patterns[0].start.labels, vec!["Range", "Unique", "Yield"]);
        assert_eq!(
            patterns[0].segments[0].0.rel_types,
            vec![
                "RANGE",
                "UNIQUE",
                "YIELD",
                "REQUIRE",
                "CONSTRAINT",
                "CONSTRAINTS"
            ]
        );
        assert_eq!(patterns[0].segments[0].1.labels, vec!["Require"]);

        let Clause::Return(ret) = &q.clauses[2] else {
            panic!("expected RETURN");
        };
        assert_eq!(
            ret.items[0].expr,
            Expr::FunctionCall {
                name: "range".to_owned(),
                distinct: false,
                args: vec![
                    Expr::Literal(PropertyValue::Int(1)),
                    Expr::Literal(PropertyValue::Int(10)),
                ],
            }
        );
        assert_eq!(ret.items[0].alias.as_deref(), Some("range"));
        assert_eq!(
            ret.items[1].expr,
            Expr::FunctionCall {
                name: "RANGE".to_owned(),
                distinct: false,
                args: vec![
                    Expr::Literal(PropertyValue::Int(0)),
                    Expr::Literal(PropertyValue::Int(6)),
                    Expr::Literal(PropertyValue::Int(2)),
                ],
            }
        );
        assert!(matches!(
            &ret.items[2].expr,
            Expr::ListComprehension { list, .. }
                if matches!(list.as_ref(), Expr::FunctionCall { name, .. } if name == "Range")
        ));
        assert_eq!(ret.items[3].alias.as_deref(), Some("unique"));
        assert_eq!(ret.items[4].alias.as_deref(), Some("yield"));
        assert_eq!(ret.items[5].alias.as_deref(), Some("require"));
        assert_eq!(ret.items[6].alias.as_deref(), Some("constraint"));
        assert_eq!(ret.items[7].alias.as_deref(), Some("constraints"));
        assert!(matches!(
            &ret.items[8].expr,
            Expr::MapProjection { items, .. } if items.len() == 6
        ));
        assert_eq!(ret.items[9].expr, Expr::Parameter("range".to_owned()));
        assert_eq!(ret.items[10].expr, Expr::Parameter("unique".to_owned()));
        assert_eq!(ret.items[11].expr, Expr::Parameter("yield".to_owned()));
        assert_eq!(ret.items[12].expr, Expr::Parameter("require".to_owned()));
        assert_eq!(ret.items[13].expr, Expr::Parameter("constraint".to_owned()));
    }

    #[test]
    fn reports_phase6_syntax_error_coordinates_and_depth_guards() {
        // Range index & DROP errors
        let (line, col, msg) = parse_err("CREATE RANGE FOO");
        assert_eq!((line, col), (1, 14));
        assert!(msg.contains("INDEX"));

        let (line, col, msg) = parse_err("DROP RANGE FOO");
        assert_eq!((line, col), (1, 12));
        assert!(msg.contains("INDEX"));

        let (line, col, msg) = parse_err("DROP FOO");
        assert_eq!((line, col), (1, 6));
        assert!(msg.contains("INDEX, RANGE INDEX, or CONSTRAINT"));

        // Constraint errors
        let (line, col, msg) =
            parse_err("CREATE CONSTRAINT FOR (n:Person) REQUIRE m.email IS UNIQUE");
        assert_eq!((line, col), (1, 42));
        assert!(msg.contains("must match FOR variable"));

        let (line, col, msg) =
            parse_err("CREATE CONSTRAINT FOR (n:Person) REQUIRE (m.email) IS UNIQUE");
        assert_eq!((line, col), (1, 43));
        assert!(msg.contains("must match FOR variable"));

        let (line, col, msg) = parse_err("DROP CONSTRAINT FOR (n:Person) ON (m.email)");
        assert_eq!((line, col), (1, 36));
        assert!(msg.contains("must match FOR variable"));

        let (line, col, msg) = parse_err("CREATE CONSTRAINT FOR (n:Person) REQUIRE n.email");
        assert_eq!((line, col), (1, 49));
        assert!(msg.contains("IS"));

        let (line, col, msg) =
            parse_err("CREATE CONSTRAINT FOR (n:Person) REQUIRE n.email IS NULL");
        assert_eq!((line, col), (1, 53));
        assert!(msg.contains("UNIQUE"));

        let (line, col, msg) = parse_err("CREATE CONSTRAINT FOR (n:Person) ON (n.email)");
        assert_eq!((line, col), (1, 34));
        assert!(msg.contains("REQUIRE"));

        let (line, col, msg) =
            parse_err("CREATE CONSTRAINT IF EXISTS FOR (n:Person) REQUIRE n.email IS UNIQUE");
        assert_eq!((line, col), (1, 22));
        assert!(msg.contains("NOT"));

        let (line, col, msg) =
            parse_err("DROP CONSTRAINT IF NOT EXISTS FOR (n:Person) REQUIRE n.email IS UNIQUE");
        assert_eq!((line, col), (1, 20));
        assert!(msg.contains("EXISTS"));

        let (line, col, msg) = parse_err("DROP CONSTRAINT FOR (n:Person) FOO");
        assert_eq!((line, col), (1, 32));
        assert!(msg.contains("REQUIRE or ON"));

        // FOREACH rejecting CREATE RANGE INDEX & CREATE CONSTRAINT
        let (line, col, msg) =
            parse_err("FOREACH (x IN [1] | CREATE RANGE INDEX FOR (n:A) ON (n.b))");
        assert_eq!((line, col), (1, 21));
        assert!(msg.contains("CREATE RANGE INDEX is not allowed inside FOREACH"));

        let (line, col, msg) =
            parse_err("FOREACH (x IN [1] | CREATE CONSTRAINT FOR (n:A) REQUIRE n.b IS UNIQUE)");
        assert_eq!((line, col), (1, 21));
        assert!(msg.contains("CREATE CONSTRAINT is not allowed inside FOREACH"));

        // CALL procedure errors
        let (line, col, msg) = parse_err("CALL");
        assert_eq!((line, col), (1, 5));
        assert!(msg.contains("procedure name or '{'"));

        let (line, col, msg) = parse_err("CALL db.labels");
        assert_eq!((line, col), (1, 15));
        assert!(msg.contains("expected '('"));

        let (line, col, msg) = parse_err("CALL db.()");
        assert_eq!((line, col), (1, 9));
        assert!(msg.contains("procedure name segment"));

        let (line, col, msg) = parse_err("CALL db.stats() YIELD *, a");
        assert_eq!((line, col), (1, 24));
        assert!(msg.contains("cannot combine 'YIELD *'"));

        let (line, col, msg) = parse_err("CALL db.stats() YIELD");
        assert_eq!((line, col), (1, 22));
        assert!(msg.contains("column name in YIELD"));

        let (line, col, msg) = parse_err("CALL db.stats() YIELD WHERE x > 1");
        assert_eq!((line, col), (1, 23));
        assert!(msg.contains("YIELD"));

        let (line, col, msg) = parse_err("CALL db.stats() WHERE x > 1");
        assert_eq!((line, col), (1, 17));
        assert!(msg.contains("CALL ... YIELD"));

        // Subquery expression errors (empty, EXPLAIN/PROFILE inside block, invalid shorthand)
        let (line, col, msg) = parse_err("RETURN EXISTS {}");
        assert_eq!((line, col), (1, 16));
        assert!(msg.contains("empty EXISTS subquery"));

        let (line, col, msg) = parse_err("RETURN COUNT {}");
        assert_eq!((line, col), (1, 15));
        assert!(msg.contains("empty COUNT subquery"));

        let (line, col, msg) = parse_err("RETURN COLLECT {}");
        assert_eq!((line, col), (1, 17));
        assert!(msg.contains("empty COLLECT subquery"));

        let (line, col, msg) = parse_err("RETURN COLLECT { (a)-[:R]->(b) }");
        assert_eq!((line, col), (1, 18));
        assert!(msg.contains("expected clause"));

        let (line, col, msg) = parse_err("RETURN EXISTS 1");
        assert_eq!((line, col), (1, 15));
        assert!(msg.contains("expected '(' or '{' after EXISTS"));

        let (line, col, msg) = parse_err("RETURN EXISTS { EXPLAIN MATCH (a) RETURN a }");
        assert_eq!((line, col), (1, 17));
        assert!(msg.contains("EXPLAIN"));

        let (line, col, msg) = parse_err("RETURN COUNT { PROFILE MATCH (a) RETURN a }");
        assert_eq!((line, col), (1, 16));
        assert!(msg.contains("PROFILE"));

        let (line, col, msg) = parse_err("RETURN COLLECT { EXPLAIN MATCH (a) RETURN a }");
        assert_eq!((line, col), (1, 18));
        assert!(msg.contains("EXPLAIN"));

        let (line, col, msg) = parse_err("RETURN EXISTS { (a)-[:R]->(b) RETURN b }");
        assert_eq!((line, col), (1, 31));
        assert!(msg.contains("expected '}'"));

        let (line, col, msg) = parse_err("RETURN range");
        assert_eq!((line, col), (1, 8));
        assert!(msg.contains("RANGE"));

        // Depth guards (MAX_EXPR_DEPTH = 64) across Phase 6 constructs
        let deep_exists_sub = format!(
            "RETURN {}true{}",
            "EXISTS { MATCH (a) WHERE ".repeat(80),
            " }".repeat(80)
        );
        let (_line, _col, msg) = parse_err(&deep_exists_sub);
        assert!(msg.contains("maximum depth"));

        let deep_exists_pat_sub = format!(
            "RETURN {}true{}",
            "EXISTS { (a) WHERE ".repeat(80),
            " }".repeat(80)
        );
        let (_line, _col, msg) = parse_err(&deep_exists_pat_sub);
        assert!(msg.contains("maximum depth"));

        let deep_count_sub = format!(
            "RETURN {}0{}",
            "COUNT { (a) WHERE ".repeat(80),
            " > 0 }".repeat(80)
        );
        let (_line, _col, msg) = parse_err(&deep_count_sub);
        assert!(msg.contains("maximum depth"));

        let deep_collect_sub = format!(
            "RETURN {}1{}",
            "COLLECT { RETURN ".repeat(80),
            " }".repeat(80)
        );
        let (_line, _col, msg) = parse_err(&deep_collect_sub);
        assert!(msg.contains("maximum depth"));

        let deep_call_proc_in_sub =
            format!("{}CALL db.stats(){}", "CALL { ".repeat(65), " }".repeat(65));
        let (_line, _col, msg) = parse_err(&deep_call_proc_in_sub);
        assert!(msg.contains("maximum depth"));

        let deep_call_proc_args = format!("CALL db.foo({}1{})", "(".repeat(80), ")".repeat(80));
        let (_line, _col, msg) = parse_err(&deep_call_proc_args);
        assert!(msg.contains("maximum depth"));
    }

    #[test]
    fn parses_phase7_transaction_clauses_and_contextual_keyword_casing() {
        assert_eq!(parse_ok("BEGIN").clauses, vec![Clause::BeginTransaction]);
        assert_eq!(
            parse_ok("begin transaction;").clauses,
            vec![Clause::BeginTransaction]
        );
        assert_eq!(parse_ok("COMMIT").clauses, vec![Clause::CommitTransaction]);
        assert_eq!(
            parse_ok("COMMIT TRANSACTION").clauses,
            vec![Clause::CommitTransaction]
        );
        assert_eq!(
            parse_ok("ROLLBACK").clauses,
            vec![Clause::RollbackTransaction]
        );
        assert_eq!(
            parse_ok("rollback Transaction;").clauses,
            vec![Clause::RollbackTransaction]
        );

        // Contextual keyword property names preserve exact casing.
        let q =
            parse_ok("MATCH (n:Transaction) RETURN n.begin, n.Commit, n.rollback, n.transaction");
        assert_eq!(q.clauses.len(), 2);
        match &q.clauses[0] {
            Clause::Match { patterns, .. } => {
                assert_eq!(patterns[0].start.labels, vec!["Transaction".to_owned()]);
            }
            other => panic!("expected Match clause, got {other:?}"),
        }
        match &q.clauses[1] {
            Clause::Return(ret) => {
                let keys: Vec<&str> = ret
                    .items
                    .iter()
                    .map(|item| match &item.expr {
                        Expr::Property { key, .. } => key.as_str(),
                        other => panic!("expected property expr, got {other:?}"),
                    })
                    .collect();
                assert_eq!(keys, vec!["begin", "Commit", "rollback", "transaction"]);
            }
            other => panic!("expected Return clause, got {other:?}"),
        }

        // Reject transaction control inside FOREACH and inside EXISTS/COUNT/COLLECT/CALL subqueries.
        for bad in [
            "FOREACH (x IN [1] | BEGIN)",
            "FOREACH (x IN [1] | COMMIT)",
            "FOREACH (x IN [1] | ROLLBACK)",
            "RETURN EXISTS { BEGIN }",
            "RETURN EXISTS { COMMIT TRANSACTION }",
            "RETURN COUNT { ROLLBACK }",
            "RETURN COLLECT { BEGIN TRANSACTION }",
            "CALL { BEGIN }",
            "CALL { ROLLBACK TRANSACTION }",
        ] {
            let (_line, _col, msg) = parse_err(bad);
            assert!(
                msg.contains("FOREACH") || msg.contains("transaction control"),
                "unexpected error for {bad:?}: {msg}"
            );
        }
    }

    #[test]
    fn parses_phase10_namespaced_functions_and_label_disjunctions() {
        // Dotted / namespaced function calls (including keyword segments like `create`, `set`, `all`).
        let q = parse_ok(
            "RETURN apoc.coll.toSet([1, 1, 2]), \
             apoc.text.split('a,b', ','), \
             elc.entity.isActiveAtTime(n, $h, $t), \
             com.siemens.gemini.procedure.generateUUIDFromAttributes(a, b), \
             n.prop.sub",
        );
        let Clause::Return(ret) = &q.clauses[0] else {
            panic!("expected RETURN");
        };
        assert_eq!(ret.items.len(), 5);
        assert!(matches!(
            &ret.items[0].expr,
            Expr::FunctionCall { name, args, .. } if name == "apoc.coll.toSet" && args.len() == 1
        ));
        assert!(matches!(
            &ret.items[1].expr,
            Expr::FunctionCall { name, args, .. } if name == "apoc.text.split" && args.len() == 2
        ));
        assert!(matches!(
            &ret.items[2].expr,
            Expr::FunctionCall { name, args, .. } if name == "elc.entity.isActiveAtTime" && args.len() == 3
        ));
        assert!(matches!(
            &ret.items[3].expr,
            Expr::FunctionCall { name, args, .. }
                if name == "com.siemens.gemini.procedure.generateUUIDFromAttributes" && args.len() == 2
        ));
        // Property chain without `(` stays nested Property.
        assert!(matches!(
            &ret.items[4].expr,
            Expr::Property { key, .. } if key == "sub"
        ));

        // Node pattern label disjunctions (`:A|B`, `:A|:B|C`, `:Base:A|B`) and predicate disjunctions (`n:A|B`).
        let q2 = parse_ok(
            "MATCH (n:Switch|Breaker:Active) WHERE n:Switch|Disconnector RETURN n.`cim:Switch.normalOpen`",
        );
        let Clause::Match {
            patterns,
            where_clause,
            ..
        } = &q2.clauses[0]
        else {
            panic!("expected MATCH");
        };
        assert_eq!(patterns[0].start.labels, vec!["Active".to_owned()]);
        assert_eq!(
            patterns[0].start.label_disjunctions,
            vec![vec!["Switch".to_owned(), "Breaker".to_owned()]]
        );
        assert!(matches!(
            where_clause,
            Some(Expr::Binary {
                op: BinaryOp::Or,
                ..
            })
        ));

        // Reject label disjunctions in CREATE and MERGE.
        for bad in [
            "CREATE (n:Switch|Breaker)",
            "MERGE (n:Switch|Breaker {id: '1'})",
        ] {
            let (_line, _col, msg) = parse_err(bad);
            assert!(msg.contains("label disjunction"), "unexpected error: {msg}");
        }
    }

    #[test]
    fn parses_phase11_named_indexes_show_and_terminate_transactions() {
        let q1 = parse_ok("CREATE INDEX idx_sw IF NOT EXISTS FOR (n:Switch) ON (n.mRID)");
        assert!(matches!(
            &q1.clauses[0],
            Clause::CreateIndex {
                kind: IndexKind::Exact,
                name: Some(name),
                label,
                property,
                if_not_exists: true,
            } if name == "idx_sw" && label == "Switch" && property == "mRID"
        ));

        let q2 = parse_ok("DROP INDEX idx_sw IF EXISTS");
        assert!(matches!(
            &q2.clauses[0],
            Clause::DropNamedIndex {
                name,
                if_exists: true,
            } if name == "idx_sw"
        ));

        let q3 = parse_ok(
            "SHOW TRANSACTIONS 'tx-1' YIELD transactionId, status WHERE status = 'Running'",
        );
        assert!(matches!(
            &q3.clauses[0],
            Clause::ShowTransactions {
                ids,
                yield_items,
                yield_all: false,
                where_clause: Some(_),
            } if ids.len() == 1 && yield_items.len() == 2
        ));

        let q4 = parse_ok("TERMINATE TRANSACTIONS 'tx-1', 'tx-2' YIELD *");
        assert!(matches!(
            &q4.clauses[0],
            Clause::TerminateTransactions {
                ids,
                yield_all: true,
                ..
            } if ids.len() == 2
        ));
    }
}
