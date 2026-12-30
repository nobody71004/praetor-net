//! Two real `pnet-server` processes on one account database, like the official
//! server and Shard 2. One account signs up through the first server, plays
//! there, earns money, and moves to the second one.
//!
//! Skipped unless a test database is set:
//! `PRAETOR_TEST_DATABASE_URL=mysql://user:pass@127.0.0.1:3306/praetor_test`.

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

const ADMIN_TOKEN: &str = "two-servers-test-admin-token";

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
    fn start(dir: &Path, name: &'static str, database: &str) -> Self {
        let udp = UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let admin = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let home = dir.join(name);
        std::fs::create_dir_all(&home).unwrap();
        let (public, secret) = crypto::keygen(&home).unwrap();
        let log = home.join("server.log");
        let out = std::fs::File::create(&log).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_pnet-server"))
            .current_dir(&home)
            .args(["serve", "--bind", "127.0.0.1", "--port"])
            .arg(udp.port().to_string())
            .args(["--admin-port", &admin.port().to_string(), "--name", name])
            .arg("--key")
            .arg(&secret)
            .args(["--progression", "progression.json", "--quiet"])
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

    fn balance(&self) -> i64 {
        let players = self.http("GET", "/v1/players", Value::Null);
        players["players"][0]["balance"]
            .as_i64()
            .unwrap_or_else(|| panic!("no player on {}: {players}", self.name))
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
fn an_account_moves_between_two_servers_with_its_money() {
    let Ok(database) = std::env::var("PRAETOR_TEST_DATABASE_URL") else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("pnet-two-servers-{}", std::process::id()));
    let one = Shard::start(&dir, "One", &database);
    let two = Shard::start(&dir, "Two", &database);

    // The sign-up goes to the first server only, after both have started.
    // Not the process number: the database stays, and the numbers come round.
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() % 10_000_000;
    let login = format!("two{stamp}");
    let player = format!("Two{stamp}");
    let answer = one.http(
        "POST",
        "/v1/auth/register",
        json!({"username": login, "password": "correct horse battery", "displayName": player}),
    );
    let token = answer["token"]
        .as_str()
        .unwrap_or_else(|| panic!("no token: {answer}"))
        .to_string();

    // No account, no game: on both servers, without any join token.
    for shard in [&one, &two] {
        assert_eq!(
            shard.join("Nobody", "").err().as_deref(),
            Some("sign in to a LeonidaMP account")
        );
        assert!(shard.join("Nobody", &"ab".repeat(32)).is_err());
    }

    let on_one = one.join(&player, &token).expect("join the first server");
    let pay = |shard: &Shard, amount: i64| {
        let id = shard.http("GET", "/v1/players", Value::Null)["players"][0]["id"].clone();
        let answer = shard.http(
            "POST",
            "/v1/economy/grant",
            json!({"playerId": id, "amount": amount}),
        );
        assert_eq!(answer["ok"], json!(true), "{answer}");
    };
    pay(&one, 750);
    assert_eq!(one.balance(), 750);

    // Both at once, before either server has heard of the other: the second
    // one sends him away, and the money on the first one stays.
    let start = Instant::now();
    if let Ok(twice) = two.join(&player, &token) {
        let reason = wait("the second one to go", Duration::from_secs(6), || {
            twice.kicked.lock().unwrap().clone()
        });
        println!(
            "sent away after {:.1} s: {reason}",
            start.elapsed().as_secs_f32()
        );
        assert_eq!(reason, "this account plays on another server");
        twice.leave();
        std::thread::sleep(Duration::from_secs(5));
        assert_eq!(one.balance(), 750);
    }

    // The second server hears that he plays on the first.
    // It waits a while for him to leave, then says why he cannot come in.
    let start = Instant::now();
    assert_eq!(
        two.join(&player, &token).err().as_deref(),
        Some("still on another server; leave there, then join again")
    );
    println!("kept out after {:.1} s", start.elapsed().as_secs_f32());
    assert_eq!(one.balance(), 750, "still playing on the first server");

    // He leaves and joins: one try gets him in, with the money he earned there.
    on_one.leave();
    let start = Instant::now();
    let on_two = two
        .join(&player, &token)
        .expect("move to the second server");
    println!("moved after {:.1} s", start.elapsed().as_secs_f32());
    assert_eq!(two.balance(), 750);
    pay(&two, -250);
    assert_eq!(two.balance(), 500);
    on_two.leave();

    // And straight back, before the first server has heard of that visit. It
    // had 750 in memory from before.
    let start = Instant::now();
    let on_one = one.join(&player, &token).expect("back to the first server");
    println!("back after {:.1} s", start.elapsed().as_secs_f32());
    wait("the money he has left", Duration::from_secs(4), || {
        (one.balance() == 500).then_some(())
    });
    println!("right after {:.1} s", start.elapsed().as_secs_f32());
    pay(&one, 100);
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(one.balance(), 600);
    on_one.leave();

    // The token is replaced through the first server: the old one ends on both.
    let fresh = one.http_as(&token, "POST", "/v1/auth/refresh", json!({}));
    assert!(fresh["token"].is_string(), "{fresh}");
    std::thread::sleep(Duration::from_secs(3));
    let start = Instant::now();
    assert_eq!(
        two.join(&player, &token).err().as_deref(),
        Some("The session is missing, expired or revoked.")
    );
    println!(
        "old token refused after {:.1} s",
        start.elapsed().as_secs_f32()
    );

    // A sign-in through the first server counts on the second one at once.
    let newest = one.http(
        "POST",
        "/v1/auth/login",
        json!({"username": login, "password": "correct horse battery"}),
    );
    let newest = newest["token"].as_str().expect("a token");
    let start = Instant::now();
    let on_two = two.join(&player, newest).expect("join after a sign-in");
    println!(
        "fresh sign-in joined after {:.1} s",
        start.elapsed().as_secs_f32()
    );
    assert_eq!(two.balance(), 600);
    on_two.leave();
    let _ = std::fs::remove_dir_all(&dir);
}
