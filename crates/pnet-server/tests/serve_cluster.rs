//! `pnet-server serve` as people run it: one command, and a gateway with its
//! zones behind it. Everything a single server could do must work across them.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use pnet_core::client::{Client, ClientEvent, Protocol};
use pnet_core::crypto;
use pnet_core::proto::{KIND_APP8, KIND_PLAYER8};
use serde_json::{json, Value};

#[allow(dead_code)]
#[path = "../src/legacy/protocol.rs"]
mod proto8;

use proto8::{ClientEvent as Said, ClientMessage, PlayerInput, ServerMessage, Vec3, WorldEvent};

const TOKEN: &str = "serve-cluster-test";
/// The cut of a cluster with two zones is at y = 45.6 here: 14 km is longer
/// than 12.
const SOUTH: Vec3 = Vec3 { x: 0.0, y: 43.0, z: 5.0 };
const NORTH: Vec3 = Vec3 { x: 0.0, y: 49.0, z: 5.0 };

struct Serve {
    child: Child,
    admin: SocketAddr,
    udp: SocketAddr,
    public: Vec<u8>,
    log: PathBuf,
}

impl Drop for Serve {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if std::thread::panicking() {
            eprintln!("{}", std::fs::read_to_string(&self.log).unwrap_or_default());
        }
    }
}

fn serve(home: &Path) -> Serve {
    serve_as(home, &["--zones", "2", "--fronts", if cfg!(target_os = "linux") { "3" } else { "1" }], Stdio::null())
}

fn serve_as(home: &Path, kind: &[&str], input: Stdio) -> Serve {
    let free = || TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let (admin, udp) = (free(), UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap());
    let (public, secret) = crypto::keygen(home).unwrap();
    let log = home.join("server.log");
    let out = std::fs::File::create(&log).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_pnet-server"))
        .current_dir(home)
        .arg("serve")
        .args(kind)
        .args(["--name", "Whole", "--admins", "Boss", "--port"])
        .arg(udp.port().to_string())
        .args(["--admin-port", &admin.port().to_string(), "--key"])
        .arg(&secret)
        .env("PRAETOR_SERVER_TOKEN", TOKEN)
        .env_remove("PRAETOR_DATABASE_URL")
        .stdin(input)
        .stdout(Stdio::from(out.try_clone().unwrap()))
        .stderr(Stdio::from(out))
        .spawn()
        .unwrap();
    let server = Serve {
        child,
        admin,
        udp,
        public: crypto::load_public(&public).unwrap(),
        log,
    };
    wait("the server", Duration::from_secs(30), || {
        TcpStream::connect_timeout(&admin, Duration::from_millis(100)).ok()?;
        (server.http("GET", "/v1/health", Value::Null)["ok"] == json!(true)).then_some(())
    });
    server
}

