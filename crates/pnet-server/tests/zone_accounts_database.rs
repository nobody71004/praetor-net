//! Cluster accounts, characters and progression on one real account database.
//!
//! Two zone processes share one MariaDB/MySQL database and one gateway. An
//! account signs up through zone 1's admin API, joins the gateway with its
//! session token, earns money in zone 1, walks into zone 2, leaves, and joins
//! again with its saved character.
//!
//! Skipped unless a test database is set:
//! `PRAETOR_TEST_DATABASE_URL=mysql://user:pass@127.0.0.1:3306/praetor_test`.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use pnet_core::client::{Client, ClientEvent, Protocol};
use pnet_core::crypto;
use pnet_core::game_protocol::{ServerMessage, Vec3};
use pnet_core::proto::{KIND_APP8, KIND_PLAYER8};
use pnet_core::proto8::{ClientMessage, PlayerInput};
use serde_json::{json, Value};

const ADMIN_TOKEN: &str = "zone-accounts-test-admin-token";

struct Process {
    child: Child,
    log: PathBuf,
    name: &'static str,
}

impl Drop for Process {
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

fn free_tcp_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind free TCP port")
        .local_addr()
        .expect("TCP local address")
        .port()
}

fn free_udp_port() -> u16 {
    UdpSocket::bind("127.0.0.1:0")
        .expect("bind free UDP port")
        .local_addr()
        .expect("UDP local address")
        .port()
}

fn zone_map_args() -> [&'static str; 2] {
    [
        "1=-1000,-1000,100,1000",
        "2=100,-1000,1100,1000",
    ]
}

