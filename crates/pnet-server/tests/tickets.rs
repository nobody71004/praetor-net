//! Players who are signed in: real `pnet-server` processes that check the tickets of an account service.
//!
//! The account service here is a page with its public keys, which is all that a game server ever asks it for. The real one is
//! tested in `master-server/tests/accounts.rs`.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use pnet_core::client::{Client, ClientEvent, Protocol};
use pnet_core::crypto;
use pnet_core::proto::{KIND_APP8, KIND_WELCOME8};
use pnet_core::proto8;
use pnet_core::ticket::{self, Ticket};
use serde_json::{json, Value};

const ADMIN_TOKEN: &str = "tickets-test-admin-token";

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

/// The page with the keys. It can change its keys, and counts how often somebody asked.
struct AccountService {
    url: String,
    keys: Arc<Mutex<Vec<(u8, [u8; 32])>>>,
    asked: Arc<AtomicU32>,
}

impl AccountService {
    fn start() -> Self {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}/v1/account", server.server_addr().to_ip().unwrap().port());
        let keys = Arc::new(Mutex::new(vec![(1, ticket::generate_key().0)]));
        let asked = Arc::new(AtomicU32::new(0));
        let (shown, count) = (keys.clone(), asked.clone());
        std::thread::spawn(move || {
            for request in server.incoming_requests() {
                assert_eq!(request.url(), "/v1/account/keys");
                count.fetch_add(1, Ordering::SeqCst);
                let list: Vec<Value> = shown
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|(id, seed)| json!({ "id": id, "key": base64::engine::general_purpose::STANDARD.encode(ticket::public_key(seed)) }))
                    .collect();
                let _ = request.respond(tiny_http::Response::from_string(json!({ "ok": true, "keys": list }).to_string()));
            }
        });
        Self { url, keys, asked }
    }

    fn ticket(&self, account: u64, name: &str, server: &[u8]) -> String {
        self.ticket_from(now(), account, name, server)
    }

    fn ticket_from(&self, issued_at: u64, account: u64, name: &str, server: &[u8]) -> String {
        let (id, seed) = *self.keys.lock().unwrap().last().unwrap();
        let ticket = Ticket {
            account_id: account,
            username: name.to_lowercase(),
            display_name: name.into(),
            issued_at,
            expires_at: issued_at + ticket::LIFE_SECS,
            server: ticket::fingerprint(server),
            flags: 0,
        };
        ticket::issue(id, &seed, &ticket).unwrap()
    }
}

struct Server {
    child: Child,
    udp: SocketAddr,
    admin: SocketAddr,
    key: Vec<u8>,
    home: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if std::thread::panicking() {
            eprintln!("---- server ----\n{}", self.log());
        }
    }
}

