//! Zero-copy TQL lexer with line/column source spans.

use std::fmt;

use crate::error::{QueryError, Result};

/// Byte span and start position of a token in the source text.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Default)]
pub struct Span {
    /// Start byte offset (inclusive).
    pub start: usize,
    /// End byte offset (exclusive).
    pub end: usize,
    /// One-based line of the first byte.
    pub line: usize,
    /// One-based column of the first byte.
    pub column: usize,
}

impl Span {
    /// Creates a span.
    #[must_use]
    pub const fn new(start: usize, end: usize, line: usize, column: usize) -> Self {
        Self {
            start,
            end,
            line,
            column,
        }
    }

    /// Length in bytes.
    #[must_use]
    pub const fn len(self) -> usize {
        self.end - self.start
    }

    /// Returns `true` for a zero-length span.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.start == self.end
    }

    /// Merges this span with another, keeping the earlier start position.
    #[must_use]
    pub fn join(self, other: Self) -> Self {
        Self {
            start: self.start.min(other.start),
            end: self.end.max(other.end),
            line: self.line.min(other.line),
            column: if self.start <= other.start {
                self.column
            } else {
                other.column
            },
        }
    }
}

impl fmt::Display for Span {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:{} ({}..{})",
            self.line, self.column, self.start, self.end
        )
    }
}

