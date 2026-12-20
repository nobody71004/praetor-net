//! Two real zone processes behind one pnet gateway.
//!
//! A protocol-10 client joins through the gateway, walks across a zone border
//! on the same UDP connection, claims a vehicle and drives it back across the
//! border. A second client in the first zone sees the moved player and vehicle
//! through the gateway's merged state frame.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pnet_core::client::{Client, ClientEvent, Protocol};
use pnet_core::crypto;
use pnet_core::game_protocol::{Quat, ServerMessage, Vec3, WorldEvent};
use pnet_core::proto::{KIND_APP8, KIND_PLAYER8, KIND_SNAPSHOT8};
use pnet_core::proto10::ClientState;
use pnet_core::proto8::{ClientEvent as ProtoEvent, ClientMessage, PlayerInput, VehicleInput};
use serde_json::{json, Value};

const GATEWAY_ADMIN_TOKEN: &str = "cluster-gateway-admin-test-token";

struct Process {
    child: Child,
    log: PathBuf,
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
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

fn read_log(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|_| "<no log>".into())
}

fn zone_map_args() -> [&'static str; 2] {
    [
        "1=-1000,-1000,100,1000",
        "2=100,-1000,1100,1000",
    ]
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
    name: &str,
    id: u16,
    port: u16,
    peer_id: u16,
    peer_port: u16,
    admin_port: Option<u16>,
) -> Process {
    ensure_rpc_keys(temp);
    let log = temp.join(format!("{name}.log"));
    let stderr = std::fs::File::create(&log).expect("create zone log");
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
        .arg("--progression")
        .arg(temp.join("progression.json"))
        .arg("--seconds")
        .arg("30")
        .arg("--quiet")
        .env_remove("PRAETOR_DATABASE_URL")
        .env_remove("PRAETOR_ADMIN_TOKEN")
        .env_remove("EAGLE_EYE_SERVER_TOKEN")
        .env_remove("EAGLE_EYE_ADMIN_TOKEN");
    if let Some(admin_port) = admin_port {
        command
            .arg("--admin-port")
            .arg(admin_port.to_string())
            .arg("--audit-log")
            .arg(temp.join(format!("{name}-audit.log")))
            .env("PRAETOR_SERVER_TOKEN", GATEWAY_ADMIN_TOKEN);
    } else {
        command.env_remove("PRAETOR_SERVER_TOKEN");
    }
    for map in zone_map_args() {
        command.arg("--map").arg(map);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr));
    Process {
        child: command.spawn().expect("spawn zone"),
        log,
    }
}

fn spawn_gateway(
    binary: &Path,
    temp: &Path,
    secret: &Path,
    port: u16,
    zone_one: u16,
    zone_two: u16,
    admin_port: Option<u16>,
) -> Process {
    ensure_rpc_keys(temp);
    let log = temp.join("gateway.log");
    let stderr = std::fs::File::create(&log).expect("create gateway log");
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
        .arg("Cluster Test")
        .arg("--seconds")
        .arg("30")
        .arg("--quiet")
        .env_remove("PRAETOR_ADMIN_TOKEN")
        .env_remove("EAGLE_EYE_SERVER_TOKEN")
        .env_remove("EAGLE_EYE_ADMIN_TOKEN");
    if let Some(admin_port) = admin_port {
        command
            .arg("--admin-port")
            .arg(admin_port.to_string())
            .arg("--audit-log")
            .arg(temp.join("gateway-audit.log"))
            .env("PRAETOR_SERVER_TOKEN", GATEWAY_ADMIN_TOKEN);
    } else {
        command.env_remove("PRAETOR_SERVER_TOKEN");
    }
    for map in zone_map_args() {
        command.arg("--map").arg(map);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr));
    Process {
        child: command.spawn().expect("spawn gateway"),
        log,
    }
}

