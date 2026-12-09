//! Runs against a real server. Skipped unless DBCLONE_TEST_PORT is set:
//!   DBCLONE_TEST_PORT=3307 DBCLONE_TEST_DB=shop cargo test --test live_clone -- --nocapture
use dbclone_lib::clone::{CloneRequest, Cloner, Target};
use dbclone_lib::scan::{self, ConnInfo};
use std::sync::atomic::AtomicBool;

fn conn() -> Option<(ConnInfo, String)> {
    let port = std::env::var("DBCLONE_TEST_PORT").ok()?.parse().ok()?;
    let db = std::env::var("DBCLONE_TEST_DB").unwrap_or_else(|_| "shop".into());
    Some((ConnInfo { host: "127.0.0.1".into(), port, user: "root".into(), password: String::new() }, db))
}

fn run(req: CloneRequest) -> Result<dbclone_lib::clone::CloneSummary, String> {
    let cancel = AtomicBool::new(false);
    let mut steps = 0;
    let r = Cloner { cancel: &cancel, on_progress: |_| steps += 1 }.run(req);
    println!("progress events: {steps}");
    r
}

#[test]
fn scan_finds_server() {
    let Some((c, db)) = conn() else { return };
    let r = scan::scan();
    println!("{}", serde_json::to_string_pretty(&r).unwrap());
    let s = r.servers.iter().find(|s| s.conn.port == c.port).expect("server found by scan");
    assert!(s.databases.iter().any(|d| d.name == db));
}

#[test]
fn clone_to_server_and_file() {
    let Some((c, db)) = conn() else { return };
    let copy = format!("{db}_copy");
    let s = run(CloneRequest {
        source: c.clone(),
        database: db.clone(),
        target: Target::Server { conn: c.clone(), database: copy.clone(), overwrite: true },
    })
    .expect("clone to server");
    println!("{s:#?}");

    // Same name as an existing db without overwrite must fail and leave it alone.
    let err = run(CloneRequest {
        source: c.clone(),
        database: db.clone(),
        target: Target::Server { conn: c.clone(), database: copy.clone(), overwrite: false },
    })
    .unwrap_err();
    println!("expected error: {err}");

    let path = std::env::temp_dir().join(format!("{db}.sql"));
    let f = run(CloneRequest {
        source: c,
        database: db,
        target: Target::File { path: path.to_string_lossy().into() },
    })
    .expect("dump to file");
    println!("{f:#?}\nfile: {}", path.display());
}