/// Lexical category of a token.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum TokenKind {
    /// Unquoted identifier.
    Ident,
    /// Quoted string literal (text excludes quotes).
    StringLit,
    /// Integer or floating-point literal.
    Number,
    /// Positional parameter such as `$1` (text includes the `$`).
    Param,
    /// `CREATE`
    Create,
    /// `INDEX`
    Index,
    /// `FULLTEXT`
    Fulltext,
    /// `VECTOR`
    Vector,
    /// `UNIQUE`
    Unique,
    /// `ON`
    On,
    /// `JOIN`
    Join,
    /// `INNER` (of `INNER JOIN`).
    Inner,
    /// `LEFT`
    Left,
    /// `RIGHT`
    Right,
    /// `FULL` (of `FULL [OUTER] JOIN`).
    Full,
    /// `OUTER`
    Outer,
    /// `WITH`
    With,
    /// `CONFLICT`
    Conflict,
    /// `DO`
    Do,
    /// `NOTHING`
    Nothing,
    /// `EXCLUDED`
    Excluded,
    /// `RELATE`
    Relate,
    /// `UNRELATE`
    Unrelate,
    /// `TABLE`
    Table,
    /// `DROP`
    Drop,
    /// `ANALYZE`
    Analyze,
    /// `INSERT`
    Insert,
    /// `INTO`
    Into,
    /// `VALUES`
    Values,
    /// `SELECT`
    Select,
    /// `FROM`
    From,
    /// `WHERE`
    Where,
    /// `GROUP`
    Group,
    /// `DISTINCT`
    Distinct,
    /// `ALL` (set-operation modifier).
    All,
    /// `UNION`
    Union,
    /// `INTERSECT`
    Intersect,
    /// `EXCEPT`
    Except,
    /// `ALTER`
    Alter,
    /// `ADD`
    Add,
    /// `RENAME`
    Rename,
    /// `COLUMN`
    Column,
    /// `DEFAULT`
    Default,
    /// `NULLS`
    Nulls,
    /// `FIRST`
    First,
    /// `LAST`
    Last,
    /// `HAVING`
    Having,
    /// `BY`
    By,
    /// `ORDER`
    Order,
    /// `LIMIT`
    Limit,
    /// `OFFSET`
    Offset,
    /// `UPDATE`
    Update,
    /// `SET`
    Set,
    /// `DELETE`
    Delete,
    /// `EXPLAIN`
    Explain,
    /// `AS`
    As,
    /// `ASC`
    Asc,
    /// `DESC`
    Desc,
    /// `AND`
    And,
    /// `Or`
    Or,
    /// `NOT`
    Not,
    /// `NULL`
    Null,
    /// `TRUE`
    True,
    /// `FALSE`
    False,
    /// `STRICT`
    Strict,
    /// `HYBRID`
    Hybrid,
    /// `Flexible`
    Flexible,
    /// `COUNT`
    Count,
    /// `SUM`
    Sum,
    /// `AVG`
    Avg,
    /// `MIN`
    Min,
    /// `MAX`
    Max,
    /// `BM25`
    Bm25,
    /// `TIME_BUCKET`
    TimeBucket,
    /// `ROW_NUMBER`
    RowNumber,
    /// `RANK`
    Rank,
    /// `DENSE_RANK`
    DenseRank,
    /// `OVER`
    Over,
    /// `PARTITION`
    Partition,
    /// `ROWS`
    Rows,
    /// `BETWEEN`
    Between,
    /// `IF` (for `IF [NOT] EXISTS` DDL clauses).
    If,
    /// `EXISTS` (for `IF [NOT] EXISTS` DDL clauses and `IS [NOT] EXISTS`).
    Exists,
    /// `TRUNCATE`
    Truncate,
    /// `BEGIN`
    Begin,
    /// `START` (of `START TRANSACTION`).
    Start,
    /// `COMMIT`
    Commit,
    /// `ROLLBACK`
    Rollback,
    /// `TRANSACTION`
    Transaction,
    /// `WORK` (optional transaction suffix).
    Work,
    /// `READ` (transaction access mode / isolation levels).
    Read,
    /// `ONLY` (transaction access mode).
    Only,
    /// `WRITE` (transaction access mode).
    Write,
    /// `ISOLATION`
    Isolation,
    /// `LEVEL`
    Level,
    /// `UNCOMMITTED`
    Uncommitted,
    /// `COMMITTED`
    Committed,
    /// `REPEATABLE`
    Repeatable,
    /// `SERIALIZABLE`
    Serializable,
    /// `CHARACTERISTICS`
    Characteristics,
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
    /// `COALESCE`
    Coalesce,
    /// `NULLIF`
    NullIf,
    /// `LIKE`
    Like,
    /// `ILIKE`
    Ilike,
    /// `IN`
    In,
    /// `IS`
    Is,
    /// `ESCAPE`
    Escape,
    /// `||` string concatenation.
    Concat,
    /// `UNBOUNDED`
    Unbounded,
    /// `PRECEDING`
    Preceding,
    /// `FOLLOWING`
    Following,
    /// `CURRENT`
    Current,
    /// `ROW`
    RowKeyword,
    /// `BACKUP`
    Backup,
    /// `RESTORE`
    Restore,
    /// `DATABASE`
    Database,
    /// `TO`
    To,
    /// `VERSION` (handshake function and statement).
    Version,
    /// `SHOW` session parameter statement.
    Show,
    /// `RETURNING` clause on a mutation.
    Returning,
    /// `SESSION` scope for `SET`.
    Session,
    /// `LOCAL` scope for `SET`.
    Local,
    /// `NAMES` (character set) for `SET NAMES`.
    Names,
    /// `CURRENT_USER` handshake function.
    CurrentUser,
    /// `CURRENT_SCHEMA` handshake function.
    CurrentSchema,
    /// `CURRENT_DATABASE` handshake function.
    CurrentDatabase,
    /// `[`
    LBracket,
    /// `]`
    RBracket,
    /// `@@`
    At,
    /// `<->`
    DistArrow,
    /// `(`
    LParen,
    /// `)`
    RParen,
    /// `,`
    Comma,
    /// `*`
    Star,
    /// `;`
    Semicolon,
    /// `::` PostgreSQL-style cast operator.
    ColonColon,
    /// `.`
    Dot,
    /// `->`
    Arrow,
    /// `:`
    Colon,
    /// `=`
    Eq,
    /// `!=` / `<>`
    Ne,
    /// `<`
    Lt,
    /// `<=`
    Le,
    /// `>`
    Gt,
    /// `>=`
    Ge,
    /// `+`
    Plus,
    /// `-`
    Minus,
    /// `/`
    Slash,
    /// `%`
    Percent,
    /// End of input.
    Eof,
}

