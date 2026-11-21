//! ultimia dashboard — local realtime admin panel for the SoulWorker emulator.
//!
//! Reads ultimia's SQLite DB, ultimia.json config and log files directly; the
//! emulator itself is untouched. This library serves the embedded index.html
//! UI plus JSON APIs and an SSE live stream on /events; the binary in
//! main.rs wraps it in a native Tauri window.
//!
//! Env:  ULTIMIA_RUN, DASH_PORT, ULTIMIA_EXE, ULTIMIA_ITEMS_TXT override the defaults
//!       (run dir = ./run, port = 8377, exe = ./ultimia-server.exe, items = ./items.txt).
//! CLI:  --run DIR --port N --server EXE (same overrides, win over env).

use axum::{
    extract::State,
    http::StatusCode,
    response::{
        sse::{Event, KeepAlive, Sse},
        Html, IntoResponse, Response,
    },
    routing::{get, post},
    Json, Router,
};
use futures_util::{stream, Stream, StreamExt};
use argon2::{
    password_hash::{PasswordHasher, SaltString},
    Argon2,
};
use rusqlite::{params, Connection, OpenFlags};
use serde_json::{json, Map, Value};
use std::{
    collections::HashMap,
    net::TcpStream,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use tokio_stream::wrappers::IntervalStream;

#[derive(Clone)]
pub struct Cfg {
    run_dir: PathBuf,
    ultimia_exe: PathBuf,
    proc: ServerProc,
    item_names: Arc<HashMap<u32, String>>,
    /// Wall-clock secs when the login port was first seen up; None while down.
    /// Drives the UI's live uptime clock (reset on every restart).
    online_since: Arc<Mutex<Option<f64>>>,
}

impl Cfg {
    fn db_path(&self) -> PathBuf {
        self.run_dir.join("data").join("ultimia.db")
    }
    fn config_path(&self) -> PathBuf {
        self.run_dir.join("ultimia.json")
    }
    fn log_dir(&self) -> PathBuf {
        self.run_dir.join("log")
    }
}

/// ultimia child process spawned by this dashboard (None = not ours / not running).
type ServerProc = Arc<Mutex<Option<Child>>>;

// ---------------------------------------------------------------------------
// Data access
// ---------------------------------------------------------------------------

fn open_db(cfg: &Cfg) -> Result<Connection, String> {
    Connection::open_with_flags(&cfg.db_path(), OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("db: {e}"))
}

/// Writable connection for admin edits. busy_timeout rides out ultimia's
/// own short write transactions.
fn open_db_rw(cfg: &Cfg) -> Result<Connection, String> {
    let con = Connection::open(&cfg.db_path()).map_err(|e| format!("db: {e}"))?;
    con.busy_timeout(Duration::from_secs(5))
        .map_err(|e| format!("db: {e}"))?;
    Ok(con)
}

fn table_names(con: &Connection) -> Vec<String> {
    let mut st = match con.prepare("SELECT name FROM sqlite_master WHERE type='table'") {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    st.query_map([], |r| r.get(0))
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
}

fn rows_json(con: &Connection, sql: &str) -> Vec<Value> {
    let mut st = match con.prepare(sql) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let n = st.column_count();
    let names: Vec<String> = (0..n)
        .map(|i| st.column_name(i).unwrap_or("").to_string())
        .collect();
    let mut out = Vec::new();
    let mut rows = match st.query([]) {
        Ok(r) => r,
        Err(_) => return out,
    };
    while let Ok(Some(row)) = rows.next() {
        let mut obj = Map::new();
        for (i, name) in names.iter().enumerate() {
            let v = match row.get_ref(i) {
                Ok(rusqlite::types::ValueRef::Null) => Value::Null,
                Ok(rusqlite::types::ValueRef::Integer(v)) => json!(v),
                Ok(rusqlite::types::ValueRef::Real(v)) => json!(v),
                Ok(rusqlite::types::ValueRef::Text(v)) => {
                    json!(String::from_utf8_lossy(v).to_string())
                }
                Ok(rusqlite::types::ValueRef::Blob(v)) => {
                    json!(format!("<blob {}B>", v.len()))
                }
                Err(_) => Value::Null,
            };
            obj.insert(name.clone(), v);
        }
        out.push(Value::Object(obj));
    }
    out
}

fn snapshot(cfg: &Cfg) -> Value {
    let mut out = json!({ "ts": now_secs(), "accounts": [], "characters": [],
                          "items": [], "quests": [], "quest_done": [], "counts": {} });
    let con = match open_db(cfg) {
        Ok(c) => c,
        Err(e) => {
            out["error"] = json!(e);
            return out;
        }
    };
    let names = table_names(&con);
    let mut counts = Map::new();
    for t in &names {
        let n: i64 = con
            .query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| r.get(0))
            .unwrap_or(0);
        counts.insert(t.clone(), json!(n));
    }
    out["counts"] = Value::Object(counts);
    let has = |t: &str| names.iter().any(|n| n == t);
    if has("account") {
        out["accounts"] = json!(rows_json(
            &con,
            "SELECT id, name, cash, created_at FROM account ORDER BY id"
        ));
    }
    if has("character") {
        out["characters"] = json!(rows_json(
            &con,
            "SELECT c.id, c.account_id, a.name AS account, c.slot, c.name, c.class,
                    c.level, c.exp, c.zenny, c.ether, c.bp, c.outfit, c.deck_slots,
                    c.created_at
             FROM character c LEFT JOIN account a ON a.id=c.account_id
             ORDER BY c.account_id, c.slot"
        ));
    }
    if has("item") {
        let mut items = rows_json(
            &con,
            "SELECT i.id, i.character_id, ch.name AS character, i.storage, i.slot,
                    i.item_id, i.count
             FROM item i LEFT JOIN character ch ON ch.id=i.character_id
             ORDER BY i.character_id, i.storage, i.slot"
        );
        for it in items.iter_mut() {
            if let (Some(id), Some(obj)) = (
                it.get("item_id").and_then(|v| v.as_u64()),
                it.as_object_mut(),
            ) {
                if let Some(name) = cfg.item_names.get(&(id as u32)) {
                    obj.insert("name".into(), json!(name));
                }
            }
        }
        out["items"] = json!(items);
    }
    if has("quest") {
        out["quests"] = json!(rows_json(
            &con,
            "SELECT character_id, episode, is_helper, is_failed, steps FROM quest
             ORDER BY character_id, episode LIMIT 500"
        ));
    }
    if has("quest_done") {
        out["quest_done"] = json!(rows_json(
            &con,
            "SELECT character_id, episode, done_at FROM quest_done"
        ));
    }
    out
}

/// item_id → display name from ultimia's docs/items.txt (tab-separated:
/// id, name, group, bag, stack). Path: ULTIMIA_ITEMS_TXT env, else the
/// soulworker-docs copy next to the run dir, else the dev default.
fn load_item_names(run_dir: &PathBuf) -> HashMap<u32, String> {
    let candidates = [
        std::env::var("ULTIMIA_ITEMS_TXT").ok().map(PathBuf::from),
        Some(run_dir.join("..").join("soulworker-docs").join("docs").join("items.txt")),
        Some(PathBuf::from("items.txt")),
    ];
    let path = candidates.into_iter().flatten().find(|p| p.is_file());
    let Some(path) = path else { return HashMap::new() };
    let mut map = HashMap::new();
    if let Ok(text) = std::fs::read_to_string(&path) {
        for line in text.lines() {
            if line.starts_with('#') || line.trim().is_empty() {
                continue;
            }
            let mut f = line.split('\t');
            let id = f.next().and_then(|s| s.trim().parse::<u32>().ok());
            if let (Some(id), Some(name)) = (id, f.next()) {
                map.insert(id, name.trim().to_string());
            }
        }
    }
    eprintln!("item names: {} entries from {}", map.len(), path.display());
    map
}

fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn config_view(cfg: &Cfg) -> Value {
    std::fs::read_to_string(cfg.config_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({ "_error": "config unreadable" }))
}

/// Same Argon2id hash ultimia itself uses for account passwords.
fn hash_password(password: &str) -> Result<String, Box<dyn std::error::Error>> {
    let mut salt = [0u8; 16];
    getrandom::getrandom(&mut salt)?;
    let salt = SaltString::encode_b64(&salt)?;
    Ok(Argon2::default()
        .hash_password(password.as_bytes(), &salt)?
        .to_string())
}

fn log_tail(cfg: &Cfg, n: usize) -> Vec<String> {
    let mut files: Vec<PathBuf> = match std::fs::read_dir(cfg.log_dir()) {
        Ok(rd) => rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().map(|e| e == "log").unwrap_or(false))
            .collect(),
        Err(_) => return Vec::new(),
    };
    files.sort_by_key(|p| {
        std::fs::metadata(p)
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH)
    });
    let Some(latest) = files.last() else { return Vec::new() };
    let text = std::fs::read_to_string(latest).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].iter().map(|s| s.to_string()).collect()
}

