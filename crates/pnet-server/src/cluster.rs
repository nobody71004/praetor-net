//! Multi-zone game cluster prototype.
//!
//! One `pnet-server gateway` keeps every client connection alive while one or
//! more `pnet-server zone` processes run the authoritative `Core` simulation
//! for rectangular parts of the map. The gateway merges each zone's `RawState`
//! into one protocol-10 `StateFrame`, so a client sees players and vehicles in
//! border zones without reconnecting. When a player (or a vehicle they ride
//! in) crosses a border, the gateway updates the live owner route and the
//! source zone transfers the full player/vehicle/occupant state to the target
//! zone before removing its copy.
//!
//! Gateway and zone RPC uses an HMAC-SHA256 challenge-response handshake and
//! per-frame MAC with sequence numbers. The gateway and zones still need a
//! trusted network: payloads are authenticated but not encrypted.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use hmac::{Hmac, Mac};
use parking_lot::{Condvar, Mutex};
use pnet_core::client::Protocol;
use pnet_core::crypto;
use pnet_core::game_backend::{AppFrame, GameBackend, JoinTicket};
use pnet_core::game_protocol::{NpcSnapshot, Vec3, VehicleSnapshot, WorldSnapshot};
use pnet_core::proto10::{PlayerState, RawState, StateFrame};
use pnet_core::server::{Server, ServerConfig};
use pnet_core::zone::{parse_rect_spec, ZoneId, ZoneMap};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use tracing::{debug, info, warn};

use crate::admin;
use crate::auth::{self, AuthError};
use crate::backend::PraetorBackend;
use crate::database::{self, CharacterRow};
use crate::protocol::{
    PlayerSnapshot as ProtoPlayerSnapshot, Quat as ProtoQuat, SeatOccupant as ProtoSeatOccupant,
    ServerMessage, ServerSnapshot, Vec3 as ProtoVec3,
};
use crate::shard_sync;
use crate::state::{
    Core, JoinError, PlayerAdminView, ZoneTransfer, MAX_SNAPSHOT_PLAYERS, MAX_SNAPSHOT_VEHICLES,
    PLAYER_INTEREST_RADIUS, VEHICLE_INTEREST_RADIUS,
};

const RPC_MAGIC: [u8; 4] = *b"PNZ1";
// 3: MessageBatch (0.10.7 review): the gateway forwards client messages in batches from a per-zone thread instead of
// one blocking round trip per message on its packet loop.
const RPC_VERSION: u8 = 3;
const RPC_HEADER_LEN: usize = 49;
const MAX_RPC_BYTES: usize = 64 * 1024 * 1024;
const RPC_KEY_LEN: usize = 32;
const RPC_FRAME_MAC_LEN: usize = 32;
const RPC_AUTH_MAGIC: [u8; 8] = *b"PNZAUTH2";
const RPC_AUTH_VERSION: u8 = 1;
const RPC_AUTH_CHALLENGE_LEN: usize = 8 + 1 + 32;
const RPC_AUTH_CLIENT_LEN: usize = 1 + 32 + 32;
const RPC_AUTH_REPLY_LEN: usize = 1 + 32;
const RPC_ROLE_GATEWAY: u8 = 1;
const RPC_ROLE_PEER: u8 = 2;
const RPC_LABEL_CLIENT_AUTH: &[u8] = b"PNET/ZONE-RPC/v2/client-auth";
const RPC_LABEL_SERVER_AUTH: &[u8] = b"PNET/ZONE-RPC/v2/server-auth";
const RPC_LABEL_REQUEST_KEY: &[u8] = b"PNET/ZONE-RPC/v2/request-key";
const RPC_LABEL_REPLY_KEY: &[u8] = b"PNET/ZONE-RPC/v2/reply-key";
const RPC_LABEL_FRAME: &[u8] = b"PNET/ZONE-RPC/v2/frame";
const MAX_ZONE_RPC_CONNECTIONS: usize = 512;
const GATEWAY_ADMIN_CHARACTER_LIMIT: u32 = 200;
const GATEWAY_ADMIN_DEFAULT_PORT: u16 = 39010;
const ZONE_TICK_MS: u64 = 33;

// ---------------------------------------------------------------------------
// CLI arguments
// ---------------------------------------------------------------------------

#[derive(clap::Args, Clone, Debug)]
pub struct ZoneArgs {
    /// This zone's id. Must appear in --map.
    #[arg(long)]
    pub id: u16,
    #[arg(long, default_value = "127.0.0.1")]
    pub bind: String,
    /// TCP RPC port for the gateway and peer zones.
    #[arg(long)]
    pub port: u16,
    /// Shared gateway-to-zone RPC key file (32 raw bytes or 64 hex chars).
    #[arg(long)]
    pub gateway_key: PathBuf,
    /// Shared peer-zone RPC key file (32 raw bytes or 64 hex chars).
    #[arg(long)]
    pub peer_key: PathBuf,
    /// Zone rectangle: ID=MINX,MINY,MAXX,MAXY. Repeat for every zone in the map.
    #[arg(long = "map", value_name = "ID=MINX,MINY,MAXX,MAXY")]
    pub zones: Vec<String>,
    /// Peer zone endpoint: ID=HOST:PORT. Repeat for every other zone.
    #[arg(long = "peer", value_name = "ID=HOST:PORT")]
    pub peers: Vec<String>,
    /// JSON progression backup. Zones in one cluster can share this file;
    /// saves merge records by timestamp.
    #[arg(long, default_value = "progression.json")]
    pub progression: PathBuf,
    /// MariaDB/MySQL URL for accounts and characters. Also PRAETOR_DATABASE_URL.
    #[arg(long)]
    pub database_url: Option<String>,
    /// Starting balance for a new account character.
    #[arg(long, default_value_t = 0)]
    pub starting_balance: i64,
    /// Comma-separated names that get admin menus.
    #[arg(long, default_value = "")]
    pub admins: String,
    /// Shared account-database name for this cluster. Every zone in one
    /// cluster must use the same id. Default: cluster.
    #[arg(long, default_value = "cluster")]
    pub cluster_id: String,
    /// Loopback account/admin HTTP API port. When the admin token is set the
    /// default is 39002 + (zone id - 1); pass this to override it.
    #[arg(long)]
    pub admin_port: Option<u16>,
    /// Do not start the zone admin/account HTTP API. Keep database auth and
    /// use the gateway admin API or another zone for admin routes.
    #[arg(long)]
    pub no_admin: bool,
    #[arg(long, default_value = "127.0.0.1")]
    pub admin_bind: String,
    #[arg(long, default_value = "logs/admin-audit.log")]
    pub audit_log: PathBuf,
    /// Stop after this many seconds. 0 runs forever.
    #[arg(long, default_value_t = 0)]
    pub seconds: u64,
    #[arg(long)]
    pub quiet: bool,
}

#[derive(clap::Args, Clone, Debug)]
pub struct GatewayArgs {
    #[arg(long, default_value = "127.0.0.1")]
    pub bind: String,
    #[arg(long, default_value_t = 39001)]
    pub port: u16,
    #[arg(long, default_value = "keys/server.key")]
    pub key: PathBuf,
    /// Shared gateway-to-zone RPC key file (32 raw bytes or 64 hex chars).
    #[arg(long)]
    pub gateway_key: PathBuf,
    /// Zone rectangle: ID=MINX,MINY,MAXX,MAXY. Repeat for every zone in the map.
    #[arg(long = "map", value_name = "ID=MINX,MINY,MAXX,MAXY")]
    pub zones: Vec<String>,
    /// Zone RPC endpoint: ID=HOST:PORT. Repeat for every zone.
    #[arg(long = "zone", value_name = "ID=HOST:PORT")]
    pub endpoints: Vec<String>,
    /// First zone for new players. Default: the zone that contains (0, 0).
    #[arg(long)]
    pub initial_zone: Option<u16>,
    #[arg(long, default_value_t = 2048)]
    pub sessions: usize,
    #[arg(long, default_value_t = 30)]
    pub tick_hz: u32,
    #[arg(long, default_value_t = 20)]
    pub snapshot_hz: u32,
    #[arg(long, default_value_t = 0)]
    pub seconds: u64,
    #[arg(long, default_value = "Praetor Cluster")]
    pub name: String,
    #[arg(long)]
    pub quiet: bool,
    /// Loopback admin HTTP API port. Starts when the admin token is set.
    /// Default: 39002.
    #[arg(long)]
    pub admin_port: Option<u16>,
    #[arg(long, default_value = "127.0.0.1")]
    pub admin_bind: String,
    #[arg(long, default_value = "logs/admin-audit.log")]
    pub audit_log: PathBuf,
    // The flags below are serve's, with the same meaning, so a gateway can stand where a serve shard stood (the
    // public UDP port, the server list, the view limits and the metrics).
    /// Player interest radius in metres. Default 350.
    #[arg(long)]
    pub radius: Option<f32>,
    /// Most players in one snapshot. Default 64.
    #[arg(long)]
    pub entities: Option<usize>,
    /// Vehicle interest radius in metres. Default 450.
    #[arg(long)]
    pub vehicle_radius: Option<f32>,
    /// Most vehicles in one snapshot. Default 128.
    #[arg(long)]
    pub vehicles: Option<usize>,
    /// Parallel snapshot build+seal+send threads.
    #[arg(long, default_value_t = 8)]
    pub snap_threads: usize,
    #[arg(long, default_value_t = 8)]
    pub handshake_workers: usize,
    /// Per-IP handshake attempts per second. A public gateway should use 16-64.
    #[arg(long, default_value_t = 100_000)]
    pub hs_per_ip: u32,
    /// Ed25519 join-token verification key. Required on a public bind unless --allow-open.
    #[arg(long)]
    pub join_public_key: Option<PathBuf>,
    /// Permit a non-loopback bind without a join token (a deliberate open test shard).
    #[arg(long)]
    pub allow_open: bool,
    /// Master registry base URL. Omit to keep the cluster off the public list.
    #[arg(long)]
    pub master_url: Option<String>,
    #[arg(long, default_value = "")]
    pub master_token: String,
    #[arg(long, default_value = "")]
    pub master_official_token: String,
    #[arg(long, default_value_t = 30)]
    pub master_interval: u64,
    /// Public IP and UDP port written to the registry.
    #[arg(long)]
    pub public_address: Option<String>,
    #[arg(long, default_value = "Community")]
    pub region: String,
    /// Registry display name. Defaults to --name.
    #[arg(long)]
    pub registry_name: Option<String>,
    #[arg(long, default_value = env!("CARGO_PKG_VERSION"))]
    pub registry_version: String,
    /// Pinned public key written to the registry. Defaults to server.pub next to --key.
    #[arg(long)]
    pub public_key: Option<PathBuf>,
    /// Serve Prometheus `/metrics` on a loopback port. Needs the admin token.
    #[arg(long)]
    pub metrics: bool,
    #[arg(long, default_value = "127.0.0.1")]
    pub metrics_bind: String,
    #[arg(long, default_value_t = 39003)]
    pub metrics_port: u16,
    /// Write the run report (JSON) here when the gateway stops.
    #[arg(long)]
    pub report: Option<PathBuf>,
}

fn parse_map(specs: &[String]) -> Result<ZoneMap> {
    let mut rects = Vec::with_capacity(specs.len());
    for spec in specs {
        rects.push(parse_rect_spec(spec).map_err(|error| anyhow::anyhow!(error))?);
    }
    ZoneMap::new(rects).map_err(|error| anyhow::anyhow!(error))
}

fn parse_endpoint_spec(spec: &str) -> Result<(ZoneId, SocketAddr)> {
    let (id, address) = spec
        .split_once('=')
        .ok_or_else(|| anyhow::anyhow!("endpoint '{spec}' must be ID=HOST:PORT"))?;
    let zone: u16 = id
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("zone id '{id}' is not a number"))?;
    let address = address
        .trim()
        .to_socket_addrs()
        .with_context(|| format!("resolve endpoint '{address}'"))?
        .next()
        .ok_or_else(|| anyhow::anyhow!("endpoint '{address}' did not resolve"))?;
    Ok((ZoneId(zone), address))
}

fn parse_endpoints(specs: &[String]) -> Result<HashMap<ZoneId, SocketAddr>> {
    let mut peers = HashMap::new();
    for spec in specs {
        let (zone, address) = parse_endpoint_spec(spec)?;
        if peers.insert(zone, address).is_some() {
            bail!("zone {zone} endpoint appears more than once");
        }
    }
    Ok(peers)
}

// ---------------------------------------------------------------------------
// RPC types
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
struct WireAppFrame {
    target: Option<u64>,
    data: Vec<u8>,
    reliable: bool,
    close: bool,
}

impl From<AppFrame> for WireAppFrame {
    fn from(frame: AppFrame) -> Self {
        Self {
            target: frame.target,
            data: frame.data,
            reliable: frame.reliable,
            close: frame.close,
        }
    }
}

impl From<WireAppFrame> for AppFrame {
    fn from(frame: WireAppFrame) -> Self {
        Self {
            target: frame.target,
            data: frame.data,
            reliable: frame.reliable,
            close: frame.close,
        }
    }
}

fn wire_frames(frames: Vec<AppFrame>) -> Vec<WireAppFrame> {
    frames.into_iter().map(WireAppFrame::from).collect()
}

fn app_frames(frames: Vec<WireAppFrame>) -> Vec<AppFrame> {
    frames.into_iter().map(AppFrame::from).collect()
}

/// `proto10::PlayerState` holds an `Arc<str>` name, so it gets a plain
/// serializable twin for the zone RPC.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct WirePlayerState {
    id: u64,
    name: String,
    position: Vec3,
    velocity: Vec3,
    yaw: f32,
    pitch: f32,
    health: f32,
    armor: f32,
    weapon: u32,
    flags: u32,
    vehicle_id: u64,
    seat: u8,
    seq: u32,
    age_ms: u16,
    character_hash: u32,
    model: u64,
    level: u16,
    xp: u32,
}

impl From<PlayerState> for WirePlayerState {
    fn from(player: PlayerState) -> Self {
        Self {
            id: player.id,
            name: player.name.to_string(),
            position: player.position,
            velocity: player.velocity,
            yaw: player.yaw,
            pitch: player.pitch,
            health: player.health,
            armor: player.armor,
            weapon: player.weapon,
            flags: player.flags,
            vehicle_id: player.vehicle_id,
            seat: player.seat,
            seq: player.seq,
            age_ms: player.age_ms,
            character_hash: player.character_hash,
            model: player.model,
            level: player.level,
            xp: player.xp,
        }
    }
}