impl TokenKind {
    fn keyword(word: &str) -> Option<Self> {
        Some(match word {
            "CREATE" => Self::Create,
            "INDEX" => Self::Index,
            "FULLTEXT" => Self::Fulltext,
            "VECTOR" => Self::Vector,
            "UNIQUE" => Self::Unique,
            "ON" => Self::On,
            "JOIN" => Self::Join,
            "INNER" => Self::Inner,
            "LEFT" => Self::Left,
            "RIGHT" => Self::Right,
            "FULL" => Self::Full,
            "OUTER" => Self::Outer,
            "WITH" => Self::With,
            "CONFLICT" => Self::Conflict,
            "DO" => Self::Do,
            "NOTHING" => Self::Nothing,
            "EXCLUDED" => Self::Excluded,
            "RELATE" => Self::Relate,
            "UNRELATE" => Self::Unrelate,
            "TABLE" => Self::Table,
            "DROP" => Self::Drop,
            "ANALYZE" => Self::Analyze,
            "INSERT" => Self::Insert,
            "INTO" => Self::Into,
            "VALUES" => Self::Values,
            "SELECT" => Self::Select,
            "FROM" => Self::From,
            "WHERE" => Self::Where,
            "GROUP" => Self::Group,
            "DISTINCT" => Self::Distinct,
            "ALL" => Self::All,
            "UNION" => Self::Union,
            "INTERSECT" => Self::Intersect,
            "EXCEPT" => Self::Except,
            "ALTER" => Self::Alter,
            "ADD" => Self::Add,
            "RENAME" => Self::Rename,
            "COLUMN" => Self::Column,
            "DEFAULT" => Self::Default,
            "NULLS" => Self::Nulls,
            "FIRST" => Self::First,
            "LAST" => Self::Last,
            "HAVING" => Self::Having,
            "BY" => Self::By,
            "ORDER" => Self::Order,
            "LIMIT" => Self::Limit,
            "OFFSET" => Self::Offset,
            "UPDATE" => Self::Update,
            "SET" => Self::Set,
            "DELETE" => Self::Delete,
            "EXPLAIN" => Self::Explain,
            "AS" => Self::As,
            "ASC" => Self::Asc,
            "DESC" => Self::Desc,
            "AND" => Self::And,
            "OR" => Self::Or,
            "NOT" => Self::Not,
            "NULL" => Self::Null,
            "TRUE" => Self::True,
            "FALSE" => Self::False,
            "STRICT" => Self::Strict,
            "HYBRID" => Self::Hybrid,
            "FLEXIBLE" => Self::Flexible,
            "COUNT" => Self::Count,
            "SUM" => Self::Sum,
            "AVG" => Self::Avg,
            "MIN" => Self::Min,
            "MAX" => Self::Max,
            "BM25" => Self::Bm25,
            "TIME_BUCKET" => Self::TimeBucket,
            "ROW_NUMBER" => Self::RowNumber,
            "RANK" => Self::Rank,
            "DENSE_RANK" => Self::DenseRank,
            "OVER" => Self::Over,
            "PARTITION" => Self::Partition,
            "ROWS" => Self::Rows,
            "BETWEEN" => Self::Between,
            "IF" => Self::If,
            "EXISTS" => Self::Exists,
            "TRUNCATE" => Self::Truncate,
            "BEGIN" => Self::Begin,
            "START" => Self::Start,
            "COMMIT" => Self::Commit,
            "ROLLBACK" => Self::Rollback,
            "TRANSACTION" => Self::Transaction,
            "WORK" => Self::Work,
            "READ" => Self::Read,
            "ONLY" => Self::Only,
            "WRITE" => Self::Write,
            "ISOLATION" => Self::Isolation,
            "LEVEL" => Self::Level,
            "UNCOMMITTED" => Self::Uncommitted,
            "COMMITTED" => Self::Committed,
            "REPEATABLE" => Self::Repeatable,
            "SERIALIZABLE" => Self::Serializable,
            "CHARACTERISTICS" => Self::Characteristics,
            "CASE" => Self::Case,
            "WHEN" => Self::When,
            "THEN" => Self::Then,
            "ELSE" => Self::Else,
            "END" => Self::End,
            "COALESCE" => Self::Coalesce,
            "NULLIF" => Self::NullIf,
            "LIKE" => Self::Like,
            "ILIKE" => Self::Ilike,
            "IN" => Self::In,
            "IS" => Self::Is,
            "ESCAPE" => Self::Escape,
            "UNBOUNDED" => Self::Unbounded,
            "PRECEDING" => Self::Preceding,
            "FOLLOWING" => Self::Following,
            "CURRENT" => Self::Current,
            "ROW" => Self::RowKeyword,
            "BACKUP" => Self::Backup,
            "RESTORE" => Self::Restore,
            "DATABASE" => Self::Database,
            "TO" => Self::To,
            "VERSION" => Self::Version,
            "SHOW" => Self::Show,
            "RETURNING" => Self::Returning,
            "SESSION" => Self::Session,
            "LOCAL" => Self::Local,
            "NAMES" => Self::Names,
            "CURRENT_USER" => Self::CurrentUser,
            "CURRENT_SCHEMA" => Self::CurrentSchema,
            "CURRENT_DATABASE" => Self::CurrentDatabase,
            _ => return None,
        })
    }
}

