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

/// Move to a "new machine": bundle on DBCLONE_TEST_PORT, import on DBCLONE_TEST_PORT2.
///   DBCLONE_TEST_PORT=3307 DBCLONE_TEST_PORT2=3309 cargo test --test live_clone move_ -- --nocapture
#[test]
fn move_to_new_machine() {
    use dbclone_lib::restore::{self, ImportRequest};
    let Some((src, _)) = conn() else { return };
    let Some(port2) = std::env::var("DBCLONE_TEST_PORT2").ok().and_then(|p| p.parse().ok()) else { return };
    let dst = ConnInfo { port: port2, ..src.clone() };
    let cancel = AtomicBool::new(false);
    let path = std::env::temp_dir().join("dbclone-bundle.sql").to_string_lossy().to_string();

    let s = dbclone_lib::clone::export_bundle(&src, &["shop".into(), "blog".into()], &path, &cancel, |_| {})
        .expect("bundle export");
    println!("export {s:#?}");

    let info = restore::inspect(&path).unwrap();
    println!("inspect {info:#?}");
    assert_eq!(info.databases, ["shop", "blog"]);

    let req = |overwrite| ImportRequest { path: path.clone(), conn: dst.clone(), database: None, overwrite };
    let s = restore::import(req(false), &cancel, |_| {}).expect("import");
    println!("import {s:#?}");
    // Second time: refused without overwrite, accepted with it.
    let e = restore::import(req(false), &cancel, |_| {}).unwrap_err();
    println!("expected: {e}");
    restore::import(req(true), &cancel, |_| {}).expect("import with overwrite");

    // A one-database file goes in under a chosen name.
    let single = std::env::temp_dir().join("dbclone-single.sql").to_string_lossy().to_string();
    run(CloneRequest { source: src.clone(), database: "blog".into(), target: Target::File { path: single.clone() } }).unwrap();
    let info = restore::inspect(&single).unwrap();
    assert!(info.databases.is_empty());
    assert_eq!(info.name_hint.as_deref(), Some("blog"));
    let s = restore::import(
        ImportRequest { path: single, conn: dst.clone(), database: Some("blog_renamed".into()), overwrite: true },
        &cancel,
        |_| {},
    )
    .expect("single import");
    assert_eq!(s.databases, ["blog_renamed"]);

    // A mysqldump file, if given.
    if let Ok(dump) = std::env::var("DBCLONE_TEST_MYSQLDUMP") {
        let info = restore::inspect(&dump).unwrap();
        println!("mysqldump inspect {info:#?}");
        let s = restore::import(
            ImportRequest { path: dump, conn: dst, database: Some("from_mysqldump".into()), overwrite: true },
            &cancel,
            |_| {},
        )
        .expect("mysqldump import");
        println!("mysqldump import {s:#?}");
    }
}