impl From<WirePlayerState> for PlayerState {
    fn from(player: WirePlayerState) -> Self {
        Self {
            id: player.id,
            name: player.name.into(),
            position: player.position,
            velocity: player.velocity,
            yaw: player.yaw,
            pitch: player.pitch,
            health: player.health,
            armor: player.armor,
            weapon: player.weapon,
            flags: player.flags,
            vehicle_id: player.vehicle_id,
            seat: player.seat,
            seq: player.seq,
            age_ms: player.age_ms,
            character_hash: player.character_hash,
            model: player.model,
            level: player.level,
            xp: player.xp,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct WireRawState {
    tick: u64,
    server_time_ms: u64,
    world: WorldSnapshot,
    players: Vec<WirePlayerState>,
    vehicles: Vec<VehicleSnapshot>,
    npcs: Vec<NpcSnapshot>,
}

impl From<RawState> for WireRawState {
    fn from(raw: RawState) -> Self {
        Self {
            tick: raw.tick,
            server_time_ms: raw.server_time_ms,
            world: raw.world,
            players: raw.players.into_iter().map(WirePlayerState::from).collect(),
            vehicles: raw.vehicles,
            npcs: raw.npcs,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RouteMove {
    player_id: u64,
    zone: ZoneId,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum ZoneRequest {
    Join {
        slot: u32,
        name: String,
        token: String,
    },
    Leave {
        player_id: u64,
    },
    Message {
        player_id: u64,
        data: Vec<u8>,
    },
    /// Client messages in arrival order, as the gateway's forwarder queued
    /// them for this zone. One reply carries every resulting frame and the
    /// route moves of the one rebalance after the batch.
    MessageBatch {
        items: Vec<(u64, Vec<u8>)>,
    },
    Welcome {
        player_id: u64,
    },
    RawState,
    PollEvents,
    /// Live handoff sent from the source zone to the target zone.
    Import {
        transfer: ZoneTransfer,
    },
    AdminPlayers,
    AdminCharacters,
    AdminKick {
        player_id: u64,
    },
    AdminBan {
        player_id: u64,
    },
}

impl ZoneRequest {
    /// Gateway connections serve clients; peer connections only move live
    /// handoff state and forward a leave to the target zone.
    fn allowed_for(&self, role: RpcRole) -> bool {
        match self {
            ZoneRequest::Import { .. } => role == RpcRole::Peer,
            ZoneRequest::Leave { .. } => true,
            ZoneRequest::Join { .. }
            | ZoneRequest::Message { .. }
            | ZoneRequest::MessageBatch { .. }
            | ZoneRequest::Welcome { .. }
            | ZoneRequest::RawState
            | ZoneRequest::PollEvents
            | ZoneRequest::AdminPlayers
            | ZoneRequest::AdminCharacters
            | ZoneRequest::AdminKick { .. }
            | ZoneRequest::AdminBan { .. } => role == RpcRole::Gateway,
        }
    }

    fn label(&self) -> &'static str {
        match self {
            ZoneRequest::Join { .. } => "join",
            ZoneRequest::Leave { .. } => "leave",
            ZoneRequest::Message { .. } => "message",
            ZoneRequest::MessageBatch { .. } => "message_batch",
            ZoneRequest::Welcome { .. } => "welcome",
            ZoneRequest::RawState => "raw_state",
            ZoneRequest::PollEvents => "poll_events",
            ZoneRequest::Import { .. } => "import",
            ZoneRequest::AdminPlayers => "admin_players",
            ZoneRequest::AdminCharacters => "admin_characters",
            ZoneRequest::AdminKick { .. } => "admin_kick",
            ZoneRequest::AdminBan { .. } => "admin_ban",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum ZoneReply {
    Joined {
        player_id: u64,
        name: String,
        welcome: Vec<u8>,
        frames: Vec<WireAppFrame>,
    },
    Ok {
        frames: Vec<WireAppFrame>,
    },
    MessageResult {
        frames: Vec<WireAppFrame>,
        moved: Vec<RouteMove>,
    },
    Welcome {
        bytes: Option<Vec<u8>>,
    },
    RawState {
        state: WireRawState,
    },
    Events {
        frames: Vec<WireAppFrame>,
        moved: Vec<RouteMove>,
    },
    Imported {
        player_ids: Vec<u64>,
    },
    AdminPlayers {
        players: Vec<PlayerAdminView>,
    },
    AdminCharacters {
        characters: Vec<CharacterRow>,
    },
    AdminResult {
        ok: bool,
    },
    Error {
        message: String,
    },
}

// ---------------------------------------------------------------------------
// TCP framing
// ---------------------------------------------------------------------------

fn invalid_data(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}

fn connect_stream(addr: SocketAddr, timeout: Duration) -> io::Result<TcpStream> {
    let stream = TcpStream::connect_timeout(&addr, timeout.min(Duration::from_secs(2)))?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout.max(Duration::from_millis(500))))?;
    Ok(stream)
}

type HmacSha256 = Hmac<Sha256>;

fn rpc_hmac(key: &[u8; RPC_KEY_LEN], parts: &[&[u8]]) -> [u8; 32] {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("HMAC accepts any key length");
    for part in parts {
        mac.update(part);
    }
    mac.finalize().into_bytes().into()
}

fn rpc_mac_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len() && bool::from(left.ct_eq(right))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RpcRole {
    Gateway,
    Peer,
}

impl RpcRole {
    fn byte(self) -> u8 {
        match self {
            RpcRole::Gateway => RPC_ROLE_GATEWAY,
            RpcRole::Peer => RPC_ROLE_PEER,
        }
    }

    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            RPC_ROLE_GATEWAY => Some(RpcRole::Gateway),
            RPC_ROLE_PEER => Some(RpcRole::Peer),
            _ => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            RpcRole::Gateway => "gateway",
            RpcRole::Peer => "peer",
        }
    }
}

fn rpc_auth_proof(
    key: &[u8; RPC_KEY_LEN],
    label: &[u8],
    role: RpcRole,
    server_nonce: &[u8; 32],
    client_nonce: &[u8; 32],
) -> [u8; 32] {
    rpc_hmac(key, &[label, &[role.byte()], server_nonce, client_nonce])
}

fn derive_rpc_keys(
    key: &[u8; RPC_KEY_LEN],
    role: RpcRole,
    server_nonce: &[u8; 32],
    client_nonce: &[u8; 32],
) -> ([u8; 32], [u8; 32]) {
    let request = rpc_hmac(
        key,
        &[RPC_LABEL_REQUEST_KEY, &[role.byte()], server_nonce, client_nonce],
    );
    let reply = rpc_hmac(
        key,
        &[RPC_LABEL_REPLY_KEY, &[role.byte()], server_nonce, client_nonce],
    );
    (request, reply)
}

fn rpc_frame_mac(key: &[u8; RPC_KEY_LEN], seq: u64, payload: &[u8]) -> [u8; 32] {
    rpc_hmac(
        key,
        &[
            RPC_LABEL_FRAME,
            &seq.to_be_bytes(),
            &(payload.len() as u32).to_be_bytes(),
            payload,
        ],
    )
}

fn random_nonce() -> io::Result<[u8; 32]> {
    let mut nonce = [0u8; 32];
    getrandom::fill(&mut nonce)
        .map_err(|error| io::Error::other(format!("random nonce failed: {error}")))?;
    Ok(nonce)
}

/// Authenticated, sequence-numbered RPC stream. `send_key` and `recv_key`
/// follow the connection direction: requests for gateway clients and peers,
/// replies for zones.
struct RpcStream {
    stream: TcpStream,
    role: RpcRole,
    send_key: [u8; RPC_KEY_LEN],
    recv_key: [u8; RPC_KEY_LEN],
    send_seq: u64,
    recv_seq: u64,
}

impl RpcStream {
    fn connect(mut stream: TcpStream, key: &[u8; RPC_KEY_LEN], role: RpcRole) -> io::Result<Self> {
        let mut challenge = [0u8; RPC_AUTH_CHALLENGE_LEN];
        stream.read_exact(&mut challenge)?;
        if challenge[..8] != RPC_AUTH_MAGIC || challenge[8] != RPC_AUTH_VERSION {
            return Err(invalid_data("bad zone RPC auth challenge"));
        }
        let server_nonce: [u8; 32] = challenge[9..41].try_into().expect("nonce length");
        let client_nonce = random_nonce()?;
        let proof = rpc_auth_proof(
            key,
            RPC_LABEL_CLIENT_AUTH,
            role,
            &server_nonce,
            &client_nonce,
        );
        let mut hello = [0u8; RPC_AUTH_CLIENT_LEN];
        hello[0] = role.byte();
        hello[1..33].copy_from_slice(&client_nonce);
        hello[33..65].copy_from_slice(&proof);
        stream.write_all(&hello)?;
        stream.flush()?;
        let mut reply = [0u8; RPC_AUTH_REPLY_LEN];
        stream.read_exact(&mut reply)?;
        if reply[0] != 1 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "zone RPC authentication rejected",
            ));
        }
        let expected = rpc_auth_proof(
            key,
            RPC_LABEL_SERVER_AUTH,
            role,
            &server_nonce,
            &client_nonce,
        );
        if !rpc_mac_eq(&reply[1..33], &expected) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "zone RPC server proof is invalid",
            ));
        }
        let (request_key, reply_key) = derive_rpc_keys(key, role, &server_nonce, &client_nonce);
        Ok(Self {
            stream,
            role,
            send_key: request_key,
            recv_key: reply_key,
            send_seq: 1,
            recv_seq: 1,
        })
    }

    fn accept(
        mut stream: TcpStream,
        gateway_key: &[u8; RPC_KEY_LEN],
        peer_key: &[u8; RPC_KEY_LEN],
    ) -> io::Result<Self> {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
        let server_nonce = random_nonce()?;
        let mut challenge = [0u8; RPC_AUTH_CHALLENGE_LEN];
        challenge[..8].copy_from_slice(&RPC_AUTH_MAGIC);
        challenge[8] = RPC_AUTH_VERSION;
        challenge[9..41].copy_from_slice(&server_nonce);
        stream.write_all(&challenge)?;
        stream.flush()?;
        let mut hello = [0u8; RPC_AUTH_CLIENT_LEN];
        stream.read_exact(&mut hello)?;
        let Some(role) = RpcRole::from_byte(hello[0]) else {
            let _ = stream.write_all(&[0u8; RPC_AUTH_REPLY_LEN]);
            let _ = stream.flush();
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "zone RPC role is invalid",
            ));
        };
        let client_nonce: [u8; 32] = hello[1..33].try_into().expect("nonce length");
        let key = match role {
            RpcRole::Gateway => gateway_key,
            RpcRole::Peer => peer_key,
        };
        let expected = rpc_auth_proof(
            key,
            RPC_LABEL_CLIENT_AUTH,
            role,
            &server_nonce,
            &client_nonce,
        );
        if !rpc_mac_eq(&hello[33..65], &expected) {
            let _ = stream.write_all(&[0u8; RPC_AUTH_REPLY_LEN]);
            let _ = stream.flush();
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "zone RPC client proof is invalid",
            ));
        }
        let server_proof = rpc_auth_proof(
            key,
            RPC_LABEL_SERVER_AUTH,
            role,
            &server_nonce,
            &client_nonce,
        );
        let mut reply = [0u8; RPC_AUTH_REPLY_LEN];
        reply[0] = 1;
        reply[1..33].copy_from_slice(&server_proof);
        stream.write_all(&reply)?;
        stream.flush()?;
        let (request_key, reply_key) = derive_rpc_keys(key, role, &server_nonce, &client_nonce);
        Ok(Self {
            stream,
            role,
            send_key: reply_key,
            recv_key: request_key,
            send_seq: 1,
            recv_seq: 1,
        })
    }

    fn role(&self) -> RpcRole {
        self.role
    }

    fn write_payload(&mut self, payload: &[u8]) -> io::Result<()> {
        if payload.len() > MAX_RPC_BYTES {
            return Err(invalid_data("zone RPC payload is too large"));
        }
        let seq = self.send_seq;
        let mut header = [0u8; RPC_HEADER_LEN];
        header[..4].copy_from_slice(&RPC_MAGIC);
        header[4] = RPC_VERSION;
        header[5..9].copy_from_slice(&(payload.len() as u32).to_be_bytes());
        header[9..17].copy_from_slice(&seq.to_be_bytes());
        let mac = rpc_frame_mac(&self.send_key, seq, payload);
        header[17..17 + RPC_FRAME_MAC_LEN].copy_from_slice(&mac);
        self.stream.write_all(&header)?;
        self.stream.write_all(payload)?;
        self.stream.flush()?;
        self.send_seq = seq
            .checked_add(1)
            .ok_or_else(|| io::Error::other("zone RPC sequence exhausted"))?;
        Ok(())
    }

    /// Reads bytes that continue a frame after its first byte. A timeout here
    /// must close the connection: the stream is no longer at a frame boundary.
    fn read_frame_rest(stream: &mut TcpStream, buf: &mut [u8]) -> io::Result<()> {
        let mut filled = 0;
        while filled < buf.len() {
            match stream.read(&mut buf[filled..]) {
                Ok(0) => return Err(invalid_data("zone RPC connection closed inside a frame")),
                Ok(read) => filled += read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Err(invalid_data("zone RPC frame timed out after it started"));
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn read_payload(&mut self) -> io::Result<Option<Vec<u8>>> {
        let mut first = [0u8; 1];
        loop {
            match self.stream.read(&mut first) {
                Ok(0) => return Ok(None),
                Ok(_) => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        let mut header = [0u8; RPC_HEADER_LEN];
        header[0] = first[0];
        Self::read_frame_rest(&mut self.stream, &mut header[1..])?;
        if header[..4] != RPC_MAGIC || header[4] != RPC_VERSION {
            return Err(invalid_data("bad zone RPC header"));
        }
        let seq = u64::from_be_bytes(header[9..17].try_into().expect("sequence length"));
        if seq != self.recv_seq {
            return Err(invalid_data("unexpected zone RPC sequence"));
        }
        let len = u32::from_be_bytes(header[5..9].try_into().expect("length field")) as usize;
        if len > MAX_RPC_BYTES {
            return Err(invalid_data("zone RPC payload is too large"));
        }
        let mut payload = vec![0u8; len];
        Self::read_frame_rest(&mut self.stream, &mut payload)?;
        let expected = rpc_frame_mac(&self.recv_key, seq, &payload);
        if !rpc_mac_eq(&header[17..17 + RPC_FRAME_MAC_LEN], &expected) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "zone RPC frame authentication failed",
            ));
        }
        self.recv_seq = seq
            .checked_add(1)
            .ok_or_else(|| io::Error::other("zone RPC sequence exhausted"))?;
        Ok(Some(payload))
    }

    fn write_request(&mut self, request: &ZoneRequest) -> io::Result<()> {
        let payload = bincode::serialize(request).map_err(invalid_data)?;
        self.write_payload(&payload)
    }

    fn read_request(&mut self) -> io::Result<Option<ZoneRequest>> {
        match self.read_payload()? {
            Some(payload) => Ok(Some(bincode::deserialize(&payload).map_err(invalid_data)?)),
            None => Ok(None),
        }
    }

    fn write_reply(&mut self, reply: &ZoneReply) -> io::Result<()> {
        let payload = bincode::serialize(reply).map_err(invalid_data)?;
        self.write_payload(&payload)
    }

    fn read_reply(&mut self) -> io::Result<ZoneReply> {
        match self.read_payload()? {
            Some(payload) => bincode::deserialize(&payload).map_err(invalid_data),
            None => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "zone RPC connection closed",
            )),
        }
    }
}

fn connect_rpc(
    addr: SocketAddr,
    timeout: Duration,
    key: &[u8; RPC_KEY_LEN],
    role: RpcRole,
) -> io::Result<RpcStream> {
    let stream = connect_stream(addr, timeout)?;
    RpcStream::connect(stream, key, role)
}

/// One request on a fresh connection. Used for zone-to-zone handoffs so a
/// zone's gateway connection can stay busy with snapshots.
fn rpc_once(
    addr: SocketAddr,
    key: &[u8; RPC_KEY_LEN],
    request: &ZoneRequest,
) -> Result<ZoneReply, String> {
    let mut stream = connect_rpc(addr, Duration::from_secs(5), key, RpcRole::Peer)
        .map_err(|error| error.to_string())?;
    stream
        .write_request(request)
        .map_err(|error| error.to_string())?;
    stream.read_reply().map_err(|error| error.to_string())
}

/// Persistent gateway-to-zone connection. Reconnects once when the old stream
/// closed, because a zone may restart.
struct ZoneLink {
    addr: SocketAddr,
    timeout: Duration,
    secret: [u8; RPC_KEY_LEN],
    stream: Mutex<Option<RpcStream>>,
}

impl ZoneLink {
    /// Gateway request link: short enough that one unreachable zone cannot
    /// hold the packet loop for long.
    fn new(addr: SocketAddr, secret: [u8; RPC_KEY_LEN]) -> Self {
        Self {
            addr,
            timeout: Duration::from_millis(500),
            secret,
            stream: Mutex::new(None),
        }
    }

    /// Message forwarder link. It is off the packet loop, so a batch may take
    /// longer (a zone busy with a join ramp and handoffs answered a 5,875
    /// message batch in 0.9 s); the poller, not this link, decides health.
    fn forwarder(addr: SocketAddr, secret: [u8; RPC_KEY_LEN]) -> Self {
        Self {
            addr,
            timeout: Duration::from_secs(3),
            secret,
            stream: Mutex::new(None),
        }
    }

    /// Dedicated background poll link. It must fail fast so the health flag
    /// clears before a message waits on a dead zone.
    fn poller(addr: SocketAddr, secret: [u8; RPC_KEY_LEN]) -> Self {
        Self {
            addr,
            timeout: Duration::from_millis(750),
            secret,
            stream: Mutex::new(None),
        }
    }