/// A borrowed token: `text` points directly into the input string.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Token<'a> {
    /// Lexical category.
    pub kind: TokenKind,
    /// Borrowed source text (quotes excluded for string literals).
    pub text: &'a str,
    /// Source span.
    pub span: Span,
}

/// Single-pass zero-copy TQL lexer.
pub struct Lexer<'a> {
    input: &'a [u8],
    pos: usize,
    line: usize,
    column: usize,
}

impl<'a> Lexer<'a> {
    /// Creates a lexer over `input`.
    #[must_use]
    pub fn new(input: &'a str) -> Self {
        Self {
            input: input.as_bytes(),
            pos: 0,
            line: 1,
            column: 1,
        }
    }

    /// Tokenises the entire input, ending with an [`TokenKind::Eof`] token.
    pub fn tokenize(mut self) -> Result<Vec<Token<'a>>> {
        let mut tokens = Vec::new();
        loop {
            self.skip_trivia();
            let start = self.pos;
            let span_start = (self.line, self.column);
            let Some(&byte) = self.input.get(self.pos) else {
                tokens.push(Token {
                    kind: TokenKind::Eof,
                    text: "",
                    span: Span::new(start, start, span_start.0, span_start.1),
                });
                return Ok(tokens);
            };

            if is_ident_start(byte) {
                while self
                    .input
                    .get(self.pos)
                    .copied()
                    .is_some_and(is_ident_continue)
                {
                    self.advance();
                }
                let text = self.slice(start);
                let kind =
                    TokenKind::keyword(&text.to_ascii_uppercase()).unwrap_or(TokenKind::Ident);
                tokens.push(self.token(kind, start, span_start));
                continue;
            }

            if byte == b'$' {
                self.advance();
                while self
                    .input
                    .get(self.pos)
                    .copied()
                    .is_some_and(|next| next.is_ascii_digit())
                {
                    self.advance();
                }
                if self.pos == start + 1 {
                    return Err(QueryError::Lex {
                        message: "expected parameter index after '$'".to_owned(),
                        span: Span::new(start, self.pos, span_start.0, span_start.1),
                    });
                }
                tokens.push(self.token(TokenKind::Param, start, span_start));
                continue;
            }

            if byte.is_ascii_digit() {
                while self
                    .input
                    .get(self.pos)
                    .copied()
                    .is_some_and(|next| next.is_ascii_digit())
                {
                    self.advance();
                }
                if self.input.get(self.pos) == Some(&b'.')
                    && self.input.get(self.pos + 1).is_some_and(u8::is_ascii_digit)
                {
                    self.advance();
                    while self
                        .input
                        .get(self.pos)
                        .copied()
                        .is_some_and(|next| next.is_ascii_digit())
                    {
                        self.advance();
                    }
                }
                tokens.push(self.token(TokenKind::Number, start, span_start));
                continue;
            }

            if byte == b'\'' || byte == b'"' {
                let quote = byte;
                self.advance();
                let content_start = self.pos;
                let mut closed = false;
                while let Some(&current) = self.input.get(self.pos) {
                    if current == b'\\' && self.input.get(self.pos + 1) == Some(&quote) {
                        self.advance();
                        self.advance();
                        continue;
                    }
                    if current == quote {
                        closed = true;
                        break;
                    }
                    self.advance();
                }
                if !closed {
                    return Err(QueryError::Lex {
                        message: "unterminated string literal".to_owned(),
                        span: Span::new(start, self.pos, span_start.0, span_start.1),
                    });
                }
                let text =
                    std::str::from_utf8(&self.input[content_start..self.pos]).map_err(|_| {
                        QueryError::Lex {
                            message: "string literal is not valid UTF-8".to_owned(),
                            span: Span::new(start, self.pos, span_start.0, span_start.1),
                        }
                    })?;
                tokens.push(Token {
                    kind: TokenKind::StringLit,
                    text,
                    span: Span::new(start, self.pos + 1, span_start.0, span_start.1),
                });
                self.advance(); // closing quote
                continue;
            }

            let (kind, width) = match byte {
                b'(' => (TokenKind::LParen, 1),
                b')' => (TokenKind::RParen, 1),
                b',' => (TokenKind::Comma, 1),
                b'*' => (TokenKind::Star, 1),
                b';' => (TokenKind::Semicolon, 1),
                b'.' => (TokenKind::Dot, 1),
                b':' => {
                    if self.input.get(self.pos + 1) == Some(&b':') {
                        (TokenKind::ColonColon, 2)
                    } else {
                        (TokenKind::Colon, 1)
                    }
                }
                b'+' => (TokenKind::Plus, 1),
                b'-' => {
                    if self.input.get(self.pos + 1) == Some(&b'>') {
                        (TokenKind::Arrow, 2)
                    } else {
                        (TokenKind::Minus, 1)
                    }
                }
                b'/' => (TokenKind::Slash, 1),
                b'%' => (TokenKind::Percent, 1),
                b'|' => {
                    if self.input.get(self.pos + 1) == Some(&b'|') {
                        (TokenKind::Concat, 2)
                    } else {
                        return Err(QueryError::Lex {
                            message: "unexpected '|' (use ||)".to_owned(),
                            span: Span::new(start, start + 1, span_start.0, span_start.1),
                        });
                    }
                }
                b'[' => (TokenKind::LBracket, 1),
                b']' => (TokenKind::RBracket, 1),
                b'@' => {
                    if self.input.get(self.pos + 1) == Some(&b'@') {
                        (TokenKind::At, 2)
                    } else {
                        return Err(QueryError::Lex {
                            message: "unexpected '@' (use @@)".to_owned(),
                            span: Span::new(start, start + 1, span_start.0, span_start.1),
                        });
                    }
                }
                b'=' => (TokenKind::Eq, 1),
                b'<' => {
                    if self.input.get(self.pos + 1) == Some(&b'-')
                        && self.input.get(self.pos + 2) == Some(&b'>')
                    {
                        (TokenKind::DistArrow, 3)
                    } else if self.input.get(self.pos + 1) == Some(&b'=') {
                        (TokenKind::Le, 2)
                    } else if self.input.get(self.pos + 1) == Some(&b'>') {
                        (TokenKind::Ne, 2)
                    } else {
                        (TokenKind::Lt, 1)
                    }
                }
                b'>' => {
                    if self.input.get(self.pos + 1) == Some(&b'=') {
                        (TokenKind::Ge, 2)
                    } else {
                        (TokenKind::Gt, 1)
                    }
                }
                b'!' => {
                    if self.input.get(self.pos + 1) == Some(&b'=') {
                        (TokenKind::Ne, 2)
                    } else {
                        return Err(QueryError::Lex {
                            message: "unexpected '!' (use !=)".to_owned(),
                            span: Span::new(start, start + 1, span_start.0, span_start.1),
                        });
                    }
                }
                other => {
                    return Err(QueryError::Lex {
                        message: format!("unexpected byte 0x{other:02X}"),
                        span: Span::new(start, start + 1, span_start.0, span_start.1),
                    });
                }
            };
            for _ in 0..width {
                self.advance();
            }
            tokens.push(self.token(kind, start, span_start));
        }
    }

    fn token(&self, kind: TokenKind, start: usize, line_col: (usize, usize)) -> Token<'a> {
        Token {
            kind,
            text: self.slice(start),
            span: Span::new(start, self.pos, line_col.0, line_col.1),
        }
    }

    fn slice(&self, start: usize) -> &'a str {
        std::str::from_utf8(&self.input[start..self.pos]).unwrap_or("")
    }

    fn advance(&mut self) {
        if self.pos < self.input.len() {
            if self.input[self.pos] == b'\n' {
                self.line += 1;
                self.column = 1;
            } else {
                self.column += 1;
            }
            self.pos += 1;
        }
    }

    fn skip_trivia(&mut self) {
        loop {
            match self.input.get(self.pos) {
                Some(byte) if byte.is_ascii_whitespace() => self.advance(),
                Some(b'-') if self.input.get(self.pos + 1) == Some(&b'-') => {
                    while self.input.get(self.pos).is_some_and(|byte| *byte != b'\n') {
                        self.advance();
                    }
                }
                _ => return,
            }
        }
    }
}

