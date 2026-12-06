//! Splits a plain SQL dump into the statements a PostgreSQL or MySQL client would send, without a client.
//!
//! `database.dump.load.start` streams a caller's dump through this splitter into sqlx. The splitter is the client's
//! boundary: it decides where one statement ends, so it follows the client's own lexing rules, and it refuses every
//! client-side command instead of running one.
//!
//! - **PostgreSQL** (psql rules): `'…'` (with `''`), `E'…'` and `'…'` under `standard_conforming_strings = off` (with
//!   backslash escapes), `"…"`, `$tag$…$tag$`, `--` comments and nested `/* */`. `COPY … FROM stdin;` switches to copy
//!   data until a line `\.`. A backslash outside a literal is a psql meta-command: only the header `\restrict <key>`
//!   and its matching `\unrestrict <key>` (`pg_dump` 17.6 and later) are dropped; any other refuses the dump.
//!   Transaction control refuses too: the load is one transaction.
//! - **MySQL** (mysql client rules): `'…'` and `"…"` with backslash escapes unless the session's `sql_mode` has
//!   `NO_BACKSLASH_ESCAPES`, `` `…` ``, `#` and `-- ` comments, `/* */` (kept, so `/*!…*/` reaches the server) and the
//!   client's `DELIMITER` line. A backslash outside a literal is a client command and refuses the dump, as do the
//!   client's command words and a `USE` of another database.
//!
//! Text goes to sqlx as UTF-8. A MySQL `_binary '…'` literal with bytes that are not UTF-8 is rewritten as
//! `_binary X'…'`, the same bytes in hex; any other text that is not UTF-8 refuses the dump. Copy data is sent as bytes.

use std::io::{BufRead, Read};

/// Which client's rules split the dump.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dialect {
    Pg,
    My,
}

/// Whether a backslash escapes the next byte in a literal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Escapes {
    Backslash,
    Plain,
}

/// How the dump file is stored: a read failure of a gzip stream is the decompression's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    Plain,
    Gzip,
}

/// One unit for the server.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Item {
    /// A statement to run as it is.
    Statement { sql: String, line: u64 },
    /// `COPY … FROM stdin`: the statement, then [`Splitter::copy_data`] until it answers `None`.
    Copy { sql: String, line: u64 },
}

impl Item {
    pub(crate) fn line(&self) -> u64 {
        match self {
            Self::Statement { line, .. } | Self::Copy { line, .. } => *line,
        }
    }
}

/// Why the dump cannot be loaded as written. The text is public: a kind and a line number, never dump content.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Refusal {
    pub(crate) kind: &'static str,
    pub(crate) line: u64,
}