/// IP ultimia is reachable on: explicit public_ip/bind_ip from ultimia.json, or the
/// default-route LAN address when set to "auto" (same trick ultimia itself uses).
fn server_ip(cfg: &Cfg) -> Option<std::net::IpAddr> {
    let conf = config_view(cfg);
    for key in ["public_ip", "bind_ip"] {
        if let Some(v) = conf.get(key).and_then(|v| v.as_str()) {
            if v != "auto" {
                if let Ok(ip) = v.parse::<std::net::IpAddr>() {
                    return Some(ip);
                }
            }
        }
    }
    // "auto": UDP connect picks the default-route source address (no packet sent)
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("192.0.2.1:80").ok()?;
    sock.local_addr().ok().map(|a| a.ip())
}

fn port_open(ip: std::net::IpAddr, port: u16) -> bool {
    TcpStream::connect_timeout(
        &std::net::SocketAddr::new(ip, port),
        Duration::from_millis(500),
    )
    .is_ok()
}

/// ultimia's login/game ports from ultimia.json (defaults are ultimia's own).
fn ultimia_ports(cfg: &Cfg) -> (u16, u16) {
    let conf = config_view(cfg);
    let get = |k: &str, d: u16| conf.get(k).and_then(|v| v.as_u64()).map(|v| v as u16).unwrap_or(d);
    (get("login_port", 15001), get("game_port", 10200))
}

