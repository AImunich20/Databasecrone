//! Finds database servers running on this machine.
//!
//! Two sources are combined:
//! 1. Known installations (XAMPP, MAMP, Laragon, WAMP, Homebrew...) found on
//!    disk, whose config file may name a non-default port.
//! 2. A probe of common MySQL/MariaDB ports on 127.0.0.1.
//! Every open port is then tried with the stack's default credentials.

use mysql::prelude::*;
use mysql::{Conn, OptsBuilder};
use serde::{Deserialize, Serialize};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ConnInfo {
    pub host: String,
    pub port: u16,
    pub user: String,
    #[serde(default)]
    pub password: String,
}

#[derive(Debug, Serialize)]
pub struct DbInfo {
    pub name: String,
    pub tables: u64,
    pub size_bytes: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerStatus {
    Ok,
    AuthRequired,
    Error,
}

#[derive(Debug, Serialize)]
pub struct ServerInfo {
    pub conn: ConnInfo,
    /// Where it came from, e.g. "XAMPP".
    pub source: Option<String>,
    pub version: Option<String>,
    pub status: ServerStatus,
    pub error: Option<String>,
    pub databases: Vec<DbInfo>,
}

#[derive(Debug, Serialize)]
pub struct Installation {
    pub name: String,
    pub path: String,
    pub port: u16,
    pub running: bool,
}

#[derive(Debug, Serialize)]
pub struct ScanResult {
    pub installs: Vec<Installation>,
    pub servers: Vec<ServerInfo>,
}

const SYSTEM_DBS: &[&str] = &["information_schema", "performance_schema", "mysql", "sys"];
const COMMON_PORTS: &[u16] = &[3306, 3307, 3308, 3309, 3310, 8889];

struct KnownStack {
    name: &'static str,
    /// Install folder that proves the stack is present.
    root: &'static str,
    /// Config files (relative to root) that may contain `port=`.
    configs: &'static [&'static str],
    default_port: u16,
    /// Default credentials, tried in order.
    creds: &'static [(&'static str, &'static str)],
}

#[cfg(target_os = "macos")]
const STACKS: &[KnownStack] = &[
    KnownStack {
        name: "XAMPP",
        root: "/Applications/XAMPP/xamppfiles",
        configs: &["etc/my.cnf"],
        default_port: 3306,
        creds: &[("root", "")],
    },
    KnownStack {
        name: "MAMP",
        root: "/Applications/MAMP",
        configs: &["conf/my.cnf"],
        default_port: 8889,
        creds: &[("root", "root")],
    },
    KnownStack {
        name: "Homebrew",
        root: "/opt/homebrew/var/mysql",
        configs: &["../../etc/my.cnf"],
        default_port: 3306,
        creds: &[("root", "")],
    },
    KnownStack {
        name: "Homebrew",
        root: "/usr/local/var/mysql",
        configs: &["../../etc/my.cnf"],
        default_port: 3306,
        creds: &[("root", "")],
    },
];

#[cfg(target_os = "windows")]
const STACKS: &[KnownStack] = &[
    KnownStack {
        name: "XAMPP",
        root: "C:\\xampp",
        configs: &["mysql\\bin\\my.ini"],
        default_port: 3306,
        creds: &[("root", "")],
    },
    KnownStack {
        name: "Laragon",
        root: "C:\\laragon",
        configs: &["bin\\mysql\\my.ini"],
        default_port: 3306,
        creds: &[("root", "")],
    },
    KnownStack {
        name: "WampServer",
        root: "C:\\wamp64",
        configs: &[],
        default_port: 3306,
        creds: &[("root", "")],
    },
    KnownStack {
        name: "WampServer",
        root: "C:\\wamp",
        configs: &[],
        default_port: 3306,
        creds: &[("root", "")],
    },
    KnownStack {
        name: "MAMP",
        root: "C:\\MAMP",
        configs: &["conf\\my.ini"],
        default_port: 3306,
        creds: &[("root", "root")],
    },
];

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const STACKS: &[KnownStack] = &[KnownStack {
    name: "XAMPP",
    root: "/opt/lampp",
    configs: &["etc/my.cnf"],
    default_port: 3306,
    creds: &[("root", "")],
}];

/// Reads `port = N` from the [mysqld] (or [client]) section of a my.cnf / my.ini.
fn port_from_config(path: &Path) -> Option<u16> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut section = String::new();
    let mut found = None;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            section = line.trim_matches(|c| c == '[' || c == ']').to_lowercase();
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        if k.trim().eq_ignore_ascii_case("port") {
            if let Ok(p) = v.trim().parse::<u16>() {
                if section == "mysqld" {
                    return Some(p);
                }
                found.get_or_insert(p);
            }
        }
    }
    found
}