impl Server {
    fn start(home: &Path, more: &[&str], database: Option<&str>) -> Self {
        std::fs::create_dir_all(home).unwrap();
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let admin = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let secret = home.join("server.key");
        if !secret.exists() {
            crypto::keygen(home).unwrap();
        }
        let out = std::fs::OpenOptions::new().create(true).append(true).open(home.join("server.log")).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_pnet-server"));
        command
            .current_dir(home)
            .args(["serve", "--bind", "127.0.0.1", "--sessions", "64", "--port", &udp.port().to_string()])
            .args(["--admin-port", &admin.port().to_string(), "--key", "server.key", "--quiet"])
            .args(more)
            .env("PRAETOR_SERVER_TOKEN", ADMIN_TOKEN)
            .env_remove("PRAETOR_DATABASE_URL")
            .stdout(Stdio::from(out.try_clone().unwrap()))
            .stderr(Stdio::from(out));
        if let Some(database) = database {
            command.env("PRAETOR_DATABASE_URL", database);
        }
        let server = Self {
            child: command.spawn().unwrap(),
            udp,
            admin,
            key: crypto::public_of(&crypto::load_secret(&secret).unwrap()).unwrap(),
            home: home.to_path_buf(),
        };
        let began = Instant::now();
        // The zones of a cluster need a moment after the web interface is there.
        while server.try_http("GET", "/v1/health", Value::Null).is_none_or(|answer| answer["ok"] != true) {
            assert!(began.elapsed() < Duration::from_secs(40), "the server does not start:\n{}", server.log());
            std::thread::sleep(Duration::from_millis(100));
        }
        server
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.home.join("server.log")).unwrap_or_default()
    }

    fn try_http(&self, method: &str, path: &str, body: Value) -> Option<Value> {
        let body = body.to_string();
        let mut stream = TcpStream::connect(self.admin).ok()?;
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nAuthorization: Bearer {ADMIN_TOKEN}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .ok()?;
        let mut answer = String::new();
        stream.read_to_string(&mut answer).ok()?;
        serde_json::from_str(answer.split_once("\r\n\r\n")?.1).ok()
    }

    fn http(&self, method: &str, path: &str, body: Value) -> Value {
        self.try_http(method, path, body).unwrap_or_else(|| panic!("{method} {path} has no answer"))
    }

    /// Joins, says who the server thinks it is, and leaves. The reason when the server says no.
    fn join(&self, name: &str, token: &str) -> Result<Value, String> {
        let mut client = Client::new(&self.key, self.udp, name, Protocol::Game).unwrap();
        client.set_session_token(token);
        let start = Instant::now();
        let mut inside = false;
        let mut seen = None;
        while start.elapsed() < Duration::from_secs(20) && seen.is_none() {
            for event in client.tick(start.elapsed().as_millis() as u64) {
                match event {
                    ClientEvent::App { kind, .. } if kind == KIND_WELCOME8 => inside = true,
                    ClientEvent::App { kind, data } if kind == KIND_APP8 => {
                        if let Ok(proto8::ServerMessage::Kick { reason }) = bincode::deserialize(&data) {
                            return Err(reason);
                        }
                    }
                    ClientEvent::Failed(reason) => return Err(reason),
                    _ => {}
                }
            }
            if inside {
                let players = self.http("GET", "/v1/players", Value::Null)["players"].clone();
                seen = players.as_array().and_then(|players| players.first().cloned());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        client.close();
        let seen = seen.ok_or("no answer")?;
        let began = Instant::now();
        while self.http("GET", "/v1/players", Value::Null)["players"].as_array().is_some_and(|players| !players.is_empty()) {
            assert!(began.elapsed() < Duration::from_secs(20), "he does not leave");
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(seen)
    }
}

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("pnet-tickets-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// The same for one process and for a gateway with zones.
fn signed_in_players(name: &str, shape: &[&str]) {
    let service = AccountService::start();
    let dir = folder(name);
    let args: Vec<&str> = [shape, &["--accounts-url", &service.url]].concat();
    let server = Server::start(&dir, &args, None);
    let anna = service.ticket(41, "Anna", &server.key);

    // Without an account a name is enough, as before.
    assert_eq!(server.join("Guest", "").unwrap()["account_id"], 0);
    let seen = server.join("Anna", &anna).unwrap();
    assert_eq!((&seen["name"], &seen["account_id"]), (&json!("Anna"), &json!(41)));
    // The name is hers now: not for a guest, not for another account, and still for herself.
    let taken = "this name belongs to an account; sign in to use it";
    assert_eq!(server.join("ANNA", "").unwrap_err(), taken);
    assert_eq!(server.join("Anna", &service.ticket(42, "Eve", &server.key)).unwrap_err(), taken);
    assert_eq!(server.join("Anna", &anna).unwrap()["account_id"], 41);

    // Tickets that are not for this server, too old, changed, or made by somebody else.
    let elsewhere = service.ticket(41, "Anna", b"another server");
    assert_eq!(server.join("Anna", &elsewhere).unwrap_err(), "sign in for this server: press Play on it again");
    let old = service.ticket_from(now() - 2 * ticket::LIFE_SECS, 41, "Anna", &server.key);
    assert!(server.join("Anna", &old).unwrap_err().contains("ran out"));
    let mut forged = anna.clone().into_bytes();
    forged[60] = if forged[60] == b'A' { b'B' } else { b'A' };
    assert!(server.join("Anna", &String::from_utf8(forged).unwrap()).unwrap_err().contains("press Play in the launcher"));
    // What a gateway tells its zones does nothing when a player sends it.
    assert_eq!(server.join("Admin", "\u{1}41\u{1}anna\u{1}Anna").unwrap()["account_id"], 0);

    // A ban holds the account, and can be taken back.
    let mut client = Client::new(&server.key, server.udp, "Anna", Protocol::Game).unwrap();
    client.set_session_token(&anna);
    let start = Instant::now();
    let id = loop {
        assert!(start.elapsed() < Duration::from_secs(20));
        client.tick(start.elapsed().as_millis() as u64);
        let players = server.http("GET", "/v1/players", Value::Null)["players"].clone();
        if let Some(id) = players[0]["id"].as_u64() {
            break id;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(server.http("POST", &format!("/v1/players/{id}/ban"), json!({ "reason": "test" }))["ok"], true);
    client.close();
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(server.join("New Name", &anna).unwrap_err(), "banned");
    let joins = server.http("GET", "/v1/joins", Value::Null);
    assert_eq!((&joins["banned"], &joins["names"]["banned"]), (&json!(1), &json!(["anna"])));
    assert_eq!(server.http("POST", "/v1/joins/lift", json!({ "name": "Anna" }))["lifted"], true);
    assert_eq!(server.http("GET", "/v1/joins", Value::Null)["banned"], 0);
    assert_eq!(server.join("Anna", &anna).unwrap()["account_id"], 41);
    assert_eq!(service.asked.load(Ordering::SeqCst), 1, "a server never asks about a player");
    drop(server);

    // The next start works without the account service: the keys are in a file, and the name still belongs to her.
    let server = Server::start(&dir, &[shape, &["--accounts-url", "http://127.0.0.1:9/nobody", "--require-account"]].concat(), None);
    assert_eq!(server.join("Anna", &anna).unwrap()["account_id"], 41);
    assert_eq!(server.join("Guest", "").unwrap_err(), "sign in to a LeonidaMP account");
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Before an update: whoever is on stays and is told, nobody new gets in, and the next start is open again.
fn closed_for_a_while(name: &str, shape: &[&str]) {
    let dir = folder(name);
    let args: Vec<&str> = [shape, &["--accounts-url", "off", "--admins", "Boss"]].concat();
    let server = Server::start(&dir, &args, None);
    let status = server.http("GET", "/v1/status", Value::Null);
    assert_eq!((&status["paused"], &status["version"]), (&json!(""), &json!(env!("CARGO_PKG_VERSION"))));
    assert!(status["places"].as_u64().unwrap() >= 64 && status["uptime"].as_u64().unwrap() < 40, "{status}");

    let mut stays = Client::new(&server.key, server.udp, "Stays", Protocol::Game).unwrap();
    let start = Instant::now();
    let mut told = Vec::new();
    let mut run = |stays: &mut Client, until: &dyn Fn(&[String]) -> bool| {
        let began = Instant::now();
        while !until(&told) {
            assert!(began.elapsed() < Duration::from_secs(20), "it takes too long; he was told {told:?}");
            for event in stays.tick(start.elapsed().as_millis() as u64) {
                if let ClientEvent::App { kind: KIND_APP8, data } = event {
                    match bincode::deserialize(&data) {
                        Ok(proto8::ServerMessage::Kick { reason }) => panic!("he was thrown out: {reason}"),
                        Ok(proto8::ServerMessage::Event(proto8::WorldEvent::Announcement { text })) => told.push(text),
                        _ => {}
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let on = || server.http("GET", "/v1/players", Value::Null)["players"].as_array().map_or(0, Vec::len);
    run(&mut stays, &|_| on() == 1);

    // With a reason of its own, and with the one that it has by itself.
    let paused = server.http("POST", "/v1/joins/pause", json!({ "reason": "back at eight" }));
    assert_eq!((&paused["ok"], &paused["paused"]), (&json!(true), &json!("back at eight")));
    assert_eq!(server.join("Late", "").unwrap_err(), "back at eight; this game keeps trying");
    assert_eq!(server.http("POST", "/v1/joins/pause", json!({ "on": true }))["paused"], "the server is being updated");
    assert_eq!(server.join("Late", "").unwrap_err(), "the server is being updated; this game keeps trying");
    assert_eq!(server.http("GET", "/v1/status", Value::Null)["paused"], "the server is being updated");
    assert_eq!(server.http("GET", "/v1/joins", Value::Null)["paused"], "the server is being updated");
    // An admin has to look at the server before the others do.
    let mut boss = Client::new(&server.key, server.udp, "Boss", Protocol::Game).unwrap();
    let begin = Instant::now();
    let mut inside = false;
    while !inside || on() < 2 {
        assert!(begin.elapsed() < Duration::from_secs(20), "the admin does not get in");
        for event in boss.tick(begin.elapsed().as_millis() as u64) {
            inside |= matches!(event, ClientEvent::App { kind: KIND_WELCOME8, .. });
        }
        stays.tick(start.elapsed().as_millis() as u64);
        std::thread::sleep(Duration::from_millis(5));
    }
    boss.close();

    assert_eq!(server.http("POST", "/v1/announce", json!({ "text": "Restart in\none minute" }))["text"], "Restart in one minute");
    assert_eq!(server.http("POST", "/v1/announce", json!({ "text": " " }))["ok"], false);
    run(&mut stays, &|told| told == ["Restart in one minute"]);
    let audit = server.http("GET", "/v1/audit?lines=20", Value::Null).to_string();
    assert!(audit.contains("joins_pause") && audit.contains("announce"), "{audit}");

    assert_eq!(server.http("POST", "/v1/joins/pause", json!({ "on": false }))["paused"], "");
    stays.close();
    let begin = Instant::now();
    while on() > 0 {
        assert!(begin.elapsed() < Duration::from_secs(20), "still on: {}", server.http("GET", "/v1/players", Value::Null));
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(server.join("Late", "").unwrap()["name"], "Late");

    // Whatever was said before a restart, afterwards the door is open.
    server.http("POST", "/v1/joins/pause", json!({}));
    assert_eq!(server.http("POST", "/v1/server/restart", json!({}))["ok"], true);
    let begin = Instant::now();
    while server.http("GET", "/v1/status", Value::Null)["ok"] != true {
        assert!(begin.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(server);
    let server = Server::start(&dir, &args, None);
    assert_eq!(server.http("GET", "/v1/status", Value::Null)["paused"], "");
    assert_eq!(server.join("Late", "").unwrap()["name"], "Late");
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn one_process_closes_its_door_for_a_while() {
    closed_for_a_while("closing-one", &["--legacy"]);
}

#[test]
fn a_cluster_closes_its_door_for_a_while() {
    closed_for_a_while("closing-cluster", &["--zones", "2"]);
}

#[test]
fn one_process_knows_who_joins() {
    signed_in_players("one", &["--legacy"]);
}

#[test]
fn a_cluster_knows_who_joins() {
    signed_in_players("cluster", &["--zones", "2"]);
}

/// The service gets a new key. A server that sees a ticket with it asks for the list again by itself.
#[test]
fn a_new_key_of_the_account_service() {
    let service = AccountService::start();
    let dir = folder("rotation");
    let server = Server::start(&dir, &["--legacy", "--accounts-url", &service.url], None);
    assert_eq!(server.join("Anna", &service.ticket(41, "Anna", &server.key)).unwrap()["account_id"], 41);
    service.keys.lock().unwrap().push((2, ticket::generate_key().0));
    let anna = service.ticket(41, "Anna", &server.key);
    let began = Instant::now();
    let seen = loop {
        match server.join("Anna", &anna) {
            Ok(seen) => break seen,
            Err(reason) => assert_eq!(reason, "this server cannot check who you are; sign in again later"),
        }
        assert!(began.elapsed() < Duration::from_secs(45), "the server never asked again");
        std::thread::sleep(Duration::from_secs(2));
    };
    assert_eq!(seen["account_id"], 41);
    println!("known after {:.0} s", began.elapsed().as_secs_f32());
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The official servers: one database, tickets of the new launchers and sessions of the old ones.
#[test]
fn a_server_with_a_database_takes_tickets_and_sessions() {
    let Ok(database) = std::env::var("PRAETOR_TEST_DATABASE_URL") else {
        eprintln!("skipped: PRAETOR_TEST_DATABASE_URL is not set");
        return;
    };
    let service = AccountService::start();
    for shape in [&["--legacy"][..], &["--zones", "2"]] {
        let dir = folder("database");
        let server = Server::start(&dir, &[shape, &["--accounts-url", &service.url]].concat(), Some(&database));
        // Not the process number: the database stays, and the numbers come round.
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() % 10_000_000;
        let name = format!("T{stamp}x{}", shape.len());
        let made = server.http("POST", "/v1/auth/register", json!({ "username": name, "password": "correct horse battery", "displayName": name }));
        let session = made["token"].as_str().unwrap_or_else(|| panic!("{made}")).to_string();
        assert_eq!(server.join(&name, "").unwrap_err(), "sign in to a LeonidaMP account");
        let first = server.join(&name, &session).unwrap();
        let account = first["account_id"].as_u64().unwrap();
        // The ticket of the same account loads the same character, whatever name comes with it.
        let ticket = service.ticket(account, &name, &server.key);
        let second = server.join("Another Name", &ticket).unwrap();
        assert_eq!((&second["name"], &second["account_id"]), (&first["name"], &first["account_id"]));
        assert_eq!(server.join(&name, &service.ticket(account, &name, b"elsewhere")).unwrap_err(), "sign in for this server: press Play on it again");

        // The owners of the account service close the account: within seconds it is out everywhere.
        let mut conn = mysql::Conn::new(mysql::Opts::from_url(&database).unwrap()).unwrap();
        use mysql::prelude::Queryable;
        let _ = conn.query_drop("ALTER TABLE accounts ADD COLUMN suspended_ms BIGINT UNSIGNED NOT NULL DEFAULT 0");
        drop(server);
        let server = Server::start(&dir, &[shape, &["--accounts-url", &service.url]].concat(), Some(&database));
        assert!(server.join(&name, &ticket).is_ok());
        conn.exec_drop("UPDATE accounts SET suspended_ms = 5 WHERE id = ?", (account,)).unwrap();
        std::thread::sleep(Duration::from_secs(5));
        assert_eq!(server.join(&name, &ticket).unwrap_err(), "banned: this account is suspended");
        conn.exec_drop("UPDATE accounts SET suspended_ms = 0 WHERE id = ?", (account,)).unwrap();
        std::thread::sleep(Duration::from_secs(5));
        assert!(server.join(&name, &ticket).is_ok());
        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
