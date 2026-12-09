//! Copies one database: to a new database on the same server, to another
//! server, or to a .sql file that phpMyAdmin / `mysql` can import.
//!
//! Order: tables (structure + rows) → views → triggers → routines.
//! Triggers go in after the rows so they don't fire during the copy.

use crate::scan::{connect, ConnInfo};
use mysql::prelude::*;
use mysql::{Conn, Row, Value};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Target {
    Server { conn: ConnInfo, database: String, #[serde(default)] overwrite: bool },
    File { path: String },
}

#[derive(Debug, Deserialize)]
pub struct CloneRequest {
    pub source: ConnInfo,
    pub database: String,
    pub target: Target,
}

#[derive(Debug, Clone, Serialize)]
pub struct Progress {
    pub phase: String,
    pub object: Option<String>,
    pub done: usize,
    pub total: usize,
    pub rows: u64,
}

#[derive(Debug, Serialize)]
pub struct CloneSummary {
    pub tables: usize,
    pub views: usize,
    pub triggers: usize,
    pub routines: usize,
    pub rows: u64,
    pub warnings: Vec<String>,
    pub seconds: f64,
}

pub fn quote_ident(s: &str) -> String {
    format!("`{}`", s.replace('`', "``"))
}

fn quote_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        match ch {
            '\0' => out.push_str("\\0"),
            '\'' => out.push_str("\\'"),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\x1a' => out.push_str("\\Z"),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

#[derive(Clone, Copy)]
enum Kind {
    Number,
    Binary,
    Text,
}

struct Column {
    name: String,
    kind: Kind,
}

/// A value from the text protocol (always bytes or NULL) as an SQL literal.
fn literal(v: &Value, kind: Kind) -> String {
    let bytes = match v {
        Value::NULL => return "NULL".into(),
        Value::Bytes(b) => b.as_slice(),
        // Only reached if a server answers in binary form; let mysql render it.
        other => return other.as_sql(false),
    };
    match (kind, std::str::from_utf8(bytes)) {
        (Kind::Number, Ok(s)) => s.to_string(),
        (Kind::Text, Ok(s)) => quote_str(s),
        _ if bytes.is_empty() => "''".into(),
        _ => {
            let mut hex = String::with_capacity(2 + bytes.len() * 2);
            hex.push_str("0x");
            for b in bytes {
                hex.push_str(&format!("{b:02X}"));
            }
            hex
        }
    }
}

/// Removes `DEFINER=user@host` so the object can be created by any account.
fn strip_definer(sql: &str) -> String {
    let Some(start) = sql.find("DEFINER=") else { return sql.to_string() };
    let rest = &sql[start + "DEFINER=".len()..];
    // user@host, each part quoted with ` or ' or bare; ends at the next space
    // that is outside quotes.
    let mut quote: Option<char> = None;
    let mut end = rest.len();
    for (i, c) in rest.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '`' || c == '\'' || c == '"' => quote = Some(c),
            None if c.is_whitespace() => {
                end = i;
                break;
            }
            None => {}
        }
    }
    let after = rest[end..].trim_start();
    format!("{}{}", &sql[..start], after)
}

/// Puts views that others select from first. A view depends on another when
/// its definition mentions the other's quoted name (SHOW CREATE VIEW always
/// quotes identifiers). Cycles can't exist in MySQL, but are kept as-is.
fn order_views(mut pending: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut out = Vec::with_capacity(pending.len());
    while !pending.is_empty() {
        let ready = (0..pending.len()).find(|&i| {
            let body = pending[i].1.split_once(" AS ").map_or("", |(_, b)| b);
            !pending.iter().enumerate().any(|(j, (other, _))| j != i && body.contains(&quote_ident(other)))
        });
        out.push(pending.remove(ready.unwrap_or(0)));
    }
    out
}

/// The output side: another server, or a .sql file.
enum Sink {
    Server(Conn),
    File(BufWriter<File>),
}

impl Sink {
    fn exec(&mut self, sql: &str) -> Result<(), String> {
        match self {
            Sink::Server(c) => c.query_drop(sql).map_err(|e| e.to_string()),
            Sink::File(f) => writeln!(f, "{sql};").map_err(|e| e.to_string()),
        }
    }

