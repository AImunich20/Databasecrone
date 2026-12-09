//! Imports a .sql file into a server: DB Clone's own dumps and bundles, and
//! dumps from phpMyAdmin or mysqldump.
//!
//! Two kinds of file:
//! - one database, no `USE` inside: goes into a database the user names.
//! - several databases (`CREATE DATABASE` / `USE` inside, e.g. a DB Clone
//!   bundle or `mysqldump --databases`): each keeps its own name.
//! System databases (mysql, sys, ...) in an --all-databases dump are skipped,
//! so the new machine's users and passwords stay as they are.

use crate::clone::quote_ident;
use crate::scan::{connect, ConnInfo};
use mysql::prelude::*;
use mysql::Conn;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, Ordering};

const SYSTEM_DBS: &[&str] = &["information_schema", "performance_schema", "mysql", "sys"];

fn is_system(db: &str) -> bool {
    SYSTEM_DBS.contains(&db.to_lowercase().as_str())
}

// ---------------------------------------------------------------- splitter

#[derive(Clone, Copy, PartialEq)]
enum State {
    Normal,
    Quote(u8),
    Block,
}

/// Splits a dump into statements, streaming. Knows quotes (with backslash
/// escapes), `--`/`#`/`/* */` comments and `DELIMITER`. Block comments are
/// kept, since `/*!40101 ... */` is executable for MySQL.
pub struct Splitter<R: BufRead> {
    reader: R,
    delimiter: Vec<u8>,
    state: State,
    buf: Vec<u8>,
    line: Vec<u8>,
    pos: usize,
    pub bytes_read: u64,
}

impl<R: BufRead> Splitter<R> {
    pub fn new(reader: R) -> Self {
        Splitter { reader, delimiter: b";".to_vec(), state: State::Normal, buf: vec![], line: vec![], pos: 0, bytes_read: 0 }
    }

    /// Next statement, without its delimiter. `Ok(None)` at end of file.
    pub fn next_statement(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        loop {
            if self.pos >= self.line.len() {
                self.line.clear();
                self.pos = 0;
                let n = self.reader.read_until(b'\n', &mut self.line)?;
                if n == 0 {
                    let rest = std::mem::take(&mut self.buf);
                    return Ok(if rest.iter().all(u8::is_ascii_whitespace) { None } else { Some(rest) });
                }
                self.bytes_read += n as u64;
                if self.state == State::Normal && self.buf.iter().all(u8::is_ascii_whitespace) {
                    let t = self.line.trim_ascii();
                    if t.len() > 10 && t[..10].eq_ignore_ascii_case(b"DELIMITER ") {
                        self.delimiter = t[10..].trim_ascii().to_vec();
                        self.buf.clear();
                        self.pos = self.line.len();
                        continue;
                    }
                }
            }
            if let Some(stmt) = self.scan_line() {
                return Ok(Some(stmt));
            }
        }
    }

    /// Consumes `line[pos..]`; returns a statement if a delimiter was hit.
    fn scan_line(&mut self) -> Option<Vec<u8>> {
        let line = &self.line;
        let mut i = self.pos;
        while i < line.len() {
            let c = line[i];
            match self.state {
                State::Quote(q) => {
                    self.buf.push(c);
                    if c == b'\\' && q != b'`' && i + 1 < line.len() {
                        self.buf.push(line[i + 1]);
                        i += 1;
                    } else if c == q {
                        self.state = State::Normal;
                    }
                }
                State::Block => {
                    self.buf.push(c);
                    if c == b'/' && self.buf.len() >= 2 && self.buf[self.buf.len() - 2] == b'*' {
                        self.state = State::Normal;
                    }
                }
                State::Normal => {
                    if line[i..].starts_with(&self.delimiter) {
                        self.pos = i + self.delimiter.len();
                        let stmt = std::mem::take(&mut self.buf);
                        if stmt.iter().all(u8::is_ascii_whitespace) {
                            i = self.pos;
                            continue;
                        }
                        return Some(stmt);
                    }
                    let next = line.get(i + 1).copied();
                    let line_comment = c == b'#'
                        || (c == b'-' && next == Some(b'-') && line.get(i + 2).is_none_or(|b| b.is_ascii_whitespace()));
                    if line_comment {
                        self.buf.push(b'\n');
                        self.pos = line.len();
                        return None;
                    }
                    self.buf.push(c);
                    if c == b'\'' || c == b'"' || c == b'`' {
                        self.state = State::Quote(c);
                    } else if c == b'/' && next == Some(b'*') {
                        self.buf.push(b'*');
                        i += 1;
                        self.state = State::Block;
                    }
                }
            }
            i += 1;
        }
        self.pos = line.len();
        None
    }
}

