//! The multi-zone game cluster: the default way to run a server since 0.10.9.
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
//! The gateway also carries what crosses a border: hits, voice, boarding a car,
//! vehicle events and players' looks (see "Across the borders" below), moves the
//! borders when a place gets crowded (`borders.rs`), and lets the other zones
//! take over the area and the players of one that died.
//!
//! Gateway and zone RPC uses an HMAC-SHA256 challenge-response handshake with a
//! shared key, then ChaCha20-Poly1305 frames with a key per connection and
//! direction and a sequence number: encrypted, authenticated and replay-proof.

mod control;
pub(crate) mod packed;
mod stages;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use hmac::{Hmac, Mac};
use parking_lot::{Condvar, Mutex, RwLock};
use pnet_core::client::Protocol;
use pnet_core::crypto;
use pnet_core::game_backend::{AppFrame, GameBackend, JoinTicket, Near, JOIN_PENDING};
use pnet_core::game_protocol::{NpcSnapshot, Vec3, VehicleSnapshot, WorldSnapshot};
use pnet_core::proto10::{PlayerState, RawState, StateFrame, StateLimits};
use pnet_core::proto11::{moved_window_ms, CellFrame};
use pnet_core::throttle::{Throttle, PASSES, STAGES};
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
    ClientMessage, PlayerSnapshot as ProtoPlayerSnapshot, Quat as ProtoQuat, SeatOccupant as ProtoSeatOccupant,
    ServerMessage, ServerSnapshot, Vec3 as ProtoVec3,
};
use crate::shard_sync;
use crate::borders::Borders;
use crate::extensions::{ExtConfig, Extensions, Out, World, WorldPlayer};
use crate::state::{Core, Guest, JoinError, PlayerAdminView, ZoneTransfer, VEHICLE_INTEREST_RADIUS};
use packed::{Blob, KnownNames, PackedState, SentNames, ZoneLoad};
use stages::{Second, Sharing, Stages};
use control::{spawn_control, words, ClusterRealm, Control, ControlConfig, OrderReply, Words, ZoneOrder};
#[cfg(test)]
use crate::state::{MAX_SNAPSHOT_PLAYERS, MAX_SNAPSHOT_VEHICLES, PLAYER_INTEREST_RADIUS};

const RPC_MAGIC: [u8; 4] = *b"PNZ1";
// 3: MessageBatch (0.10.7 review): the gateway forwards client messages in batches from a per-zone thread instead of
// one blocking round trip per message on its packet loop.
// 5: a whole-state poll sends each player's name once per connection; an empty
// name repeats the one sent before (`RawStateNames`).
// 6: zone load balancing by player id (0.10.8).
// 7 (0.10.9): encrypted frames; `SetMap` moves the borders (replaces 6's
// `Balance` and `BalanceBatch`); client messages say how they reach the zone.
const RPC_VERSION: u8 = 11;
/// Magic, version, length and sequence: authenticated, not encrypted.
const RPC_HEADER_LEN: usize = 17;
const RPC_TAG_LEN: usize = 16;
const MAX_RPC_BYTES: usize = 64 * 1024 * 1024;
const RPC_KEY_LEN: usize = 32;
const RPC_AUTH_MAGIC: [u8; 8] = *b"PNZAUTH2";
const RPC_AUTH_VERSION: u8 = 2;
const RPC_AUTH_CHALLENGE_LEN: usize = 8 + 1 + 32;
const RPC_AUTH_CLIENT_LEN: usize = 1 + 32 + 32;
const RPC_AUTH_REPLY_LEN: usize = 1 + 32;
const RPC_ROLE_GATEWAY: u8 = 1;
const RPC_ROLE_PEER: u8 = 2;
const RPC_LABEL_CLIENT_AUTH: &[u8] = b"PNET/ZONE-RPC/v3/client-auth";
const RPC_LABEL_SERVER_AUTH: &[u8] = b"PNET/ZONE-RPC/v3/server-auth";
const RPC_LABEL_REQUEST_KEY: &[u8] = b"PNET/ZONE-RPC/v3/request-key";
const RPC_LABEL_REPLY_KEY: &[u8] = b"PNET/ZONE-RPC/v3/reply-key";
const MAX_ZONE_RPC_CONNECTIONS: usize = 512;
const GATEWAY_ADMIN_CHARACTER_LIMIT: u32 = 200;
const GATEWAY_ADMIN_DEFAULT_PORT: u16 = 39010;
const ZONE_TICK_MS: u64 = 33;
/// Transfers in one `ImportBatch`: stays well under the peer link timeout even
/// when the target zone is busy.
const IMPORT_BATCH_TRANSFERS: usize = 256;
/// A zone keeps a player until he is this far outside its rectangle, so
/// somebody standing on a border does not change zones with every step.
const HANDOFF_MARGIN_M: f32 = 1.5;
/// A zone whose process is gone (its port refuses, or its connection broke) for
/// this long is dead: the others take over its area, and its players join again.
const ZONE_DEAD_AFTER: Duration = Duration::from_secs(3);
/// A zone that is there and does not answer in time gets this long. It holds
/// thousands of players, and on a busy machine it is only slow: on 22 December
/// 2026 two such zones were given up after 3 s and 8,235 players sent to join
/// again, which made the machine busier.
const ZONE_STUCK_AFTER: Duration = Duration::from_secs(15);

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
    #[arg(long, default_value = "", allow_hyphen_values = true)]
    pub admins: String,
    /// Comma-separated account usernames of the server's owners: only they can take a name of --admins that nobody has yet.
    #[arg(long, default_value = "", allow_hyphen_values = true)]
    pub owners: String,
    /// Anti-cheat violations inside the window that kick a player. 0 logs only.
    #[arg(long, default_value_t = 5)]
    pub ac_strikes: u32,
    #[arg(long, default_value_t = 60)]
    pub ac_window_seconds: u64,
    /// Turn player versus player damage off.
    #[arg(long)]
    pub no_pvp: bool,
    /// Shared account-database name for this cluster. Every zone in one
    /// cluster must use the same id. Default: cluster.
    #[arg(long, default_value = "cluster", allow_hyphen_values = true)]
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
    /// Data-only JSON mods: their welcome text, and their vehicles in this
    /// zone's area.
    #[arg(long)]
    pub mods_dir: Option<PathBuf>,
    /// Stop, with a save, when standard input closes: the parent process has
    /// ended. `pnet-server serve` starts its zones like this.
    #[arg(long, hide = true)]
    pub with_parent: bool,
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
    /// Sessions per UDP front (at most 8,192).
    #[arg(long, default_value_t = 2048)]
    pub sessions: usize,
    /// UDP fronts: separate pnet servers on --port, --port + 1, ... that share
    /// the zones, the routes and the merged world. One front holds at most
    /// 8,192 sessions; four hold 32,768.
    #[arg(long, default_value_t = 1)]
    pub fronts: usize,
    /// Most players on the whole cluster (default: --sessions times --fronts).
    #[arg(long)]
    pub players: Option<usize>,
    /// UDP ports of fronts 1, 2, ... (comma-separated), when the ports after
    /// --port are taken. Front 0 is always --port.
    #[arg(long, value_delimiter = ',')]
    pub front_ports: Vec<u16>,
    /// Every front on --port itself (Linux): the system shares the clients out
    /// by their address, so a game only needs the one address.
    #[arg(long)]
    pub shared_port: bool,
    /// New players join the initial zone until it holds this many, then the
    /// zone with the fewest players. A zone refuses joins at 8,192.
    #[arg(long, default_value_t = 4096)]
    pub join_spread_at: usize,
    /// Keep the configured zone borders where they are. By default the borders
    /// move when players crowd into one zone's area, so every zone gets its
    /// share; people who stand together stay in one zone.
    #[arg(long)]
    pub fixed_borders: bool,
    /// Accepted for scripts from 0.10.8, where it was off by default.
    #[arg(long, hide = true)]
    pub balance_zones: bool,
    /// How often the borders and the zones' health are checked (ms).
    #[arg(long, default_value_t = 1000)]
    pub balance_interval_ms: u64,
    /// A zone works alone until its world is in use for this share of the time;
    /// then its borders move and its neighbours take players over. 0: the
    /// borders always follow the players, however idle the zones are.
    #[arg(long, default_value_t = stages::SHARE_AT)]
    pub share_at: f32,
    /// Most megabits a second for snapshots (0: no limit). With more players
    /// than it serves at full detail everyone gets a smaller share. Without
    /// it: four fifths of what the network card can do.
    #[arg(long)]
    pub uplink_mbit: Option<u32>,
    /// Voice range in metres (0: off).
    #[arg(long, default_value_t = 60.0)]
    pub voice_range: f32,
    /// Every character's look, for the whole cluster.
    #[arg(long, default_value = "appearances.json")]
    pub appearance_store: PathBuf,
    #[arg(long, default_value_t = 30)]
    pub tick_hz: u32,
    /// Snapshots a second for every player while the server has the time; load
    /// stages lower it.
    #[arg(long, default_value_t = 30)]
    pub snapshot_hz: u32,
    #[arg(long, default_value_t = 0)]
    pub seconds: u64,
    #[arg(long, default_value = "Praetor Cluster", allow_hyphen_values = true)]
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
    /// Most players one protocol 9 snapshot (a real game client through the bridge) carries. Default: --entities.
    /// The load bots use protocol 10 and stay at --entities.
    #[arg(long)]
    pub legacy_entities: Option<usize>,
    /// Most vehicles one protocol 9 snapshot carries. Default: --vehicles.
    #[arg(long)]
    pub legacy_vehicles: Option<usize>,
    /// Parallel snapshot build+seal+send threads.
    #[arg(long, default_value_t = 8)]
    pub snap_threads: usize,
    #[arg(long, default_value_t = 8)]
    pub handshake_workers: usize,
    /// Handshakes per IP address and second. Loopback is not counted.
    #[arg(long, default_value_t = 32)]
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
    #[arg(long, default_value = "Community", allow_hyphen_values = true)]
    pub region: String,
    /// Registry display name. Defaults to --name.
    #[arg(long, allow_hyphen_values = true)]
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
    /// Refuse protocol 10 clients.
    #[arg(long)]
    pub no_state_v10: bool,
    /// Refuse the protocol 11 state wire; players who ask for it join with 10.
    #[arg(long)]
    pub no_state_v11: bool,
    /// Offer the optional snapshot compressor.
    #[arg(long)]
    pub compress_snapshots: bool,
    /// MariaDB/MySQL URL for account sign-ins through this gateway's admin
    /// API. Also PRAETOR_DATABASE_URL.
    #[arg(long)]
    pub database_url: Option<String>,
    /// Lua/JavaScript resources, for the whole cluster.
    #[arg(long, default_value = "resources")]
    pub resources: PathBuf,
    /// Saved data of the resources.
    #[arg(long, default_value = "resource-data")]
    pub resource_data: PathBuf,
    /// Bans, blocked names and the allowlist, for the whole cluster.
    #[arg(long, default_value = "moderation.json")]
    pub moderation: PathBuf,
    /// Turn player versus player damage off (give the zones the same flag).
    #[arg(long)]
    pub no_pvp: bool,
    #[command(flatten)]
    pub map: crate::extensions::mapkit::MapArgs,
    #[command(flatten)]
    pub multimap: crate::extensions::multimap::MultimapArgs,
    #[command(flatten)]
    pub hot_reload: crate::extensions::hotreload::HotReloadArgs,
    /// Comma-separated player names with the admin menu.
    #[arg(long, default_value = "", allow_hyphen_values = true)]
    pub admins: String,
    /// Comma-separated account usernames that may use the website owner panel.
    #[arg(long, default_value = "", allow_hyphen_values = true)]
    pub owners: String,
    #[command(flatten)]
    pub identity: crate::identity::IdentityArgs,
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
    /// `AppFrame::near`: x, y, radius, also.
    near: Option<(f32, f32, f32, u64)>,
}

impl From<AppFrame> for WireAppFrame {
    fn from(frame: AppFrame) -> Self {
        Self {
            target: frame.target,
            data: frame.data,
            reliable: frame.reliable,
            close: frame.close,
            near: frame.near.map(|n| (n.x, n.y, n.radius, n.also)),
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
            near: frame.near.map(|(x, y, radius, also)| Near { x, y, radius, also }),
        }
    }
}

fn wire_frames(frames: Vec<AppFrame>) -> Vec<WireAppFrame> {
    frames.into_iter().map(WireAppFrame::from).collect()
}