/// Login port reachable on either localhost or the LAN bind address.
fn login_open(cfg: &Cfg) -> bool {
    let (login_port, _) = ultimia_ports(cfg);
    port_open(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), login_port)
        || server_ip(cfg).map(|ip| port_open(ip, login_port)).unwrap_or(false)
}

fn status(cfg: &Cfg) -> Value {
    let (login_port, game_port) = ultimia_ports(cfg);
    let game_ip = server_ip(cfg).unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
    let login = port_open(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), login_port)
        || server_ip(cfg).map(|ip| port_open(ip, login_port)).unwrap_or(false);
    // Start the uptime clock the first tick the login port is up; clear it the
    // moment it goes down so a restart begins a fresh count.
    let online_since = {
        let mut g = cfg.online_since.lock().unwrap_or_else(|e| e.into_inner());
        *g = if login { Some(g.unwrap_or_else(now_secs)) } else { None };
        *g
    };
    json!({
        "ports": {
            "login": login,
            "game": port_open(game_ip, game_port),
        },
        "login_port": login_port,
        "game_port": game_port,
        "ip": game_ip.to_string(),
        "managed": cfg.proc.lock().map(|p| p.is_some()).unwrap_or(false),
        "online_since": online_since,
        "config": config_view(cfg),
    })
}

// ---------------------------------------------------------------------------
// Server process control
// ---------------------------------------------------------------------------

/// PID listening on ultimia's login port, via `netstat -ano` (Windows).
fn ultimia_pid(cfg: &Cfg) -> Option<u32> {
    let (login_port, _) = ultimia_ports(cfg);
    let suffix = format!(":{login_port}");
    let mut netstat = Command::new("netstat");
    netstat.args(["-ano", "-p", "tcp"]);
    #[cfg(windows)]
    netstat.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let out = netstat.output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        // TCP  192.168.0.10:15001  0.0.0.0:0  LISTENING  7440
        if cols.len() >= 5
            && cols[3] == "LISTENING"
            && cols[1].ends_with(&suffix)
            && cols[1].parse::<std::net::SocketAddr>().is_ok()
        {
            if let Ok(pid) = cols[4].parse::<u32>() {
                return Some(pid);
            }
        }
    }
    None
}