fn wait_tcp(process: &mut Process, port: u16, what: &str) {
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        if let Some(status) = process.child.try_wait().expect("process status") {
            panic!(
                "{} exited before {what} was ready: {status}\n{}",
                process.name,
                std::fs::read_to_string(&process.log).unwrap_or_default()
            );
        }
        if TcpStream::connect_timeout(&address, Duration::from_millis(100)).is_ok() {
            return;
        }
        if Instant::now() >= deadline {
            panic!(
                "{}: {what} port {port} did not open\n{}",
                process.name,
                std::fs::read_to_string(&process.log).unwrap_or_default()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Is somebody at this UDP port? A datagram to a port that nobody has comes back as an error. Trying to take the port instead can take it
/// away from the server that is just starting.
fn udp_taken(port: u16) -> bool {
    let probe = UdpSocket::bind(("127.0.0.1", 0)).expect("a socket to look with");
    probe.connect(("127.0.0.1", port)).expect("connect the socket");
    probe.set_read_timeout(Some(Duration::from_millis(40))).expect("a time limit");
    let _ = probe.send(&[0]);
    !matches!(probe.recv(&mut [0; 16]), Err(error) if matches!(error.kind(), std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::ConnectionReset))
}

fn wait_udp_bound(process: &mut Process, port: u16) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = process.child.try_wait().expect("gateway status") {
            panic!(
                "gateway exited before its UDP port was ready: {status}\n{}",
                std::fs::read_to_string(&process.log).unwrap_or_default()
            );
        }
        if udp_taken(port) {
            return;
        }
        if Instant::now() >= deadline {
            panic!(
                "gateway UDP port {port} did not open\n{}",
                std::fs::read_to_string(&process.log).unwrap_or_default()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn ensure_rpc_keys(temp: &Path) {
    let gateway = temp.join("rpc-gateway.key");
    if !gateway.exists() {
        std::fs::write(&gateway, [0x47u8; 32]).expect("write gateway RPC key");
    }
    let peer = temp.join("rpc-peer.key");
    if !peer.exists() {
        std::fs::write(&peer, [0x50u8; 32]).expect("write peer RPC key");
    }
}

fn spawn_zone(
    binary: &Path,
    temp: &Path,
    name: &'static str,
    id: u16,
    port: u16,
    peer_id: u16,
    peer_port: u16,
    admin_port: u16,
    database: &str,
    cluster_id: &str,
) -> Process {
    ensure_rpc_keys(temp);
    let log = temp.join(format!("{name}.log"));
    let out = std::fs::File::create(&log).expect("create zone log");
    let mut command = Command::new(binary);
    command
        .arg("zone")
        .arg("--id")
        .arg(id.to_string())
        .arg("--bind")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .arg("--gateway-key")
        .arg(temp.join("rpc-gateway.key"))
        .arg("--peer-key")
        .arg(temp.join("rpc-peer.key"))
        .arg("--peer")
        .arg(format!("{peer_id}=127.0.0.1:{peer_port}"))
        .arg("--database-url")
        .arg(database)
        .arg("--cluster-id")
        .arg(cluster_id)
        .arg("--progression")
        .arg(temp.join("progression.json"))
        .arg("--admin-port")
        .arg(admin_port.to_string())
        .arg("--audit-log")
        .arg(temp.join(format!("{name}-audit.log")))
        .arg("--seconds")
        .arg("45")
        .arg("--quiet")
        .env("PRAETOR_SERVER_TOKEN", ADMIN_TOKEN)
        .env_remove("PRAETOR_DATABASE_URL");
    for map in zone_map_args() {
        command.arg("--map").arg(map);
    }
    Process {
        child: command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(out))
            .spawn()
            .expect("spawn zone"),
        log,
        name,
    }
}

fn spawn_gateway(
    binary: &Path,
    temp: &Path,
    secret: &Path,
    port: u16,
    zone_one: u16,
    zone_two: u16,
    admin_port: u16,
) -> Process {
    ensure_rpc_keys(temp);
    let log = temp.join("gateway.log");
    let out = std::fs::File::create(&log).expect("create gateway log");
    let mut command = Command::new(binary);
    command
        .arg("gateway")
        .arg("--bind")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .arg("--key")
        .arg(secret)
        .arg("--gateway-key")
        .arg(temp.join("rpc-gateway.key"))
        .arg("--zone")
        .arg(format!("1=127.0.0.1:{zone_one}"))
        .arg("--zone")
        .arg(format!("2=127.0.0.1:{zone_two}"))
        .arg("--name")
        .arg("Cluster Account Test")
        .arg("--admin-port")
        .arg(admin_port.to_string())
        .arg("--audit-log")
        .arg(temp.join("gateway-audit.log"))
        .arg("--seconds")
        .arg("45")
        .arg("--quiet")
        .env("PRAETOR_SERVER_TOKEN", ADMIN_TOKEN)
        .env_remove("PRAETOR_DATABASE_URL")
        .env_remove("PRAETOR_ADMIN_TOKEN")
        .env_remove("EAGLE_EYE_SERVER_TOKEN")
        .env_remove("EAGLE_EYE_ADMIN_TOKEN");
    for map in zone_map_args() {
        command.arg("--map").arg(map);
    }
    Process {
        child: command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(out))
            .spawn()
            .expect("spawn gateway"),
        log,
        name: "gateway",
    }
}

fn http(
    address: SocketAddr,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: Value,
) -> Value {
    let body = body.to_string();
    let mut stream = TcpStream::connect(address).expect("connect admin API");
    let auth = bearer
        .map(|token| format!("Authorization: Bearer {token}\r\n"))
        .unwrap_or_default();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n{auth}\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .expect("write HTTP request");
    let mut answer = String::new();
    stream.read_to_string(&mut answer).expect("read HTTP reply");
    let text = answer
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("{method} {path}: no HTTP body: {answer}"))
        .1;
    serde_json::from_str(text).unwrap_or_else(|_| panic!("{method} {path}: {answer}"))
}

fn wait<T>(what: &str, limit: Duration, mut check: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(start.elapsed() < limit, "waited {limit:?} for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn wait_welcome(client: &mut Client, timeout: Duration) -> Option<String> {
    let start = Instant::now();
    while start.elapsed() < timeout {
        for event in client.tick(start.elapsed().as_millis() as u64) {
            if let ClientEvent::Welcome8 { server_name, .. } = event {
                return Some(server_name);
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    None
}

fn wait_kick(client: &mut Client, timeout: Duration) -> Option<String> {
    let start = Instant::now();
    while start.elapsed() < timeout {
        for event in client.tick(start.elapsed().as_millis() as u64) {
            if let ClientEvent::App { kind, data } = event {
                if kind == KIND_APP8 {
                    if let Ok(ServerMessage::Kick { reason }) =
                        bincode::deserialize::<ServerMessage>(&data)
                    {
                        return Some(reason);
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    None
}

fn player_input(seq: u32, x: f32) -> ClientMessage {
    ClientMessage::Player(PlayerInput {
        seq,
        position: Vec3::new(x, 0.0, 0.0),
        velocity: Vec3::new(0.0, 0.0, 0.0),
        yaw: 0.0,
        pitch: 0.0,
        health: 100.0,
        armor: 0.0,
        weapon: 0,
        flags: 1,
        vehicle_id: 0,
        seat: 0,
        character_hash: 0x00ab_cdef,
        model: 0x1234_5678_9abc_def0,
    })
}

fn wait_own_x(client: &mut Client, player_id: u64, min_x: f32, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        for event in client.tick(start.elapsed().as_millis() as u64) {
            if let ClientEvent::State { state, .. } = event {
                let x = state
                    .players
                    .iter()
                    .find(|player| player.id == player_id)
                    .map(|player| player.pos[0] as f32 * pnet_core::proto10::POS_STEP);
                if x.is_some_and(|x| x > min_x) {
                    return true;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    false
}

fn character_on(admin: SocketAddr, name: &str) -> Option<Value> {
    let answer = http(admin, "GET", "/v1/characters", Some(ADMIN_TOKEN), Value::Null);
    answer["characters"].as_array()?.iter().find_map(|row| {
        (row["name"].as_str() == Some(name)).then(|| row.clone())
    })
}

fn player_on(admin: SocketAddr, name: &str) -> Option<Value> {
    let answer = http(admin, "GET", "/v1/players", Some(ADMIN_TOKEN), Value::Null);
    answer["players"]
        .as_array()?
        .iter()
        .find(|row| row["name"].as_str() == Some(name))
        .cloned()
}

#[test]
fn account_character_survives_crossing_zones_and_reconnect() {
    let Ok(database) = std::env::var("PRAETOR_TEST_DATABASE_URL") else {
        return;
    };
    let binary = Path::new(env!("CARGO_BIN_EXE_pnet-server"));
    let temp = std::env::temp_dir().join(format!("pnet-zone-accounts-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).expect("create temp dir");
    let (_public, secret) = crypto::keygen(&temp).expect("server keypair");

    let stamp = format!("{}{}", std::process::id(), std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() % 1_000_000);
    let username = format!("za{stamp}");
    let player = format!("Zone{stamp}");
    let cluster_id = format!("zacc{stamp}");

    let zone_one_port = free_tcp_port();
    let mut zone_two_port = free_tcp_port();
    while zone_two_port == zone_one_port {
        zone_two_port = free_tcp_port();
    }
    let mut admin_one_port = free_tcp_port();
    let mut admin_two_port = free_tcp_port();
    while admin_one_port == admin_two_port
        || admin_one_port == zone_one_port
        || admin_one_port == zone_two_port
        || admin_two_port == zone_one_port
        || admin_two_port == zone_two_port
    {
        admin_one_port = free_tcp_port();
        admin_two_port = free_tcp_port();
    }
    let mut gateway_admin_port = free_tcp_port();
    while gateway_admin_port == zone_one_port
        || gateway_admin_port == zone_two_port
        || gateway_admin_port == admin_one_port
        || gateway_admin_port == admin_two_port
    {
        gateway_admin_port = free_tcp_port();
    }
    let gateway_port = free_udp_port();
    let admin_one = SocketAddr::from(([127, 0, 0, 1], admin_one_port));
    let admin_two = SocketAddr::from(([127, 0, 0, 1], admin_two_port));
    let gateway_admin = SocketAddr::from(([127, 0, 0, 1], gateway_admin_port));

    let mut zone_one = spawn_zone(
        binary,
        &temp,
        "zone1",
        1,
        zone_one_port,
        2,
        zone_two_port,
        admin_one_port,
        &database,
        &cluster_id,
    );
    let mut zone_two = spawn_zone(
        binary,
        &temp,
        "zone2",
        2,
        zone_two_port,
        1,
        zone_one_port,
        admin_two_port,
        &database,
        &cluster_id,
    );
    wait_tcp(&mut zone_one, zone_one_port, "zone 1 RPC");
    wait_tcp(&mut zone_two, zone_two_port, "zone 2 RPC");
    wait_tcp(&mut zone_one, admin_one_port, "zone 1 admin API");
    wait_tcp(&mut zone_two, admin_two_port, "zone 2 admin API");
    let mut gateway = spawn_gateway(
        binary,
        &temp,
        &secret,
        gateway_port,
        zone_one_port,
        zone_two_port,
        gateway_admin_port,
    );
    wait_udp_bound(&mut gateway, gateway_port);
    wait_tcp(&mut gateway, gateway_admin_port, "gateway admin API");

    let public = crypto::load_public(&temp.join("server.pub")).expect("server public key");
    let address = SocketAddr::from(([127, 0, 0, 1], gateway_port));

    // Without a session token the zone refuses the join, just like serve mode.
    let mut nobody = Client::new(&public, address, "Nobody", Protocol::Game).expect("nobody client");
    assert_eq!(
        wait_kick(&mut nobody, Duration::from_secs(10)).as_deref(),
        Some("sign in to a LeonidaMP account")
    );
    drop(nobody);

    // Register through zone 1's admin API and join through the gateway.
    let answer = http(
        admin_one,
        "POST",
        "/v1/auth/register",
        None,
        json!({"username": username, "password": "correct horse battery", "displayName": player}),
    );
    let token = answer["token"]
        .as_str()
        .unwrap_or_else(|| panic!("no token: {answer}"))
        .to_string();

    let mut client = Client::new(&public, address, &player, Protocol::Game).expect("game client");
    client.set_state_v10(true);
    client.set_session_token(&token);
    assert_eq!(
        wait_welcome(&mut client, Duration::from_secs(10)).as_deref(),
        Some("Cluster Account Test")
    );
    let player_id = client.player_id;
    let joined = wait(
        "the account player on zone 1",
        Duration::from_secs(8),
        || player_on(admin_one, &player),
    );
    assert_eq!(joined["id"].as_u64(), Some(player_id));
    let answer = http(
        admin_one,
        "POST",
        "/v1/economy/grant",
        Some(ADMIN_TOKEN),
        json!({"playerId": player_id, "amount": 750}),
    );
    assert_eq!(answer["ok"], json!(true), "{answer}");

    // Walk from zone 1 into zone 2 on the same connection.
    client.send_raw_data(
        KIND_PLAYER8,
        &bincode::serialize(&player_input(1, 98.0)).unwrap(),
    );
    std::thread::sleep(Duration::from_millis(300));
    client.send_raw_data(
        KIND_PLAYER8,
        &bincode::serialize(&player_input(2, 102.0)).unwrap(),
    );
    assert!(
        wait_own_x(&mut client, player_id, 101.0, Duration::from_secs(8)),
        "player did not reach zone 2"
    );
    assert!(
        wait(
            "the moved account player on zone 2",
            Duration::from_secs(5),
            || player_on(admin_two, &player)
        )["balance"]
            .as_i64()
            .is_some_and(|balance| balance == 750)
    );

    // Leave in zone 2; it saves the character, and the other zone picks up the
    // saved row through the shared database.
    client.close();
    drop(client);
    let saved = wait("zone 2 to save the character", Duration::from_secs(8), || {
        let row = character_on(admin_two, &player)?;
        (row["balance"].as_i64() == Some(750) && row["position"]["x"].as_f64().is_some_and(|x| x > 101.0))
            .then_some(row)
    });
    assert_eq!(saved["balance"], json!(750));
    let _ = wait("zone 1 to sync the saved character", Duration::from_secs(8), || {
        let row = character_on(admin_one, &player)?;
        (row["balance"].as_i64() == Some(750)).then_some(row)
    });
    let via_gateway = wait(
        "the saved character through gateway admin",
        Duration::from_secs(5),
        || {
            let row = character_on(gateway_admin, &player)?;
            (row["balance"].as_i64() == Some(750)).then_some(row)
        },
    );
    assert_eq!(via_gateway["balance"], json!(750), "{via_gateway}");

    // Join again with the same token: the saved character returns, and because
    // its saved position is in zone 2 it moves there from the initial zone.
    let mut returned = Client::new(&public, address, &player, Protocol::Game).expect("return client");
    returned.set_state_v10(true);
    returned.set_session_token(&token);
    assert_eq!(
        wait_welcome(&mut returned, Duration::from_secs(10)).as_deref(),
        Some("Cluster Account Test")
    );
    // Like the game: it stands at the saved position and says so.
    let returned_at = Instant::now();
    let mut seq = 1;
    let again = wait(
        "the returned character on zone 2",
        Duration::from_secs(10),
        || {
            seq += 1;
            returned.send_raw_data(
                KIND_PLAYER8,
                &bincode::serialize(&player_input(seq, 102.0)).unwrap(),
            );
            returned.tick(returned_at.elapsed().as_millis() as u64);
            let row = player_on(admin_two, &player)?;
            (row["balance"].as_i64() == Some(750)).then_some(row)
        },
    );
    assert_eq!(again["balance"], json!(750), "{again}");
    let gateway_player = wait(
        "the returned player through gateway admin",
        Duration::from_secs(5),
        || {
            let row = player_on(gateway_admin, &player)?;
            (row["balance"].as_i64() == Some(750)).then_some(row)
        },
    );
    assert_eq!(gateway_player["balance"], json!(750), "{gateway_player}");
    returned.close();
    drop(returned);
    drop(gateway);
    drop(zone_one);
    drop(zone_two);
    let _ = std::fs::remove_dir_all(&temp);
}