fn app_frames(frames: Vec<WireAppFrame>) -> Vec<AppFrame> {
    frames.into_iter().map(AppFrame::from).collect()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RouteMove {
    player_id: u64,
    zone: ZoneId,
}

/// One join the gateway's join thread asks a zone for. `key` matches the
/// answer to the waiting session.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct JoinItem {
    key: u64,
    slot: u32,
    name: String,
    token: String,
    /// Somebody plays under this name already, wherever in the cluster.
    taken: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct JoinedWire {
    player_id: u64,
    name: String,
    /// The account behind the player: the gateway decides about admins too.
    account: Option<u64>,
    welcome: Vec<u8>,
    frames: Vec<WireAppFrame>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct JoinResultWire {
    key: u64,
    outcome: Result<JoinedWire, String>,
}

/// How a client message reaches the zone that handles it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
enum Via {
    /// The sender is in this zone.
    Own,
    /// The sender is in another zone; the message is about a player of this one.
    Guest(Guest),
    /// The sender is in this zone, but wants something in the other one (a car
    /// across the border): hand him over there first, then the message.
    Follow(ZoneId),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ClientItem {
    player_id: u64,
    via: Via,
    data: Blob,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum ZoneRequest {
    Join {
        slot: u32,
        name: String,
        token: String,
    },
    /// Joins queued by the gateway's join thread, answered in order. The
    /// gateway packet loops never wait for a zone to admit a player.
    JoinBatch {
        items: Vec<JoinItem>,
    },
    Leave {
        player_id: u64,
    },
    /// Leaves the gateway queued since its last poll of this zone.
    LeaveBatch {
        player_ids: Vec<u64>,
    },
    Message {
        player_id: u64,
        data: Vec<u8>,
    },
    /// Client messages in arrival order, as the gateway's forwarder queued
    /// them for this zone. One reply carries every resulting frame and the
    /// route moves of the one rebalance after the batch.
    MessageBatch {
        items: Vec<ClientItem>,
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
    /// Every handoff from one source zone to this zone found by one
    /// rebalance, in one round trip on the source's persistent peer link.
    ImportBatch {
        transfers: Vec<ZoneTransfer>,
    },
    /// The zone borders from now on. A map with an older epoch is ignored; a
    /// zone that is not in the map takes no new players.
    SetMap {
        epoch: u64,
        map: ZoneMap,
    },
    /// A client message handed on after its sender moved here (`Via::Follow`,
    /// or he crossed the border while it was on its way). `hops`: how many
    /// zones have passed it on already.
    PlayerMessage {
        player_id: u64,
        data: Vec<u8>,
        hops: u8,
    },
    AdminPlayers,
    AdminCharacters,
    /// Something the gateway wants done in this zone (`cluster/control.rs`).
    Order {
        order: ZoneOrder,
    },
}

impl ZoneRequest {
    /// Gateway connections serve clients; peer connections only move live
    /// handoff state and pass leaves on to the zone that has the player now.
    fn allowed_for(&self, role: RpcRole) -> bool {
        match self {
            ZoneRequest::Import { .. }
            | ZoneRequest::ImportBatch { .. }
            | ZoneRequest::PlayerMessage { .. } => role == RpcRole::Peer,
            ZoneRequest::Leave { .. } | ZoneRequest::LeaveBatch { .. } => true,
            ZoneRequest::Join { .. }
            | ZoneRequest::JoinBatch { .. }
            | ZoneRequest::Message { .. }
            | ZoneRequest::MessageBatch { .. }
            | ZoneRequest::Welcome { .. }
            | ZoneRequest::RawState
            | ZoneRequest::PollEvents
            | ZoneRequest::SetMap { .. }
            | ZoneRequest::AdminPlayers
            | ZoneRequest::AdminCharacters
            | ZoneRequest::Order { .. } => role == RpcRole::Gateway,
        }
    }

    fn label(&self) -> &'static str {
        match self {
            ZoneRequest::Join { .. } => "join",
            ZoneRequest::JoinBatch { .. } => "join_batch",
            ZoneRequest::Leave { .. } => "leave",
            ZoneRequest::LeaveBatch { .. } => "leave_batch",
            ZoneRequest::Message { .. } => "message",
            ZoneRequest::MessageBatch { .. } => "message_batch",
            ZoneRequest::Welcome { .. } => "welcome",
            ZoneRequest::RawState => "raw_state",
            ZoneRequest::PollEvents => "poll_events",
            ZoneRequest::Import { .. } => "import",
            ZoneRequest::ImportBatch { .. } => "import_batch",
            ZoneRequest::SetMap { .. } => "set_map",
            ZoneRequest::PlayerMessage { .. } => "player_message",
            ZoneRequest::AdminPlayers => "admin_players",
            ZoneRequest::AdminCharacters => "admin_characters",
            ZoneRequest::Order { .. } => "order",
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
        state: PackedState,
    },
    Events {
        frames: Vec<WireAppFrame>,
        moved: Vec<RouteMove>,
    },
    Imported {
        player_ids: Vec<u64>,
    },
    /// One result per transfer of an `ImportBatch`, in order.
    ImportedBatch {
        results: Vec<Result<Vec<u64>, String>>,
    },
    /// One result per item of a `JoinBatch`.
    JoinedBatch {
        results: Vec<JoinResultWire>,
    },
    AdminPlayers {
        players: Vec<PlayerAdminView>,
    },
    AdminCharacters {
        characters: Vec<CharacterRow>,
    },
    Order {
        reply: OrderReply,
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

/// The zone is there, but its answer did not come in time.
fn too_slow(error: &io::Error) -> bool {
    matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)
}

fn connect_stream(addr: SocketAddr, timeout: Duration) -> io::Result<TcpStream> {
    // The system answers a connection for a process that is only slow, so no answer here means the zone is gone
    // (Windows reports a closed port this way).
    let stream = TcpStream::connect_timeout(&addr, timeout.min(Duration::from_secs(2))).map_err(|error| {
        if too_slow(&error) {
            io::Error::new(io::ErrorKind::ConnectionRefused, format!("nobody answers there: {error}"))
        } else {
            error
        }
    })?;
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

/// Encrypts or decrypts one direction of a connection. The sequence number is
/// the nonce: a key is new for every connection, so a nonce never repeats.
struct RpcCipher(pnet_core::aead::Cipher);

impl RpcCipher {
    fn new(key: &[u8; RPC_KEY_LEN]) -> Self {
        Self(pnet_core::aead::Cipher::new(key))
    }

    fn nonce(seq: u64) -> [u8; 12] {
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&seq.to_be_bytes());
        nonce
    }

    fn seal(&self, seq: u64, header: &[u8], payload: &mut [u8]) -> io::Result<[u8; RPC_TAG_LEN]> {
        self.0
            .seal(Self::nonce(seq), header, payload)
            .ok_or_else(|| io::Error::other("zone RPC encryption failed"))
    }

    fn open(&self, seq: u64, header: &[u8], payload: &mut [u8], tag: &[u8; RPC_TAG_LEN]) -> io::Result<()> {
        if self.0.open(Self::nonce(seq), header, payload, *tag) {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "zone RPC frame authentication failed",
        ))
    }
}

fn random_nonce() -> io::Result<[u8; 32]> {
    let mut nonce = [0u8; 32];
    getrandom::fill(&mut nonce)
        .map_err(|error| io::Error::other(format!("random nonce failed: {error}")))?;
    Ok(nonce)
}

/// Encrypted, sequence-numbered RPC stream. `send_key` and `recv_key`
/// follow the connection direction: requests for gateway clients and peers,
/// replies for zones.
struct RpcStream {
    stream: TcpStream,
    role: RpcRole,
    send_key: RpcCipher,
    recv_key: RpcCipher,
    send_seq: u64,
    recv_seq: u64,
    /// Bytes read, for the gateway's poll statistics.
    bytes_in: u64,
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
            send_key: RpcCipher::new(&request_key),
            recv_key: RpcCipher::new(&reply_key),
            send_seq: 1,
            recv_seq: 1,
            bytes_in: 0,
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
            send_key: RpcCipher::new(&reply_key),
            recv_key: RpcCipher::new(&request_key),
            send_seq: 1,
            recv_seq: 1,
            bytes_in: 0,
        })
    }

    fn role(&self) -> RpcRole {
        self.role
    }

    fn header(len: usize, seq: u64) -> [u8; RPC_HEADER_LEN] {
        let mut header = [0u8; RPC_HEADER_LEN];
        header[..4].copy_from_slice(&RPC_MAGIC);
        header[4] = RPC_VERSION;
        header[5..9].copy_from_slice(&(len as u32).to_be_bytes());
        header[9..17].copy_from_slice(&seq.to_be_bytes());
        header
    }

    /// Serialises into the frame itself and encrypts it there: a whole-state
    /// reply of a full zone is a megabyte, and every copy of it showed.
    fn write_message(&mut self, message: &impl Serialize) -> io::Result<()> {
        let mut frame = Vec::with_capacity(256);
        frame.extend_from_slice(&[0u8; RPC_HEADER_LEN]);
        bincode::serialize_into(&mut frame, message).map_err(invalid_data)?;
        let len = frame.len() - RPC_HEADER_LEN;
        if len > MAX_RPC_BYTES {
            return Err(invalid_data("zone RPC payload is too large"));
        }
        let seq = self.send_seq;
        let header = Self::header(len, seq);
        frame[..RPC_HEADER_LEN].copy_from_slice(&header);
        let tag = self.send_key.seal(seq, &header, &mut frame[RPC_HEADER_LEN..])?;
        frame.extend_from_slice(&tag);
        // One write: a small request is one segment.
        self.stream.write_all(&frame)?;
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
        let mut payload = vec![0u8; len + RPC_TAG_LEN];
        Self::read_frame_rest(&mut self.stream, &mut payload)?;
        self.bytes_in += (RPC_HEADER_LEN + payload.len()) as u64;
        let tag: [u8; RPC_TAG_LEN] = payload[len..].try_into().expect("tag length");
        payload.truncate(len);
        self.recv_key.open(seq, &header, &mut payload, &tag)?;
        self.recv_seq = seq
            .checked_add(1)
            .ok_or_else(|| io::Error::other("zone RPC sequence exhausted"))?;
        Ok(Some(payload))
    }

    fn write_request(&mut self, request: &ZoneRequest) -> io::Result<()> {
        self.write_message(request)
    }

    fn read_request(&mut self) -> io::Result<Option<ZoneRequest>> {
        match self.read_payload()? {
            Some(payload) => Ok(Some(bincode::deserialize(&payload).map_err(invalid_data)?)),
            None => Ok(None),
        }
    }

    fn write_reply(&mut self, reply: &ZoneReply) -> io::Result<()> {
        self.write_message(reply)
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

/// Persistent connection to a zone (from the gateway, or from a peer zone for
/// handoffs). Reconnects once when the old stream closed, because a zone may
/// restart. Every request it carries is safe to repeat: a zone answers a
/// repeated handoff by refreshing the copy it already has.
struct ZoneLink {
    addr: SocketAddr,
    timeout: Duration,
    secret: [u8; RPC_KEY_LEN],
    role: RpcRole,
    stream: Mutex<Option<RpcStream>>,
    /// Reply bytes received on this link.
    bytes_in: AtomicU64,
    /// The last request failed because the answer came too late (`too_slow`).
    slow: AtomicBool,
}

impl ZoneLink {
    fn with(addr: SocketAddr, secret: [u8; RPC_KEY_LEN], timeout: Duration, role: RpcRole) -> Self {
        Self {
            addr,
            timeout,
            secret,
            role,
            stream: Mutex::new(None),
            bytes_in: AtomicU64::new(0),
            slow: AtomicBool::new(false),
        }
    }

    /// Gateway request link (admin calls): short enough that one unreachable
    /// zone cannot hold a caller for long.
    fn new(addr: SocketAddr, secret: [u8; RPC_KEY_LEN]) -> Self {
        Self::with(addr, secret, Duration::from_millis(500), RpcRole::Gateway)
    }

    /// Message forwarder link. It is off the packet loop, so a batch may take
    /// longer (a zone busy with a join ramp and handoffs answered a 5,875
    /// message batch in 0.9 s); the poller, not this link, decides health.
    fn forwarder(addr: SocketAddr, secret: [u8; RPC_KEY_LEN]) -> Self {
        Self::with(addr, secret, Duration::from_secs(3), RpcRole::Gateway)
    }

    /// Dedicated background poll link. It must fail fast so the health flag
    /// clears before a message waits on a dead zone.
    fn poller(addr: SocketAddr, secret: [u8; RPC_KEY_LEN]) -> Self {
        Self::with(addr, secret, Duration::from_millis(750), RpcRole::Gateway)
    }

    /// The gateway's join thread: a batch of joins may wait on the zone's
    /// account database.
    fn joiner(addr: SocketAddr, secret: [u8; RPC_KEY_LEN]) -> Self {
        Self::with(addr, secret, Duration::from_secs(5), RpcRole::Gateway)
    }

    /// Zone-to-zone handoff link. 0.10.7 opened a new authenticated TCP
    /// connection for every single handoff.
    fn peer(addr: SocketAddr, secret: [u8; RPC_KEY_LEN]) -> Self {
        Self::with(addr, secret, Duration::from_secs(3), RpcRole::Peer)
    }

    /// The border thread: a new map is a small request, but the zone may be
    /// busy with a crowd.
    fn borders(addr: SocketAddr, secret: [u8; RPC_KEY_LEN]) -> Self {
        Self::with(addr, secret, Duration::from_secs(2), RpcRole::Gateway)
    }

    fn request(&self, request: &ZoneRequest) -> Result<ZoneReply, String> {
        let mut guard = self.stream.lock();
        let mut last_error = String::new();
        for attempt in 0..2 {
            if guard.is_none() {
                match connect_rpc(self.addr, self.timeout, &self.secret, self.role) {
                    Ok(stream) => *guard = Some(stream),
                    Err(error) => {
                        self.slow.store(too_slow(&error), Ordering::Relaxed);
                        last_error = error.to_string();
                        if attempt == 1 || error.kind() == io::ErrorKind::PermissionDenied {
                            break;
                        }
                        continue;
                    }
                }
            }
            let stream = guard.as_mut().expect("zone stream was just connected");
            let before = stream.bytes_in;
            let result = stream.write_request(request).and_then(|_| stream.read_reply());
            match result {
                Ok(reply) => {
                    self.bytes_in
                        .fetch_add(stream.bytes_in - before, Ordering::Relaxed);
                    return Ok(reply);
                }
                Err(error) => {
                    self.slow.store(too_slow(&error), Ordering::Relaxed);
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
    for (label, path) in make_rpc_keys(out)? {
        println!("{label} key: {}", path.display());
    }
    Ok(())
}

/// Both RPC key files in `out`; never replaces one that is there.
pub(crate) fn make_rpc_keys(out: &Path) -> Result<Vec<(&'static str, PathBuf)>> {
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
    let mut made = Vec::new();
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
        made.push((label, path));
    }
    Ok(made)
}

// ---------------------------------------------------------------------------
// Zone process
// ---------------------------------------------------------------------------

/// Names of the `ServerMessage` variants, by bincode tag, for the logs.
const SERVER_MESSAGE_KINDS: [&str; 16] = [
    "welcome",
    "snapshot",
    "event",
    "kick",
    "pong",
    "voice_packet",
    "voice_pcm",
    "npc_claimed",
    "npc_snapshot",
    "appearance",
    "damaged",
    "damage_result",
    "script_event",
    "resource_start",
    "resource_chunk",
    "resource_stop",
];

/// Names of the `WorldEvent` variants, by bincode tag, for the logs.
const WORLD_EVENT_KINDS: [&str; 14] = [
    "player_joined",
    "player_left",
    "vehicle_spawned",
    "vehicle_entered",
    "vehicle_exited",
    "vehicle_door",
    "vehicle_honk",
    "chat",
    "announcement",
    "vehicle_claimed",
    "vehicle_enter_rejected",
    "vehicle_removed",
    "npc_owner",
    "npc_removed",
];

/// A short name for an application frame's message (and world event) kind.
fn frame_kind(data: &[u8]) -> &'static str {
    let tag = |at: usize| {
        data.get(at..at + 4)
            .map(|bytes| u32::from_le_bytes(bytes.try_into().expect("four bytes")) as usize)
    };
    match tag(0) {
        Some(2) => tag(4)
            .and_then(|event| WORLD_EVENT_KINDS.get(event).copied())
            .unwrap_or("event"),
        Some(kind) => SERVER_MESSAGE_KINDS.get(kind).copied().unwrap_or("unknown"),
        None => "empty",
    }
}

/// A zone fills its Welcome up to what one frame may hold, with its own short name in it. The gateway's name may be longer: then a few
/// of the players and vehicles in it have to go, which come with the snapshots anyway. Until 0.15.0 it could go out too long, and
/// the server turned the player away: in a zone with about fifteen players, on a server whose name has more than 34 letters.
fn renamed_welcome(bytes: Vec<u8>, name: &str, tick_hz: u16, snapshot_hz: u16) -> Vec<u8> {
    let Ok(ServerMessage::Welcome { player_id, admin, peers, vehicles, world, .. }) = bincode::deserialize::<ServerMessage>(&bytes) else {
        return bytes;
    };
    let server_name = name.to_string();
    crate::backend::fit_welcome(ServerMessage::Welcome { player_id, tick_hz, snapshot_hz, server_name, admin, peers, vehicles, world })
        .unwrap_or(bytes)
}

/// The bincode prefix of a `leonida:population` script event.
fn population_prefix() -> &'static [u8] {
    static PREFIX: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    PREFIX.get_or_init(|| {
        let mut bytes = bincode::serialize(&ServerMessage::ScriptEvent {
            name: POPULATION_EVENT.into(),
            payload: String::new(),
        })
        .expect("bincode of a script event cannot fail");
        // Drop the empty payload's length.
        bytes.truncate(bytes.len() - 8);
        bytes
    })
}

const POPULATION_EVENT: &str = "leonida:population";
/// So long after a change the list goes out once more.
const POPULATION_AGAIN: Duration = Duration::from_millis(2_500);

/// A zone's own population event counts only that zone's players (0.10.7
/// games announced "963 players" and "1278 players" on one shard). The
/// gateway sends the cluster's instead.
fn is_population_frame(data: &[u8]) -> bool {
    data.starts_with(population_prefix())
}

/// Request count, total and worst handler time.
#[derive(Clone, Copy, Default)]
struct Timing {
    count: u64,
    total_us: u64,
    max_us: u64,
}

impl Timing {
    fn add(&mut self, us: u64) {
        self.count += 1;
        self.total_us += us;
        self.max_us = self.max_us.max(us);
    }
}

/// What a zone did in the last 10 s; logged as "zone stats".
#[derive(Default)]
struct ZoneStats {
    requests: Mutex<HashMap<&'static str, Timing>>,
    messages: AtomicU64,
    joins: AtomicU64,
    join_failures: AtomicU64,
    leaves: AtomicU64,
    frames_queued: AtomicU64,
    frames_dropped: AtomicU64,
    population_dropped: AtomicU64,
    rebalance: Mutex<Timing>,
    handoff_rpc: Mutex<Timing>,
    handoff_transfers: AtomicU64,
    handoff_players: AtomicU64,
    handoff_rejected: AtomicU64,
    handoff_failed: AtomicU64,
    imported_players: AtomicU64,
    import_rejected: AtomicU64,
    /// Players handed over to reach something across a border.
    followed: AtomicU64,
    /// Messages that came here after their sender had crossed a border.
    passed_on: AtomicU64,
}

impl ZoneStats {
    fn request(&self, label: &'static str, us: u64) {
        self.requests.lock().entry(label).or_default().add(us);
    }

    fn report(
        &self,
        zone: ZoneId,
        players: usize,
        vehicles: usize,
        npcs: usize,
        map_epoch: u64,
        secs: f64,
    ) {
        let take = |counter: &AtomicU64| counter.swap(0, Ordering::Relaxed);
        let per_s = |count: u64| (count as f64 / secs).round() as u64;
        let mut requests: Vec<(&'static str, Timing)> =
            std::mem::take(&mut *self.requests.lock()).into_iter().collect();
        requests.sort_by(|a, b| b.1.total_us.cmp(&a.1.total_us));
        let busiest: Vec<String> = requests
            .iter()
            .take(8)
            .map(|(label, t)| {
                format!(
                    "{label}:{}/s avg {}us max {}us",
                    per_s(t.count),
                    t.total_us / t.count.max(1),
                    t.max_us
                )
            })
            .collect();
        let busy_us: u64 = requests.iter().map(|(_, t)| t.total_us).sum();
        let rebalance = std::mem::take(&mut *self.rebalance.lock());
        let handoff = std::mem::take(&mut *self.handoff_rpc.lock());
        let events = crate::backend::event_stats();
        info!(
            zone = %zone,
            players,
            vehicles,
            npcs,
            map_epoch,
            followed = take(&self.followed),
            passed_on = take(&self.passed_on),
            messages_per_s = per_s(take(&self.messages)),
            joins = take(&self.joins),
            join_failures = take(&self.join_failures),
            leaves = take(&self.leaves),
            frames_per_s = per_s(take(&self.frames_queued)),
            frames_dropped = take(&self.frames_dropped),
            population_dropped = take(&self.population_dropped),
            rpc_busy_pct = format_args!("{:.1}", busy_us as f64 / (secs * 10_000.0)),
            rebalances_per_s = per_s(rebalance.count),
            rebalance_avg_us = rebalance.total_us / rebalance.count.max(1),
            rebalance_max_us = rebalance.max_us,
            handoff_batches = handoff.count,
            handoff_avg_rtt_us = handoff.total_us / handoff.count.max(1),
            handoff_max_rtt_us = handoff.max_us,
            handoff_transfers = take(&self.handoff_transfers),
            handoff_players = take(&self.handoff_players),
            handoff_rejected = take(&self.handoff_rejected),
            handoff_failed = take(&self.handoff_failed),
            imported_players = take(&self.imported_players),
            import_rejected = take(&self.import_rejected),
            events_all_total = events.0,
            events_one_total = events.1,
            vehicle_events_near_total = events.2,
            vehicle_event_frames_total = events.3,
            requests = %busiest.join(", "),
            "zone stats"
        );
    }
}

/// Adds up how long the zone's world was in use, second by second.
struct LoadMeter {
    since: Mutex<Instant>,
    worked_us: AtomicU64,
    late_us: AtomicU64,
    last: Mutex<ZoneLoad>,
}

impl Default for LoadMeter {
    fn default() -> Self {
        Self {
            since: Mutex::new(Instant::now()),
            worked_us: AtomicU64::new(0),
            late_us: AtomicU64::new(0),
            last: Mutex::new(ZoneLoad::default()),
        }
    }
}

impl LoadMeter {
    fn worked(&self, took: Duration) {
        self.worked_us.fetch_add(took.as_micros() as u64, Ordering::Relaxed);
    }

    fn late(&self, by: Duration) {
        self.late_us.fetch_max(by.as_micros() as u64, Ordering::Relaxed);
    }

    fn read(&self, players: usize) -> ZoneLoad {
        let mut last = self.last.lock();
        let mut since = self.since.lock();
        let past = since.elapsed();
        if past >= Duration::from_secs(1) {
            let worked = self.worked_us.swap(0, Ordering::Relaxed) as f32;
            last.busy = (worked / past.as_micros().max(1) as f32).min(9.0);
            last.tick_late_ms = (self.late_us.swap(0, Ordering::Relaxed) / 1000) as u32;
            *since = Instant::now();
        }
        last.players = players as u32;
        *last
    }
}

struct ZoneContext {
    zone_id: ZoneId,
    /// The borders and their epoch (0: the ones from the command line).
    map: RwLock<(u64, Arc<ZoneMap>)>,
    /// Persistent handoff links to every peer zone.
    peer_links: HashMap<ZoneId, ZoneLink>,
    stats: ZoneStats,
    core: Arc<Mutex<Core>>,
    backend: Arc<PraetorBackend>,
    events: Mutex<Vec<WireAppFrame>>,
    /// How much of its time this zone works, for the gateway's load stages.
    load: LoadMeter,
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
    /// When the last rebalance after a message batch ran.
    last_rebalance: Mutex<Instant>,
    /// How long looking for players across a border takes here.
    rebalance_us: AtomicU64,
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
        let peer_links = peers
            .iter()
            .map(|(zone, addr)| (*zone, ZoneLink::peer(*addr, peer_key)))
            .collect();
        Self {
            zone_id,
            map: RwLock::new((0, Arc::new(map))),
            peer_links,
            stats: ZoneStats::default(),
            core,
            backend,
            gateway_key,
            peer_key,
            events: Mutex::new(Vec::new()),
            load: LoadMeter::default(),
            moved: Mutex::new(Vec::new()),
            uncertain: Mutex::new(HashMap::new()),
            last_handoff: Mutex::new(HashMap::new()),
            handoff: Mutex::new(()),
            last_rebalance: Mutex::new(Instant::now()),
            rebalance_us: AtomicU64::new(0),
        }
    }

    /// The whole zone for the gateway. The world is locked for the copy only.
    fn state(&self, names: &mut SentNames) -> PackedState {
        let core = self.core.lock();
        let started = Instant::now();
        let rows = core.raw_rows();
        drop(core);
        self.load.worked(started.elapsed());
        let load = self.load.read(rows.ids.len());
        names.pack(rows, load, |ids| self.core.lock().names_of(ids))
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
        let before = frames.len();
        let frames: Vec<AppFrame> = frames
            .into_iter()
            .filter(|frame| !(frame.target.is_none() && is_population_frame(&frame.data)))
            .collect();
        let population = (before - frames.len()) as u64;
        if population > 0 {
            self.stats
                .population_dropped
                .fetch_add(population, Ordering::Relaxed);
        }
        if frames.is_empty() {
            return;
        }
        self.stats
            .frames_queued
            .fetch_add(frames.len() as u64, Ordering::Relaxed);
        let mut events = self.events.lock();
        const MAX_QUEUED_FRAMES: usize = 16_384;
        if events.len() + frames.len() > MAX_QUEUED_FRAMES {
            let drop = events.len() + frames.len() - MAX_QUEUED_FRAMES;
            let current = events.len();
            events.drain(..drop.min(current));
            self.stats
                .frames_dropped
                .fetch_add(drop.min(current) as u64, Ordering::Relaxed);
        }
        events.extend(frames.into_iter().map(WireAppFrame::from));
    }

    fn take_events(&self) -> Vec<WireAppFrame> {
        std::mem::take(&mut *self.events.lock())
    }

    fn set_map(&self, epoch: u64, map: ZoneMap) {
        let mut current = self.map.write();
        if epoch <= current.0 {
            return;
        }
        let rect = map.rect(self.zone_id).cloned();
        *current = (epoch, Arc::new(map));
        drop(current);
        match rect {
            Some(rect) => debug!(zone = %self.zone_id, epoch, ?rect, "zone borders moved"),
            None => warn!(zone = %self.zone_id, epoch, "this zone has no area in the new map"),
        }
    }

    /// Move every player whose anchor is outside this zone's rectangle to the
    /// zone that owns the anchor. Vehicle occupants move together with the
    /// vehicle. New owner routes are queued in `moved` for the gateway.
    fn rebalance(&self) {
        let started = Instant::now();
        // One zone for everything: nobody can be outside.
        if self.map.read().1.zones().all(|zone| zone == self.zone_id) {
            return;
        }
        let _handoff = self.handoff.lock();
        let map = self.map.read().1.clone();
        let mine = map.rect(self.zone_id).cloned();
        let mut handled: HashSet<u64> = HashSet::new();
        for _round in 0..4 {
            let crossings: Vec<(u64, ZoneId)> = self
                .core
                .lock()
                .zone_anchors()
                .into_iter()
                .filter(|(player_id, _)| !handled.contains(player_id))
                .filter_map(|(player_id, position)| {
                    if mine.as_ref().is_some_and(|rect| {
                        position.x >= rect.min_x - HANDOFF_MARGIN_M
                            && position.x < rect.max_x + HANDOFF_MARGIN_M
                            && position.y >= rect.min_y - HANDOFF_MARGIN_M
                            && position.y < rect.max_y + HANDOFF_MARGIN_M
                    }) {
                        return None;
                    }
                    match map.owner_at(position.x, position.y) {
                        Some(zone) if zone != self.zone_id => Some((player_id, zone)),
                        _ => None,
                    }
                })
                .collect();
            if crossings.is_empty() || self.hand_over(crossings, &mut handled) == 0 {
                break;
            }
        }
        let took = started.elapsed().as_micros() as u64;
        self.rebalance_us.store(took.min(20_000), Ordering::Relaxed);
        self.stats.rebalance.lock().add(took);
    }

    fn apply_moves(&self, moves: &mut Vec<(u64, ClientMessage)>, frames: &mut Vec<WireAppFrame>) {
        // Short holds: a tick or a state poll gets its turn in between.
        for part in moves.chunks(2_048) {
            let (events, held) = self.backend.apply_moves(part);
            frames.extend(wire_frames(events));
            self.load.worked(held);
        }
        moves.clear();
    }

    /// Hands players (each with the car he is in and everybody else in it) to
    /// the given zones, in `ImportBatch` chunks on the persistent peer links.
    /// The caller holds the `handoff` lock. Returns how many transfers went.
    fn hand_over(&self, crossings: Vec<(u64, ZoneId)>, handled: &mut HashSet<u64>) -> usize {
        let mut by_target: HashMap<ZoneId, Vec<(ZoneTransfer, Vec<u64>)>> = HashMap::new();
        {
            let core = self.core.lock();
            for (player_id, target_zone) in crossings {
                // A vehicle's other occupants travel with the first of them.
                if !handled.insert(player_id) {
                    continue;
                }
                if !self.peer_links.contains_key(&target_zone) {
                    warn!(
                        zone = %self.zone_id,
                        player = player_id,
                        target = %target_zone,
                        "missing peer endpoint for zone handoff"
                    );
                    continue;
                }
                let Some(transfer) = core.export_zone_transfer(player_id) else {
                    continue;
                };
                let ids: Vec<u64> = transfer.players.iter().map(|p| p.profile.id).collect();
                handled.extend(ids.iter().copied());
                by_target.entry(target_zone).or_default().push((transfer, ids));
            }
        }
        let mut committed = 0;
        for (target_zone, batch) in by_target {
            let link = &self.peer_links[&target_zone];
            for chunk in batch.chunks(IMPORT_BATCH_TRANSFERS) {
                let transfers: Vec<ZoneTransfer> =
                    chunk.iter().map(|(transfer, _)| transfer.clone()).collect();
                let rpc_started = Instant::now();
                let reply = link.request(&ZoneRequest::ImportBatch { transfers });
                self.stats
                    .handoff_rpc
                    .lock()
                    .add(rpc_started.elapsed().as_micros() as u64);
                let results = match reply {
                    Ok(ZoneReply::ImportedBatch { results }) if results.len() == chunk.len() => {
                        results
                    }
                    other => {
                        let reason = match other {
                            Ok(reply) => format!("unexpected handoff reply: {reply:?}"),
                            Err(error) => error,
                        };
                        let earlier = self
                            .stats
                            .handoff_failed
                            .fetch_add(chunk.len() as u64, Ordering::Relaxed);
                        if earlier < 8 {
                            warn!(
                                zone = %self.zone_id,
                                target = %target_zone,
                                transfers = chunk.len(),
                                "zone handoff failed: {reason}"
                            );
                        }
                        // The target may have imported them: remember it, so a
                        // leave before the retry is forwarded there too.
                        for (_, ids) in chunk {
                            self.remember_uncertain(ids, target_zone);
                        }
                        continue;
                    }
                };
                for ((transfer, ids), result) in chunk.iter().zip(results) {
                    match result {
                        Ok(player_ids) => {
                            let removed = self.core.lock().remove_zone_transfer(transfer);
                            self.clear_uncertain(ids);
                            {
                                let mut last = self.last_handoff.lock();
                                for id in ids {
                                    last.insert(*id, target_zone);
                                }
                            }
                            self.moved.lock().extend(ids.iter().map(|id| RouteMove {
                                player_id: *id,
                                zone: target_zone,
                            }));
                            self.stats.handoff_transfers.fetch_add(1, Ordering::Relaxed);
                            self.stats
                                .handoff_players
                                .fetch_add(player_ids.len() as u64, Ordering::Relaxed);
                            debug!(
                                from = %self.zone_id,
                                to = %target_zone,
                                players = player_ids.len(),
                                vehicles = transfer.vehicles.len(),
                                removed,
                                "zone handoff committed"
                            );
                            committed += 1;
                        }
                        Err(message) => {
                            let earlier =
                                self.stats.handoff_rejected.fetch_add(1, Ordering::Relaxed);
                            if earlier < 8 {
                                warn!(
                                    zone = %self.zone_id,
                                    players = ?ids,
                                    target = %target_zone,
                                    "zone handoff rejected: {message}"
                                );
                            }
                        }
                    }
                }
            }
        }
        committed
    }

    /// `Via::Follow`: the player goes to the zone that has what he reached for
    /// (a car across the border), and his message after him. If he does not get
    /// it (the seat is taken), that zone hands him back by position.
    fn follow(&self, player_id: u64, target: ZoneId, data: Vec<u8>) -> Vec<AppFrame> {
        let moved = {
            let _handoff = self.handoff.lock();
            self.hand_over(vec![(player_id, target)], &mut HashSet::new()) > 0
        };
        if !moved {
            // Still here: this zone answers as it can. Or over the border
            // already, on his own way there.
            return self.act(player_id, data, 0);
        }
        self.stats.followed.fetch_add(1, Ordering::Relaxed);
        if let Some(link) = self.peer_links.get(&target) {
            if let Err(error) = link.request(&ZoneRequest::PlayerMessage { player_id, data, hops: 1 }) {
                warn!(zone = %self.zone_id, player = player_id, target = %target, "message after a handoff was lost: {error}");
            }
        }
        Vec::new()
    }

    /// Something a player does, in the zone that has him. For a moment after
    /// he crossed a border the gateway still sends here: the zone that took him
    /// over gets it then. Without that "get into the car" right after a border
    /// was answered with "unknown player".
    fn act(&self, player_id: u64, data: Vec<u8>, hops: u8) -> Vec<AppFrame> {
        let gone_to = {
            // Not while he is being handed over: what he does would change the
            // copy that is about to be thrown away.
            let _handoff = self.handoff.lock();
            let gone_to = if self.core.lock().has_player(player_id) || hops >= 3 {
                None
            } else {
                self.last_handoff.lock().get(&player_id).copied()
            };
            match gone_to.and_then(|zone| self.peer_links.get(&zone)) {
                Some(link) => link,
                None => return self.backend.message(player_id, &data),
            }
        };
        self.stats.passed_on.fetch_add(1, Ordering::Relaxed);
        let request = ZoneRequest::PlayerMessage { player_id, data, hops: hops + 1 };
        if let Err(error) = gone_to.request(&request) {
            warn!(zone = %self.zone_id, player = player_id, "a message for the next zone was lost: {error}");
        }
        Vec::new()
    }

    /// Import one handoff. Never takes the handoff lock: 0.10.7 refused an
    /// import while this zone handed someone off ("zone handoff busy"), and two
    /// zones handing off in opposite directions refused each other over and
    /// over at a busy border. The core lock alone keeps an import whole.
    fn import(&self, transfer: ZoneTransfer) -> Result<Vec<u64>, String> {
        let result = self.core.lock().import_zone_transfer(transfer);
        match &result {
            Ok(player_ids) => {
                self.clear_last_handoff(player_ids);
                self.stats
                    .imported_players
                    .fetch_add(player_ids.len() as u64, Ordering::Relaxed);
            }
            Err(message) => {
                let earlier = self.stats.import_rejected.fetch_add(1, Ordering::Relaxed);
                if earlier < 8 {
                    warn!(zone = %self.zone_id, "zone import rejected: {message}");
                }
            }
        }
        result
    }

    /// One leave from the gateway (or forwarded by a peer zone).
    fn leave(&self, player_ids: &[u64]) -> Vec<WireAppFrame> {
        self.stats.leaves.fetch_add(player_ids.len() as u64, Ordering::Relaxed);
        // Wait for an in-flight outbound handoff to finish, so the leave sees
        // its committed target and can forward to it when needed.
        let (mut frames, targets) = {
            let _handoff = self.handoff.lock();
            let frames = wire_frames(self.backend.leave_many(player_ids));
            let mut targets: BTreeMap<ZoneId, Vec<u64>> = BTreeMap::new();
            for player_id in player_ids {
                let mut of = self.take_uncertain(*player_id);
                if let Some(last) = self.take_last_handoff(*player_id) {
                    if last != self.zone_id && !of.contains(&last) {
                        of.push(last);
                    }
                }
                for target in of {
                    targets.entry(target).or_default().push(*player_id);
                }
            }
            (frames, targets)
        };
        for (target, ids) in targets {
            // In 0.4.0 the other zone refused this request, and nobody looked at its answer: whoever left right after he had
            // crossed a border stood there until the gateway noticed that he was nobody's.
            let answer = match self.peer_links.get(&target) {
                Some(link) => link.request(&ZoneRequest::LeaveBatch { player_ids: ids.clone() }),
                None => Err("no such peer".to_string()),
            };
            match answer {
                Ok(ZoneReply::Ok { frames: more }) => frames.extend(more),
                Ok(other) => {
                    warn!(zone = %self.zone_id, players = ids.len(), target = %target, "forwarded leave refused: {other:?}");
                    self.remember_uncertain(&ids, target);
                }
                Err(error) => {
                    warn!(zone = %self.zone_id, players = ids.len(), target = %target, "forwarded leave failed: {error}");
                    self.remember_uncertain(&ids, target);
                }
            }
        }
        frames
    }

    fn join(&self, slot: u32, name: &str, token: &str) -> Result<JoinedWire, String> {
        self.joined(self.backend.join(slot, name, token))
    }

    fn join_many(&self, items: Vec<JoinItem>) -> Vec<JoinResultWire> {
        let (keys, asked): (Vec<_>, Vec<_>) =
            items.into_iter().map(|item| (item.key, (item.name, item.token, item.taken))).unzip();
        keys.into_iter()
            .zip(self.backend.join_many(&asked))
            .map(|(key, outcome)| JoinResultWire { key, outcome: self.joined(outcome) })
            .collect()
    }

    fn joined(&self, outcome: Result<JoinTicket, String>) -> Result<JoinedWire, String> {
        match outcome {
            Ok(ticket) => {
                self.stats.joins.fetch_add(1, Ordering::Relaxed);
                Ok(JoinedWire {
                    account: self.core.lock().player_account(ticket.player_id),
                    player_id: ticket.player_id,
                    name: ticket.name,
                    welcome: ticket.welcome,
                    frames: wire_frames(ticket.frames),
                })
            }
            Err(message) => {
                self.stats.join_failures.fetch_add(1, Ordering::Relaxed);
                Err(message)
            }
        }
    }
}

fn handle_zone_request(ctx: &ZoneContext, request: ZoneRequest) -> ZoneReply {
    match request {
        ZoneRequest::Join { slot, name, token } => match ctx.join(slot, &name, &token) {
            Ok(joined) => ZoneReply::Joined {
                player_id: joined.player_id,
                name: joined.name,
                welcome: joined.welcome,
                frames: joined.frames,
            },
            Err(message) => ZoneReply::Error { message },
        },
        ZoneRequest::JoinBatch { items } => ZoneReply::JoinedBatch {
            results: ctx.join_many(items),
        },
        ZoneRequest::Leave { player_id } => ZoneReply::Ok {
            frames: ctx.leave(&[player_id]),
        },
        ZoneRequest::LeaveBatch { player_ids } => ZoneReply::Ok {
            frames: ctx.leave(&player_ids),
        },
        ZoneRequest::Message { player_id, data } => {
            ctx.stats.messages.fetch_add(1, Ordering::Relaxed);
            let frames = wire_frames(ctx.act(player_id, data, 0));
            ctx.rebalance();
            let moved = ctx.take_moved();
            ZoneReply::MessageResult { frames, moved }
        }
        ZoneRequest::MessageBatch { items } => {
            // One rebalance per batch, not per message: a rebalance walks every
            // player of the zone, so per message it grew with players squared.
            ctx.stats
                .messages
                .fetch_add(items.len() as u64, Ordering::Relaxed);
            let mut frames = Vec::new();
            // Nine messages in ten say where somebody is now. They are decoded
            // before the world is locked, and applied together: the lock is
            // held for the moves, not for the reading.
            let mut moves: Vec<(u64, ClientMessage)> = Vec::with_capacity(items.len());
            for item in items {
                if item.via == Via::Own && crate::backend::is_move(&item.data.0) {
                    if let Ok(message) = bincode::deserialize(&item.data.0) {
                        moves.push((item.player_id, message));
                    }
                    continue;
                }
                // What a player does comes after what he moved before it.
                ctx.apply_moves(&mut moves, &mut frames);
                let started = Instant::now();
                frames.extend(wire_frames(match item.via {
                    Via::Own => ctx.act(item.player_id, item.data.0, 0),
                    Via::Guest(guest) => ctx.backend.guest_message(guest, &item.data.0),
                    Via::Follow(target) => ctx.follow(item.player_id, target, item.data.0),
                }));
                ctx.load.worked(started.elapsed());
            }
            ctx.apply_moves(&mut moves, &mut frames);
            // At most every 20 ms: a border crossing still moves within one
            // or two batches, and the zone tick reconciles every ~250 ms. It
            // looks at every player, so in a full zone it comes less often.
            let due = {
                let mut last = ctx.last_rebalance.lock();
                let pause = Duration::from_millis(20).max(Duration::from_micros(
                    20 * ctx.rebalance_us.load(Ordering::Relaxed),
                ));
                if last.elapsed() >= pause {
                    *last = Instant::now();
                    true
                } else {
                    false
                }
            };
            if due {
                ctx.rebalance();
            }
            let moved = ctx.take_moved();
            ZoneReply::MessageResult { frames, moved }
        }
        ZoneRequest::Welcome { player_id } => ZoneReply::Welcome {
            bytes: ctx.backend.welcome(player_id),
        },
        ZoneRequest::RawState => ZoneReply::RawState {
            state: ctx.state(&mut SentNames::default()),
        },
        ZoneRequest::PollEvents => ZoneReply::Events {
            frames: ctx.take_events(),
            moved: ctx.take_moved(),
        },
        ZoneRequest::Import { transfer } => match ctx.import(transfer) {
            Ok(player_ids) => ZoneReply::Imported { player_ids },
            Err(message) => ZoneReply::Error { message },
        },
        ZoneRequest::ImportBatch { transfers } => ZoneReply::ImportedBatch {
            results: transfers
                .into_iter()
                .map(|transfer| ctx.import(transfer))
                .collect(),
        },
        ZoneRequest::SetMap { epoch, map } => {
            ctx.set_map(epoch, map);
            ZoneReply::Ok { frames: Vec::new() }
        }
        ZoneRequest::PlayerMessage { player_id, data, hops } => {
            let frames = ctx.act(player_id, data, hops);
            // The sender's gateway polls these; the peer that asked does not.
            ctx.push_frames(frames);
            ZoneReply::Ok { frames: Vec::new() }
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
        ZoneRequest::Order { order } => ZoneReply::Order {
            reply: control::carry_out(&ctx.core, order),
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
    let mut names = SentNames::default();
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let role = conn.role();
        match conn.read_request() {
            Ok(Some(request)) => {
                let request_name = request.label();
                let reply = if request.allowed_for(role) {
                    let started = Instant::now();
                    let reply = if matches!(request, ZoneRequest::RawState) {
                        // Names once per connection (`SentNames`).
                        ZoneReply::RawState {
                            state: ctx.state(&mut names),
                        }
                    } else {
                        handle_zone_request(&ctx, request)
                    };
                    ctx.stats
                        .request(request_name, started.elapsed().as_micros() as u64);
                    reply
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
        let mut last_reconcile = Instant::now();
        let mut last_report = Instant::now();
        let mut tick = Timing::default();
        let mut due = Instant::now();
        // Offset each zone's reconciliation so opposite border crossings do
        // not always retry in lockstep.
        let reconcile_every = Duration::from_millis(250 + (ctx.zone_id.0 as u64 % 7) * 23);
        while !stop.load(Ordering::Relaxed) {
            let started = Instant::now();
            ctx.load.late(started.saturating_duration_since(due));
            let frames = ctx.backend.tick();
            ctx.push_frames(frames);
            ctx.load.worked(started.elapsed());
            tick.add(started.elapsed().as_micros() as u64);
            // No periodic NPC batches here. 0.10.7 built one for every player
            // of the zone ten times a second and sent them through the gateway
            // to protocol 10 bots that never read them (the 8,000 bot run: up
            // to 80,000 frames a second on the gateway's tick). The gateway
            // builds them from the merged state for its protocol 9 sessions;
            // protocol 10 sessions get NPCs in their state frames.
            if last_report.elapsed() >= Duration::from_secs(10) {
                let secs = last_report.elapsed().as_secs_f64();
                last_report = Instant::now();
                let (players, vehicles, npcs) = {
                    let core = ctx.core.lock();
                    (core.player_count(), core.vehicle_count(), core.npc_count())
                };
                info!(
                    zone = %ctx.zone_id,
                    ticks_per_s = format_args!("{:.1}", tick.count as f64 / secs),
                    tick_avg_us = tick.total_us / tick.count.max(1),
                    tick_max_us = tick.max_us,
                    "zone tick"
                );
                tick = Timing::default();
                ctx.stats
                    .report(ctx.zone_id, players, vehicles, npcs, ctx.map.read().0, secs);
            }
            // Retry a handoff whose reply was lost even when the player stops
            // sending messages after crossing the border.
            if last_reconcile.elapsed() >= reconcile_every {
                last_reconcile = Instant::now();
                ctx.rebalance();
            }
            // On a grid, so a full zone's tick does not get slower with the
            // time it takes; after a real stall it starts from now.
            due += Duration::from_millis(ZONE_TICK_MS);
            let now = Instant::now();
            if due + Duration::from_millis(4 * ZONE_TICK_MS) < now {
                due = now;
            }
            thread::sleep(due.saturating_duration_since(now).max(Duration::from_millis(1)));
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
    initial_core.set_owners(&args.owners);
    initial_core.set_ac(args.ac_strikes, args.ac_window_seconds.saturating_mul(1_000));
    initial_core.set_zone_id(zone_id);
    // 62 ids a second since the last start, and it starts over after two
    // years.
    initial_core.start_ids_at((crate::state::now_ms() / 16) as u32);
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
    // The zones of a cluster have the same list: one of them says it.
    if args.id == 1 {
        initial_core.tell_admin_names_of_nobody();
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
    let admin_token = crate::admin_token();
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
    let mut manifests = args.mods_dir.as_deref().map(crate::mods::load).unwrap_or_default();
    for manifest in &mut manifests {
        manifest
            .vehicles
            .retain(|vehicle| map.owner_at(vehicle.x, vehicle.y) == Some(zone_id));
    }
    crate::backend::apply_mod_vehicles(&core, &manifests);
    let backend_slot: Arc<Mutex<Option<Arc<PraetorBackend>>>> = Arc::new(Mutex::new(None));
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
                server_name: format!("PRAETOR zone {}", args.id),
                owners: Vec::new(),
                // The gateway decides how many come in.
                places: 0,
            },
            auth_db,
            auth_cache.clone(),
            backend_slot.clone(),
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
    let backend = Arc::new(
        // Voice, looks and resources are the gateway's; the zone checks hits.
        PraetorBackend::new(core.clone(), auth_cache, &manifests, 0.0).with_extensions(ExtConfig {
            pvp: !args.no_pvp,
            ..Default::default()
        }).in_cluster(),
    );
    *backend_slot.lock() = Some(backend.clone());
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
    // The zone admin API (players, kick, ban, characters) answers only while
    // the shard state is Running; a zone has no supervisor loop of its own.
    crate::lifecycle::begin_run(stop.clone());
    // A stop from the system saves the players first.
    ctrlc::set_handler(crate::lifecycle::request_exit).context("install shutdown handler")?;
    if args.with_parent {
        let stop = stop.clone();
        thread::Builder::new().name("parent-watch".into()).spawn(move || {
            let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
            stop.store(true, Ordering::Relaxed);
        })?;
    }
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
///
/// Every zone's list is sorted by id, so this is a merge of sorted lists, not
/// a sort; one zone's state is taken as it is.
fn merge_raw_states(
    states: &[(ZoneId, Arc<RawState>)],
    routes: &HashMap<u64, ZoneId>,
    threads: usize,
) -> (Arc<RawState>, Vec<ZoneId>) {
    if let [(zone, state)] = states {
        return (state.clone(), vec![*zone; state.vehicles.len()]);
    }
    let mut tick = 0u64;
    let mut server_time_ms = 0u64;
    let mut world: Option<WorldSnapshot> = None;
    let mut vehicles: HashMap<u64, (ZoneId, &VehicleSnapshot)> = HashMap::new();
    let mut npcs: HashMap<u32, &NpcSnapshot> = HashMap::new();
    // (id, zone's place in `states`, index)
    let mut lists: Vec<Vec<(u64, u16, u32)>> = Vec::with_capacity(states.len());
    for (place, (zone_id, state)) in states.iter().enumerate() {
        tick = tick.max(state.tick);
        server_time_ms = server_time_ms.max(state.server_time_ms);
        // The clocks of the zones agree (`ZoneOrder::Follow`), except in a
        // zone that just restarted: it starts again at revision 0.
        if world.is_none_or(|world| world.revision < state.world.revision) {
            world = Some(state.world);
        }
        lists.push(
            state
                .players
                .iter()
                .enumerate()
                .map(|(index, player)| (player.id, place as u16, index as u32))
                .collect(),
        );
        for vehicle in &state.vehicles {
            if vehicles.contains_key(&vehicle.id) && routes.get(&vehicle.owner) != Some(zone_id) {
                continue;
            }
            vehicles.insert(vehicle.id, (*zone_id, vehicle));
        }
        for npc in &state.npcs {
            npcs.entry(npc.id).or_insert(npc);
        }
    }
    while lists.len() > 1 {
        let mut next = Vec::with_capacity(lists.len().div_ceil(2));
        let mut pairs = lists.into_iter();
        while let Some(a) = pairs.next() {
            next.push(match pairs.next() {
                Some(b) => merge_sorted(&a, &b),
                None => a,
            });
        }
        lists = next;
    }
    let mut order = lists.pop().unwrap_or_default();
    // Somebody in two zones at once is being handed over: the zone his route
    // names has the newer copy.
    order.dedup_by(|later, kept| {
        if later.0 != kept.0 {
            return false;
        }
        if routes.get(&later.0) == Some(&states[later.1 as usize].0) {
            *kept = *later;
        }
        true
    });
    let gather = |part: &[(u64, u16, u32)]| -> Vec<PlayerState> {
        part.iter()
            .map(|(_, place, index)| states[*place as usize].1.players[*index as usize].clone())
            .collect()
    };
    let size = order.len().div_ceil(threads.max(1)).max(4_096);
    let players: Vec<PlayerState> = if order.len() <= size {
        gather(&order)
    } else {
        let parts: Vec<Vec<PlayerState>> = thread::scope(|scope| {
            let running: Vec<_> = order.chunks(size).map(|part| scope.spawn(|| gather(part))).collect();
            running.into_iter().map(|run| run.join().expect("gather players")).collect()
        });
        let mut all = Vec::with_capacity(order.len());
        for mut part in parts {
            all.append(&mut part);
        }
        all
    };
    let mut vehicles: Vec<(ZoneId, &VehicleSnapshot)> = vehicles.into_values().collect();
    vehicles.sort_unstable_by_key(|(_, vehicle)| vehicle.id);
    let vehicle_zones: Vec<ZoneId> = vehicles.iter().map(|(zone, _)| *zone).collect();
    let vehicles: Vec<VehicleSnapshot> = vehicles.into_iter().map(|(_, vehicle)| vehicle.clone()).collect();
    let mut npcs: Vec<NpcSnapshot> = npcs.into_values().cloned().collect();
    npcs.sort_unstable_by_key(|npc| npc.id);
    (
        Arc::new(RawState {
            tick,
            server_time_ms,
            world: world.unwrap_or_default(),
            players,
            vehicles,
            npcs,
        }),
        vehicle_zones,
    )
}

fn merge_sorted(a: &[(u64, u16, u32)], b: &[(u64, u16, u32)]) -> Vec<(u64, u16, u32)> {
    let mut out = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if a[i].0 <= b[j].0 {
            out.push(a[i]);
            i += 1;
        } else {
            out.push(b[j]);
            j += 1;
        }
    }
    out.extend_from_slice(&a[i..]);
    out.extend_from_slice(&b[j..]);
    out
}

/// The clock the zone pollers share and the merger's wake-up. Every zone is
/// asked for its state at the same moment, so one merge right after holds the
/// newest state of all of them (0.10.8 polled each zone on its own phase and
/// merged twice as often to make up for it).
struct Beat {
    start: Instant,
    /// Time between two polls of a zone, in microseconds: once per snapshot
    /// pass while that is cheap, and further apart when the state is large.
    every_us: AtomicU64,
    /// One pass of the snapshots.
    pass: Duration,
    fresh: Mutex<()>,
    ready: Condvar,
}

impl Beat {
    fn new(snapshot_hz: u16) -> Self {
        let pass = Duration::from_micros(1_000_000 / u64::from(u32::from(snapshot_hz.max(1)) * PASSES));
        let beat = Self {
            start: Instant::now(),
            every_us: AtomicU64::new(0),
            pass,
            fresh: Mutex::new(()),
            ready: Condvar::new(),
        };
        beat.every_us.store(beat.fastest().as_micros() as u64, Ordering::Relaxed);
        beat
    }

    fn fastest(&self) -> Duration {
        self.pass.clamp(Duration::from_millis(12), Duration::from_millis(50))
    }

    /// The first beat after now, as time since `start`.
    fn next(&self) -> Duration {
        let every = self.every_us.load(Ordering::Relaxed).max(1);
        let now = self.start.elapsed().as_micros() as u64;
        Duration::from_micros((now / every + 1) * every)
    }

    /// The slowest beat at a stage (`stages::beat`).
    fn slowest(&self, stage: usize) -> Duration {
        (self.pass * stages::beat(stage)).max(Duration::from_millis(25))
    }

    /// Adjusts the beat to what one round (poll and merge) costs: at most a
    /// third of the time goes into it.
    fn cost(&self, took: Duration, stage: usize) {
        let wanted = (took * 3).clamp(self.fastest(), self.slowest(stage).max(self.fastest())).as_micros() as u64;
        let now = self.every_us.load(Ordering::Relaxed);
        // Quick to slow down, slow to speed up.
        let next = if wanted > now { (now + wanted) / 2 } else { (now * 15 + wanted) / 16 };
        self.every_us.store(next, Ordering::Relaxed);
    }

    fn notify(&self) {
        let _fresh = self.fresh.lock();
        self.ready.notify_all();
    }

    fn wait(&self, limit: Duration) {
        let mut fresh = self.fresh.lock();
        self.ready.wait_for(&mut fresh, limit);
    }
}

/// Cached state and events for one zone. A dedicated poller thread refreshes
/// it so the gateway packet loops never wait on a zone for snapshots or ticks.
struct ZoneCache {
    /// Shared, so the merger reads it without copying 30,000 players.
    state: Mutex<Option<Arc<RawState>>>,
    /// How busy the zone says it is.
    load: Mutex<ZoneLoad>,
    /// Bumped (shared by every zone of the gateway) each time a poll brings a
    /// new state, so the merged view is rebuilt only then.
    generation: Arc<AtomicU64>,
    /// States received from this zone.
    version: AtomicU64,
    /// Since when it has not answered.
    down_since: Mutex<Option<Instant>>,
    /// The last failure was an answer that came too late, not a zone that is gone.
    slow: AtomicBool,
    events: Mutex<Vec<WireAppFrame>>,
    moved: Mutex<Vec<RouteMove>>,
    /// Leaves for this zone. The poller sends them together; a zone that was
    /// down gets them when it answers again, so it does not keep a ghost.
    pending_leaves: Mutex<Vec<u64>>,
    healthy: AtomicBool,
    /// Frames dropped because the gateway's tick did not take them in time.
    dropped_frames: AtomicU64,
    /// Whole-state polls in the last report window: count, time, bytes.
    raw_polls: Mutex<Timing>,
    raw_bytes: AtomicU64,
    leaves_sent: AtomicU64,
}

impl ZoneCache {
    fn new(generation: Arc<AtomicU64>) -> Self {
        Self {
            state: Mutex::new(None),
            load: Mutex::new(ZoneLoad::default()),
            generation,
            version: AtomicU64::new(0),
            down_since: Mutex::new(None),
            slow: AtomicBool::new(false),
            events: Mutex::new(Vec::new()),
            moved: Mutex::new(Vec::new()),
            pending_leaves: Mutex::new(Vec::new()),
            healthy: AtomicBool::new(true),
            dropped_frames: AtomicU64::new(0),
            raw_polls: Mutex::new(Timing::default()),
            raw_bytes: AtomicU64::new(0),
            leaves_sent: AtomicU64::new(0),
        }
    }

    fn push_events(&self, frames: Vec<WireAppFrame>) {
        if frames.is_empty() {
            return;
        }
        let mut events = self.events.lock();
        // Message replies come through here too since the batched forwarder.
        const MAX_QUEUED_FRAMES: usize = 65_536;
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

/// Client messages waiting for one zone, one list per UDP front: a front's
/// packet loop only pushes to its own, so sixteen of them never wait for each
/// other. The zone's forwarder threads (`lanes`) each empty some of the lists
/// and send what they find as `MessageBatch` requests; a player's messages stay
/// in order, because he is on one front.
struct MessageQueue {
    lists: Vec<Mutex<Vec<ClientItem>>>,
    lanes: Vec<Lane>,
    waiting: AtomicU64,
    dropped: AtomicU64,
    peak: AtomicU64,
}

#[derive(Default)]
struct Lane {
    asleep: AtomicBool,
    lock: Mutex<()>,
    ready: Condvar,
}

/// Most messages queued for one zone before new ones are dropped (counted and
/// logged): about two seconds of 60,000 players at 10 Hz each.
const MAX_QUEUED_MESSAGES: u64 = 1_200_000;
/// Most messages, and payload bytes, in one batch request.
const MAX_BATCH_MESSAGES: usize = 8_192;
const MAX_BATCH_BYTES: usize = 4 * 1024 * 1024;

impl MessageQueue {
    fn new(fronts: usize) -> Self {
        let fronts = fronts.max(1);
        Self {
            lists: (0..fronts).map(|_| Mutex::default()).collect(),
            lanes: (0..fronts.div_ceil(4).clamp(1, 4)).map(|_| Lane::default()).collect(),
            waiting: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            peak: AtomicU64::new(0),
        }
    }

    fn push(&self, front: u16, player_id: u64, via: Via, data: Vec<u8>) {
        let waiting = self.waiting.fetch_add(1, Ordering::Relaxed);
        if waiting >= MAX_QUEUED_MESSAGES {
            self.waiting.fetch_sub(1, Ordering::Relaxed);
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let front = front as usize % self.lists.len();
        self.lists[front].lock().push(ClientItem {
            player_id,
            via,
            data: Blob(data),
        });
        let lane = &self.lanes[front % self.lanes.len()];
        // Only a sleeping forwarder is woken: one call per batch, not one per
        // movement sample.
        if lane.asleep.swap(false, Ordering::AcqRel) {
            let _held = lane.lock.lock();
            lane.ready.notify_one();
        }
    }

    /// Waits up to `wait` for the first message, then takes what is queued in
    /// this lane's lists.
    fn take(&self, lane: usize, wait: Duration) -> Vec<ClientItem> {
        let mut batch = Vec::new();
        for round in 0..2 {
            for (front, list) in self.lists.iter().enumerate() {
                if front % self.lanes.len() != lane {
                    continue;
                }
                let mut list = list.lock();
                if batch.is_empty() {
                    std::mem::swap(&mut batch, &mut *list);
                } else {
                    batch.append(&mut list);
                }
            }
            if !batch.is_empty() || round == 1 {
                break;
            }
            let own = &self.lanes[lane];
            let mut held = own.lock.lock();
            own.asleep.store(true, Ordering::Release);
            // Something may have come between the look and the flag.
            let empty = self
                .lists
                .iter()
                .enumerate()
                .all(|(front, list)| front % self.lanes.len() != lane || list.lock().is_empty());
            if empty {
                own.ready.wait_for(&mut held, wait);
            }
            own.asleep.store(false, Ordering::Release);
        }
        self.peak.fetch_max(self.waiting.load(Ordering::Relaxed), Ordering::Relaxed);
        self.waiting.fetch_sub(batch.len() as u64, Ordering::Relaxed);
        batch
    }

    fn len(&self) -> usize {
        self.waiting.load(Ordering::Relaxed) as usize
    }
}

/// Splits what was waiting into requests of a bounded size.
fn batches(mut items: Vec<ClientItem>) -> Vec<Vec<ClientItem>> {
    let mut out = Vec::new();
    while !items.is_empty() {
        let mut bytes = 0;
        let count = items
            .iter()
            .take(MAX_BATCH_MESSAGES)
            .take_while(|item| {
                bytes += item.data.0.len() + 32;
                bytes <= MAX_BATCH_BYTES
            })
            .count()
            .max(1);
        let rest = items.split_off(count);
        out.push(items);
        items = rest;
    }
    out
}

/// Shortest gap between two message batches to one zone while few messages wait.
const FORWARD_EVERY: Duration = Duration::from_millis(4);

/// Forwards one zone's queued client messages in batches over its own link,
/// so neither the packet loop nor the state poller waits on message replies.
/// Reply frames and route moves go into the zone cache; the gateway tick emits
/// and applies them, as it does for polled events. Logs a line every 10 s.
fn spawn_message_forwarder(
    zone: ZoneId,
    link: Arc<ZoneLink>,
    queue: Arc<MessageQueue>,
    lane: usize,
    cache: Arc<ZoneCache>,
    stop: Arc<AtomicBool>,
) {
    let name = format!("zone-forward-{zone}-{lane}");
    let _ = thread::Builder::new().name(name).spawn(move || {
        let mut sent = 0u64;
        let mut rounds = 0u64;
        let mut failed = 0u64;
        let mut largest = 0usize;
        let mut rtt_total_us = 0u64;
        let mut rtt_max_us = 0u64;
        let mut last_report = Instant::now();
        let mut was_failing = false;
        let mut last_send = Instant::now() - FORWARD_EVERY;
        while !stop.load(Ordering::Relaxed) {
            // At most one batch every few ms unless a lot is waiting: a batch
            // per round trip sent 1,200 tiny batches a second to each zone,
            // each with its own rebalance, RPC and MAC.
            if queue.len() < 256 {
                if let Some(rest) = FORWARD_EVERY.checked_sub(last_send.elapsed()) {
                    thread::sleep(rest);
                }
            }
            let waiting = queue.take(lane, Duration::from_millis(100));
            if !waiting.is_empty() {
                last_send = Instant::now();
            }
            for batch in batches(waiting) {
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
                            rounds += 1;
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
                        lane,
                        messages_per_s = (sent as f64 / secs).round() as u64,
                        batches_per_s = (rounds as f64 / secs).round() as u64,
                        avg_batch = sent / rounds.max(1),
                        largest_batch = largest,
                        avg_rtt_us = rtt_total_us / rounds.max(1),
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
                rounds = 0;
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
    beat: Arc<Beat>,
) {
    let name = format!("zone-poll-{zone}");
    let _ = thread::Builder::new().name(name).spawn(move || {
        // The whole state on the shared beat; events, route moves and leaves every 15 ms.
        let mut next_raw = Duration::ZERO;
        let mut names = KnownNames::default();
        while !stop.load(Ordering::Relaxed) {
            let started = Instant::now();
            let was_healthy = cache.healthy.load(Ordering::Relaxed);
            let mut healthy = true;
            let raw_due = beat.start.elapsed() >= next_raw || !was_healthy;
            let raw_reply = if raw_due {
                next_raw = beat.next();
                let bytes_before = link.bytes_in.load(Ordering::Relaxed);
                let reply = link.request(&ZoneRequest::RawState);
                cache
                    .raw_polls
                    .lock()
                    .add(started.elapsed().as_micros() as u64);
                cache.raw_bytes.fetch_add(
                    link.bytes_in.load(Ordering::Relaxed).saturating_sub(bytes_before),
                    Ordering::Relaxed,
                );
                Some(reply)
            } else {
                None
            };
            match raw_reply {
                None => {}
                Some(Ok(ZoneReply::RawState { state })) => {
                    let load = state.load;
                    match names.unpack(state) {
                        Some(state) => {
                            *cache.load.lock() = load;
                            *cache.state.lock() = Some(Arc::new(state));
                            cache.version.fetch_add(1, Ordering::Release);
                            cache.generation.fetch_add(1, Ordering::AcqRel);
                            beat.notify();
                        }
                        None => warn!(zone = %zone, "the zone sent a broken state"),
                    }
                }
                Some(Ok(other)) => {
                    healthy = false;
                    if was_healthy {
                        warn!(zone = %zone, "unexpected raw state reply: {other:?}");
                    }
                }
                Some(Err(error)) => {
                    healthy = false;
                    // When the server ends, its zones do too, often a moment before the gateway.
                    if was_healthy && !crate::lifecycle::ending() {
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
                        if was_healthy && !crate::lifecycle::ending() {
                            warn!(zone = %zone, "zone event poll failed: {error}");
                        }
                    }
                }
            }
            if healthy {
                // Every leave queued since the last poll, in one request.
                let leaves: Vec<u64> = {
                    let pending = cache.pending_leaves.lock();
                    pending.iter().take(4096).copied().collect()
                };
                if !leaves.is_empty() {
                    match link.request(&ZoneRequest::LeaveBatch {
                        player_ids: leaves.clone(),
                    }) {
                        Ok(reply) => {
                            match reply {
                                ZoneReply::Ok { frames } => cache.push_events(frames),
                                other => warn!(
                                    zone = %zone,
                                    leaves = leaves.len(),
                                    "unexpected leave batch reply: {other:?}"
                                ),
                            }
                            let sent: HashSet<u64> = leaves.iter().copied().collect();
                            cache
                                .pending_leaves
                                .lock()
                                .retain(|id| !sent.contains(id));
                            cache
                                .leaves_sent
                                .fetch_add(sent.len() as u64, Ordering::Relaxed);
                        }
                        Err(error) => {
                            healthy = false;
                            if was_healthy {
                                warn!(
                                    zone = %zone,
                                    leaves = leaves.len(),
                                    "leave batch failed: {error}"
                                );
                            }
                        }
                    }
                }
            }
            if healthy && !was_healthy {
                info!(zone = %zone, "zone poll recovered");
            }
            if healthy {
                *cache.down_since.lock() = None;
            } else {
                cache.slow.store(link.slow.load(Ordering::Relaxed), Ordering::Relaxed);
                cache.down_since.lock().get_or_insert(started);
            }
            cache.healthy.store(healthy, Ordering::Relaxed);
            let rest = Duration::from_millis(15).saturating_sub(started.elapsed());
            let to_beat = next_raw.saturating_sub(beat.start.elapsed());
            let rest = if healthy { rest.min(to_beat) } else { rest.max(Duration::from_millis(100)) };
            if !rest.is_zero() {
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
    legacy_snapshot_in(&MergedView::new(0, (Arc::new(raw.clone()), Vec::new())), player_id)
}

fn proto_player_snapshot(player: &PlayerState) -> ProtoPlayerSnapshot {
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
    }
}

fn proto_vehicle_snapshot(vehicle: &VehicleSnapshot) -> crate::protocol::VehicleSnapshot {
    crate::protocol::VehicleSnapshot {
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
    }
}

/// How many snapshots an entity of the mirror may be missing from the merged
/// world before its slot is given up. A zone handoff (the gateway polls the
/// zones one by one) and a poll that raced a handoff hide a player for a
/// moment; a legacy client keeps a remote for 3 s without a snapshot entry,
/// so a slot held this long never shows up as a leave and re-enter.
const LEGACY_MIRROR_GRACE: u16 = 40;

/// The other entities one protocol 9 client had in its last snapshot, with
/// the number of snapshots each was missing (0 = in the last merged world).
/// Kept per player by the gateway: at most one snapshot cap of entries.
#[derive(Default, Clone)]
struct LegacyMirror {
    players: Vec<(u64, u16)>,
    vehicles: Vec<(u64, u16)>,
}

/// Keep the `cap` nearest ids (ties on the id).
fn keep_nearest_legacy(ranked: &mut Vec<(f32, u64)>, cap: usize) {
    let order = |a: &(f32, u64), b: &(f32, u64)| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1));
    if cap == 0 {
        ranked.clear();
    } else if ranked.len() > cap {
        ranked.select_nth_unstable_by(cap, order);
        ranked.truncate(cap);
    }
}

/// The neighbour set of one protocol 9 snapshot under the server's view
/// limits: the other players and the vehicles within their radii, in which
/// every entity of `prev` that is still in range keeps its slot. A slot is
/// given up only when its entity leaves the radius or is gone for longer than
/// `LEGACY_MIRROR_GRACE`; a new entity is taken only when a slot is free (the
/// nearest one).
///
/// A protocol 9 client builds a whole new body for every entity that enters
/// its snapshot and drops the body of every entity that leaves. A window
/// re-chosen from scratch every tick (the nearest ones) turns a crowd around
/// the player, or cars driving past, into a stream of spawns and despawns
/// that the client cannot keep up with: its frame rate falls, bodies stay
/// missing, and each miss queues another spawn. Holding the set keeps the
/// client's world still while it stands in a crowd, and the grace keeps a
/// slot through a zone handoff instead of swapping the body for the next
/// neighbour and back.
fn legacy_mirror_next(
    view: &MergedView,
    limits: &StateLimits,
    player_id: u64,
    prev: Option<&LegacyMirror>,
) -> Option<LegacyMirror> {
    let raw = &view.raw;
    let index = view.legacy();
    let me = &raw.players[*index.by_id.get(&player_id)?];

    // The receiver is always in its own snapshot: one slot of the player cap.
    let player_cap = limits.max_players.max(1) - 1;
    let player_radius = limits.player_radius.max(0.0);
    let player_radius2 = player_radius * player_radius;
    let mut players: Vec<(u64, u16)> = Vec::new();
    for &(id, misses) in prev.map(|mirror| mirror.players.as_slice()).unwrap_or_default() {
        match index.by_id.get(&id) {
            Some(&i) => {
                let player = &raw.players[i];
                if player.id != player_id && dist_sq(player.position, me.position) <= player_radius2 {
                    players.push((id, 0));
                }
            }
            None if misses + 1 < LEGACY_MIRROR_GRACE => players.push((id, misses + 1)),
            None => {}
        }
    }
    players.truncate(player_cap);
    if players.len() < player_cap {
        let held: HashSet<u64> = players.iter().map(|&(id, _)| id).collect();
        let mut fresh: Vec<(f32, u64)> =
            MergedView::near(&index.player_cells, me.position, LEGACY_GRID_CELL, player_radius)
                .into_iter()
                .map(|i| &raw.players[i])
                .filter(|player| player.id != player_id && !held.contains(&player.id))
                .filter_map(|player| {
                    let d = dist_sq(player.position, me.position);
                    (d <= player_radius2).then_some((d, player.id))
                })
                .collect();
        keep_nearest_legacy(&mut fresh, player_cap - players.len());
        players.extend(fresh.into_iter().map(|(_, id)| (id, 0)));
    }

    let vehicle_cap = limits.max_vehicles;
    let vehicle_radius = limits.vehicle_radius.max(0.0);
    let vehicle_radius2 = vehicle_radius * vehicle_radius;
    let mut vehicles: Vec<(u64, u16)> = Vec::new();
    for &(id, misses) in prev.map(|mirror| mirror.vehicles.as_slice()).unwrap_or_default() {
        match index.vehicle_by_id.get(&id) {
            Some(&i) => {
                let vehicle = &raw.vehicles[i];
                if dist_sq(vehicle.position, me.position) <= vehicle_radius2 {
                    vehicles.push((id, 0));
                }
            }
            None if misses + 1 < LEGACY_MIRROR_GRACE => vehicles.push((id, misses + 1)),
            None => {}
        }
    }
    vehicles.truncate(vehicle_cap);
    if vehicles.len() < vehicle_cap {
        let held: HashSet<u64> = vehicles.iter().map(|&(id, _)| id).collect();
        let mut fresh: Vec<(f32, u64)> =
            MergedView::near(&index.vehicle_cells, me.position, LEGACY_GRID_CELL, vehicle_radius)
                .into_iter()
                .map(|i| &raw.vehicles[i])
                .filter(|vehicle| !held.contains(&vehicle.id))
                .filter_map(|vehicle| {
                    let d = dist_sq(vehicle.position, me.position);
                    (d <= vehicle_radius2).then_some((d, vehicle.id))
                })
                .collect();
        keep_nearest_legacy(&mut fresh, vehicle_cap - vehicles.len());
        vehicles.extend(fresh.into_iter().map(|(_, id)| (id, 0)));
    }

    Some(LegacyMirror { players, vehicles })
}

/// The protocol 9 snapshot bytes for the entities in `mirror` plus the receiver.
fn legacy_snapshot_bytes(
    view: &MergedView,
    player_id: u64,
    mirror: &LegacyMirror,
) -> Option<Vec<u8>> {
    let raw = &view.raw;
    let index = view.legacy();
    let me = &raw.players[*index.by_id.get(&player_id)?];
    let mut players: Vec<ProtoPlayerSnapshot> = mirror
        .players
        .iter()
        .filter_map(|(id, _)| index.by_id.get(id).map(|&i| proto_player_snapshot(&raw.players[i])))
        .collect();
    players.push(proto_player_snapshot(me));
    players.sort_by_key(|player| player.id);

    let mut vehicles: Vec<crate::protocol::VehicleSnapshot> = mirror
        .vehicles
        .iter()
        .filter_map(|(id, _)| {
            index
                .vehicle_by_id
                .get(id)
                .map(|&i| proto_vehicle_snapshot(&raw.vehicles[i]))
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

/// One protocol 9 snapshot with the default view limits and no history.
#[cfg(test)]
fn legacy_snapshot_in(view: &MergedView, player_id: u64) -> Option<Vec<u8>> {
    let mirror = legacy_mirror_next(view, &StateLimits::default(), player_id, None)?;
    legacy_snapshot_bytes(view, player_id, &mirror)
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
    /// Players and vehicles sorted by id.
    raw: Arc<RawState>,
    /// The zone that runs each of `raw.vehicles`.
    vehicle_zones: Vec<ZoneId>,
    built: Instant,
    /// The world as protocol 11 players get it.
    cells: std::sync::OnceLock<Arc<CellFrame>>,
    /// The one before, to tell who moved since, and how far back that counts.
    cells_before: Mutex<Option<Arc<CellFrame>>>,
    window_ms: u64,
    threads: usize,
    frame: std::sync::OnceLock<Arc<StateFrame>>,
    /// Built on the first protocol 9 snapshot only: a cluster of protocol 10
    /// bots never needs it (3 ms of every 30,000-player merge).
    legacy: std::sync::OnceLock<LegacyIndex>,
}

/// Players by id and grids of players and vehicles, for protocol 9 snapshots.
struct LegacyIndex {
    by_id: HashMap<u64, usize>,
    vehicle_by_id: HashMap<u64, usize>,
    player_cells: HashMap<(i32, i32), Vec<usize>>,
    vehicle_cells: HashMap<(i32, i32), Vec<usize>>,
}

/// Cell side of the merged-state grid for protocol 9 lookups: the largest
/// interest radius a server normally uses (VEHICLE_INTEREST_RADIUS).
const LEGACY_GRID_CELL: f32 = VEHICLE_INTEREST_RADIUS;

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
    fn new(generation: u64, (raw, vehicle_zones): (Arc<RawState>, Vec<ZoneId>)) -> Self {
        Self {
            generation,
            raw,
            vehicle_zones,
            built: Instant::now(),
            cells: std::sync::OnceLock::new(),
            cells_before: Mutex::new(None),
            window_ms: 75,
            threads: 1,
            frame: std::sync::OnceLock::new(),
            legacy: std::sync::OnceLock::new(),
        }
    }

    fn after(self, before: Option<Arc<CellFrame>>, window_ms: u64, threads: usize) -> Self {
        Self {
            cells_before: Mutex::new(before),
            window_ms,
            threads,
            ..self
        }
    }

    fn cells(&self) -> Arc<CellFrame> {
        self.cells
            .get_or_init(|| {
                let before = self.cells_before.lock().take();
                Arc::new(CellFrame::build(self.raw.clone(), self.threads, before.as_deref(), self.window_ms))
            })
            .clone()
    }

    fn world(&self) -> crate::protocol::WorldSnapshot {
        crate::protocol::WorldSnapshot {
            clock_seconds: self.raw.world.clock_seconds,
            day: self.raw.world.day,
            weather: self.raw.world.weather,
            revision: self.raw.world.revision,
        }
    }

    fn player(&self, id: u64) -> Option<&PlayerState> {
        let i = self.raw.players.binary_search_by_key(&id, |player| player.id).ok()?;
        Some(&self.raw.players[i])
    }

    fn vehicle_zone(&self, id: u64) -> Option<ZoneId> {
        let i = self.raw.vehicles.binary_search_by_key(&id, |vehicle| vehicle.id).ok()?;
        self.vehicle_zones.get(i).copied()
    }

    /// The players within `radius` of a place in any zone, nearest first, at
    /// most `cap`.
    fn players_within(&self, x: f32, y: f32, radius: f32, cap: usize) -> Vec<u64> {
        let at = Vec3::new(x, y, 0.0);
        let limit = radius * radius;
        let mut near: Vec<(f32, u64)> =
            MergedView::near(&self.legacy().player_cells, at, LEGACY_GRID_CELL, radius)
                .into_iter()
                .filter_map(|i| {
                    let player = &self.raw.players[i];
                    let (dx, dy) = (player.position.x - x, player.position.y - y);
                    let d = dx * dx + dy * dy;
                    (d <= limit).then_some((d, player.id))
                })
                .collect();
        keep_nearest_legacy(&mut near, cap);
        near.into_iter().map(|(_, id)| id).collect()
    }

    fn legacy(&self) -> &LegacyIndex {
        self.legacy.get_or_init(|| {
            let raw = &self.raw;
            let mut by_id = HashMap::with_capacity(raw.players.len());
            let mut player_cells: HashMap<(i32, i32), Vec<usize>> = HashMap::new();
            let mut vehicle_by_id = HashMap::with_capacity(raw.vehicles.len());
            for (i, player) in raw.players.iter().enumerate() {
                by_id.insert(player.id, i);
                player_cells
                    .entry(grid_cell(player.position, LEGACY_GRID_CELL))
                    .or_default()
                    .push(i);
            }
            let mut vehicle_cells: HashMap<(i32, i32), Vec<usize>> = HashMap::new();
            for (i, vehicle) in raw.vehicles.iter().enumerate() {
                vehicle_by_id.insert(vehicle.id, i);
                vehicle_cells
                    .entry(grid_cell(vehicle.position, LEGACY_GRID_CELL))
                    .or_default()
                    .push(i);
            }
            LegacyIndex {
                by_id,
                vehicle_by_id,
                player_cells,
                vehicle_cells,
            }
        })
    }

    /// Indices in the cells that can hold anything within `radius` of a position
    /// (every cell is `size` wide).
    fn near(
        cells: &HashMap<(i32, i32), Vec<usize>>,
        at: Vec3,
        size: f32,
        radius: f32,
    ) -> Vec<usize> {
        let (cx, cy) = grid_cell(at, size);
        let reach = (radius.max(0.0) / size).ceil() as i32;
        let mut out = Vec::new();
        for dx in -reach..=reach {
            for dy in -reach..=reach {
                if let Some(list) = cells.get(&(cx.saturating_add(dx), cy.saturating_add(dy))) {
                    out.extend_from_slice(list);
                }
            }
        }
        out
    }

    fn frame(&self) -> Arc<StateFrame> {
        self.frame
            .get_or_init(|| Arc::new(StateFrame::build((*self.raw).clone())))
            .clone()
    }
}

/// Most frames waiting for one UDP front's next tick before the oldest go.
const MAX_FRONT_QUEUE: usize = 65_536;
/// Joins in one `JoinBatch`.
const MAX_JOIN_BATCH: usize = 256;
/// A finished join that no session took for this long is left again, so the
/// zone does not keep a player whose client gave up.
const UNCLAIMED_JOIN_MS: u128 = 30_000;
/// Those with a log line of their own in one sweep.
const UNCLAIMED_LINES: usize = 10;

/// A session's join, as the packet loop asks for it again until it is done.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct JoinKey {
    front: u16,
    slot: u32,
    name: String,
    token: String,
}

struct Joined {
    player_id: u64,
    name: String,
    welcome: Vec<u8>,
    frames: Vec<AppFrame>,
}

enum JoinState {
    /// Queued for, or in flight on, the join thread. `requested`: the name that this join keeps free until it is over, if nobody
    /// plays under it.
    Waiting { requested: Option<String> },
    Done {
        outcome: Result<Joined, String>,
        at: Instant,
    },
}

/// What the gateway did in the last 10 s; logged as "cluster gateway".
#[derive(Default)]
struct GatewayStats {
    /// Frames from the zones (and the gateway's own) by message kind: count, bytes.
    kinds: Mutex<HashMap<&'static str, (u64, u64)>>,
    targeted: AtomicU64,
    broadcast: AtomicU64,
    unrouted: AtomicU64,
    front_dropped: AtomicU64,
    population_dropped: AtomicU64,
    population_sent: AtomicU64,
    route_moves: AtomicU64,
    /// Since start, for the metrics endpoint (`route_moves` is reset by the
    /// stats line): players whose zone changed, as the gateway saw it.
    route_moves_total: AtomicU64,
    /// Players whose zone changed because a border moved, since start.
    balance_moves_total: AtomicU64,
    /// Times the borders moved, since start.
    border_moves: AtomicU64,
    /// Across the borders: voice packets and the frames they became, hits on
    /// players of another zone, cars boarded across a border, vehicle events
    /// near a place, looks sent, messages over the flood limit.
    voice_packets: AtomicU64,
    voice_frames: AtomicU64,
    border_hits: AtomicU64,
    border_boards: AtomicU64,
    near_events: AtomicU64,
    looks_sent: AtomicU64,
    flooded: AtomicU64,
    /// Players of dead zones sent to join again.
    rejoined: AtomicU64,
    /// Age of the merged world when a front took it for its snapshots.
    snapshot_age: Mutex<Timing>,
    /// Frames sent to one player / to every player, since start.
    targeted_total: AtomicU64,
    broadcast_total: AtomicU64,
    dispatch: Mutex<Timing>,
    merges: Mutex<Timing>,
    /// The same, never reset, for the load stages.
    merge_count: AtomicU64,
    merge_us: AtomicU64,
    joins_queued: AtomicU64,
    joins_ok: AtomicU64,
    joins_failed: AtomicU64,
    join_batches: Mutex<Timing>,
    joins_unclaimed: AtomicU64,
    leaves: AtomicU64,
}

struct ZoneNow {
    id: u16,
    players: usize,
    up: bool,
    busy: f32,
    tick_late_ms: u32,
}

struct LoadNow {
    players: usize,
    places: usize,
    snapshot_hz: u32,
    stage: usize,
    /// The most that one snapshot shows now, where it is crowded.
    crowd_bytes: u32,
    second: Second,
    sharing: bool,
    zones: Vec<ZoneNow>,
}

impl LoadNow {
    fn json(&self) -> serde_json::Value {
        let percent = |share: f32| (share * 100.0).round();
        let stage = STAGES[self.stage];
        serde_json::json!({
            "players": self.players,
            "places": self.places,
            "stage": self.stage,
            "stage_name": stage.name,
            "snapshots_per_s": stage.hz(self.snapshot_hz),
            "crowd_bytes": self.crowd_bytes,
            "stages": STAGES.len(),
            "snapshot_percent": percent(self.second.pass),
            "late_percent": percent(self.second.late),
            "merge_percent": percent(self.second.merge),
            "sharing": self.sharing,
            "zones": self.zones.iter().map(|zone| serde_json::json!({
                "id": zone.id,
                "players": zone.players,
                "up": zone.up,
                "busy_percent": percent(zone.busy),
                "tick_late_ms": zone.tick_late_ms,
            })).collect::<Vec<_>>(),
        })
    }
}

/// Players the gateway and the zones disagree about, and since when.
#[derive(Default)]
struct Doubts {
    missing: HashMap<u64, Instant>,
    unknown: HashMap<u64, Instant>,
}

/// A join or a border crossing is settled long before this.
const DOUBT: Duration = Duration::from_secs(2);

/// Why nobody can join while no zone answers.
const NO_ZONE: &str = "no zone is available";
const FULL: &str = "the server is full";

/// What the load stages work with: `--share-at`, `--uplink-mbit`, and the
/// throttle that every UDP front reads.
#[derive(Clone)]
struct LoadPlan {
    /// Places on the whole cluster.
    max_players: usize,
    share_at: f32,
    uplink_mbit: u32,
    throttle: Arc<Throttle>,
}

struct ClusterBackend {
    plan: LoadPlan,
    /// The stage and what the last second measured.
    stage_line: Mutex<(usize, Second)>,
    /// Whether busy zones hand players to their neighbours now.
    sharing: AtomicBool,
    zones: Vec<(ZoneId, Arc<ZoneLink>)>,
    by_zone: HashMap<ZoneId, Arc<ZoneLink>>,
    /// Whether crowded zones move their borders, and how often the border
    /// thread looks (ms).
    balance_zones: bool,
    balance_interval_ms: u64,
    caches: HashMap<ZoneId, Arc<ZoneCache>>,
    /// Client messages per zone, sent by that zone's forwarder thread.
    queues: HashMap<ZoneId, Arc<MessageQueue>>,
    generation: Arc<AtomicU64>,
    /// The latest merged world, rebuilt by the merger thread. Snapshot passes
    /// only take a reference: none of them waits for a merge.
    merged: Mutex<Option<Arc<MergedView>>>,
    /// When somebody last needed the player grid: the merger builds it then.
    index_wanted: Mutex<Option<Instant>>,
    /// The same for the protocol 11 and protocol 10 worlds.
    cells_wanted: Mutex<Option<Instant>>,
    frame_wanted: Mutex<Option<Instant>>,
    voice_range: f32,
    /// Looks, scripts, chat commands and the admin menu.
    control: Control,
    /// The borders as they are now.
    map: RwLock<ZoneMap>,
    flood: Flood,
    /// View limits of this gateway (--radius, --entities, --vehicle-radius,
    /// --vehicles), used for its protocol 10 and protocol 9 snapshots.
    state_limits: StateLimits,
    /// Limits for protocol 9 snapshots only (--legacy-entities, --legacy-vehicles):
    /// a real game client can be shown more players than a protocol 10 bot.
    legacy_limits: StateLimits,
    /// The entities each protocol 9 client had in its last snapshot, so a
    /// crowded place keeps a stable set of neighbours (see `legacy_mirror_next`).
    /// Over several locks: one lock for every protocol 9 snapshot of every
    /// front made them take turns.
    mirror: Vec<Mutex<HashMap<u64, LegacyMirror>>>,
    initial_zone: ZoneId,
    routes: RwLock<HashMap<u64, ZoneId>>,
    names: Mutex<HashMap<u64, String>>,
    /// The account of each player who has one.
    accounts_of: Mutex<HashMap<u64, u64>>,
    /// Lower-case names of every player and every join in flight, so a join's
    /// name check is one lookup (0.10.7 scanned every name, on the packet loop).
    taken_names: Mutex<HashSet<String>>,
    /// The UDP front that serves each player.
    fronts_of: RwLock<HashMap<u64, u16>>,
    /// Frames waiting for each front's tick.
    front_queues: Vec<Mutex<Vec<AppFrame>>>,
    dispatch_lock: Mutex<()>,
    /// The Welcome each player joined with; a client that repeats its confirm
    /// gets it again without a zone round trip on the packet loop.
    welcomes: Mutex<HashMap<u64, Vec<u8>>>,
    joins: Mutex<HashMap<JoinKey, JoinState>>,
    /// With the name, the token, and whether somebody plays under this name.
    join_queue: Mutex<Vec<(JoinKey, String, String, bool)>>,
    /// The account service whose tickets count, and whether everybody needs one. Set once at the start.
    who: OnceLock<(Option<Arc<crate::identity::Service>>, bool)>,
    join_ready: Condvar,
    /// Joins each zone's join thread has sent and not had answered yet, so
    /// parallel batches still spread by load.
    joins_in_flight: Mutex<HashMap<ZoneId, usize>>,
    /// The cluster-wide population event: when it was sent last, the signature
    /// of its roster, and the change that goes out once more.
    population: Mutex<(Option<Instant>, u64, Option<Instant>)>,
    last_report: Mutex<Instant>,
    last_sweep: Mutex<Instant>,
    stats: GatewayStats,
    join_spread_at: usize,
    server_name: String,
    tick_hz: u16,
    snapshot_hz: u16,
    stop: Arc<AtomicBool>,
    control_thread: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for ClusterBackend {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl ClusterBackend {
    #[allow(clippy::too_many_arguments)]
    fn new(
        mut zone_addrs: Vec<(ZoneId, SocketAddr)>,
        initial_zone: ZoneId,
        server_name: String,
        tick_hz: u16,
        snapshot_hz: u16,
        gateway_key: [u8; RPC_KEY_LEN],
        fronts: usize,
        join_spread_at: usize,
        balance_zones: bool,
        balance_interval_ms: u64,
        plan: LoadPlan,
        state_limits: StateLimits,
        legacy_limits: StateLimits,
        configured: ZoneMap,
        voice_range: f32,
        control: Control,
    ) -> Arc<Self> {
        zone_addrs.sort_by_key(|(zone, _)| *zone);
        let stop = Arc::new(AtomicBool::new(false));
        let generation = Arc::new(AtomicU64::new(0));
        let beat = Arc::new(Beat::new(snapshot_hz));
        let mut zones = Vec::new();
        let mut by_zone = HashMap::new();
        let mut border_links = HashMap::new();
        let mut caches = HashMap::new();
        let mut queues = HashMap::new();
        let mut join_links: HashMap<ZoneId, Arc<ZoneLink>> = HashMap::new();
        for (zone, addr) in zone_addrs {
            join_links.insert(zone, Arc::new(ZoneLink::joiner(addr, gateway_key)));
            let link = Arc::new(ZoneLink::new(addr, gateway_key));
            by_zone.insert(zone, link.clone());
            border_links.insert(zone, Arc::new(ZoneLink::borders(addr, gateway_key)));
            zones.push((zone, link));
            let cache = Arc::new(ZoneCache::new(generation.clone()));
            caches.insert(zone, cache.clone());
            let queue = Arc::new(MessageQueue::new(fronts as usize));
            queues.insert(zone, queue.clone());
            for lane in 0..queue.lanes.len() {
                spawn_message_forwarder(
                    zone,
                    Arc::new(ZoneLink::forwarder(addr, gateway_key)),
                    queue.clone(),
                    lane,
                    cache.clone(),
                    stop.clone(),
                );
            }
            spawn_zone_poller(
                zone,
                Arc::new(ZoneLink::poller(addr, gateway_key)),
                cache,
                stop.clone(),
                beat.clone(),
            );
        }
        let fronts = fronts.max(1);
        let backend = Arc::new(Self {
            zones,
            by_zone,
            balance_zones,
            plan,
            stage_line: Mutex::new((0, Second::default())),
            sharing: AtomicBool::new(false),
            balance_interval_ms: balance_interval_ms.max(100),
            caches,
            queues,
            generation,
            merged: Mutex::new(None),
            index_wanted: Mutex::new(None),
            cells_wanted: Mutex::new(None),
            frame_wanted: Mutex::new(None),
            voice_range: voice_range.clamp(0.0, 500.0),
            control,
            map: RwLock::new(configured.clone()),
            flood: Flood::new(),
            state_limits,
            legacy_limits,
            mirror: (0..SHARDS).map(|_| Mutex::new(HashMap::new())).collect(),
            initial_zone,
            routes: RwLock::new(HashMap::new()),
            names: Mutex::new(HashMap::new()),
            accounts_of: Mutex::new(HashMap::new()),
            taken_names: Mutex::new(HashSet::new()),
            fronts_of: RwLock::new(HashMap::new()),
            front_queues: (0..fronts).map(|_| Mutex::new(Vec::new())).collect(),
            dispatch_lock: Mutex::new(()),
            welcomes: Mutex::new(HashMap::new()),
            joins: Mutex::new(HashMap::new()),
            join_queue: Mutex::new(Vec::new()),
            who: OnceLock::new(),
            join_ready: Condvar::new(),
            joins_in_flight: Mutex::new(HashMap::new()),
            population: Mutex::new((None, 0, None)),
            last_report: Mutex::new(Instant::now()),
            last_sweep: Mutex::new(Instant::now()),
            stats: GatewayStats::default(),
            join_spread_at,
            server_name,
            tick_hz,
            snapshot_hz,
            stop,
            control_thread: Mutex::new(None),
        });
        spawn_merger(Arc::downgrade(&backend), beat);
        spawn_joiner(Arc::downgrade(&backend), join_links);
        spawn_borders(Arc::downgrade(&backend), configured, border_links);
        spawn_looks(Arc::downgrade(&backend));
        spawn_stages(Arc::downgrade(&backend));
        *backend.control_thread.lock() = spawn_control(Arc::downgrade(&backend));
        backend
    }

    fn owner_zone(&self, player_id: u64) -> Option<ZoneId> {
        self.routes.read().get(&player_id).copied()
    }

    fn zone_healthy(&self, zone: ZoneId) -> bool {
        self.caches
            .get(&zone)
            .is_some_and(|cache| cache.healthy.load(Ordering::Relaxed))
    }

    fn cached_raw_states(&self) -> Vec<(ZoneId, Arc<RawState>)> {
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
        self.merged.lock().clone()
    }

    /// The merged world with its player grid, which the merger keeps building
    /// while somebody asks for it.
    fn indexed_view(&self) -> Option<Arc<MergedView>> {
        *self.index_wanted.lock() = Some(Instant::now());
        self.merged_view()
    }

    /// Frames for players on any front, from outside a front's own loop.
    fn queue_frames(&self, frames: Vec<AppFrame>) {
        self.deliver(None, frames);
    }

    /// Splits frames for single players by front: those of `mine` come back
    /// (its loop sends them now), the others wait for their front's tick.
    fn deliver(&self, mine: Option<u16>, frames: Vec<AppFrame>) -> Vec<AppFrame> {
        let mut own = Vec::new();
        let mut others: HashMap<u16, Vec<AppFrame>> = HashMap::new();
        {
            let fronts_of = self.fronts_of.read();
            for frame in frames {
                match frame.target.and_then(|id| fronts_of.get(&id)) {
                    Some(front) if Some(*front) == mine => own.push(frame),
                    Some(front) => others.entry(*front).or_default().push(frame),
                    None => {}
                }
            }
        }
        for (front, frames) in others {
            if let Some(queue) = self.front_queues.get(front as usize) {
                queue.lock().extend(frames);
            }
        }
        own
    }

    /// The players of dead zones join again: their state is gone with the zone.
    fn rejoin_players_of(&self, dead: &HashSet<ZoneId>) {
        let lost: Vec<u64> = self
            .routes
            .read()
            .iter()
            .filter(|(_, zone)| dead.contains(zone))
            .map(|(id, _)| *id)
            .collect();
        if !lost.is_empty() {
            warn!(players = lost.len(), "players of a dead zone join again");
            self.rejoin(lost);
        }
    }

    fn rejoin(&self, lost: Vec<u64>) {
        self.stats.rejoined.fetch_add(lost.len() as u64, Ordering::Relaxed);
        self.queue_frames(lost.iter().map(|id| AppFrame::rejoin(*id)).collect());
        for id in lost {
            // Their session ends with the frame, so the server does not call
            // leave for them.
            self.leave(id);
        }
    }

    /// Owners of cars in this zone who left the server.
    fn owners_gone(&self, zone: ZoneId) -> Vec<u64> {
        let Some(state) = self.caches.get(&zone).and_then(|cache| cache.state.lock().clone()) else {
            return Vec::new();
        };
        let routes = self.routes.read();
        let gone: HashSet<u64> = state
            .vehicles
            .iter()
            .map(|vehicle| vehicle.owner)
            .filter(|owner| *owner != 0 && !routes.contains_key(owner))
            .collect();
        gone.into_iter().collect()
    }

    /// The gateway and the zones must agree on who is here. A zone that
    /// crashed and came back within a moment has forgotten its players; a
    /// gateway that restarted finds the players of its last run in the zones.
    /// Both would stay like that for ever.
    fn reconcile(&self, doubts: &mut Doubts) {
        let states = self.cached_raw_states();
        let mut present: HashSet<u64> = HashSet::new();
        for (_, state) in &states {
            present.extend(state.players.iter().map(|player| player.id));
        }
        let now = Instant::now();
        let mut lost = Vec::new();
        let mut ghosts: Vec<(ZoneId, u64)> = Vec::new();
        {
            let routes = self.routes.read();
            let missing: HashSet<u64> = routes
                .iter()
                .filter(|(id, zone)| !present.contains(id) && self.zone_healthy(**zone))
                .map(|(id, _)| *id)
                .collect();
            doubts.missing.retain(|id, _| missing.contains(id));
            for id in missing {
                if doubts.missing.entry(id).or_insert(now).elapsed() >= DOUBT {
                    lost.push(id);
                }
            }
            let unknown: HashSet<u64> = present.iter().filter(|id| !routes.contains_key(id)).copied().collect();
            doubts.unknown.retain(|id, _| unknown.contains(id));
            for (zone, state) in &states {
                for player in state.players.iter().filter(|player| unknown.contains(&player.id)) {
                    if doubts.unknown.entry(player.id).or_insert(now).elapsed() >= DOUBT {
                        ghosts.push((*zone, player.id));
                    }
                }
            }
        }
        if !lost.is_empty() {
            warn!(players = lost.len(), "their zone does not know these players any more; they join again");
            for id in &lost {
                doubts.missing.remove(id);
            }
            self.rejoin(lost);
        }
        if !ghosts.is_empty() {
            warn!(players = ghosts.len(), "zones hold players of nobody; they leave");
            for (zone, id) in ghosts {
                doubts.unknown.remove(&id);
                if let Some(cache) = self.caches.get(&zone) {
                    cache.enqueue_leave(id);
                }
            }
        }
    }

    /// Replace zone-local Welcome metadata with the gateway's name and rates.
    fn patch_welcome(&self, bytes: Vec<u8>) -> Vec<u8> {
        renamed_welcome(bytes, &self.server_name, self.tick_hz, self.snapshot_hz)
    }

    fn admin_players(&self) -> Result<Vec<PlayerAdminView>, String> {
        let routes = self.routes.read().clone();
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

    /// Saves what the control thread holds and stops every thread.
    fn shutdown(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.control_thread.lock().take() {
            let _ = thread.join();
        }
    }

    /// A message the control thread did not keep goes on to the sender's zone.
    fn to_own_zone(&self, player_id: u64, data: Vec<u8>) {
        let Some(zone) = self.owner_zone(player_id).filter(|zone| self.zone_healthy(*zone)) else {
            return;
        };
        if let Some(queue) = self.queues.get(&zone) {
            queue.push(0, player_id, Via::Own, data);
        }
    }
}

impl ClusterBackend {
    fn join_retry_ms(&self, reason: &str) -> u64 {
        // Same wait as serve mode: give the shared account database time to
        // clear a stale online row or publish another zone's new session.
        if reason == JOIN_PENDING {
            // The join thread answers within one batch; in a ramp of tens of
            // thousands the queue can hold a join several seconds. The server
            // caps this just under the client's own 12 s.
            11_000
        } else if reason == JoinError::OnAnotherServer.to_string() || reason == NO_ZONE {
            // Without a zone: they are starting, or starting again.
            8_000
        } else if reason == AuthError::InvalidToken.message() {
            3_000
        } else if reason == crate::identity::KEYS_COMING {
            10_000
        } else {
            0
        }
    }

    /// Admit a player through the join thread. The first call queues the join
    /// and answers `JOIN_PENDING`; the packet loop asks again every few ms and
    /// gets the ticket once the zone has answered. 0.10.7 waited for the zone
    /// on the packet loop, one round trip per player.
    fn join(&self, front: u16, slot: u32, name: &str, token: &str) -> Result<JoinTicket, String> {
        let key = JoinKey {
            front,
            slot,
            name: name.to_string(),
            token: token.to_string(),
        };
        {
            let mut joins = self.joins.lock();
            match joins.get(&key) {
                Some(JoinState::Waiting { .. }) => return Err(JOIN_PENDING.to_string()),
                Some(JoinState::Done { .. }) => {
                    let Some(JoinState::Done { outcome, .. }) = joins.remove(&key) else {
                        unreachable!("checked above");
                    };
                    drop(joins);
                    return match outcome {
                        Ok(joined) => {
                            self.fronts_of.write().insert(joined.player_id, front);
                            // Only now: what the control thread has for a new
                            // player (client scripts, rights) goes to his
                            // front, and until here he had none. 0.10.9 told
                            // it as soon as the zone answered, and the scripts
                            // of many joins went nowhere.
                            self.control.joined(joined.player_id, &joined.name);
                            Ok(JoinTicket {
                                player_id: joined.player_id,
                                name: joined.name,
                                welcome: joined.welcome,
                                frames: joined.frames,
                            })
                        }
                        Err(reason) => Err(reason),
                    };
                }
                None => {}
            }
        }
        if self.routes.read().len() + self.joins.lock().len() >= self.plan.max_players {
            return Err(FULL.to_string());
        }
        if !self.zones.iter().any(|(zone, _)| self.zone_healthy(*zone)) {
            return Err(NO_ZONE.to_string());
        }
        let lower = name.to_lowercase();
        let taken = !self.taken_names.lock().insert(lower.clone());
        // Whoever is signed in gets another name from the zone, or has one there already.
        if taken && token.trim().is_empty() {
            return Err(JoinError::NameTaken.to_string());
        }
        self.joins.lock().insert(
            key.clone(),
            JoinState::Waiting {
                requested: (!taken).then_some(lower),
            },
        );
        self.join_queue
            .lock()
            .push((key, name.to_string(), token.to_string(), taken));
        // Every zone's join thread: only some may take the next batch.
        self.join_ready.notify_all();
        self.stats.joins_queued.fetch_add(1, Ordering::Relaxed);
        Err(JOIN_PENDING.to_string())
    }

    /// Whether `zone`'s join thread may send the next batch, and how many joins
    /// it may take. The initial zone takes joins while it holds fewer than
    /// `join_spread_at` players; past that every healthy zone within one batch
    /// of the least loaded one does, so the zones admit in parallel. A joined
    /// player stays in its zone until it reports a position
    /// (Core::zone_anchors), then moves to the zone that owns it. 0.10.7
    /// admitted everyone into one zone, which refuses joins at 8,192 players.
    fn join_share(&self, zone: ZoneId) -> usize {
        if !self.zone_healthy(zone) {
            return 0;
        }
        let mut load: HashMap<ZoneId, usize> = HashMap::new();
        for zone in self.routes.read().values() {
            *load.entry(*zone).or_default() += 1;
        }
        for (zone, count) in self.joins_in_flight.lock().iter() {
            *load.entry(*zone).or_default() += *count;
        }
        let load_of = |zone: ZoneId| load.get(&zone).copied().unwrap_or(0);
        let initial = load_of(self.initial_zone);
        if self.zone_healthy(self.initial_zone) && initial < self.join_spread_at {
            return if zone == self.initial_zone {
                (self.join_spread_at - initial).min(MAX_JOIN_BATCH)
            } else {
                0
            };
        }
        let least = self
            .zones
            .iter()
            .map(|(zone, _)| *zone)
            .filter(|zone| self.zone_healthy(*zone))
            .map(load_of)
            .min()
            .unwrap_or(0);
        if load_of(zone) <= least + MAX_JOIN_BATCH {
            MAX_JOIN_BATCH
        } else {
            0
        }
    }

    /// The join thread's answer for one join.
    /// What a zone gets for the token of a player (`identity::for_zone`).
    fn token_for_zone(&self, token: &str) -> Result<String, String> {
        let (service, required) = self.who.get().map_or((None, false), |(service, required)| (service.as_deref(), *required));
        crate::identity::for_zone(service, required, token)
    }

    fn finish_join(&self, zone: ZoneId, key: JoinKey, outcome: Result<JoinedWire, String>) {
        let mut requested = match self.joins.lock().get(&key) {
            Some(JoinState::Waiting { requested }) => requested.clone(),
            _ => None,
        };
        let outcome = outcome.and_then(|joined| {
            let mut taken = self.taken_names.lock();
            if let Some(requested) = requested.take() {
                taken.remove(&requested);
            }
            if taken.insert(joined.name.to_lowercase()) {
                return Ok(joined);
            }
            // Somebody plays under it in a zone that this one has not heard of: he himself, from another place, or a guest.
            if let Some(cache) = self.caches.get(&zone) {
                cache.enqueue_leave(joined.player_id);
            }
            let himself = joined.account.is_some_and(|account| self.accounts_of.lock().values().any(|on| *on == account));
            Err(if himself { JoinError::StillOn } else { JoinError::NameTaken }.to_string())
        });
        let outcome = match outcome {
            Ok(joined) => {
                let welcome = self.patch_welcome(joined.welcome);
                self.routes.write().insert(joined.player_id, zone);
                // Before the name: whoever is seen has his account already.
                if let Some(account) = joined.account {
                    self.accounts_of.lock().insert(joined.player_id, account);
                }
                self.names.lock().insert(joined.player_id, joined.name.clone());
                self.welcomes.lock().insert(joined.player_id, welcome.clone());
                self.stats.joins_ok.fetch_add(1, Ordering::Relaxed);
                // A frame for everyone (a world event the join drained) must
                // reach every front, not only the joining player's.
                let (mine, everyone): (Vec<WireAppFrame>, Vec<WireAppFrame>) =
                    joined.frames.into_iter().partition(|frame| frame.target.is_some());
                if let Some(cache) = self.caches.get(&zone) {
                    cache.push_events(everyone);
                }
                Ok(Joined {
                    player_id: joined.player_id,
                    name: joined.name,
                    welcome,
                    frames: app_frames(mine),
                })
            }
            Err(reason) => {
                if let Some(requested) = requested {
                    self.taken_names.lock().remove(&requested);
                }
                self.stats.joins_failed.fetch_add(1, Ordering::Relaxed);
                Err(reason)
            }
        };
        self.joins.lock().insert(
            key,
            JoinState::Done {
                outcome,
                at: Instant::now(),
            },
        );
    }

    /// Forget a player on the gateway and queue the leave for its zone. The
    /// poller sends it with the others in one request.
    fn forget(&self, player_id: u64) -> Option<ZoneId> {
        let zone = self.routes.write().remove(&player_id)?;
        self.mirror[(player_id % SHARDS as u64) as usize].lock().remove(&player_id);
        self.flood.forget(player_id);
        self.control.left(player_id);
        let name = self.names.lock().remove(&player_id);
        self.accounts_of.lock().remove(&player_id);
        if let Some(name) = name {
            self.taken_names.lock().remove(&name.to_lowercase());
        }
        self.fronts_of.write().remove(&player_id);
        self.welcomes.lock().remove(&player_id);
        Some(zone)
    }

    fn leave(&self, player_id: u64) -> Vec<AppFrame> {
        let Some(zone) = self.forget(player_id) else {
            return Vec::new();
        };
        self.stats.leaves.fetch_add(1, Ordering::Relaxed);
        if let Some(cache) = self.caches.get(&zone) {
            cache.enqueue_leave(player_id);
        }
        Vec::new()
    }

    /// One client message. It is queued for the zone that handles it, whose
    /// forwarder thread sends it: the packet loop never waits for a zone.
    /// Voice and looks need no zone at all. Returns the frames for players of
    /// this front.
    fn message(&self, front: u16, player_id: u64, data: &[u8]) -> Vec<AppFrame> {
        if !self.flood.allow(player_id) {
            self.stats.flooded.fetch_add(1, Ordering::Relaxed);
            return Vec::new();
        }
        let Some(zone) = self.owner_zone(player_id) else {
            return Vec::new();
        };
        let (zone, via) = match crossing(data) {
            Crossing::Voice => return self.voice(front, player_id, data),
            Crossing::Look => {
                self.control.message(player_id, data);
                return Vec::new();
            }
            Crossing::Words => match words(data) {
                Words::Zone => (zone, Via::Own),
                Words::Chat if !self.control.scripts_running() => (zone, Via::Own),
                _ => {
                    self.control.message(player_id, data);
                    return Vec::new();
                }
            },
            // A resource may have a say in every hit.
            Crossing::Hit(_) if self.control.scripts_running() => {
                self.control.message(player_id, data);
                return Vec::new();
            }
            Crossing::Hit(target) => match self.owner_zone(target) {
                Some(theirs) if theirs != zone => match self.guest(player_id) {
                    Some(guest) => {
                        self.stats.border_hits.fetch_add(1, Ordering::Relaxed);
                        (theirs, Via::Guest(guest))
                    }
                    None => (zone, Via::Own),
                },
                _ => (zone, Via::Own),
            },
            Crossing::Board(vehicle) => {
                match self.merged_view().and_then(|view| view.vehicle_zone(vehicle)) {
                    Some(theirs) if theirs != zone && self.zone_healthy(theirs) => {
                        self.stats.border_boards.fetch_add(1, Ordering::Relaxed);
                        (zone, Via::Follow(theirs))
                    }
                    _ => (zone, Via::Own),
                }
            }
            Crossing::No => (zone, Via::Own),
        };
        // A dead zone must not hold up players in the other zones. Its cached
        // state stays visible until the border thread gives its area away.
        if !self.zone_healthy(zone) {
            return Vec::new();
        }
        if let Some(queue) = self.queues.get(&zone) {
            queue.push(front, player_id, via, data.to_vec());
        }
        Vec::new()
    }

    /// The sender of a hit as his own zone reported him.
    fn guest(&self, player_id: u64) -> Option<Guest> {
        let view = self.merged_view()?;
        let player = view.player(player_id)?;
        Some(Guest {
            id: player_id,
            position: proto_vec(player.position),
            health: player.health,
            flags: player.flags,
        })
    }

    /// Proximity voice for the whole cluster. Through the zones a packet took
    /// a batch, a poll and a tick each way, and stopped at the border.
    fn voice(&self, front: u16, player_id: u64, data: &[u8]) -> Vec<AppFrame> {
        let Ok(ClientMessage::VoicePacket { sequence, opus }) = bincode::deserialize::<ClientMessage>(data) else {
            return Vec::new();
        };
        if opus.is_empty() || opus.len() > crate::protocol::VOICE_MAX_PACKET_BYTES || self.voice_range <= 0.0 {
            return Vec::new();
        }
        let Some(view) = self.indexed_view() else {
            return Vec::new();
        };
        let Some(speaker) = view.player(player_id) else {
            return Vec::new();
        };
        let listeners = view.players_within(
            speaker.position.x,
            speaker.position.y,
            self.voice_range,
            MAX_VOICE_LISTENERS + 1,
        );
        let Ok(packet) = bincode::serialize(&ServerMessage::VoicePacket {
            player_id,
            sequence,
            opus,
        }) else {
            return Vec::new();
        };
        let frames: Vec<AppFrame> = listeners
            .into_iter()
            .filter(|id| *id != player_id)
            .map(|id| AppFrame::to(id, packet.clone(), false))
            .collect();
        self.stats.voice_packets.fetch_add(1, Ordering::Relaxed);
        self.stats.voice_frames.fetch_add(frames.len() as u64, Ordering::Relaxed);
        self.deliver(Some(front), frames)
    }

    fn welcome(&self, player_id: u64) -> Option<Vec<u8>> {
        self.welcomes.lock().get(&player_id).cloned()
    }

    fn snapshot(&self, player_id: u64) -> Option<Vec<u8>> {
        let view = self.indexed_view()?;
        // The selection runs under the mirror lock; the serialization does not.
        let mirror = {
            let mut mirrors = self.mirror[(player_id % SHARDS as u64) as usize].lock();
            let prev = mirrors.get(&player_id);
            let next = legacy_mirror_next(&view, &self.legacy_limits, player_id, prev)?;
            mirrors.insert(player_id, next.clone());
            next
        };
        legacy_snapshot_bytes(&view, player_id, &mirror)
    }

    fn snapshot_frame(&self) -> Option<Arc<StateFrame>> {
        *self.frame_wanted.lock() = Some(Instant::now());
        let view = self.merged_view()?;
        self.stats
            .snapshot_age
            .lock()
            .add(view.built.elapsed().as_micros() as u64);
        Some(view.frame())
    }

    fn cell_frame(&self) -> Option<Arc<CellFrame>> {
        *self.cells_wanted.lock() = Some(Instant::now());
        let view = self.merged_view()?;
        self.stats
            .snapshot_age
            .lock()
            .add(view.built.elapsed().as_micros() as u64);
        Some(view.cells())
    }

    /// Protocol 9 NPC batches from the merged world, so an NPC owned in one
    /// zone is visible to a legacy client in the next zone.
    fn periodic(&self, only: Option<&HashSet<u64>>) -> Vec<AppFrame> {
        if only.is_some_and(|players| players.is_empty()) {
            return Vec::new();
        }
        let Some(view) = self.merged_view() else {
            return Vec::new();
        };
        npc_periodic_frames(&view.raw, only)
    }

    fn population(&self) -> (u32, u32) {
        let players = self.routes.read().len() as u32;
        (players, self.plan.max_players as u32)
    }

    fn take_front(&self, front: u16) -> Vec<AppFrame> {
        match self.front_queues.get(front as usize) {
            Some(queue) => std::mem::take(&mut *queue.lock()),
            None => Vec::new(),
        }
    }

    /// Move the zones' frames to the UDP fronts that serve their players, apply
    /// route moves, and send the cluster-wide population. Whichever front ticks
    /// first does it; the others take what is waiting for them.
    fn dispatch(&self) {
        let Some(_dispatch) = self.dispatch_lock.try_lock() else {
            return;
        };
        let started = Instant::now();
        let fronts = self.front_queues.len();
        let mut out: Vec<Vec<AppFrame>> = (0..fronts).map(|_| Vec::new()).collect();
        let mut kinds: HashMap<&'static str, (u64, u64)> = HashMap::new();
        let mut targeted = 0u64;
        let mut broadcast = 0u64;
        let mut unrouted = 0u64;
        let mut population_dropped = 0u64;
        let mut route_moves = 0u64;
        for (zone, _) in &self.zones {
            let Some(cache) = self.caches.get(zone) else {
                continue;
            };
            let events = cache.take_events();
            let moved = cache.take_moved();
            if events.is_empty() && moved.is_empty() {
                continue;
            }
            let mut closed = Vec::new();
            for event in &events {
                if event.close {
                    if let Some(player_id) = event.target {
                        closed.push(player_id);
                    }
                }
            }
            if !moved.is_empty() {
                let mut routes = self.routes.write();
                for route in moved {
                    // A player who left before the poll arrived must not
                    // regain a route from a queued reconciliation move.
                    if let Some(owner) = routes.get_mut(&route.player_id) {
                        *owner = route.zone;
                        route_moves += 1;
                    }
                }
            }
            // Events around a place, for the players there in every zone.
            let near_view = events
                .iter()
                .any(|event| event.near.is_some())
                .then(|| self.indexed_view())
                .flatten();
            let fronts_of = self.fronts_of.read();
            for event in events {
                if event.target.is_none() && is_population_frame(&event.data) {
                    population_dropped += 1;
                    continue;
                }
                let kind = frame_kind(&event.data);
                if kind == "chat" && event.target.is_none() {
                    self.control.heard(&event.data);
                }
                let entry = kinds.entry(kind).or_default();
                entry.0 += 1;
                entry.1 += event.data.len() as u64;
                let frame = AppFrame::from(event);
                if let Some(near) = frame.near {
                    self.stats.near_events.fetch_add(1, Ordering::Relaxed);
                    let mut players = near_view.as_ref().map_or_else(Vec::new, |view| {
                        view.players_within(near.x, near.y, near.radius, crate::state::MAX_NEAR_EVENT_PLAYERS)
                    });
                    if near.also != 0 && !players.contains(&near.also) {
                        players.push(near.also);
                    }
                    for player_id in players {
                        if let Some(front) = fronts_of.get(&player_id) {
                            targeted += 1;
                            out[*front as usize].push(AppFrame::to(player_id, frame.data.clone(), true));
                        }
                    }
                    continue;
                }
                match frame.target {
                    Some(player_id) => match fronts_of.get(&player_id) {
                        Some(front) => {
                            targeted += 1;
                            out[*front as usize].push(frame);
                        }
                        None => unrouted += 1,
                    },
                    None => {
                        broadcast += 1;
                        for queue in out.iter_mut().take(fronts - 1) {
                            queue.push(frame.clone());
                        }
                        out[fronts - 1].push(frame);
                    }
                }
            }
            drop(fronts_of);
            for player_id in closed {
                // The server marks a close-framed session as not joined, so
                // housekeeping will not call leave for a kicked player. Free
                // the gateway route and name here, after the kick was routed
                // to the player's front.
                let owned = self
                    .routes
                    .read()
                    .get(&player_id)
                    .map_or(true, |owner| owner == zone);
                if owned {
                    self.forget(player_id);
                }
            }
        }
        if let Some(frame) = self.population_frame() {
            let entry = kinds.entry("population").or_default();
            entry.0 += 1;
            entry.1 += frame.data.len() as u64;
            broadcast += 1;
            for queue in out.iter_mut().take(fronts - 1) {
                queue.push(frame.clone());
            }
            out[fronts - 1].push(frame);
        }
        for (front, frames) in out.into_iter().enumerate() {
            if frames.is_empty() {
                continue;
            }
            let mut queue = self.front_queues[front].lock();
            queue.extend(frames);
            if queue.len() > MAX_FRONT_QUEUE {
                let drop = queue.len() - MAX_FRONT_QUEUE;
                queue.drain(..drop);
                self.stats
                    .front_dropped
                    .fetch_add(drop as u64, Ordering::Relaxed);
            }
        }
        if !kinds.is_empty() {
            let mut all = self.stats.kinds.lock();
            for (kind, (count, bytes)) in kinds {
                let entry = all.entry(kind).or_default();
                entry.0 += count;
                entry.1 += bytes;
            }
        }
        self.stats.targeted.fetch_add(targeted, Ordering::Relaxed);
        self.stats.broadcast.fetch_add(broadcast, Ordering::Relaxed);
        self.stats.unrouted.fetch_add(unrouted, Ordering::Relaxed);
        self.stats
            .population_dropped
            .fetch_add(population_dropped, Ordering::Relaxed);
        self.stats.route_moves.fetch_add(route_moves, Ordering::Relaxed);
        self.stats
            .route_moves_total
            .fetch_add(route_moves, Ordering::Relaxed);
        self.stats
            .targeted_total
            .fetch_add(targeted, Ordering::Relaxed);
        self.stats
            .broadcast_total
            .fetch_add(broadcast, Ordering::Relaxed);
        self.sweep_joins();
        self.stats
            .dispatch
            .lock()
            .add(started.elapsed().as_micros() as u64);
        self.report();
    }

    /// The cluster's population for every game, when someone joined or left
    /// (at most once a second, every 5 s above 1,000 players), once more a
    /// little later, and every 30 s. Once more, because whoever has just joined
    /// is on the list a moment before he gets what everybody gets: until 0.5.0
    /// he could be without it for half a minute.
    fn population_frame(&self) -> Option<AppFrame> {
        let mut population = self.population.lock();
        let names = self.names.lock();
        let gap = if names.len() > 1_000 {
            Duration::from_secs(5)
        } else {
            Duration::from_secs(1)
        };
        if population.0.is_some_and(|at| at.elapsed() < gap) {
            return None;
        }
        // Order-independent, so the map's order does not matter.
        let mut signature: u64 = 0xcbf2_9ce4_8422_2325 ^ names.len() as u64;
        for id in names.keys() {
            signature = signature.wrapping_add(id.wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(17));
        }
        let again = signature == population.1;
        if again
            && population.0.is_some_and(|at| at.elapsed() < Duration::from_secs(30))
            && population.2.is_none_or(|at| at.elapsed() < POPULATION_AGAIN)
        {
            return None;
        }
        population.2 = (!again).then(Instant::now);
        (population.0, population.1) = (Some(Instant::now()), signature);
        if names.is_empty() {
            return None;
        }
        let mut roster: Vec<(u64, String)> =
            names.iter().map(|(id, name)| (*id, name.clone())).collect();
        drop(names);
        roster.sort_unstable_by_key(|(id, _)| *id);
        if !again {
            info!(players = roster.len(), "cluster population sent to every game");
        }
        self.stats.population_sent.fetch_add(1, Ordering::Relaxed);
        bincode::serialize(&ServerMessage::ScriptEvent {
            name: POPULATION_EVENT.into(),
            payload: crate::backend::population_payload(&roster),
        })
        .ok()
        .map(|data| AppFrame::broadcast(data, true))
    }

    /// Leave again the joins no session took (the client gave up).
    fn sweep_joins(&self) {
        {
            let mut last = self.last_sweep.lock();
            if last.elapsed() < Duration::from_secs(1) {
                return;
            }
            *last = Instant::now();
        }
        let stale: Vec<(JoinKey, Option<u64>)> = self
            .joins
            .lock()
            .iter()
            .filter_map(|(key, state)| match state {
                JoinState::Done { outcome, at } if at.elapsed().as_millis() > UNCLAIMED_JOIN_MS => {
                    Some((key.clone(), outcome.as_ref().ok().map(|joined| joined.player_id)))
                }
                _ => None,
            })
            .collect();
        let mut unclaimed = 0usize;
        for (key, player_id) in stale {
            self.joins.lock().remove(&key);
            if let Some(player_id) = player_id {
                unclaimed += 1;
                if unclaimed <= UNCLAIMED_LINES {
                    warn!(player = player_id, name = %key.name, "join was never taken by its session; leaving it");
                }
                self.leave(player_id);
            }
        }
        self.stats.joins_unclaimed.fetch_add(unclaimed as u64, Ordering::Relaxed);
        if unclaimed > UNCLAIMED_LINES {
            warn!(joins = unclaimed, "joins were never taken by their sessions; the first {UNCLAIMED_LINES} are above");
        }
        // A mirror whose player left without `forget` (or a route move that
        // raced a snapshot) must not stay forever.
        let mirrored: usize = self.mirror.iter().map(|shard| shard.lock().len()).sum();
        if mirrored > self.routes.read().len() + 16 {
            for shard in &self.mirror {
                let routes = self.routes.read();
                shard.lock().retain(|id, _| routes.contains_key(id));
            }
        }
    }

    /// Every 10 s: what the gateway moved, merged and admitted.
    fn report(&self) {
        let secs = {
            let mut last = self.last_report.lock();
            let elapsed = last.elapsed();
            if elapsed < Duration::from_secs(10) {
                return;
            }
            *last = Instant::now();
            elapsed.as_secs_f64()
        };
        let take = |counter: &AtomicU64| counter.swap(0, Ordering::Relaxed);
        let per_s = |count: u64| (count as f64 / secs).round() as u64;
        let mut kinds: Vec<(&'static str, (u64, u64))> =
            std::mem::take(&mut *self.stats.kinds.lock()).into_iter().collect();
        kinds.sort_by(|a, b| b.1 .0.cmp(&a.1 .0));
        let kinds: Vec<String> = kinds
            .iter()
            .take(10)
            .map(|(kind, (count, bytes))| {
                format!("{kind}:{}/s {}B", per_s(*count), bytes / (*count).max(1))
            })
            .collect();
        let dispatch = std::mem::take(&mut *self.stats.dispatch.lock());
        let merges = std::mem::take(&mut *self.stats.merges.lock());
        let joins = std::mem::take(&mut *self.stats.join_batches.lock());
        let ages = std::mem::take(&mut *self.stats.snapshot_age.lock());
        let mut per_front = vec![0u32; self.front_queues.len()];
        for front in self.fronts_of.read().values() {
            if let Some(count) = per_front.get_mut(*front as usize) {
                *count += 1;
            }
        }
        let mut per_zone: HashMap<ZoneId, u32> = HashMap::new();
        for zone in self.routes.read().values() {
            *per_zone.entry(*zone).or_default() += 1;
        }
        let mut zones = Vec::new();
        for (zone, _) in &self.zones {
            let Some(cache) = self.caches.get(zone) else {
                continue;
            };
            let polls = std::mem::take(&mut *cache.raw_polls.lock());
            zones.push(format!(
                "z{zone}:{} players, polls {}/s avg {}us max {}us {}KB/s, leaves {}, dropped {}",
                per_zone.get(zone).copied().unwrap_or(0),
                per_s(polls.count),
                polls.total_us / polls.count.max(1),
                polls.max_us,
                per_s(cache.raw_bytes.swap(0, Ordering::Relaxed)) / 1024,
                cache.leaves_sent.swap(0, Ordering::Relaxed),
                cache.dropped_frames.swap(0, Ordering::Relaxed),
            ));
        }
        let view = self.merged_view();
        let pending_joins = self.joins.lock().len();
        info!(
            players = self.routes.read().len(),
            fronts = ?per_front,
            merged_generation = view.as_ref().map_or(0, |v| v.generation),
            merged_players = view.as_ref().map_or(0, |v| v.raw.players.len()),
            merged_vehicles = view.as_ref().map_or(0, |v| v.raw.vehicles.len()),
            merged_npcs = view.as_ref().map_or(0, |v| v.raw.npcs.len()),
            merges_per_s = per_s(merges.count),
            merge_avg_ms = format_args!("{:.2}", merges.total_us as f64 / merges.count.max(1) as f64 / 1000.0),
            merge_max_ms = format_args!("{:.2}", merges.max_us as f64 / 1000.0),
            dispatches_per_s = per_s(dispatch.count),
            dispatch_avg_us = dispatch.total_us / dispatch.count.max(1),
            dispatch_max_us = dispatch.max_us,
            targeted_per_s = per_s(take(&self.stats.targeted)),
            broadcast_per_s = per_s(take(&self.stats.broadcast)),
            unrouted = take(&self.stats.unrouted),
            front_dropped = take(&self.stats.front_dropped),
            zone_population_dropped = take(&self.stats.population_dropped),
            population_sent = take(&self.stats.population_sent),
            route_moves = take(&self.stats.route_moves),
            snapshot_age_avg_ms = format_args!("{:.1}", ages.total_us as f64 / ages.count.max(1) as f64 / 1000.0),
            snapshot_age_max_ms = format_args!("{:.1}", ages.max_us as f64 / 1000.0),
            voice_per_s = per_s(take(&self.stats.voice_packets)),
            voice_frames_per_s = per_s(take(&self.stats.voice_frames)),
            border_hits = take(&self.stats.border_hits),
            border_boards = take(&self.stats.border_boards),
            near_events_per_s = per_s(take(&self.stats.near_events)),
            looks_per_s = per_s(take(&self.stats.looks_sent)),
            flooded = take(&self.stats.flooded),
            rejoined = take(&self.stats.rejoined),
            joins_queued = take(&self.stats.joins_queued),
            joins_ok = take(&self.stats.joins_ok),
            joins_failed = take(&self.stats.joins_failed),
            joins_unclaimed = take(&self.stats.joins_unclaimed),
            joins_pending = pending_joins,
            join_batches = joins.count,
            join_batch_avg_ms = format_args!("{:.1}", joins.total_us as f64 / joins.count.max(1) as f64 / 1000.0),
            join_batch_max_ms = format_args!("{:.1}", joins.max_us as f64 / 1000.0),
            leaves = take(&self.stats.leaves),
            kinds = %kinds.join(", "),
            zones = %zones.join("; "),
            "cluster gateway"
        );
    }

    /// Cluster gauges for the metrics endpoint.
    fn render_metrics(&self) -> String {
        let mut out = String::new();
        let mut gauge = |name: &str, help: &str, value: u64| {
            out.push_str(&format!(
                "# HELP pnet_cluster_{name} {help}\n# TYPE pnet_cluster_{name} gauge\npnet_cluster_{name} {value}\n"
            ));
        };
        gauge(
            "players",
            "Players on every UDP front of this gateway.",
            self.routes.read().len() as u64,
        );
        gauge(
            "fronts",
            "UDP fronts of this gateway.",
            self.front_queues.len() as u64,
        );
        gauge(
            "zones_healthy",
            "Zones whose last poll answered.",
            self.zones
                .iter()
                .filter(|(zone, _)| self.zone_healthy(*zone))
                .count() as u64,
        );
        gauge(
            "merged_players",
            "Players in the last merged world.",
            self.merged_view().map_or(0, |view| view.raw.players.len() as u64),
        );
        gauge(
            "merged_vehicles",
            "Vehicles in the last merged world.",
            self.merged_view().map_or(0, |view| view.raw.vehicles.len() as u64),
        );
        gauge(
            "route_moves_total",
            "Players whose zone changed (border crossings), since start.",
            self.stats.route_moves_total.load(Ordering::Relaxed),
        );
        gauge(
            "frames_targeted_total",
            "Zone frames sent to one player, since start.",
            self.stats.targeted_total.load(Ordering::Relaxed),
        );
        gauge(
            "frames_broadcast_total",
            "Zone frames sent to every player, since start.",
            self.stats.broadcast_total.load(Ordering::Relaxed),
        );
        gauge(
            "joins_pending",
            "Joins queued or finished but not taken yet.",
            self.joins.lock().len() as u64,
        );
        let queued: usize = self.queues.values().map(|queue| queue.len()).sum();
        gauge(
            "messages_queued",
            "Client messages waiting for a zone forwarder.",
            queued as u64,
        );
        gauge(
            "balance_enabled",
            "Crowded zones move their borders (1) or not (0).",
            u64::from(self.balance_zones),
        );
        gauge(
            "balance_moves_total",
            "Players whose zone changed because a border moved, since start.",
            self.stats.balance_moves_total.load(Ordering::Relaxed),
        );
        gauge(
            "border_moves_total",
            "Times the zone borders moved, since start.",
            self.stats.border_moves.load(Ordering::Relaxed),
        );
        let load = self.load_now();
        gauge("places", "Most players on the whole cluster.", load.places as u64);
        gauge(
            "load_stage",
            "Load stage: 0 full detail for everybody, higher with less room.",
            load.stage as u64,
        );
        gauge(
            "sharing",
            "Busy zones hand players to their neighbours now (1) or work alone (0).",
            u64::from(load.sharing),
        );
        let mut ratio = |name: &str, help: &str, value: f32| {
            out.push_str(&format!(
                "# HELP pnet_cluster_{name} {help}\n# TYPE pnet_cluster_{name} gauge\npnet_cluster_{name} {value:.3}\n"
            ));
        };
        ratio("snapshot_busy_ratio", "Share of its time the busiest front spends on snapshots.", load.second.pass);
        ratio("snapshot_late_ratio", "Share of its snapshot passes that began late.", load.second.late);
        ratio("merge_busy_ratio", "Share of its beat that merging the zones takes.", load.second.merge);
        let mut family = |name: &str, help: &str, value: &dyn Fn(&ZoneNow) -> String| {
            out.push_str(&format!("# HELP pnet_cluster_{name} {help}\n# TYPE pnet_cluster_{name} gauge\n"));
            for zone in &load.zones {
                out.push_str(&format!("pnet_cluster_{name}{{zone=\"{}\"}} {}\n", zone.id, value(zone)));
            }
        };
        family("zone_players", "Players routed to one zone.", &|zone| zone.players.to_string());
        family("zone_up", "The zone answers.", &|zone| u8::from(zone.up).to_string());
        family("zone_busy_ratio", "Share of its time the world of one zone is in use.", &|zone| {
            format!("{:.3}", zone.busy)
        });
        family("zone_tick_late_ms", "Latest tick of one zone in the last second.", &|zone| {
            zone.tick_late_ms.to_string()
        });
        out
    }

    /// How full the cluster is: for the metrics, the admin API and the log.
    fn load_now(&self) -> LoadNow {
        let mut per_zone: HashMap<ZoneId, usize> = HashMap::new();
        let routes = self.routes.read();
        for zone in routes.values() {
            *per_zone.entry(*zone).or_default() += 1;
        }
        let players = routes.len();
        drop(routes);
        let (stage, second) = *self.stage_line.lock();
        LoadNow {
            players,
            places: self.plan.max_players,
            snapshot_hz: u32::from(self.snapshot_hz),
            stage,
            crowd_bytes: self.plan.throttle.now().view_bytes,
            second,
            sharing: self.sharing.load(Ordering::Relaxed),
            zones: self
                .zones
                .iter()
                .map(|(zone, _)| {
                    let load = *self.caches[zone].load.lock();
                    ZoneNow {
                        id: zone.0,
                        players: per_zone.get(zone).copied().unwrap_or(0),
                        up: self.zone_healthy(*zone),
                        busy: load.busy,
                        tick_late_ms: load.tick_late_ms,
                    }
                })
                .collect(),
        }
    }
}

/// One UDP front of a gateway. Every front is a full pnet server (its own
/// socket, up to 8,192 sessions, its own packet loop and snapshot workers);
/// all of them share the zones, the routes and the merged world.
struct FrontBackend {
    shared: Arc<ClusterBackend>,
    front: u16,
}

impl GameBackend for FrontBackend {
    fn join_retry_ms(&self, reason: &str) -> u64 {
        self.shared.join_retry_ms(reason)
    }

    fn join(&self, slot: u32, name: &str, token: &str) -> Result<JoinTicket, String> {
        self.shared.join(self.front, slot, name, token)
    }

    fn leave(&self, player_id: u64) -> Vec<AppFrame> {
        self.shared.leave(player_id)
    }

    fn message(&self, player_id: u64, data: &[u8]) -> Vec<AppFrame> {
        self.shared.message(self.front, player_id, data)
    }

    fn welcome(&self, player_id: u64) -> Option<Vec<u8>> {
        self.shared.welcome(player_id)
    }

    fn snapshot(&self, player_id: u64) -> Option<Vec<u8>> {
        self.shared.snapshot(player_id)
    }

    fn snapshot_frame(&self) -> Option<Arc<StateFrame>> {
        self.shared.snapshot_frame()
    }

    fn cell_frame(&self) -> Option<Arc<CellFrame>> {
        self.shared.cell_frame()
    }

    fn tick(&self) -> Vec<AppFrame> {
        self.shared.dispatch();
        self.shared.take_front(self.front)
    }

    fn periodic(&self) -> Vec<AppFrame> {
        self.shared.periodic(None)
    }

    fn periodic_for(&self, players: &HashSet<u64>) -> Vec<AppFrame> {
        self.shared.periodic(Some(players))
    }

    fn population(&self) -> Option<(u32, u32)> {
        Some(self.shared.population())
    }

    fn label(&self) -> &'static str {
        "cluster"
    }
}

/// How long a merge waits for the other zones' answers to the same beat.
const MERGE_WAIT: Duration = Duration::from_millis(8);

/// Rebuilds the merged world when the zones have answered a beat, and builds
/// the protocol 10 frame with it. The snapshot passes of every front share the
/// result; none of them waits for it.
fn spawn_merger(backend: std::sync::Weak<ClusterBackend>, beat: Arc<Beat>) {
    thread::Builder::new()
        .name("cluster-merger".into())
        .spawn(move || {
            let mut built = 0u64;
            let mut cells_before: Option<Arc<CellFrame>> = None;
            let mut versions: HashMap<ZoneId, u64> = HashMap::new();
            // Half the machine at most, and only while a big world needs it.
            let threads = thread::available_parallelism().map_or(1, |n| (n.get() / 4).clamp(1, 6));
            loop {
                let Some(shared) = backend.upgrade() else {
                    return;
                };
                if shared.stop.load(Ordering::Relaxed) {
                    return;
                }
                if shared.generation.load(Ordering::Acquire) == built {
                    // Holding the backend only while there is work to do.
                    drop(shared);
                    beat.wait(Duration::from_millis(100));
                    continue;
                }
                let first = Instant::now();
                while first.elapsed() < MERGE_WAIT {
                    let missing = shared.caches.iter().any(|(zone, cache)| {
                        cache.healthy.load(Ordering::Relaxed)
                            && cache.version.load(Ordering::Acquire) <= versions.get(zone).copied().unwrap_or(0)
                    });
                    if !missing {
                        break;
                    }
                    beat.wait(MERGE_WAIT.saturating_sub(first.elapsed()));
                }
                let started = Instant::now();
                let generation = shared.generation.load(Ordering::Acquire);
                let mut poll_us = 0;
                for (zone, cache) in &shared.caches {
                    versions.insert(*zone, cache.version.load(Ordering::Acquire));
                    let polls = cache.raw_polls.lock();
                    poll_us = poll_us.max(polls.total_us / polls.count.max(1));
                }
                let states = shared.cached_raw_states();
                built = generation;
                if states.is_empty() {
                    continue;
                }
                let merged = {
                    let routes = shared.routes.read();
                    merge_raw_states(&states, &routes, threads)
                };
                drop(states);
                let stage = shared.plan.throttle.stage();
                let now_stage = shared.plan.throttle.now();
                let interval_ms = now_stage.interval_ms(u32::from(shared.snapshot_hz));
                let window_ms = moved_window_ms(interval_ms, now_stage.thin(), beat.every_us.load(Ordering::Relaxed) / 1_000);
                let view = MergedView::new(generation, merged).after(cells_before.clone(), window_ms, threads);
                // Built here, not on a front's packet loop, and only what
                // somebody on the server uses.
                let wanted = |at: &Mutex<Option<Instant>>| at.lock().is_some_and(|at| at.elapsed() < Duration::from_secs(10));
                cells_before = wanted(&shared.cells_wanted).then(|| view.cells());
                if wanted(&shared.frame_wanted) {
                    view.frame();
                }
                if wanted(&shared.index_wanted) {
                    view.legacy();
                }
                *shared.merged.lock() = Some(Arc::new(view));
                let took = started.elapsed();
                shared.stats.merges.lock().add(took.as_micros() as u64);
                shared.stats.merge_count.fetch_add(1, Ordering::Relaxed);
                shared.stats.merge_us.fetch_add(took.as_micros() as u64, Ordering::Relaxed);
                beat.cost(took + Duration::from_micros(poll_us), stage);
            }
        })
        .expect("spawn cluster merger");
}

/// One join thread per zone, each on its own connection: a thread sends a
/// batch of queued joins to its zone when `join_share` lets it, and files the
/// answers for the waiting sessions. One thread for all zones admitted about
/// 3,000 players a second (one 84 ms round trip per 256) and left 2,443 of a
/// 30,000-player ramp past the join wait.
fn spawn_joiner(
    backend: std::sync::Weak<ClusterBackend>,
    links: HashMap<ZoneId, Arc<ZoneLink>>,
) {
    let next_key = Arc::new(AtomicU64::new(1));
    for (zone, link) in links {
        let backend = backend.clone();
        let next_key = next_key.clone();
        thread::Builder::new()
            .name(format!("cluster-join-{zone}"))
            .spawn(move || join_thread(backend, zone, link, next_key))
            .expect("spawn cluster joiner");
    }
}

fn join_thread(
    backend: std::sync::Weak<ClusterBackend>,
    zone: ZoneId,
    link: Arc<ZoneLink>,
    next_key: Arc<AtomicU64>,
) {
    loop {
        let Some(shared) = backend.upgrade() else {
            return;
        };
        if shared.stop.load(Ordering::Relaxed) {
            return;
        }
        {
            let mut queue = shared.join_queue.lock();
            if queue.is_empty() {
                shared
                    .join_ready
                    .wait_for(&mut queue, Duration::from_millis(100));
                if queue.is_empty() {
                    continue;
                }
            }
        }
        let share = shared.join_share(zone);
        let batch: Vec<(JoinKey, String, String, bool)> = {
            let mut queue = shared.join_queue.lock();
            if share == 0 {
                // Woken by a new join or by another zone's answer, which
                // changes the loads.
                shared
                    .join_ready
                    .wait_for(&mut queue, Duration::from_millis(10));
                // Nobody can take the queue: no zone is healthy.
                if !queue.is_empty()
                    && zone == shared.initial_zone
                    && !shared.zones.iter().any(|(zone, _)| shared.zone_healthy(*zone))
                {
                    let lost: Vec<_> = queue.drain(..).collect();
                    drop(queue);
                    for (key, ..) in lost {
                        shared.finish_join(zone, key, Err(NO_ZONE.into()));
                    }
                }
                continue;
            }
            let take = queue.len().min(share);
            if take > 0 {
                *shared.joins_in_flight.lock().entry(zone).or_default() += take;
            }
            queue.drain(..take).collect()
        };
        if batch.is_empty() {
            continue;
        }
        let mut keys: HashMap<u64, JoinKey> = HashMap::with_capacity(batch.len());
        let mut items = Vec::with_capacity(batch.len());
        let drained = batch.len();
        for (key, name, token, taken) in batch {
            // The gateway has the key of the server, so it looks at the tickets. The zone gets told who this is.
            let token = match shared.token_for_zone(&token) {
                Ok(token) => token,
                Err(reason) => {
                    shared.finish_join(zone, key, Err(reason));
                    continue;
                }
            };
            let wire = next_key.fetch_add(1, Ordering::Relaxed);
            items.push(JoinItem {
                key: wire,
                slot: key.slot,
                name,
                token,
                taken,
            });
            keys.insert(wire, key);
        }
        let count = items.len();
        if count < drained {
            if let Some(flying) = shared.joins_in_flight.lock().get_mut(&zone) {
                *flying = flying.saturating_sub(drained - count);
            }
            if count == 0 {
                shared.join_ready.notify_all();
                continue;
            }
        }
        let started = Instant::now();
        let reply = link.request(&ZoneRequest::JoinBatch { items });
        shared
            .stats
            .join_batches
            .lock()
            .add(started.elapsed().as_micros() as u64);
        match reply {
            Ok(ZoneReply::JoinedBatch { results }) => {
                for result in results {
                    if let Some(key) = keys.remove(&result.key) {
                        shared.finish_join(zone, key, result.outcome);
                    }
                }
                for (_, key) in keys {
                    shared.finish_join(zone, key, Err("the zone did not answer this join".into()));
                }
            }
            other => {
                let reason = match other {
                    Ok(ZoneReply::Error { message }) => message,
                    Ok(reply) => format!("unexpected join reply: {reply:?}"),
                    Err(error) => error,
                };
                warn!(zone = %zone, joins = count, "join batch failed: {reason}");
                for (_, key) in keys {
                    shared.finish_join(zone, key, Err(format!("zone unavailable: {reason}")));
                }
            }
        }
        // The routes now hold the joined players: the load counts them there.
        if let Some(flying) = shared.joins_in_flight.lock().get_mut(&zone) {
            *flying = flying.saturating_sub(count);
        }
        shared.join_ready.notify_all();
    }
}

/// Watches the zones and owns the borders. Every `balance_interval_ms` it
/// moves the borders of a crowded place so every zone gets its share
/// (`borders.rs`; not with `--fixed-borders`), gives the area of a zone that
/// died to its neighbours and sends that zone's players to join again, and
/// makes sure every zone has the current map.
fn spawn_borders(
    backend: std::sync::Weak<ClusterBackend>,
    configured: ZoneMap,
    links: HashMap<ZoneId, Arc<ZoneLink>>,
) {
    let _ = thread::Builder::new().name("cluster-borders".into()).spawn(move || {
        let mut borders = Borders::new(&configured);
        let mut sharing = Sharing::default();
        let mut shared_before = false;
        if borders.is_none() && links.len() > 1 {
            warn!("the zone map is not made of straight cuts without holes: its borders stay fixed, and a dead zone's area waits for it");
        }
        let mut map = configured;
        let mut epoch = crate::state::now_ms();
        // What each zone was last sent. Repeated now and then: a zone that
        // restarted starts with the map of its command line.
        let mut sent: HashMap<ZoneId, (u64, Instant)> = HashMap::new();
        let mut dead: HashSet<ZoneId> = HashSet::new();
        let mut doubts = Doubts::default();
        let mut last_log = Instant::now();
        let mut window_moves = 0usize;
        loop {
            let Some(shared) = backend.upgrade() else {
                return;
            };
            if shared.stop.load(Ordering::Relaxed) {
                return;
            }
            let interval = Duration::from_millis(shared.balance_interval_ms);
            let mut alive = Vec::new();
            for (zone, cache) in &shared.caches {
                let patience = if cache.slow.load(Ordering::Relaxed) { ZONE_STUCK_AFTER } else { ZONE_DEAD_AFTER };
                let down = cache.down_since.lock().is_some_and(|at| at.elapsed() >= patience);
                if !down {
                    alive.push(*zone);
                    if dead.remove(zone) {
                        info!(zone = %zone, "zone is back");
                        sent.remove(zone);
                    }
                } else if dead.insert(*zone) {
                    warn!(zone = %zone, "zone is dead: the others take over its area");
                }
            }
            // With nobody to take over, the players wait for the zone.
            if !alive.is_empty() && !dead.is_empty() {
                shared.rejoin_players_of(&dead);
            }
            shared.reconcile(&mut doubts);
            let points: Vec<[f32; 2]> = shared
                .merged_view()
                .map(|view| {
                    view.raw
                        .players
                        .iter()
                        .filter(|p| !pnet_core::proto11::is_landing(p.position))
                        .map(|p| [p.position.x, p.position.y])
                        .collect()
                })
                .unwrap_or_default();
            if let Some(borders) = borders.as_mut() {
                let budget = (points.len() / 8).max(500);
                // The busiest zone decides whether they share at all.
                let (mut busy, mut late_ms) = (0f32, 0u32);
                for zone in &alive {
                    let load = *shared.caches[zone].load.lock();
                    busy = busy.max(load.busy);
                    late_ms = late_ms.max(load.tick_late_ms);
                }
                let wanted = sharing.round(shared.plan.share_at, busy, late_ms, borders.even());
                if wanted != shared_before {
                    shared_before = wanted;
                    shared.sharing.store(wanted && shared.balance_zones, Ordering::Relaxed);
                    info!(
                        players = points.len(),
                        busy = format_args!("{:.0} %", busy * 100.0),
                        tick_late_ms = late_ms,
                        "{}",
                        if wanted {
                            "a zone is busy: its borders move and the zones around it take players over"
                        } else {
                            "the zones are even and have time to spare: borders stay where they are"
                        }
                    );
                }
                let round = borders.round(&points, &alive, shared.balance_zones && wanted, budget);
                if let Some(next) = round.map {
                    map = next;
                    *shared.map.write() = map.clone();
                    epoch = epoch.max(crate::state::now_ms()) + 1;
                    window_moves += round.moves;
                    shared.stats.border_moves.fetch_add(1, Ordering::Relaxed);
                    shared
                        .stats
                        .balance_moves_total
                        .fetch_add(round.moves as u64, Ordering::Relaxed);
                }
                if last_log.elapsed() >= Duration::from_secs(10) {
                    last_log = Instant::now();
                    let loads: Vec<String> =
                        round.loads.iter().map(|(zone, n)| format!("z{zone}:{n}")).collect();
                    info!(
                        zones = %loads.join(","),
                        average = round.average,
                        players_moved = std::mem::take(&mut window_moves),
                        epoch,
                        dead = dead.len(),
                        "cluster borders"
                    );
                }
            }
            for zone in &alive {
                let current = sent
                    .get(zone)
                    .is_some_and(|(at_epoch, at)| *at_epoch == epoch && at.elapsed() < Duration::from_secs(5));
                if current {
                    continue;
                }
                let Some(link) = links.get(zone) else {
                    continue;
                };
                match link.request(&ZoneRequest::SetMap {
                    epoch,
                    map: map.clone(),
                }) {
                    Ok(ZoneReply::Ok { .. }) => {
                        sent.insert(*zone, (epoch, Instant::now()));
                        let order = ZoneOrder::Follow {
                            policy: shared.control.policy(),
                            world: shared.merged_view().map(|view| view.world()),
                            gone: Some(shared.owners_gone(*zone)),
                            hold: shared.control.held(),
                        };
                        if let Err(error) = link.request(&ZoneRequest::Order { order }) {
                            debug!(zone = %zone, "could not send the policy: {error}");
                        }
                    }
                    Ok(other) => warn!(zone = %zone, "unexpected answer to a new map: {other:?}"),
                    Err(error) => debug!(zone = %zone, "could not send the map: {error}"),
                }
            }
            drop(shared);
            thread::sleep(interval);
        }
    });
}

/// Once a second: how much of its time the gateway needs, and the stage that
/// follows from it.
fn spawn_stages(backend: std::sync::Weak<ClusterBackend>) {
    let _ = thread::Builder::new().name("cluster-stages".into()).spawn(move || {
        let mut stages = Stages::default();
        let mut merges = (0u64, 0u64);
        let mut players = 0usize;
        let mut last_log = Instant::now();
        loop {
            let began = Instant::now();
            thread::sleep(Duration::from_secs(1));
            let Some(shared) = backend.upgrade() else {
                return;
            };
            if shared.stop.load(Ordering::Relaxed) {
                return;
            }
            let taken = shared.plan.throttle.take();
            let total = (
                shared.stats.merge_count.load(Ordering::Relaxed),
                shared.stats.merge_us.load(Ordering::Relaxed),
            );
            let count = total.0.saturating_sub(merges.0).max(1);
            let merge_us = total.1.saturating_sub(merges.1) / count;
            merges = total;
            let hz = u32::from(shared.snapshot_hz.max(1));
            let period_us = stages::beat(stages.stage()) * 1_000_000 / (hz * PASSES);
            let before = std::mem::replace(&mut players, shared.routes.read().len());
            let due = before.min(players) as f64 * STAGES[stages.stage()].hz(hz) * began.elapsed().as_secs_f64();
            let now = Second {
                pass: taken.pass,
                late: taken.late,
                merge: merge_us as f32 / period_us as f32,
                filled: taken.sent.work().map_or(1.0, |work| work / STAGES[stages.stage()].allowance()),
                growth: players as f32 / before.max(1) as f32,
                served: if due < 1.0 { 1.0 } else { (taken.sent.snapshots as f64 / due) as f32 },
                line: if shared.plan.uplink_mbit > 0 {
                    let bits = (taken.sent.bytes + taken.sent.datagrams * 60) as f64 * 8.0 / began.elapsed().as_secs_f64();
                    (bits / (f64::from(shared.plan.uplink_mbit) * 1e6)) as f32
                } else {
                    0.0
                },
            };
            let before = stages.stage();
            let stage = stages.second(now);
            let throttle = &shared.plan.throttle;
            throttle.set_stage(stage);
            if shared.plan.uplink_mbit > 0 {
                // Everyone's share of the line, less what a datagram and his
                // own part take.
                let per_second = f64::from(shared.plan.uplink_mbit) * 1e6 / 8.0 / players.max(1) as f64;
                throttle.set_ceiling((per_second / STAGES[stage].hz(hz) - 160.0).max(0.0) as u32);
            }
            throttle.balance(taken.sent);
            *shared.stage_line.lock() = (stage, now);
            let changed = stage != before;
            if changed || (stage > 0 && last_log.elapsed() >= Duration::from_secs(10)) {
                last_log = Instant::now();
                let now_stage = throttle.now();
                info!(
                    players,
                    stage,
                    name = now_stage.name,
                    crowd_bytes = now_stage.view_bytes,
                    average_bytes = taken.sent.bytes / taken.sent.snapshots.max(1),
                    snapshots_per_s = now_stage.hz(hz),
                    pass = format_args!("{:.0} %", now.pass * 100.0),
                    late = format_args!("{:.0} %", now.late * 100.0),
                    merge = format_args!("{:.0} %", now.merge * 100.0),
                    "{}",
                    if changed { "load stage changed" } else { "load stage" }
                );
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Looks: who has seen whose character
// ---------------------------------------------------------------------------

// Every player's look is kept by the gateway for the whole cluster. A single
// shard sends each look to everybody; here a player gets the looks of the
// people around him, once each (and again when one changes), whatever zone
// they are in.

/// How often a player's surroundings are checked for looks he has not got.
const LOOKS_EVERY: Duration = Duration::from_millis(250);
/// Most looks sent to one player per check, so a crowd arrives over a second or
/// two and does not hold up his other messages.
const LOOKS_PER_CHECK: usize = 16;
/// The looks a player gets are those of the people nearest to him. A game makes
/// bodies for at most 240 of them (`mod/eagle-eye-crowd.hpp`); everybody else in
/// range is a figure without a face, so his look can wait until he comes near.
const LOOKS_NEAREST: usize = 320;
/// Players whose surroundings are checked per round at most. With more of them
/// everybody is still checked in turn: 60,000 take three seconds.
const LOOK_VIEWERS_PER_CHECK: usize = 5_000;
const LOOK_CELL: f32 = 24.0;

fn spawn_looks(backend: std::sync::Weak<ClusterBackend>) {
    let _ = thread::Builder::new().name("cluster-looks".into()).spawn(move || {
        // viewer -> owner -> revision sent
        let mut shown: HashMap<u64, HashMap<u64, u64>> = HashMap::new();
        let mut turn = 0usize;
        loop {
            let started = Instant::now();
            let Some(shared) = backend.upgrade() else {
                return;
            };
            if shared.stop.load(Ordering::Relaxed) {
                return;
            }
            let view = shared.merged_view();
            let live = shared.control.live.read().clone();
            if let (Some(view), false) = (view, live.is_empty()) {
                let mut cells: HashMap<(i32, i32), Vec<(Vec3, u64)>> = HashMap::new();
                for player in view.raw.players.iter().filter(|p| live.contains_key(&p.id)) {
                    cells
                        .entry(grid_cell(player.position, LOOK_CELL))
                        .or_default()
                        .push((player.position, player.id));
                }
                // A little further than a player can see, so the look is there
                // before the body.
                let radius = shared.state_limits.player_radius * 1.15 + 10.0;
                let cap = LOOKS_NEAREST;
                let mut frames: Vec<AppFrame> = Vec::new();
                let everybody = &view.raw.players;
                let from = if everybody.len() <= LOOK_VIEWERS_PER_CHECK || turn >= everybody.len() { 0 } else { turn };
                let to = everybody.len().min(from + LOOK_VIEWERS_PER_CHECK);
                turn = to;
                for viewer in &everybody[from..to] {
                    let near = near_looks(&cells, viewer.position, radius, viewer.id, cap);
                    if near.is_empty() {
                        continue;
                    }
                    let seen = shown.entry(viewer.id).or_default();
                    let mut sent = 0;
                    for owner in near {
                        let Some((revision, data)) = live.get(&owner) else {
                            continue;
                        };
                        if seen.get(&owner) == Some(revision) {
                            continue;
                        }
                        seen.insert(owner, *revision);
                        frames.push(AppFrame::to(viewer.id, data.as_ref().clone(), true));
                        sent += 1;
                        if sent == LOOKS_PER_CHECK {
                            break;
                        }
                    }
                }
                if !frames.is_empty() {
                    shared.stats.looks_sent.fetch_add(frames.len() as u64, Ordering::Relaxed);
                    shared.queue_frames(frames);
                }
                shown.retain(|viewer, seen| {
                    if seen.len() > 4 * cap {
                        seen.retain(|owner, _| live.contains_key(owner));
                    }
                    view.player(*viewer).is_some()
                });
            } else {
                shown.clear();
            }
            drop(shared);
            thread::sleep(LOOKS_EVERY.saturating_sub(started.elapsed()).max(Duration::from_millis(20)));
        }
    });
}

/// The owners of looks around a viewer, nearest first, at most `cap`. Looks at
/// the cells around him ring by ring and stops when nobody farther out can be
/// among the nearest `cap`, so standing in a crowd of thousands costs what the
/// nearest few cells hold.
fn near_looks(
    cells: &HashMap<(i32, i32), Vec<(Vec3, u64)>>,
    at: Vec3,
    radius: f32,
    viewer: u64,
    cap: usize,
) -> Vec<u64> {
    let (cx, cy) = grid_cell(at, LOOK_CELL);
    let reach = (radius / LOOK_CELL).ceil() as i32;
    let mut near: Vec<(f32, u64)> = Vec::new();
    let add = |x: i32, y: i32, near: &mut Vec<(f32, u64)>| {
        let Some(list) = cells.get(&(x, y)) else {
            return;
        };
        for (position, id) in list {
            let d = dist_sq(*position, at);
            if *id != viewer && d <= radius * radius {
                near.push((d, *id));
            }
        }
    };
    for ring in 0..=reach {
        if ring == 0 {
            add(cx, cy, &mut near);
        } else {
            for step in -ring..=ring {
                add(cx.saturating_add(step), cy.saturating_sub(ring), &mut near);
                add(cx.saturating_add(step), cy.saturating_add(ring), &mut near);
            }
            for step in (1 - ring)..ring {
                add(cx.saturating_sub(ring), cy.saturating_add(step), &mut near);
                add(cx.saturating_add(ring), cy.saturating_add(step), &mut near);
            }
        }
        // Whoever stands in the next ring is at least `ring` cells away.
        let safe = ring as f32 * LOOK_CELL;
        if near.len() >= cap && near.iter().filter(|(d, _)| *d <= safe * safe).count() >= cap {
            break;
        }
    }
    keep_nearest_legacy(&mut near, cap);
    near.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    near.into_iter().map(|(_, id)| id).collect()
}

// ---------------------------------------------------------------------------
// Across the borders
// ---------------------------------------------------------------------------

/// What the gateway must know about a client message without decoding it. The
/// tags are `ClientMessage`'s bincode variant numbers (a test pins them).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Crossing {
    /// Handled in the sender's zone.
    No,
    Voice,
    Look,
    /// A hit on this player.
    Hit(u64),
    /// Getting into this vehicle.
    Board(u64),
    /// Chat or a script event: see `control::words`.
    Words,
}

const TAG_EVENT: u32 = 3;
const TAG_VOICE_PACKET: u32 = 5;
const TAG_SET_APPEARANCE: u32 = 9;
const TAG_DAMAGE: u32 = 10;
const TAG_SCRIPT_EVENT: u32 = 11;
const TAG_EVENT_ENTER_VEHICLE: u32 = 0;
const TAG_EVENT_CHAT: u32 = 4;

fn crossing(data: &[u8]) -> Crossing {
    let u32_at = |at: usize| data.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")));
    let u64_at = |at: usize| data.get(at..at + 8).map(|b| u64::from_le_bytes(b.try_into().expect("8 bytes")));
    match u32_at(0) {
        Some(TAG_VOICE_PACKET) => Crossing::Voice,
        Some(TAG_SET_APPEARANCE) => Crossing::Look,
        Some(TAG_DAMAGE) => u64_at(4).map_or(Crossing::No, Crossing::Hit),
        Some(TAG_EVENT) if u32_at(4) == Some(TAG_EVENT_ENTER_VEHICLE) => {
            u64_at(8).map_or(Crossing::No, Crossing::Board)
        }
        Some(TAG_EVENT) if u32_at(4) == Some(TAG_EVENT_CHAT) => Crossing::Words,
        Some(TAG_SCRIPT_EVENT) => Crossing::Words,
        _ => Crossing::No,
    }
}

/// Client messages a second one player may send on average, and at once. A
/// game sends about 120 in a fight in a car with voice.
const FLOOD_PER_SEC: f32 = 300.0;
const FLOOD_BURST: f32 = 600.0;
/// Listeners of one voice packet: the nearest ones.
const MAX_VOICE_LISTENERS: usize = 96;
const SHARDS: usize = 64;

#[derive(Clone, Copy)]
struct Tokens {
    left: f32,
    at: Instant,
}

/// One token bucket per player, spread over a few locks: every packet loop
/// takes one per message.
struct Flood(Vec<Mutex<HashMap<u64, Tokens>>>);

impl Flood {
    fn new() -> Self {
        Self((0..SHARDS).map(|_| Mutex::new(HashMap::new())).collect())
    }

    fn allow(&self, player: u64) -> bool {
        let mut shard = self.0[(player % SHARDS as u64) as usize].lock();
        let now = Instant::now();
        let tokens = shard.entry(player).or_insert(Tokens {
            left: FLOOD_BURST,
            at: now,
        });
        let passed = now.duration_since(tokens.at).as_secs_f32();
        tokens.left = (tokens.left + passed * FLOOD_PER_SEC).min(FLOOD_BURST);
        tokens.at = now;
        if tokens.left < 1.0 {
            return false;
        }
        tokens.left -= 1.0;
        true
    }

    fn forget(&self, player: u64) {
        self.0[(player % SHARDS as u64) as usize].lock().remove(&player);
    }
}

/// The zone processes behind a gateway, when the gateway's process owns them.
pub(crate) trait ZoneHost {
    /// Starts every zone. Called before each run of the gateway.
    fn start(&mut self) -> Result<()>;
    /// Ends every zone; each saves its players first.
    fn stop(&mut self);
}

/// The backend of the current run; none while the server is stopped.
type BackendSlot = Arc<Mutex<Option<Arc<ClusterBackend>>>>;

pub fn run_gateway(args: GatewayArgs) -> Result<()> {
    run_gateway_with(args, None)
}

pub(crate) fn run_gateway_with(args: GatewayArgs, mut host: Option<Box<dyn ZoneHost>>) -> Result<()> {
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
    if args.sessions == 0 || args.sessions > pnet_core::world::SLOT_COUNT {
        bail!(
            "--sessions must be 1..={} (one UDP front = 8,192 slots; add --fronts for more)",
            pnet_core::world::SLOT_COUNT
        );
    }
    if args.fronts == 0 || args.fronts > 16 {
        bail!("--fronts must be 1..=16");
    }
    if args.shared_port && !args.front_ports.is_empty() {
        bail!("--shared-port and --front-ports exclude each other");
    }
    if args.shared_port && !pnet_core::server::can_share_port() {
        bail!("--shared-port works on Linux only");
    }
    let front_ports: Vec<u16> = if args.shared_port {
        vec![args.port; args.fronts]
    } else if args.front_ports.is_empty() {
        if u32::from(args.port) + args.fronts as u32 - 1 > u32::from(u16::MAX) {
            bail!("--port + --fronts runs past port 65535");
        }
        (0..args.fronts as u16).map(|front| args.port + front).collect()
    } else {
        if args.front_ports.len() != args.fronts - 1 {
            bail!(
                "--front-ports lists {} ports; {} fronts need {} (front 0 is --port)",
                args.front_ports.len(),
                args.fronts,
                args.fronts - 1
            );
        }
        std::iter::once(args.port)
            .chain(args.front_ports.iter().copied())
            .collect()
    };
    {
        let unique: HashSet<u16> = front_ports.iter().copied().collect();
        if (unique.len() != front_ports.len() && !args.shared_port) || front_ports.contains(&0) {
            bail!("every UDP front needs its own non-zero port: {front_ports:?}");
        }
    }
    let state_limits =
        crate::view_limits_from(args.radius, args.entities, args.vehicle_radius, args.vehicles)?;
    if args.legacy_entities == Some(0) || args.legacy_vehicles == Some(0) {
        bail!("--legacy-entities and --legacy-vehicles must be at least 1");
    }
    let legacy_limits = StateLimits {
        max_players: args.legacy_entities.unwrap_or(state_limits.max_players),
        max_vehicles: args.legacy_vehicles.unwrap_or(state_limits.max_vehicles),
        ..state_limits
    };
    let secret = crypto::load_secret(&args.key)
        .with_context(|| format!("load server secret {}", args.key.display()))?;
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
        identity: &args.identity,
        database: crate::database_url_from(args.database_url.clone()).is_some(),
    })?;
    ctrlc::set_handler(crate::lifecycle::request_exit).context("install shutdown handler")?;
    let slot: BackendSlot = Arc::new(Mutex::new(None));
    let accounts = match crate::database_url_from(args.database_url.clone()) {
        Some(url) => Some(crate::connect_sessions(&url)?),
        None => None,
    };
    let front_metrics: Vec<Arc<pnet_core::metrics::Metrics>> = (0..args.fronts)
        .map(|_| Arc::new(pnet_core::metrics::Metrics::default()))
        .collect();
    if args.metrics {
        let token = crate::admin_token()
        .context("--metrics needs PRAETOR_SERVER_TOKEN (the admin token)")?;
        let cluster = slot.clone();
        crate::metrics_http::start_many(
            &args.metrics_bind,
            args.metrics_port,
            token,
            front_metrics.clone(),
            Some(Arc::new(move || {
                cluster.lock().as_ref().map(|cluster| cluster.render_metrics()).unwrap_or_default()
            })),
        )
        .context("start gateway metrics endpoint")?;
    }
    info!(
        sessions = args.sessions,
        players = state_limits.max_players,
        legacy_players = legacy_limits.max_players,
        radius = state_limits.player_radius,
        vehicles = state_limits.max_vehicles,
        legacy_vehicles_max = legacy_limits.max_vehicles,
        vehicle_radius = state_limits.vehicle_radius,
        registry = heartbeat.is_some(),
        "cluster gateway view limits"
    );
    let cfg = ServerConfig {
        bind: args.bind.clone(),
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
        state_v10: !args.no_state_v10,
        state_v11: !args.no_state_v11,
        throttle: Arc::default(),
        front: 0,
        compress_snapshots: args.compress_snapshots,
        state_limits,
        snapshot_threads: args.snap_threads,
        // The fronts share the machine: 16 with eight threads for new
        // connections each left none for the snapshots of those inside.
        handshake_workers: (args.handshake_workers * 2)
            .div_ceil(args.fronts.max(1))
            .clamp(args.handshake_workers.min(2), args.handshake_workers.max(1)),
        joins_when_busy: (pnet_core::server::JOINS_WHEN_BUSY / args.fronts.max(1)).max(32),
        handshakes_per_ip: args.hs_per_ip,
        seconds: args.seconds,
        server_name: args.name.clone(),
        report: args.report.clone(),
        quiet: args.quiet,
        heartbeat,
        join_public_key,
        backend: None,
        shutdown: None,
        metrics: None,
        ..Default::default()
    };
    info!(
        zones = endpoints.len(),
        initial_zone = %initial_zone,
        fronts = args.fronts,
        ports = ?front_ports,
        sessions_per_front = args.sessions,
        places = args.players.unwrap_or(args.fronts * args.sessions),
        moving_borders = !args.fixed_borders,
        balance_interval_ms = args.balance_interval_ms,
        "cluster gateway starting"
    );
    let admin_token = crate::admin_token();
    if accounts.is_some() && admin_token.is_none() {
        bail!("accounts need the admin API for logins; set PRAETOR_SERVER_TOKEN");
    }
    match gateway_admin_binding(args.admin_port, &args.admin_bind, admin_token)? {
        Some((port, token)) => {
            let (database, sessions) = accounts.unzip();
            admin::start_realm(
                Arc::new(ClusterRealm(slot.clone())),
                admin::AdminConfig {
                    bind: args.admin_bind.clone(),
                    port,
                    token,
                    audit_path: args.audit_log.clone(),
                    server_name: args.name.clone(),
                    owners: crate::owner_list(&args.owners),
                    places: args.players.unwrap_or(args.fronts * args.sessions),
                },
                database,
                sessions,
            )
            .with_context(|| format!("start gateway admin API on port {port}"))?;
        }
        None => warn!("PRAETOR_SERVER_TOKEN is not set; gateway admin HTTP API disabled"),
    }
    let control = ControlConfig {
        appearance_store: Some(args.appearance_store.clone()),
        resources: Some(args.resources.clone()),
        resource_data: Some(args.resource_data.clone()),
        hot_reload: !args.hot_reload.no_hot_reload,
        moderation: Some(args.moderation.clone()),
        pvp: !args.no_pvp,
        admins: args.admins.clone(),
        audit_log: Some(args.audit_log.clone()),
        map: args.map.clone().into(),
        multimap: args.multimap.config(&args.bind, args.port, true),
    };

    let who = crate::identity::Service::start(&args.identity, &crate::server_key(&args.key, args.public_key.as_deref())?)?;

    // One pass is one run of the server. A restart from the admin API or the
    // owner panel makes another; a stop waits in `finish_run`.
    loop {
        if let Some(host) = host.as_mut() {
            host.start()?;
        }
        let control = Control::new(control.clone()).map_err(|error| anyhow::anyhow!(error))?;
        let backend = ClusterBackend::new(
            zone_addrs.clone(),
            initial_zone,
            args.name.clone(),
            tick_hz,
            snapshot_hz,
            gateway_key,
            args.fronts,
            args.join_spread_at,
            !args.fixed_borders,
            args.balance_interval_ms,
            LoadPlan {
                max_players: args.players.unwrap_or(args.fronts * args.sessions).max(1),
                share_at: args.share_at,
                uplink_mbit: crate::uplink::limit(args.uplink_mbit, &args.bind),
                throttle: cfg.throttle.clone(),
            },
            state_limits,
            legacy_limits,
            map.clone(),
            args.voice_range,
            control,
        );
        let _ = backend.who.set((who.clone(), args.identity.require_account));
        let shutdown = Arc::new(AtomicBool::new(false));
        let result = run_fronts(&args, &cfg, &front_ports, &front_metrics, &secret, &backend, &slot, shutdown);
        *slot.lock() = None;
        backend.shutdown();
        drop(backend);
        if let Some(host) = host.as_mut() {
            host.stop();
        }
        result?;
        if !crate::lifecycle::finish_run() {
            return Ok(());
        }
        info!("restarting the cluster");
    }
}

/// Serves every UDP front until the shutdown flag is set.
#[allow(clippy::too_many_arguments)]
fn run_fronts(
    args: &GatewayArgs,
    cfg: &ServerConfig,
    front_ports: &[u16],
    front_metrics: &[Arc<pnet_core::metrics::Metrics>],
    secret: &[u8],
    backend: &Arc<ClusterBackend>,
    slot: &BackendSlot,
    shutdown: Arc<AtomicBool>,
) -> Result<()> {
    // Every front binds before any of them runs, so a busy port fails the
    // start instead of leaving a gateway with fewer fronts.
    if args.shared_port {
        // The fronts may share the port with each other, not with another
        // server that is running already.
        let taken = std::net::UdpSocket::bind((args.bind.as_str(), args.port));
        taken.with_context(|| format!("UDP port {} is in use", args.port))?;
    }
    let mut servers = Vec::with_capacity(args.fronts);
    for front in 0..args.fronts {
        let mut cfg = cfg.clone();
        cfg.port = front_ports[front];
        cfg.front = front;
        cfg.shared_port = args.shared_port && args.fronts > 1;
        cfg.shutdown = Some(shutdown.clone());
        cfg.backend = Some(Arc::new(FrontBackend {
            shared: backend.clone(),
            front: front as u16,
        }) as Arc<dyn GameBackend>);
        cfg.metrics = Some(front_metrics[front].clone());
        if front > 0 {
            // The first front reports the whole cluster to the registry.
            cfg.heartbeat = None;
            cfg.quiet = true;
            cfg.report = cfg.report.as_ref().map(|path| {
                let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("report");
                path.with_file_name(format!("{stem}-front{front}.json"))
            });
        }
        let server = Server::new(cfg, secret.to_vec())
            .with_context(|| format!("start UDP front {front} on port {}", front_ports[front]))?;
        servers.push(server);
    }
    *slot.lock() = Some(backend.clone());
    crate::lifecycle::begin_run(shutdown.clone());
    let mut servers = servers.into_iter();
    let first = servers.next().expect("at least one front");
    let others: Vec<JoinHandle<()>> = servers
        .enumerate()
        .map(|(index, server)| {
            let shutdown = shutdown.clone();
            thread::Builder::new()
                .name(format!("gateway-front-{}", index + 1))
                .spawn(move || {
                    if let Err(error) = server.run() {
                        warn!(front = index + 1, "UDP front stopped: {error:#}");
                    }
                    // One front stopping stops the gateway.
                    shutdown.store(true, Ordering::SeqCst);
                })
                .expect("spawn gateway front")
        })
        .collect();
    let result = first.run();
    shutdown.store(true, Ordering::SeqCst);
    for handle in others {
        let _ = handle.join();
    }
    result?;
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

    /// A frame as `write_message` puts it on the wire.
    fn test_rpc_frame(cipher: &RpcCipher, payload: &[u8], seq: u64) -> Vec<u8> {
        let header = RpcStream::header(payload.len(), seq);
        let mut frame = header.to_vec();
        frame.extend_from_slice(payload);
        let tag = cipher.seal(seq, &header, &mut frame[RPC_HEADER_LEN..]).unwrap();
        frame.extend_from_slice(&tag);
        frame
    }

    /// What a full zone says to somebody new still goes into one frame when the gateway puts its own long name into it.
    #[test]
    fn a_full_welcome_has_room_for_a_long_server_name() {
        use crate::protocol::{PlayerProfile, WorldSnapshot};
        let peer = |id: u64| PlayerProfile {
            id,
            name: format!("Player {id}"),
            admin: false,
            balance: 0,
            level: 1,
            xp: 0,
            character_hash: 0,
            model: 0,
        };
        let long = "-=[ The longest name of a roleplay server in all of Leonida ]=-";
        let mut cut = 0;
        for crowd in 10..30 {
            let zone = crate::backend::fit_welcome(ServerMessage::Welcome {
                player_id: 1,
                tick_hz: 20,
                snapshot_hz: 20,
                server_name: "PRAETOR zone 1".into(),
                admin: false,
                peers: (2..2 + crowd).map(peer).collect(),
                vehicles: Vec::new(),
                world: WorldSnapshot { clock_seconds: 1, day: 1, weather: 1, revision: 1 },
            })
            .unwrap();
            let count = |bytes: &[u8]| match bincode::deserialize::<ServerMessage>(bytes) {
                Ok(ServerMessage::Welcome { server_name, peers, snapshot_hz, .. }) => (server_name, peers.len(), snapshot_hz),
                other => panic!("{other:?}"),
            };
            for name in ["Praetor Official", "A7 City - GTA6Vietnam [Beta]", long] {
                let bytes = renamed_welcome(zone.clone(), name, 20, 60);
                assert!(bytes.len() <= pnet_core::session::MAX_RELIABLE_BODY, "{name}: {} bytes", bytes.len());
                let (shown, peers, hz) = count(&bytes);
                assert_eq!((shown.as_str(), hz), (name, 60));
                let had = count(&zone).1;
                assert!(peers + 2 >= had, "{peers} of {had} are left");
                cut += had - peers;
            }
        }
        assert!(cut > 0, "the longest name does need the room of somebody");
    }

    #[test]
    fn looks_come_from_the_nearest_people_in_a_crowd_and_across_the_map() {
        // 6,000 in a crowd 60 m wide, 600 spread over a kilometre.
        let mut seed = 0x1234_5678u32;
        let mut next = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) as f32 / (1 << 24) as f32
        };
        let people: Vec<(Vec3, u64)> = (0..6_600u64)
            .map(|id| {
                let half = if id < 6_000 { 30.0 } else { 500.0 };
                (Vec3::new((next() * 2.0 - 1.0) * half, (next() * 2.0 - 1.0) * half, 3.0), id + 1)
            })
            .collect();
        let mut cells: HashMap<(i32, i32), Vec<(Vec3, u64)>> = HashMap::new();
        for (position, id) in &people {
            cells.entry(grid_cell(*position, LOOK_CELL)).or_default().push((*position, *id));
        }
        for viewer in [1u64, 77, 3_000, 6_010, 6_300, 6_600] {
            let at = people[viewer as usize - 1].0;
            for (radius, cap) in [(412.5, LOOKS_NEAREST), (412.5, 40), (90.0, LOOKS_NEAREST)] {
                let mut all: Vec<(f32, u64)> = people
                    .iter()
                    .filter(|(_, id)| *id != viewer)
                    .map(|(position, id)| (dist_sq(*position, at), *id))
                    .filter(|(d, _)| *d <= radius * radius)
                    .collect();
                all.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
                all.truncate(cap);
                let want: Vec<u64> = all.into_iter().map(|(_, id)| id).collect();
                assert_eq!(near_looks(&cells, at, radius, viewer, cap), want, "viewer {viewer}, {radius} m, {cap}");
            }
        }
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
        let admin_kick = ZoneRequest::Order {
            order: ZoneOrder::Kick {
                player_id: 1,
                reason: "test".into(),
            },
        };
        let admin_ban = ZoneRequest::Order {
            order: ZoneOrder::Ban { player_id: 1 },
        };
        let import = ZoneRequest::Import {
            transfer: ZoneTransfer {
                players: Vec::new(),
                vehicles: Vec::new(),
            },
        };
        let import_batch = ZoneRequest::ImportBatch {
            transfers: Vec::new(),
        };
        let set_map = ZoneRequest::SetMap {
            epoch: 1,
            map: parse_map(&["1=0,0,1,1".to_string()]).unwrap(),
        };
        let player_message = ZoneRequest::PlayerMessage {
            player_id: 1,
            data: Vec::new(),
            hops: 1,
        };
        let join_batch = ZoneRequest::JoinBatch { items: Vec::new() };
        let leave_batch = ZoneRequest::LeaveBatch {
            player_ids: vec![1],
        };
        for request in [
            &join,
            &join_batch,
            &message,
            &welcome,
            &raw,
            &poll,
            &admin_players,
            &admin_characters,
            &admin_kick,
            &admin_ban,
            &set_map,
        ] {
            assert!(request.allowed_for(RpcRole::Gateway));
            assert!(!request.allowed_for(RpcRole::Peer));
        }
        assert!(leave.allowed_for(RpcRole::Gateway));
        assert!(leave.allowed_for(RpcRole::Peer));
        assert!(leave_batch.allowed_for(RpcRole::Gateway));
        assert!(leave_batch.allowed_for(RpcRole::Peer));
        assert!(import.allowed_for(RpcRole::Peer));
        assert!(!import.allowed_for(RpcRole::Gateway));
        assert!(import_batch.allowed_for(RpcRole::Peer));
        assert!(!import_batch.allowed_for(RpcRole::Gateway));
        assert!(player_message.allowed_for(RpcRole::Peer));
        assert!(!player_message.allowed_for(RpcRole::Gateway));
    }

    /// The tags `crossing` reads are bincode's variant numbers.
    #[test]
    fn messages_that_cross_borders_are_recognised() {
        use crate::protocol::{Appearance, ClientEvent, DamageReport, Vec3 as V};
        let of = |message: &ClientMessage| crossing(&bincode::serialize(message).unwrap());
        let voice = ClientMessage::VoicePacket { sequence: 1, opus: vec![1, 2, 3] };
        assert_eq!(of(&voice), Crossing::Voice);
        assert_eq!(of(&ClientMessage::SetAppearance(Appearance::default())), Crossing::Look);
        let hit = ClientMessage::Damage(DamageReport {
            target: 0x1_0000_0007,
            weapon: 1,
            amount: 20.0,
            bone: 0,
            melee: false,
            from: V::default(),
            at: V::default(),
        });
        assert_eq!(of(&hit), Crossing::Hit(0x1_0000_0007));
        let board = ClientMessage::Event(ClientEvent::EnterVehicle { vehicle_id: 0x2_0000_0003, seat: 1 });
        assert_eq!(of(&board), Crossing::Board(0x2_0000_0003));
        for other in [
            ClientMessage::Event(ClientEvent::ExitVehicle),
            ClientMessage::NpcGone { ids: vec![1] },
        ] {
            assert_eq!(of(&other), Crossing::No, "{other:?}");
        }
        for text in [
            ClientMessage::Event(ClientEvent::Chat { text: "hi".into() }),
            ClientMessage::ScriptEvent { name: "x".into(), payload: "[]".into() },
        ] {
            assert_eq!(of(&text), Crossing::Words, "{text:?}");
        }
        assert_eq!(crossing(&[]), Crossing::No);
        assert_eq!(crossing(&TAG_DAMAGE.to_le_bytes()), Crossing::No);
    }

    #[test]
    fn a_flooding_player_is_held_to_his_share() {
        let flood = Flood::new();
        let passed = (0..5_000).filter(|_| flood.allow(7)).count();
        assert!((600..=700).contains(&passed), "{passed}");
        assert!(flood.allow(8), "others are not affected");
        flood.forget(7);
        assert!(flood.allow(7));
    }

    #[test]
    fn the_beat_slows_down_for_a_large_world() {
        let beat = Beat::new(20);
        assert_eq!(beat.every_us.load(Ordering::Relaxed), 25_000);
        for _ in 0..20 {
            beat.cost(Duration::from_millis(60), 1);
        }
        assert_eq!(beat.every_us.load(Ordering::Relaxed) / 1_000, 49);
        for _ in 0..400 {
            beat.cost(Duration::from_millis(2), 0);
        }
        assert!(beat.every_us.load(Ordering::Relaxed) < 26_000);
        // Twice as far apart while everybody gets half as many snapshots.
        let half = STAGES.iter().position(|stage| stage.every == 2 * STAGES[1].every).unwrap();
        for _ in 0..12 {
            beat.cost(Duration::from_millis(60), half);
        }
        assert_eq!(beat.every_us.load(Ordering::Relaxed) / 1_000, 99);
        for _ in 0..200 {
            beat.cost(Duration::from_millis(2), 0);
        }
        let next = beat.next();
        assert!(next + Duration::from_millis(1) > beat.start.elapsed());
        assert!(next < beat.start.elapsed() + Duration::from_millis(30));
    }

    /// What one beat costs with `PNET_COST_PLAYERS` (60,000) in one zone, then
    /// in sixteen: `cargo test --release -p pnet-server beat_cost -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn beat_cost() {
        let total: usize = std::env::var("PNET_COST_PLAYERS").ok().and_then(|n| n.parse().ok()).unwrap_or(60_000);
        for zones in [1u16, 16] {
            let mut cores = Vec::new();
            let mut ids = Vec::new();
            for zone in 1..=zones {
                let mut core = Core::new("cost", 0);
                core.set_zone_id(ZoneId(zone));
                for n in 0..total / zones as usize {
                    let (id, _) = core.join(&format!("bot-{zone}-{n}")).unwrap();
                    ids.push((zone as usize - 1, id));
                }
                cores.push(PraetorBackend::new(Arc::new(Mutex::new(core)), None, &[], 0.0));
            }
            let place = |i: usize, t: f32| {
                let (x, y) = ((i * 7_919 % 12_000) as f32 - 6_000.0, (i * 104_729 % 14_000) as f32 - 7_000.0);
                (x + t, y)
            };
            let mut sent: Vec<SentNames> = (0..zones).map(|_| SentNames::default()).collect();
            let mut known: Vec<KnownNames> = (0..zones).map(|_| KnownNames::default()).collect();
            for round in 1..=4u32 {
                let mut items: Vec<Vec<ClientItem>> = vec![Vec::new(); zones as usize];
                for (i, (zone, id)) in ids.iter().enumerate() {
                    let (x, y) = place(i, round as f32 * 0.5);
                    let input = crate::protocol::PlayerInput {
                        seq: round,
                        position: crate::protocol::Vec3::new(x, y, 3.0),
                        velocity: crate::protocol::Vec3::new(5.0, 0.0, 0.0),
                        yaw: 1.0,
                        pitch: 0.0,
                        health: 100.0,
                        armor: 0.0,
                        weapon: 1,
                        flags: 1,
                        vehicle_id: 0,
                        seat: 0,
                        character_hash: 0,
                        model: 7,
                    };
                    let data = bincode::serialize(&ClientMessage::Player(input)).unwrap();
                    items[*zone].push(ClientItem { player_id: *id, via: Via::Own, data: Blob(data) });
                }
                let ms = |from: Instant| from.elapsed().as_secs_f64() * 1e3;
                let at = Instant::now();
                let wire: Vec<Vec<u8>> = items.iter().map(|items| bincode::serialize(items).unwrap()).collect();
                let encode_moves = ms(at);
                let at = Instant::now();
                let moves: Vec<Vec<(u64, ClientMessage)>> = wire
                    .iter()
                    .map(|bytes| {
                        let items: Vec<ClientItem> = bincode::deserialize(bytes).unwrap();
                        items.into_iter().map(|item| (item.player_id, bincode::deserialize(&item.data.0).unwrap())).collect()
                    })
                    .collect();
                let decode_moves = ms(at);
                let at = Instant::now();
                for (backend, moves) in cores.iter().zip(&moves) {
                    backend.apply_moves(moves);
                }
                let apply = ms(at);
                let at = Instant::now();
                let raws: Vec<packed::Rows> = cores.iter().map(|backend| backend.core().lock().raw_rows()).collect();
                let copy = ms(at);
                let at = Instant::now();
                let packed: Vec<Vec<u8>> = raws
                    .into_iter()
                    .zip(&mut sent)
                    .zip(&cores)
                    .map(|((rows, sent), backend)| {
                        let state = sent.pack(rows, ZoneLoad::default(), |ids| backend.core().lock().names_of(ids));
                        bincode::serialize(&state).unwrap()
                    })
                    .collect();
                let pack = ms(at);
                let bytes: usize = packed.iter().map(Vec::len).sum();
                let at = Instant::now();
                let states: Vec<(ZoneId, Arc<RawState>)> = packed
                    .iter()
                    .zip(&mut known)
                    .enumerate()
                    .map(|(i, (bytes, known))| {
                        let state: PackedState = bincode::deserialize(bytes).unwrap();
                        (ZoneId(i as u16 + 1), Arc::new(known.unpack(state).unwrap()))
                    })
                    .collect();
                let unpack = ms(at);
                let at = Instant::now();
                let merged = merge_raw_states(&states, &HashMap::new(), 2);
                let merge = ms(at);
                let at = Instant::now();
                let view = MergedView::new(1, merged).after(None, 75, 2);
                view.cells();
                let build = ms(at);
                if round == 4 {
                    println!(
                        "{total} players in {zones} zone(s): moves: write {encode_moves:.1} read {decode_moves:.1} apply {apply:.1} ms; \
                         state: copy {copy:.1} pack {pack:.1} ({} KB) unpack {unpack:.1} merge {merge:.1} encode {build:.1} ms",
                        bytes / 1024
                    );
                }
            }
        }
    }

    #[test]
    fn frame_kinds_and_zone_population_events_are_recognised() {
        use crate::protocol::WorldEvent;
        let population = bincode::serialize(&ServerMessage::ScriptEvent {
            name: "leonida:population".into(),
            payload: "{\"players\":3}".into(),
        })
        .unwrap();
        assert!(is_population_frame(&population));
        assert_eq!(frame_kind(&population), "script_event");
        let other_script = bincode::serialize(&ServerMessage::ScriptEvent {
            name: "leonida:populationx".into(),
            payload: String::new(),
        })
        .unwrap();
        assert!(!is_population_frame(&other_script));
        let chat = bincode::serialize(&ServerMessage::Event(WorldEvent::Chat {
            from: 1,
            name: "a".into(),
            text: "hi".into(),
        }))
        .unwrap();
        assert!(!is_population_frame(&chat));
        assert_eq!(frame_kind(&chat), "chat");
        let pong = bincode::serialize(&ServerMessage::Pong {
            client_time_ms: 1,
            server_time_ms: 2,
        })
        .unwrap();
        assert_eq!(frame_kind(&pong), "pong");
        assert_eq!(frame_kind(&[]), "empty");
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
        let mut frame = test_rpc_frame(&client.send_key, &payload, client.send_seq);
        assert!(
            frame[RPC_HEADER_LEN..RPC_HEADER_LEN + payload.len()] != payload[..],
            "the payload must not be readable on the wire"
        );
        frame[RPC_HEADER_LEN] ^= 0x80;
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
        let frame = test_rpc_frame(&client.send_key, &payload, client.send_seq);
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
            ZoneRequest::Order {
                order: ZoneOrder::Ban { player_id: 1 },
            },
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
            .write_request(&ZoneRequest::Order {
                order: ZoneOrder::Ban { player_id: 42 },
            })
            .expect("write gateway admin kick");
        match gateway.read_reply().expect("read gateway admin kick reply") {
            ZoneReply::Order {
                reply: OrderReply::Done(ok),
            } => assert!(!ok),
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

    /// Somebody crosses from zone 1 into zone 2 and leaves the server before the gateway knows: it tells zone 1, and zone 1
    /// tells zone 2. In 0.4.0 zone 2 refused that, and he stood there until the gateway missed him.
    #[test]
    fn a_leave_follows_the_player_into_the_other_zone() {
        let (gateway_key, peer_key) = ([0x55u8; RPC_KEY_LEN], [0x66u8; RPC_KEY_LEN]);
        let map = ["1=-1000,-1000,0,1000".to_string(), "2=0,-1000,1000,1000".to_string()];
        let zone = |id: u16, peers: HashMap<ZoneId, SocketAddr>| {
            let core = Arc::new(Mutex::new(Core::new(&format!("zone-{id}"), 0)));
            core.lock().set_zone_id(ZoneId(id));
            let backend = Arc::new(PraetorBackend::new(core.clone(), None, &[], 60.0));
            let map = parse_map(&map).expect("parse test map");
            let ctx = ZoneContext::new(ZoneId(id), map, peers, core.clone(), backend, gateway_key, peer_key);
            (Arc::new(ctx), core)
        };
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind zone 2");
        let addr = listener.local_addr().expect("address of zone 2");
        let (two, core_two) = zone(2, HashMap::new());
        let served = two.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("zone 1 connects");
            handle_zone_connection(stream, served, stopping);
        });
        let (one, _) = zone(1, HashMap::from([(ZoneId(2), addr)]));

        let gone = two.join(0, "Gone", "").expect("join zone 2").player_id;
        let stays = two.join(1, "Stays", "").expect("join zone 2").player_id;
        one.last_handoff.lock().insert(gone, ZoneId(2));
        one.leave(&[gone]);
        let left: Vec<u64> = core_two.lock().raw_rows().ids.iter().map(|(id, _)| *id).collect();
        assert_eq!(left, vec![stays], "zone 2 lets him go at once");
        // Nothing is left to be told to anybody.
        assert!(one.take_uncertain(gone).is_empty() && one.take_last_handoff(gone).is_none());
        stop.store(true, Ordering::SeqCst);
        drop(one);
        server.join().expect("zone 2 ends");
    }

    #[test]
    fn merge_prefers_live_route_and_sorts_ids() {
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
        let state = |tick: u64, players: Vec<PlayerState>| {
            Arc::new(RawState {
                tick,
                server_time_ms: tick,
                players,
                ..RawState::default()
            })
        };
        let states = vec![
            (ZoneId(1), state(1, vec![player(4, 1.0), player(10, 1.0), player(30, 1.0)])),
            (ZoneId(2), state(2, vec![player(7, 2.0), player(10, 2.0)])),
            (ZoneId(3), state(1, vec![player(1, 3.0), player(40, 3.0)])),
        ];
        let routes = HashMap::from([(10u64, ZoneId(2))]);
        for threads in [1, 4] {
            let (raw, _) = merge_raw_states(&states, &routes, threads);
            assert_eq!(raw.tick, 2);
            assert_eq!(raw.players.iter().map(|p| p.id).collect::<Vec<_>>(), [1, 4, 7, 10, 30, 40]);
            assert_eq!(raw.players[3].position.x, 2.0);
            assert!(Arc::ptr_eq(&raw.players[3].name, &states[1].1.players[1].name), "the poller's string");
        }
        // The other route wins when it changes.
        let (moved, _) = merge_raw_states(&states, &HashMap::from([(10u64, ZoneId(1))]), 1);
        assert_eq!(moved.players[3].position.x, 1.0);
        // One zone alone: its state as it is, not a copy.
        let (alone, _) = merge_raw_states(&states[..1], &routes, 1);
        assert!(Arc::ptr_eq(&alone, &states[0].1));
    }

    #[test]
    fn a_fronts_messages_reach_its_lane_in_order() {
        let queue = MessageQueue::new(16);
        assert_eq!(queue.lanes.len(), 4);
        for n in 0..100u8 {
            queue.push(5, 1, Via::Own, vec![n]);
            queue.push(6, 2, Via::Own, vec![n]);
        }
        assert_eq!(queue.len(), 200);
        assert!(queue.take(0, Duration::from_millis(1)).is_empty());
        let got: Vec<u8> = queue.take(1, Duration::from_millis(1)).iter().map(|item| item.data.0[0]).collect();
        assert_eq!(got, (0..100).collect::<Vec<u8>>());
        assert_eq!(queue.len(), 100);
        // A sleeping lane wakes up for the first message.
        let queue = Arc::new(MessageQueue::new(1));
        let sleeper = {
            let queue = queue.clone();
            thread::spawn(move || {
                let started = Instant::now();
                (queue.take(0, Duration::from_secs(5)).len(), started.elapsed())
            })
        };
        thread::sleep(Duration::from_millis(60));
        queue.push(0, 1, Via::Own, vec![1]);
        let (count, waited) = sleeper.join().unwrap();
        assert!(count == 1 && waited < Duration::from_secs(2), "{waited:?}");
        // Large bursts go in requests of a bounded size, in order.
        for n in 0..20_000u32 {
            queue.push(0, 1, Via::Own, n.to_le_bytes().to_vec());
        }
        let parts = batches(queue.take(0, Duration::ZERO));
        assert_eq!(parts.iter().map(Vec::len).collect::<Vec<_>>(), [8_192, 8_192, 3_616]);
        assert_eq!(parts[2][0].data.0, 16_384u32.to_le_bytes());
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
        let view = MergedView::new(1, (Arc::new(raw.clone()), Vec::new()));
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