fn is_ident_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_'
}

fn is_ident_continue(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte >= 0x80
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_borrow_the_source_and_carry_spans() {
        let source = "SELECT a, b FROM users WHERE id = 'alice' AND age >= 18;";
        let tokens = Lexer::new(source).tokenize().expect("tokenize");
        assert_eq!(
            tokens.first().map(|token| token.kind),
            Some(TokenKind::Select)
        );
        assert!(tokens
            .iter()
            .any(|token| token.kind == TokenKind::Ident && token.text == "users"));
        assert!(tokens
            .iter()
            .any(|token| token.kind == TokenKind::StringLit && token.text == "alice"));
        assert!(tokens.iter().any(|token| token.kind == TokenKind::Ge));
        assert_eq!(tokens.last().map(|token| token.kind), Some(TokenKind::Eof));

        let ident = tokens
            .iter()
            .find(|token| token.kind == TokenKind::Ident && token.text == "users")
            .expect("users token");
        assert!(std::ptr::eq(
            ident.text.as_ptr(),
            source[ident.span.start..].as_ptr()
        ));
        assert_eq!(ident.span.line, 1);
        assert!(ident.span.column > 1);
    }

    #[test]
    fn arrow_and_multiline_spans() {
        let source = "SELECT\n  a\nFROM users->follows->users";
        let tokens = Lexer::new(source).tokenize().expect("tokenize");
        let arrows: Vec<Token<'_>> = tokens
            .iter()
            .copied()
            .filter(|token| token.kind == TokenKind::Arrow)
            .collect();
        assert_eq!(arrows.len(), 2);
        let from = tokens
            .iter()
            .find(|token| token.kind == TokenKind::From)
            .expect("FROM");
        assert_eq!(from.span.line, 3);
        assert_eq!(from.span.column, 1);
    }

    #[test]
    fn lexical_errors_include_spans() {
        let unterminated = Lexer::new("SELECT 'oops").tokenize();
        assert!(matches!(
            unterminated,
            Err(QueryError::Lex { span, .. }) if span.line == 1 && span.start == 7
        ));
        let bad_symbol = Lexer::new("SELECT a ! b").tokenize();
        assert!(matches!(bad_symbol, Err(QueryError::Lex { .. })));
    }
}