    fn request(&self, request: &ZoneRequest) -> Result<ZoneReply, String> {
        let mut guard = self.stream.lock();
        let mut last_error = String::new();
        for attempt in 0..2 {
            if guard.is_none() {
                match connect_rpc(self.addr, self.timeout, &self.secret, RpcRole::Gateway) {
                    Ok(stream) => *guard = Some(stream),
                    Err(error) => {
                        last_error = error.to_string();
                        if attempt == 1 || error.kind() == io::ErrorKind::PermissionDenied {
                            break;
                        }
                        continue;
                    }
                }
            }
            let stream = guard.as_mut().expect("zone stream was just connected");
            let result = stream.write_request(request).and_then(|_| stream.read_reply());
            match result {
                Ok(reply) => return Ok(reply),
                Err(error) => {
                    last_error = error.to_string();
                    *guard = None;
                }
            }
        }
        Err(format!("zone at {}: {last_error}", self.addr))
    }
}

fn load_rpc_key(path: &Path, what: &str) -> Result<[u8; RPC_KEY_LEN]> {
    let bytes = std::fs::read(path)
        .with_context(|| format!("read {what} RPC key {}", path.display()))?;
    if bytes.len() == RPC_KEY_LEN {
        return Ok(bytes.try_into().expect("key length checked"));
    }
    let hex: Vec<u8> = bytes
        .iter()
        .copied()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    if hex.len() == RPC_KEY_LEN * 2 {
        let nibble = |byte: u8| -> Option<u8> {
            match byte {
                b'0'..=b'9' => Some(byte - b'0'),
                b'a'..=b'f' => Some(byte - b'a' + 10),
                b'A'..=b'F' => Some(byte - b'A' + 10),
                _ => None,
            }
        };
        let mut key = [0u8; RPC_KEY_LEN];
        for (index, slot) in key.iter_mut().enumerate() {
            let high = nibble(hex[index * 2]);
            let low = nibble(hex[index * 2 + 1]);
            match (high, low) {
                (Some(high), Some(low)) => *slot = (high << 4) | low,
                _ => bail!("{what} RPC key {} contains non-hex characters", path.display()),
            }
        }
        return Ok(key);
    }
    bail!(
        "{what} RPC key {} must be 32 raw bytes or 64 hex characters",
        path.display()
    );
}

/// Create shared RPC key files for `pnet-server gateway` and zones.
pub fn run_cluster_keygen(out: &Path) -> Result<()> {
    std::fs::create_dir_all(out).with_context(|| format!("create {}", out.display()))?;
    let files = [("rpc-gateway.key", "gateway"), ("rpc-peer.key", "peer")];
    for (name, label) in files {
        let path = out.join(name);
        if path.exists() {
            bail!(
                "{label} RPC key {} already exists; remove it to replace it",
                path.display()
            );
        }
    }
    for (name, label) in files {
        let path = out.join(name);
        let mut key = [0u8; RPC_KEY_LEN];
        getrandom::fill(&mut key).context("generate cluster RPC key")?;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&path)
            .with_context(|| format!("create {label} RPC key {}", path.display()))?;
        file.write_all(&key)
            .with_context(|| format!("write {}", path.display()))?;
        file.sync_all()
            .with_context(|| format!("sync {}", path.display()))?;
        println!("{label} key: {}", path.display());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Zone process
// ---------------------------------------------------------------------------

struct ZoneContext {
    zone_id: ZoneId,
    map: ZoneMap,
    peers: HashMap<ZoneId, SocketAddr>,
    core: Arc<Mutex<Core>>,
    backend: Arc<PraetorBackend>,
    names: Mutex<HashMap<u64, Arc<str>>>,
    events: Mutex<Vec<WireAppFrame>>,
    /// Route moves waiting for the next gateway poll (from periodic
    /// reconciliation or a message reply).
    moved: Mutex<Vec<RouteMove>>,
    /// Handoffs whose Import reply was lost. If the player leaves before the
    /// next retry, the source forwards the Leave to the target so no duplicate
    /// player remains there.
    uncertain: Mutex<HashMap<u64, Vec<ZoneId>>>,
    /// Last zone this source handed each player to. If a disconnect arrives
    /// before the gateway has applied the moved route, the source forwards the
    /// Leave there so that zone does not keep a ghost.
    last_handoff: Mutex<HashMap<u64, ZoneId>>,
    /// Serialises border handoffs out of this zone.
    handoff: Mutex<()>,
    /// Shared key for gateway-role connections.
    gateway_key: [u8; RPC_KEY_LEN],
    /// Shared key for trusted peer-zone connections.
    peer_key: [u8; RPC_KEY_LEN],
}

impl ZoneContext {
    fn new(
        zone_id: ZoneId,
        map: ZoneMap,
        peers: HashMap<ZoneId, SocketAddr>,
        core: Arc<Mutex<Core>>,
        backend: Arc<PraetorBackend>,
        gateway_key: [u8; RPC_KEY_LEN],
        peer_key: [u8; RPC_KEY_LEN],
    ) -> Self {
        Self {
            zone_id,
            map,
            peers,
            core,
            backend,
            gateway_key,
            peer_key,
            names: Mutex::new(HashMap::new()),
            events: Mutex::new(Vec::new()),
            moved: Mutex::new(Vec::new()),
            uncertain: Mutex::new(HashMap::new()),
            last_handoff: Mutex::new(HashMap::new()),
            handoff: Mutex::new(()),
        }
    }

    fn take_moved(&self) -> Vec<RouteMove> {
        std::mem::take(&mut *self.moved.lock())
    }

    fn clear_uncertain(&self, ids: &[u64]) {
        let mut uncertain = self.uncertain.lock();
        for id in ids {
            uncertain.remove(id);
        }
    }

    fn remember_uncertain(&self, ids: &[u64], target: ZoneId) {
        let mut uncertain = self.uncertain.lock();
        for id in ids {
            let targets = uncertain.entry(*id).or_default();
            if !targets.contains(&target) {
                targets.push(target);
            }
        }
    }

    fn take_uncertain(&self, player_id: u64) -> Vec<ZoneId> {
        self.uncertain
            .lock()
            .remove(&player_id)
            .unwrap_or_default()
    }

    fn clear_last_handoff(&self, ids: &[u64]) {
        let mut handoff = self.last_handoff.lock();
        for id in ids {
            handoff.remove(id);
        }
    }

    fn take_last_handoff(&self, player_id: u64) -> Option<ZoneId> {
        self.last_handoff.lock().remove(&player_id)
    }

    fn push_frames(&self, frames: Vec<AppFrame>) {
        if frames.is_empty() {
            return;
        }
        let mut events = self.events.lock();
        const MAX_QUEUED_FRAMES: usize = 4096;
        if events.len() + frames.len() > MAX_QUEUED_FRAMES {
            let drop = events.len() + frames.len() - MAX_QUEUED_FRAMES;
            let current = events.len();
            events.drain(..drop.min(current));
        }
        events.extend(frames.into_iter().map(WireAppFrame::from));
    }

    fn take_events(&self) -> Vec<WireAppFrame> {
        std::mem::take(&mut *self.events.lock())
    }

    /// Move every player whose anchor is outside this zone's rectangle to the
    /// zone that owns the anchor. Vehicle occupants move together with the
    /// vehicle. New owner routes are queued in `moved` for the gateway.
    fn rebalance(&self) {
        let _handoff = self.handoff.lock();
        let mut handled: HashSet<u64> = HashSet::new();
        for _round in 0..8 {
            let crossings: Vec<(u64, ZoneId)> = {
                let core = self.core.lock();
                core.zone_anchors()
                    .into_iter()
                    .filter_map(|(player_id, position)| {
                        if handled.contains(&player_id) {
                            return None;
                        }
                        match self.map.owner_at(position.x, position.y) {
                            Some(zone) if zone != self.zone_id => Some((player_id, zone)),
                            _ => None,
                        }
                    })
                    .collect()
            };
            if crossings.is_empty() {
                break;
            }
            let mut progress = false;
            for (player_id, target_zone) in crossings {
                if handled.contains(&player_id) {
                    continue;
                }
                let Some(addr) = self.peers.get(&target_zone).copied() else {
                    warn!(
                        zone = %self.zone_id,
                        player = player_id,
                        target = %target_zone,
                        "missing peer endpoint for zone handoff"
                    );
                    handled.insert(player_id);
                    continue;
                };
                let Some(transfer) = self.core.lock().export_zone_transfer(player_id) else {
                    handled.insert(player_id);
                    continue;
                };
                let transfer_ids: Vec<u64> =
                    transfer.players.iter().map(|p| p.profile.id).collect();
                let request = ZoneRequest::Import {
                    transfer: transfer.clone(),
                };
                let committed = match rpc_once(addr, &self.peer_key, &request) {
                    Ok(ZoneReply::Imported { player_ids }) => {
                        let removed = self.core.lock().remove_zone_transfer(&transfer);
                        self.clear_uncertain(&transfer_ids);
                        {
                            let mut last = self.last_handoff.lock();
                            for id in &transfer_ids {
                                last.insert(*id, target_zone);
                            }
                        }
                        let mut pending = self.moved.lock();
                        for id in &transfer_ids {
                            handled.insert(*id);
                            pending.push(RouteMove {
                                player_id: *id,
                                zone: target_zone,
                            });
                        }
                        info!(
                            from = %self.zone_id,
                            to = %target_zone,
                            players = player_ids.len(),
                            vehicles = transfer.vehicles.len(),
                            removed,
                            "zone handoff committed"
                        );
                        true
                    }
                    Ok(ZoneReply::Error { message }) => {
                        warn!(
                            zone = %self.zone_id,
                            player = player_id,
                            target = %target_zone,
                            "zone handoff rejected: {message}"
                        );
                        false
                    }
                    Ok(other) => {
                        warn!(
                            zone = %self.zone_id,
                            player = player_id,
                            target = %target_zone,
                            "unexpected handoff reply: {other:?}"
                        );
                        self.remember_uncertain(&transfer_ids, target_zone);
                        false
                    }
                    Err(error) => {
                        warn!(
                            zone = %self.zone_id,
                            player = player_id,
                            target = %target_zone,
                            "zone handoff failed: {error}"
                        );
                        self.remember_uncertain(&transfer_ids, target_zone);
                        false
                    }
                };
                if committed {
                    progress = true;
                } else {
                    for id in transfer_ids {
                        handled.insert(id);
                    }
                }
            }
            if !progress {
                break;
            }
        }
    }
}

fn handle_zone_request(ctx: &ZoneContext, request: ZoneRequest) -> ZoneReply {
    match request {
        ZoneRequest::Join { slot, name, token } => match ctx.backend.join(slot, &name, &token) {
            Ok(ticket) => ZoneReply::Joined {
                player_id: ticket.player_id,
                name: ticket.name,
                welcome: ticket.welcome,
                frames: wire_frames(ticket.frames),
            },
            Err(message) => ZoneReply::Error { message },
        },
        ZoneRequest::Leave { player_id } => {
            // Wait for an in-flight outbound handoff to finish, so the leave
            // sees its committed target and can forward to it when needed.
            let (frames, targets) = {
                let _handoff = ctx.handoff.lock();
                let frames = wire_frames(ctx.backend.leave(player_id));
                let mut targets = ctx.take_uncertain(player_id);
                if let Some(last) = ctx.take_last_handoff(player_id) {
                    if last != ctx.zone_id && !targets.contains(&last) {
                        targets.push(last);
                    }
                }
                (frames, targets)
            };
            for target in targets {
                match ctx.peers.get(&target).copied() {
                    Some(addr) => {
                        if let Err(error) =
                            rpc_once(addr, &ctx.peer_key, &ZoneRequest::Leave { player_id })
                        {
                            warn!(
                                zone = %ctx.zone_id,
                                player = player_id,
                                target = %target,
                                "forwarded leave failed: {error}"
                            );
                            ctx.remember_uncertain(&[player_id], target);
                        }
                    }
                    None => {
                        warn!(
                            zone = %ctx.zone_id,
                            target = %target,
                            "missing peer for forwarded leave"
                        );
                        ctx.remember_uncertain(&[player_id], target);
                    }
                }
            }
            ZoneReply::Ok { frames }
        }
        ZoneRequest::Message { player_id, data } => {
            let frames = wire_frames(ctx.backend.message(player_id, &data));
            ctx.rebalance();
            let moved = ctx.take_moved();
            ZoneReply::MessageResult { frames, moved }
        }
        ZoneRequest::MessageBatch { items } => {
            // One rebalance per batch, not per message: a rebalance walks every
            // player of the zone, so per message it grew with players squared.
            let mut frames = Vec::new();
            for (player_id, data) in items {
                frames.extend(wire_frames(ctx.backend.message(player_id, &data)));
            }
            ctx.rebalance();
            let moved = ctx.take_moved();
            ZoneReply::MessageResult { frames, moved }
        }
        ZoneRequest::Welcome { player_id } => ZoneReply::Welcome {
            bytes: ctx.backend.welcome(player_id),
        },
        ZoneRequest::RawState => {
            let mut names = ctx.names.lock();
            let raw = ctx.core.lock().raw_state(&mut names);
            drop(names);
            ZoneReply::RawState {
                state: WireRawState::from(raw),
            }
        }
        ZoneRequest::PollEvents => ZoneReply::Events {
            frames: ctx.take_events(),
            moved: ctx.take_moved(),
        },
        ZoneRequest::Import { transfer } => {
            // Never wait for another zone's outbound handoff while holding our
            // own lock: two zones handing off in opposite directions would
            // deadlock. The source retries on the next tick or message.
            let Some(_handoff) = ctx.handoff.try_lock() else {
                return ZoneReply::Error {
                    message: "zone handoff busy".into(),
                };
            };
            match ctx.core.lock().import_zone_transfer(transfer) {
                Ok(player_ids) => {
                    ctx.clear_last_handoff(&player_ids);
                    ZoneReply::Imported { player_ids }
                }
                Err(message) => ZoneReply::Error { message },
            }
        }
        ZoneRequest::AdminPlayers => ZoneReply::AdminPlayers {
            players: ctx.core.lock().players_view(),
        },
        ZoneRequest::AdminCharacters => match ctx
            .core
            .lock()
            .character_rows(GATEWAY_ADMIN_CHARACTER_LIMIT)
        {
            Ok(characters) => ZoneReply::AdminCharacters { characters },
            Err(message) => ZoneReply::Error { message },
        },
        ZoneRequest::AdminKick { player_id } => ZoneReply::AdminResult {
            ok: ctx.core.lock().admin_kick(player_id),
        },
        ZoneRequest::AdminBan { player_id } => ZoneReply::AdminResult {
            ok: ctx.core.lock().admin_ban(player_id),
        },
    }
}

fn handle_zone_connection(stream: TcpStream, ctx: Arc<ZoneContext>, stop: Arc<AtomicBool>) {
    let mut conn = match RpcStream::accept(stream, &ctx.gateway_key, &ctx.peer_key) {
        Ok(conn) => conn,
        Err(error) => {
            if error.kind() == io::ErrorKind::PermissionDenied {
                warn!(zone = %ctx.zone_id, "zone RPC authentication rejected: {error}");
            } else {
                debug!(zone = %ctx.zone_id, "zone RPC handshake failed: {error}");
            }
            return;
        }
    };
    let _ = conn.stream.set_nonblocking(false);
    let _ = conn.stream.set_nodelay(true);
    // Wake often enough to notice shutdown, so a late Leave is finished before
    // the zone saves characters and closes the store.
    let _ = conn.stream.set_read_timeout(Some(Duration::from_millis(200)));
    let _ = conn.stream.set_write_timeout(Some(Duration::from_secs(10)));
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let role = conn.role();
        match conn.read_request() {
            Ok(Some(request)) => {
                let request_name = request.label();
                let reply = if request.allowed_for(role) {
                    handle_zone_request(&ctx, request)
                } else {
                    warn!(
                        zone = %ctx.zone_id,
                        role = role.label(),
                        request = request_name,
                        "zone RPC request is not allowed for this role"
                    );
                    ZoneReply::Error {
                        message: format!(
                            "zone RPC role {} is not allowed to use {request_name}",
                            role.label()
                        ),
                    }
                };
                if conn.write_reply(&reply).is_err() {
                    break;
                }
            }
            Ok(None) => break,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(_) => break,
        }
    }
}