// ---------------------------------------------------------------- classify

/// Removes leading comments and whitespace.
fn strip_lead(s: &str) -> &str {
    let mut s = s.trim_start();
    while s.starts_with("/*") && !s.starts_with("/*!") {
        match s.find("*/") {
            Some(e) => s = s[e + 2..].trim_start(),
            None => return "",
        }
    }
    s
}

fn starts_ci(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

/// First identifier in `s`, skipping comments and IF [NOT] EXISTS.
fn first_ident(s: &str) -> Option<String> {
    let mut rest = s;
    loop {
        rest = rest.trim_start();
        if rest.starts_with("/*") {
            rest = &rest[rest.find("*/")? + 2..];
        } else if starts_ci(rest, "IF NOT EXISTS") {
            rest = &rest[13..];
        } else if starts_ci(rest, "IF EXISTS") {
            rest = &rest[9..];
        } else {
            break;
        }
    }
    if let Some(r) = rest.strip_prefix('`') {
        let mut name = String::new();
        let mut chars = r.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '`' {
                if chars.peek() == Some(&'`') {
                    chars.next();
                    name.push('`');
                } else {
                    return Some(name);
                }
            } else {
                name.push(c);
            }
        }
        None
    } else {
        let name: String = rest.chars().take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$').collect();
        (!name.is_empty()).then_some(name)
    }
}

#[derive(Debug, PartialEq)]
enum Kind {
    Use(String),
    CreateDb(String),
    DropDb(String),
    /// Replication state from the old server (mysqldump with GTIDs); meaningless elsewhere.
    Replication,
    Other,
}

fn classify(stmt: &str) -> Kind {
    let s = strip_lead(stmt);
    if starts_ci(s, "USE ") || starts_ci(s, "USE`") {
        return first_ident(&s[3..]).map_or(Kind::Other, Kind::Use);
    }
    if starts_ci(s, "SET ") {
        let up = s[..s.len().min(200)].to_ascii_uppercase();
        if up.contains("GTID_PURGED") || up.contains("SQL_LOG_BIN") {
            return Kind::Replication;
        }
    }
    for (p, create) in [("CREATE DATABASE", true), ("CREATE SCHEMA", true), ("DROP DATABASE", false), ("DROP SCHEMA", false)] {
        if starts_ci(s, p) {
            return match first_ident(&s[p.len()..]) {
                Some(n) if create => Kind::CreateDb(n),
                Some(n) => Kind::DropDb(n),
                None => Kind::Other,
            };
        }
    }
    Kind::Other
}

// ---------------------------------------------------------------- inspect

#[derive(Debug, Serialize)]
pub struct SqlFileInfo {
    pub path: String,
    pub size_bytes: u64,
    /// Databases the file creates or switches to (system ones left out).
    pub databases: Vec<String>,
    /// For a one-database file: the name from its header comment, if any.
    pub name_hint: Option<String>,
}

pub fn inspect(path: &str) -> Result<SqlFileInfo, String> {
    let f = File::open(path).map_err(|e| format!("เปิดไฟล์ไม่ได้: {e}"))?;
    let size_bytes = f.metadata().map(|m| m.len()).unwrap_or(0);
    let mut reader = BufReader::with_capacity(1 << 20, f);

    // Header comments name the database: "-- Database: shop" (DB Clone,
    // phpMyAdmin: "-- Database: `shop`"), "-- Host: x    Database: shop" (mysqldump).
    let mut name_hint = None;
    let mut line = String::new();
    for _ in 0..40 {
        line.clear();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        if let Some(i) = line.find("Database:") {
            let n = line[i + 9..].trim().trim_matches('`').trim();
            if !n.is_empty() && !n.contains(' ') {
                name_hint = Some(n.to_string());
                break;
            }
        }
    }

    let f = File::open(path).map_err(|e| e.to_string())?;
    let mut sp = Splitter::new(BufReader::with_capacity(1 << 20, f));
    let mut databases: Vec<String> = vec![];
    while let Some(stmt) = sp.next_statement().map_err(|e| e.to_string())? {
        // Only the start matters; skip decoding huge INSERTs.
        let head = String::from_utf8_lossy(&stmt[..stmt.len().min(300)]);
        if let Kind::Use(n) | Kind::CreateDb(n) = classify(&head) {
            if !is_system(&n) && !databases.contains(&n) {
                databases.push(n);
            }
        }
    }
    Ok(SqlFileInfo { path: path.to_string(), size_bytes, databases, name_hint })
}

// ---------------------------------------------------------------- import