    /// Trigger/routine bodies contain `;`, so the file needs DELIMITER.
    fn exec_compound(&mut self, sql: &str) -> Result<(), String> {
        match self {
            Sink::Server(c) => c.query_drop(sql).map_err(|e| e.to_string()),
            Sink::File(f) => writeln!(f, "DELIMITER ;;\n{sql};;\nDELIMITER ;").map_err(|e| e.to_string()),
        }
    }

    fn comment(&mut self, text: &str) {
        if let Sink::File(f) = self {
            let _ = writeln!(f, "\n-- {text}");
        }
    }

    fn is_file(&self) -> bool {
        matches!(self, Sink::File(_))
    }
}

pub struct Cloner<'a, F: FnMut(Progress)> {
    pub cancel: &'a AtomicBool,
    pub on_progress: F,
}

impl<'a, F: FnMut(Progress)> Cloner<'a, F> {
    fn check_cancel(&self) -> Result<(), String> {
        if self.cancel.load(Ordering::Relaxed) {
            Err("ยกเลิกแล้ว".into())
        } else {
            Ok(())
        }
    }

    /// Runs the copy. If it fails or is cancelled after the target was
    /// created, the half-made database (or file) is removed again.
    pub fn run(&mut self, req: CloneRequest) -> Result<CloneSummary, String> {
        let mut created = false;
        let result = self.run_inner(&req, &mut created);
        if result.is_err() && created {
            match &req.target {
                Target::Server { conn, database, .. } => {
                    if let Ok(mut c) = connect(conn, None) {
                        let _ = c.query_drop(format!("DROP DATABASE IF EXISTS {}", quote_ident(database)));
                    }
                }
                Target::File { path } => {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        result
    }

    fn run_inner(&mut self, req: &CloneRequest, created: &mut bool) -> Result<CloneSummary, String> {
        let started = std::time::Instant::now();
        let src_db = req.database.clone();
        let mut src = connect(&req.source, Some(&src_db)).map_err(|e| format!("เชื่อมต่อต้นทางไม่ได้: {e}"))?;
        // Same text form on both ends: UTF-8, and timestamps as stored (UTC).
        src.query_drop("SET NAMES utf8mb4").map_err(|e| e.to_string())?;
        src.query_drop("SET time_zone = '+00:00'").map_err(|e| e.to_string())?;

        let (charset, collation): (String, String) = src
            .exec_first(
                "SELECT DEFAULT_CHARACTER_SET_NAME, DEFAULT_COLLATION_NAME
                 FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = ?",
                (&src_db,),
            )
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("ไม่พบฐานข้อมูล {src_db}"))?;

        // `qualifier` is how views refer to the source db; it is rewritten to
        // the target name (server) or removed (file) so the dump is portable.
        let (mut sink, new_qualifier, max_batch) = match &req.target {
            Target::Server { conn, database, overwrite } => {
                if database.trim().is_empty() {
                    return Err("กรุณาตั้งชื่อฐานข้อมูลปลายทาง".into());
                }
                if conn.host == req.source.host && conn.port == req.source.port && *database == src_db {
                    return Err("ปลายทางต้องไม่ใช่ฐานข้อมูลเดียวกับต้นทาง".into());
                }
                let mut dst = connect(conn, None).map_err(|e| format!("เชื่อมต่อปลายทางไม่ได้: {e}"))?;
                let exists: Option<String> = dst
                    .exec_first("SELECT SCHEMA_NAME FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = ?", (database,))
                    .map_err(|e| e.to_string())?;
                if exists.is_some() {
                    if !overwrite {
                        return Err(format!("ปลายทางมีฐานข้อมูลชื่อ {database} อยู่แล้ว (ติ๊ก \"เขียนทับ\" ถ้าต้องการแทนที่)"));
                    }
                    dst.query_drop(format!("DROP DATABASE {}", quote_ident(database))).map_err(|e| e.to_string())?;
                }
                let create = format!("CREATE DATABASE {} CHARACTER SET {charset} COLLATE {collation}", quote_ident(database));
                if dst.query_drop(&create).is_err() {
                    // Collation unknown on the target (e.g. MySQL 8 → MariaDB).
                    dst.query_drop(format!("CREATE DATABASE {} CHARACTER SET {charset}", quote_ident(database)))
                        .map_err(|e| e.to_string())?;
                }
                *created = true;
                dst.query_drop(format!("USE {}", quote_ident(database))).map_err(|e| e.to_string())?;
                for s in [
                    "SET NAMES utf8mb4",
                    "SET time_zone = '+00:00'",
                    "SET FOREIGN_KEY_CHECKS = 0",
                    "SET UNIQUE_CHECKS = 0",
                    "SET SQL_MODE = 'NO_AUTO_VALUE_ON_ZERO'",
                ] {
                    dst.query_drop(s).map_err(|e| e.to_string())?;
                }
                // Keep every INSERT well under the target's packet limit.
                let packet: u64 = dst.query_first("SELECT @@max_allowed_packet").ok().flatten().unwrap_or(1 << 20);
                let max_batch = (packet / 2).clamp(64 * 1024, 4 << 20) as usize;
                (Sink::Server(dst), format!("{}.", quote_ident(database)), max_batch)
            }
            Target::File { path } => {
                let f = File::create(path).map_err(|e| format!("สร้างไฟล์ไม่ได้: {e}"))?;
                *created = true;
                let mut w = BufWriter::new(f);
                let version: String = src.query_first("SELECT VERSION()").ok().flatten().unwrap_or_default();
                writeln!(
                    w,
                    "-- DB Clone dump\n-- Database: {src_db}\n-- Server: {version}\n\n\
                     SET NAMES utf8mb4;\nSET time_zone = '+00:00';\nSET FOREIGN_KEY_CHECKS = 0;\n\
                     SET UNIQUE_CHECKS = 0;\nSET SQL_MODE = 'NO_AUTO_VALUE_ON_ZERO';"
                )
                .map_err(|e| e.to_string())?;
                (Sink::File(w), String::new(), 1 << 20)
            }
        };
        let old_qualifier = format!("{}.", quote_ident(&src_db));

        let objects: Vec<(String, String)> = src
            .exec(
                "SELECT TABLE_NAME, TABLE_TYPE FROM information_schema.TABLES
                 WHERE TABLE_SCHEMA = ? ORDER BY TABLE_NAME",
                (&src_db,),
            )
            .map_err(|e| e.to_string())?;
        let tables: Vec<(String, bool)> = objects
            .iter()
            .filter(|(_, t)| t != "VIEW")
            .map(|(n, t)| (n.clone(), t == "SEQUENCE"))
            .collect();
        let views: Vec<String> = objects.iter().filter(|(_, t)| t == "VIEW").map(|(n, _)| n.clone()).collect();

        let mut summary = CloneSummary {
            tables: 0,
            views: 0,
            triggers: 0,
            routines: 0,
            rows: 0,
            warnings: vec![],
            seconds: 0.0,
        };

        // ---- tables ----
        let total = tables.len();
        for (i, (table, is_sequence)) in tables.iter().enumerate() {
            self.check_cancel()?;
            (self.on_progress)(Progress {
                phase: "table".into(),
                object: Some(table.clone()),
                done: i,
                total,
                rows: summary.rows,
            });
            let row: Option<Row> = src
                .query_first(format!("SHOW CREATE TABLE {}", quote_ident(table)))
                .map_err(|e| e.to_string())?;
            let ddl: String = row.and_then(|r| r.get(1)).ok_or("SHOW CREATE TABLE ว่างเปล่า")?;
            sink.comment(&format!("Table {table}"));
            if sink.is_file() {
                sink.exec(&format!("DROP TABLE IF EXISTS {}", quote_ident(table)))?;
            }
            if let Err(e) = sink.exec(&ddl) {
                // MySQL 8 collations don't exist in MariaDB: retry with a close match.
                let fixed = ddl.replace("utf8mb4_0900_ai_ci", "utf8mb4_unicode_ci").replace("utf8mb4_0900_as_cs", "utf8mb4_bin");
                if fixed == ddl || sink.exec(&fixed).is_err() {
                    return Err(format!("สร้างตาราง {table} ไม่ได้: {e}"));
                }
                summary.warnings.push(format!("{table}: เปลี่ยน collation utf8mb4_0900_* เป็นแบบที่ปลายทางรองรับ"));
            }
            summary.tables += 1;
            if *is_sequence {
                continue;
            }
            summary.rows += self.copy_rows(&mut src, &mut sink, &src_db, table, max_batch, summary.rows, i, total)?;
        }

        // ---- views, ordered so each comes after the views it reads from ----
        let mut defs = vec![];
        for v in views {
            self.check_cancel()?;
            let row: Option<Row> = src
                .query_first(format!("SHOW CREATE VIEW {}", quote_ident(&v)))
                .map_err(|e| e.to_string())?;
            let ddl: String = row.and_then(|r| r.get(1)).unwrap_or_default();
            defs.push((v, strip_definer(&ddl).replace(&old_qualifier, &new_qualifier)));
        }
        let total_views = defs.len();
        for (v, ddl) in order_views(defs) {
            (self.on_progress)(Progress {
                phase: "view".into(),
                object: Some(v.clone()),
                done: summary.views,
                total: total_views,
                rows: summary.rows,
            });
            sink.comment(&format!("View {v}"));
            if sink.is_file() {
                sink.exec(&format!("DROP VIEW IF EXISTS {}", quote_ident(&v)))?;
            }
            match sink.exec(&ddl) {
                Ok(()) => summary.views += 1,
                Err(e) => summary.warnings.push(format!("view {v}: {e}")),
            }
        }

        // ---- triggers ----
        self.check_cancel()?;
        let triggers: Vec<String> = src
            .exec("SELECT TRIGGER_NAME FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = ?", (&src_db,))
            .unwrap_or_default();
        for t in triggers {
            (self.on_progress)(Progress {
                phase: "trigger".into(),
                object: Some(t.clone()),
                done: summary.triggers,
                total: 0,
                rows: summary.rows,
            });
            let sql = src
                .query_first::<Row, _>(format!("SHOW CREATE TRIGGER {}", quote_ident(&t)))
                .ok()
                .flatten()
                .and_then(|r| r.get::<String, _>(2));
            let Some(sql) = sql else {
                summary.warnings.push(format!("trigger {t}: อ่านไม่ได้"));
                continue;
            };
            sink.comment(&format!("Trigger {t}"));
            match sink.exec_compound(&strip_definer(&sql)) {
                Ok(()) => summary.triggers += 1,
                Err(e) => summary.warnings.push(format!("trigger {t}: {e}")),
            }
        }

        // ---- procedures & functions ----
        let routines: Vec<(String, String)> = src
            .exec(
                "SELECT ROUTINE_NAME, ROUTINE_TYPE FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = ?",
                (&src_db,),
            )
            .unwrap_or_default();
        for (name, kind) in routines {
            self.check_cancel()?;
            let sql = src
                .query_first::<Row, _>(format!("SHOW CREATE {kind} {}", quote_ident(&name)))
                .ok()
                .flatten()
                .and_then(|r| r.get::<Option<String>, _>(2))
                .flatten();
            let Some(sql) = sql else {
                summary.warnings.push(format!("{kind} {name}: ไม่มีสิทธิ์อ่านโค้ด"));
                continue;
            };
            sink.comment(&format!("{kind} {name}"));
            match sink.exec_compound(&strip_definer(&sql)) {
                Ok(()) => summary.routines += 1,
                Err(e) => summary.warnings.push(format!("{kind} {name}: {e}")),
            }
        }

        match &mut sink {
            Sink::File(f) => {
                writeln!(f, "\nSET FOREIGN_KEY_CHECKS = 1;\nSET UNIQUE_CHECKS = 1;").map_err(|e| e.to_string())?;
                f.flush().map_err(|e| e.to_string())?;
            }
            Sink::Server(c) => {
                let _ = c.query_drop("SET FOREIGN_KEY_CHECKS = 1");
            }
        }

        (self.on_progress)(Progress { phase: "done".into(), object: None, done: total, total, rows: summary.rows });
        summary.seconds = started.elapsed().as_secs_f64();
        Ok(summary)
    }

    #[allow(clippy::too_many_arguments)]
    fn copy_rows(
        &mut self,
        src: &mut Conn,
        sink: &mut Sink,
        db: &str,
        table: &str,
        max_batch: usize,
        rows_before: u64,
        index: usize,
        total: usize,
    ) -> Result<u64, String> {
        // Generated columns can't be inserted into; the target computes them.
        let cols: Vec<(String, String, String)> = src
            .exec(
                "SELECT COLUMN_NAME, DATA_TYPE, EXTRA FROM information_schema.COLUMNS
                 WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? ORDER BY ORDINAL_POSITION",
                (db, table),
            )
            .map_err(|e| e.to_string())?;
        let columns: Vec<Column> = cols
            .into_iter()
            .filter(|(_, _, extra)| {
                let x = extra.to_uppercase();
                !(x.contains("VIRTUAL") || x.contains("STORED") || x.contains("PERSISTENT"))
            })
            .map(|(name, ty, _)| {
                let kind = match ty.to_lowercase().as_str() {
                    "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint" | "decimal"
                    | "numeric" | "float" | "double" | "real" | "year" => Kind::Number,
                    "bit" | "binary" | "varbinary" | "tinyblob" | "blob" | "mediumblob" | "longblob"
                    | "geometry" | "point" | "linestring" | "polygon" | "multipoint"
                    | "multilinestring" | "multipolygon" | "geometrycollection" => Kind::Binary,
                    _ => Kind::Text,
                };
                Column { name, kind }
            })
            .collect();
        if columns.is_empty() {
            return Ok(0);
        }
        let col_list = columns.iter().map(|c| quote_ident(&c.name)).collect::<Vec<_>>().join(", ");
        let head = format!("INSERT INTO {} ({col_list}) VALUES\n", quote_ident(table));

        let mut copied = 0u64;
        let mut batch = String::new();
        let mut in_batch = 0usize;
        let result = src
            .query_iter(format!("SELECT {col_list} FROM {}", quote_ident(table)))
            .map_err(|e| e.to_string())?;
        for row in result {
            let row = row.map_err(|e| e.to_string())?;
            let values = row.unwrap();
            let mut tuple = String::from("(");
            for (i, (v, c)) in values.iter().zip(&columns).enumerate() {
                if i > 0 {
                    tuple.push(',');
                }
                tuple.push_str(&literal(v, c.kind));
            }
            tuple.push(')');

            if in_batch > 0 && batch.len() + tuple.len() > max_batch {
                sink.exec(&batch).map_err(|e| format!("{table}: {e}"))?;
                batch.clear();
                in_batch = 0;
                if self.cancel.load(Ordering::Relaxed) {
                    return Err("ยกเลิกแล้ว".into());
                }
                (self.on_progress)(Progress {
                    phase: "table".into(),
                    object: Some(table.to_string()),
                    done: index,
                    total,
                    rows: rows_before + copied,
                });
            }
            if in_batch == 0 {
                batch.push_str(&head);
            } else {
                batch.push_str(",\n");
            }
            batch.push_str(&tuple);
            in_batch += 1;
            copied += 1;
        }
        if in_batch > 0 {
            sink.exec(&batch).map_err(|e| format!("{table}: {e}"))?;
        }
        Ok(copied)
    }
}

/// Writes several databases into one .sql file for moving to another
/// machine. Each part starts with CREATE DATABASE + USE, so the import puts
/// every database back under its own name.
pub fn export_bundle(
    source: &ConnInfo,
    databases: &[String],
    path: &str,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(Progress),
) -> Result<CloneSummary, String> {
    let started = std::time::Instant::now();
    if databases.is_empty() {
        return Err("ยังไม่ได้เลือกฐานข้อมูล".into());
    }
    let mut src = connect(source, None).map_err(|e| format!("เชื่อมต่อต้นทางไม่ได้: {e}"))?;
    let version: String = src.query_first("SELECT VERSION()").ok().flatten().unwrap_or_default();
    let mut out = BufWriter::new(File::create(path).map_err(|e| format!("สร้างไฟล์ไม่ได้: {e}"))?);
    let mut total = CloneSummary { tables: 0, views: 0, triggers: 0, routines: 0, rows: 0, warnings: vec![], seconds: 0.0 };

    let result = (|| -> Result<(), String> {
        writeln!(out, "-- DB Clone bundle\n-- Databases: {}\n-- Server: {version}", databases.join(", "))
            .map_err(|e| e.to_string())?;
        let part = std::env::temp_dir().join(format!("dbclone-part-{}.sql", std::process::id()));
        let part_str = part.to_string_lossy().to_string();
        for (n, db) in databases.iter().enumerate() {
            let (cs, col): (String, String) = src
                .exec_first(
                    "SELECT DEFAULT_CHARACTER_SET_NAME, DEFAULT_COLLATION_NAME FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = ?",
                    (db,),
                )
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("ไม่พบฐานข้อมูล {db}"))?;
            let label = format!("[{}/{}] {db}", n + 1, databases.len());
            let s = Cloner {
                cancel,
                on_progress: |mut p: Progress| {
                    p.object = Some(format!("{label} › {}", p.object.unwrap_or_default()));
                    if p.phase != "done" {
                        on_progress(p);
                    }
                },
            }
            .run(CloneRequest {
                source: source.clone(),
                database: db.clone(),
                target: Target::File { path: part_str.clone() },
            })?;
            writeln!(
                out,
                "\n-- ============================================================\n\
                 CREATE DATABASE IF NOT EXISTS {q} CHARACTER SET {cs} COLLATE {col};\nUSE {q};",
                q = quote_ident(db)
            )
            .map_err(|e| e.to_string())?;
            let mut f = File::open(&part).map_err(|e| e.to_string())?;
            std::io::copy(&mut f, &mut out).map_err(|e| e.to_string())?;
            let _ = std::fs::remove_file(&part);
            total.tables += s.tables;
            total.views += s.views;
            total.triggers += s.triggers;
            total.routines += s.routines;
            total.rows += s.rows;
            total.warnings.extend(s.warnings.into_iter().map(|w| format!("{db}: {w}")));
        }
        out.flush().map_err(|e| e.to_string())
    })();
    if let Err(e) = result {
        drop(out);
        let _ = std::fs::remove_file(path);
        return Err(e);
    }
    total.seconds = started.elapsed().as_secs_f64();
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_definer() {
        assert_eq!(
            strip_definer("CREATE ALGORITHM=UNDEFINED DEFINER=`root`@`localhost` SQL SECURITY DEFINER VIEW `v` AS select 1"),
            "CREATE ALGORITHM=UNDEFINED SQL SECURITY DEFINER VIEW `v` AS select 1"
        );
        assert_eq!(
            strip_definer("CREATE DEFINER=`a b`@`%` TRIGGER t BEFORE INSERT"),
            "CREATE TRIGGER t BEFORE INSERT"
        );
        assert_eq!(strip_definer("CREATE TABLE x"), "CREATE TABLE x");
    }

    #[test]
    fn views_in_dependency_order() {
        let v = |n: &str, d: &str| (n.to_string(), format!("CREATE VIEW `{n}` AS {d}"));
        let got: Vec<String> = order_views(vec![
            v("a_top", "select * from `b_mid`"),
            v("b_mid", "select * from `c_base` join `t`"),
            v("c_base", "select 1 from `t`"),
        ])
        .into_iter()
        .map(|x| x.0)
        .collect();
        assert_eq!(got, ["c_base", "b_mid", "a_top"]);
    }

    #[test]
    fn literals() {
        assert_eq!(literal(&Value::NULL, Kind::Text), "NULL");
        assert_eq!(literal(&Value::Bytes(b"it's\n".to_vec()), Kind::Text), "'it\\'s\\n'");
        assert_eq!(literal(&Value::Bytes(b"42".to_vec()), Kind::Number), "42");
        assert_eq!(literal(&Value::Bytes(vec![0, 255]), Kind::Binary), "0x00FF");
        assert_eq!(literal(&Value::Bytes(vec![]), Kind::Binary), "''");
        assert_eq!(quote_ident("a`b"), "`a``b`");
    }
}