fn port_open(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
}

pub fn connect(c: &ConnInfo, db: Option<&str>) -> Result<Conn, mysql::Error> {
    let opts = OptsBuilder::new()
        .ip_or_hostname(Some(c.host.clone()))
        .tcp_port(c.port)
        .user(Some(c.user.clone()))
        .pass(Some(c.password.clone()))
        .db_name(db.map(str::to_string))
        .prefer_socket(false)
        .tcp_connect_timeout(Some(Duration::from_secs(3)));
    Conn::new(opts)
}

fn is_auth_error(e: &mysql::Error) -> bool {
    // 1045 = access denied, 1698 = auth plugin refuses (e.g. unix_socket for root)
    matches!(e, mysql::Error::MySqlError(me) if me.code == 1045 || me.code == 1698)
}

pub fn list_databases(conn: &mut Conn) -> Result<Vec<DbInfo>, mysql::Error> {
    let rows: Vec<(String, u64, u64)> = conn.query(
        "SELECT s.SCHEMA_NAME,
                CAST(COUNT(t.TABLE_NAME) AS UNSIGNED),
                CAST(COALESCE(SUM(t.DATA_LENGTH + t.INDEX_LENGTH), 0) AS UNSIGNED)
         FROM information_schema.SCHEMATA s
         LEFT JOIN information_schema.TABLES t ON t.TABLE_SCHEMA = s.SCHEMA_NAME
         GROUP BY s.SCHEMA_NAME
         ORDER BY s.SCHEMA_NAME",
    )?;
    Ok(rows
        .into_iter()
        .filter(|(n, _, _)| !SYSTEM_DBS.contains(&n.to_lowercase().as_str()))
        .map(|(name, tables, size_bytes)| DbInfo { name, tables, size_bytes })
        .collect())
}

/// Connects with `c` and lists its databases; used by the scan and by the
/// "connect with password" form.
pub fn inspect(c: ConnInfo, source: Option<String>) -> ServerInfo {
    let mut info = ServerInfo {
        conn: c.clone(),
        source,
        version: None,
        status: ServerStatus::Error,
        error: None,
        databases: vec![],
    };
    match connect(&c, None) {
        Ok(mut conn) => {
            info.version = conn.query_first::<String, _>("SELECT VERSION()").ok().flatten();
            match list_databases(&mut conn) {
                Ok(dbs) => {
                    info.databases = dbs;
                    info.status = ServerStatus::Ok;
                }
                Err(e) => info.error = Some(e.to_string()),
            }
        }
        Err(e) => {
            info.status = if is_auth_error(&e) { ServerStatus::AuthRequired } else { ServerStatus::Error };
            info.error = Some(e.to_string());
        }
    }
    info
}

pub fn scan() -> ScanResult {
    let mut installs = vec![];
    // (port, label, credentials to try)
    let mut targets: Vec<(u16, Option<String>, Vec<(&str, &str)>)> = vec![];

    for s in STACKS {
        let root = PathBuf::from(s.root);
        if !root.exists() {
            continue;
        }
        let port = s
            .configs
            .iter()
            .find_map(|rel| port_from_config(&root.join(rel)))
            .unwrap_or(s.default_port);
        let running = port_open(port);
        installs.push(Installation {
            name: s.name.to_string(),
            path: s.root.to_string(),
            port,
            running,
        });
        if running {
            match targets.iter_mut().find(|t| t.0 == port) {
                Some(t) => {
                    // Two stacks on one port: keep the first label, add its creds.
                    for c in s.creds {
                        if !t.2.contains(c) {
                            t.2.push(*c);
                        }
                    }
                }
                None => targets.push((port, Some(s.name.to_string()), s.creds.to_vec())),
            }
        }
    }

    for &p in COMMON_PORTS {
        if !targets.iter().any(|t| t.0 == p) && port_open(p) {
            targets.push((p, None, vec![("root", ""), ("root", "root")]));
        }
    }

    let servers = targets
        .into_iter()
        .map(|(port, source, creds)| {
            let mut last = None;
            for (user, pass) in creds {
                let info = inspect(
                    ConnInfo { host: "127.0.0.1".into(), port, user: user.into(), password: pass.into() },
                    source.clone(),
                );
                if matches!(info.status, ServerStatus::Ok) {
                    return info;
                }
                let auth = matches!(info.status, ServerStatus::AuthRequired);
                last = Some(info);
                if !auth {
                    break; // not a credential problem; other creds won't help
                }
            }
            let mut info = last.expect("at least one credential is always tried");
            // Show the form with the first user name and an empty password.
            info.conn.password.clear();
            info
        })
        .collect();

    ScanResult { installs, servers }
}