fn wait_tcp_ready(process: &mut Process, port: u16) {
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = process.child.try_wait().expect("zone status") {
            panic!(
                "zone exited before its RPC port was ready: {status}\n{}",
                read_log(&process.log)
            );
        }
        if TcpStream::connect_timeout(&address, Duration::from_millis(100)).is_ok() {
            return;
        }
        if Instant::now() >= deadline {
            panic!("zone port {port} did not open\n{}", read_log(&process.log));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_udp_bound(process: &mut Process, port: u16) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = process.child.try_wait().expect("gateway status") {
            panic!(
                "gateway exited before its UDP port was ready: {status}\n{}",
                read_log(&process.log)
            );
        }
        match UdpSocket::bind(("127.0.0.1", port)) {
            Ok(probe) => {
                drop(probe);
                if Instant::now() >= deadline {
                    panic!(
                        "gateway UDP port {port} did not open\n{}",
                        read_log(&process.log)
                    );
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => return,
        }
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

fn player_x(state: &ClientState, player_id: u64) -> Option<f32> {
    state
        .players
        .iter()
        .find(|player| player.id == player_id)
        .map(|player| player.pos[0] as f32 * pnet_core::proto10::POS_STEP)
}

fn pump_until<F>(
    walker: &mut Client,
    observer: &mut Client,
    timeout: Duration,
    mut ready: F,
) -> Option<(Arc<ClientState>, Arc<ClientState>)>
where
    F: FnMut(&ClientState, &ClientState) -> bool,
{
    let start = Instant::now();
    let mut walker_state: Option<Arc<ClientState>> = None;
    let mut observer_state: Option<Arc<ClientState>> = None;
    while start.elapsed() < timeout {
        let now = start.elapsed().as_millis() as u64;
        for event in walker.tick(now) {
            if let ClientEvent::State { state, .. } = event {
                walker_state = Some(state);
            }
        }
        for event in observer.tick(now) {
            if let ClientEvent::State { state, .. } = event {
                observer_state = Some(state);
            }
        }
        if let (Some(a), Some(b)) = (&walker_state, &observer_state) {
            if ready(a, b) {
                return Some((a.clone(), b.clone()));
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    None
}

fn wait_legacy_snapshot_sees(
    client: &mut Client,
    player_id: u64,
    min_x: f32,
    timeout: Duration,
) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        for event in client.tick(start.elapsed().as_millis() as u64) {
            if let ClientEvent::App { kind, data } = event {
                if kind == KIND_SNAPSHOT8 {
                    if let Ok(ServerMessage::Snapshot(snapshot)) =
                        bincode::deserialize::<ServerMessage>(&data)
                    {
                        if snapshot
                            .players
                            .iter()
                            .any(|player| player.id == player_id && player.position.x > min_x)
                        {
                            return true;
                        }
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    false
}

fn pump_clients_until(
    clients: &mut [&mut Client],
    timeout: Duration,
    mut ready: impl FnMut(&[Arc<ClientState>]) -> bool,
) -> Option<Vec<Arc<ClientState>>> {
    let start = Instant::now();
    let mut states: Vec<Option<Arc<ClientState>>> = vec![None; clients.len()];
    while start.elapsed() < timeout {
        let now = start.elapsed().as_millis() as u64;
        for (slot, client) in clients.iter_mut().enumerate() {
            for event in client.tick(now) {
                if let ClientEvent::State { state, .. } = event {
                    states[slot] = Some(state);
                }
            }
        }
        if states.iter().all(|state| state.is_some()) {
            let snapshot: Vec<Arc<ClientState>> = states
                .iter()
                .filter_map(|state| state.as_ref().cloned())
                .collect();
            if ready(&snapshot) {
                return Some(snapshot);
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    None
}

fn wait_vehicle_claimed(
    walker: &mut Client,
    observer: &mut Client,
    timeout: Duration,
) -> Option<u64> {
    let start = Instant::now();
    while start.elapsed() < timeout {
        let now = start.elapsed().as_millis() as u64;
        for event in walker.tick(now) {
            if let ClientEvent::App { kind, data } = event {
                if kind == KIND_APP8 {
                    if let Ok(ServerMessage::Event(WorldEvent::VehicleClaimed {
                        vehicle_id, ..
                    })) = bincode::deserialize::<ServerMessage>(&data)
                    {
                        return Some(vehicle_id);
                    }
                }
            }
        }
        let _ = observer.tick(now);
        std::thread::sleep(Duration::from_millis(2));
    }
    None
}

fn http_request(
    address: SocketAddr,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: Value,
) -> (u16, Value) {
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
    let (head, text) = answer
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("{method} {path}: no HTTP body: {answer}"));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("{method} {path}: bad status line: {head}"));
    let value = serde_json::from_str(text).unwrap_or_else(|_| panic!("{method} {path}: {answer}"));
    (status, value)
}

fn admin_player(admin: SocketAddr, player_id: u64) -> Option<Value> {
    let (status, answer) = http_request(
        admin,
        "GET",
        "/v1/players",
        Some(GATEWAY_ADMIN_TOKEN),
        Value::Null,
    );
    if status != 200 {
        return None;
    }
    answer["players"]
        .as_array()?
        .iter()
        .find(|player| player["id"].as_u64() == Some(player_id))
        .cloned()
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

#[test]
fn gateway_admin_routes_player_kick_ban_and_character_requests() {
    let binary = Path::new(env!("CARGO_BIN_EXE_pnet-server"));
    let temp = std::env::temp_dir().join(format!("pnet-gateway-admin-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).expect("create temp dir");
    let (_server_public, server_secret) = crypto::keygen(&temp).expect("server keypair");

    let zone_one_port = free_tcp_port();
    let mut zone_two_port = free_tcp_port();
    while zone_two_port == zone_one_port {
        zone_two_port = free_tcp_port();
    }
    let mut admin_port = free_tcp_port();
    while admin_port == zone_one_port || admin_port == zone_two_port {
        admin_port = free_tcp_port();
    }
    let gateway_port = free_udp_port();

    let mut zone_one = spawn_zone(
        binary,
        &temp,
        "zone1",
        1,
        zone_one_port,
        2,
        zone_two_port,
        None,
    );
    let mut zone_two = spawn_zone(
        binary,
        &temp,
        "zone2",
        2,
        zone_two_port,
        1,
        zone_one_port,
        None,
    );
    wait_tcp_ready(&mut zone_one, zone_one_port);
    wait_tcp_ready(&mut zone_two, zone_two_port);
    let mut gateway = spawn_gateway(
        binary,
        &temp,
        &server_secret,
        gateway_port,
        zone_one_port,
        zone_two_port,
        Some(admin_port),
    );
    wait_udp_bound(&mut gateway, gateway_port);
    wait_tcp_ready(&mut gateway, admin_port);

    let admin = SocketAddr::from(([127, 0, 0, 1], admin_port));
    let public = crypto::load_public(&temp.join("server.pub")).expect("load server public key");
    let address = SocketAddr::from(([127, 0, 0, 1], gateway_port));

    let (status, answer) = http_request(admin, "GET", "/v1/players", None, Value::Null);
    assert_eq!(status, 401, "{answer}");
    let (status, answer) = http_request(
        admin,
        "GET",
        "/v1/players",
        Some("wrong-token"),
        Value::Null,
    );
    assert_eq!(status, 401, "{answer}");

    let mut stay = Client::new(&public, address, "Stay", Protocol::Game).expect("stay client");
    stay.set_state_v10(true);
    assert_eq!(
        wait_welcome(&mut stay, Duration::from_secs(8)).as_deref(),
        Some("Cluster Test")
    );
    let mut mover = Client::new(&public, address, "Mover", Protocol::Game).expect("mover client");
    mover.set_state_v10(true);
    assert_eq!(
        wait_welcome(&mut mover, Duration::from_secs(8)).as_deref(),
        Some("Cluster Test")
    );
    let stay_id = stay.player_id;
    let mover_id = mover.player_id;

    mover.send_raw_data(
        KIND_PLAYER8,
        &bincode::serialize(&player_input(1, 98.0)).unwrap(),
    );
    std::thread::sleep(Duration::from_millis(300));
    mover.send_raw_data(
        KIND_PLAYER8,
        &bincode::serialize(&player_input(2, 102.0)).unwrap(),
    );
    let start = Instant::now();
    let mut moved = false;
    while start.elapsed() < Duration::from_secs(8) {
        for event in mover.tick(start.elapsed().as_millis() as u64) {
            if let ClientEvent::State { state, .. } = event {
                if player_x(&state, mover_id).is_some_and(|x| x > 101.0) {
                    moved = true;
                }
            }
        }
        if moved {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(
        moved,
        "mover did not cross into zone 2\nzone1:\n{}\nzone2:\n{}\ngateway:\n{}",
        read_log(&zone_one.log),
        read_log(&zone_two.log),
        read_log(&gateway.log)
    );

    wait("gateway players from both zones", Duration::from_secs(5), || {
        let (status, answer) = http_request(
            admin,
            "GET",
            "/v1/players",
            Some(GATEWAY_ADMIN_TOKEN),
            Value::Null,
        );
        if status != 200 {
            return None;
        }
        let players = answer["players"].as_array()?;
        let has_stay = players
            .iter()
            .any(|player| player["id"].as_u64() == Some(stay_id));
        let has_mover = players
            .iter()
            .any(|player| player["id"].as_u64() == Some(mover_id));
        (has_stay && has_mover).then_some(())
    });

    let (status, answer) = http_request(
        admin,
        "POST",
        &format!("/v1/players/{mover_id}/kick"),
        Some(GATEWAY_ADMIN_TOKEN),
        json!({"reason": "test kick"}),
    );
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["ok"], json!(true));
    assert_eq!(
        wait_kick(&mut mover, Duration::from_secs(8)).as_deref(),
        Some("kicked by a server administrator"),
        "zone2:\n{}\ngateway:\n{}",
        read_log(&zone_two.log),
        read_log(&gateway.log)
    );
    wait("kicked player to leave the gateway list", Duration::from_secs(8), || {
        let (status, answer) = http_request(
            admin,
            "GET",
            "/v1/players",
            Some(GATEWAY_ADMIN_TOKEN),
            Value::Null,
        );
        if status != 200 {
            return None;
        }
        let players = answer["players"].as_array()?;
        (!players
            .iter()
            .any(|player| player["id"].as_u64() == Some(mover_id)))
            .then_some(())
    });

    let (status, answer) = http_request(
        admin,
        "POST",
        &format!("/v1/players/{stay_id}/ban"),
        Some(GATEWAY_ADMIN_TOKEN),
        json!({"reason": "test ban"}),
    );
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["ok"], json!(true));
    assert_eq!(
        wait_kick(&mut stay, Duration::from_secs(8)).as_deref(),
        Some("banned by a server administrator"),
        "zone1:\n{}\ngateway:\n{}",
        read_log(&zone_one.log),
        read_log(&gateway.log)
    );
    wait("banned player to leave the gateway list", Duration::from_secs(8), || {
        let (status, answer) = http_request(
            admin,
            "GET",
            "/v1/players",
            Some(GATEWAY_ADMIN_TOKEN),
            Value::Null,
        );
        if status != 200 {
            return None;
        }
        let players = answer["players"].as_array()?;
        (!players
            .iter()
            .any(|player| player["id"].as_u64() == Some(stay_id)))
            .then_some(())
    });
    // The gateway frees the old session name during its one-second
    // housekeeping pass, so retry the reconnect briefly.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut blocked_reason = None;
    while Instant::now() < deadline {
        let mut blocked =
            Client::new(&public, address, "Stay", Protocol::Game).expect("blocked client");
        blocked.set_state_v10(true);
        let reason = wait_kick(&mut blocked, Duration::from_secs(2));
        if let Some(reason) = reason {
            if reason != "name already in use" {
                blocked_reason = Some(reason);
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    assert_eq!(
        blocked_reason.as_deref(),
        Some("banned"),
        "zone1:\n{}\ngateway:\n{}",
        read_log(&zone_one.log),
        read_log(&gateway.log)
    );

    let (status, answer) = http_request(
        admin,
        "POST",
        &format!("/v1/players/{}/kick", u64::MAX),
        Some(GATEWAY_ADMIN_TOKEN),
        json!({"reason": "missing"}),
    );
    assert_eq!(status, 404, "{answer}");
    assert_eq!(answer["ok"], json!(false));

    let (status, answer) = http_request(
        admin,
        "GET",
        "/v1/characters",
        Some(GATEWAY_ADMIN_TOKEN),
        Value::Null,
    );
    assert_eq!(status, 503, "{answer}");
    assert_eq!(answer["ok"], json!(false));
    assert!(
        answer["error"]
            .as_str()
            .is_some_and(|error| error.contains("no character database")),
        "{answer}"
    );

    let audit = std::fs::read_to_string(temp.join("gateway-audit.log")).unwrap_or_default();
    assert!(
        audit
            .lines()
            .any(|line| line.contains("\"action\":\"kick\"") && line.contains(&mover_id.to_string())),
        "audit:\n{audit}"
    );
    assert!(
        audit
            .lines()
            .any(|line| line.contains("\"action\":\"ban\"") && line.contains(&stay_id.to_string())),
        "audit:\n{audit}"
    );

    drop(stay);
    drop(mover);
    drop(gateway);
    drop(zone_one);
    drop(zone_two);
    let _ = std::fs::remove_dir_all(&temp);
}

#[test]
fn player_and_vehicle_cross_zone_border_without_reconnect() {
    let binary = Path::new(env!("CARGO_BIN_EXE_pnet-server"));
    let temp = std::env::temp_dir().join(format!("pnet-zone-cluster-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).expect("create temp dir");
    let (_server_public, server_secret) = crypto::keygen(&temp).expect("server keypair");

    let zone_one_port = free_tcp_port();
    let mut zone_two_port = free_tcp_port();
    while zone_two_port == zone_one_port {
        zone_two_port = free_tcp_port();
    }
    let gateway_port = free_udp_port();

    let mut zone_one = spawn_zone(
        binary,
        &temp,
        "zone1",
        1,
        zone_one_port,
        2,
        zone_two_port,
        None,
    );
    let mut zone_two = spawn_zone(
        binary,
        &temp,
        "zone2",
        2,
        zone_two_port,
        1,
        zone_one_port,
        None,
    );
    wait_tcp_ready(&mut zone_one, zone_one_port);
    wait_tcp_ready(&mut zone_two, zone_two_port);

    let mut gateway = spawn_gateway(
        binary,
        &temp,
        &server_secret,
        gateway_port,
        zone_one_port,
        zone_two_port,
        None,
    );
    wait_udp_bound(&mut gateway, gateway_port);

    let public = crypto::load_public(&temp.join("server.pub")).expect("load server public key");
    let address = SocketAddr::from(([127, 0, 0, 1], gateway_port));

    let mut walker = Client::new(&public, address, "Walker", Protocol::Game).expect("walker client");
    walker.set_state_v10(true);
    assert_eq!(
        wait_welcome(&mut walker, Duration::from_secs(8)).as_deref(),
        Some("Cluster Test"),
        "walker did not receive the gateway Welcome8\n{}",
        read_log(&gateway.log)
    );
    let mut observer =
        Client::new(&public, address, "Observer", Protocol::Game).expect("observer client");
    observer.set_state_v10(true);
    assert_eq!(
        wait_welcome(&mut observer, Duration::from_secs(8)).as_deref(),
        Some("Cluster Test"),
        "observer did not receive the gateway Welcome8\n{}",
        read_log(&gateway.log)
    );
    let walker_id = walker.player_id;
    let observer_id = observer.player_id;
    assert_ne!(walker_id, observer_id);
    assert_eq!(pnet_core::zone::origin_zone_entity(walker_id), pnet_core::zone::ZoneId(1));
    assert_eq!(
        pnet_core::zone::origin_zone_entity(observer_id),
        pnet_core::zone::ZoneId(1)
    );

    // First input settles Walker near the border, inside zone 1.
    walker.send_raw_data(
        KIND_PLAYER8,
        &bincode::serialize(&player_input(1, 98.0)).unwrap(),
    );
    std::thread::sleep(Duration::from_millis(300));
    // Second input crosses x = 100 into zone 2. The connection stays open.
    walker.send_raw_data(
        KIND_PLAYER8,
        &bincode::serialize(&player_input(2, 102.0)).unwrap(),
    );

    let crossed = pump_until(
        &mut walker,
        &mut observer,
        Duration::from_secs(8),
        |walker_state, observer_state| {
            let own = player_x(walker_state, walker_id).unwrap_or(0.0);
            let seen = player_x(observer_state, walker_id).unwrap_or(0.0);
            own > 101.0 && seen > 101.0
        },
    );
    assert!(
        crossed.is_some(),
        "walker did not cross into zone 2 and appear in the observer's merged state\nzone1:\n{}\nzone2:\n{}\ngateway:\n{}",
        read_log(&zone_one.log),
        read_log(&zone_two.log),
        read_log(&gateway.log)
    );
    assert!(walker.connected && !walker.failed, "client connection dropped on handoff");
    assert_eq!(walker.player_id, walker_id);
    assert!(
        player_x(&crossed.unwrap().0, walker_id).unwrap() > 101.0,
        "walker state did not keep the moved position"
    );

    // A protocol 9 client joins in zone 1 and must see the player who is now
    // simulated in zone 2 through the gateway's merged snapshot.
    let mut legacy =
        Client::new(&public, address, "Legacy", Protocol::Game).expect("legacy client");
    assert_eq!(
        wait_welcome(&mut legacy, Duration::from_secs(8)).as_deref(),
        Some("Cluster Test"),
        "legacy client did not receive the gateway Welcome8\n{}",
        read_log(&gateway.log)
    );
    assert!(
        wait_legacy_snapshot_sees(&mut legacy, walker_id, 101.0, Duration::from_secs(5)),
        "protocol 9 client in zone 1 did not see the player in zone 2\nzone1:\n{}\nzone2:\n{}\ngateway:\n{}",
        read_log(&zone_one.log),
        read_log(&zone_two.log),
        read_log(&gateway.log)
    );

    // Claim a vehicle in zone 2, then drive it back into zone 1. The vehicle,
    // its driver and its passenger must all hand off together.
    let claim = ClientMessage::Event(ProtoEvent::ClaimVehicle {
        claim: 7,
        model: 0x65a4_6d35_b8a9_cfad,
        position: Vec3::new(102.0, 0.0, 0.0),
        rotation: Quat::IDENTITY,
        seat: 0,
        npc: 0,
    });
    walker.send_raw_reliable(KIND_APP8, &bincode::serialize(&claim).unwrap());
    let vehicle_id = wait_vehicle_claimed(&mut walker, &mut observer, Duration::from_secs(5))
        .unwrap_or_else(|| {
            panic!(
                "walker did not receive VehicleClaimed\nzone2:\n{}\ngateway:\n{}",
                read_log(&zone_two.log),
                read_log(&gateway.log)
            )
        });
    assert_eq!(
        pnet_core::zone::origin_zone_entity(vehicle_id),
        pnet_core::zone::ZoneId(2),
        "vehicle claimed in zone 2 must carry zone 2 in its id"
    );

    // Rider joins in zone 1, crosses to zone 2 and sits in seat 1 beside Walker.
    let mut rider = Client::new(&public, address, "Rider", Protocol::Game).expect("rider client");
    rider.set_state_v10(true);
    assert_eq!(
        wait_welcome(&mut rider, Duration::from_secs(8)).as_deref(),
        Some("Cluster Test"),
        "rider did not receive the gateway Welcome8\n{}",
        read_log(&gateway.log)
    );
    let rider_id = rider.player_id;
    rider.send_raw_data(
        KIND_PLAYER8,
        &bincode::serialize(&player_input(1, 102.0)).unwrap(),
    );
    let rider_in_zone_two = pump_until(
        &mut rider,
        &mut walker,
        Duration::from_secs(8),
        |rider_state, walker_state| {
            player_x(rider_state, rider_id).is_some_and(|x| x > 101.0)
                && player_x(walker_state, walker_id).is_some_and(|x| x > 101.0)
        },
    );
    assert!(
        rider_in_zone_two.is_some(),
        "rider did not reach zone 2\nzone1:\n{}\nzone2:\n{}\ngateway:\n{}",
        read_log(&zone_one.log),
        read_log(&zone_two.log),
        read_log(&gateway.log)
    );
    let enter = ClientMessage::Event(ProtoEvent::EnterVehicle {
        vehicle_id,
        seat: 1,
    });
    rider.send_raw_reliable(KIND_APP8, &bincode::serialize(&enter).unwrap());
    let seated = pump_until(
        &mut rider,
        &mut walker,
        Duration::from_secs(5),
        |rider_state, walker_state| {
            let rider_seat = |state: &ClientState| {
                state
                    .players
                    .iter()
                    .find(|player| player.id == rider_id)
                    .is_some_and(|player| player.vehicle_id == vehicle_id && player.seat == 1)
            };
            let driver_seat = |state: &ClientState| {
                state
                    .players
                    .iter()
                    .find(|player| player.id == walker_id)
                    .is_some_and(|player| player.vehicle_id == vehicle_id && player.seat == 0)
            };
            rider_seat(rider_state) && driver_seat(walker_state)
        },
    );
    assert!(
        seated.is_some(),
        "rider did not take seat 1 in Walker's vehicle\nzone2:\n{}\ngateway:\n{}",
        read_log(&zone_two.log),
        read_log(&gateway.log)
    );

    let drive = ClientMessage::Vehicle(VehicleInput {
        seq: 1,
        vehicle_id,
        position: Vec3::new(95.0, 0.0, 0.0),
        rotation: Quat::IDENTITY,
        velocity: Vec3::new(-1.0, 0.0, 0.0),
        health: 1000.0,
        doors: 0,
        honk: false,
        engine: true,
        flags: 0,
    });
    walker.send_raw_reliable(KIND_APP8, &bincode::serialize(&drive).unwrap());

    let returned = pump_until(
        &mut walker,
        &mut observer,
        Duration::from_secs(8),
        |walker_state, observer_state| {
            let vehicle_seen = |state: &ClientState| {
                state
                    .vehicles
                    .iter()
                    .find(|vehicle| vehicle.id == vehicle_id)
                    .is_some_and(|vehicle| {
                        (vehicle.pos[0] as f32 * pnet_core::proto10::POS_STEP - 95.0).abs() < 0.5
                    })
            };
            let driver_seated = |state: &ClientState| {
                state
                    .players
                    .iter()
                    .find(|player| player.id == walker_id)
                    .is_some_and(|player| player.vehicle_id == vehicle_id)
            };
            vehicle_seen(walker_state)
                && vehicle_seen(observer_state)
                && driver_seated(walker_state)
                && driver_seated(observer_state)
        },
    );
    assert!(
        returned.is_some(),
        "vehicle did not hand off back to zone 1 with its driver\nzone1:\n{}\nzone2:\n{}\ngateway:\n{}",
        read_log(&zone_one.log),
        read_log(&zone_two.log),
        read_log(&gateway.log)
    );
    assert!(
        walker.connected && !walker.failed,
        "walker connection dropped during vehicle handoff"
    );
    assert_eq!(walker.player_id, walker_id);

    // Rider crossed the border with the vehicle as an occupant and is still in
    // seat 1, now routed to zone 1.
    let rider_returned = pump_until(
        &mut rider,
        &mut observer,
        Duration::from_secs(5),
        |rider_state, observer_state| {
            let seated_in_zone_one = rider_state
                .players
                .iter()
                .find(|player| player.id == rider_id)
                .is_some_and(|player| player.vehicle_id == vehicle_id && player.seat == 1)
                && rider_state.vehicles.iter().any(|vehicle| {
                    vehicle.id == vehicle_id
                        && (vehicle.pos[0] as f32 * pnet_core::proto10::POS_STEP - 95.0).abs()
                            < 0.5
                });
            let seen_by_observer = observer_state
                .vehicles
                .iter()
                .any(|vehicle| vehicle.id == vehicle_id);
            seated_in_zone_one && seen_by_observer
        },
    );
    assert!(
        rider_returned.is_some(),
        "passenger did not hand off to zone 1 with the vehicle\nzone1:\n{}\nzone2:\n{}\ngateway:\n{}",
        read_log(&zone_one.log),
        read_log(&zone_two.log),
        read_log(&gateway.log)
    );
    assert!(
        rider.connected && !rider.failed,
        "rider connection dropped during vehicle handoff"
    );
    assert_eq!(rider.player_id, rider_id);

    // Zone 2 dies. The gateway must keep serving zone 1 from its cached state
    // instead of blocking on the dead zone's RPC socket.
    let _ = zone_two.child.kill();
    let _ = zone_two.child.wait();
    std::thread::sleep(Duration::from_millis(1200));
    observer.send_raw_data(
        KIND_PLAYER8,
        &bincode::serialize(&player_input(1, 5.0)).unwrap(),
    );
    let alive = pump_until(
        &mut walker,
        &mut observer,
        Duration::from_secs(5),
        |_, observer_state| {
            player_x(observer_state, observer_id).is_some_and(|x| (x - 5.0).abs() < 0.5)
        },
    );
    assert!(
        alive.is_some(),
        "zone 1 stopped updating after zone 2 died\nzone1:\n{}\ngateway:\n{}",
        read_log(&zone_one.log),
        read_log(&gateway.log)
    );

    drop(walker);
    drop(observer);
    drop(legacy);
    drop(rider);
    drop(gateway);
    drop(zone_one);
    drop(zone_two);
    let _ = std::fs::remove_dir_all(&temp);
}

#[test]
fn driver_and_passenger_cross_zone_border_together() {
    let binary = Path::new(env!("CARGO_BIN_EXE_pnet-server"));
    let temp = std::env::temp_dir().join(format!("pnet-zone-two-riders-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).expect("create temp dir");
    let (_server_public, server_secret) = crypto::keygen(&temp).expect("server keypair");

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
        Some(admin_one_port),
    );
    let mut zone_two = spawn_zone(
        binary,
        &temp,
        "zone2",
        2,
        zone_two_port,
        1,
        zone_one_port,
        Some(admin_two_port),
    );
    wait_tcp_ready(&mut zone_one, zone_one_port);
    wait_tcp_ready(&mut zone_two, zone_two_port);
    wait_tcp_ready(&mut zone_one, admin_one_port);
    wait_tcp_ready(&mut zone_two, admin_two_port);
    let mut gateway = spawn_gateway(
        binary,
        &temp,
        &server_secret,
        gateway_port,
        zone_one_port,
        zone_two_port,
        Some(gateway_admin_port),
    );
    wait_udp_bound(&mut gateway, gateway_port);
    wait_tcp_ready(&mut gateway, gateway_admin_port);

    let public = crypto::load_public(&temp.join("server.pub")).expect("load server public key");
    let address = SocketAddr::from(([127, 0, 0, 1], gateway_port));
    let connect = |name| {
        let mut client = Client::new(&public, address, name, Protocol::Game).expect("connect client");
        client.set_state_v10(true);
        assert_eq!(
            wait_welcome(&mut client, Duration::from_secs(8)).as_deref(),
            Some("Cluster Test"),
            "{name} did not receive the gateway Welcome8\n{}",
            read_log(&gateway.log)
        );
        client
    };
    let mut driver = connect("Driver");
    let driver_id = driver.player_id;
    let mut rider = connect("Rider");
    let rider_id = rider.player_id;
    let mut observer = connect("Observer");
    let observer_id = observer.player_id;
    assert_ne!(driver_id, rider_id);
    assert_eq!(pnet_core::zone::origin_zone_entity(driver_id), pnet_core::zone::ZoneId(1));
    assert_eq!(pnet_core::zone::origin_zone_entity(rider_id), pnet_core::zone::ZoneId(1));

    // Put the observer in zone 2 first, so crossing traffic becomes visible
    // from the target zone itself.
    observer.send_raw_data(
        KIND_PLAYER8,
        &bincode::serialize(&player_input(1, 105.0)).unwrap(),
    );
    let observer_moved = pump_until(
        &mut observer,
        &mut driver,
        Duration::from_secs(8),
        |observer_state, _| {
            player_x(observer_state, observer_id).is_some_and(|x| x > 101.0)
        },
    );
    assert!(
        observer_moved.is_some(),
        "observer did not reach zone 2\nzone1:\n{}\nzone2:\n{}\ngateway:\n{}",
        read_log(&zone_one.log),
        read_log(&zone_two.log),
        read_log(&gateway.log)
    );
    wait("observer routed to zone 2", Duration::from_secs(8), || {
        let player = admin_player(admin_two, observer_id)?;
        (player["vehicle_id"].as_u64() == Some(0)).then_some(())
    });
    wait("observer removed from zone 1", Duration::from_secs(8), || {
        admin_player(admin_one, observer_id).is_none().then_some(())
    });

    // Driver and passenger start together in zone 1 near the border.
    driver.send_raw_data(
        KIND_PLAYER8,
        &bincode::serialize(&player_input(1, 94.0)).unwrap(),
    );
    rider.send_raw_data(
        KIND_PLAYER8,
        &bincode::serialize(&player_input(1, 94.0)).unwrap(),
    );
    let near_border = pump_until(
        &mut driver,
        &mut rider,
        Duration::from_secs(8),
        |driver_state, rider_state| {
            player_x(driver_state, driver_id).is_some_and(|x| (x - 94.0).abs() < 0.5)
                && player_x(rider_state, rider_id).is_some_and(|x| (x - 94.0).abs() < 0.5)
        },
    );
    assert!(
        near_border.is_some(),
        "driver and passenger did not settle in zone 1\nzone1:\n{}\ngateway:\n{}",
        read_log(&zone_one.log),
        read_log(&gateway.log)
    );

    let claim = ClientMessage::Event(ProtoEvent::ClaimVehicle {
        claim: 11,
        model: 0x65a4_6d35_b8a9_cfad,
        position: Vec3::new(95.0, 0.0, 0.0),
        rotation: Quat::IDENTITY,
        seat: 0,
        npc: 0,
    });
    driver.send_raw_reliable(KIND_APP8, &bincode::serialize(&claim).unwrap());
    let vehicle_id = wait_vehicle_claimed(&mut driver, &mut rider, Duration::from_secs(5))
        .unwrap_or_else(|| {
            panic!(
                "driver did not claim a vehicle in zone 1\nzone1:\n{}\ngateway:\n{}",
                read_log(&zone_one.log),
                read_log(&gateway.log)
            )
        });
    assert_eq!(
        pnet_core::zone::origin_zone_entity(vehicle_id),
        pnet_core::zone::ZoneId(1),
        "vehicle claimed in zone 1 must carry zone 1 in its id"
    );

    let enter = ClientMessage::Event(ProtoEvent::EnterVehicle {
        vehicle_id,
        seat: 1,
    });
    rider.send_raw_reliable(KIND_APP8, &bincode::serialize(&enter).unwrap());
    let seated_on_one = pump_until(
        &mut rider,
        &mut driver,
        Duration::from_secs(5),
        |rider_state, driver_state| {
            let seated = |state: &ClientState, player_id: u64, seat: u8| {
                state
                    .players
                    .iter()
                    .find(|player| player.id == player_id)
                    .is_some_and(|player| player.vehicle_id == vehicle_id && player.seat == seat)
            };
            seated(rider_state, rider_id, 1)
                && seated(rider_state, driver_id, 0)
                && seated(driver_state, driver_id, 0)
                && seated(driver_state, rider_id, 1)
        },
    );
    assert!(
        seated_on_one.is_some(),
        "passenger did not take seat 1 in zone 1\nzone1:\n{}\ngateway:\n{}",
        read_log(&zone_one.log),
        read_log(&gateway.log)
    );
    wait("both players seated on zone 1", Duration::from_secs(5), || {
        let driver_row = admin_player(admin_one, driver_id)?;
        let rider_row = admin_player(admin_one, rider_id)?;
        (driver_row["vehicle_id"].as_u64() == Some(vehicle_id)
            && driver_row["seat"].as_u64() == Some(0)
            && rider_row["vehicle_id"].as_u64() == Some(vehicle_id)
            && rider_row["seat"].as_u64() == Some(1))
            .then_some(())
    });

    let drive = |seq: u32, x: f32, velocity: Vec3| {
        ClientMessage::Vehicle(VehicleInput {
            seq,
            vehicle_id,
            position: Vec3::new(x, 0.0, 0.0),
            rotation: Quat::IDENTITY,
            velocity,
            health: 1000.0,
            doors: 0,
            honk: false,
            engine: true,
            flags: 0,
        })
    };
    let seated_and_at = |state: &ClientState, x: f32| {
        let seated = |player_id: u64, seat: u8| {
            state
                .players
                .iter()
                .find(|player| player.id == player_id)
                .is_some_and(|player| player.vehicle_id == vehicle_id && player.seat == seat)
        };
        seated(driver_id, 0)
            && seated(rider_id, 1)
            && state
                .vehicles
                .iter()
                .find(|vehicle| vehicle.id == vehicle_id)
                .is_some_and(|vehicle| {
                    (vehicle.pos[0] as f32 * pnet_core::proto10::POS_STEP - x).abs() < 0.5
                })
    };

    // Drive across x = 100 into zone 2. Both seats must survive the handoff.
    std::thread::sleep(Duration::from_millis(300));
    driver.send_raw_reliable(
        KIND_APP8,
        &bincode::serialize(&drive(1, 103.0, Vec3::new(1.0, 0.0, 0.0))).unwrap(),
    );
    let crossed = pump_clients_until(
        &mut [&mut driver, &mut rider, &mut observer],
        Duration::from_secs(8),
        |states| {
            states.iter().all(|state| seated_and_at(state, 103.0))
                && states[0]
                    .players
                    .iter()
                    .any(|player| player.id == observer_id)
                && states[1]
                    .players
                    .iter()
                    .any(|player| player.id == observer_id)
                && states[2]
                    .players
                    .iter()
                    .any(|player| player.id == driver_id)
                && states[2]
                    .players
                    .iter()
                    .any(|player| player.id == rider_id)
        },
    );
    assert!(
        crossed.is_some(),
        "driver and passenger did not cross into zone 2 with their seats and visibility\nzone1:\n{}\nzone2:\n{}\ngateway:\n{}",
        read_log(&zone_one.log),
        read_log(&zone_two.log),
        read_log(&gateway.log)
    );
    assert!(driver.connected && !driver.failed, "driver connection dropped on handoff");
    assert!(rider.connected && !rider.failed, "passenger connection dropped on handoff");
    assert_eq!(driver.player_id, driver_id);
    assert_eq!(rider.player_id, rider_id);

    // Both players are owned and simulated only by zone 2 now.
    let zone_two_driver = wait("driver routed to zone 2", Duration::from_secs(8), || {
        let player = admin_player(admin_two, driver_id)?;
        (player["vehicle_id"].as_u64() == Some(vehicle_id)
            && player["seat"].as_u64() == Some(0))
            .then_some(player)
    });
    assert_eq!(zone_two_driver["name"], json!("Driver"));
    let zone_two_rider = wait("passenger routed to zone 2", Duration::from_secs(8), || {
        let player = admin_player(admin_two, rider_id)?;
        (player["vehicle_id"].as_u64() == Some(vehicle_id)
            && player["seat"].as_u64() == Some(1))
            .then_some(player)
    });
    assert_eq!(zone_two_rider["name"], json!("Rider"));
    wait("driver removed from zone 1", Duration::from_secs(8), || {
        admin_player(admin_one, driver_id).is_none().then_some(())
    });
    wait("passenger removed from zone 1", Duration::from_secs(8), || {
        admin_player(admin_one, rider_id).is_none().then_some(())
    });
    wait("gateway admin shows both players in the vehicle", Duration::from_secs(8), || {
        let driver_row = admin_player(gateway_admin, driver_id)?;
        let rider_row = admin_player(gateway_admin, rider_id)?;
        (driver_row["vehicle_id"].as_u64() == Some(vehicle_id)
            && driver_row["seat"].as_u64() == Some(0)
            && rider_row["vehicle_id"].as_u64() == Some(vehicle_id)
            && rider_row["seat"].as_u64() == Some(1))
            .then_some(())
    });

    // A second drive proves the driver's messages now route to zone 2.
    std::thread::sleep(Duration::from_millis(300));
    driver.send_raw_reliable(
        KIND_APP8,
        &bincode::serialize(&drive(2, 106.0, Vec3::new(0.0, 0.0, 0.0))).unwrap(),
    );
    let moved_in_two = pump_clients_until(
        &mut [&mut driver, &mut rider, &mut observer],
        Duration::from_secs(8),
        |states| states.iter().all(|state| seated_and_at(state, 106.0)),
    );
    assert!(
        moved_in_two.is_some(),
        "driver's vehicle movement did not reach zone 2 with both seats\nzone1:\n{}\nzone2:\n{}\ngateway:\n{}",
        read_log(&zone_one.log),
        read_log(&zone_two.log),
        read_log(&gateway.log)
    );

    // A chat line from the passenger proves the passenger's messages also
    // route to zone 2 and reach a player standing there.
    let chat = ClientMessage::Event(ProtoEvent::Chat {
        text: "passenger is in zone 2".into(),
    });
    rider.send_raw_reliable(KIND_APP8, &bincode::serialize(&chat).unwrap());
    let start = Instant::now();
    let mut heard = false;
    while start.elapsed() < Duration::from_secs(5) {
        let now = start.elapsed().as_millis() as u64;
        for event in observer.tick(now) {
            if let ClientEvent::App { kind, data } = event {
                if kind == KIND_APP8 {
                    if let Ok(ServerMessage::Event(WorldEvent::Chat { from, text, .. })) =
                        bincode::deserialize::<ServerMessage>(&data)
                    {
                        if from == rider_id && text == "passenger is in zone 2" {
                            heard = true;
                        }
                    }
                }
            }
        }
        if heard {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(
        heard,
        "passenger chat did not reach the target zone\nzone1:\n{}\nzone2:\n{}\ngateway:\n{}",
        read_log(&zone_one.log),
        read_log(&zone_two.log),
        read_log(&gateway.log)
    );
    wait("both players still seated in zone 2 after messages", Duration::from_secs(5), || {
        let driver_row = admin_player(admin_two, driver_id)?;
        let rider_row = admin_player(admin_two, rider_id)?;
        (driver_row["vehicle_id"].as_u64() == Some(vehicle_id)
            && driver_row["seat"].as_u64() == Some(0)
            && rider_row["vehicle_id"].as_u64() == Some(vehicle_id)
            && rider_row["seat"].as_u64() == Some(1))
            .then_some(())
    });

    drop(driver);
    drop(rider);
    drop(observer);
    drop(gateway);
    drop(zone_one);
    drop(zone_two);
    let _ = std::fs::remove_dir_all(&temp);
}