fn kill_pid(pid: u32) -> bool {
    let mut taskkill = Command::new("taskkill");
    taskkill.args(["/PID", &pid.to_string(), "/F"]);
    #[cfg(windows)]
    taskkill.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    taskkill
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn server_start(cfg: &Cfg) -> Value {
    if login_open(cfg) {
        return json!({"ok": true, "note": "already running (not spawned by dashboard)"});
    }
    if !cfg.ultimia_exe.exists() {
        return json!({"ok": false, "error": format!("ultimia-server.exe not found: {}", cfg.ultimia_exe.display())});
    }
    let mut spawn = Command::new(&cfg.ultimia_exe);
    spawn
        .current_dir(&cfg.run_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    spawn.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let child = spawn.spawn();
    match child {
        Ok(c) => {
            if let Ok(mut g) = cfg.proc.lock() {
                *g = Some(c);
            }
            // wait for the login port (up to ~8s)
            for _ in 0..40 {
                std::thread::sleep(Duration::from_millis(200));
                if login_open(cfg) {
                    return json!({"ok": true, "note": "ultimia started"});
                }
            }
            json!({"ok": false, "error": "spawned but port 15001 never opened — check run/log"})
        }
        Err(e) => json!({"ok": false, "error": e.to_string()}),
    }
}

fn server_stop(cfg: &Cfg) -> Value {
    let mut killed_own = false;
    if let Ok(mut g) = cfg.proc.lock() {
        if let Some(mut c) = g.take() {
            let _ = c.kill();
            let _ = c.wait();
            killed_own = true;
        }
    }
    if !killed_own {
        if let Some(pid) = ultimia_pid(cfg) {
            if kill_pid(pid) {
                return json!({"ok": true, "note": format!("killed external ultimia pid {pid}")});
            }
            return json!({"ok": false, "error": format!("taskkill failed for pid {pid}")});
        }
        return json!({"ok": true, "note": "already stopped"});
    }
    json!({"ok": true, "note": "ultimia stopped"})
}

async fn api_server(
    State(cfg): State<Arc<Cfg>>,
    axum::extract::Path(action): axum::extract::Path<String>,
) -> Response {
    let res = match action.as_str() {
        "start" => tokio::task::spawn_blocking({
            let cfg = cfg.clone();
            move || server_start(&cfg)
        }).await.unwrap_or_else(|e| json!({"ok": false, "error": e.to_string()})),
        "stop" => tokio::task::spawn_blocking({
            let cfg = cfg.clone();
            move || server_stop(&cfg)
        }).await.unwrap_or_else(|e| json!({"ok": false, "error": e.to_string()})),
        "restart" => {
            let s = tokio::task::spawn_blocking({
                let cfg = cfg.clone();
                move || server_stop(&cfg)
            }).await.unwrap_or_else(|e| json!({"ok": false, "error": e.to_string()}));
            tokio::time::sleep(Duration::from_millis(400)).await;
            let st = tokio::task::spawn_blocking({
                let cfg = cfg.clone();
                move || server_start(&cfg)
            }).await.unwrap_or_else(|e| json!({"ok": false, "error": e.to_string()}));
            json!({"stop": s, "start": st})
        }
        _ => return (StatusCode::NOT_FOUND, Json(json!({"error":"unknown action"}))).into_response(),
    };
    Json(res).into_response()
}

// ---------------------------------------------------------------------------
// Admin writes (SQLite)
// ---------------------------------------------------------------------------

/// POST /api/admin/{kind}/{id}  body: {"set"|"add": n} or {"item_id":u32,"count":u16}
/// kind: account-cash | account-rename | account-create | account-password |
///       account-delete | account-gm | char-level | char-exp | char-zenny |
///       char-ether | char-bp | char-outfit | char-item
async fn api_admin(
    State(cfg): State<Arc<Cfg>>,
    axum::extract::Path((kind, id)): axum::extract::Path<(String, i64)>,
    Json(body): Json<Value>,
) -> Response {
    let num = |keys: &[&str]| -> Option<i64> {
        for k in keys {
            if let Some(v) = body.get(*k).and_then(|v| v.as_i64()) {
                return Some(v);
            }
        }
        None
    };
    let res: Result<String, Box<dyn std::error::Error>> = (|| -> Result<String, Box<dyn std::error::Error>> {
        let con = open_db_rw(&cfg)?;
        match kind.as_str() {
            "account-cash" => {
                let v = num(&["set", "add", "cash"]).ok_or("missing value")?;
                if body.get("add").is_some() {
                    con.execute("UPDATE account SET cash = cash + ?1 WHERE id=?2",
                                rusqlite::params![v, id])?;
                } else {
                    con.execute("UPDATE account SET cash=?1 WHERE id=?2",
                                rusqlite::params![v, id])?;
                }
                Ok(format!("account {id} cash updated"))
            }
            "char-level" | "char-exp" | "char-zenny" | "char-ether" | "char-bp" | "char-outfit" => {
                let col = match kind.as_str() {
                    "char-level" => "level",
                    "char-exp" => "exp",
                    "char-zenny" => "zenny",
                    "char-ether" => "ether",
                    "char-bp" => "bp",
                    _ => "outfit",
                };
                let v = num(&["set", "add", "value", "level", "exp", "zenny", "ether", "bp", "outfit"])
                    .ok_or("missing value")?;
                if body.get("add").is_some() {
                    con.execute(&format!("UPDATE character SET {col} = {col} + ?1 WHERE id=?2"),
                                rusqlite::params![v, id])?;
                } else {
                    con.execute(&format!("UPDATE character SET {col}=?1 WHERE id=?2"),
                                rusqlite::params![v, id])?;
                }
                Ok(format!("character {id} {col} updated"))
            }
            "account-create" => {
                let name = body.get("name").and_then(|v| v.as_str()).ok_or("missing name")?;
                let pass = body.get("password").and_then(|v| v.as_str()).ok_or("missing password")?;
                if name.is_empty() || pass.is_empty() { return Err("name and password required".into()); }
                let cash = body.get("cash").and_then(|v| v.as_i64()).unwrap_or(0);
                let hash = hash_password(pass)?;
                con.execute(
                    "INSERT INTO account(name, password_hash, cash, created_at)
                     VALUES (?1, ?2, ?3, strftime('%s','now'))",
                    params![name, hash, cash])?;
                Ok(format!("account '{name}' created (id {})", con.last_insert_rowid()))
            }
            "account-password" => {
                let pass = body.get("password").and_then(|v| v.as_str()).ok_or("missing password")?;
                if pass.is_empty() { return Err("password required".into()); }
                let hash = hash_password(pass)?;
                con.execute("UPDATE account SET password_hash=?1 WHERE id=?2",
                            params![hash, id])?;
                Ok(format!("account {id} password reset"))
            }
            "account-rename" => {
                let name = body.get("name").and_then(|v| v.as_str()).ok_or("missing name")?;
                if name.is_empty() { return Err("name required".into()); }
                let dup: i64 = con.query_row(
                    "SELECT COUNT(*) FROM account WHERE name=?1 AND id!=?2",
                    params![name, id], |r| r.get(0))?;
                if dup > 0 { return Err(format!("name '{name}' already taken").into()); }
                let old: String = con.query_row(
                    "SELECT name FROM account WHERE id=?1", params![id], |r| r.get(0))?;
                con.execute("UPDATE account SET name=?1 WHERE id=?2", params![name, id])?;
                // keep gm_accounts in sync if the old name was listed
                let mut conf = config_view(&cfg);
                let mut gm: Vec<String> = conf.get("gm_accounts")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                if gm.iter().any(|n| n == &old) {
                    for n in gm.iter_mut() { if n == &old { *n = name.to_string(); } }
                    conf["gm_accounts"] = serde_json::json!(gm);
                    if let Ok(txt) = serde_json::to_string_pretty(&conf) {
                        let _ = std::fs::write(cfg.config_path(), txt);
                    }
                }
                Ok(format!("account {id} renamed '{old}' → '{name}'"))
            }
            "account-delete" => {
                if body.get("confirm").and_then(|v| v.as_str()) != Some("DELETE") {
                    return Err("requires {\"confirm\":\"DELETE\"}".into());
                }
                // cascade: per-character rows first, then characters, then account
                for t in ["buyback", "item", "quest", "quest_done", "maze_clear", "skill", "skill_deck"] {
                    con.execute(&format!(
                        "DELETE FROM {t} WHERE character_id IN (SELECT id FROM character WHERE account_id=?1)"),
                        params![id])?;
                }
                con.execute("DELETE FROM character WHERE account_id=?1", params![id])?;
                con.execute("DELETE FROM account WHERE id=?1", params![id])?;
                Ok(format!("account {id} and all characters deleted"))
            }
            "account-gm" => {
                // toggle membership in ultimia.json gm_accounts (needs server restart)
                let name: String = con.query_row(
                    "SELECT name FROM account WHERE id=?1", params![id], |r| r.get(0))?;
                let add = body.get("add").and_then(|v| v.as_bool()).unwrap_or(true);
                let mut conf = config_view(&cfg);
                let mut list: Vec<String> = conf.get("gm_accounts")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                let had = list.iter().any(|n| n == &name);
                if add && !had { list.push(name.clone()); }
                if !add { list.retain(|n| n != &name); }
                conf["gm_accounts"] = json!(list);
                std::fs::write(cfg.config_path(), serde_json::to_string_pretty(&conf)?)?;
                Ok(format!("gm {} for '{name}' — restart ultimia to apply", if add {"granted"} else {"revoked"}))
            }
            "char-item" => {
                let item_id = body.get("item_id").and_then(|v| v.as_u64())
                    .ok_or("missing item_id")? as u32;
                let count = body.get("count").and_then(|v| v.as_u64()).unwrap_or(1) as u16;
                // first free inventory slot (storage 0)
                let used: Vec<i64> = {
                    let mut st = con.prepare(
                        "SELECT slot FROM item WHERE character_id=?1 AND storage=0")?;
                    let rows = st.query_map(rusqlite::params![id], |r| r.get(0))?;
                    rows.collect::<Result<Vec<i64>, _>>()?
                };
                let slot = (0..200i64).find(|s| !used.contains(s)).ok_or("inventory full")?;
                con.execute(
                    "INSERT INTO item(character_id, storage, slot, item_id, count, created_at)
                     VALUES (?1, 0, ?2, ?3, ?4, strftime('%s','now'))",
                    rusqlite::params![id, slot, item_id, count])?;
                Ok(format!("gave item {item_id} x{count} to character {id} (slot {slot})"))
            }
            _ => return Err(format!("unknown kind {kind}").into()),
        }
    })();
    match res {
        Ok(msg) => Json(json!({"ok": true, "note": msg})).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": e.to_string()}))).into_response(),
    }
}

// ---------------------------------------------------------------------------
// Static assets
// ---------------------------------------------------------------------------

/// Repo `assets/` dir: CWD first (dev / launcher-spawned), then next to the
/// exe, then the repo root above target/release — so a double-clicked exe
/// still finds its fonts and posters.
fn assets_root() -> PathBuf {
    let cwd = PathBuf::from("assets");
    if cwd.is_dir() {
        return cwd;
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let beside = dir.join("assets");
            if beside.is_dir() {
                return beside;
            }
            if let Some(root) = dir.parent().and_then(|p| p.parent()) {
                let repo = root.join("assets");
                if repo.is_dir() {
                    return repo;
                }
            }
        }
    }
    cwd
}

/// Resolve a request-supplied relative path under `root`, or refuse it.
/// `Path::join` *replaces* the base for absolute and Windows drive-prefixed
/// inputs (`C:/x`, `E:x`), so a `..` check alone still allows arbitrary reads.
fn safe_asset_path(root: &Path, rel: &str) -> Option<PathBuf> {
    let rel = rel.replace('\\', "/");
    if rel.contains("..") || rel.contains(':') || rel.starts_with('/') {
        return None;
    }
    let root = root.canonicalize().ok()?;
    let joined = root.join(&rel);
    match joined.canonicalize() {
        Ok(real) => real.starts_with(&root).then_some(real),
        // Nothing to read: the lexical guards above already keep it under root.
        Err(_) => Some(joined),
    }
}

async fn asset(
    axum::extract::Path(rel): axum::extract::Path<String>,
) -> Response {
    let Some(path) = safe_asset_path(&assets_root(), &rel) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    match std::fs::read(&path) {
        Ok(bytes) => {
            ([(axum::http::header::CONTENT_TYPE, mime_of(&path))], bytes).into_response()
        }
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

async fn index() -> Html<&'static str> {
    Html(include_str!("../index.html"))
}

async fn api_snapshot(State(cfg): State<Arc<Cfg>>) -> Json<Value> {
    match tokio::task::spawn_blocking(move || snapshot(&cfg)).await {
        Ok(v) => Json(v),
        Err(_) => Json(json!({"error": "snapshot task failed"})),
    }
}

async fn api_config(State(cfg): State<Arc<Cfg>>) -> Json<Value> {
    Json(config_view(&cfg))
}

async fn api_config_save(
    State(cfg): State<Arc<Cfg>>,
    Json(body): Json<Value>,
) -> Response {
    let mut cur = config_view(&cfg);
    if cur.get("_error").is_some() || !cur.is_object() {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error":"config unreadable"}))).into_response();
    }
    if let (Some(dst), Some(src)) = (cur.as_object_mut(), body.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    match serde_json::to_string_pretty(&cur) {
        Ok(s) => match std::fs::write(cfg.config_path(), s) {
            Ok(()) => Json(json!({"ok": true, "note": "restart ultimia to apply"})).into_response(),
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))).into_response(),
        },
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))).into_response(),
    }
}