impl Refusal {
    /// The result's `error`: letters, digits, spaces and parentheses only.
    pub(crate) fn message(&self) -> String {
        match self.kind {
            "read failed" | "gzip failed" => self.kind.to_owned(),
            kind => format!("{kind} at line {}", self.line),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum State {
    Normal,
    Single(Escapes),
    Double(Escapes),
    Backtick,
    /// A PostgreSQL dollar-quoted body and its tag (between the dollars).
    Dollar(Vec<u8>),
    /// A block comment and its depth (PostgreSQL nests them).
    Block(u32),
}

/// PostgreSQL's restrict pair: the header may hold `\restrict <key>`, and only its `\unrestrict <key>` ends it.
#[derive(Debug, PartialEq, Eq)]
enum Restrict {
    Header,
    Held(Vec<u8>),
    Closed,
}

/// A literal's span in the statement buffer, for the MySQL `_binary` rewrite.
struct Literal {
    start: usize,
    end: usize,
    binary: Introducer,
}

/// Whether a MySQL literal follows the `_binary` introducer.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Introducer {
    Binary,
    Text,
}

/// What one lexing step did.
enum Step {
    Next,
    Done(Item),
}

/// The splitter over one dump stream.
pub(crate) struct Splitter<R> {
    reader: R,
    dialect: Dialect,
    source: Source,
    /// The statement cap in bytes: MySQL's `max_allowed_packet`, PostgreSQL's message bound.
    cap: usize,
    /// MySQL: the recorded database, the only one a `USE` may name.
    database: String,
    line: Vec<u8>,
    pos: usize,
    number: u64,
    eof: bool,
    state: State,
    statement: Vec<u8>,
    start_line: u64,
    /// The statement holds code, not only comments.
    code: bool,
    literals: Vec<Literal>,
    delimiter: Vec<u8>,
    /// Plain literals: MySQL's `NO_BACKSLASH_ESCAPES` is off, or PostgreSQL's `standard_conforming_strings` is off.
    escapes: Escapes,
    restrict: Restrict,
    copying: bool,
}

const COPY_CHUNK: usize = 1024 * 1024;

/// Bytes a statement line may hold past `cap`: a client delimiter is at most 16 bytes, then CR LF. Those bytes are not
/// part of the statement, so a statement of exactly `cap` bytes still loads. Anything longer is refused before the rest
/// of the line is read.
const LINE_ENDING: usize = 16 + 2;

const fn line_limit(cap: usize) -> usize {
    cap.saturating_add(LINE_ENDING)
}

const MYSQL_COMMANDS: &[&str] = &[
    "?",
    "charset",
    "clear",
    "connect",
    "edit",
    "ego",
    "exit",
    "go",
    "help",
    "nopager",
    "notee",
    "nowarning",
    "pager",
    "print",
    "prompt",
    "query_attributes",
    "quit",
    "rehash",
    "resetconnection",
    "source",
    "ssl_session_data_print",
    "status",
    "system",
    "tee",
    "warnings",
];

const PG_TRANSACTION: &[&str] = &["ABORT", "BEGIN", "COMMIT", "END", "ROLLBACK", "START"];

impl<R: BufRead> Splitter<R> {
    pub(crate) fn new(
        reader: R,
        dialect: Dialect,
        cap: usize,
        database: &str,
        source: Source,
    ) -> Self {
        Self {
            reader,
            dialect,
            source,
            cap,
            database: database.to_owned(),
            line: Vec::new(),
            pos: 0,
            number: 0,
            eof: false,
            state: State::Normal,
            statement: Vec::new(),
            start_line: 0,
            code: false,
            literals: Vec::new(),
            delimiter: b";".to_vec(),
            escapes: match dialect {
                Dialect::My => Escapes::Backslash,
                Dialect::Pg => Escapes::Plain,
            },
            restrict: Restrict::Header,
            copying: false,
        }
    }

    /// MySQL: the literal escapes of the session's `sql_mode`, read again after each `sql_mode` change.
    pub(crate) fn set_mysql_escapes(&mut self, escapes: Escapes) {
        if self.dialect == Dialect::My {
            self.escapes = escapes;
        }
    }

    fn refuse(&self, kind: &'static str) -> Refusal {
        Refusal {
            kind,
            line: if self.start_line == 0 {
                self.number
            } else {
                self.start_line
            },
        }
    }

    fn refuse_here(&mut self, kind: &'static str) -> Refusal {
        if self.start_line == 0 {
            self.start_line = self.number;
        }
        self.refuse(kind)
    }

    /// Reads the next line; `false` at the end of the stream.
    ///
    /// A statement line is read with `take` at `line_limit`. A line that is still going at that bound cannot fit a
    /// statement under the cap, so it is "statement too long" and the rest stays unread. Copy data is not a statement,
    /// so those lines are read whole.
    fn fill(&mut self) -> Result<bool, Refusal> {
        self.line.clear();
        self.pos = 0;
        if self.eof {
            return Ok(false);
        }
        let source = self.source;
        let number = self.number;
        let limit = line_limit(self.cap);
        let failed = |_| Refusal {
            kind: match source {
                Source::Gzip => "gzip failed",
                Source::Plain => "read failed",
            },
            line: number,
        };
        let read = if self.copying {
            self.reader
                .read_until(b'\n', &mut self.line)
                .map_err(failed)?
        } else {
            let bounded = u64::try_from(limit).unwrap_or(u64::MAX);
            self.reader
                .by_ref()
                .take(bounded)
                .read_until(b'\n', &mut self.line)
                .map_err(failed)?
        };
        if read == 0 {
            self.eof = true;
            return Ok(false);
        }
        self.number += 1;
        if !self.copying && read == limit && !self.line.ends_with(b"\n") {
            return Err(self.refuse("statement too long"));
        }
        Ok(true)
    }

    fn push(&mut self, byte: u8) -> Result<(), Refusal> {
        if self.statement.is_empty() && byte.is_ascii_whitespace() {
            return Ok(());
        }
        if self.start_line == 0 {
            self.start_line = self.number;
        }
        self.statement.push(byte);
        if self.statement.len() > self.cap {
            return Err(self.refuse("statement too long"));
        }
        Ok(())
    }

    /// Moves `count` bytes of the line into the statement.
    fn take(&mut self, count: usize) -> Result<(), Refusal> {
        for _ in 0..count {
            self.push(self.line[self.pos])?;
            self.pos += 1;
        }
        Ok(())
    }

    /// The next statement or copy, or `None` at the end of the dump.
    pub(crate) fn next_item(&mut self) -> Result<Option<Item>, Refusal> {
        if self.copying {
            return Err(self.refuse("copy data unread"));
        }
        loop {
            if self.pos >= self.line.len() {
                if !self.fill()? {
                    return self.finish_stream();
                }
                if self.line_directive()? {
                    continue;
                }
            }
            while self.pos < self.line.len() {
                if let Step::Done(item) = self.step()? {
                    return Ok(Some(item));
                }
            }
        }
    }

    /// At the end of the stream: a statement without its delimiter is still sent, as the clients do; an open literal or
    /// comment with code refuses.
    fn finish_stream(&mut self) -> Result<Option<Item>, Refusal> {
        match self.state {
            State::Normal => {}
            State::Block(_) if !self.code => {}
            _ => return Err(self.refuse("unterminated text")),
        }
        if !self.code {
            return Ok(None);
        }
        self.state = State::Normal;
        self.emit().map(Some)
    }

    /// Handles a line that is a client directive before it is lexed: `DELIMITER` (MySQL) and the restrict pair
    /// (PostgreSQL). Answers `true` when the line was consumed.
    fn line_directive(&mut self) -> Result<bool, Refusal> {
        if self.state != State::Normal || self.code {
            return Ok(false);
        }
        let text = trim_end(&self.line);
        let lead = text
            .iter()
            .position(|b| !b.is_ascii_whitespace())
            .unwrap_or(text.len());
        let text = text[lead..].to_vec();
        match self.dialect {
            Dialect::My => {
                let Some(rest) = strip_word(&text, b"delimiter") else {
                    return Ok(false);
                };
                let token = rest
                    .split(u8::is_ascii_whitespace)
                    .find(|part| !part.is_empty())
                    .unwrap_or_default();
                if token.is_empty() || token.contains(&b'\\') || token.len() > 16 {
                    return Err(self.refuse_here("client command"));
                }
                self.delimiter = token.to_vec();
                self.pos = self.line.len();
                Ok(true)
            }
            Dialect::Pg => {
                if text.first() != Some(&b'\\') {
                    return Ok(false);
                }
                let key = |rest: &[u8]| {
                    (!rest.is_empty() && rest.iter().all(u8::is_ascii_alphanumeric))
                        .then(|| rest.to_vec())
                };
                let consumed = if let Some(rest) = text.strip_prefix(b"\\restrict ") {
                    match (&self.restrict, key(rest)) {
                        (Restrict::Header, Some(found)) => Some(Restrict::Held(found)),
                        _ => None,
                    }
                } else if let Some(rest) = text.strip_prefix(b"\\unrestrict ") {
                    match &self.restrict {
                        Restrict::Held(held) if key(rest).as_ref() == Some(held) => {
                            Some(Restrict::Closed)
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                let Some(restrict) = consumed else {
                    return Err(self.refuse_here("meta command"));
                };
                self.restrict = restrict;
                self.pos = self.line.len();
                Ok(true)
            }
        }
    }

    /// Lexes one byte (or one token) at the current position.
    fn step(&mut self) -> Result<Step, Refusal> {
        match self.state.clone() {
            State::Normal => self.normal(),
            State::Single(escapes) => self.quoted(b'\'', escapes).map(|()| Step::Next),
            State::Double(escapes) => self.quoted(b'"', escapes).map(|()| Step::Next),
            State::Backtick => self.backtick().map(|()| Step::Next),
            State::Dollar(tag) => self.dollar(&tag).map(|()| Step::Next),
            State::Block(depth) => self.block(depth).map(|()| Step::Next),
        }
    }

    fn normal(&mut self) -> Result<Step, Refusal> {
        let byte = self.line[self.pos];
        let next = self.line.get(self.pos + 1).copied();
        let delimiter = match self.dialect {
            Dialect::My => self.line[self.pos..]
                .starts_with(&self.delimiter)
                .then_some(self.delimiter.len()),
            Dialect::Pg => (byte == b';').then_some(1),
        };
        if let Some(length) = delimiter {
            self.pos += length;
            return self.end_statement();
        }
        match (byte, next) {
            (b'\\', _) => {
                return Err(self.refuse_here(match self.dialect {
                    Dialect::Pg => "meta command",
                    Dialect::My => "client command",
                }));
            }
            (b'-', Some(b'-'))
                if self.dialect == Dialect::Pg
                    || self
                        .line
                        .get(self.pos + 2)
                        .is_none_or(|b| b.is_ascii_whitespace() || b.is_ascii_control()) =>
            {
                self.comment_rest()?;
            }
            (b'#', _) if self.dialect == Dialect::My => self.comment_rest()?,
            (b'/', Some(b'*')) => {
                // MySQL's `/*!…*/` and `/*+…*/` run on the server: they are code.
                if self.dialect == Dialect::My
                    && matches!(self.line.get(self.pos + 2), Some(b'!' | b'+'))
                {
                    self.code = true;
                }
                self.state = State::Block(1);
                if self.code {
                    self.take(2)?;
                } else {
                    self.pos += 2;
                }
            }
            (b'\'', _) => {
                let escapes = if self.dialect == Dialect::Pg && self.e_prefix() {
                    Escapes::Backslash
                } else {
                    self.escapes
                };
                self.code = true;
                let binary = if self.dialect == Dialect::My && binary_prefix(&self.statement) {
                    Introducer::Binary
                } else {
                    Introducer::Text
                };
                self.take(1)?;
                self.literals.push(Literal {
                    start: self.statement.len() - 1,
                    end: 0,
                    binary,
                });
                self.state = State::Single(escapes);
            }
            (b'"', _) => {
                self.code = true;
                self.state = State::Double(match self.dialect {
                    Dialect::My => self.escapes,
                    Dialect::Pg => Escapes::Plain,
                });
                self.take(1)?;
            }
            (b'`', _) if self.dialect == Dialect::My => {
                self.code = true;
                self.state = State::Backtick;
                self.take(1)?;
            }
            (b'$', _)
                if self.dialect == Dialect::Pg
                    && self.statement.last().is_none_or(|b| !ident(*b)) =>
            {
                if let Some(tag) = self.dollar_tag() {
                    self.code = true;
                    self.take(tag.len() + 2)?;
                    self.state = State::Dollar(tag);
                } else {
                    self.code = true;
                    self.take(1)?;
                }
            }
            _ => {
                if !byte.is_ascii_whitespace() {
                    self.code = true;
                }
                self.take(1)?;
            }
        }
        Ok(Step::Next)
    }

    fn quoted(&mut self, quote: u8, escapes: Escapes) -> Result<(), Refusal> {
        let byte = self.line[self.pos];
        let next = self.line.get(self.pos + 1).copied();
        if escapes == Escapes::Backslash && byte == b'\\' {
            return self.take(if next.is_some() { 2 } else { 1 });
        }
        if byte != quote {
            return self.take(1);
        }
        if next == Some(quote) {
            return self.take(2);
        }
        self.take(1)?;
        if quote == b'\'' {
            if let Some(literal) = self.literals.last_mut() {
                literal.end = self.statement.len();
            }
        }
        self.state = State::Normal;
        Ok(())
    }

    fn backtick(&mut self) -> Result<(), Refusal> {
        let doubled = self.line.get(self.pos + 1) == Some(&b'`');
        if self.line[self.pos] != b'`' {
            return self.take(1);
        }
        if doubled {
            return self.take(2);
        }
        self.state = State::Normal;
        self.take(1)
    }

    fn dollar(&mut self, tag: &[u8]) -> Result<(), Refusal> {
        let rest = &self.line[self.pos..];
        if rest.first() == Some(&b'$')
            && rest[1..].starts_with(tag)
            && rest.get(1 + tag.len()) == Some(&b'$')
        {
            self.state = State::Normal;
            return self.take(tag.len() + 2);
        }
        self.take(1)
    }

    /// A comment before any code is dropped; one inside a statement (or MySQL's `/*!…*/`) is kept.
    fn block(&mut self, depth: u32) -> Result<(), Refusal> {
        let byte = self.line[self.pos];
        let next = self.line.get(self.pos + 1).copied();
        let (taken, state) = if byte == b'*' && next == Some(b'/') {
            (
                2,
                if depth > 1 {
                    State::Block(depth - 1)
                } else {
                    State::Normal
                },
            )
        } else if self.dialect == Dialect::Pg && byte == b'/' && next == Some(b'*') {
            (2, State::Block(depth + 1))
        } else {
            (1, State::Block(depth))
        };
        if self.code {
            self.take(taken)?;
        } else {
            self.pos += taken;
        }
        self.state = state;
        Ok(())
    }

    /// A line comment never ends a statement: kept in a statement with code, dropped otherwise.
    fn comment_rest(&mut self) -> Result<(), Refusal> {
        if self.code {
            let rest = self.line.len() - self.pos;
            self.take(rest)?;
        }
        self.pos = self.line.len();
        Ok(())
    }

    /// PostgreSQL: an `E` or `e` right before the quote, not ending a longer word.
    fn e_prefix(&self) -> bool {
        let n = self.statement.len();
        n >= 1
            && matches!(self.statement[n - 1], b'E' | b'e')
            && (n == 1 || !ident(self.statement[n - 2]))
    }

    fn dollar_tag(&self) -> Option<Vec<u8>> {
        let rest = &self.line[self.pos + 1..];
        let end = rest.iter().position(|b| *b == b'$')?;
        let tag = &rest[..end];
        let valid = tag
            .first()
            .is_none_or(|b| b.is_ascii_alphabetic() || *b == b'_' || *b >= 0x80)
            && tag
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b >= 0x80);
        valid.then(|| tag.to_vec())
    }

    /// Ends the statement in the buffer: checks and answers it, or goes on after an empty one.
    fn end_statement(&mut self) -> Result<Step, Refusal> {
        if !self.code {
            self.reset();
            return Ok(Step::Next);
        }
        self.emit().map(Step::Done)
    }

    fn reset(&mut self) {
        self.statement.clear();
        self.literals.clear();
        self.start_line = 0;
        self.code = false;
    }

    fn emit(&mut self) -> Result<Item, Refusal> {
        let line = self.start_line;
        let bytes = std::mem::take(&mut self.statement);
        let literals = std::mem::take(&mut self.literals);
        let bytes = match String::from_utf8(bytes) {
            Ok(text) => text.into_bytes(),
            Err(error) if self.dialect == Dialect::My => {
                rewrite_binary(error.as_bytes(), &literals, self.escapes)
            }
            Err(_) => return Err(self.refuse("text not UTF8")),
        };
        if bytes.len() > self.cap {
            return Err(self.refuse("statement too long"));
        }
        let sql = String::from_utf8(bytes).map_err(|_| self.refuse("text not UTF8"))?;
        let item = match self.dialect {
            Dialect::Pg => self.pg_item(sql, line)?,
            Dialect::My => self.my_item(sql, line)?,
        };
        self.reset();
        Ok(item)
    }

    fn pg_item(&mut self, sql: String, line: u64) -> Result<Item, Refusal> {
        if self.restrict == Restrict::Header {
            // The header ended without a `\restrict` line; a later one is not a header line.
            self.restrict = Restrict::Closed;
        }
        let words = leading_words(&sql, 2);
        let first = words.first().map(String::as_str).unwrap_or_default();
        if PG_TRANSACTION.contains(&first)
            || (first == "PREPARE" && words.get(1).is_some_and(|w| w == "TRANSACTION"))
        {
            return Err(self.refuse("transaction control"));
        }
        if first == "SET" || first == "RESET" {
            let upper = sql.to_ascii_uppercase();
            if (upper.contains("CLIENT_ENCODING") || words.get(1).is_some_and(|w| w == "NAMES"))
                && !(upper.contains("'UTF8'")
                    || upper.contains("'UTF-8'")
                    || upper.contains(" UTF8"))
            {
                return Err(self.refuse("client encoding"));
            }
            if upper.contains("STANDARD_CONFORMING_STRINGS") {
                if upper.contains("OFF") || upper.contains("FALSE") {
                    self.escapes = Escapes::Backslash;
                } else if upper.contains(" ON") || upper.contains("TRUE") || first == "RESET" {
                    self.escapes = Escapes::Plain;
                }
            }
        }
        if first == "COPY" {
            if !copy_from_stdin(&sql) {
                return Err(self.refuse("copy not from stdin"));
            }
            self.copying = true;
            return Ok(Item::Copy { sql, line });
        }
        Ok(Item::Statement { sql, line })
    }

    fn my_item(&self, sql: String, line: u64) -> Result<Item, Refusal> {
        let words = leading_words(&sql, 1);
        let first = words.first().map(String::as_str).unwrap_or_default();
        if MYSQL_COMMANDS.contains(&first.to_ascii_lowercase().as_str()) {
            return Err(self.refuse("client command"));
        }
        if first == "USE" && use_target(&sql).as_deref() != Some(self.database.as_str()) {
            return Err(self.refuse("other database"));
        }
        Ok(Item::Statement { sql, line })
    }

    /// The next block of copy data, raw bytes, or `None` after the `\.` line.
    pub(crate) fn copy_data(&mut self) -> Result<Option<Vec<u8>>, Refusal> {
        if !self.copying {
            return Ok(None);
        }
        // The rest of the COPY statement's line holds nothing but whitespace.
        if self.pos < self.line.len() {
            if !self.line[self.pos..].iter().all(u8::is_ascii_whitespace) {
                return Err(Refusal {
                    kind: "copy data",
                    line: self.number,
                });
            }
            self.pos = self.line.len();
        }
        let mut chunk = Vec::new();
        loop {
            if !self.fill()? {
                return Err(Refusal {
                    kind: "unterminated copy",
                    line: self.number,
                });
            }
            self.pos = self.line.len();
            if trim_end(&self.line) == b"\\." {
                self.copying = false;
                return Ok((!chunk.is_empty()).then_some(chunk));
            }
            chunk.extend_from_slice(&self.line);
            if chunk.len() >= COPY_CHUNK {
                return Ok(Some(chunk));
            }
        }
    }
}

fn ident(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$' || byte >= 0x80
}

fn trim_end(line: &[u8]) -> &[u8] {
    let end = line
        .iter()
        .rposition(|b| !matches!(b, b'\n' | b'\r'))
        .map_or(0, |i| i + 1);
    &line[..end]
}

/// The rest of the line after `word` (any case) and whitespace, when the line starts with that word.
fn strip_word<'a>(text: &'a [u8], word: &[u8]) -> Option<&'a [u8]> {
    if text.len() <= word.len()
        || !text[..word.len()].eq_ignore_ascii_case(word)
        || !text[word.len()].is_ascii_whitespace()
    {
        return None;
    }
    Some(&text[word.len()..])
}

/// Whether the statement buffer ends with `_binary` and optional whitespace (a MySQL introducer).
fn binary_prefix(statement: &[u8]) -> bool {
    let end = statement
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map_or(0, |i| i + 1);
    let head = &statement[..end];
    head.len() >= 7
        && head[head.len() - 7..].eq_ignore_ascii_case(b"_binary")
        && (head.len() == 7 || !ident(head[head.len() - 8]))
}

/// The first `count` words of a statement in upper case, after comments.
fn leading_words(sql: &str, count: usize) -> Vec<String> {
    let mut rest = sql.trim_start();
    loop {
        if let Some(after) = rest.strip_prefix("--").or_else(|| rest.strip_prefix('#')) {
            rest = after
                .split_once('\n')
                .map_or("", |(_, tail)| tail)
                .trim_start();
        } else if rest.starts_with("/*") && !rest.starts_with("/*!") && !rest.starts_with("/*+") {
            rest = rest
                .split_once("*/")
                .map_or("", |(_, tail)| tail)
                .trim_start();
        } else {
            break;
        }
    }
    rest.split(|c: char| c.is_whitespace() || c == '(' || c == ';')
        .filter(|word| !word.is_empty())
        .take(count)
        .map(str::to_ascii_uppercase)
        .collect()
}

/// `COPY … FROM stdin` with nothing after `stdin` but options in parentheses or `WITH …`.
fn copy_from_stdin(sql: &str) -> bool {
    let upper = sql.to_ascii_uppercase();
    let Some(at) = upper.rfind(" FROM STDIN") else {
        return false;
    };
    let tail = upper[at + " FROM STDIN".len()..].trim();
    !upper.contains("PROGRAM")
        && (tail.is_empty() || tail.starts_with("WITH") || tail.starts_with('('))
}

/// The database a MySQL `USE` names: one backticked or bare identifier.
fn use_target(sql: &str) -> Option<String> {
    let rest = sql.trim_start().get(3..)?.trim();
    if let Some(quoted) = rest.strip_prefix('`') {
        let mut name = String::new();
        let mut chars = quoted.chars().peekable();
        while let Some(c) = chars.next() {
            if c != '`' {
                name.push(c);
            } else if chars.peek() == Some(&'`') {
                chars.next();
                name.push('`');
            } else {
                return chars.all(char::is_whitespace).then_some(name);
            }
        }
        return None;
    }
    (!rest.is_empty()
        && rest
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$'))
    .then(|| rest.to_owned())
}

/// MySQL: replaces each `_binary '…'` literal whose bytes are not UTF-8 with `X'…'`, the same bytes in hex. Other
/// bytes stay; the caller refuses a statement that is still not UTF-8.
fn rewrite_binary(bytes: &[u8], literals: &[Literal], escapes: Escapes) -> Vec<u8> {
    use std::fmt::Write as _;

    let mut out = Vec::with_capacity(bytes.len() * 2);
    let mut at = 0;
    for literal in literals {
        if literal.binary != Introducer::Binary
            || literal.end <= literal.start + 1
            || literal.end > bytes.len()
        {
            continue;
        }
        let body = &bytes[literal.start + 1..literal.end - 1];
        if std::str::from_utf8(body).is_ok() {
            continue;
        }
        out.extend_from_slice(&bytes[at..literal.start]);
        let mut hex = String::with_capacity(body.len() * 2 + 3);
        hex.push_str("X'");
        for byte in unescape(body, escapes) {
            let _ = write!(hex, "{byte:02X}");
        }
        hex.push('\'');
        out.extend_from_slice(hex.as_bytes());
        at = literal.end;
    }
    out.extend_from_slice(&bytes[at..]);
    out
}

/// A MySQL single-quoted literal's bytes, as the server reads them.
fn unescape(body: &[u8], escapes: Escapes) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len());
    let mut bytes = body.iter().copied();
    while let Some(byte) = bytes.next() {
        match byte {
            b'\\' if escapes == Escapes::Backslash => match bytes.next() {
                Some(b'0') => out.push(0),
                Some(b'b') => out.push(8),
                Some(b'n') => out.push(b'\n'),
                Some(b'r') => out.push(b'\r'),
                Some(b't') => out.push(b'\t'),
                Some(b'Z') => out.push(26),
                Some(wildcard @ (b'%' | b'_')) => out.extend_from_slice(&[b'\\', wildcard]),
                Some(literal) => out.push(literal),
                None => out.push(b'\\'),
            },
            b'\'' => {
                // A doubled quote inside the literal is one quote.
                out.push(b'\'');
                bytes.next();
            }
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
#[path = "sql_dump_tests.rs"]
mod tests;