impl Serve {
    fn http(&self, method: &str, path: &str, body: Value) -> Value {
        let body = body.to_string();
        let mut stream = TcpStream::connect(self.admin).unwrap();
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nAuthorization: Bearer {TOKEN}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        let text = answer.split_once("\r\n\r\n").expect("http answer").1;
        serde_json::from_str(text).unwrap_or_else(|_| panic!("{method} {path}: {answer}"))
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
}

fn wait<T>(what: &str, limit: Duration, mut ready: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(value) = ready() {
            return value;
        }
        assert!(start.elapsed() < limit, "waited {limit:?} for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

struct Bot {
    client: Client,
    start: Instant,
    at: Vec3,
    seq: u32,
    heard: Vec<ServerMessage>,
    failed: Option<String>,
}

impl Bot {
    fn join(server: &Serve, name: &str, at: Vec3) -> Result<Self, String> {
        let client = Client::new(&server.public, server.udp, name, Protocol::Game).unwrap();
        let mut bot = Self {
            client,
            start: Instant::now(),
            at,
            seq: 0,
            heard: Vec::new(),
            failed: None,
        };
        while bot.start.elapsed() < Duration::from_secs(12) {
            for event in bot.client.tick(bot.start.elapsed().as_millis() as u64) {
                match event {
                    ClientEvent::Welcome8 { .. } => return Ok(bot),
                    ClientEvent::Failed(reason) => return Err(reason),
                    ClientEvent::App { kind, data } if kind == KIND_APP8 => {
                        if let Ok(ServerMessage::Kick { reason }) = bincode::deserialize(&data) {
                            return Err(reason);
                        }
                    }
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        Err("no answer".into())
    }

    fn id(&self) -> u64 {
        self.client.player_id
    }

    fn say(&mut self, message: ClientMessage) {
        self.client.send_raw_reliable(KIND_APP8, &bincode::serialize(&message).unwrap());
    }

    fn step(&mut self) {
        self.seq += 1;
        let input = ClientMessage::Player(PlayerInput {
            seq: self.seq,
            position: self.at,
            velocity: Vec3::default(),
            yaw: 0.0,
            pitch: 0.0,
            health: 100.0,
            armor: 0.0,
            weapon: 0,
            flags: 1,
            vehicle_id: 0,
            seat: 0,
            character_hash: 1,
            model: 9,
        });
        self.client.send_raw_data(KIND_PLAYER8, &bincode::serialize(&input).unwrap());
        for event in self.client.tick(self.start.elapsed().as_millis() as u64) {
            match event {
                // An empty frame: the connection ends here, join again.
                ClientEvent::App { kind, data } if kind == KIND_APP8 && data.is_empty() => {
                    self.failed = Some("join again".into());
                }
                ClientEvent::App { kind, data } if kind == KIND_APP8 => {
                    if let Ok(message) = bincode::deserialize(&data) {
                        self.heard.push(message);
                    }
                }
                ClientEvent::Failed(reason) => self.failed = Some(reason),
                _ => {}
            }
        }
    }
}

/// Keeps every bot alive until `done` is true.
fn until(what: &str, bots: &mut [&mut Bot], mut done: impl FnMut(&mut [&mut Bot]) -> bool) {
    let start = Instant::now();
    while !done(bots) {
        assert!(start.elapsed() < Duration::from_secs(12), "waited for {what}");
        for bot in bots.iter_mut() {
            bot.step();
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn chat(bot: &Bot, wanted: &str) -> bool {
    bot.heard
        .iter()
        .any(|m| matches!(m, ServerMessage::Event(WorldEvent::Chat { text, .. }) if text == wanted))
}

/// The launcher starts a server like this. When it closes the pipe, or is gone, the server saves and ends.
#[test]
fn a_server_ends_with_the_program_that_started_it() {
    for kind in [["--stop-with-input", "--legacy"], ["--stop-with-input", "--zones=2"]] {
        let home = std::env::temp_dir().join(format!("pnet-serve-ends-{}{}", std::process::id(), kind[1]));
        std::fs::create_dir_all(&home).unwrap();
        let mut server = serve_as(&home, &kind, Stdio::piped());
        std::thread::sleep(Duration::from_millis(300));
        assert!(server.child.try_wait().unwrap().is_none(), "it ended while the pipe was open");
        drop(server.child.stdin.take());
        let left = wait("the server to end", Duration::from_secs(20), || server.child.try_wait().unwrap());
        assert!(left.success(), "{left}: {}", server.log());
        assert!(server.log().contains("the input ended"), "{}", server.log());
        let _ = std::fs::remove_dir_all(&home);
    }
}

#[test]
fn one_command_runs_a_whole_cluster() {
    let home = std::env::temp_dir().join(format!("pnet-serve-cluster-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let resource = home.join("resources/hello");
    std::fs::create_dir_all(&resource).unwrap();
    std::fs::write(
        resource.join("resource.json"),
        r#"{"description":"test","version":"1","server_scripts":["s.lua"]}"#,
    )
    .unwrap();
    std::fs::write(
        resource.join("s.lua"),
        r#"on("playerJoined", function(id, name) sendChat(-1, "welcome " .. name) end)
           on("chatMessage", function(id, name, text) if text == "secret" then return false end end)
           registerCommand("where", function(src) sendChat(src, "y=" .. math.floor(getPlayerPosition(src).y)) end)"#,
    )
    .unwrap();
    let server = serve(&home);

    // Two players, one in each zone.
    let mut boss = Bot::join(&server, "Boss", SOUTH).expect("join");
    let mut ann = Bot::join(&server, "Ann", NORTH).expect("join");
    until("the scripts to greet both", &mut [&mut boss, &mut ann], |bots| {
        chat(bots[0], "welcome Ann")
    });
    let zones = |server: &Serve| {
        let mut on: Vec<u64> = Vec::new();
        for player in server.http("GET", "/v1/players", Value::Null)["players"].as_array().unwrap() {
            on.push(player["id"].as_u64().unwrap());
        }
        on.len()
    };
    // Where they stand is known a moment after they are.
    let placed = |server: &Serve| {
        let players = server.http("GET", "/v1/players", Value::Null)["players"].clone();
        let players = players.as_array().unwrap();
        players.len() == 2 && players.iter().all(|p| p["position"]["y"].as_f64().is_some_and(|y| y > 40.0))
    };
    until("both in the player list", &mut [&mut boss, &mut ann], |_| placed(&server));
    std::thread::sleep(Duration::from_millis(150));

    // A command of a resource, and its say in the chat, from both zones.
    boss.say(ClientMessage::Event(Said::Chat { text: "/where".into() }));
    ann.say(ClientMessage::Event(Said::Chat { text: "/where".into() }));
    until("the command's answers", &mut [&mut boss, &mut ann], |bots| {
        chat(bots[0], "y=43") && chat(bots[1], "y=49")
    });
    ann.say(ClientMessage::Event(Said::Chat { text: "secret".into() }));
    ann.say(ClientMessage::Event(Said::Chat { text: "hello south".into() }));
    until("chat across the border", &mut [&mut boss, &mut ann], |bots| chat(bots[0], "hello south"));
    assert!(!chat(&boss, "secret"), "the resource held this line back");

    // The admin menu of a player in one zone reaches the other one.
    let ask = |id: u64, op: &str, args: Value| {
        let mut request = vec![json!(id), json!(op)];
        request.extend(args.as_array().unwrap().iter().cloned());
        ClientMessage::ScriptEvent {
            name: "leonida:admin".into(),
            payload: Value::Array(request).to_string(),
        }
    };
    let answer = |bot: &Bot, id: u64| {
        bot.heard.iter().find_map(|message| match message {
            ServerMessage::ScriptEvent { name, payload } if name == "leonida:admin:reply" => {
                serde_json::from_str::<Value>(payload).ok().filter(|v| v["id"] == json!(id))
            }
            _ => None,
        })
    };
    ann.say(ask(1, "set_time", json!([5, 30])));
    boss.say(ask(2, "set_time", json!([22, 15])));
    let ann_id = ann.id();
    boss.say(ask(3, "grant", json!([ann_id, 500])));
    until("the admin menu", &mut [&mut boss, &mut ann], |bots| {
        answer(bots[0], 3).is_some() && answer(bots[1], 1).is_some()
    });
    assert_eq!(answer(&ann, 1).unwrap()["ok"], json!(false), "Ann is no admin");
    assert_eq!(answer(&boss, 2).unwrap()["ok"], json!(true));
    let world = answer(&boss, 2).unwrap()["data"].clone();
    assert_eq!(world["clock"].as_u64().unwrap() / 3600, 22, "the answer shows the new time already: {world}");
    assert_eq!(answer(&boss, 3).unwrap()["ok"], json!(true));
    for weather in [1u64, 5, 0, 8, 3, 0, 1, 2] {
        boss.say(ask(100 + weather, "set_weather", json!([weather])));
        boss.heard.clear();
        until("the weather", &mut [&mut boss, &mut ann], |bots| answer(bots[0], 100 + weather).is_some());
        let got = answer(&boss, 100 + weather).unwrap();
        assert_eq!(got["data"]["weather"], json!(weather), "{got}");
    }
    let status = server.http("GET", "/v1/status", Value::Null);
    assert_eq!(status["world"]["clock"].as_u64().unwrap() / 3600, 22, "{status}");
    assert_eq!(status["resources"]["running"], json!(["hello"]));
    let players = server.http("GET", "/v1/players", Value::Null);
    let balance = players["players"].as_array().unwrap().iter().find(|p| p["id"] == json!(ann_id)).unwrap()["balance"].clone();
    assert_eq!(balance, json!(500));

    // Ann becomes an admin from outside the game, while she plays: she may
    // change the time, and nothing else.
    let rights = |bot: &Bot| {
        bot.heard.iter().rev().find_map(|message| match message {
            ServerMessage::ScriptEvent { name, payload } if name == "leonida:admin:rights" => {
                serde_json::from_str::<Value>(payload).ok()?["rights"].as_u64()
            }
            _ => None,
        })
    };
    assert_eq!((rights(&boss).is_some(), rights(&ann)), (false, None), "his was read and cleared above, she has none");
    let saved = server.http("POST", "/v1/admins/save", json!({"name": "Ann", "role": "admin", "rights": ["world"], "note": "nights"}));
    assert_eq!(saved["ok"], json!(true), "{saved}");
    until("Ann's game to hear it", &mut [&mut boss, &mut ann], |bots| rights(bots[1]).is_some_and(|bits| bits != 0));
    ann.say(ask(11, "set_time", json!([6, 0])));
    ann.say(ask(12, "kick", json!([boss.id()])));
    until("Ann's requests", &mut [&mut boss, &mut ann], |bots| answer(bots[1], 12).is_some());
    assert_eq!(answer(&ann, 11).unwrap()["ok"], json!(true), "{:?}", answer(&ann, 11));
    let refused = answer(&ann, 12).unwrap();
    assert!(refused["error"].as_str().unwrap().contains("without the right"), "{refused}");
    let list = server.http("GET", "/v1/admins", Value::Null);
    let row = &list["admins"][0];
    assert_eq!((row["name"].as_str(), row["online"].as_bool(), row["note"].as_str()), (Some("Ann"), Some(true), Some("nights")), "{list}");
    assert_eq!(row["last_action"]["action"], json!("set_time"), "what she did in the game is in the list: {list}");
    assert_eq!(list["fixed"][0]["name"], json!("boss"), "{list}");
    // Bob has never been here.
    let bob = server.http("POST", "/v1/admins/save", json!({"name": "Bob", "role": "super"}));
    assert_eq!(bob["ok"], json!(true), "{bob}");

    // The log of the whole cluster, and what comes after it.
    let log = server.http("GET", "/v1/logs?limit=1000", Value::Null);
    let lines = log["lines"].as_array().unwrap();
    for source in ["gateway", "zone 1", "zone 2"] {
        assert!(lines.iter().any(|line| line["source"] == json!(source)), "no line of {source}: {log}");
    }
    let cursor = log["cursor"].as_str().unwrap().replace(' ', "%20");
    std::thread::sleep(Duration::from_millis(1_200));
    ann.say(ask(13, "set_weather", json!([4])));
    until("the weather", &mut [&mut boss, &mut ann], |bots| answer(bots[1], 13).is_some());
    let more = wait("the new line", Duration::from_secs(5), || {
        let more = server.http("GET", &format!("/v1/logs?after={cursor}"), Value::Null);
        let new = more["lines"].as_array().unwrap().iter().any(|line| line["text"].as_str().unwrap().contains("set_weather"));
        new.then_some(more)
    });
    let old: Vec<_> = lines.iter().map(|line| (line["source"].clone(), line["id"].clone())).collect();
    assert!(
        more["lines"].as_array().unwrap().iter().all(|line| !old.contains(&(line["source"].clone(), line["id"].clone()))),
        "a line came twice"
    );

    // Removed: at once.
    let removed = server.http("POST", "/v1/admins/remove", json!({"key": "name:ann"}));
    assert_eq!(removed["ok"], json!(true), "{removed}");
    until("Ann's game to hear that", &mut [&mut boss, &mut ann], |bots| rights(bots[1]) == Some(0));
    ann.say(ask(14, "set_time", json!([7, 0])));
    until("Ann's last request", &mut [&mut boss, &mut ann], |bots| answer(bots[1], 14).is_some());
    assert_eq!(answer(&ann, 14).unwrap()["ok"], json!(false));

    // A ban holds in every zone, and after a restart.
    let ban = server.http("POST", &format!("/v1/players/{ann_id}/ban"), json!({"reason": "test"}));
    assert_eq!(ban["ok"], json!(true), "{ban}");
    until("the ban", &mut [&mut boss, &mut ann], |bots| {
        bots[1].heard.iter().any(|m| matches!(m, ServerMessage::Kick { .. })) || bots[1].failed.is_some()
    });
    for _ in 0..4 {
        assert!(Bot::join(&server, "Ann", NORTH).err().unwrap().contains("banned"));
    }
    let restart = server.http("POST", "/v1/server/restart", json!({}));
    assert_eq!(restart["ok"], json!(true), "{restart}");
    wait("the restarted server", Duration::from_secs(30), || {
        (server.http("GET", "/v1/health", Value::Null)["ok"] == json!(true)).then_some(())
    });
    assert!(Bot::join(&server, "Ann", NORTH).err().unwrap().contains("banned"));
    let mut boss = Bot::join(&server, "Boss", SOUTH).expect("join after the restart");
    until("the boss after the restart", &mut [&mut boss], |_| zones(&server) == 1);
    let list = server.http("GET", "/v1/admins", Value::Null);
    assert_eq!((list["admins"][0]["name"].as_str(), list["admins"][0]["role"].as_str()), (Some("Bob"), Some("super")), "{list}");

    // A zone that dies is started again, and the server goes on without it.
    #[cfg(unix)]
    {
        let pids = String::from_utf8(
            Command::new("pgrep")
                .args(["-P", &server.child.id().to_string()])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let zones_running: Vec<&str> = pids.split_whitespace().collect();
        assert_eq!(zones_running.len(), 2, "{pids}");
        for pid in &zones_running {
            assert!(Command::new("kill").args(["-9", pid]).status().unwrap().success());
        }
        wait("both zones to come back", Duration::from_secs(20), || {
            (server.log().matches("starting it again").count() == 2).then_some(())
        });
        // His zone came back before anybody called it dead, and has forgotten
        // him: he is told to join again, without a kick screen.
        until("the boss to be sent to join again", &mut [&mut boss], |bots| bots[0].failed.is_some());
        assert!(!boss.heard.iter().any(|m| matches!(m, ServerMessage::Kick { .. })));
        let mut cat = wait("a join after that", Duration::from_secs(40), || {
            Bot::join(&server, "Cat", NORTH).ok()
        });
        until("the player list after that", &mut [&mut cat], |_| zones(&server) == 1);

        // The zones end with their parent, however it ends.
        let id = server.child.id();
        assert!(Command::new("kill").args(["-9", &id.to_string()]).status().unwrap().success());
        wait("the zones to end", Duration::from_secs(20), || {
            let left = Command::new("pgrep").args(["-f", "--", &format!("with-parent.*{}", home.display())]).output().unwrap().stdout;
            left.is_empty().then_some(())
        });
    }
    if std::env::var_os("PNET_TEST_LOG").is_some() {
        println!("{}", server.log());
    }
    drop(server);
    let _ = std::fs::remove_dir_all(&home);
}