async fn api_logs(State(cfg): State<Arc<Cfg>>) -> Json<Value> {
    Json(json!(log_tail(&cfg, 300)))
}

// ---------------------------------------------------------------------------
// User wallpapers (stored in run/wallpapers — outside the repo assets)
// ---------------------------------------------------------------------------

fn wallpaper_dir(cfg: &Cfg) -> PathBuf {
    cfg.run_dir.join("wallpapers")
}

fn is_img_name(n: &str) -> bool {
    matches!(
        n.rsplit('.').next().unwrap_or("").to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "webp" | "gif"
    )
}

fn mime_of(path: &std::path::Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "woff2" => "font/woff2",
        "webp" => "image/webp",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "css" => "text/css",
        "js" => "text/javascript",
        _ => "application/octet-stream",
    }
}

async fn api_wallpapers(State(cfg): State<Arc<Cfg>>) -> Json<Value> {
    let mut names: Vec<String> = std::fs::read_dir(wallpaper_dir(&cfg))
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| is_img_name(n))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    Json(json!(names))
}

async fn api_wallpaper_upload(
    State(cfg): State<Arc<Cfg>>,
    axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>,
    body: axum::body::Bytes,
) -> Response {
    if body.is_empty() || body.len() > 25 * 1024 * 1024 {
        return (StatusCode::BAD_REQUEST, Json(json!({"error":"empty or >25MB"}))).into_response();
    }
    let raw = q.get("name").cloned().unwrap_or_default();
    let ext = raw.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    if !["png", "jpg", "jpeg", "webp", "gif"].contains(&ext.as_str()) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error":"unsupported image type"}))).into_response();
    }
    let stem: String = raw
        .rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(&raw)
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let stem = if stem.trim_matches('_').is_empty() {
        format!("up-{}", std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0))
    } else { stem };
    let fname = format!("{stem}.{ext}");
    let dir = wallpaper_dir(&cfg);
    if let Err(e) = std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(dir.join(&fname), &body)) {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": e.to_string()}))).into_response();
    }
    Json(json!({"ok": true, "name": fname})).into_response()
}

