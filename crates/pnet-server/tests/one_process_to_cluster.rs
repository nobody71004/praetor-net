//! A server that ran as one process (`serve --legacy`, at most 8,192 players)
//! goes on as a cluster with 60,000 places, in the same folder and on the same
//! account database: accounts, sign-ins, money, admins and bans stay.
//!
//! Skipped unless a test database is set:
//! `PRAETOR_TEST_DATABASE_URL=mysql://user:pass@127.0.0.1:3306/leonidamp_test`.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use pnet_core::client::{Client, ClientEvent, Protocol};
use pnet_core::crypto;
use pnet_core::proto::{KIND_APP8, KIND_WELCOME8};
use pnet_core::proto8;
use serde_json::{json, Value};

const ADMIN_TOKEN: &str = "one-process-to-cluster-admin-token";

struct Shard {
    child: Child,
    admin: SocketAddr,
    udp: SocketAddr,
    public_key: Vec<u8>,
    log: PathBuf,
    name: &'static str,
}

impl Drop for Shard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if std::thread::panicking() {
            eprintln!(
                "---- {} ----\n{}",
                self.name,
                std::fs::read_to_string(&self.log).unwrap_or_default()
            );
        }
    }
}

impl Shard {
    /// As `systemctl stop` does it. True when it ended by itself.
    fn stop(mut self) -> bool {
        let pid = self.child.id().to_string();
        assert!(Command::new("kill").args(["-TERM", &pid]).status().unwrap().success());
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(20) {
            if self.child.try_wait().unwrap().is_some() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    fn start(home: &Path, name: &'static str, database: &str, mode: &[&str]) -> Self {
        let udp = UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let admin = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        std::fs::create_dir_all(home).unwrap();
        let (public, secret) = (home.join("server.pub"), home.join("server.key"));
        if !secret.exists() {
            crypto::keygen(home).unwrap();
        }
        let log = home.join(format!("{name}.log"));
        let out = std::fs::File::create(&log).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_pnet-server"))
            .current_dir(home)
            .args(["serve", "--bind", "127.0.0.1"])
            .args(mode)
            .args(["--port"])
            .arg(udp.port().to_string())
            .args(["--admin-port", &admin.port().to_string(), "--name", name])
            .arg("--key")
            .arg(&secret)
            .args(["--progression", "progression.json", "--moderation", "moderation.json"])
            .args(["--appearance-store", "appearances.json", "--audit-log", "audit.log", "--quiet"])
            .env("PRAETOR_DATABASE_URL", database)
            .env("PRAETOR_SERVER_TOKEN", ADMIN_TOKEN)
            .stdout(Stdio::from(out.try_clone().unwrap()))
            .stderr(Stdio::from(out))
            .spawn()
            .unwrap();
        let shard = Self {
            child,
            admin,
            udp,
            public_key: crypto::load_public(&public).unwrap(),
            log,
            name,
        };
        wait("the admin API", Duration::from_secs(20), || {
            TcpStream::connect_timeout(&admin, Duration::from_millis(100))
                .ok()
                .map(|_| ())
        });
        shard
    }

    fn http(&self, method: &str, path: &str, body: Value) -> Value {
        self.http_as(ADMIN_TOKEN, method, path, body)
    }

    fn http_as(&self, bearer: &str, method: &str, path: &str, body: Value) -> Value {
        let body = body.to_string();
        let mut stream = TcpStream::connect(self.admin).unwrap();
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nAuthorization: Bearer {bearer}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        let text = answer.split_once("\r\n\r\n").expect("http answer").1;
        serde_json::from_str(text).unwrap_or_else(|_| panic!("{method} {path}: {answer}"))
    }

    /// One attempt to join. The server's reason when it says no.
    fn join(&self, name: &str, token: &str) -> Result<Playing, String> {
        let mut client = Client::new(&self.public_key, self.udp, name, Protocol::Game).unwrap();
        client.set_session_token(token);
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(13) {
            for event in client.tick(start.elapsed().as_millis() as u64) {
                if let Some(reason) = kick(&event) {
                    return Err(reason);
                }
                match event {
                    ClientEvent::App { kind, .. } if kind == KIND_WELCOME8 => {
                        return Ok(Playing::new(client, start));
                    }
                    ClientEvent::Failed(reason) => return Err(reason),
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        Err("no answer".into())
    }
}

fn kick(event: &ClientEvent) -> Option<String> {
    match event {
        ClientEvent::App { kind, data } if *kind == KIND_APP8 => {
            match bincode::deserialize::<proto8::ServerMessage>(data) {
                Ok(proto8::ServerMessage::Kick { reason }) => Some(reason),
                _ => None,
            }
        }
        _ => None,
    }
}

/// A client in the world. It keeps its connection alive until `leave`.
struct Playing {
    stop: Arc<AtomicBool>,
    /// Why the server sent the player away.
    kicked: Arc<Mutex<Option<String>>>,
    thread: Option<JoinHandle<()>>,
}

impl Playing {
    fn new(mut client: Client, start: Instant) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let kicked = Arc::new(Mutex::new(None));
        let reason = kicked.clone();
        let thread = std::thread::spawn(move || {
            while !flag.load(Ordering::SeqCst) {
                for event in client.tick(start.elapsed().as_millis() as u64) {
                    if let Some(text) = kick(&event) {
                        *reason.lock().unwrap() = Some(text);
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            client.close();
        });
        Self {
            stop,
            kicked,
            thread: Some(thread),
        }
    }

    fn leave(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.thread.take().unwrap().join().unwrap();
    }
}

fn wait<T>(what: &str, limit: Duration, mut ready: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(value) = ready() {
            return value;
        }
        assert!(start.elapsed() < limit, "waited {limit:?} for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
#[cfg(unix)]
fn one_process_becomes_a_cluster_with_60000_places() {
    let Ok(database) = std::env::var("PRAETOR_TEST_DATABASE_URL") else {
        return;
    };
    let home = std::env::temp_dir().join(format!("pnet-to-cluster-{}", std::process::id()));
    // Not the process number: the database stays, and the numbers come round.
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() % 10_000_000;
    let account = |shard: &Shard, name: &str| {
        let answer = shard.http(
            "POST",
            "/v1/auth/register",
            json!({"username": format!("{name}{stamp}").to_lowercase(), "password": "correct horse battery",
                   "displayName": format!("{name}{stamp}")}),
        );
        let token = answer["token"].as_str().unwrap_or_else(|| panic!("no token: {answer}"));
        (format!("{name}{stamp}"), token.to_string())
    };
    let me = |shard: &Shard, name: &str| {
        let players = shard.http("GET", "/v1/players", Value::Null);
        players["players"]
            .as_array()
            .and_then(|all| all.iter().find(|p| p["name"] == json!(name)).cloned())
            .unwrap_or_else(|| panic!("{name} is not on {}: {players}", shard.name))
    };

    let old = Shard::start(&home, "one-process", &database, &["--legacy", "--sessions", "8000"]);
    let (anna, anna_token) = account(&old, "Anna");
    let (bert, bert_token) = account(&old, "Bert");
    let playing = old.join(&anna, &anna_token).expect("Anna joins");
    let trouble = old.join(&bert, &bert_token).expect("Bert joins");
    let grant = |shard: &Shard, name: &str, amount: i64| {
        let answer = shard.http(
            "POST",
            "/v1/economy/grant",
            json!({"playerId": me(shard, name)["id"], "amount": amount}),
        );
        assert_eq!(answer["ok"], json!(true), "{answer}");
    };
    grant(&old, &anna, 1_250);
    let answer = old.http(
        "POST",
        "/v1/admins/save",
        json!({"username": anna.to_lowercase(), "role": "admin", "note": "kept over the move"}),
    );
    assert_eq!(answer["ok"], json!(true), "{answer}");
    let id = me(&old, &bert)["id"].clone();
    let answer = old.http("POST", &format!("/v1/players/{id}/ban"), json!({"reason": "test"}));
    assert_eq!(answer["ok"], json!(true), "{answer}");
    let told = wait("Bert to hear of his ban", Duration::from_secs(5), || trouble.kicked.lock().unwrap().clone());
    assert!(told.to_lowercase().contains("ban"), "{told}");
    trouble.leave();
    assert!(old.join(&bert, &bert_token).is_err(), "Bert is banned");
    // The server stops while Anna plays: her money is written on the way out.
    grant(&old, &anna, 250);
    assert!(old.stop(), "the old server did not stop by itself");
    playing.leave();

    let new = Shard::start(&home, "cluster", &database, &["--players", "60000", "--zones", "4"]);
    let status = wait("the cluster to run", Duration::from_secs(20), || {
        let status = new.http("GET", "/v1/status", Value::Null);
        (status["state"] == json!("running")).then_some(status)
    });
    println!("status: {status}");
    let playing = wait("Anna to be back", Duration::from_secs(20), || new.join(&anna, &anna_token).ok());
    assert_eq!(me(&new, &anna)["balance"], json!(1_500), "{}", me(&new, &anna));
    assert!(new.join(&bert, &bert_token).is_err(), "Bert is still banned");
    let admins = new.http("GET", "/v1/admins", Value::Null);
    assert!(admins.to_string().contains("kept over the move"), "{admins}");
    let (carl, carl_token) = account(&new, "Carl");
    let guest = new.join(&carl, &carl_token).expect("a new account joins the cluster");
    grant(&new, &carl, 40);
    guest.leave();
    grant(&new, &anna, -500);
    assert!(new.stop(), "the cluster did not stop by itself");
    playing.leave();

    // And the way back, should the cluster have to go.
    let old = Shard::start(&home, "one-process-again", &database, &["--legacy", "--sessions", "8000"]);
    let playing = wait("Anna on the old mode", Duration::from_secs(20), || old.join(&anna, &anna_token).ok());
    assert_eq!(me(&old, &anna)["balance"], json!(1_000));
    let guest = old.join(&carl, &carl_token).expect("Carl on the old mode");
    assert_eq!(me(&old, &carl)["balance"], json!(40));
    guest.leave();
    playing.leave();
    let _ = std::fs::remove_dir_all(&home);
}
