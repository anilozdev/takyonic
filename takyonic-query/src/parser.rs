//! Arena-allocated Pratt parser for TQL.

use takyonic_core::{ArenaRef, FieldType, QueryArena, SchemaMode};

use crate::ast::{
    parse_interval, AggFunc, AlterAction, Assignment, BinaryOp, ConflictAction, CopyDirection,
    CopyFormat, CopyOptions, CopySpec, Cte, Expr, ExprId, ExtendedExpr, FieldDef, FrameBound,
    IndexKind, IsolationLevel, JoinClause, JoinKind, ListId, OnConflictClause, OrderTerm,
    Projection, RecordIdLit, SetOpKind, SetScope, Source, Statement, StatementKind, StmtId,
    SubqueryKind, TableRef, UnaryOp, WindowFrame, WindowFunc, WindowOrder,
};
use crate::error::{QueryError, Result};
use crate::lexer::{Lexer, Span, Token, TokenKind};

/// Maximum nesting depth of expression parsing. Deeply nested parentheses,
/// unary operators, chained binary operators, `TIME_BUCKET`, and window
/// arguments all consume one level, so adversarial input returns a structured
/// syntax error instead of overflowing the thread stack.
pub const MAX_PARSE_DEPTH: u16 = 64;

/// Pratt parser producing arena-resident AST nodes.
pub struct PrattParser<'a> {
    source: &'a str,
    tokens: Vec<Token<'a>>,
    pos: usize,
    arena: &'a mut QueryArena,
    depth: u16,
}

impl<'a> PrattParser<'a> {
    /// Lexes `source` and creates a parser using `arena` for every AST node.
    pub fn new(source: &'a str, arena: &'a mut QueryArena) -> Result<Self> {
        Ok(Self {
            source,
            tokens: Lexer::new(source).tokenize()?,
            pos: 0,
            arena,
            depth: 0,
        })
    }

    /// Parses exactly one statement and requires end of input afterwards.
    pub fn parse(mut self) -> Result<StmtId> {
        let statement = self.parse_statement()?;
        self.expect_token(TokenKind::Eof, "expected end of statement")?;
        Ok(statement)
    }