async fn api_wallpaper_delete(
    State(cfg): State<Arc<Cfg>>,
    Json(body): Json<Value>,
) -> Response {
    // custom upload: {"name": "file.png"}  → run/wallpapers/
    if let Some(name) = body.get("name").and_then(|v| v.as_str()) {
        let safe = name.rsplit('/').next().unwrap_or("").replace('\\', "");
        if !is_img_name(&safe) {
            return (StatusCode::BAD_REQUEST, Json(json!({"error":"bad name"}))).into_response();
        }
        let Some(p) = safe_asset_path(&wallpaper_dir(&cfg), &safe) else {
            return (StatusCode::BAD_REQUEST, Json(json!({"error":"bad name"}))).into_response();
        };
        return match std::fs::remove_file(&p) {
            Ok(()) => Json(json!({"ok": true, "deleted": safe})).into_response(),
            Err(e) => (StatusCode::NOT_FOUND, Json(json!({"error": e.to_string()}))).into_response(),
        };
    }
    (StatusCode::BAD_REQUEST, Json(json!({"error":"name required"}))).into_response()
}

async fn userwall(
    State(cfg): State<Arc<Cfg>>,
    axum::extract::Path(rel): axum::extract::Path<String>,
) -> Response {
    if !is_img_name(&rel.replace('\\', "/")) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(path) = safe_asset_path(&wallpaper_dir(&cfg), &rel) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    match std::fs::read(&path) {
        Ok(bytes) => ([(axum::http::header::CONTENT_TYPE, mime_of(&path))], bytes).into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn api_status(State(cfg): State<Arc<Cfg>>) -> Json<Value> {
    match tokio::task::spawn_blocking(move || status(&cfg)).await {
        Ok(v) => Json(v),
        Err(_) => Json(json!({"ports": {"login": false, "game": false}, "managed": false})),
    }
}

fn events_stream(cfg: Arc<Cfg>) -> impl Stream<Item = Result<Event, std::convert::Infallible>> {
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    // Delay (not Burst): a slow tick must not queue a catch-up burst.
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let ticks = IntervalStream::new(interval);
    let last: Option<String> = None;
    stream::unfold((ticks, cfg, last), |(mut ticks, cfg, last)| async move {
        ticks.next().await?;
        // snapshot() reads SQLite and status() does blocking TCP probes; run them
        // on the blocking pool so they never stall the async runtime / SSE timer.
        let computed = tokio::task::spawn_blocking({
            let cfg = cfg.clone();
            move || (snapshot(&cfg), status(&cfg))
        })
        .await;
        let (snap, st) = match computed {
            Ok(v) => v,
            Err(_) => return Some((Ok(Event::default().comment("tick")), (ticks, cfg, last))),
        };
        let payload = serde_json::to_string(&json!({ "snapshot": snap, "status": st }))
            .unwrap_or_default();
        if Some(payload.clone()) == last {
            return Some((Ok(Event::default().comment("tick")), (ticks, cfg, last)));
        }
        let ev = Event::default().data(payload.clone());
        Some((Ok(ev), (ticks, cfg, Some(payload))))
    })
}

async fn sse(State(cfg): State<Arc<Cfg>>) -> Sse<impl Stream<Item = Result<Event, std::convert::Infallible>>> {
    Sse::new(events_stream(cfg)).keep_alive(KeepAlive::default())
}

// ---------------------------------------------------------------------------

/// ./run when it exists (dev CWD, launcher-spawned), else the sibling ultimia
/// checkout relative to the exe: <ws>/dashboard/target/release/*.exe
/// → <ws>/server/run. Keeps a double-clicked exe working with zero config.
fn default_run_dir() -> PathBuf {
    let cwd = PathBuf::from("run");
    if cwd.is_dir() {
        return cwd;
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(ws) = exe.parent()
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
        {
            let sibling = ws.join("server").join("run");
            if sibling.is_dir() {
                return sibling;
            }
        }
    }
    cwd
}

/// ultimia-server.exe in the run dir's repo (server/target/release), else beside the
/// run dir, else bare "ultimia-server.exe" (CWD / PATH).
fn default_ultimia_exe(run_dir: &Path) -> PathBuf {
    let cands = [
        run_dir.join("..").join("server").join("target").join("release").join("ultimia-server.exe"),
        run_dir.join("ultimia-server.exe"),
    ];
    cands.into_iter().find(|p| p.is_file()).unwrap_or_else(|| PathBuf::from("ultimia-server.exe"))
}

/// Resolve config from CLI args (win), then ULTIMIA_*/DASH_PORT env, then
/// sibling-folder defaults. Returns the shared config and the HTTP port.
pub fn parse_config() -> (Cfg, u16) {
    let env_path = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty()).map(PathBuf::from);
    let mut run_dir = env_path("ULTIMIA_RUN");
    let mut port: u16 = std::env::var("DASH_PORT").ok().and_then(|v| v.parse().ok()).unwrap_or(8377);
    let mut ultimia_exe = env_path("ULTIMIA_EXE");
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--run" => run_dir = Some(PathBuf::from(args.next().unwrap_or_default())),
            "--port" => port = args.next().and_then(|v| v.parse().ok()).unwrap_or(port),
            "--server" => ultimia_exe = Some(PathBuf::from(args.next().unwrap_or_default())),
            _ => {}
        }
    }
    let run_dir = run_dir.unwrap_or_else(default_run_dir);
    let ultimia_exe = ultimia_exe.unwrap_or_else(|| default_ultimia_exe(&run_dir));
    let item_names = Arc::new(load_item_names(&run_dir));
    (Cfg { run_dir, ultimia_exe, proc: Arc::new(Mutex::new(None)), item_names, online_since: Arc::new(Mutex::new(None)) }, port)
}