#[derive(Debug, Deserialize)]
pub struct ImportRequest {
    pub path: String,
    pub conn: ConnInfo,
    /// Target name for a one-database file; ignored for multi-database files.
    pub database: Option<String>,
    #[serde(default)]
    pub overwrite: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImportProgress {
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub statements: u64,
    pub database: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ImportSummary {
    pub databases: Vec<String>,
    pub statements: u64,
    pub warnings: Vec<String>,
    pub seconds: f64,
}

fn is_collation_error(e: &mysql::Error) -> bool {
    matches!(e, mysql::Error::MySqlError(me) if me.code == 1273)
}

/// Runs one statement; MySQL 8 collations unknown to MariaDB get a close match.
fn exec(conn: &mut Conn, sql: &str, warnings: &mut Vec<String>) -> Result<(), String> {
    match conn.query_drop(sql) {
        Ok(()) => Ok(()),
        Err(e) if is_collation_error(&e) => {
            let fixed = sql.replace("utf8mb4_0900_ai_ci", "utf8mb4_unicode_ci").replace("utf8mb4_0900_as_cs", "utf8mb4_bin");
            conn.query_drop(&fixed).map_err(|e| e.to_string())?;
            const W: &str = "เปลี่ยน collation utf8mb4_0900_* เป็นแบบที่เซิร์ฟเวอร์นี้รองรับ";
            if !warnings.iter().any(|w| w == W) {
                warnings.push(W.into());
            }
            Ok(())
        }
        Err(e) => Err(e.to_string()),
    }
}

pub fn import(
    req: ImportRequest,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(ImportProgress),
) -> Result<ImportSummary, String> {
    let started = std::time::Instant::now();
    let info = inspect(&req.path)?;
    let multi = !info.databases.is_empty();
    let targets: Vec<String> = if multi {
        info.databases.clone()
    } else {
        let name = req.database.as_deref().map(str::trim).unwrap_or_default().to_string();
        if name.is_empty() {
            return Err("กรุณาตั้งชื่อฐานข้อมูลปลายทาง".into());
        }
        vec![name]
    };

    let mut conn = connect(&req.conn, None).map_err(|e| format!("เชื่อมต่อเซิร์ฟเวอร์ไม่ได้: {e}"))?;
    let existing: Vec<String> = conn
        .query("SELECT SCHEMA_NAME FROM information_schema.SCHEMATA")
        .map_err(|e| e.to_string())?;
    let clash: Vec<&String> = targets.iter().filter(|t| existing.iter().any(|e| e.eq_ignore_ascii_case(t))).collect();
    if !clash.is_empty() && !req.overwrite {
        let names = clash.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ");
        return Err(format!("เครื่องนี้มีฐานข้อมูล {names} อยู่แล้ว (ติ๊ก \"เขียนทับ\" ถ้าต้องการแทนที่)"));
    }

    let mut created: Vec<String> = vec![];
    let result = (|| -> Result<ImportSummary, String> {
        let mut warnings = vec![];
        for t in &targets {
            conn.query_drop(format!("DROP DATABASE IF EXISTS {}", quote_ident(t))).map_err(|e| e.to_string())?;
        }
        if !multi {
            let t = &targets[0];
            conn.query_drop(format!("CREATE DATABASE {} CHARACTER SET utf8mb4", quote_ident(t)))
                .map_err(|e| e.to_string())?;
            created.push(t.clone());
            conn.query_drop(format!("USE {}", quote_ident(t))).map_err(|e| e.to_string())?;
        }
        conn.query_drop("SET NAMES utf8mb4").map_err(|e| e.to_string())?;
        conn.query_drop("SET FOREIGN_KEY_CHECKS = 0").map_err(|e| e.to_string())?;

        let f = File::open(&req.path).map_err(|e| e.to_string())?;
        let mut sp = Splitter::new(BufReader::with_capacity(1 << 20, f));
        let mut statements = 0u64;
        let mut current: Option<String> = (!multi).then(|| targets[0].clone());
        let mut skipping = false; // inside a system database of an --all-databases dump
        let mut last_report = 0u64;

        while let Some(raw) = sp.next_statement().map_err(|e| e.to_string())? {
            if cancel.load(Ordering::Relaxed) {
                return Err("ยกเลิกแล้ว".into());
            }
            let sql = String::from_utf8(raw).map_err(|_| {
                "ไฟล์มีข้อมูลที่ไม่ใช่ UTF-8 (เช่น BLOB แบบดิบ) — ถ้าส่งออกด้วย mysqldump ให้ใส่ --hex-blob".to_string()
            })?;
            match classify(&sql) {
                Kind::DropDb(_) | Kind::Replication => continue, // handled above, never trust the file with this
                Kind::CreateDb(n) | Kind::Use(n) if !multi => {
                    warnings.push(format!("ข้ามคำสั่งที่อ้างถึงฐานข้อมูล {n}"));
                    continue;
                }
                Kind::CreateDb(n) => {
                    skipping = is_system(&n);
                    if !skipping {
                        exec(&mut conn, &sql, &mut warnings)?;
                        if !created.contains(&n) {
                            created.push(n);
                        }
                    }
                    continue;
                }
                Kind::Use(n) => {
                    skipping = is_system(&n);
                    if !skipping {
                        if !created.contains(&n) {
                            // `USE` without a CREATE before it.
                            conn.query_drop(format!("CREATE DATABASE IF NOT EXISTS {}", quote_ident(&n)))
                                .map_err(|e| e.to_string())?;
                            created.push(n.clone());
                        }
                        conn.query_drop(format!("USE {}", quote_ident(&n))).map_err(|e| e.to_string())?;
                        current = Some(n);
                    }
                    continue;
                }
                Kind::Other if skipping => continue,
                Kind::Other => {}
            }
            exec(&mut conn, &sql, &mut warnings).map_err(|e| {
                let head: String = sql.trim().chars().take(120).collect();
                format!("{e}\nที่คำสั่ง: {head}…")
            })?;
            statements += 1;
            if sp.bytes_read - last_report > 256 * 1024 || statements % 200 == 0 {
                last_report = sp.bytes_read;
                on_progress(ImportProgress {
                    bytes_done: sp.bytes_read,
                    bytes_total: info.size_bytes,
                    statements,
                    database: current.clone(),
                });
            }
        }
        let _ = conn.query_drop("SET FOREIGN_KEY_CHECKS = 1");
        Ok(ImportSummary { databases: created.clone(), statements, warnings, seconds: started.elapsed().as_secs_f64() })
    })();

    if result.is_err() {
        // Remove what this import made, so a retry starts clean.
        if let Ok(mut c) = connect(&req.conn, None) {
            for d in &created {
                let _ = c.query_drop(format!("DROP DATABASE IF EXISTS {}", quote_ident(d)));
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(s: &str) -> Vec<String> {
        let mut sp = Splitter::new(s.as_bytes());
        let mut out = vec![];
        while let Some(x) = sp.next_statement().unwrap() {
            out.push(String::from_utf8(x).unwrap().trim().to_string());
        }
        out
    }

    #[test]
    fn splits_statements() {
        let sql = "-- header; not a statement\n\
            /*!40101 SET NAMES utf8mb4 */;\n\
            INSERT INTO t VALUES ('a;b', \"it\\'s; \", `x;y`), ('--', '#');\n\
            # hash comment;\n\
            SELECT 1; SELECT 2;\n\
            DELIMITER ;;\n\
            CREATE TRIGGER t BEFORE INSERT ON x FOR EACH ROW BEGIN SET @a = 1; SET @b = 2; END;;\n\
            DELIMITER ;\n\
            INSERT INTO t VALUES ('multi\nline;');\n\
            SELECT 3";
        assert_eq!(
            split(sql),
            [
                "/*!40101 SET NAMES utf8mb4 */",
                "INSERT INTO t VALUES ('a;b', \"it\\'s; \", `x;y`), ('--', '#')",
                "SELECT 1",
                "SELECT 2",
                "CREATE TRIGGER t BEFORE INSERT ON x FOR EACH ROW BEGIN SET @a = 1; SET @b = 2; END",
                "INSERT INTO t VALUES ('multi\nline;')",
                "SELECT 3",
            ]
        );
    }

    #[test]
    fn classifies() {
        assert_eq!(classify("USE `shop`"), Kind::Use("shop".into()));
        assert_eq!(classify("use shop_2"), Kind::Use("shop_2".into()));
        assert_eq!(
            classify("CREATE DATABASE /*!32312 IF NOT EXISTS*/ `a``b` /*!40100 DEFAULT CHARACTER SET utf8mb4 */"),
            Kind::CreateDb("a`b".into())
        );
        assert_eq!(classify("CREATE DATABASE IF NOT EXISTS `x` CHARACTER SET utf8mb4"), Kind::CreateDb("x".into()));
        assert_eq!(classify("DROP DATABASE IF EXISTS `x`"), Kind::DropDb("x".into()));
        assert_eq!(classify("\n/* c */ INSERT INTO t VALUES (1)"), Kind::Other);
        assert_eq!(classify("CREATE TABLE users (id int)"), Kind::Other);
        assert_eq!(classify("SET @@GLOBAL.GTID_PURGED=/*!80000 '+'*/ 'x:1-9'"), Kind::Replication);
        assert_eq!(classify("SET @@SESSION.SQL_LOG_BIN= 0"), Kind::Replication);
        assert_eq!(classify("SET NAMES utf8mb4"), Kind::Other);
    }
}