    fn alloc<T: 'static>(&mut self, value: T) -> ArenaRef<T> {
        self.arena.alloc(value)
    }

    fn alloc_list<T: 'static>(&mut self, values: Vec<T>) -> ListId<T> {
        self.alloc(values)
    }

    fn peek(&self) -> TokenKind {
        self.tokens
            .get(self.pos)
            .map_or(TokenKind::Eof, |token| token.kind)
    }

    fn peek_at(&self, offset: usize) -> TokenKind {
        self.tokens
            .get(self.pos + offset)
            .map_or(TokenKind::Eof, |token| token.kind)
    }

    fn peek_token(&self) -> Token<'a> {
        self.tokens.get(self.pos).copied().unwrap_or(Token {
            kind: TokenKind::Eof,
            text: "",
            span: Span::default(),
        })
    }

    fn advance(&mut self) -> Token<'a> {
        let token = self.peek_token();
        if self.peek() != TokenKind::Eof {
            self.pos += 1;
        }
        token
    }

    fn check(&self, kind: TokenKind) -> bool {
        self.peek() == kind
    }

    fn eat(&mut self, kind: TokenKind) -> bool {
        if self.check(kind) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn expect_token(&mut self, kind: TokenKind, message: &str) -> Result<Token<'a>> {
        if self.check(kind) {
            Ok(self.advance())
        } else {
            Err(QueryError::Syntax {
                message: message.to_owned(),
                span: self.peek_token().span,
            })
        }
    }

    fn syntax<T>(&self, message: &str) -> Result<T> {
        Err(QueryError::Syntax {
            message: message.to_owned(),
            span: self.peek_token().span,
        })
    }

    fn finish(&mut self, start: Span, kind: StatementKind) -> Result<StmtId> {
        let end = self
            .tokens
            .get(self.pos.saturating_sub(1))
            .map_or(start, |token| token.span);
        Ok(self.alloc(Statement {
            span: start.join(end),
            kind,
        }))
    }

    fn parse_ident(&mut self, message: &str) -> Result<String> {
        if self.check(TokenKind::Ident) {
            Ok(self.advance().text.to_owned())
        } else {
            self.syntax(message)
        }
    }

    /// Identifier that may be double-quoted (libpq quotes savepoint names).
    fn parse_name_token(&mut self, message: &str) -> Result<String> {
        match self.peek() {
            TokenKind::Ident | TokenKind::StringLit => Ok(self.advance().text.to_owned()),
            _ => self.syntax(message),
        }
    }

    fn parse_bound(&mut self, message: &str) -> Result<ExprId> {
        match self.peek() {
            TokenKind::Number => {
                let token = self.advance();
                let value = token.text.parse::<u64>().map_err(|_| QueryError::Syntax {
                    message: message.to_owned(),
                    span: token.span,
                })?;
                Ok(self.alloc(Expr::Int(value as i64)))
            }
            TokenKind::Param => {
                let token = self.advance();
                let index = token.text[1..]
                    .parse::<usize>()
                    .map_err(|_| QueryError::Syntax {
                        message: "invalid parameter index".to_owned(),
                        span: token.span,
                    })?;
                if index == 0 {
                    return Err(QueryError::Syntax {
                        message: "parameter indices start at 1 ($1)".to_owned(),
                        span: token.span,
                    });
                }
                Ok(self.alloc(Expr::Param(index)))
            }
            _ => self.syntax(message),
        }
    }

    fn parse_u64(&mut self, message: &str) -> Result<u64> {
        if self.check(TokenKind::Number) {
            self.advance()
                .text
                .parse::<u64>()
                .map_err(|_| QueryError::Syntax {
                    message: message.to_owned(),
                    span: self.peek_token().span,
                })
        } else {
            self.syntax(message)
        }
    }

    fn parse_statement(&mut self) -> Result<StmtId> {
        let start = self.peek_token().span;
        match self.peek() {
            TokenKind::Explain => {
                self.advance();
                let inner = self.parse_statement()?;
                self.finish(start, StatementKind::Explain { inner })
            }
            TokenKind::Create => {
                if matches!(
                    self.peek_at(1),
                    TokenKind::Index | TokenKind::Unique | TokenKind::Fulltext | TokenKind::Vector
                ) {
                    self.parse_create_index(start)
                } else {
                    self.parse_create(start)
                }
            }
            TokenKind::Drop => {
                if self.peek_at(1) == TokenKind::Index {
                    self.parse_drop_index(start)
                } else {
                    self.parse_drop(start)
                }
            }
            TokenKind::Relate => self.parse_relate(start, false),
            TokenKind::Unrelate => self.parse_relate(start, true),
            TokenKind::Analyze => self.parse_analyze(start),
            TokenKind::Insert => self.parse_insert(start),
            TokenKind::Select => self.parse_set_union(start),
            TokenKind::Alter => self.parse_alter(start),
            TokenKind::Update => self.parse_update(start),
            TokenKind::Delete => self.parse_delete(start),
            TokenKind::Backup => self.parse_backup(start, false),
            TokenKind::Restore => self.parse_backup(start, true),
            TokenKind::Show => self.parse_show(start),
            TokenKind::Set => self.parse_set(start),
            TokenKind::Truncate => self.parse_truncate(start),
            TokenKind::Begin | TokenKind::Start => self.parse_transaction(start),
            TokenKind::Commit | TokenKind::Rollback => self.parse_transaction(start),
            _ if self.is_word("COPY") => self.parse_copy(start),
            _ if self.is_word("SAVEPOINT") => self.parse_savepoint(start, false),
            _ if self.is_word("RELEASE") => self.parse_savepoint(start, true),
            _ if self.is_word("DEALLOCATE") => {
                self.advance();
                self.eat_word("PREPARE");
                if !self.eat(TokenKind::All) && !self.eat_word("ALL") {
                    let _ =
                        self.parse_name_token("expected prepared statement name after DEALLOCATE");
                }
                self.finish(start, StatementKind::Deallocate)
            }
            TokenKind::With => self.parse_with(start),
            _ => self.syntax("expected a TQL statement"),
        }
    }

    fn parse_backup(&mut self, start: Span, restore: bool) -> Result<StmtId> {
        self.advance(); // BACKUP or RESTORE
        self.eat(TokenKind::Database);
        if restore {
            self.expect_token(TokenKind::From, "expected FROM after RESTORE")?;
        } else {
            self.expect_token(TokenKind::To, "expected TO after BACKUP")?;
        }
        let path = self.parse_expr(1)?;
        let kind = if restore {
            StatementKind::Restore { path }
        } else {
            StatementKind::Backup { path }
        };
        self.finish(start, kind)
    }

    /// True when the next token is an unquoted identifier equal to `word`.
    /// Parses `COPY <table> [(cols)] FROM STDIN` and
    /// `COPY {(<query>)|<table> [(cols)]} TO STDOUT [[WITH] (options)]`.
    fn parse_copy(&mut self, start: Span) -> Result<StmtId> {
        self.advance(); // COPY
        let (table, columns, query) = if self.eat(TokenKind::LParen) {
            let query_start = self.peek_token().span.start;
            let mut depth = 1_usize;
            let query_end = loop {
                match self.peek() {
                    TokenKind::Eof => return self.syntax("unterminated COPY query"),
                    TokenKind::LParen => depth += 1,
                    TokenKind::RParen => {
                        depth -= 1;
                        if depth == 0 {
                            break self.peek_token().span.start;
                        }
                    }
                    _ => {}
                }
                self.advance();
            };
            let inner = self.source.get(query_start..query_end).unwrap_or("").trim();
            if inner.is_empty() {
                return self.syntax("empty COPY query");
            }
            let inner = inner.to_owned();
            self.expect_token(TokenKind::RParen, "expected ')' after COPY query")?;
            (String::new(), Vec::new(), Some(inner))
        } else {
            let table = self.parse_dotted_name("expected table name after COPY")?;
            let columns = if self.check(TokenKind::LParen) {
                self.parse_column_list()?
            } else {
                Vec::new()
            };
            (table, columns, None)
        };

        let direction = if self.eat(TokenKind::From) {
            if !self.eat_word("STDIN") {
                return self.syntax("expected STDIN after COPY ... FROM");
            }
            CopyDirection::FromStdin
        } else if self.eat(TokenKind::To) {
            if !self.eat_word("STDOUT") {
                return self.syntax("expected STDOUT after COPY ... TO");
            }
            CopyDirection::ToStdout
        } else {
            return self.syntax("expected FROM STDIN or TO STDOUT after COPY");
        };
        if query.is_some() && direction == CopyDirection::FromStdin {
            return self.syntax("COPY (query) FROM STDIN is not supported");
        }

        if !self.eat(TokenKind::With) {
            self.eat_word("WITH");
        }
        let mut options = CopyOptions {
            format: CopyFormat::Text,
            delimiter: "\t".to_owned(),
            null: "\\N".to_owned(),
            header: false,
            quote: "\"".to_owned(),
            escape: "\"".to_owned(),
        };
        if self.eat(TokenKind::LParen) {
            if !self.check(TokenKind::RParen) {
                loop {
                    let name = match self.peek() {
                        TokenKind::Ident => self.advance().text.to_ascii_uppercase(),
                        TokenKind::Null => {
                            self.advance();
                            "NULL".to_owned()
                        }
                        TokenKind::Escape => {
                            self.advance();
                            "ESCAPE".to_owned()
                        }
                        _ => return self.syntax("expected COPY option name"),
                    };
                    match name.as_str() {
                        "FORMAT" => {
                            let format = self.parse_value_word()?;
                            if format.eq_ignore_ascii_case("CSV") {
                                options.format = CopyFormat::Csv;
                                options.delimiter = ",".to_owned();
                                options.null = String::new();
                            } else if format.eq_ignore_ascii_case("TEXT") {
                                options.format = CopyFormat::Text;
                            } else {
                                return self.syntax("COPY FORMAT must be TEXT or CSV");
                            }
                        }
                        "DELIMITER" => options.delimiter = self.parse_value_word()?,
                        "NULL" => options.null = self.parse_value_word()?,
                        "HEADER" => {
                            options.header = if self.eat(TokenKind::True) {
                                true
                            } else if self.eat(TokenKind::False) {
                                false
                            } else if matches!(self.peek(), TokenKind::Ident) {
                                let value = self.advance().text.to_owned();
                                if value.eq_ignore_ascii_case("TRUE") {
                                    true
                                } else if value.eq_ignore_ascii_case("FALSE") {
                                    false
                                } else {
                                    return self.syntax("HEADER must be TRUE or FALSE");
                                }
                            } else {
                                true
                            };
                        }
                        "QUOTE" => options.quote = self.parse_value_word()?,
                        "ESCAPE" => options.escape = self.parse_value_word()?,
                        _ => return self.syntax("unknown COPY option"),
                    }
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
            }
            self.expect_token(TokenKind::RParen, "expected ')' after COPY options")?;
        }
        self.finish(
            start,
            StatementKind::Copy {
                spec: CopySpec {
                    direction,
                    table,
                    columns,
                    query,
                    options,
                },
            },
        )
    }

    fn is_word(&self, word: &str) -> bool {
        self.peek() == TokenKind::Ident && self.peek_token().text.eq_ignore_ascii_case(word)
    }

    fn eat_word(&mut self, word: &str) -> bool {
        if self.is_word(word) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn expect_word(&mut self, word: &str, message: &str) -> Result<()> {
        if self.eat_word(word) {
            Ok(())
        } else {
            self.syntax(message)
        }
    }

    /// Parses `(col, col, ...)` for a table-level constraint.
    fn parse_column_list(&mut self) -> Result<Vec<String>> {
        self.expect_token(TokenKind::LParen, "expected '(' after constraint")?;
        let mut columns = Vec::new();
        loop {
            columns.push(self.parse_ident("expected column name in constraint")?);
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        self.expect_token(TokenKind::RParen, "expected ')' after constraint columns")?;
        Ok(columns)
    }

    fn parse_create(&mut self, start: Span) -> Result<StmtId> {
        self.advance(); // CREATE
        self.expect_token(TokenKind::Table, "expected TABLE after CREATE")?;
        let if_not_exists = if self.eat(TokenKind::If) {
            self.expect_token(TokenKind::Not, "expected NOT after IF")?;
            self.expect_token(TokenKind::Exists, "expected EXISTS after IF NOT")?;
            true
        } else {
            false
        };
        let name = self.parse_ident("expected table name")?;
        let mode = match self.peek() {
            TokenKind::Strict => {
                self.advance();
                SchemaMode::Strict
            }
            TokenKind::Hybrid => {
                self.advance();
                SchemaMode::Hybrid
            }
            TokenKind::Flexible => {
                self.advance();
                SchemaMode::Flexible
            }
            _ => SchemaMode::default(),
        };
        self.expect_token(TokenKind::LParen, "expected '(' for field definitions")?;
        let mut fields = Vec::new();
        let mut primary_key = None;
        let mut uniques = Vec::new();
        loop {
            if self.check(TokenKind::RParen) {
                break;
            }
            if self.is_word("CONSTRAINT")
                || self.is_word("PRIMARY")
                || self.check(TokenKind::Unique)
            {
                // Standard SQL table constraints emitted by ORMs:
                // `PRIMARY KEY (id)`, `UNIQUE (hostname)`, optionally named.
                if self.eat_word("CONSTRAINT") {
                    self.parse_ident("expected constraint name")?;
                }
                if self.eat_word("PRIMARY") {
                    self.expect_word("KEY", "expected KEY after PRIMARY")?;
                    let columns = self.parse_column_list()?;
                    primary_key = Some(self.alloc_list(columns));
                } else if self.eat(TokenKind::Unique) {
                    self.eat_word("INDEX");
                    self.eat_word("KEY");
                    if self.peek() == TokenKind::Ident {
                        // `UNIQUE INDEX ix_name (cols)` form.
                        self.advance();
                    }
                    let columns = self.parse_column_list()?;
                    uniques.push(self.alloc_list(columns));
                } else {
                    return self.syntax("expected PRIMARY KEY or UNIQUE constraint");
                }
            } else {
                let field_name = self.parse_ident("expected field name")?;
                let mut type_name = match self.peek() {
                    TokenKind::Ident => self.advance().text.to_owned(),
                    TokenKind::Vector => {
                        self.advance();
                        "VECTOR".to_owned()
                    }
                    TokenKind::True | TokenKind::False => {
                        self.advance();
                        "BOOL".to_owned()
                    }
                    _ => return self.syntax("expected field type"),
                };
                // Two-word PostgreSQL type names.
                if type_name.eq_ignore_ascii_case("DOUBLE") && self.is_word("PRECISION") {
                    self.advance();
                    type_name.push_str(" PRECISION");
                } else if type_name.eq_ignore_ascii_case("CHARACTER") && self.is_word("VARYING") {
                    self.advance();
                    type_name.push_str(" VARYING");
                }
                let field_type =
                    field_type_from_name(&type_name).ok_or_else(|| QueryError::Syntax {
                        message: format!("unknown field type '{type_name}'"),
                        span: self.peek_token().span,
                    })?;
                let nullable = if self.eat(TokenKind::Not) {
                    self.expect_token(TokenKind::Null, "expected NULL after NOT")?;
                    false
                } else {
                    true
                };
                fields.push(FieldDef {
                    name: field_name,
                    field_type,
                    nullable,
                });
            }
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        self.expect_token(TokenKind::RParen, "expected ')' after field definitions")?;
        let fields = self.alloc_list(fields);
        let uniques = self.alloc_list(uniques);
        self.finish(
            start,
            StatementKind::CreateTable {
                name,
                mode,
                fields,
                primary_key,
                uniques,
                if_not_exists,
            },
        )
    }

    fn parse_drop(&mut self, start: Span) -> Result<StmtId> {
        self.advance();
        self.expect_token(TokenKind::Table, "expected TABLE after DROP")?;
        let if_exists = self.eat(TokenKind::If) && {
            self.expect_token(TokenKind::Exists, "expected EXISTS after IF")?;
            true
        };
        let name = self.parse_ident("expected table name")?;
        self.finish(start, StatementKind::DropTable { name, if_exists })
    }

    fn parse_truncate(&mut self, start: Span) -> Result<StmtId> {
        self.advance(); // TRUNCATE
        self.eat(TokenKind::Table);
        let name = self.parse_ident("expected table name after TRUNCATE")?;
        self.finish(start, StatementKind::Truncate { name })
    }

    fn parse_alter(&mut self, start: Span) -> Result<StmtId> {
        self.advance(); // ALTER
        self.expect_token(TokenKind::Table, "expected TABLE after ALTER")?;
        let name = self.parse_dotted_name("expected table name after ALTER TABLE")?;
        let action = if self.eat(TokenKind::Add) {
            self.eat(TokenKind::Column);
            let if_not_exists = if self.eat(TokenKind::If) {
                self.expect_token(TokenKind::Not, "expected NOT after IF")?;
                self.expect_token(TokenKind::Exists, "expected EXISTS after IF NOT")?;
                true
            } else {
                false
            };
            let field_name = self.parse_ident("expected column name after ADD COLUMN")?;
            let type_name = match self.peek() {
                TokenKind::Ident => self.advance().text.to_owned(),
                TokenKind::Vector => {
                    self.advance();
                    "VECTOR".to_owned()
                }
                TokenKind::True | TokenKind::False => {
                    self.advance();
                    "BOOL".to_owned()
                }
                _ => return self.syntax("expected column type after ADD COLUMN"),
            };
            let field_type =
                field_type_from_name(&type_name).ok_or_else(|| QueryError::Syntax {
                    message: format!("unknown field type '{type_name}'"),
                    span: self.peek_token().span,
                })?;
            let nullable = if self.eat(TokenKind::Not) {
                self.expect_token(TokenKind::Null, "expected NULL after NOT")?;
                false
            } else {
                true
            };
            let default = if self.eat(TokenKind::Default) {
                Some(self.parse_expr(1)?)
            } else {
                None
            };
            AlterAction::AddColumn {
                field: FieldDef {
                    name: field_name,
                    field_type,
                    nullable,
                },
                if_not_exists,
                default,
            }
        } else if self.eat(TokenKind::Drop) {
            self.eat(TokenKind::Column);
            let if_exists = self.eat(TokenKind::If) && {
                self.expect_token(TokenKind::Exists, "expected EXISTS after IF")?;
                true
            };
            let name = self.parse_ident("expected column name after DROP COLUMN")?;
            AlterAction::DropColumn { name, if_exists }
        } else if self.eat(TokenKind::Rename) {
            if self.eat(TokenKind::Column) {
                let old = self.parse_ident("expected old column name after RENAME COLUMN")?;
                self.expect_token(TokenKind::To, "expected TO after RENAME COLUMN")?;
                let new = self.parse_ident("expected new column name after RENAME COLUMN TO")?;
                AlterAction::RenameColumn { old, new }
            } else {
                self.expect_token(TokenKind::To, "expected TO after RENAME")?;
                let new = self.parse_ident("expected new table name after RENAME TO")?;
                AlterAction::RenameTable { new }
            }
        } else {
            return self.syntax("expected ADD, DROP or RENAME after ALTER TABLE");
        };
        self.finish(start, StatementKind::AlterTable { name, action })
    }

    /// Parses transaction modes in any order:
    /// `ISOLATION LEVEL ...`, `READ ONLY|WRITE`, `REPEATABLE READ`,
    /// `SERIALIZABLE`, and the bare `READ UNCOMMITTED|COMMITTED` spellings.
    fn parse_transaction_modes(&mut self) -> Result<(Option<IsolationLevel>, Option<bool>)> {
        let mut isolation = None;
        let mut read_only = None;
        loop {
            if self.eat(TokenKind::Isolation) {
                self.expect_token(TokenKind::Level, "expected LEVEL after ISOLATION")?;
                let level = self.parse_isolation_level()?;
                isolation = Some(level);
            } else if self.eat(TokenKind::Read) {
                if self.eat(TokenKind::Only) {
                    read_only = Some(true);
                } else if self.eat(TokenKind::Write) {
                    read_only = Some(false);
                } else if self.eat(TokenKind::Uncommitted) {
                    isolation = Some(IsolationLevel::ReadUncommitted);
                } else if self.eat(TokenKind::Committed) {
                    isolation = Some(IsolationLevel::ReadCommitted);
                } else {
                    return self
                        .syntax("expected ONLY, WRITE, UNCOMMITTED or COMMITTED after READ");
                }
            } else if self.eat(TokenKind::Repeatable) {
                self.expect_token(TokenKind::Read, "expected READ after REPEATABLE")?;
                isolation = Some(IsolationLevel::RepeatableRead);
            } else if self.eat(TokenKind::Serializable) {
                isolation = Some(IsolationLevel::Serializable);
            } else {
                break;
            }
        }
        Ok((isolation, read_only))
    }

    fn parse_isolation_level(&mut self) -> Result<IsolationLevel> {
        if self.eat(TokenKind::Read) {
            if self.eat(TokenKind::Uncommitted) {
                return Ok(IsolationLevel::ReadUncommitted);
            }
            if self.eat(TokenKind::Committed) {
                return Ok(IsolationLevel::ReadCommitted);
            }
            return self.syntax("expected UNCOMMITTED or COMMITTED after READ");
        }
        if self.eat(TokenKind::Repeatable) {
            self.expect_token(TokenKind::Read, "expected READ after REPEATABLE")?;
            return Ok(IsolationLevel::RepeatableRead);
        }
        if self.eat(TokenKind::Serializable) {
            return Ok(IsolationLevel::Serializable);
        }
        self.syntax("expected an isolation level after ISOLATION LEVEL")
    }

    fn parse_savepoint(&mut self, start: Span, release: bool) -> Result<StmtId> {
        self.advance(); // SAVEPOINT or RELEASE
        self.eat_word("SAVEPOINT"); // RELEASE [SAVEPOINT] name
        let name = self.parse_name_token("expected savepoint name")?;
        self.finish(
            start,
            if release {
                StatementKind::ReleaseSavepoint { name }
            } else {
                StatementKind::Savepoint { name }
            },
        )
    }

    fn parse_transaction(&mut self, start: Span) -> Result<StmtId> {
        let is_begin = matches!(self.peek(), TokenKind::Begin | TokenKind::Start);
        let kind = match self.peek() {
            TokenKind::Begin | TokenKind::Start => StatementKind::Begin {
                isolation: None,
                read_only: None,
            },
            TokenKind::Commit => StatementKind::Commit,
            _ => StatementKind::Rollback,
        };
        self.advance();
        // `ROLLBACK TO [SAVEPOINT] name` is emitted by libpq savepoint blocks.
        if !is_begin && self.eat(TokenKind::To) {
            self.eat_word("SAVEPOINT");
            let name = self.parse_name_token("expected savepoint name after ROLLBACK TO")?;
            return self.finish(start, StatementKind::RollbackToSavepoint { name });
        }
        // `TRANSACTION` / `WORK` are optional suffixes on all three commands.
        self.eat(TokenKind::Transaction);
        self.eat(TokenKind::Work);
        if is_begin {
            let (isolation, read_only) = self.parse_transaction_modes()?;
            self.finish(
                start,
                StatementKind::Begin {
                    isolation,
                    read_only,
                },
            )
        } else {
            self.finish(start, kind)
        }
    }

    fn parse_analyze(&mut self, start: Span) -> Result<StmtId> {
        self.advance();
        self.expect_token(TokenKind::Table, "expected TABLE after ANALYZE")?;
        let name = self.parse_ident("expected table name")?;
        self.finish(start, StatementKind::Analyze { name })
    }

    fn parse_create_index(&mut self, start: Span) -> Result<StmtId> {
        self.advance(); // CREATE
        let (kind, unique) = match self.peek() {
            TokenKind::Unique => {
                self.advance();
                (IndexKind::Secondary, true)
            }
            TokenKind::Fulltext => {
                self.advance();
                (IndexKind::FullText, false)
            }
            TokenKind::Vector => {
                self.advance();
                (IndexKind::Vector, false)
            }
            _ => (IndexKind::Secondary, false),
        };
        self.expect_token(TokenKind::Index, "expected INDEX after CREATE")?;
        let if_not_exists = if self.eat(TokenKind::If) {
            self.expect_token(TokenKind::Not, "expected NOT after IF")?;
            self.expect_token(TokenKind::Exists, "expected EXISTS after IF NOT")?;
            true
        } else {
            false
        };
        let name = self.parse_ident("expected index name")?;
        self.expect_token(TokenKind::On, "expected ON after index name")?;
        let table = self.parse_ident("expected table name")?;
        self.expect_token(TokenKind::LParen, "expected '(' for index columns")?;
        let mut columns = vec![self.parse_ident("expected index column")?];
        while self.eat(TokenKind::Comma) {
            columns.push(self.parse_ident("expected index column")?);
        }
        self.expect_token(TokenKind::RParen, "expected ')' after index columns")?;
        let mut metric = None;
        let mut dims = None;
        while self.check(TokenKind::Ident) {
            let option = self.advance().text.to_ascii_uppercase();
            match option.as_str() {
                "METRIC" => {
                    metric = Some(
                        self.parse_ident("expected metric name")?
                            .to_ascii_uppercase(),
                    );
                }
                "DIMS" => {
                    dims = Some(self.parse_u64("expected vector dimensions")? as u32);
                }
                _ => return self.syntax("unknown index option"),
            }
        }
        self.finish(
            start,
            StatementKind::CreateIndex {
                name,
                table,
                kind,
                columns,
                unique,
                metric,
                dims,
                if_not_exists,
            },
        )
    }

    fn parse_drop_index(&mut self, start: Span) -> Result<StmtId> {
        self.advance(); // DROP
        self.expect_token(TokenKind::Index, "expected INDEX after DROP")?;
        let if_exists = self.eat(TokenKind::If) && {
            self.expect_token(TokenKind::Exists, "expected EXISTS after IF")?;
            true
        };
        let name = self.parse_ident("expected index name")?;
        self.finish(start, StatementKind::DropIndex { name, if_exists })
    }

    fn parse_record_literal(&mut self) -> Result<(String, String)> {
        let table = self.parse_ident("expected table name")?;
        self.expect_token(TokenKind::Colon, "expected ':' before record key")?;
        let key = self.parse_ident("expected record key")?;
        Ok((table, key))
    }

    fn parse_relate(&mut self, start: Span, unrelate: bool) -> Result<StmtId> {
        self.advance(); // RELATE / UNRELATE
        let (source_table, source_key) = self.parse_record_literal()?;
        self.expect_token(TokenKind::Arrow, "expected '->' after source")?;
        let edge = self.parse_ident("expected edge label")?;
        self.expect_token(TokenKind::Arrow, "expected '->' after edge label")?;
        let (target_table, target_key) = self.parse_record_literal()?;
        let props = if !unrelate && self.eat(TokenKind::Set) {
            let mut assignments = Vec::new();
            loop {
                let field = self.parse_ident("expected property name")?;
                self.expect_token(TokenKind::Eq, "expected '=' in property assignment")?;
                let value = self.parse_expr(1)?;
                assignments.push(Assignment { field, value });
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            self.alloc_list(assignments)
        } else {
            self.alloc_list(Vec::new())
        };
        if unrelate {
            self.finish(
                start,
                StatementKind::Unrelate {
                    source_table,
                    source_key,
                    edge,
                    target_table,
                    target_key,
                },
            )
        } else {
            self.finish(
                start,
                StatementKind::Relate {
                    source_table,
                    source_key,
                    edge,
                    target_table,
                    target_key,
                    props,
                },
            )
        }
    }

    fn parse_insert(&mut self, start: Span) -> Result<StmtId> {
        self.advance();
        self.expect_token(TokenKind::Into, "expected INTO after INSERT")?;
        let table = self.parse_ident("expected target table")?;
        self.expect_token(TokenKind::LParen, "expected '(' for column list")?;
        let mut columns = Vec::new();
        if !self.check(TokenKind::RParen) {
            loop {
                columns.push(self.parse_ident("expected column name")?);
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
        }
        self.expect_token(TokenKind::RParen, "expected ')' after column list")?;
        self.expect_token(TokenKind::Values, "expected VALUES after column list")?;

        let mut rows = Vec::new();
        loop {
            self.expect_token(TokenKind::LParen, "expected '(' for value list")?;
            let mut values = Vec::new();
            if !self.check(TokenKind::RParen) {
                loop {
                    values.push(self.parse_expr(1)?);
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
            }
            self.expect_token(TokenKind::RParen, "expected ')' after value list")?;
            rows.push(self.alloc_list(values));
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        let on_conflict = if self.eat(TokenKind::On) {
            self.expect_token(TokenKind::Conflict, "expected CONFLICT after ON")?;
            self.expect_token(TokenKind::LParen, "expected '(' after CONFLICT")?;
            let mut target = Vec::new();
            if !self.check(TokenKind::RParen) {
                loop {
                    target.push(self.parse_ident("expected conflict target column")?);
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
            }
            self.expect_token(TokenKind::RParen, "expected ')' after conflict target")?;
            self.expect_token(TokenKind::Do, "expected DO after ON CONFLICT")?;
            let action = if self.eat(TokenKind::Nothing) {
                ConflictAction::Nothing
            } else {
                self.expect_token(TokenKind::Update, "expected UPDATE or NOTHING after DO")?;
                self.expect_token(TokenKind::Set, "expected SET after DO UPDATE")?;
                let mut assignments = Vec::new();
                loop {
                    let field = self.parse_ident("expected assignment field")?;
                    self.expect_token(TokenKind::Eq, "expected '=' in DO UPDATE assignment")?;
                    let value = self.parse_expr(1)?;
                    assignments.push(Assignment { field, value });
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
                let filter = if self.eat(TokenKind::Where) {
                    Some(self.parse_expr(1)?)
                } else {
                    None
                };
                ConflictAction::Update {
                    assignments: self.alloc_list(assignments),
                    filter,
                }
            };
            Some(OnConflictClause { target, action })
        } else {
            None
        };
        let returning = self.parse_returning()?;
        let columns = self.alloc_list(columns);
        let rows = self.alloc_list(rows);
        self.finish(
            start,
            StatementKind::Insert {
                table,
                columns,
                rows,
                returning,
                on_conflict,
            },
        )
    }

    /// Converts a `GROUP BY`/`ORDER BY` expression into a projected column
    /// name. Plain field references keep their name; other expressions get a
    /// deterministic synthetic alias and an implicit projection.
    fn key_alias(
        &mut self,
        expr: ExprId,
        projections: &mut Vec<Projection>,
        prefix: &str,
    ) -> String {
        let field_path = match self.arena.get(expr) {
            Some(Expr::Field { path }) => Some(path.clone()),
            _ => None,
        };
        if let Some(path) = field_path {
            let name = path.last().cloned().unwrap_or_default();
            // A qualified `alias.column` grouping key should reuse the
            // matching SELECT projection rather than becoming a hidden
            // synthetic alias; the aggregate result then carries the real
            // column value under its unqualified name.
            let arena = &self.arena;
            if let Some(projection) = projections.iter_mut().find(|item| match &item.expr {
                Some(id) => {
                    matches!(arena.get(*id), Some(Expr::Field { path: other }) if *other == path)
                }
                None => false,
            }) {
                if projection.alias.is_none() {
                    projection.alias = Some(name.clone());
                }
                return name;
            }
            if path.len() == 1 {
                return name;
            }
        }
        let alias = format!("{prefix}_{}", projections.len());
        projections.push(Projection {
            expr: Some(expr),
            alias: Some(alias.clone()),
        });
        alias
    }

    fn parse_over(&mut self) -> Result<(ListId<ExprId>, ListId<WindowOrder>, Option<WindowFrame>)> {
        self.expect_token(TokenKind::Over, "expected OVER after window function")?;
        self.expect_token(TokenKind::LParen, "expected '(' after OVER")?;
        let partition_by = if self.eat(TokenKind::Partition) {
            self.expect_token(TokenKind::By, "expected BY after PARTITION")?;
            let mut items = Vec::new();
            loop {
                items.push(self.parse_expr(1)?);
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            self.alloc_list(items)
        } else {
            self.alloc_list(Vec::new())
        };
        let order_by = if self.eat(TokenKind::Order) {
            self.expect_token(TokenKind::By, "expected BY after ORDER")?;
            let mut items = Vec::new();
            loop {
                let expr = self.parse_expr(1)?;
                let descending = if self.eat(TokenKind::Desc) {
                    true
                } else {
                    self.eat(TokenKind::Asc);
                    false
                };
                let nulls_first = if self.eat(TokenKind::Nulls) {
                    if self.eat(TokenKind::First) {
                        Some(true)
                    } else if self.eat(TokenKind::Last) {
                        Some(false)
                    } else {
                        return self.syntax("expected FIRST or LAST after NULLS");
                    }
                } else {
                    None
                };
                items.push(WindowOrder {
                    expr,
                    descending,
                    nulls_first,
                });
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            self.alloc_list(items)
        } else {
            self.alloc_list(Vec::new())
        };
        let frame = if self.eat(TokenKind::Rows) {
            self.expect_token(TokenKind::Between, "expected BETWEEN after ROWS")?;
            let start = self.parse_frame_bound()?;
            self.expect_token(TokenKind::And, "expected AND between frame bounds")?;
            let end = self.parse_frame_bound()?;
            Some(WindowFrame { start, end })
        } else {
            None
        };
        self.expect_token(TokenKind::RParen, "expected ')' after OVER clause")?;
        Ok((partition_by, order_by, frame))
    }

    fn parse_frame_bound(&mut self) -> Result<FrameBound> {
        if self.eat(TokenKind::Unbounded) {
            if self.eat(TokenKind::Preceding) {
                return Ok(FrameBound::UnboundedPreceding);
            }
            if self.eat(TokenKind::Following) {
                return Ok(FrameBound::UnboundedFollowing);
            }
            return self.syntax("expected PRECEDING or FOLLOWING after UNBOUNDED");
        }
        if self.eat(TokenKind::Current) {
            self.expect_token(TokenKind::RowKeyword, "expected ROW after CURRENT")?;
            return Ok(FrameBound::CurrentRow);
        }
        let value = self.parse_u64("expected frame offset")? as i64;
        if self.eat(TokenKind::Preceding) {
            Ok(FrameBound::Preceding(value))
        } else if self.eat(TokenKind::Following) {
            Ok(FrameBound::Following(value))
        } else {
            self.syntax("expected PRECEDING or FOLLOWING after frame offset")
        }
    }

    fn parse_optional_alias(&mut self) -> Option<String> {
        if self.eat(TokenKind::As) {
            return self.parse_ident("expected alias after AS").ok();
        }
        if self.check(TokenKind::Ident) {
            let token = self.peek_token();
            self.advance();
            return Some(token.text.to_owned());
        }
        None
    }

    fn parse_dotted_name(&mut self, message: &str) -> Result<String> {
        let mut parts = vec![self.parse_ident(message)?];
        while self.eat(TokenKind::Dot) {
            parts.push(self.parse_ident(message)?);
        }
        Ok(parts.join("."))
    }

    fn parse_value_word(&mut self) -> Result<String> {
        let token = self.peek_token();
        match token.kind {
            TokenKind::StringLit | TokenKind::Ident | TokenKind::Number => {
                self.advance();
                Ok(token.text.to_owned())
            }
            _ => self.syntax("expected a parameter value"),
        }
    }

    fn parse_with(&mut self, start: Span) -> Result<StmtId> {
        self.advance(); // WITH
        let mut ctes = Vec::new();
        loop {
            let name = self.parse_ident("expected CTE name")?;
            let columns = if self.eat(TokenKind::LParen) {
                let mut names = Vec::new();
                if !self.check(TokenKind::RParen) {
                    loop {
                        names.push(self.parse_ident("expected CTE column name")?);
                        if !self.eat(TokenKind::Comma) {
                            break;
                        }
                    }
                }
                self.expect_token(TokenKind::RParen, "expected ')' after CTE columns")?;
                names
            } else {
                Vec::new()
            };
            self.expect_token(TokenKind::As, "expected AS after CTE name")?;
            self.expect_token(TokenKind::LParen, "expected '(' after CTE AS")?;
            let query = self.parse_statement()?;
            self.expect_token(TokenKind::RParen, "expected ')' after CTE query")?;
            ctes.push(Cte {
                name,
                columns,
                query,
            });
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        let inner = self.parse_statement()?;
        let ctes = self.alloc_list(ctes);
        self.finish(start, StatementKind::With { ctes, inner })
    }

    fn parse_show(&mut self, start: Span) -> Result<StmtId> {
        self.advance();
        // libpq clients use PostgreSQL's multi-word spelling, e.g.
        // `SHOW transaction isolation level` and `SHOW standard_conforming_strings`.
        // Join every word (including keyword tokens) with underscores so the
        // session setting lookup sees the canonical parameter name.
        let mut parts = Vec::new();
        while !matches!(self.peek(), TokenKind::Semicolon | TokenKind::Eof) {
            let token = self.peek_token();
            if token.kind != TokenKind::Dot {
                parts.push(token.text.to_owned());
            }
            self.advance();
        }
        if parts.is_empty() {
            return self.syntax("expected parameter name after SHOW");
        }
        self.finish(
            start,
            StatementKind::Show {
                name: parts.join("_").to_ascii_lowercase(),
            },
        )
    }

    fn parse_set(&mut self, start: Span) -> Result<StmtId> {
        self.advance();
        let mut scope = SetScope::Session;
        let mut session_characteristics = false;
        if self.eat(TokenKind::Session) {
            scope = SetScope::Session;
            if self.eat(TokenKind::Characteristics) {
                self.expect_token(TokenKind::As, "expected AS after SESSION CHARACTERISTICS")?;
                session_characteristics = true;
            }
        } else if self.eat(TokenKind::Local) {
            scope = SetScope::Local;
        }
        if (session_characteristics || scope == SetScope::Session)
            && self.eat(TokenKind::Transaction)
        {
            let (isolation, read_only) = self.parse_transaction_modes()?;
            return self.finish(
                start,
                StatementKind::SetTransaction {
                    isolation,
                    read_only,
                    session_default: session_characteristics || scope == SetScope::Session,
                },
            );
        }
        let name = if self.eat(TokenKind::Names) {
            "client_encoding".to_owned()
        } else {
            self.parse_dotted_name("expected parameter name after SET")?
                .to_ascii_lowercase()
        };
        if !self.eat(TokenKind::To) && !self.eat(TokenKind::Eq) {
            return self.syntax("expected TO or '=' in SET");
        }
        let value = self.parse_value_word()?;
        self.finish(start, StatementKind::Set { scope, name, value })
    }

    fn parse_returning(&mut self) -> Result<Option<ListId<Projection>>> {
        if !self.eat(TokenKind::Returning) {
            return Ok(None);
        }
        let mut projections = Vec::new();
        loop {
            if self.eat(TokenKind::Star) {
                projections.push(Projection {
                    expr: None,
                    alias: None,
                });
            } else {
                let expr = self.parse_expr(1)?;
                let alias = if self.eat(TokenKind::As) {
                    Some(self.parse_name_token("expected alias after AS")?)
                } else {
                    None
                };
                projections.push(Projection {
                    expr: Some(expr),
                    alias,
                });
            }
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        Ok(Some(self.alloc_list(projections)))
    }

    /// Parses a compound `SELECT` with SQL precedence: `INTERSECT` binds
    /// tighter than `UNION` / `EXCEPT`, which are left-associative.
    fn parse_set_union(&mut self, start: Span) -> Result<StmtId> {
        let mut left = self.parse_set_intersect(start)?;
        loop {
            let op = match self.peek() {
                TokenKind::Union => SetOpKind::Union,
                TokenKind::Except => SetOpKind::Except,
                _ => break,
            };
            self.advance();
            let all = self.eat(TokenKind::All);
            let right_start = self.peek_token().span;
            let right = self.parse_set_intersect(right_start)?;
            let (order_by, limit, offset) = self.take_trailing(right)?;
            left = self.finish(
                start,
                StatementKind::SetOp {
                    left,
                    right,
                    op,
                    all,
                    order_by,
                    limit,
                    offset,
                },
            )?;
        }
        Ok(left)
    }

    fn parse_set_intersect(&mut self, start: Span) -> Result<StmtId> {
        let mut left = self.parse_select_core(start)?;
        while self.eat(TokenKind::Intersect) {
            let all = self.eat(TokenKind::All);
            let right_start = self.peek_token().span;
            let right = self.parse_select_core(right_start)?;
            let (order_by, limit, offset) = self.take_trailing(right)?;
            left = self.finish(
                start,
                StatementKind::SetOp {
                    left,
                    right,
                    op: SetOpKind::Intersect,
                    all,
                    order_by,
                    limit,
                    offset,
                },
            )?;
        }
        Ok(left)
    }

    /// Moves a trailing `ORDER BY` / `LIMIT` / `OFFSET` off the last branch and
    /// onto the enclosing set operation so it applies to the combined result.
    fn take_trailing(
        &mut self,
        id: StmtId,
    ) -> Result<(ListId<OrderTerm>, Option<ExprId>, Option<ExprId>)> {
        let empty = self.alloc_list(Vec::<OrderTerm>::new());
        let kind = self
            .arena
            .get(id)
            .map(|statement| statement.kind.clone())
            .ok_or_else(|| QueryError::Internal {
                message: "stale trailing statement".into(),
            })?;
        match kind {
            StatementKind::Select {
                order_by,
                limit,
                offset,
                ..
            } => {
                if let Some(slot) = self.arena.get_mut(id) {
                    if let StatementKind::Select {
                        order_by: o,
                        limit: l,
                        offset: off,
                        ..
                    } = &mut slot.kind
                    {
                        *o = empty;
                        *l = None;
                        *off = None;
                    }
                }
                Ok((order_by, limit, offset))
            }
            StatementKind::SetOp {
                right: inner,
                order_by,
                limit,
                offset,
                ..
            } => {
                let own = self.take_trailing(inner)?;
                if let Some(slot) = self.arena.get_mut(id) {
                    if let StatementKind::SetOp {
                        order_by: o,
                        limit: l,
                        offset: off,
                        ..
                    } = &mut slot.kind
                    {
                        *o = empty;
                        *l = None;
                        *off = None;
                    }
                }
                if !self.arena.get(order_by).is_some_and(|list| list.is_empty()) {
                    return Ok((order_by, limit, offset));
                }
                Ok(own)
            }
            _ => Ok((empty, None, None)),
        }
    }

    fn parse_select_core(&mut self, start: Span) -> Result<StmtId> {
        self.advance(); // SELECT
        let distinct = self.eat(TokenKind::Distinct);
        let mut projections = Vec::new();
        loop {
            if self.eat(TokenKind::Star) {
                projections.push(Projection {
                    expr: None,
                    alias: None,
                });
            } else {
                let expr = self.parse_expr(1)?;
                let alias = if self.eat(TokenKind::As) {
                    Some(self.parse_name_token("expected alias after AS")?)
                } else {
                    None
                };
                projections.push(Projection {
                    expr: Some(expr),
                    alias,
                });
            }
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        // PostgreSQL permits SELECT without FROM for handshake functions and
        // constant expressions. A synthetic source marks the single-row
        // virtual scan produced by the planner.
        let source = if self.eat(TokenKind::From) {
            if self.check(TokenKind::LParen) && self.peek_at(1) == TokenKind::Select {
                self.advance();
                let inner_start = self.peek_token().span;
                let query = self.parse_set_union(inner_start)?;
                self.expect_token(TokenKind::RParen, "expected ')' after derived table")?;
                self.eat(TokenKind::As);
                let alias = self.parse_name_token("expected alias after derived table")?;
                Source {
                    table: alias,
                    record_id: None,
                    path: Vec::new(),
                    reverse_flags: Vec::new(),
                    subquery: Some(query),
                }
            } else {
                self.parse_source()?
            }
        } else {
            Source {
                table: "__no_from__".to_owned(),
                record_id: None,
                path: Vec::new(),
                reverse_flags: Vec::new(),
                subquery: None,
            }
        };
        let alias = self.parse_optional_alias();
        let mut joins = Vec::new();
        loop {
            let kind = if self.eat(TokenKind::Inner) {
                self.expect_token(TokenKind::Join, "expected JOIN after INNER")?;
                JoinKind::Inner
            } else if self.eat(TokenKind::Join) {
                JoinKind::Inner
            } else if self.eat(TokenKind::Left) {
                self.eat(TokenKind::Outer);
                self.eat(TokenKind::Join);
                JoinKind::Left
            } else if self.eat(TokenKind::Right) {
                self.eat(TokenKind::Outer);
                self.eat(TokenKind::Join);
                JoinKind::Right
            } else if self.eat(TokenKind::Full) {
                self.eat(TokenKind::Outer);
                self.eat(TokenKind::Join);
                JoinKind::Full
            } else {
                break;
            };
            let (table, subquery) =
                if self.check(TokenKind::LParen) && self.peek_at(1) == TokenKind::Select {
                    self.advance();
                    let inner_start = self.peek_token().span;
                    let query = self.parse_set_union(inner_start)?;
                    self.expect_token(TokenKind::RParen, "expected ')' after derived JOIN table")?;
                    self.eat(TokenKind::As);
                    let alias = self.parse_name_token("expected alias after derived JOIN table")?;
                    (alias, Some(query))
                } else {
                    (self.parse_dotted_name("expected table after JOIN")?, None)
                };
            let right_alias = self.parse_optional_alias();
            self.expect_token(TokenKind::On, "expected ON after JOIN")?;
            let on = self.parse_expr(1)?;
            joins.push(JoinClause {
                kind,
                right: TableRef {
                    table,
                    alias: right_alias,
                    subquery,
                },
                on,
            });
        }
        let filter = if self.eat(TokenKind::Where) {
            Some(self.parse_expr(1)?)
        } else {
            None
        };
        let group_by = if self.eat(TokenKind::Group) {
            self.expect_token(TokenKind::By, "expected BY after GROUP")?;
            let mut names = Vec::new();
            loop {
                let expr = self.parse_expr(1)?;
                names.push(self.key_alias(expr, &mut projections, "__group"));
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            self.alloc_list(names)
        } else {
            self.alloc_list(Vec::new())
        };
        let having = if self.eat(TokenKind::Having) {
            Some(self.parse_expr(1)?)
        } else {
            None
        };
        let order_by = if self.eat(TokenKind::Order) {
            self.expect_token(TokenKind::By, "expected BY after ORDER")?;
            let mut terms = Vec::new();
            loop {
                let field =
                    if self.check(TokenKind::Number) && !self.peek_token().text.contains('.') {
                        let ordinal = self.advance().text.to_owned();
                        ordinal
                    } else {
                        let expr = self.parse_expr(1)?;
                        self.key_alias(expr, &mut projections, "__order")
                    };
                let descending = if self.eat(TokenKind::Desc) {
                    true
                } else {
                    self.eat(TokenKind::Asc);
                    false
                };
                let nulls_first = if self.eat(TokenKind::Nulls) {
                    if self.eat(TokenKind::First) {
                        Some(true)
                    } else if self.eat(TokenKind::Last) {
                        Some(false)
                    } else {
                        return self.syntax("expected FIRST or LAST after NULLS");
                    }
                } else {
                    None
                };
                terms.push(OrderTerm {
                    field,
                    descending,
                    nulls_first,
                });
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            self.alloc_list(terms)
        } else {
            self.alloc_list(Vec::new())
        };
        let limit = if self.eat(TokenKind::Limit) {
            Some(self.parse_bound("expected integer LIMIT")?)
        } else {
            None
        };
        let offset = if self.eat(TokenKind::Offset) {
            Some(self.parse_bound("expected integer OFFSET")?)
        } else {
            None
        };

        let projections = self.alloc_list(projections);
        self.finish(
            start,
            StatementKind::Select {
                distinct,
                projections,
                source,
                filter,
                group_by,
                having,
                order_by,
                limit,
                offset,
                alias,
                joins,
            },
        )
    }

    fn parse_update(&mut self, start: Span) -> Result<StmtId> {
        self.advance();
        let source = self.parse_source()?;
        self.expect_token(TokenKind::Set, "expected SET after target")?;
        let mut assignments = Vec::new();
        loop {
            let field = self.parse_ident("expected assignment field")?;
            self.expect_token(TokenKind::Eq, "expected '=' in assignment")?;
            let value = self.parse_expr(1)?;
            assignments.push(Assignment { field, value });
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        let filter = if self.eat(TokenKind::Where) {
            Some(self.parse_expr(1)?)
        } else {
            None
        };
        let returning = self.parse_returning()?;
        let assignments = self.alloc_list(assignments);
        self.finish(
            start,
            StatementKind::Update {
                source,
                assignments,
                filter,
                returning,
            },
        )
    }

    fn parse_delete(&mut self, start: Span) -> Result<StmtId> {
        self.advance();
        self.expect_token(TokenKind::From, "expected FROM after DELETE")?;
        let source = self.parse_source()?;
        let filter = if self.eat(TokenKind::Where) {
            Some(self.parse_expr(1)?)
        } else {
            None
        };
        let returning = self.parse_returning()?;
        self.finish(
            start,
            StatementKind::Delete {
                source,
                filter,
                returning,
            },
        )
    }

    fn parse_source(&mut self) -> Result<Source> {
        let table = self.parse_dotted_name("expected table name")?;
        let record_id = if self.eat(TokenKind::Colon) {
            let key = self.parse_ident("expected record id after ':'")?;
            Some(RecordIdLit {
                table: table.clone(),
                key,
            })
        } else {
            None
        };
        let mut path = Vec::new();
        let mut reverse_flags = Vec::new();
        loop {
            let reverse = self.check(TokenKind::Lt) && self.peek_at(1) == TokenKind::Minus;
            if reverse {
                self.advance(); // <
                self.advance(); // -
            } else if !self.eat(TokenKind::Arrow) {
                break;
            }
            path.push(self.parse_ident("expected edge type after arrow")?);
            if reverse {
                self.expect_token(TokenKind::Lt, "expected '<' before target table")?;
                self.expect_token(TokenKind::Minus, "expected '-' before target table")?;
            } else {
                self.expect_token(TokenKind::Arrow, "expected '->' before target table")?;
            }
            path.push(self.parse_ident("expected target table after arrow")?);
            reverse_flags.push(reverse);
        }
        Ok(Source {
            table,
            record_id,
            path,
            reverse_flags,
            subquery: None,
        })
    }

    /// Pratt expression parser. `min_prec` controls left/right binding.
    ///
    /// Every recursive call — including parentheses, unary operators, and
    /// nested function/window arguments — is bounded by [`MAX_PARSE_DEPTH`].
    pub fn parse_expr(&mut self, min_prec: u8) -> Result<ExprId> {
        let span = self.peek_token().span;
        self.depth = self
            .depth
            .checked_add(1)
            .ok_or_else(|| QueryError::Syntax {
                message: "expression nesting limit exceeded".to_owned(),
                span,
            })?;
        if self.depth > MAX_PARSE_DEPTH {
            self.depth -= 1;
            return Err(QueryError::Syntax {
                message: format!("expression nesting limit {MAX_PARSE_DEPTH} exceeded"),
                span,
            });
        }
        let result = self.parse_expr_inner(min_prec);
        self.depth -= 1;
        result
    }

    fn parse_expr_inner(&mut self, min_prec: u8) -> Result<ExprId> {
        let mut left = self.parse_prefix()?;
        // Postfix `::type` casts bind tighter than every binary operator.
        while self.eat(TokenKind::ColonColon) {
            let type_name = self.parse_ident("expected type name after '::'")?;
            left = self.alloc(Expr::Cast {
                expr: left,
                type_name,
            });
        }
        loop {
            if let Some(extended) = self.parse_infix_extended(left)? {
                left = extended;
                continue;
            }
            let Some(op) = binary_op(self.peek()) else {
                break;
            };
            let precedence = op.precedence();
            if precedence < min_prec {
                break;
            }
            self.advance();
            let right = self.parse_expr(precedence + 1)?;
            left = self.alloc(Expr::Binary { op, left, right });
        }
        Ok(left)
    }

    /// Parses the Wave 1 infix predicates (`IS NULL`, `BETWEEN`, `IN`, `LIKE`,
    /// `ILIKE`) including their optional `NOT` forms. Returns `None` when the
    /// next token is not one of those predicates.
    fn parse_infix_extended(&mut self, left: ExprId) -> Result<Option<ExprId>> {
        // PostgreSQL's `expr = ANY (ARRAY[a, b, ...])` is SQL `IN` syntax.
        // SQLAlchemy emits it for catalog `relkind` filters.
        let any_comparison = matches!(self.peek(), TokenKind::Eq | TokenKind::Ne)
            && self.peek_at(1) == TokenKind::Ident
            && self
                .tokens
                .get(self.pos + 1)
                .is_some_and(|token| token.text.eq_ignore_ascii_case("ANY"))
            && self.peek_at(2) == TokenKind::LParen;
        if any_comparison {
            let negated = self.peek() == TokenKind::Ne;
            self.advance(); // comparison operator
            self.advance(); // ANY
            self.advance(); // '('
            self.eat_word("ARRAY");
            // SQLAlchemy emits `ARRAY[...]`, while PostgreSQL also accepts
            // `ARRAY(...)`.
            let array_parens = if self.eat(TokenKind::LBracket) {
                false
            } else if self.eat(TokenKind::LParen) {
                true
            } else {
                return self.syntax("expected '[' or '(' after ARRAY");
            };
            let mut items = Vec::new();
            loop {
                items.push(self.parse_expr(1)?);
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            if array_parens {
                self.expect_token(TokenKind::RParen, "expected ')' after ARRAY elements")?;
            } else {
                self.expect_token(TokenKind::RBracket, "expected ']' after ARRAY elements")?;
            }
            self.expect_token(TokenKind::RParen, "expected ')' after ANY")?;
            let items = self.alloc_list(items);
            return Ok(Some(self.alloc(Expr::Extended(ExtendedExpr::InList {
                value: left,
                items,
                negated,
            }))));
        }
        let negated = if self.check(TokenKind::Not)
            && matches!(
                self.peek_at(1),
                TokenKind::Between | TokenKind::In | TokenKind::Like | TokenKind::Ilike
            ) {
            self.advance();
            true
        } else {
            false
        };
        let extended = match self.peek() {
            TokenKind::Is => {
                self.advance();
                let is_not = self.eat(TokenKind::Not);
                if self.eat(TokenKind::Null) {
                    ExtendedExpr::IsNull {
                        value: left,
                        negated: negated || is_not,
                    }
                } else if self.eat(TokenKind::True) || self.eat(TokenKind::False) {
                    // `expr IS TRUE/FALSE` is equality with a boolean literal.
                    let truth = self.tokens[self.pos - 1].kind == TokenKind::True;
                    let rhs = self.alloc(Expr::Bool(truth));
                    let eq = self.alloc(Expr::Binary {
                        op: BinaryOp::Eq,
                        left,
                        right: rhs,
                    });
                    if negated || is_not {
                        return Ok(Some(self.alloc(Expr::Unary {
                            op: UnaryOp::Not,
                            operand: eq,
                        })));
                    }
                    return Ok(Some(eq));
                } else {
                    return self.syntax("expected NULL, TRUE or FALSE after IS");
                }
            }
            TokenKind::Between => {
                self.advance();
                let low = self.parse_expr(4)?;
                self.expect_token(TokenKind::And, "expected AND between BETWEEN bounds")?;
                let high = self.parse_expr(4)?;
                ExtendedExpr::Between {
                    value: left,
                    low,
                    high,
                    negated,
                }
            }
            TokenKind::In => {
                self.advance();
                self.expect_token(TokenKind::LParen, "expected '(' after IN")?;
                if self.check(TokenKind::Select) {
                    let inner_start = self.peek_token().span;
                    let query = self.parse_set_union(inner_start)?;
                    self.expect_token(TokenKind::RParen, "expected ')' after IN subquery")?;
                    ExtendedExpr::Subquery {
                        query,
                        kind: SubqueryKind::In { negated },
                        value: Some(left),
                    }
                } else {
                    let mut items = Vec::new();
                    if !self.check(TokenKind::RParen) {
                        loop {
                            items.push(self.parse_expr(1)?);
                            if !self.eat(TokenKind::Comma) {
                                break;
                            }
                        }
                    }
                    self.expect_token(TokenKind::RParen, "expected ')' after IN list")?;
                    ExtendedExpr::InList {
                        value: left,
                        items: self.alloc_list(items),
                        negated,
                    }
                }
            }
            TokenKind::Like | TokenKind::Ilike => {
                let insensitive = self.peek() == TokenKind::Ilike;
                self.advance();
                let pattern = self.parse_expr(4)?;
                let escape = if self.eat(TokenKind::Escape) {
                    Some(self.parse_expr(4)?)
                } else {
                    None
                };
                ExtendedExpr::Like {
                    value: left,
                    pattern,
                    escape,
                    negated,
                    insensitive,
                }
            }
            _ => {
                if negated {
                    return self.syntax("expected BETWEEN, IN, LIKE or ILIKE after NOT");
                }
                return Ok(None);
            }
        };
        Ok(Some(self.alloc(Expr::Extended(extended))))
    }

    fn parse_case(&mut self) -> Result<ExprId> {
        self.advance(); // CASE
        let operand = if self.check(TokenKind::When) {
            None
        } else {
            Some(self.parse_expr(1)?)
        };
        let mut arms = Vec::new();
        while self.eat(TokenKind::When) {
            let condition = self.parse_expr(1)?;
            self.expect_token(TokenKind::Then, "expected THEN after WHEN")?;
            let value = self.parse_expr(1)?;
            arms.push((condition, value));
        }
        if arms.is_empty() {
            return self.syntax("CASE requires at least one WHEN arm");
        }
        let otherwise = if self.eat(TokenKind::Else) {
            Some(self.parse_expr(1)?)
        } else {
            None
        };
        self.expect_token(TokenKind::End, "expected END after CASE")?;
        let arms = self.alloc_list(arms);
        Ok(self.alloc(Expr::Extended(ExtendedExpr::Case {
            operand,
            arms,
            otherwise,
        })))
    }

    fn parse_scalar_args(&mut self) -> Result<Vec<ExprId>> {
        self.expect_token(TokenKind::LParen, "expected '(' after function name")?;
        let mut args = Vec::new();
        if !self.check(TokenKind::RParen) {
            loop {
                args.push(self.parse_expr(1)?);
                if self.eat(TokenKind::Order) {
                    // `array_agg(x ORDER BY y)` — the ordering is irrelevant
                    // to the scalar helper result but must be consumed.
                    self.expect_token(TokenKind::By, "expected BY after ORDER in function")?;
                    loop {
                        self.parse_expr(1)?;
                        if !self.eat(TokenKind::Comma) {
                            break;
                        }
                    }
                }
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
        }
        self.expect_token(TokenKind::RParen, "expected ')' after function arguments")?;
        Ok(args)
    }

    fn parse_prefix(&mut self) -> Result<ExprId> {
        let token = self.peek_token();
        match token.kind {
            TokenKind::Not => {
                self.advance();
                let operand = self.parse_expr(6)?;
                Ok(self.alloc(Expr::Unary {
                    op: UnaryOp::Not,
                    operand,
                }))
            }
            TokenKind::Minus => {
                self.advance();
                // `-9223372036854775808` has no positive i64 counterpart;
                // recognise it as an atomic boundary literal.
                if self.check(TokenKind::Number) && self.peek_token().text == "9223372036854775808"
                {
                    self.advance();
                    return Ok(self.alloc(Expr::Int(i64::MIN)));
                }
                let operand = self.parse_expr(6)?;
                Ok(self.alloc(Expr::Unary {
                    op: UnaryOp::Neg,
                    operand,
                }))
            }
            TokenKind::LParen => {
                self.advance();
                if self.check(TokenKind::Select) {
                    let inner_start = self.peek_token().span;
                    let query = self.parse_set_union(inner_start)?;
                    self.expect_token(TokenKind::RParen, "expected ')' after subquery")?;
                    Ok(self.alloc(Expr::Extended(ExtendedExpr::Subquery {
                        query,
                        kind: SubqueryKind::Scalar,
                        value: None,
                    })))
                } else {
                    let inner = self.parse_expr(1)?;
                    self.expect_token(TokenKind::RParen, "expected ')' after expression")?;
                    Ok(inner)
                }
            }
            TokenKind::Exists => {
                self.advance();
                self.expect_token(TokenKind::LParen, "expected '(' after EXISTS")?;
                let inner_start = self.peek_token().span;
                let query = self.parse_set_union(inner_start)?;
                self.expect_token(TokenKind::RParen, "expected ')' after EXISTS subquery")?;
                Ok(self.alloc(Expr::Extended(ExtendedExpr::Subquery {
                    query,
                    kind: SubqueryKind::Exists { negated: false },
                    value: None,
                })))
            }
            TokenKind::Null => {
                self.advance();
                Ok(self.alloc(Expr::Null))
            }
            TokenKind::True | TokenKind::False => {
                let value = token.kind == TokenKind::True;
                self.advance();
                Ok(self.alloc(Expr::Bool(value)))
            }
            TokenKind::StringLit => {
                let value = token.text.to_owned();
                self.advance();
                Ok(self.alloc(Expr::Str(value)))
            }
            TokenKind::Param => {
                let index = token.text[1..]
                    .parse::<usize>()
                    .map_err(|_| QueryError::Syntax {
                        message: "invalid parameter index".to_owned(),
                        span: token.span,
                    })?;
                if index == 0 {
                    return Err(QueryError::Syntax {
                        message: "parameter indices start at 1 ($1)".to_owned(),
                        span: token.span,
                    });
                }
                self.advance();
                Ok(self.alloc(Expr::Param(index)))
            }
            TokenKind::Number => {
                let text = token.text;
                self.advance();
                if text.contains('.') {
                    let value = text.parse::<f64>().map_err(|_| QueryError::Syntax {
                        message: "invalid float literal".to_owned(),
                        span: token.span,
                    })?;
                    Ok(self.alloc(Expr::Float(value)))
                } else {
                    let value = text.parse::<i64>().map_err(|_| QueryError::Syntax {
                        message: "integer literal out of range".to_owned(),
                        span: token.span,
                    })?;
                    Ok(self.alloc(Expr::Int(value)))
                }
            }
            TokenKind::TimeBucket => {
                self.advance();
                self.expect_token(TokenKind::LParen, "expected '(' after TIME_BUCKET")?;
                let width_token = self.peek_token();
                let width = if self.check(TokenKind::StringLit) {
                    self.advance();
                    let nanos =
                        parse_interval(width_token.text).map_err(|error| QueryError::Syntax {
                            message: error.to_string(),
                            span: width_token.span,
                        })?;
                    self.alloc(Expr::Int(nanos))
                } else if self.check(TokenKind::Param) {
                    let index =
                        width_token.text[1..]
                            .parse::<usize>()
                            .map_err(|_| QueryError::Syntax {
                                message: "invalid parameter index".to_owned(),
                                span: width_token.span,
                            })?;
                    self.advance();
                    self.alloc(Expr::Param(index))
                } else {
                    self.parse_expr(1)?
                };
                self.expect_token(TokenKind::Comma, "expected ',' after TIME_BUCKET width")?;
                let ts = self.parse_expr(1)?;
                let origin = if self.eat(TokenKind::Comma) {
                    Some(self.parse_expr(1)?)
                } else {
                    None
                };
                self.expect_token(TokenKind::RParen, "expected ')' after TIME_BUCKET")?;
                Ok(self.alloc(Expr::TimeBucket { width, ts, origin }))
            }
            TokenKind::RowNumber | TokenKind::Rank | TokenKind::DenseRank => {
                let func = match token.kind {
                    TokenKind::RowNumber => WindowFunc::RowNumber,
                    TokenKind::Rank => WindowFunc::Rank,
                    _ => WindowFunc::DenseRank,
                };
                self.advance();
                self.expect_token(TokenKind::LParen, "expected '(' after window function")?;
                self.expect_token(TokenKind::RParen, "expected ')' after window function")?;
                let (partition_by, order_by, frame) = self.parse_over()?;
                Ok(self.alloc(Expr::Window {
                    func,
                    arg: None,
                    partition_by,
                    order_by,
                    frame,
                }))
            }
            TokenKind::Count
            | TokenKind::Sum
            | TokenKind::Avg
            | TokenKind::Min
            | TokenKind::Max => {
                let func = match token.kind {
                    TokenKind::Count => AggFunc::Count,
                    TokenKind::Sum => AggFunc::Sum,
                    TokenKind::Avg => AggFunc::Avg,
                    TokenKind::Min => AggFunc::Min,
                    _ => AggFunc::Max,
                };
                self.advance();
                self.expect_token(TokenKind::LParen, "expected '(' after aggregate name")?;
                let func = if self.eat(TokenKind::Distinct) {
                    match func {
                        AggFunc::Count => AggFunc::CountDistinct,
                        AggFunc::Sum => AggFunc::SumDistinct,
                        AggFunc::Avg => AggFunc::AvgDistinct,
                        _ => return self.syntax("DISTINCT is only valid for COUNT, SUM and AVG"),
                    }
                } else {
                    func
                };
                let arg = if self.eat(TokenKind::Star) {
                    self.alloc(Expr::Field {
                        path: vec!["*".to_owned()],
                    })
                } else {
                    self.parse_expr(1)?
                };
                self.expect_token(TokenKind::RParen, "expected ')' after aggregate argument")?;
                if self.check(TokenKind::Over) {
                    let window_func = match func {
                        AggFunc::Count => WindowFunc::Count,
                        AggFunc::Sum => WindowFunc::Sum,
                        AggFunc::Avg => WindowFunc::Avg,
                        AggFunc::Min => WindowFunc::Min,
                        AggFunc::Max => WindowFunc::Max,
                        _ => WindowFunc::Count,
                    };
                    let (partition_by, order_by, frame) = self.parse_over()?;
                    Ok(self.alloc(Expr::Window {
                        func: window_func,
                        arg: Some(arg),
                        partition_by,
                        order_by,
                        frame,
                    }))
                } else {
                    Ok(self.alloc(Expr::Call { func, arg }))
                }
            }
            TokenKind::Bm25 => {
                self.advance();
                self.expect_token(TokenKind::LParen, "expected '(' after BM25")?;
                self.expect_token(TokenKind::RParen, "expected ')' after BM25")?;
                let arg = self.alloc(Expr::Field {
                    path: vec!["*".to_owned()],
                });
                Ok(self.alloc(Expr::Call {
                    func: AggFunc::Bm25,
                    arg,
                }))
            }
            TokenKind::Case => self.parse_case(),
            TokenKind::Coalesce => {
                self.advance();
                let args = self.parse_scalar_args()?;
                if args.is_empty() {
                    return self.syntax("COALESCE requires at least one argument");
                }
                Ok(self.alloc(Expr::Extended(ExtendedExpr::Coalesce(args))))
            }
            TokenKind::NullIf => {
                self.advance();
                let args = self.parse_scalar_args()?;
                if args.len() != 2 {
                    return self.syntax("NULLIF requires exactly two arguments");
                }
                Ok(self.alloc(Expr::Extended(ExtendedExpr::NullIf {
                    left: args[0],
                    right: args[1],
                })))
            }
            TokenKind::LBracket => {
                self.advance();
                let mut values = Vec::new();
                if !self.check(TokenKind::RBracket) {
                    loop {
                        let number =
                            self.expect_token(TokenKind::Number, "expected vector element")?;
                        let value = number.text.parse::<f32>().map_err(|_| QueryError::Syntax {
                            message: "invalid vector element".to_owned(),
                            span: number.span,
                        })?;
                        values.push(value);
                        if !self.eat(TokenKind::Comma) {
                            break;
                        }
                    }
                }
                self.expect_token(TokenKind::RBracket, "expected ']' after vector")?;
                Ok(self.alloc(Expr::Vector(values)))
            }
            TokenKind::Left | TokenKind::Right if self.peek_at(1) == TokenKind::LParen => {
                let name = if token.kind == TokenKind::Left {
                    "LEFT"
                } else {
                    "RIGHT"
                };
                self.advance();
                let args = self.parse_scalar_args()?;
                Ok(self.alloc(Expr::Extended(ExtendedExpr::Func {
                    name: name.to_owned(),
                    args,
                })))
            }
            TokenKind::Ident => {
                let first = token.text.to_owned();
                // PostgreSQL's `CAST(expr AS type)` form used by ORM catalog
                // queries, equivalent to the postfix `expr::type` operator.
                if first.eq_ignore_ascii_case("CAST") && self.peek_at(1) == TokenKind::LParen {
                    self.advance();
                    self.advance();
                    let expr = self.parse_expr(1)?;
                    self.expect_token(TokenKind::As, "expected AS in CAST")?;
                    let type_name = self.parse_name_token("expected type name in CAST")?;
                    self.expect_token(TokenKind::RParen, "expected ')' after CAST")?;
                    return Ok(self.alloc(Expr::Cast { expr, type_name }));
                }
                self.advance();
                if self.check(TokenKind::LParen) {
                    let name = first.to_ascii_uppercase();
                    if !is_scalar_func(&name) {
                        return self.syntax("unknown scalar function");
                    }
                    let args = self.parse_scalar_args()?;
                    if matches!(name.as_str(), "GREATEST" | "LEAST") && args.is_empty() {
                        return self.syntax("GREATEST and LEAST require at least one argument");
                    }
                    return Ok(self.alloc(Expr::Extended(ExtendedExpr::Func { name, args })));
                }
                if self.eat(TokenKind::Colon) {
                    let key = self.parse_ident("expected record key after ':'")?;
                    return Ok(self.alloc(Expr::RecordId { table: first, key }));
                }
                let mut path = vec![first];
                while self.eat(TokenKind::Dot) {
                    // PostgreSQL drivers call catalog helpers with a
                    // `pg_catalog.` qualifier, e.g. `pg_catalog.version()` or
                    // `pg_catalog.format_type(a.atttypid, a.atttypmod)`.
                    let system = match self.peek() {
                        TokenKind::Version => Some("version"),
                        TokenKind::CurrentUser => Some("current_user"),
                        TokenKind::CurrentSchema => Some("current_schema"),
                        TokenKind::CurrentDatabase => Some("current_database"),
                        _ => None,
                    };
                    if let Some(name) = system {
                        self.advance();
                        if self.eat(TokenKind::LParen) {
                            self.expect_token(TokenKind::RParen, "expected ')' after function")?;
                        }
                        return Ok(self.alloc(Expr::SystemFunc(name.to_owned())));
                    }
                    // `LEFT`/`RIGHT` are JOIN keywords, but `pg_catalog.left(...)`
                    // is still a scalar function call.
                    if matches!(self.peek(), TokenKind::Left | TokenKind::Right)
                        && self.peek_at(1) == TokenKind::LParen
                    {
                        let name = if self.peek() == TokenKind::Left {
                            "LEFT"
                        } else {
                            "RIGHT"
                        };
                        self.advance();
                        path.push(name.to_owned());
                        break;
                    }
                    path.push(self.parse_ident("expected field after '.'")?);
                }
                if self.check(TokenKind::LParen) {
                    let name = path
                        .last()
                        .cloned()
                        .unwrap_or_default()
                        .to_ascii_uppercase();
                    if !is_scalar_func(&name) {
                        return self.syntax("unknown function");
                    }
                    let args = self.parse_scalar_args()?;
                    if matches!(name.as_str(), "GREATEST" | "LEAST") && args.is_empty() {
                        return self.syntax("GREATEST and LEAST require at least one argument");
                    }
                    return Ok(self.alloc(Expr::Extended(ExtendedExpr::Func { name, args })));
                }
                Ok(self.alloc(Expr::Field { path }))
            }
            TokenKind::Version
            | TokenKind::CurrentUser
            | TokenKind::CurrentSchema
            | TokenKind::CurrentDatabase => {
                let name = match token.kind {
                    TokenKind::Version => "version",
                    TokenKind::CurrentUser => "current_user",
                    TokenKind::CurrentSchema => "current_schema",
                    _ => "current_database",
                };
                self.advance();
                if self.eat(TokenKind::LParen) {
                    self.expect_token(TokenKind::RParen, "expected ')' after function")?;
                }
                Ok(self.alloc(Expr::SystemFunc(name.to_owned())))
            }
            TokenKind::Excluded => {
                self.advance();
                self.expect_token(TokenKind::Dot, "expected '.' after EXCLUDED")?;
                let column = self.parse_ident("expected column after EXCLUDED.")?;
                Ok(self.alloc(Expr::Field {
                    path: vec!["excluded".to_owned(), column],
                }))
            }
            _ => self.syntax("expected expression"),
        }
    }
}

fn binary_op(kind: TokenKind) -> Option<BinaryOp> {
    Some(match kind {
        TokenKind::Or => BinaryOp::Or,
        TokenKind::And => BinaryOp::And,
        TokenKind::Eq => BinaryOp::Eq,
        TokenKind::Ne => BinaryOp::Ne,
        TokenKind::Lt => BinaryOp::Lt,
        TokenKind::Le => BinaryOp::Le,
        TokenKind::Gt => BinaryOp::Gt,
        TokenKind::Ge => BinaryOp::Ge,
        TokenKind::Plus => BinaryOp::Add,
        TokenKind::Minus => BinaryOp::Sub,
        TokenKind::Star => BinaryOp::Mul,
        TokenKind::Slash => BinaryOp::Div,
        TokenKind::Percent => BinaryOp::Mod,
        TokenKind::At => BinaryOp::Matches,
        TokenKind::DistArrow => BinaryOp::VectorDistance,
        TokenKind::Concat => BinaryOp::Concat,
        _ => return None,
    })
}

/// Scalar functions accepted by the Wave 1 PostgreSQL compatibility layer.
fn is_scalar_func(name: &str) -> bool {
    matches!(
        name,
        "ABS"
            | "ROUND"
            | "FLOOR"
            | "CEIL"
            | "CEILING"
            | "LOWER"
            | "UPPER"
            | "LENGTH"
            | "CHAR_LENGTH"
            | "CHARACTER_LENGTH"
            | "OCTET_LENGTH"
            | "TRIM"
            | "BTRIM"
            | "SUBSTRING"
            | "SUBSTR"
            | "GREATEST"
            | "LEAST"
            | "CONCAT"
            | "CONCAT_WS"
            | "REPLACE"
            | "LEFT"
            | "RIGHT"
            | "LPAD"
            | "RPAD"
            | "LTRIM"
            | "RTRIM"
            | "STRPOS"
            | "REVERSE"
            | "REPEAT"
            | "INITCAP"
            | "SPLIT_PART"
            | "MOD"
            | "DIV"
            | "POWER"
            | "POW"
            | "SQRT"
            | "CBRT"
            | "SIGN"
            | "TRUNC"
            | "LN"
            | "LOG"
            | "LOG10"
            | "EXP"
            | "PI"
            | "DEGREES"
            | "RADIANS"
            | "SIN"
            | "COS"
            | "TAN"
            | "ASIN"
            | "ACOS"
            | "ATAN"
            | "ATAN2"
            // PostgreSQL catalog helper functions used by ORM reflection.
            | "FORMAT_TYPE"
            | "PG_TABLE_IS_VISIBLE"
            | "PG_TYPE_IS_VISIBLE"
            | "PG_COLLATION_IS_VISIBLE"
            | "PG_INDEX_COLUMN_IS_VISIBLE"
            | "PG_GET_EXPR"
            | "PG_GET_CONSTRAINTDEF"
            | "PG_GET_INDEXDEF"
            | "PG_GET_VIEWDEF"
            | "PG_GET_SERIAL_SEQUENCE"
            | "COL_DESCRIPTION"
            | "OBJ_DESCRIPTION"
            | "JSON_BUILD_OBJECT"
            | "ARRAY_AGG"
            | "MIN"
            | "MAX"
            | "BOOL_AND"
            | "UNNEST"
            | "GENERATE_SUBSCRIPTS"
            | "CURRENT_SETTING"
    )
}

fn field_type_from_name(name: &str) -> Option<FieldType> {
    Some(match name.to_ascii_uppercase().as_str() {
        "NULL" => FieldType::Null,
        "BOOL" | "BOOLEAN" => FieldType::Bool,
        "INT" | "INT64" | "INTEGER" | "INT4" | "SERIAL" | "SERIAL4" | "BIGSERIAL" => {
            FieldType::Int64
        }
        "FLOAT" | "FLOAT64" | "DOUBLE PRECISION" | "REAL" | "DOUBLE" => FieldType::Float64,
        "DECIMAL" => FieldType::Decimal,
        "STRING" | "TEXT" | "VARCHAR" | "CHARACTER VARYING" | "CHAR" => FieldType::String,
        "BYTES" | "BLOB" => FieldType::Bytes,
        "TIMESTAMP" => FieldType::Timestamp,
        "RECORDID" => FieldType::RecordId,
        "VECTOR" => FieldType::Vector,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pratt_precedence_is_correct() -> Result<()> {
        let mut arena = QueryArena::new();
        let root = PrattParser::new("SELECT * FROM t WHERE a = 1 AND b > 2 OR c < 3", &mut arena)?
            .parse()?;
        let stmt = arena.get(root).ok_or("missing statement")?;
        let StatementKind::Select {
            filter: Some(filter),
            ..
        } = &stmt.kind
        else {
            return Err("expected SELECT with WHERE".into());
        };
        let or = arena.get(*filter).ok_or("missing OR")?;
        let Expr::Binary {
            op: BinaryOp::Or,
            left,
            right,
        } = or
        else {
            return Err("expected OR at root".into());
        };
        let and = arena.get(*left).ok_or("missing AND")?;
        assert!(matches!(
            and,
            Expr::Binary {
                op: BinaryOp::And,
                ..
            }
        ));
        assert!(matches!(
            arena.get(*right),
            Some(Expr::Binary {
                op: BinaryOp::Lt,
                ..
            })
        ));

        let root2 =
            PrattParser::new("SELECT * FROM t WHERE 2 + 3 * 4 = 14", &mut arena)?.parse()?;
        let stmt2 = arena.get(root2).ok_or("missing statement 2")?;
        let StatementKind::Select {
            filter: Some(filter2),
            ..
        } = &stmt2.kind
        else {
            return Err("expected second WHERE".into());
        };
        let eq = arena.get(*filter2).ok_or("missing equality")?;
        let Expr::Binary { left, .. } = eq else {
            return Err("expected equality".into());
        };
        let add = arena.get(*left).ok_or("missing addition")?;
        let Expr::Binary {
            op: BinaryOp::Add,
            right: mul,
            ..
        } = add
        else {
            return Err("expected addition".into());
        };
        assert!(matches!(
            arena.get(*mul),
            Some(Expr::Binary {
                op: BinaryOp::Mul,
                ..
            })
        ));
        Ok(())
    }

    #[test]
    fn all_statement_forms_parse() -> Result<()> {
        let mut arena = QueryArena::new();
        let sql = [
            "CREATE TABLE users STRICT (id STRING NOT NULL, age INT, name STRING)",
            "DROP TABLE users",
            "ANALYZE TABLE users",
            "INSERT INTO users (id, age) VALUES ('alice', 30), ('bob', 40)",
            "SELECT COUNT(*) AS total FROM users WHERE age >= 18 GROUP BY id ORDER BY age DESC LIMIT 5 OFFSET 1",
            "UPDATE users:alice SET age = 31 WHERE age < 40",
            "DELETE FROM users WHERE id = 'bob'",
            "EXPLAIN SELECT * FROM users->follows->users WHERE id = 'alice'",
            "SELECT author.name FROM users WHERE author:alice = true",
        ];
        for text in sql {
            let root = PrattParser::new(text, &mut arena)?.parse()?;
            let stmt = arena.get(root).ok_or("missing statement")?;
            assert!(!stmt.span.is_empty(), "empty span for {text}");
        }
        assert!(!arena.is_empty());
        Ok(())
    }

    #[test]
    fn postgres_orm_syntax_parses() -> Result<()> {
        let mut arena = QueryArena::new();
        let sql = [
            "CREATE TABLE nodes (id SERIAL NOT NULL, hostname VARCHAR NOT NULL, \
             region VARCHAR NOT NULL, active BOOLEAN NOT NULL, PRIMARY KEY (id), UNIQUE (hostname))",
            "CREATE TABLE metrics (id SERIAL NOT NULL, node_id INTEGER NOT NULL, \
             ts INTEGER NOT NULL, cpu DOUBLE PRECISION NOT NULL, PRIMARY KEY (id))",
            "SELECT pg_catalog.pg_class.relname FROM pg_catalog.pg_class \
             JOIN pg_catalog.pg_namespace AS n ON n.oid = pg_catalog.pg_class.relnamespace \
             WHERE pg_catalog.pg_class.relkind = ANY (ARRAY['r', 'p']) \
             AND pg_catalog.pg_class.relpersistence != 't'",
            "SELECT pg_catalog.format_type(a.atttypid, a.atttypmod) AS format_type \
             FROM pg_catalog.pg_attribute a",
            "SELECT CAST(CAST(a.attrelid AS REGCLASS) AS TEXT) FROM pg_catalog.pg_attribute a",
            "SELECT attr.attname AS \"default\" FROM pg_catalog.pg_attribute attr \
             WHERE attr.attidentity IS true",
            "SHOW transaction isolation level",
            "SAVEPOINT \"sp_1\"",
            "ROLLBACK TO SAVEPOINT \"sp_1\"",
            "RELEASE \"sp_1\"",
            "DEALLOCATE ALL",
            "SELECT u.name, s.points FROM users u RIGHT JOIN scores s ON u.id = s.user_id",
            "SELECT u.name, s.points FROM users u RIGHT OUTER JOIN scores s ON u.id = s.user_id",
            "SELECT u.name, s.points FROM users u FULL JOIN scores s ON u.id = s.user_id",
            "SELECT u.name, s.points FROM users u FULL OUTER JOIN scores s ON u.id = s.user_id",
            "SELECT MOD(7, 3), SQRT(9), PI(), LOG(2, 8), ATAN2(0, 1)",
            "SELECT pg_catalog.sqrt(16), pg_catalog.power(2, 3)",
        ];
        for text in sql {
            let root = PrattParser::new(text, &mut arena)?.parse()?;
            assert!(arena.get(root).is_some(), "missing AST for {text}");
        }
        Ok(())
    }

    #[test]
    fn copy_statements_parse_with_options() -> Result<()> {
        use crate::ast::{CopyDirection, CopyFormat};

        let mut arena = QueryArena::new();
        let root = PrattParser::new(
            "COPY users (id, name) FROM STDIN WITH (FORMAT csv, DELIMITER '|', NULL 'NA', HEADER true, QUOTE '\"', ESCAPE '#')",
            &mut arena,
        )?
        .parse()?;
        let statement = arena.get(root).ok_or("missing statement")?;
        match &statement.kind {
            StatementKind::Copy { spec } => {
                assert_eq!(spec.direction, CopyDirection::FromStdin);
                assert_eq!(spec.table, "users");
                assert_eq!(spec.columns, ["id", "name"]);
                assert_eq!(spec.options.format, CopyFormat::Csv);
                assert_eq!(spec.options.delimiter, "|");
                assert_eq!(spec.options.null, "NA");
                assert!(spec.options.header);
                assert_eq!(spec.options.quote, "\"");
            }
            other => return Err(format!("expected COPY, got {other:?}").into()),
        }

        let root = PrattParser::new(
            "COPY (SELECT id, name FROM users WHERE id = 'x') TO STDOUT (FORMAT csv, HEADER)",
            &mut arena,
        )?
        .parse()?;
        let statement = arena.get(root).ok_or("missing statement")?;
        match &statement.kind {
            StatementKind::Copy { spec } => {
                assert_eq!(spec.direction, CopyDirection::ToStdout);
                assert_eq!(spec.options.format, CopyFormat::Csv);
                assert!(spec.options.header);
                assert_eq!(
                    spec.query.as_deref(),
                    Some("SELECT id, name FROM users WHERE id = 'x'")
                );
            }
            other => return Err(format!("expected COPY, got {other:?}").into()),
        }

        let root = PrattParser::new("COPY users FROM STDIN", &mut arena)?.parse()?;
        let statement = arena.get(root).ok_or("missing statement")?;
        match &statement.kind {
            StatementKind::Copy { spec } => {
                assert_eq!(spec.options.delimiter, "\t");
                assert_eq!(spec.options.null, "\\N");
                assert!(!spec.options.header);
            }
            other => return Err(format!("expected COPY, got {other:?}").into()),
        }
        Ok(())
    }

    #[test]
    fn syntax_errors_carry_spans_and_arena_resets() -> Result<()> {
        let mut arena = QueryArena::new();
        let err = PrattParser::new("SELECT FROM t", &mut arena)?.parse();
        assert!(matches!(err, Err(QueryError::Syntax { span, .. }) if span.start == 7));
        for _ in 0..20 {
            let root = PrattParser::new("SELECT * FROM t WHERE a = 1", &mut arena)?.parse()?;
            assert!(arena.get(root).is_some());
        }
        let before = arena.len();
        arena.reset();
        assert_eq!(arena.len(), 0);
        assert!(before > 0);
        Ok(())
    }
}