/// The full dashboard router: embedded UI, JSON APIs, SSE and static assets.
pub fn router(cfg: Cfg) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/api/snapshot", get(api_snapshot))
        .route("/api/config", get(api_config).post(api_config_save))
        .route("/api/logs", get(api_logs))
        .route("/api/wallpapers", get(api_wallpapers))
        .route("/api/wallpaper", post(api_wallpaper_upload))
        .route("/api/wallpaper/delete", post(api_wallpaper_delete))
        .route("/api/status", get(api_status))
        .route("/api/server/{action}", post(api_server))
        .route("/api/admin/{kind}/{id}", post(api_admin))
        .route("/events", get(sse))
        .route("/assets/{*path}", get(asset))
        .route("/userwall/{*path}", get(userwall))
        .with_state(Arc::new(cfg))
}

#[cfg(test)]
mod asset_path_tests {
    use super::safe_asset_path;
    use std::path::PathBuf;

    fn fixture(tag: &str) -> (PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("ultimia-asset-{}-{}", std::process::id(), tag));
        let root = base.join("assets");
        std::fs::create_dir_all(root.join("img")).unwrap();
        std::fs::write(root.join("img/a.png"), b"x").unwrap();
        std::fs::write(base.join("outside.png"), b"secret").unwrap();
        (root, base)
    }

    #[test]
    fn relative_paths_stay_under_root() {
        let (root, base) = fixture("ok");
        let canon = root.canonicalize().unwrap();
        for rel in ["img/a.png", "img\\a.png", "missing.png"] {
            let p = safe_asset_path(&root, rel).expect(rel);
            assert!(p.starts_with(&canon), "{rel} escaped");
        }
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn traversal_and_drive_prefixes_are_refused() {
        let (root, base) = fixture("bad");
        let outside = base.join("outside.png").to_string_lossy().replace('\\', "/");
        for rel in [
            "../outside.png".to_string(),
            "img/../../outside.png".to_string(),
            "..\\outside.png".to_string(),
            "/etc/passwd".to_string(),
            "//server/share/a.png".to_string(),
            "C:/Windows/win.ini".to_string(),
            "E:outside.png".to_string(),
            outside,
        ] {
            assert!(safe_asset_path(&root, &rel).is_none(), "{rel} accepted");
        }
        std::fs::remove_dir_all(&base).ok();
    }
}