fn spawn_zone_tick(ctx: Arc<ZoneContext>, stop: Arc<AtomicBool>) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut last_periodic = Instant::now();
        let mut last_reconcile = Instant::now();
        // Offset each zone's reconciliation so opposite border crossings do
        // not always retry in lockstep.
        let reconcile_every = Duration::from_millis(250 + (ctx.zone_id.0 as u64 % 7) * 23);
        while !stop.load(Ordering::Relaxed) {
            let frames = ctx.backend.tick();
            ctx.push_frames(frames);
            if last_periodic.elapsed() >= Duration::from_millis(100) {
                last_periodic = Instant::now();
                let frames = ctx.backend.periodic();
                ctx.push_frames(frames);
            }
            // Retry a handoff whose reply was lost even when the player stops
            // sending messages after crossing the border.
            if last_reconcile.elapsed() >= reconcile_every {
                last_reconcile = Instant::now();
                ctx.rebalance();
            }
            thread::sleep(Duration::from_millis(ZONE_TICK_MS));
        }
    })
}

pub fn run_zone(args: ZoneArgs) -> Result<()> {
    let map = parse_map(&args.zones)?;
    let zone_id = ZoneId(args.id);
    if !map.contains_zone(zone_id) {
        bail!("zone {} is missing from --map", args.id);
    }
    let peers = parse_endpoints(&args.peers)?;
    for zone in map.zones() {
        if zone != zone_id && !peers.contains_key(&zone) {
            bail!("missing --peer endpoint for zone {zone}");
        }
    }
    let cluster_id = args.cluster_id.trim().trim_matches('/').to_string();
    if cluster_id.is_empty()
        || cluster_id.chars().count() > 63
        || cluster_id
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        bail!(
            "--cluster-id must be 1 to 63 characters without whitespace or control characters"
        );
    }
    let gateway_key = load_rpc_key(&args.gateway_key, "gateway")?;
    let peer_key = load_rpc_key(&args.peer_key, "peer")?;
    if gateway_key == peer_key {
        bail!("--gateway-key and --peer-key must be different keys");
    }

    let mut initial_core = Core::new(format!("zone-{}", args.id), args.starting_balance);
    initial_core.set_admins(&args.admins);
    initial_core.set_zone_id(zone_id);
    // Parked vehicles stay in their zone while their owner is in another
    // zone. Normal claimed-vehicle idle cleanup still applies after 10
    // minutes; the 30-second missing-owner sweep would delete a parked car
    // as soon as its owner walks across a border.
    initial_core.set_vehicle_orphan_ms(u64::MAX / 4);
    initial_core
        .load_progression(&args.progression)
        .map_err(|error| anyhow::anyhow!("could not load progression: {error}"))?;

    let mut auth_db: Option<database::Database> = None;
    let mut auth_cache: Option<Arc<Mutex<auth::SessionCache>>> = None;
    if let Some(url) = crate::database_url_from(args.database_url.clone()) {
        let scope = format!("zone {zone_id} account database");
        let (database, cache) = crate::connect_account_store(&url, &mut initial_core, &scope)?;
        auth_db = Some(database);
        auth_cache = Some(cache);
    } else {
        info!(
            zone = %zone_id,
            progression = %args.progression.display(),
            "character database not configured; using progression file"
        );
    }

    let core = Arc::new(Mutex::new(initial_core));
    let cluster_group = format!("{cluster_id}/");
    let shard_sync = match (&auth_db, &auth_cache) {
        (Some(database), Some(sessions)) => Some(shard_sync::ShardSync::start_grouped(
            database.clone(),
            core.clone(),
            sessions.clone(),
            format!("{cluster_group}zone-{}", args.id),
            Some(cluster_group.clone()),
        )?),
        _ => None,
    };
    let admin_token = crate::env_token(&[
        "PRAETOR_SERVER_TOKEN",
        "PRAETOR_ADMIN_TOKEN",
        "EAGLE_EYE_SERVER_TOKEN",
        "EAGLE_EYE_ADMIN_TOKEN",
    ]);
    if args.no_admin && args.admin_port.is_some() {
        bail!("--no-admin cannot be used with --admin-port");
    }
    if auth_db.is_some() && admin_token.is_none() && !args.no_admin {
        bail!("accounts need the admin API for logins; set PRAETOR_SERVER_TOKEN");
    }
    let admin_port = if args.no_admin {
        None
    } else {
        args.admin_port.or_else(|| {
            admin_token
                .as_ref()
                .map(|_| 39002u16.saturating_add(args.id.saturating_sub(1)))
        })
    };
    if let Some(port) = admin_port {
        let token = admin_token
            .context("--admin-port needs PRAETOR_SERVER_TOKEN (the admin token)")?;
        if !args.admin_bind.parse::<IpAddr>()?.is_loopback() {
            bail!("admin API must bind to a loopback address");
        }
        admin::start(
            core.clone(),
            admin::AdminConfig {
                bind: args.admin_bind.clone(),
                port,
                token,
                audit_path: args.audit_log.clone(),
            },
            auth_db,
            auth_cache.clone(),
        )
        .with_context(|| format!("start zone {} admin API on port {port}", args.id))?;
    } else if args.no_admin {
        info!(zone = %zone_id, "zone admin HTTP API disabled by --no-admin");
    } else {
        warn!(
            zone = %zone_id,
            "PRAETOR_SERVER_TOKEN is not set; zone admin HTTP API disabled"
        );
    }
    let backend = Arc::new(PraetorBackend::new(core.clone(), auth_cache, &[], 60.0));
    let ctx = Arc::new(ZoneContext::new(
        zone_id,
        map,
        peers,
        core.clone(),
        backend.clone(),
        gateway_key,
        peer_key,
    ));

    let listener = TcpListener::bind((args.bind.as_str(), args.port))
        .with_context(|| format!("bind zone {} RPC on {}:{}", args.id, args.bind, args.port))?;
    listener.set_nonblocking(true)?;
    let local = listener.local_addr()?;
    info!(zone = %zone_id, "zone listening on {local}");

    let stop = Arc::new(AtomicBool::new(false));
    let tick = spawn_zone_tick(ctx.clone(), stop.clone());
    let deadline = (args.seconds > 0).then(|| Instant::now() + Duration::from_secs(args.seconds));
    let mut fatal: Option<io::Error> = None;
    let mut handlers: Vec<JoinHandle<()>> = Vec::new();

    loop {
        if stop.load(Ordering::Relaxed) || deadline.is_some_and(|end| Instant::now() >= end) {
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                handlers.retain(|handle| !handle.is_finished());
                if handlers.len() >= MAX_ZONE_RPC_CONNECTIONS {
                    debug!(
                        zone = %zone_id,
                        "zone RPC connection limit reached; dropping connection"
                    );
                    drop(stream);
                    continue;
                }
                let ctx = ctx.clone();
                let stop = stop.clone();
                handlers.push(thread::spawn(move || {
                    handle_zone_connection(stream, ctx, stop)
                }));
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => {
                stop.store(true, Ordering::Relaxed);
                fatal = Some(error);
                break;
            }
        }
    }
    stop.store(true, Ordering::Relaxed);
    let _ = tick.join();
    for handle in handlers {
        let _ = handle.join();
    }
    backend.shutdown();
    if let Some(sync) = shard_sync {
        sync.stop();
    }
    if let Some(error) = fatal {
        return Err(error).context("zone RPC accept");
    }
    if !args.quiet {
        info!(zone = %zone_id, "zone stopped");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Gateway backend
// ---------------------------------------------------------------------------

/// Merge all zone RawStates into one frame input. An id that briefly exists
/// in two zones during a handoff is taken from the zone named by the live
/// gateway route; duplicate NPCs keep the first copy.
fn merge_raw_states(
    states: Vec<(ZoneId, WireRawState)>,
    routes: &HashMap<u64, ZoneId>,
) -> RawState {
    let mut tick = 0u64;
    let mut server_time_ms = 0u64;
    let mut world: Option<WorldSnapshot> = None;
    let mut players: HashMap<u64, WirePlayerState> = HashMap::new();
    let mut vehicles: HashMap<u64, VehicleSnapshot> = HashMap::new();
    let mut npcs: HashMap<u32, NpcSnapshot> = HashMap::new();
    for (zone_id, state) in states {
        tick = tick.max(state.tick);
        server_time_ms = server_time_ms.max(state.server_time_ms);
        if world.is_none() {
            world = Some(state.world);
        }
        for player in state.players {
            let preferred = routes.get(&player.id) == Some(&zone_id);
            if players.contains_key(&player.id) && !preferred {
                continue;
            }
            players.insert(player.id, player);
        }
        for vehicle in state.vehicles {
            let preferred = routes.get(&vehicle.owner) == Some(&zone_id);
            if vehicles.contains_key(&vehicle.id) && !preferred {
                continue;
            }
            vehicles.insert(vehicle.id, vehicle);
        }
        for npc in state.npcs {
            npcs.entry(npc.id).or_insert(npc);
        }
    }
    let mut players: Vec<PlayerState> = players.into_values().map(PlayerState::from).collect();
    players.sort_by_key(|player| player.id);
    let mut vehicles: Vec<VehicleSnapshot> = vehicles.into_values().collect();
    vehicles.sort_by_key(|vehicle| vehicle.id);
    let mut npcs: Vec<NpcSnapshot> = npcs.into_values().collect();
    npcs.sort_by_key(|npc| npc.id);
    RawState {
        tick,
        server_time_ms,
        world: world.unwrap_or_default(),
        players,
        vehicles,
        npcs,
    }
}

/// Cached state and events for one zone. A dedicated poller thread refreshes
/// it so the gateway packet loop never waits on a zone for snapshots or ticks.
struct ZoneCache {
    state: Mutex<Option<WireRawState>>,
    /// Bumped (shared by every zone of the gateway) each time a poll brings a new state, so the merged view is rebuilt
    /// only then.
    generation: Arc<AtomicU64>,
    events: Mutex<Vec<WireAppFrame>>,
    moved: Mutex<Vec<RouteMove>>,
    /// Leaves waiting for a zone that was down or timed out. The poller sends
    /// them when the zone answers again, so the zone does not keep a ghost.
    pending_leaves: Mutex<Vec<u64>>,
    healthy: AtomicBool,
    /// Frames dropped because the gateway's tick did not take them in time.
    dropped_frames: AtomicU64,
}

impl ZoneCache {
    fn new(generation: Arc<AtomicU64>) -> Self {
        Self {
            state: Mutex::new(None),
            generation,
            events: Mutex::new(Vec::new()),
            moved: Mutex::new(Vec::new()),
            pending_leaves: Mutex::new(Vec::new()),
            healthy: AtomicBool::new(true),
            dropped_frames: AtomicU64::new(0),
        }
    }

    fn push_events(&self, frames: Vec<WireAppFrame>) {
        if frames.is_empty() {
            return;
        }
        let mut events = self.events.lock();
        // Message replies come through here too since the batched forwarder.
        const MAX_QUEUED_FRAMES: usize = 16_384;
        if events.len() + frames.len() > MAX_QUEUED_FRAMES {
            let drop = events.len() + frames.len() - MAX_QUEUED_FRAMES;
            let current = events.len();
            events.drain(..drop.min(current));
            self.dropped_frames
                .fetch_add(drop.min(current) as u64, Ordering::Relaxed);
        }
        events.extend(frames);
    }

    fn take_events(&self) -> Vec<WireAppFrame> {
        std::mem::take(&mut *self.events.lock())
    }

    fn push_poll(&self, frames: Vec<WireAppFrame>, moved: Vec<RouteMove>) {
        self.push_events(frames);
        if !moved.is_empty() {
            self.moved.lock().extend(moved);
        }
    }

    fn take_moved(&self) -> Vec<RouteMove> {
        std::mem::take(&mut *self.moved.lock())
    }

    fn enqueue_leave(&self, player_id: u64) {
        let mut leaves = self.pending_leaves.lock();
        if !leaves.contains(&player_id) {
            leaves.push(player_id);
        }
    }
}

/// Client messages waiting for one zone. The gateway's packet loop only pushes
/// here; the zone's forwarder thread sends them as `MessageBatch` requests.
struct MessageQueue {
    items: Mutex<VecDeque<(u64, Vec<u8>)>>,
    ready: Condvar,
    dropped: AtomicU64,
    peak: AtomicU64,
}

/// Most messages queued for one zone before new ones are dropped (counted and
/// logged). About ten seconds of 8,000 players at 10 Hz each.
const MAX_QUEUED_MESSAGES: usize = 800_000;
/// Most messages, and payload bytes, in one batch request.
const MAX_BATCH_MESSAGES: usize = 8_192;
const MAX_BATCH_BYTES: usize = 4 * 1024 * 1024;

impl MessageQueue {
    fn new() -> Self {
        Self {
            items: Mutex::new(VecDeque::new()),
            ready: Condvar::new(),
            dropped: AtomicU64::new(0),
            peak: AtomicU64::new(0),
        }
    }

    fn push(&self, player_id: u64, data: Vec<u8>) {
        let mut items = self.items.lock();
        if items.len() >= MAX_QUEUED_MESSAGES {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        items.push_back((player_id, data));
        self.peak.fetch_max(items.len() as u64, Ordering::Relaxed);
        drop(items);
        self.ready.notify_one();
    }

    /// Waits up to `wait` for the first message, then takes what is queued,
    /// up to the batch limits.
    fn take_batch(&self, wait: Duration) -> Vec<(u64, Vec<u8>)> {
        let mut items = self.items.lock();
        if items.is_empty() {
            self.ready.wait_for(&mut items, wait);
        }
        let mut batch = Vec::with_capacity(items.len().min(MAX_BATCH_MESSAGES));
        let mut bytes = 0usize;
        while batch.len() < MAX_BATCH_MESSAGES && bytes < MAX_BATCH_BYTES {
            let Some(item) = items.pop_front() else {
                break;
            };
            bytes += item.1.len() + 16;
            batch.push(item);
        }
        batch
    }

    fn len(&self) -> usize {
        self.items.lock().len()
    }
}

/// Forwards one zone's queued client messages in batches over its own link,
/// so neither the packet loop nor the state poller waits on message replies.
/// Reply frames and route moves go into the zone cache; the gateway tick emits
/// and applies them, as it does for polled events. Logs a line every 10 s.
fn spawn_message_forwarder(
    zone: ZoneId,
    link: Arc<ZoneLink>,
    queue: Arc<MessageQueue>,
    cache: Arc<ZoneCache>,
    stop: Arc<AtomicBool>,
) {
    thread::spawn(move || {
        let mut sent = 0u64;
        let mut batches = 0u64;
        let mut failed = 0u64;
        let mut largest = 0usize;
        let mut rtt_total_us = 0u64;
        let mut rtt_max_us = 0u64;
        let mut last_report = Instant::now();
        let mut was_failing = false;
        while !stop.load(Ordering::Relaxed) {
            let batch = queue.take_batch(Duration::from_millis(100));
            if !batch.is_empty() {
                let count = batch.len();
                if !cache.healthy.load(Ordering::Relaxed) {
                    // A dead zone must not hold up the others; its players'
                    // messages are lost until the poller sees it again.
                    failed += count as u64;
                } else {
                    let started = Instant::now();
                    match link.request(&ZoneRequest::MessageBatch { items: batch }) {
                        Ok(ZoneReply::MessageResult { frames, moved }) => {
                            let us = started.elapsed().as_micros() as u64;
                            rtt_total_us += us;
                            rtt_max_us = rtt_max_us.max(us);
                            sent += count as u64;
                            batches += 1;
                            largest = largest.max(count);
                            cache.push_poll(frames, moved);
                            if was_failing {
                                info!(zone = %zone, "message forwarding works again");
                                was_failing = false;
                            }
                        }
                        Ok(ZoneReply::Error { message }) => {
                            failed += count as u64;
                            if !was_failing {
                                warn!(zone = %zone, messages = count, "zone refused a message batch: {message}");
                                was_failing = true;
                            }
                        }
                        Ok(other) => {
                            failed += count as u64;
                            if !was_failing {
                                warn!(zone = %zone, "unexpected message batch reply: {other:?}");
                                was_failing = true;
                            }
                        }
                        Err(error) => {
                            // Lost; the poller marks the zone down if it is.
                            failed += count as u64;
                            if !was_failing {
                                warn!(zone = %zone, messages = count, "message batch failed: {error}");
                                was_failing = true;
                            }
                        }
                    }
                }
            }
            if last_report.elapsed() >= Duration::from_secs(10) {
                let secs = last_report.elapsed().as_secs_f64();
                if sent + failed > 0 || queue.dropped.load(Ordering::Relaxed) > 0 {
                    info!(
                        zone = %zone,
                        messages_per_s = (sent as f64 / secs).round() as u64,
                        batches_per_s = (batches as f64 / secs).round() as u64,
                        avg_batch = if batches > 0 { sent / batches } else { 0 },
                        largest_batch = largest,
                        avg_rtt_us = if batches > 0 { rtt_total_us / batches } else { 0 },
                        max_rtt_us = rtt_max_us,
                        queued = queue.len(),
                        queue_peak = queue.peak.swap(0, Ordering::Relaxed),
                        failed,
                        dropped_full_queue = queue.dropped.swap(0, Ordering::Relaxed),
                        dropped_frames = cache.dropped_frames.swap(0, Ordering::Relaxed),
                        "cluster message forwarding"
                    );
                }
                sent = 0;
                batches = 0;
                failed = 0;
                largest = 0;
                rtt_total_us = 0;
                rtt_max_us = 0;
                last_report = Instant::now();
            }
        }
    });
}

fn spawn_zone_poller(
    zone: ZoneId,
    link: Arc<ZoneLink>,
    cache: Arc<ZoneCache>,
    stop: Arc<AtomicBool>,
    raw_every: Duration,
) {
    thread::spawn(move || {
        // The zone's whole state is fetched at twice the snapshot rate (0.10.7 review: every 15 ms, 66 times a second,
        // serialising every player of the zone each time); events, route moves and leaves are still polled every 15 ms.
        let mut last_raw: Option<Instant> = None;
        while !stop.load(Ordering::Relaxed) {
            let started = Instant::now();
            let was_healthy = cache.healthy.load(Ordering::Relaxed);
            let mut healthy = true;
            let raw_due = last_raw.map_or(true, |at| at.elapsed() >= raw_every) || !was_healthy;
            let raw_reply = if raw_due {
                last_raw = Some(started);
                Some(link.request(&ZoneRequest::RawState))
            } else {
                None
            };
            match raw_reply {
                None => {}
                Some(Ok(ZoneReply::RawState { state })) => {
                    *cache.state.lock() = Some(state);
                    cache.generation.fetch_add(1, Ordering::AcqRel);
                }
                Some(Ok(other)) => {
                    healthy = false;
                    if was_healthy {
                        warn!(zone = %zone, "unexpected raw state reply: {other:?}");
                    }
                }
                Some(Err(error)) => {
                    healthy = false;
                    if was_healthy {
                        warn!(zone = %zone, "zone poll failed: {error}");
                    }
                }
            }
            if healthy {
                match link.request(&ZoneRequest::PollEvents) {
                    Ok(ZoneReply::Events { frames, moved }) => cache.push_poll(frames, moved),
                    Ok(other) => {
                        healthy = false;
                        if was_healthy {
                            warn!(zone = %zone, "unexpected poll reply: {other:?}");
                        }
                    }
                    Err(error) => {
                        healthy = false;
                        if was_healthy {
                            warn!(zone = %zone, "zone event poll failed: {error}");
                        }
                    }
                }
            }
            if healthy {
                let next_leave = cache.pending_leaves.lock().first().copied();
                if let Some(player_id) = next_leave {
                    match link.request(&ZoneRequest::Leave { player_id }) {
                        Ok(ZoneReply::Ok { frames }) => {
                            cache.push_events(frames);
                            cache
                                .pending_leaves
                                .lock()
                                .retain(|id| *id != player_id);
                        }
                        Ok(other) => {
                            warn!(
                                zone = %zone,
                                player = player_id,
                                "unexpected retried leave reply: {other:?}"
                            );
                            cache
                                .pending_leaves
                                .lock()
                                .retain(|id| *id != player_id);
                        }
                        Err(error) => {
                            healthy = false;
                            if was_healthy {
                                warn!(
                                    zone = %zone,
                                    player = player_id,
                                    "retried leave failed: {error}"
                                );
                            }
                        }
                    }
                }
            }
            if healthy && !was_healthy {
                info!(zone = %zone, "zone poll recovered");
            }
            cache.healthy.store(healthy, Ordering::Relaxed);
            let wait = Duration::from_millis(15);
            if let Some(rest) = wait.checked_sub(started.elapsed()) {
                thread::sleep(rest);
            }
        }
    });
}

fn dist_sq(a: Vec3, b: Vec3) -> f32 {
    let dx = a.x - b.x;
    let dy = a.y - b.y;
    let dz = a.z - b.z;
    dx * dx + dy * dy + dz * dz
}

fn proto_vec(v: Vec3) -> ProtoVec3 {
    ProtoVec3::new(v.x, v.y, v.z)
}

fn proto_quat(q: pnet_core::game_protocol::Quat) -> ProtoQuat {
    ProtoQuat {
        x: q.x,
        y: q.y,
        z: q.z,
        w: q.w,
    }
}

/// Protocol 9 fallback snapshot built from the gateway's merged state, so a
/// protocol 9 client also sees players and vehicles across zone borders.
#[cfg(test)]
fn legacy_snapshot(raw: &RawState, player_id: u64) -> Option<Vec<u8>> {
    legacy_snapshot_in(&MergedView::new(0, raw.clone()), player_id)
}

fn legacy_snapshot_in(view: &MergedView, player_id: u64) -> Option<Vec<u8>> {
    let raw = &view.raw;
    let me = &raw.players[*view.by_id.get(&player_id)?];
    let player_radius = PLAYER_INTEREST_RADIUS * PLAYER_INTEREST_RADIUS;
    let mut others: Vec<(f32, u64, ProtoPlayerSnapshot)> =
        MergedView::near(&view.player_cells, me.position, PLAYER_INTEREST_RADIUS)
        .into_iter()
        .map(|i| &raw.players[i])
        .filter(|player| {
            player.id != player_id && dist_sq(player.position, me.position) <= player_radius
        })
        .map(|player| {
            (
                dist_sq(player.position, me.position),
                player.id,
                ProtoPlayerSnapshot {
                    id: player.id,
                    name: player.name.to_string(),
                    position: proto_vec(player.position),
                    velocity: proto_vec(player.velocity),
                    yaw: player.yaw,
                    pitch: player.pitch,
                    health: player.health,
                    armor: player.armor,
                    weapon: player.weapon,
                    flags: player.flags,
                    vehicle_id: player.vehicle_id,
                    seat: player.seat,
                    seq: player.seq,
                    age_ms: player.age_ms,
                    character_hash: player.character_hash,
                    model: player.model,
                    level: player.level,
                    xp: player.xp,
                },
            )
        })
        .collect();
    others.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    others.truncate(MAX_SNAPSHOT_PLAYERS.saturating_sub(1));
    let mut players: Vec<ProtoPlayerSnapshot> =
        others.into_iter().map(|(_, _, player)| player).collect();
    players.push(ProtoPlayerSnapshot {
        id: me.id,
        name: me.name.to_string(),
        position: proto_vec(me.position),
        velocity: proto_vec(me.velocity),
        yaw: me.yaw,
        pitch: me.pitch,
        health: me.health,
        armor: me.armor,
        weapon: me.weapon,
        flags: me.flags,
        vehicle_id: me.vehicle_id,
        seat: me.seat,
        seq: me.seq,
        age_ms: me.age_ms,
        character_hash: me.character_hash,
        model: me.model,
        level: me.level,
        xp: me.xp,
    });
    players.sort_by_key(|player| player.id);

    let vehicle_radius = VEHICLE_INTEREST_RADIUS * VEHICLE_INTEREST_RADIUS;
    let mut vehicles: Vec<(f32, u64, VehicleSnapshot)> =
        MergedView::near(&view.vehicle_cells, me.position, VEHICLE_INTEREST_RADIUS)
        .into_iter()
        .map(|i| &raw.vehicles[i])
        .filter(|vehicle| dist_sq(vehicle.position, me.position) <= vehicle_radius)
        .map(|vehicle| {
            (
                dist_sq(vehicle.position, me.position),
                vehicle.id,
                vehicle.clone(),
            )
        })
        .collect();
    vehicles.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    vehicles.truncate(MAX_SNAPSHOT_VEHICLES);
    let mut vehicles: Vec<crate::protocol::VehicleSnapshot> = vehicles
        .into_iter()
        .map(|(_, _, vehicle)| crate::protocol::VehicleSnapshot {
            id: vehicle.id,
            model: vehicle.model,
            position: proto_vec(vehicle.position),
            rotation: proto_quat(vehicle.rotation),
            velocity: proto_vec(vehicle.velocity),
            health: vehicle.health,
            doors: vehicle.doors,
            honk: vehicle.honk,
            engine: vehicle.engine,
            flags: vehicle.flags,
            driver: vehicle.driver,
            owner: vehicle.owner,
            occupants: vehicle
                .occupants
                .iter()
                .map(|occupant| ProtoSeatOccupant {
                    seat: occupant.seat,
                    player: occupant.player,
                })
                .collect(),
            seq: vehicle.seq,
            age_ms: vehicle.age_ms,
        })
        .collect();
    vehicles.sort_by_key(|vehicle| vehicle.id);

    let snapshot = ServerSnapshot {
        tick: raw.tick,
        server_time_ms: raw.server_time_ms,
        players,
        vehicles,
        world: crate::protocol::WorldSnapshot {
            clock_seconds: raw.world.clock_seconds,
            day: raw.world.day,
            weather: raw.world.weather,
            revision: raw.world.revision,
        },
    };
    bincode::serialize(&ServerMessage::Snapshot(snapshot)).ok()
}

/// Protocol 9 periodic NPC batches built from the merged cached state.
/// `NpcSnapshot` messages for every player in the merged state, or only for
/// `only` (the protocol 9 sessions: protocol 10 ones get NPCs in the frame).
fn npc_periodic_frames(raw: &RawState, only: Option<&HashSet<u64>>) -> Vec<AppFrame> {
    if raw.npcs.is_empty() {
        return Vec::new();
    }
    let interest = 250.0f32 * 250.0;
    let mut frames = Vec::new();
    for player in &raw.players {
        if only.is_some_and(|set| !set.contains(&player.id)) {
            continue;
        }
        let npcs: Vec<crate::protocol::NpcSnapshot> = raw
            .npcs
            .iter()
            .filter(|npc| dist_sq(npc.position, player.position) <= interest)
            .map(|npc| crate::protocol::NpcSnapshot {
                id: npc.id,
                kind: npc.kind,
                model: npc.model,
                owner: npc.owner,
                position: proto_vec(npc.position),
                velocity: proto_vec(npc.velocity),
                yaw: npc.yaw,
                pitch: npc.pitch,
                flags: npc.flags,
                vehicle: npc.vehicle,
                seat: npc.seat,
                age_ms: npc.age_ms,
            })
            .collect();
        if npcs.is_empty() {
            continue;
        }
        let batch = crate::protocol::NpcSnapshotBatch {
            server_time_ms: raw.server_time_ms,
            npcs,
            ped_density: 1.0,
            vehicle_density: 1.0,
        };
        if let Ok(data) = bincode::serialize(&ServerMessage::NpcSnapshot(batch)) {
            frames.push(AppFrame::to(player.id, data, false));
        }
    }
    frames
}

/// Merge character rows from several zones, keeping the newest row for each
/// account or legacy name. Matches the zone admin endpoint's 200-row limit.
fn merge_character_rows(characters: impl IntoIterator<Item = CharacterRow>) -> Vec<CharacterRow> {
    let mut rows: HashMap<String, CharacterRow> = HashMap::new();
    for row in characters {
        let key = match row.account_id {
            Some(account_id) => format!("account:{account_id}"),
            None => format!("name:{}", row.name.to_lowercase()),
        };
        let replace = rows
            .get(&key)
            .map_or(true, |existing| row.last_seen_ms > existing.last_seen_ms);
        if replace {
            rows.insert(key, row);
        }
    }
    let mut rows: Vec<CharacterRow> = rows.into_values().collect();
    rows.sort_by(|left, right| {
        right
            .last_seen_ms
            .cmp(&left.last_seen_ms)
            .then_with(|| left.id.cmp(&right.id))
    });
    rows.truncate(GATEWAY_ADMIN_CHARACTER_LIMIT as usize);
    rows
}

/// The zones' cached states merged once, with a grid of players and vehicles for the protocol 9 snapshots and the
/// protocol 10 frame built on first use. 0.10.7 review: every protocol 9 snapshot (the game joins with protocol 9)
/// merged every zone's whole state again and scanned every player, 160,000 merges of the world a second with 8,000
/// players at 20 Hz; it is rebuilt now only when a zone poll brought a new state.
struct MergedView {
    generation: u64,
    raw: RawState,
    frame: std::sync::OnceLock<Arc<StateFrame>>,
    by_id: HashMap<u64, usize>,
    player_cells: HashMap<(i32, i32), Vec<usize>>,
    vehicle_cells: HashMap<(i32, i32), Vec<usize>>,
}

fn grid_cell(position: Vec3, size: f32) -> (i32, i32) {
    let cell = |v: f32| {
        let c = (v / size).floor();
        if c.is_finite() {
            c.clamp(i32::MIN as f32, i32::MAX as f32) as i32
        } else {
            0
        }
    };
    (cell(position.x), cell(position.y))
}

impl MergedView {
    fn new(generation: u64, raw: RawState) -> Self {
        let mut by_id = HashMap::with_capacity(raw.players.len());
        let mut player_cells: HashMap<(i32, i32), Vec<usize>> = HashMap::new();
        for (i, player) in raw.players.iter().enumerate() {
            by_id.insert(player.id, i);
            player_cells
                .entry(grid_cell(player.position, PLAYER_INTEREST_RADIUS))
                .or_default()
                .push(i);
        }
        let mut vehicle_cells: HashMap<(i32, i32), Vec<usize>> = HashMap::new();
        for (i, vehicle) in raw.vehicles.iter().enumerate() {
            vehicle_cells
                .entry(grid_cell(vehicle.position, VEHICLE_INTEREST_RADIUS))
                .or_default()
                .push(i);
        }
        Self {
            generation,
            raw,
            frame: std::sync::OnceLock::new(),
            by_id,
            player_cells,
            vehicle_cells,
        }
    }

    /// Indices in the 3 x 3 cells around a position (a cell is one interest radius wide).
    fn near(cells: &HashMap<(i32, i32), Vec<usize>>, at: Vec3, size: f32) -> Vec<usize> {
        let (cx, cy) = grid_cell(at, size);
        let mut out = Vec::new();
        for dx in -1..=1 {
            for dy in -1..=1 {
                if let Some(list) = cells.get(&(cx.saturating_add(dx), cy.saturating_add(dy))) {
                    out.extend_from_slice(list);
                }
            }
        }
        out
    }

    fn frame(&self) -> Arc<StateFrame> {
        self.frame
            .get_or_init(|| Arc::new(StateFrame::build(self.raw.clone())))
            .clone()
    }
}

struct ClusterBackend {
    zones: Vec<(ZoneId, Arc<ZoneLink>)>,
    by_zone: HashMap<ZoneId, Arc<ZoneLink>>,
    caches: HashMap<ZoneId, Arc<ZoneCache>>,
    /// Client messages per zone, sent by that zone's forwarder thread.
    queues: HashMap<ZoneId, Arc<MessageQueue>>,
    generation: Arc<AtomicU64>,
    merged: Mutex<Option<Arc<MergedView>>>,
    initial_zone: ZoneId,
    routes: Mutex<HashMap<u64, ZoneId>>,
    names: Mutex<HashMap<u64, String>>,
    server_name: String,
    tick_hz: u16,
    snapshot_hz: u16,
    stop: Arc<AtomicBool>,
}

impl Drop for ClusterBackend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl ClusterBackend {
    fn new(
        mut zone_addrs: Vec<(ZoneId, SocketAddr)>,
        initial_zone: ZoneId,
        server_name: String,
        tick_hz: u16,
        snapshot_hz: u16,
        gateway_key: [u8; RPC_KEY_LEN],
    ) -> Self {
        zone_addrs.sort_by_key(|(zone, _)| *zone);
        let stop = Arc::new(AtomicBool::new(false));
        let generation = Arc::new(AtomicU64::new(0));
        let raw_every =
            Duration::from_millis((500 / u64::from(snapshot_hz.max(1))).clamp(15, 50));
        let mut zones = Vec::new();
        let mut by_zone = HashMap::new();
        let mut caches = HashMap::new();
        let mut queues = HashMap::new();
        for (zone, addr) in zone_addrs {
            let link = Arc::new(ZoneLink::new(addr, gateway_key));
            by_zone.insert(zone, link.clone());
            zones.push((zone, link));
            let cache = Arc::new(ZoneCache::new(generation.clone()));
            caches.insert(zone, cache.clone());
            let queue = Arc::new(MessageQueue::new());
            queues.insert(zone, queue.clone());
            spawn_message_forwarder(
                zone,
                Arc::new(ZoneLink::forwarder(addr, gateway_key)),
                queue,
                cache.clone(),
                stop.clone(),
            );
            spawn_zone_poller(
                zone,
                Arc::new(ZoneLink::poller(addr, gateway_key)),
                cache,
                stop.clone(),
                raw_every,
            );
        }
        Self {
            zones,
            by_zone,
            caches,
            queues,
            generation,
            merged: Mutex::new(None),
            initial_zone,
            routes: Mutex::new(HashMap::new()),
            names: Mutex::new(HashMap::new()),
            server_name,
            tick_hz,
            snapshot_hz,
            stop,
        }
    }

    fn owner_zone(&self, player_id: u64) -> Option<ZoneId> {
        self.routes.lock().get(&player_id).copied()
    }

    fn owner_and_link(&self, player_id: u64) -> Option<(ZoneId, Arc<ZoneLink>)> {
        let zone = self.owner_zone(player_id)?;
        Some((zone, self.by_zone.get(&zone)?.clone()))
    }

    fn zone_healthy(&self, zone: ZoneId) -> bool {
        self.caches
            .get(&zone)
            .is_some_and(|cache| cache.healthy.load(Ordering::Relaxed))
    }

    fn cached_raw_states(&self) -> Vec<(ZoneId, WireRawState)> {
        let mut states = Vec::new();
        for (zone, _) in &self.zones {
            let Some(cache) = self.caches.get(zone) else {
                continue;
            };
            if let Some(state) = cache.state.lock().clone() {
                states.push((*zone, state));
            }
        }
        states
    }

    fn merged_view(&self) -> Option<Arc<MergedView>> {
        let generation = self.generation.load(Ordering::Acquire);
        // Held while one snapshot thread rebuilds, so the others wait for it instead of merging the world each.
        let mut slot = self.merged.lock();
        if let Some(view) = slot.as_ref() {
            if view.generation == generation {
                return Some(view.clone());
            }
        }
        let states = self.cached_raw_states();
        if states.is_empty() {
            return None;
        }
        let routes = self.routes.lock().clone();
        let view = Arc::new(MergedView::new(generation, merge_raw_states(states, &routes)));
        *slot = Some(view.clone());
        Some(view)
    }

    /// Replace zone-local Welcome metadata with the gateway's name and rates.
    fn patch_welcome(&self, bytes: Vec<u8>) -> Vec<u8> {
        let Ok(ServerMessage::Welcome {
            player_id,
            admin,
            peers,
            vehicles,
            world,
            ..
        }) = bincode::deserialize::<ServerMessage>(&bytes)
        else {
            return bytes;
        };
        bincode::serialize(&ServerMessage::Welcome {
            player_id,
            tick_hz: self.tick_hz,
            snapshot_hz: self.snapshot_hz,
            server_name: self.server_name.clone(),
            admin,
            peers,
            vehicles,
            world,
        })
        .unwrap_or(bytes)
    }

    fn admin_players(&self) -> Result<Vec<PlayerAdminView>, String> {
        let routes = self.routes.lock().clone();
        let mut players: HashMap<u64, PlayerAdminView> = HashMap::new();
        let mut answered = false;
        let mut first_error: Option<String> = None;
        for (zone, link) in &self.zones {
            match link.request(&ZoneRequest::AdminPlayers) {
                Ok(ZoneReply::AdminPlayers {
                    players: zone_players,
                }) => {
                    answered = true;
                    for player in zone_players {
                        let preferred = routes.get(&player.id) == Some(zone);
                        if players.contains_key(&player.id) && !preferred {
                            continue;
                        }
                        players.insert(player.id, player);
                    }
                }
                Ok(ZoneReply::Error { message }) => {
                    if first_error.is_none() {
                        first_error = Some(message);
                    }
                }
                Ok(other) => {
                    if first_error.is_none() {
                        first_error = Some(format!(
                            "zone {zone}: unexpected admin players reply: {other:?}"
                        ));
                    }
                }
                Err(error) => {
                    if first_error.is_none() {
                        first_error = Some(format!("zone {zone}: {error}"));
                    }
                }
            }
        }
        if !answered {
            return Err(first_error.unwrap_or_else(|| "no zones answered".to_string()));
        }
        let mut players: Vec<PlayerAdminView> = players.into_values().collect();
        players.sort_by_key(|player| player.id);
        Ok(players)
    }

    fn admin_characters(&self) -> Result<Vec<CharacterRow>, String> {
        let mut characters = Vec::new();
        let mut answered = false;
        let mut first_error: Option<String> = None;
        for (zone, link) in &self.zones {
            match link.request(&ZoneRequest::AdminCharacters) {
                Ok(ZoneReply::AdminCharacters {
                    characters: zone_characters,
                }) => {
                    answered = true;
                    characters.extend(zone_characters);
                }
                Ok(ZoneReply::Error { message }) => {
                    if first_error.is_none() {
                        first_error = Some(message);
                    }
                }
                Ok(other) => {
                    if first_error.is_none() {
                        first_error = Some(format!(
                            "zone {zone}: unexpected admin characters reply: {other:?}"
                        ));
                    }
                }
                Err(error) => {
                    if first_error.is_none() {
                        first_error = Some(format!("zone {zone}: {error}"));
                    }
                }
            }
        }
        if !answered {
            return Err(first_error.unwrap_or_else(|| "no zones answered".to_string()));
        }
        Ok(merge_character_rows(characters))
    }

    /// Kick or ban. The live owner zone is tried first; if the route is
    /// missing or stale during a handoff, the other zones are checked too.
    fn admin_action(&self, player_id: u64, request: ZoneRequest) -> Result<bool, String> {
        let owner = self.owner_zone(player_id);
        let mut owner_error: Option<String> = None;
        if let Some(zone) = owner {
            if let Some(link) = self.by_zone.get(&zone) {
                match link.request(&request) {
                    Ok(ZoneReply::AdminResult { ok }) => {
                        if ok {
                            return Ok(true);
                        }
                    }
                    Ok(ZoneReply::Error { message }) => {
                        owner_error = Some(format!("zone {zone}: {message}"));
                    }
                    Ok(other) => {
                        owner_error = Some(format!(
                            "zone {zone}: unexpected admin reply: {other:?}"
                        ));
                    }
                    Err(error) => {
                        owner_error = Some(format!("zone {zone}: {error}"));
                    }
                }
            }
        }
        let mut other_answered = false;
        let mut other_error: Option<String> = None;
        for (zone, link) in &self.zones {
            if Some(*zone) == owner {
                continue;
            }
            match link.request(&request) {
                Ok(ZoneReply::AdminResult { ok }) => {
                    other_answered = true;
                    if ok {
                        return Ok(true);
                    }
                }
                Ok(ZoneReply::Error { message }) => {
                    other_error = Some(format!("zone {zone}: {message}"));
                }
                Ok(other) => {
                    other_error = Some(format!("zone {zone}: unexpected admin reply: {other:?}"));
                }
                Err(error) => {
                    other_error = Some(format!("zone {zone}: {error}"));
                }
            }
        }
        // A failed owning-zone request must not turn into a clean 404 just
        // because another zone answered "not here".
        if let Some(error) = owner_error {
            return Err(error);
        }
        if !other_answered {
            if let Some(error) = other_error {
                return Err(error);
            }
        }
        Ok(false)
    }
}

impl admin::RemoteAdmin for ClusterBackend {
    fn players(&self) -> Result<Vec<PlayerAdminView>, String> {
        self.admin_players()
    }

    fn characters(&self) -> Result<Vec<CharacterRow>, String> {
        self.admin_characters()
    }

    fn kick(&self, player_id: u64) -> Result<bool, String> {
        self.admin_action(player_id, ZoneRequest::AdminKick { player_id })
    }

    fn ban(&self, player_id: u64) -> Result<bool, String> {
        self.admin_action(player_id, ZoneRequest::AdminBan { player_id })
    }
}

impl GameBackend for ClusterBackend {
    fn join_retry_ms(&self, reason: &str) -> u64 {
        // Same wait as serve mode: give the shared account database time to
        // clear a stale online row or publish another zone's new session.
        if reason == JoinError::OnAnotherServer.to_string() {
            8_000
        } else if reason == AuthError::InvalidToken.message() {
            3_000
        } else {
            0
        }
    }

    fn join(&self, slot: u32, name: &str, token: &str) -> Result<JoinTicket, String> {
        {
            let names = self.names.lock();
            if names
                .values()
                .any(|existing| existing.eq_ignore_ascii_case(name))
            {
                return Err("name already in use".to_string());
            }
        }
        if !self.zone_healthy(self.initial_zone) {
            return Err(format!("zone {} is unavailable", self.initial_zone));
        }
        let link = self
            .by_zone
            .get(&self.initial_zone)
            .ok_or_else(|| "initial zone is not configured".to_string())?;
        match link.request(&ZoneRequest::Join {
            slot,
            name: name.to_string(),
            token: token.to_string(),
        })? {
            ZoneReply::Joined {
                player_id,
                name,
                welcome,
                frames,
            } => {
                self.routes.lock().insert(player_id, self.initial_zone);
                self.names.lock().insert(player_id, name.clone());
                Ok(JoinTicket {
                    player_id,
                    name,
                    welcome: self.patch_welcome(welcome),
                    frames: app_frames(frames),
                })
            }
            ZoneReply::Error { message } => Err(message),
            other => Err(format!("unexpected join reply: {other:?}")),
        }
    }

    fn leave(&self, player_id: u64) -> Vec<AppFrame> {
        let Some(zone) = self.routes.lock().remove(&player_id) else {
            return Vec::new();
        };
        self.names.lock().remove(&player_id);
        if let Some(link) = self.by_zone.get(&zone).cloned() {
            if self.zone_healthy(zone) {
                match link.request(&ZoneRequest::Leave { player_id }) {
                    Ok(ZoneReply::Ok { frames }) => return app_frames(frames),
                    Ok(other) => {
                        warn!(player = player_id, "unexpected leave reply: {other:?}");
                        return Vec::new();
                    }
                    Err(error) => {
                        warn!(player = player_id, "leave failed: {error}");
                    }
                }
            }
        }
        // The zone is down or the leave timed out. The poller retries it when
        // the zone answers, so the disconnected player does not reappear.
        if let Some(cache) = self.caches.get(&zone) {
            cache.enqueue_leave(player_id);
        }
        Vec::new()
    }

    fn message(&self, player_id: u64, data: &[u8]) -> Vec<AppFrame> {
        // 0.10.7 review: queued for the owner zone's forwarder thread. This ran
        // one blocking round trip to the zone per message on the packet loop
        // (every movement sample), which stalled the whole gateway for seconds
        // at 1,000 players. Replies and route moves come back through the
        // zone cache and go out on the next tick.
        let Some(zone) = self.owner_zone(player_id) else {
            return Vec::new();
        };
        // A dead zone must not hold up players in the other zones. Its cached
        // state stays visible and the poller flips health back on recovery.
        if !self.zone_healthy(zone) {
            return Vec::new();
        }
        if let Some(queue) = self.queues.get(&zone) {
            queue.push(player_id, data.to_vec());
        }
        Vec::new()
    }

    fn welcome(&self, player_id: u64) -> Option<Vec<u8>> {
        let (zone, link) = self.owner_and_link(player_id)?;
        if !self.zone_healthy(zone) {
            return None;
        }
        match link.request(&ZoneRequest::Welcome { player_id }) {
            Ok(ZoneReply::Welcome { bytes }) => bytes.map(|bytes| self.patch_welcome(bytes)),
            Ok(other) => {
                warn!(player = player_id, "unexpected welcome reply: {other:?}");
                None
            }
            Err(error) => {
                warn!(player = player_id, "welcome failed: {error}");
                None
            }
        }
    }

    fn snapshot(&self, player_id: u64) -> Option<Vec<u8>> {
        let view = self.merged_view()?;
        legacy_snapshot_in(&view, player_id)
    }

    fn snapshot_frame(&self) -> Option<Arc<StateFrame>> {
        Some(self.merged_view()?.frame())
    }

    fn tick(&self) -> Vec<AppFrame> {
        let mut frames = Vec::new();
        for (zone, _) in &self.zones {
            if let Some(cache) = self.caches.get(zone) {
                let events = cache.take_events();
                for event in &events {
                    if !event.close {
                        continue;
                    }
                    let Some(player_id) = event.target else {
                        continue;
                    };
                    // The server marks a close-framed session as not joined, so
                    // housekeeping will not call leave for a kicked player. Free
                    // the gateway route and name here.
                    let remove_name = {
                        let mut routes = self.routes.lock();
                        let owned = routes
                            .get(&player_id)
                            .map_or(true, |owner| owner == zone);
                        if owned {
                            routes.remove(&player_id);
                        }
                        owned
                    };
                    if remove_name {
                        self.names.lock().remove(&player_id);
                    }
                }
                frames.extend(app_frames(events));
                let moved = cache.take_moved();
                if !moved.is_empty() {
                    let mut routes = self.routes.lock();
                    for route in moved {
                        // A player who left before the poll arrived must not
                        // regain a route from a queued reconciliation move.
                        if routes.contains_key(&route.player_id) {
                            routes.insert(route.player_id, route.zone);
                        }
                    }
                }
            }
        }
        frames
    }

    fn periodic(&self) -> Vec<AppFrame> {
        // Protocol 9 clients get NPCs from the merged cache too, so an NPC
        // owned in one zone is visible to a legacy client in the next zone.
        let Some(view) = self.merged_view() else {
            return Vec::new();
        };
        npc_periodic_frames(&view.raw, None)
    }

    fn periodic_for(&self, players: &HashSet<u64>) -> Vec<AppFrame> {
        if players.is_empty() {
            return Vec::new();
        }
        let Some(view) = self.merged_view() else {
            return Vec::new();
        };
        npc_periodic_frames(&view.raw, Some(players))
    }

    fn label(&self) -> &'static str {
        "cluster"
    }
}

pub fn run_gateway(args: GatewayArgs) -> Result<()> {
    let map = parse_map(&args.zones)?;
    let endpoints = parse_endpoints(&args.endpoints)?;
    for zone in map.zones() {
        if !endpoints.contains_key(&zone) {
            bail!("missing --zone endpoint for zone {zone}");
        }
    }
    let zone_addrs: Vec<(ZoneId, SocketAddr)> =
        endpoints.iter().map(|(zone, addr)| (*zone, *addr)).collect();
    let initial_zone = args
        .initial_zone
        .map(ZoneId)
        .or_else(|| map.owner_at(0.0, 0.0))
        .or_else(|| zone_addrs.iter().map(|(zone, _)| *zone).min())
        .context("no initial zone")?;
    if !endpoints.contains_key(&initial_zone) {
        bail!("initial zone {initial_zone} is not configured");
    }
    let tick_hz = args.tick_hz.min(u16::MAX as u32) as u16;
    let snapshot_hz = args.snapshot_hz.min(u16::MAX as u32) as u16;
    let gateway_key = load_rpc_key(&args.gateway_key, "gateway")?;
    let backend = Arc::new(ClusterBackend::new(
        zone_addrs,
        initial_zone,
        args.name.clone(),
        tick_hz,
        snapshot_hz,
        gateway_key,
    ));
    let secret = crypto::load_secret(&args.key)
        .with_context(|| format!("load server secret {}", args.key.display()))?;
    if args.sessions == 0 || args.sessions > pnet_core::world::SLOT_COUNT {
        bail!(
            "--sessions must be 1..={} (one gateway = 8,192 slots)",
            pnet_core::world::SLOT_COUNT
        );
    }
    let state_limits =
        crate::view_limits_from(args.radius, args.entities, args.vehicle_radius, args.vehicles)?;
    let join_public_key = match &args.join_public_key {
        Some(path) => Some(crypto::load_join_public(path)?),
        None => None,
    };
    let loopback_bind = args
        .bind
        .parse::<IpAddr>()
        .map(|address| address.is_loopback())
        .unwrap_or(false);
    if !loopback_bind && join_public_key.is_none() && !args.allow_open {
        bail!(
            "a non-loopback gateway bind needs --join-public-key PATH; use --allow-open only for a deliberate open test shard"
        );
    }
    let heartbeat = crate::heartbeat_from(&crate::HeartbeatInput {
        master_url: args.master_url.as_deref(),
        master_token: &args.master_token,
        master_official_token: &args.master_official_token,
        public_address: args.public_address.as_deref(),
        public_key: args.public_key.as_deref(),
        key: &args.key,
        port: args.port,
        registry_name: args.registry_name.as_deref(),
        name: &args.name,
        region: &args.region,
        interval_secs: args.master_interval,
        version: &args.registry_version,
    })?;
    let shutdown = Arc::new(AtomicBool::new(false));
    {
        let flag = shutdown.clone();
        ctrlc::set_handler(move || flag.store(true, Ordering::SeqCst))
            .context("install shutdown handler")?;
    }
    let metrics = Arc::new(pnet_core::metrics::Metrics::default());
    if args.metrics {
        let token = crate::env_token(&[
            "PRAETOR_SERVER_TOKEN",
            "PRAETOR_ADMIN_TOKEN",
            "EAGLE_EYE_SERVER_TOKEN",
            "EAGLE_EYE_ADMIN_TOKEN",
        ])
        .context("--metrics needs PRAETOR_SERVER_TOKEN (the admin token)")?;
        crate::metrics_http::start(&args.metrics_bind, args.metrics_port, token, metrics.clone())
            .context("start gateway metrics endpoint")?;
    }
    info!(
        sessions = args.sessions,
        players = state_limits.max_players,
        radius = state_limits.player_radius,
        vehicles = state_limits.max_vehicles,
        vehicle_radius = state_limits.vehicle_radius,
        registry = heartbeat.is_some(),
        "cluster gateway view limits"
    );
    let cfg = ServerConfig {
        bind: args.bind,
        port: args.port,
        protocol: Protocol::Game,
        max_sessions: args.sessions,
        tick_hz: args.tick_hz,
        snapshot_hz: args.snapshot_hz,
        radius_m: args.radius.unwrap_or(80.0),
        max_entities: args
            .entities
            .unwrap_or(24)
            .min(pnet_core::proto::MAX_ENTITIES),
        vehicle_radius_m: args.vehicle_radius.unwrap_or(450.0),
        max_vehicles: args
            .vehicles
            .unwrap_or(48)
            .min(pnet_core::game_protocol::MAX_VEHICLES),
        state_v10: true,
        state_limits,
        snapshot_threads: args.snap_threads,
        handshake_workers: args.handshake_workers,
        handshakes_per_ip: args.hs_per_ip,
        seconds: args.seconds,
        server_name: args.name,
        report: args.report.clone(),
        quiet: args.quiet,
        heartbeat,
        join_public_key,
        backend: Some(backend.clone() as Arc<dyn GameBackend>),
        shutdown: Some(shutdown),
        metrics: Some(metrics),
        ..Default::default()
    };
    info!(
        zones = endpoints.len(),
        initial_zone = %initial_zone,
        "cluster gateway starting"
    );
    let server = Server::new(cfg, secret)?;
    let admin_token = crate::env_token(&[
        "PRAETOR_SERVER_TOKEN",
        "PRAETOR_ADMIN_TOKEN",
        "EAGLE_EYE_SERVER_TOKEN",
        "EAGLE_EYE_ADMIN_TOKEN",
    ]);
    match gateway_admin_binding(args.admin_port, &args.admin_bind, admin_token)? {
        Some((port, token)) => {
            admin::start_remote(
                backend.clone(),
                admin::AdminConfig {
                    bind: args.admin_bind.clone(),
                    port,
                    token,
                    audit_path: args.audit_log.clone(),
                },
            )
            .with_context(|| format!("start gateway admin API on port {port}"))?;
        }
        None => warn!("PRAETOR_SERVER_TOKEN is not set; gateway admin HTTP API disabled"),
    }
    server.run()?;
    Ok(())
}

fn gateway_admin_binding(
    admin_port: Option<u16>,
    admin_bind: &str,
    admin_token: Option<String>,
) -> Result<Option<(u16, String)>> {
    let port = admin_port.or_else(|| admin_token.as_ref().map(|_| GATEWAY_ADMIN_DEFAULT_PORT));
    let Some(port) = port else {
        return Ok(None);
    };
    let token = admin_token.context("--admin-port needs PRAETOR_SERVER_TOKEN (the admin token)")?;
    if !admin_bind.parse::<IpAddr>()?.is_loopback() {
        bail!("admin API must bind to a loopback address");
    }
    Ok(Some((port, token)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_rpc_frame(payload: &[u8], seq: u64, mac: [u8; 32]) -> Vec<u8> {
        let mut header = [0u8; RPC_HEADER_LEN];
        header[..4].copy_from_slice(&RPC_MAGIC);
        header[4] = RPC_VERSION;
        header[5..9].copy_from_slice(&(payload.len() as u32).to_be_bytes());
        header[9..17].copy_from_slice(&seq.to_be_bytes());
        header[17..49].copy_from_slice(&mac);
        let mut frame = header.to_vec();
        frame.extend_from_slice(payload);
        frame
    }

    #[test]
    fn gateway_admin_binding_defaults_and_validates() {
        assert_eq!(
            gateway_admin_binding(None, "127.0.0.1", Some("token".into()))
                .expect("default binding")
                .expect("admin enabled")
                .0,
            GATEWAY_ADMIN_DEFAULT_PORT
        );
        assert!(
            gateway_admin_binding(None, "127.0.0.1", None)
                .expect("disabled binding")
                .is_none()
        );
        assert!(gateway_admin_binding(Some(40000), "127.0.0.1", None).is_err());
        assert!(gateway_admin_binding(Some(40000), "0.0.0.0", Some("token".into())).is_err());
        assert!(gateway_admin_binding(Some(40000), "127.0.0.1", Some("token".into()))
            .expect("explicit binding")
            .is_some());
    }

    #[test]
    fn gateway_character_merge_keeps_newest_and_round_trips_rpc() {
        let row = |id: u64, account_id: Option<u64>, name: &str, last_seen_ms: u64, balance: i64| {
            CharacterRow {
                id,
                account_id,
                name: name.to_string(),
                xp: 0,
                level: 1,
                balance,
                character_hash: 0,
                model: 1,
                position: crate::protocol::Vec3::default(),
                health: 100.0,
                armor: 0.0,
                last_seen_ms,
            }
        };
        let merged = merge_character_rows(vec![
            row(1, Some(7), "Old", 100, 10),
            row(1, Some(7), "New", 200, 20),
            row(2, None, "Legacy", 150, 30),
            row(2, None, "legacy", 180, 40),
        ]);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].name, "New");
        assert_eq!(merged[0].balance, 20);
        assert_eq!(merged[1].name, "legacy");
        assert_eq!(merged[1].balance, 40);
        let encoded = bincode::serialize(&merged).expect("serialize character rows");
        let decoded: Vec<CharacterRow> =
            bincode::deserialize(&encoded).expect("deserialize character rows");
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0].name, "New");
        assert_eq!(decoded[1].name, "legacy");
    }

    #[test]
    fn rpc_role_permissions_are_separated() {
        let join = ZoneRequest::Join {
            slot: 0,
            name: "p".into(),
            token: String::new(),
        };
        let leave = ZoneRequest::Leave { player_id: 1 };
        let message = ZoneRequest::Message {
            player_id: 1,
            data: Vec::new(),
        };
        let welcome = ZoneRequest::Welcome { player_id: 1 };
        let raw = ZoneRequest::RawState;
        let poll = ZoneRequest::PollEvents;
        let admin_players = ZoneRequest::AdminPlayers;
        let admin_characters = ZoneRequest::AdminCharacters;
        let admin_kick = ZoneRequest::AdminKick { player_id: 1 };
        let admin_ban = ZoneRequest::AdminBan { player_id: 1 };
        let import = ZoneRequest::Import {
            transfer: ZoneTransfer {
                players: Vec::new(),
                vehicles: Vec::new(),
            },
        };
        for request in [
            &join,
            &message,
            &welcome,
            &raw,
            &poll,
            &admin_players,
            &admin_characters,
            &admin_kick,
            &admin_ban,
        ] {
            assert!(request.allowed_for(RpcRole::Gateway));
            assert!(!request.allowed_for(RpcRole::Peer));
        }
        assert!(leave.allowed_for(RpcRole::Gateway));
        assert!(leave.allowed_for(RpcRole::Peer));
        assert!(import.allowed_for(RpcRole::Peer));
        assert!(!import.allowed_for(RpcRole::Gateway));
    }

    #[test]
    fn authenticated_rpc_enforces_role_permissions() {
        let gateway_key = [0x11u8; RPC_KEY_LEN];
        let peer_key = [0x22u8; RPC_KEY_LEN];
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind auth test listener");
        let addr = listener.local_addr().expect("auth test address");
        let server = thread::spawn(move || {
            // Gateway connection: RawState is allowed.
            let (stream, _) = listener.accept().expect("accept gateway");
            let mut conn =
                RpcStream::accept(stream, &gateway_key, &peer_key).expect("gateway auth");
            assert_eq!(conn.role(), RpcRole::Gateway);
            let request = conn
                .read_request()
                .expect("read gateway request")
                .expect("gateway request");
            assert!(request.allowed_for(conn.role()));
            conn.write_reply(&ZoneReply::Ok { frames: Vec::new() })
                .expect("write gateway reply");

            // Peer connection: Join is authenticated but not permitted.
            let (stream, _) = listener.accept().expect("accept peer");
            let mut conn = RpcStream::accept(stream, &gateway_key, &peer_key).expect("peer auth");
            assert_eq!(conn.role(), RpcRole::Peer);
            let request = conn
                .read_request()
                .expect("read peer request")
                .expect("peer request");
            assert!(!request.allowed_for(conn.role()));
            conn.write_reply(&ZoneReply::Error {
                message: "not allowed".into(),
            })
            .expect("write peer reply");

            // A client that uses the peer key for the gateway role must fail.
            let (stream, _) = listener.accept().expect("accept bad client");
            assert!(RpcStream::accept(stream, &gateway_key, &peer_key).is_err());
        });

        let stream = TcpStream::connect(addr).expect("connect gateway test client");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("gateway read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .expect("gateway write timeout");
        let mut gateway =
            RpcStream::connect(stream, &gateway_key, RpcRole::Gateway).expect("gateway auth");
        gateway
            .write_request(&ZoneRequest::RawState)
            .expect("write gateway request");
        match gateway.read_reply().expect("read gateway reply") {
            ZoneReply::Ok { .. } => {}
            other => panic!("unexpected gateway reply: {other:?}"),
        }

        let stream = TcpStream::connect(addr).expect("connect peer test client");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("peer read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .expect("peer write timeout");
        let mut peer =
            RpcStream::connect(stream, &peer_key, RpcRole::Peer).expect("peer auth");
        peer.write_request(&ZoneRequest::Join {
            slot: 0,
            name: "peer".into(),
            token: String::new(),
        })
        .expect("write peer request");
        match peer.read_reply().expect("read peer reply") {
            ZoneReply::Error { message } => assert!(message.contains("not allowed")),
            other => panic!("unexpected peer reply: {other:?}"),
        }

        let stream = TcpStream::connect(addr).expect("connect bad test client");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("bad read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .expect("bad write timeout");
        let error = match RpcStream::connect(stream, &peer_key, RpcRole::Gateway) {
            Ok(_) => panic!("role-confused auth must fail"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        server.join().expect("auth test server");
    }

    #[test]
    fn rpc_frames_reject_tampering_and_replay() {
        let gateway_key = [0x33u8; RPC_KEY_LEN];
        let peer_key = [0x44u8; RPC_KEY_LEN];
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind frame test listener");
        let addr = listener.local_addr().expect("frame test address");
        let server = thread::spawn(move || {
            let mut results = Vec::new();
            // Tampered frame: valid sequence and length, bad MAC.
            let (stream, _) = listener.accept().expect("accept tampered client");
            let mut conn =
                RpcStream::accept(stream, &gateway_key, &peer_key).expect("tampered auth");
            results.push(conn.read_request().is_err());
            // Replay: first frame valid, second copy has the same sequence.
            let (stream, _) = listener.accept().expect("accept replay client");
            let mut conn =
                RpcStream::accept(stream, &gateway_key, &peer_key).expect("replay auth");
            let first = conn.read_request();
            let second = conn.read_request();
            results.push(matches!(first, Ok(Some(_))) && second.is_err());
            results
        });

        let payload = bincode::serialize(&ZoneRequest::RawState).expect("serialize raw state");

        let stream = TcpStream::connect(addr).expect("connect tampered client");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("tampered read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .expect("tampered write timeout");
        let mut client = RpcStream::connect(stream, &gateway_key, RpcRole::Gateway)
            .expect("tampered client auth");
        let mut mac = rpc_frame_mac(&client.send_key, client.send_seq, &payload);
        mac[0] ^= 0x80;
        let frame = test_rpc_frame(&payload, client.send_seq, mac);
        client.stream.write_all(&frame).expect("write tampered frame");
        client.stream.flush().expect("flush tampered frame");
        drop(client);

        let stream = TcpStream::connect(addr).expect("connect replay client");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("replay read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .expect("replay write timeout");
        let mut client = RpcStream::connect(stream, &gateway_key, RpcRole::Gateway)
            .expect("replay client auth");
        let mac = rpc_frame_mac(&client.send_key, client.send_seq, &payload);
        let frame = test_rpc_frame(&payload, client.send_seq, mac);
        client.stream.write_all(&frame).expect("write first frame");
        client.stream.write_all(&frame).expect("write replayed frame");
        client.stream.flush().expect("flush replayed frames");
        drop(client);

        let results = server.join().expect("frame test server");
        assert!(results[0], "tampered frame must be rejected");
        assert!(results[1], "replayed sequence must be rejected");
    }

    fn temp_test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pnet-cluster-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create test dir");
        dir
    }

    #[test]
    fn rpc_key_files_load_raw_and_hex_and_reject_bad_keys() {
        let dir = temp_test_dir("rpc-keys");
        let raw = dir.join("raw.key");
        std::fs::write(&raw, [0x5au8; 32]).expect("write raw key");
        assert_eq!(load_rpc_key(&raw, "gateway").expect("load raw key"), [0x5au8; 32]);
        let hex = dir.join("hex.key");
        std::fs::write(&hex, format!("{}\n", "0a".repeat(32))).expect("write hex key");
        assert_eq!(load_rpc_key(&hex, "peer").expect("load hex key"), [0x0au8; 32]);
        let short = dir.join("short.key");
        std::fs::write(&short, [1u8; 31]).expect("write short key");
        assert!(load_rpc_key(&short, "gateway").is_err());
        let bad_hex = dir.join("bad-hex.key");
        std::fs::write(&bad_hex, [b'g'; 64]).expect("write bad hex key");
        assert!(load_rpc_key(&bad_hex, "gateway").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cluster_keygen_refuses_to_overwrite_existing_keys() {
        let dir = temp_test_dir("keygen");
        run_cluster_keygen(&dir).expect("create cluster keys");
        let gateway = std::fs::read(dir.join("rpc-gateway.key")).expect("read gateway key");
        let peer = std::fs::read(dir.join("rpc-peer.key")).expect("read peer key");
        assert_eq!(gateway.len(), RPC_KEY_LEN);
        assert_eq!(peer.len(), RPC_KEY_LEN);
        assert_ne!(gateway, peer);
        assert!(run_cluster_keygen(&dir).is_err());
        assert_eq!(std::fs::read(dir.join("rpc-gateway.key")).expect("read gateway key"), gateway);
        assert_eq!(std::fs::read(dir.join("rpc-peer.key")).expect("read peer key"), peer);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zone_handler_enforces_authenticated_roles_and_rejects_old_frames() {
        let gateway_key = [0x55u8; RPC_KEY_LEN];
        let peer_key = [0x66u8; RPC_KEY_LEN];
        let map = parse_map(&["1=-1000,-1000,1000,1000".to_string()]).expect("parse test map");
        let core = Arc::new(Mutex::new(Core::new("zone-1", 0)));
        core.lock().set_zone_id(ZoneId(1));
        let backend = Arc::new(PraetorBackend::new(core.clone(), None, &[], 60.0));
        let ctx = Arc::new(ZoneContext::new(
            ZoneId(1),
            map,
            HashMap::new(),
            core,
            backend,
            gateway_key,
            peer_key,
        ));
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind zone handler listener");
        let addr = listener.local_addr().expect("zone handler address");
        let server = thread::spawn(move || {
            let stop = Arc::new(AtomicBool::new(false));
            for _ in 0..4 {
                let (stream, _) = listener.accept().expect("accept zone handler client");
                handle_zone_connection(stream, ctx.clone(), stop.clone());
            }
        });

        // Peer role: Import is allowed; gateway-only requests are refused.
        let stream = TcpStream::connect(addr).expect("connect peer");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("peer timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .expect("peer timeout");
        let mut peer = RpcStream::connect(stream, &peer_key, RpcRole::Peer).expect("peer auth");
        peer.write_request(&ZoneRequest::Join {
            slot: 0,
            name: "peer".into(),
            token: String::new(),
        })
        .expect("write peer join");
        match peer.read_reply().expect("read peer join reply") {
            ZoneReply::Error { message } => assert!(message.contains("not allowed")),
            other => panic!("peer Join must be refused: {other:?}"),
        }
        for request in [
            ZoneRequest::RawState,
            ZoneRequest::PollEvents,
            ZoneRequest::AdminPlayers,
            ZoneRequest::AdminCharacters,
            ZoneRequest::AdminKick { player_id: 1 },
            ZoneRequest::AdminBan { player_id: 1 },
        ] {
            peer.write_request(&request).expect("write peer forbidden request");
            match peer.read_reply().expect("read peer forbidden reply") {
                ZoneReply::Error { message } => assert!(message.contains("not allowed")),
                other => panic!("peer request must be refused: {other:?}"),
            }
        }
        peer.write_request(&ZoneRequest::Import {
            transfer: ZoneTransfer {
                players: Vec::new(),
                vehicles: Vec::new(),
            },
        })
        .expect("write peer import");
        match peer.read_reply().expect("read peer import reply") {
            ZoneReply::Imported { player_ids } => assert!(player_ids.is_empty()),
            ZoneReply::Error { message } => panic!("peer Import failed: {message}"),
            other => panic!("unexpected peer import reply: {other:?}"),
        }
        drop(peer);

        // Gateway role: RawState is allowed; Import is refused.
        let stream = TcpStream::connect(addr).expect("connect gateway");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("gateway timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .expect("gateway timeout");
        let mut gateway =
            RpcStream::connect(stream, &gateway_key, RpcRole::Gateway).expect("gateway auth");
        gateway
            .write_request(&ZoneRequest::Import {
                transfer: ZoneTransfer {
                    players: Vec::new(),
                    vehicles: Vec::new(),
                },
            })
            .expect("write gateway import");
        match gateway.read_reply().expect("read gateway import reply") {
            ZoneReply::Error { message } => assert!(message.contains("not allowed")),
            other => panic!("gateway Import must be refused: {other:?}"),
        }
        gateway
            .write_request(&ZoneRequest::RawState)
            .expect("write gateway raw state");
        match gateway.read_reply().expect("read gateway raw state reply") {
            ZoneReply::RawState { .. } => {}
            other => panic!("unexpected gateway raw state reply: {other:?}"),
        }
        gateway
            .write_request(&ZoneRequest::AdminPlayers)
            .expect("write gateway admin players");
        match gateway.read_reply().expect("read gateway admin players reply") {
            ZoneReply::AdminPlayers { players } => assert!(players.is_empty()),
            other => panic!("unexpected gateway admin players reply: {other:?}"),
        }
        gateway
            .write_request(&ZoneRequest::AdminCharacters)
            .expect("write gateway admin characters");
        match gateway.read_reply().expect("read gateway admin characters reply") {
            ZoneReply::Error { message } => assert!(message.contains("no character database")),
            other => panic!("unexpected gateway admin characters reply: {other:?}"),
        }
        gateway
            .write_request(&ZoneRequest::AdminKick { player_id: 42 })
            .expect("write gateway admin kick");
        match gateway.read_reply().expect("read gateway admin kick reply") {
            ZoneReply::AdminResult { ok } => assert!(!ok),
            other => panic!("unexpected gateway admin kick reply: {other:?}"),
        }
        drop(gateway);

        // Wrong key is rejected at the handshake.
        let stream = TcpStream::connect(addr).expect("connect wrong key");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("wrong key timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .expect("wrong key timeout");
        let error = match RpcStream::connect(stream, &peer_key, RpcRole::Gateway) {
            Ok(_) => panic!("wrong key must fail"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);

        // An unauthenticated old-format RPC frame gets no authenticated reply.
        let mut raw = TcpStream::connect(addr).expect("connect raw client");
        raw.set_read_timeout(Some(Duration::from_secs(2)))
            .expect("raw timeout");
        raw.set_write_timeout(Some(Duration::from_secs(2)))
            .expect("raw timeout");
        let mut challenge = [0u8; RPC_AUTH_CHALLENGE_LEN];
        raw.read_exact(&mut challenge).expect("read auth challenge");
        let payload = [0u8; 32];
        let mut old = Vec::new();
        old.extend_from_slice(b"PNZ1");
        old.push(1);
        old.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        old.extend_from_slice(&payload);
        raw.write_all(&old).expect("write old frame");
        let _ = raw.shutdown(std::net::Shutdown::Write);
        let mut reply = Vec::new();
        let _ = raw.read_to_end(&mut reply);
        assert!(
            reply.len() < 4 || reply[..4] != *b"PNZ1",
            "old RPC frame must not get a reply"
        );

        server.join().expect("zone handler server");
    }

    #[test]
    fn merge_prefers_live_route_and_sorts_ids() {
        let player = |id: u64, x: f32| WirePlayerState {
            id,
            name: format!("p{id}"),
            position: Vec3::new(x, 0.0, 0.0),
            velocity: Vec3::default(),
            yaw: 0.0,
            pitch: 0.0,
            health: 100.0,
            armor: 0.0,
            weapon: 0,
            flags: 1,
            vehicle_id: 0,
            seat: 0,
            seq: 1,
            age_ms: 0,
            character_hash: 0,
            model: 1,
            level: 1,
            xp: 0,
        };
        let state = |zone_tick: u64, x: f32| WireRawState {
            tick: zone_tick,
            server_time_ms: zone_tick,
            world: WorldSnapshot::default(),
            players: vec![player(10, x)],
            vehicles: Vec::new(),
            npcs: Vec::new(),
        };
        let routes = HashMap::from([(10u64, ZoneId(2))]);
        let raw = merge_raw_states(
            vec![(ZoneId(1), state(1, 1.0)), (ZoneId(2), state(2, 2.0))],
            &routes,
        );
        assert_eq!(raw.tick, 2);
        assert_eq!(raw.players.len(), 1);
        assert_eq!(raw.players[0].position.x, 2.0);
        assert_eq!(*raw.players[0].name, *"p10");
    }

    /// The grid of the merged view finds exactly the players and vehicles a scan of all of them finds: across cell
    /// borders, at the edge of the radius, on negative coordinates and far apart (0.10.7 review).
    #[test]
    fn merged_view_grid_matches_a_full_scan() {
        use pnet_core::game_protocol::{Quat, VehicleSnapshot as CoreVehicleSnapshot};
        let player = |id: u64, x: f32, y: f32| PlayerState {
            id,
            name: format!("p{id}").into(),
            position: Vec3::new(x, y, 0.0),
            velocity: Vec3::default(),
            yaw: 0.0,
            pitch: 0.0,
            health: 100.0,
            armor: 0.0,
            weapon: 0,
            flags: 1,
            vehicle_id: 0,
            seat: 0,
            seq: 1,
            age_ms: 0,
            character_hash: 0,
            model: 1,
            level: 1,
            xp: 0,
        };
        let vehicle = |id: u64, x: f32, y: f32| CoreVehicleSnapshot {
            id,
            model: 42,
            position: Vec3::new(x, y, 0.0),
            rotation: Quat { x: 0.0, y: 0.0, z: 0.0, w: 1.0 },
            velocity: Vec3::default(),
            health: 1000.0,
            doors: 0,
            honk: false,
            engine: true,
            flags: 0,
            driver: 0,
            owner: 1,
            occupants: Vec::new(),
            seq: 1,
            age_ms: 0,
        };
        // A deterministic spread over 3 km with clusters on cell borders.
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % 3_000_000) as f32 / 1000.0 - 1500.0
        };
        let mut players = Vec::new();
        for id in 1..=600u64 {
            let (x, y) = if id % 10 == 0 {
                (PLAYER_INTEREST_RADIUS * ((id % 7) as f32 - 3.0), next() * 0.01)
            } else {
                (next(), next())
            };
            players.push(player(id, x, y));
        }
        players.push(player(601, PLAYER_INTEREST_RADIUS - 0.01, 0.0));
        players.push(player(602, -PLAYER_INTEREST_RADIUS + 0.01, 0.0));
        let vehicles: Vec<_> = (1..=300u64).map(|id| vehicle(id, next(), next())).collect();
        let raw = RawState {
            tick: 1,
            server_time_ms: 1,
            world: WorldSnapshot::default(),
            players,
            vehicles,
            npcs: Vec::new(),
        };
        let view = MergedView::new(1, raw.clone());
        let ids = |bytes: Vec<u8>| match bincode::deserialize::<ServerMessage>(&bytes).expect("decode") {
            ServerMessage::Snapshot(snapshot) => (
                snapshot.players.iter().map(|p| p.id).collect::<Vec<_>>(),
                snapshot.vehicles.iter().map(|v| v.id).collect::<Vec<_>>(),
            ),
            other => panic!("not a snapshot: {other:?}"),
        };
        for me in raw.players.iter().step_by(7).chain(raw.players.iter().rev().take(2)) {
            let (players, vehicles) = ids(legacy_snapshot_in(&view, me.id).expect("snapshot"));
            // The scan of every player and vehicle, nearest first, as before the grid.
            let mut want_players: Vec<(f32, u64)> = raw
                .players
                .iter()
                .filter(|p| p.id != me.id && dist_sq(p.position, me.position) <= PLAYER_INTEREST_RADIUS.powi(2))
                .map(|p| (dist_sq(p.position, me.position), p.id))
                .collect();
            want_players.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
            want_players.truncate(MAX_SNAPSHOT_PLAYERS.saturating_sub(1));
            let mut want_ids: Vec<u64> = want_players.into_iter().map(|(_, id)| id).collect();
            want_ids.push(me.id);
            want_ids.sort_unstable();
            assert_eq!(players, want_ids, "players seen by {}", me.id);
            let mut want_vehicles: Vec<(f32, u64)> = raw
                .vehicles
                .iter()
                .filter(|v| dist_sq(v.position, me.position) <= VEHICLE_INTEREST_RADIUS.powi(2))
                .map(|v| (dist_sq(v.position, me.position), v.id))
                .collect();
            want_vehicles.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
            want_vehicles.truncate(MAX_SNAPSHOT_VEHICLES);
            let mut want_vehicle_ids: Vec<u64> = want_vehicles.into_iter().map(|(_, id)| id).collect();
            want_vehicle_ids.sort_unstable();
            assert_eq!(vehicles, want_vehicle_ids, "vehicles seen by {}", me.id);
        }
        assert!(legacy_snapshot_in(&view, 9_999).is_none(), "an unknown player has no snapshot");
    }

    #[test]
    fn legacy_snapshot_filters_far_players_and_keeps_near_vehicles() {
        use pnet_core::game_protocol::{Quat, VehicleSnapshot as CoreVehicleSnapshot};
        let player = |id: u64, x: f32| PlayerState {
            id,
            name: format!("p{id}").into(),
            position: Vec3::new(x, 0.0, 0.0),
            velocity: Vec3::default(),
            yaw: 0.0,
            pitch: 0.0,
            health: 100.0,
            armor: 0.0,
            weapon: 0,
            flags: 1,
            vehicle_id: 0,
            seat: 0,
            seq: 1,
            age_ms: 0,
            character_hash: 0,
            model: 1,
            level: 1,
            xp: 0,
        };
        let vehicle = CoreVehicleSnapshot {
            id: 7,
            model: 42,
            position: Vec3::new(5.0, 0.0, 0.0),
            rotation: Quat {
                x: 0.0,
                y: 0.0,
                z: 1.0,
                w: 0.0,
            },
            velocity: Vec3::default(),
            health: 1000.0,
            doors: 0,
            honk: false,
            engine: true,
            flags: 0,
            driver: 1,
            owner: 1,
            occupants: Vec::new(),
            seq: 1,
            age_ms: 0,
        };
        let raw = RawState {
            tick: 5,
            server_time_ms: 10,
            world: WorldSnapshot::default(),
            players: vec![player(1, 0.0), player(2, 10.0), player(3, 900.0)],
            vehicles: vec![vehicle],
            npcs: Vec::new(),
        };
        let bytes = legacy_snapshot(&raw, 1).expect("protocol 9 snapshot");
        let decoded: ServerMessage = bincode::deserialize(&bytes).expect("decode snapshot");
        match decoded {
            ServerMessage::Snapshot(snapshot) => {
                assert_eq!(snapshot.players.len(), 2);
                assert!(snapshot.players.iter().any(|player| player.id == 1));
                assert!(snapshot.players.iter().any(|player| player.id == 2));
                assert!(!snapshot.players.iter().any(|player| player.id == 3));
                assert_eq!(snapshot.vehicles.len(), 1);
                assert_eq!(snapshot.vehicles[0].id, 7);
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[test]
    fn npc_periodic_batches_are_targeted_and_near_only() {
        use pnet_core::game_protocol::NpcSnapshot as CoreNpcSnapshot;
        let player = |id: u64, x: f32| PlayerState {
            id,
            name: format!("p{id}").into(),
            position: Vec3::new(x, 0.0, 0.0),
            velocity: Vec3::default(),
            yaw: 0.0,
            pitch: 0.0,
            health: 100.0,
            armor: 0.0,
            weapon: 0,
            flags: 1,
            vehicle_id: 0,
            seat: 0,
            seq: 1,
            age_ms: 0,
            character_hash: 0,
            model: 1,
            level: 1,
            xp: 0,
        };
        let npc = |id: u32, x: f32| CoreNpcSnapshot {
            id,
            kind: 1,
            model: 5,
            owner: 1,
            position: Vec3::new(x, 0.0, 0.0),
            velocity: Vec3::default(),
            yaw: 0.0,
            pitch: 0.0,
            flags: 0,
            vehicle: 0,
            seat: 0,
            age_ms: 0,
        };
        let raw = RawState {
            tick: 5,
            server_time_ms: 10,
            world: WorldSnapshot::default(),
            players: vec![player(1, 0.0), player(2, 500.0)],
            vehicles: Vec::new(),
            npcs: vec![npc(11, 0.0)],
        };
        let frames = npc_periodic_frames(&raw, None);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].target, Some(1));
        // Only protocol 9 players get batches: player 1 on protocol 10 gets none.
        let mut near_both = raw.clone();
        near_both.players = vec![player(1, 0.0), player(2, 10.0)];
        assert_eq!(npc_periodic_frames(&near_both, None).len(), 2);
        let only_two: HashSet<u64> = [2].into_iter().collect();
        let frames_two = npc_periodic_frames(&near_both, Some(&only_two));
        assert_eq!(frames_two.len(), 1);
        assert_eq!(frames_two[0].target, Some(2));
        assert!(npc_periodic_frames(&near_both, Some(&HashSet::new())).is_empty());
        let decoded: ServerMessage = bincode::deserialize(&frames[0].data).unwrap();
        match decoded {
            ServerMessage::NpcSnapshot(batch) => {
                assert_eq!(batch.npcs.len(), 1);
                assert_eq!(batch.npcs[0].id, 11);
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[test]
    fn endpoint_specs_parse() {
        let (zone, addr) = parse_endpoint_spec("2=127.0.0.1:4000").unwrap();
        assert_eq!(zone, ZoneId(2));
        assert_eq!(addr.port(), 4000);
        assert!(parse_endpoint_spec("2").is_err());
        assert!(parse_endpoint_spec("x=127.0.0.1:4000").is_err());
    }
}
