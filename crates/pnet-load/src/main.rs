//! `pnet-load` — real UDP clients for the Praetor Net scale test.
//!
//! Every bot owns its own UDP socket and performs the real hybrid handshake.
//! It sends authoritative movement samples and checks that the snapshot's
//! echoed position matches what it sent, so a "connected" count cannot be
//! faked by a socket that never synchronised. Each bot also times its own
//! wait from the init send to the first Welcome the load loop reads, so the
//! wait for the next tick is part of the number.

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use clap::Parser;
use pnet_core::client::{CellMode, Client, ClientEvent, Protocol};
use pnet_core::proto::Input;
use pnet_core::view::{Hist, ViewStats};
use serde::Serialize;

mod crowd;
mod ready;
mod roam;

use crowd::{Checked, CrowdBot};
use ready::Ready;
use roam::{RoamBot, RoamConfig};

mod fighter;
mod mapper;
mod owner;
mod partner;
mod taxi;

/// How a car stands that points along `yaw` (the game's heading in radians), in the adapter's form: a quaternion of the
/// radians taken for degrees (`pnet_core::proto10::true_rotation`). A real one arrives as another heading altogether.
fn upright(yaw: f32) -> pnet_core::game_protocol::Quat {
    let (sin, cos) = (yaw / 2.0).sin_cos();
    pnet_core::proto10::adapter_rotation(pnet_core::game_protocol::Quat { x: 0.0, y: 0.0, z: sin, w: cos })
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_car_points_where_it_was_told_to() {
        for yaw in [0.0f32, 0.3, 1.6, 3.0, -2.2] {
            let q = pnet_core::proto10::true_rotation(super::upright(yaw));
            let is = 2.0 * q.z.atan2(q.w);
            let off = (is - yaw).rem_euclid(std::f32::consts::TAU);
            assert!(off.min(std::f32::consts::TAU - off) < 0.01, "{yaw} arrives as {is}");
        }
    }
}

#[derive(Parser)]
#[command(
    name = "pnet-load",
    version,
    about = "Real encrypted UDP client swarm for PRAETOR NET/1"
)]
struct Cli {
    /// Server address. Several, comma-separated (the UDP fronts of a cluster
    /// gateway): bot i joins server i mod n.
    #[arg(long, default_value = "127.0.0.1:39400")]
    server: String,
    #[arg(long, default_value = "keys/server.pub")]
    public_key: PathBuf,
    /// First bot number of this process: bots are named bot-<index_offset + i>
    /// and take the model, server, socket address and area slot of that number,
    /// so several processes (waves) can share one server without name clashes
    /// or standing on each other.
    #[arg(long, default_value_t = 0)]
    index_offset: usize,
    #[arg(long, default_value_t = 8000)]
    clients: usize,
    #[arg(long, default_value_t = 16)]
    threads: usize,
    #[arg(long, default_value_t = 30)]
    seconds: u64,
    #[arg(long, default_value = "compact")]
    protocol: String,
    /// grid (walkers on a 20 m grid) or crowd40 (the fixed gate scene of
    /// docs/CAPACITY.md; needs --protocol game --clients 40).
    #[arg(long, default_value = "grid")]
    scene: String,
    /// How many of the game clients join with protocol 9; the others use 10.
    /// Give the --clients number for a protocol 9 run, or less for a mixed one.
    #[arg(long, default_value_t = 0)]
    v9_clients: usize,
    /// State wire of the other clients: 11 (cells) or 10 (deltas).
    #[arg(long, default_value_t = 11)]
    wire: u16,
    /// One bot in this many reads everything the server sends; the others
    /// open every datagram and read their own part of it. For runs with more
    /// bots than the machine can decode the world for.
    #[arg(long, default_value_t = 1)]
    decode_every: usize,
    /// Measure rates and bytes only after every client is in sync; --seconds
    /// then counts from that moment. Without it the join ramp is included.
    #[arg(long)]
    steady: bool,
    /// Longest join ramp --steady waits for.
    #[arg(long, default_value_t = 90)]
    ramp_seconds: u64,
    /// Clients that join in a second; 0: all at once. On one machine with the
    /// server the clients' share of so many handshakes is work that real ones do
    /// at home.
    #[arg(long, default_value_t = 0)]
    join_rate: usize,
    /// Input samples per second per client.
    #[arg(long, default_value_t = 10)]
    rate: u64,
    /// The same for those outside the --crowd (--rate if not given). For runs
    /// with more clients than this machine can play at the full rate.
    #[arg(long)]
    far_rate: Option<u64>,
    /// Metres allowed between the last sent position and the server echo.
    #[arg(long, default_value_t = 3.0)]
    sync_radius: f32,
    /// WAN profile preset: cable, wan, lossy or mobile. Explicit loss and
    /// jitter flags override the preset.
    #[arg(long, default_value = "cable")]
    profile: String,
    /// Simulated packet loss in both directions, percent. Overrides --profile.
    #[arg(long)]
    loss_pct: Option<f64>,
    /// Simulated downstream jitter, milliseconds. Overrides --profile.
    #[arg(long)]
    jitter_ms: Option<u32>,
    /// Soak gate: minimum p05 per-client snapshot rate in Hz.
    #[arg(long, default_value_t = 15.0)]
    min_hz: f64,
    /// Soak gate: minimum percent of requested clients that must be synced.
    #[arg(long, default_value_t = 99.0)]
    min_sync_pct: f64,
    /// Signed join token. Use one with no name binding for a bot swarm.
    #[arg(long)]
    join_token: Option<String>,
    #[arg(long)]
    report: Option<PathBuf>,
    #[arg(long)]
    quiet: bool,
    /// Ask for prioritized snapshots (interest management, LOD tiers,
    /// client-side extrapolation and smoothing). The report then includes
    /// correction, snap and state-age figures.
    #[arg(long)]
    priority: bool,
    /// Multi-shard: rendezvous HOST:PORT. Every bot joins the shard that owns
    /// its spawn point and follows transfers when it crosses a border.
    #[arg(long)]
    directory: Option<String>,
    #[arg(long, default_value = "Official")]
    region: String,
    /// A crowd: COUNT,X,Z,RADIUS (repeatable). These bots wander in the disc.
    #[arg(long = "hotspot", value_name = "COUNT,X,Z,RADIUS")]
    hotspots: Vec<String>,
    /// Fast movers: COUNT,SPEED. Bots on long circles around the centre at
    /// SPEED m/s, crossing cell borders.
    #[arg(long, value_name = "COUNT,SPEED")]
    movers: Option<String>,
    /// Spread the remaining bots evenly over a square of this half-size (m)
    /// instead of the classic grid.
    #[arg(long)]
    spread: Option<f32>,
    /// Ground plane: xz (the default: x and z vary, y = 0, as the benchmarks
    /// always ran) or xy (a game map plane: x and y vary, z is --height), so a
    /// game client at --center sees the swarm standing in the world.
    #[arg(long, default_value = "xz")]
    plane: String,
    /// Grid centre on the plane, "X,Y". Only with --plane xy.
    #[arg(long, default_value = "0,0", allow_hyphen_values = true)]
    center: String,
    /// Metres between grid neighbours of the classic grid (100 per row).
    #[arg(long, default_value_t = 20.0)]
    spacing: f32,
    /// Radius in metres of each classic-grid bot's walking circle.
    #[arg(long, default_value_t = 6.0)]
    wander: f32,
    /// Height of the swarm with --plane xy (the ground there).
    #[arg(long, default_value_t = 0.0)]
    height: f32,
    /// With --roam: metres the ground rises for each metre to +x and +y, "X,Y",
    /// from --height at --center.
    #[arg(long, default_value = "0,0", allow_hyphen_values = true)]
    slope: String,
    /// Spread the bots over the map: MINX,MINY,MAXX,MAXY (with --plane xy).
    /// The first --crowd bots still stand on the grid at --center.
    #[arg(long, allow_hyphen_values = true)]
    area: Option<String>,
    /// With --area: how many bots stand on the grid at --center (the crowd a
    /// game client looks at); the rest spread over the area. Default 0.
    #[arg(long, default_value_t = 0)]
    crowd: usize,
    /// Game model key(s), hex, comma-separated: every bot sends one with its
    /// inputs (bot i sends model i mod n), so a game client draws its body.
    #[arg(long)]
    model: Option<String>,
    /// Local addresses for the bots' sockets, comma-separated, or a range of
    /// the last octet such as 127.0.0.1-8. One address has about 28,000
    /// ephemeral ports on Linux; bot i binds address i mod n.
    #[arg(long)]
    bind_ips: Option<String>,
    /// One bot with a car at X,Y, for a test with one real game (`taxi.rs`): it
    /// takes a passenger for a round, then gets out for good.
    #[arg(long, value_name = "X,Y", allow_hyphen_values = true)]
    taxi: Option<String>,
    /// With --taxi: what it does, one after the other, such as
    /// wait,drive:70,hold:4,out:20,in:3,drive:20,leave (`taxi.rs`)
    #[arg(long)]
    taxi_plan: Option<String>,
    /// With --taxi: a file with the way that it drives, `x,y,z` every tenth of
    /// a second, whose end leads to its beginning
    #[arg(long, value_name = "FILE")]
    taxi_route: Option<PathBuf>,
    /// With --taxi: so many times as fast
    #[arg(long, default_value_t = 1.0)]
    taxi_speed: f32,
    /// One bot near X,Y with a car beside the player's own, for a test with one
    /// real game (`partner.rs`): it drives, is run into, and leaves its car.
    #[arg(long, value_name = "X,Y", allow_hyphen_values = true)]
    partner: Option<String>,
    /// What the partner is called.
    #[arg(long, default_value = "Partner")]
    partner_name: String,
    /// With --taxi: the car stays, and wears what the player's car of the same
    /// --car-model wears.
    #[arg(long)]
    mirror: bool,

    /// With --taxi --mirror: the front doors of the bot's car stand open for so
    /// many seconds, then they are shut for as long, and so on (0: always shut)
    #[arg(long, default_value_t = 0)]
    open_doors: u64,
    /// Armed bots at X,Y, one for every body in --model, for a test with one
    /// real game (`fighter.rs`): the first hits the nearest player every three
    /// seconds, and every answer and every hit taken is printed.
    #[arg(long, value_name = "X,Y", allow_hyphen_values = true)]
    fighter: Option<String>,
    /// One bot that runs people and cars of the city as a real game did, out of
    /// a recording of the adapter's lab, for a test of their copies with one
    /// real game (`owner.rs`).
    #[arg(long, value_name = "FILE")]
    npc_owner: Option<PathBuf>,
    /// Six bots at X,Y that use the map kit, for a test with one real game
    /// (`mapper.rs`): every kind of marker on the map, a car whose driver sets
    /// a destination for its passenger, and a passenger for a real driver.
    #[arg(long, value_name = "X,Y", allow_hyphen_values = true)]
    mapper: Option<String>,
    /// With --mapper: metres between the markers.
    #[arg(long, default_value_t = 60.0)]
    mapper_spacing: f32,
    /// With --mapper: the end of the bots' names, so that two sets of them can
    /// play the real players for each other.
    #[arg(long, default_value = "")]
    mapper_tag: String,
    /// Stress movement (`roam.rs`): bots run between waypoints over the whole
    /// --area (the --crowd bots around --center) instead of circling their
    /// spot, so they keep crossing zone borders. Needs --protocol game.
    #[arg(long)]
    roam: bool,
    /// With --roam: this share of the bots (0..1) claims a car and drives.
    #[arg(long, default_value_t = 0.0)]
    drivers: f32,
    /// With --roam: this share of the bots (0..1) carries a pistol and walks
    /// with it pointed at --center on half of its ways.
    #[arg(long, default_value_t = 0.0)]
    aimers: f32,
    /// With --roam: model key (hex) of the bots' cars. Default: the Ganado.
    #[arg(long, default_value = "65A46D35B8A9CFAD")]
    car_model: String,
    /// With --roam: the --crowd bots dip back and forth across a zone
    /// border at X,Y (a point on the border, such as the corner where four
    /// zones meet): each bot alternates between its home spot and a dip
    /// target 5..--dip-radius metres across the nearest border line (x = X or
    /// y = Y), so the crowd keeps crossing between zones.
    #[arg(long, allow_hyphen_values = true)]
    dip: Option<String>,
    /// With --dip: farthest a bot dips across the border, in metres (min 10).
    #[arg(long, default_value_t = 80.0)]
    dip_radius: f32,
    /// With --roam: how far from --center the --crowd bots walk, in metres.
    #[arg(long, default_value_t = roam::CROWD_RADIUS_M)]
    crowd_radius: f32,
    /// With --roam: nobody of the --crowd takes a car, whatever --drivers says.
    #[arg(long)]
    crowd_on_foot: bool,
    /// With --roam: write every state that a bot sends into this file
    /// (`RoamConfig::note`).
    #[arg(long, value_name = "FILE")]
    trace: Option<PathBuf>,
}

/// "127.0.0.1-8" or "127.0.0.1,127.0.0.2".
fn parse_bind_ips(text: &str) -> Result<Vec<IpAddr>> {
    let mut out = Vec::new();
    for part in text.split(',').map(str::trim).filter(|part| !part.is_empty()) {
        if let Some((first, last)) = part.rsplit_once('-') {
            let first: std::net::Ipv4Addr = first
                .parse()
                .with_context(|| format!("bad --bind-ips range {part}"))?;
            let last: u8 = last
                .parse()
                .with_context(|| format!("bad --bind-ips range {part}"))?;
            let octets = first.octets();
            if last < octets[3] {
                bail!("--bind-ips range {part} runs backwards");
            }
            for end in octets[3]..=last {
                out.push(IpAddr::from([octets[0], octets[1], octets[2], end]));
            }
        } else {
            out.push(part.parse().with_context(|| format!("bad --bind-ips address {part}"))?);
        }
    }
    if out.is_empty() {
        bail!("--bind-ips lists no address");
    }
    Ok(out)
}

/// A repeatable point in the area for bot `index` (splitmix64).
fn area_point(index: usize, area: [f32; 4]) -> [f32; 2] {
    let mix = |mut z: u64| {
        z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };
    let a = mix(index as u64 * 2 + 1);
    let b = mix(index as u64 * 2 + 2);
    let unit = |v: u64| (v >> 11) as f64 / (1u64 << 53) as f64;
    [
        area[0] + (area[2] - area[0]) * unit(a) as f32,
        area[1] + (area[3] - area[1]) * unit(b) as f32,
    ]
}

/// How one bot moves. `at` gives (x, z, yaw) at time `t` seconds.
#[derive(Clone, Copy, Debug)]
enum Motion {
    Classic {
        center: [f32; 2],
        radius: f32,
        phase: f32,
    },
    Wander {
        cx: f32,
        cz: f32,
        radius: f32,
        phase: f32,
    },
    Circle {
        radius: f32,
        speed: f32,
        phase: f32,
    },
    Spread {
        cx: f32,
        cz: f32,
        phase: f32,
    },
}

impl Motion {
    fn at(&self, t: f32) -> (f32, f32, f32) {
        match *self {
            Motion::Classic {
                center,
                radius,
                phase,
            } => {
                let angle = phase + t * 0.15;
                (
                    center[0] + angle.cos() * radius,
                    center[1] + angle.sin() * radius,
                    angle,
                )
            }
            Motion::Wander {
                cx,
                cz,
                radius,
                phase,
            } => {
                // A walker (about 1.4 m/s) tracing a Lissajous path in the disc.
                let r = radius.max(5.0) * 0.85;
                let w = 1.4 / r;
                let a = phase + t * w;
                let b = phase * 1.7 + t * w * 0.73;
                (cx + r * a.sin(), cz + r * b.sin(), a)
            }
            Motion::Circle {
                radius,
                speed,
                phase,
            } => {
                let angle = phase + t * speed / radius.max(1.0);
                (
                    radius * angle.cos(),
                    radius * angle.sin(),
                    angle + std::f32::consts::FRAC_PI_2,
                )
            }
            Motion::Spread { cx, cz, phase } => {
                let angle = phase + t * 0.12;
                (cx + angle.cos() * 8.0, cz + angle.sin() * 8.0, angle)
            }
        }
    }
}

fn parse_list(text: &str, parts: usize, what: &str) -> Result<Vec<f32>> {
    let values: Vec<f32> = text
        .split(',')
        .map(|part| part.trim().parse::<f32>())
        .collect::<std::result::Result<_, _>>()
        .with_context(|| format!("bad {what} '{text}'"))?;
    if values.len() != parts {
        bail!("{what} needs {parts} comma-separated numbers, got '{text}'");
    }
    Ok(values)
}

fn parse_center(text: &str) -> Result<(f32, f32)> {
    let v = parse_list(text, 2, "--center")?;
    Ok((v[0], v[1]))
}

/// Every bot's motion, by global index: hotspots first, then movers, then
/// the rest (classic grid or even spread).
fn plan_motions(cli: &Cli) -> Result<Vec<Motion>> {
    let mut motions = Vec::with_capacity(cli.clients);
    let mut rng = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        (rng % 1_000_000) as f32 / 1_000_000.0
    };
    for spot in &cli.hotspots {
        let v = parse_list(spot, 4, "--hotspot")?;
        for _ in 0..(v[0] as usize) {
            if motions.len() >= cli.clients {
                break;
            }
            // Uniform in the disc, then wander around that point.
            let angle = next() * std::f32::consts::TAU;
            let dist = next().sqrt() * v[3] * 0.6;
            motions.push(Motion::Wander {
                cx: v[1] + angle.cos() * dist,
                cz: v[2] + angle.sin() * dist,
                radius: v[3] * 0.4,
                phase: next() * std::f32::consts::TAU,
            });
        }
    }
    if let Some(movers) = &cli.movers {
        let v = parse_list(movers, 2, "--movers")?;
        for _ in 0..(v[0] as usize) {
            if motions.len() >= cli.clients {
                break;
            }
            motions.push(Motion::Circle {
                radius: 250.0 + next() * 550.0,
                speed: v[1] * (0.7 + next() * 0.6),
                phase: next() * std::f32::consts::TAU,
            });
        }
    }
    let rest = cli.clients.saturating_sub(motions.len());
    let side = (rest as f32).sqrt().ceil().max(1.0) as usize;
    for i in 0..rest {
        let global = motions.len();
        motions.push(match cli.spread {
            Some(half) => {
                let (col, row) = ((i % side) as f32, (i / side) as f32);
                let step = 2.0 * half / side as f32;
                Motion::Spread {
                    cx: -half + (col + 0.5) * step,
                    cz: -half + (row + 0.5) * step,
                    phase: next() * std::f32::consts::TAU,
                }
            }
            None => {
                let col = (global % 100) as f32;
                let row = (global / 100) as f32;
                let center = if cli.plane == "xy" {
                    // Centred on --center: 100 per row, as many rows as needed.
                    let (cx, cy) = parse_center(&cli.center)?;
                    let rows = cli.clients.div_ceil(100) as f32;
                    [
                        cx + (col - 49.5) * cli.spacing,
                        cy + (row - (rows - 1.0) / 2.0) * cli.spacing,
                    ]
                } else {
                    [(col - 50.0) * cli.spacing, (row - 40.0) * cli.spacing]
                };
                Motion::Classic {
                    center,
                    radius: cli.wander,
                    phase: global as f32 * 0.37,
                }
            }
        });
    }
    Ok(motions)
}

/// Shard directory for multi-shard runs: who owns which point.
struct Directory {
    grid: pnet_core::cells::OwnerGrid,
    shards: std::collections::HashMap<u32, SocketAddr>,
    fallback: SocketAddr,
}

impl Directory {
    fn fetch(addr: &str, region: &str) -> Result<Directory> {
        let registry: SocketAddr = addr
            .parse()
            .with_context(|| format!("bad --directory {addr}"))?;
        let (status, body) =
            pnet_core::shard::http(registry, "GET", &format!("/v1/cells?region={region}"), "")
                .with_context(|| format!("rendezvous {registry}"))?;
        if status != 200 {
            bail!("rendezvous answered {status}: {body}");
        }
        #[derive(serde::Deserialize)]
        struct Reply {
            map: pnet_core::cells::CellMap,
            shards: Vec<pnet_core::shard::PeerInfo>,
        }
        let reply: Reply = serde_json::from_str(&body).context("rendezvous cells reply")?;
        let mut shards = std::collections::HashMap::new();
        for shard in &reply.shards {
            if let Ok(game) = shard.game.parse::<SocketAddr>() {
                shards.insert(shard.id, game);
            }
        }
        let fallback = *shards
            .values()
            .next()
            .context("the rendezvous lists no shard")?;
        Ok(Directory {
            grid: reply.map.grid(),
            shards,
            fallback,
        })
    }

    fn server_for(&self, x: f32, z: f32) -> SocketAddr {
        self.shards
            .get(&self.grid.owner_at(x, z))
            .copied()
            .unwrap_or(self.fallback)
    }
}

#[derive(Default)]
struct Live {
    connected: AtomicU64,
    welcomed: AtomicU64,
    synced: AtomicU64,
    peers: AtomicU64,
    snapshots: AtomicU64,
    inputs: AtomicU64,
    /// Clients whose scene is complete (synced, and crowd claims answered).
    ready: AtomicU64,
    /// --roam: bots in a car, on foot and moving, metres travelled, claims
    /// the server refused.
    driving: AtomicU64,
    walking: AtomicU64,
    travelled_m: AtomicU64,
    claims_refused: AtomicU64,
    /// PHASE_*: the main thread moves every worker through the run together.
    phase: AtomicU8,
    transfers: AtomicU64,
}

const PHASE_RAMP: u8 = 0;
const PHASE_MEASURE: u8 = 1;
const PHASE_DONE: u8 = 2;

/// Client counters at the start of the measured window.
#[derive(Clone, Copy, Default)]
struct Mark {
    snapshots: u64,
    bytes_in: u64,
    bytes_out: u64,
    state_bytes: u64,
    npc_batch_bytes: u64,
    nacks: u64,
    keyframes: u64,
    deltas: u64,
    stale: u64,
    missing_key: u64,
    malformed: u64,
}

impl Mark {
    fn of(client: &Client) -> Self {
        let decoder = client
            .state_decoder()
            .map(|decoder| decoder.stats)
            .unwrap_or_default();
        Self {
            snapshots: client.snapshots + client.snapshots8,
            bytes_in: client.bytes_in,
            bytes_out: client.bytes_out,
            state_bytes: client.state_bytes,
            npc_batch_bytes: client.npc_batch_bytes,
            nacks: client.snapshot_nacks,
            keyframes: decoder.keyframes,
            deltas: decoder.deltas,
            stale: decoder.stale,
            missing_key: decoder.missing_key,
            malformed: decoder.malformed + client.cells().map_or(0, |cells| cells.stats.malformed),
        }
    }

    fn fold(self, other: Self, op: impl Fn(u64, u64) -> u64) -> Self {
        Self {
            snapshots: op(self.snapshots, other.snapshots),
            bytes_in: op(self.bytes_in, other.bytes_in),
            bytes_out: op(self.bytes_out, other.bytes_out),
            state_bytes: op(self.state_bytes, other.state_bytes),
            npc_batch_bytes: op(self.npc_batch_bytes, other.npc_batch_bytes),
            nacks: op(self.nacks, other.nacks),
            keyframes: op(self.keyframes, other.keyframes),
            deltas: op(self.deltas, other.deltas),
            stale: op(self.stale, other.stale),
            missing_key: op(self.missing_key, other.missing_key),
            malformed: op(self.malformed, other.malformed),
        }
    }
}

/// A transfer in progress: the new session, then the claim.
struct NextHop {
    client: Client,
    transfer: pnet_core::shard::Transfer,
    claimed: bool,
    since_ms: u64,
}

struct Bot {
    client: Client,
    next: Option<NextHop>,
    v9: bool,
    crowd: Option<CrowdBot>,
    roam: Option<RoamBot>,
    mark: Mark,
    /// Received in the window on shards this bot has left.
    carried: Mark,
    /// Last state this bot received, and the longest wait between two.
    last_state_ms: u64,
    last_count: u64,
    longest_gap_ms: u64,
    seq: u32,
    motion: Motion,
    transfers: u32,
    transfer_failures: u32,
    /// Snapshots and inputs of the sessions this bot left behind.
    snapshots_before: u64,
    inputs_before: u64,
    next_send_ms: u64,
    ever_synced: bool,
    ever_peer: bool,
    handshake_started: Instant,
    handshake_ms: Option<u32>,
    global: usize,
    /// When it last heard from the server, or connected.
    alive_ms: u64,
    /// The connection is gone; it joins again at this time.
    rejoin_ms: Option<u64>,
    rejoins: u64,
    lost: Vec<String>,
}

impl Bot {
    /// A lost connection is made again, as the game does it. True when the
    /// socket is a new one.
    fn keep_connected(&mut self, cfg: &Config, now: u64) -> bool {
        if self.crowd.is_some() || cfg.protocol != Protocol::Game {
            return false;
        }
        if self.rejoin_ms.is_none() {
            let patience = if self.client.welcomed { SILENT_MS } else { JOINING_MS };
            let silent = now.saturating_sub(self.alive_ms) > patience;
            if !silent && !self.client.failed {
                return false;
            }
            self.rejoins += 1;
            self.lost.push(match &self.client.fail_reason {
                Some(reason) => reason.clone(),
                None if self.client.welcomed => "nothing from the server for 12 s".into(),
                None => "no answer to the join for 30 s".into(),
            });
            self.client.close();
            self.rejoin_ms = Some(now + REJOIN_AFTER_MS * self.rejoins.min(16));
        }
        if self.rejoin_ms.is_some_and(|at| now < at) {
            return false;
        }
        match open_client(cfg, self.global) {
            Ok(mut fresh) => {
                fresh.carry_on(&self.client);
                self.client = fresh;
                self.rejoin_ms = None;
                self.alive_ms = now;
                if let Some(roam) = self.roam.as_mut() {
                    roam.start_again();
                }
                true
            }
            Err(_) => {
                self.rejoin_ms = Some(now + REJOIN_AFTER_MS);
                false
            }
        }
    }

    fn ready(&self) -> bool {
        self.ever_synced && self.crowd.as_ref().map_or(true, CrowdBot::ready)
    }

    fn log_if_not_ready(&self) {
        if self.ready() {
            return;
        }
        let client = &self.client;
        eprintln!(
            "not ready: {} connected={} welcomed={} failed={:?} player={} synced={} snapshots={} \
             inputs={} reliable_in={} rtt={}ms sent={:?} echo={:?} {}",
            client.label(),
            client.connected,
            client.welcomed,
            client.fail_reason,
            client.player_id,
            self.ever_synced,
            client.snapshots + client.snapshots8,
            client.inputs_sent,
            client.reliable_in,
            client.rtt_ms,
            client.last_sent_input,
            client.self_pos,
            self.crowd
                .as_ref()
                .map(CrowdBot::waiting_for)
                .unwrap_or_default(),
        );
    }
}

#[derive(Serialize, Default)]
struct LoadReport {
    protocol: String,
    version: String,
    clients_requested: usize,
    clients_created: usize,
    connected: u64,
    welcomed: u64,
    synced: u64,
    saw_peers: u64,
    total_snapshots: u64,
    total_inputs: u64,
    /// Bots that read a Welcome. The time runs from the init send to that
    /// Welcome, so the wait for the next load-loop tick is included.
    handshake_clients: u64,
    handshake_avg_ms: f64,
    handshake_p50_ms: u32,
    handshake_p95_ms: u32,
    handshake_max_ms: u32,
    rtt_avg_ms: f64,
    rtt_p50_ms: u32,
    rtt_p95_ms: u32,
    snapshot_hz: f64,
    /// 5th percentile of per-client snapshot rate across all created bots.
    snapshot_hz_p05: f64,
    /// Median per-client snapshot rate across all created bots.
    snapshot_hz_p50: f64,
    /// Created clients below the --min-hz soak gate.
    sessions_below_min_hz: u64,
    min_hz: f64,
    min_sync_pct: f64,
    /// Resident set size of the load process. Linux only; 0 elsewhere.
    rss_kb: u64,
    /// True when every soak gate passed.
    passed: bool,
    /// --roam: the stress movement (see `roam.rs`).
    roam: bool,
    drivers_planned: u64,
    /// Drivers in their car when the run ended.
    driving: u64,
    claims_sent: u64,
    claims_refused: u64,
    drivers_on_foot: u64,
    claim_refusals: Vec<String>,
    travelled_km: f64,
    roam_legs: u64,
    vehicle_inputs: u64,
    errors: u64,
    /// Connections that were lost and made again, and why.
    rejoins: u64,
    lost: BTreeMap<String, u64>,
    threads: usize,
    seconds: u64,
    rate_hz: u64,
    profile: String,
    sync_radius_m: f32,
    sim_loss_pct: f64,
    sim_jitter_ms: u32,
    wan_dropped: u64,
    wan_delayed: u64,
    scene: String,
    /// The state wire the clients asked for: 9 or 10 (0 in compact mode).
    state_wire: u16,
    /// Clients on protocol 9. In a mixed run the next two show each side.
    v9_clients: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    snapshot_hz_p50_v9: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    snapshot_hz_p50_v10: Option<f64>,
    /// True when the numbers below cover only the window after the join ramp.
    steady: bool,
    ramp_ms: u64,
    window_seconds: f64,
    /// UDP payload received per delivered snapshot, everything included.
    wire_bytes_per_snapshot: f64,
    down_kbps_per_client: f64,
    up_kbps_per_client: f64,
    /// Decrypted game state per delivered snapshot (NPC batches included).
    state_bytes_per_snapshot: f64,
    npc_batch_bytes: u64,
    keyframes: u64,
    deltas: u64,
    nacks: u64,
    stale_frames: u64,
    missing_key_frames: u64,
    malformed_frames: u64,
    /// Protocol 11: from sending a position to seeing it in the server's answer
    /// (server work, both ways, and up to 20 ms until the bot looks).
    echo_ms_p50: u32,
    echo_ms_p95: u32,
    echo_ms_p99: u32,
    /// Other players each bot had in view at the end.
    in_view_avg: f64,
    in_view_p05: u32,
    in_view_max: u32,
    nameless_in_view: u64,
    /// Longest time a client went without a new state: median and worst client.
    longest_gap_ms_p50: u64,
    longest_gap_ms_max: u64,
    /// crowd40 truth check: entities shown, entities off their path, entities
    /// missing, and the age of shown player positions on arrival.
    checked_entities: u64,
    wrong_entities: u64,
    missing_entities: u64,
    shown_age_ms_p50: u32,
    shown_age_ms_p95: u32,
    /// Prioritized snapshots: what the players would see.
    priority: bool,
    view: Option<ViewSummary>,
    /// Multi-shard: border transfers the bots completed and their time from
    /// the server's Transfer to the new shard's claim answer.
    transfers: u64,
    transfer_failures: u64,
    transfer_ms_p50: u64,
    transfer_ms_p95: u64,
    transfer_ms_max: u64,
    bots_per_shard: std::collections::BTreeMap<String, u64>,
}

#[derive(Serialize, Default)]
struct ViewSummary {
    frames: u64,
    keyframes: u64,
    base_missing: u64,
    members_avg: f64,
    correction_cm_p50: u64,
    correction_cm_p95: u64,
    correction_cm_p99: u64,
    correction_cm_max: u64,
    snaps: u64,
    handoff_renames: u64,
    handoff_correction_cm_p95: u64,
    handoff_correction_cm_max: u64,
    handoff_snaps: u64,
    state_age_ms_p50: u64,
    state_age_ms_p95: u64,
    state_age_ms_p99: u64,
    state_age_ms_max: u64,
}

impl ViewSummary {
    fn from(stats: &ViewStats) -> Self {
        Self {
            frames: stats.frames,
            keyframes: stats.keyframes,
            base_missing: stats.base_missing,
            members_avg: stats.members_sum as f64 / stats.frames.max(1) as f64,
            correction_cm_p50: stats.correction_cm.quantile(0.5),
            correction_cm_p95: stats.correction_cm.quantile(0.95),
            correction_cm_p99: stats.correction_cm.quantile(0.99),
            correction_cm_max: stats.correction_cm.max,
            snaps: stats.snaps,
            handoff_renames: stats.renames,
            handoff_correction_cm_p95: stats.handoff_correction_cm.quantile(0.95),
            handoff_correction_cm_max: stats.handoff_correction_cm.max,
            handoff_snaps: stats.handoff_snaps,
            state_age_ms_p50: stats.state_age_ms.quantile(0.5),
            state_age_ms_p95: stats.state_age_ms.quantile(0.95),
            state_age_ms_p99: stats.state_age_ms.quantile(0.99),
            state_age_ms_max: stats.state_age_ms.max,
        }
    }
}

/// Packet loss and jitter presets. A soak run must name the profile it used,
/// so two reports with the same numbers are comparable.
fn profile_preset(name: &str) -> Result<(f64, u32)> {
    match name.to_ascii_lowercase().as_str() {
        "cable" => Ok((0.0, 0)),
        "wan" => Ok((2.0, 20)),
        "lossy" => Ok((5.0, 30)),
        "mobile" => Ok((5.0, 50)),
        other => bail!("unknown --profile '{other}' (cable|wan|lossy|mobile)"),
    }
}

fn rss_kb() -> u64 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
            for line in status.lines() {
                if let Some(value) = line.strip_prefix("VmRSS:") {
                    return value
                        .split_whitespace()
                        .next()
                        .and_then(|value| value.parse().ok())
                        .unwrap_or(0);
                }
            }
        }
        0
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

/// `--model`: hex keys, comma-separated.
fn parse_models(text: Option<&str>) -> Result<Vec<u64>> {
    text.unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| {
            u64::from_str_radix(part.trim_start_matches("0x").trim_start_matches("0X"), 16)
                .with_context(|| format!("bad --model {part}"))
        })
        .collect()
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    if let Some(file) = &cli.npc_owner {
        let server = cli.server.split(',').next().unwrap_or("").trim().parse().context("bad --server")?;
        return owner::run(server, &cli.public_key, file, cli.seconds);
    }
    if let Some(text) = cli.taxi.as_ref().or(cli.fighter.as_ref()).or(cli.mapper.as_ref()).or(cli.partner.as_ref()) {
        let at: Vec<f32> = text
            .split(',')
            .map(|part| part.trim().parse::<f32>())
            .collect::<std::result::Result<_, _>>()
            .with_context(|| format!("bad place {text}"))?;
        let [x, y] = at[..] else {
            bail!("--taxi, --partner, --fighter and --mapper need X,Y");
        };
        let model = u64::from_str_radix(cli.car_model.trim_start_matches("0x"), 16).context("bad --car-model")?;
        let server = cli.server.split(',').next().unwrap_or("").trim().parse().context("bad --server")?;
        if cli.mapper.is_some() {
            return mapper::run(server, &cli.public_key, [x, y], cli.height, model, cli.mapper_spacing, &cli.mapper_tag, cli.seconds);
        }
        if cli.partner.is_some() {
            return partner::run(server, &cli.public_key, &cli.partner_name, [x, y], cli.height, cli.seconds);
        }
        if cli.taxi.is_none() {
            return fighter::run(server, &cli.public_key, [x, y], cli.height, &parse_models(cli.model.as_deref())?, cli.seconds);
        }
        return taxi::run(
            server,
            &cli.public_key,
            [x, y],
            cli.height,
            model,
            cli.mirror,
            cli.open_doors,
            cli.taxi_plan.as_deref(),
            cli.taxi_route.as_deref(),
            cli.taxi_speed,
            cli.seconds,
        );
    }
    let protocol = Protocol::parse(&cli.protocol)?;
    let (preset_loss, preset_jitter) = profile_preset(&cli.profile)?;
    let loss_pct = cli.loss_pct.unwrap_or(preset_loss);
    let jitter_ms = cli.jitter_ms.unwrap_or(preset_jitter);
    if !(0.0..=100.0).contains(&loss_pct) {
        bail!("--loss-pct must be 0..=100, got {loss_pct}");
    }
    if cli.min_sync_pct > 100.0 {
        bail!("--min-sync-pct must be 0..=100, got {}", cli.min_sync_pct);
    }
    let crowd = match cli.scene.as_str() {
        "grid" => false,
        "crowd40" => true,
        other => bail!("unknown --scene '{other}' (grid|crowd40)"),
    };
    if crowd && (protocol != Protocol::Game || cli.clients != crowd::CLIENTS) {
        bail!("--scene crowd40 is fixed: use --protocol game --clients 40");
    }
    if cli.v9_clients > 0 && protocol != Protocol::Game {
        bail!("--v9-clients needs --protocol game");
    }
    let v9_clients = cli.v9_clients.min(cli.clients);
    let plane_xy = match cli.plane.as_str() {
        "xz" => false,
        "xy" => true,
        other => bail!("unknown --plane '{other}' (xz|xy)"),
    };
    let center = {
        let parts: Vec<f32> = cli
            .center
            .split(',')
            .map(|part| part.trim().parse::<f32>())
            .collect::<std::result::Result<_, _>>()
            .with_context(|| format!("bad --center {}", cli.center))?;
        if parts.len() != 2 || !parts.iter().all(|v| v.is_finite()) {
            bail!("--center needs X,Y, got {}", cli.center);
        }
        [parts[0], parts[1]]
    };
    if !plane_xy && (center != [0.0, 0.0] || cli.height != 0.0) {
        bail!("--center and --height need --plane xy");
    }
    let spacing = cli.spacing;
    if !(spacing.is_finite() && spacing > 0.0) || !(cli.wander.is_finite() && cli.wander >= 0.0) {
        bail!("--spacing must be > 0 and --wander >= 0");
    }
    if cli.roam && (protocol != Protocol::Game || crowd) {
        bail!("--roam needs --protocol game and --scene grid");
    }
    if !(0.0..=1.0).contains(&cli.drivers) || (cli.drivers > 0.0 && !cli.roam) {
        bail!("--drivers is a share 0..1 and needs --roam");
    }
    if !(0.0..=1.0).contains(&cli.aimers) || (cli.aimers > 0.0 && !cli.roam) {
        bail!("--aimers is a share 0..1 and needs --roam");
    }
    if cli.roam && !plane_xy {
        bail!("--roam needs --plane xy");
    }
    let slope = match cli.slope.split(',').map(|v| v.trim().parse::<f32>()).collect::<Result<Vec<_>, _>>() {
        Ok(v) if v.len() == 2 && v.iter().all(|v| v.is_finite() && v.abs() <= 1.0) => [v[0], v[1]],
        _ => bail!("--slope needs X,Y with rises of at most 1, got {}", cli.slope),
    };
    let dip = match &cli.dip {
        None => None,
        Some(text) => {
            let parts: Vec<f32> = text
                .split(',')
                .map(|part| part.trim().parse::<f32>())
                .collect::<std::result::Result<_, _>>()
                .with_context(|| format!("bad --dip {text}"))?;
            if parts.len() != 2 || !parts.iter().all(|v| v.is_finite()) {
                bail!("--dip needs X,Y, got {text}");
            }
            Some([parts[0], parts[1]])
        }
    };
    let trace = match &cli.trace {
        Some(path) => Some(Mutex::new(std::io::LineWriter::new(
            std::fs::File::create(path).with_context(|| format!("create {}", path.display()))?,
        ))),
        None => None,
    };
    if dip.is_some() && !cli.roam {
        bail!("--dip needs --roam");
    }
    if !(cli.dip_radius.is_finite() && cli.dip_radius >= 10.0) {
        bail!("--dip-radius must be >= 10, got {}", cli.dip_radius);
    }
    let car_model = u64::from_str_radix(
        cli.car_model.trim_start_matches("0x").trim_start_matches("0X"),
        16,
    )
    .with_context(|| format!("bad --car-model {}", cli.car_model))?;
    let pk = pnet_core::crypto::load_public(&cli.public_key)?;
    let servers: Vec<SocketAddr> = cli
        .server
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| part.parse().with_context(|| format!("bad --server {part}")))
        .collect::<Result<_>>()?;
    if servers.is_empty() {
        bail!("--server lists no address");
    }
    let area = match &cli.area {
        None => None,
        Some(text) => {
            let parts: Vec<f32> = text
                .split(',')
                .map(|part| part.trim().parse::<f32>())
                .collect::<std::result::Result<_, _>>()
                .with_context(|| format!("bad --area {text}"))?;
            if parts.len() != 4
                || !parts.iter().all(|v| v.is_finite())
                || parts[2] <= parts[0]
                || parts[3] <= parts[1]
            {
                bail!("--area needs MINX,MINY,MAXX,MAXY, got {text}");
            }
            if !plane_xy {
                bail!("--area needs --plane xy");
            }
            Some([parts[0], parts[1], parts[2], parts[3]])
        }
    };
    let crowd_bots = if area.is_some() {
        cli.crowd.min(cli.clients)
    } else {
        cli.clients
    };
    let models = parse_models(cli.model.as_deref())?;
    let bind_ips = match &cli.bind_ips {
        None => Vec::new(),
        Some(text) => parse_bind_ips(text)?,
    };
    let motions = Arc::new(plan_motions(&cli)?);
    let directory = match &cli.directory {
        Some(addr) => Some(Arc::new(Directory::fetch(addr, &cli.region)?)),
        None => None,
    };
    let threads = cli.threads.clamp(1, 64).min(cli.clients.max(1));
    let base = cli.clients / threads;
    let rem = cli.clients % threads;
    let barrier = Arc::new(Barrier::new(threads + 1));
    let live = Arc::new(Live::default());
    let mut workers = Vec::new();
    let config = Arc::new(Config {
        pk,
        servers: servers.clone(),
        area,
        crowd_bots,
        models: models.clone(),
        bind_ips: bind_ips.clone(),
        protocol,
        crowd,
        steady: cli.steady,
        clients: cli.clients,
        index_offset: cli.index_offset,
        v9_clients,
        wire: cli.wire,
        decode_every: cli.decode_every.max(1),
        rate: cli.rate,
        far_rate: cli.far_rate.unwrap_or(cli.rate),
        join_rate: cli.join_rate,
        threads,
        base,
        rem,
        sync_radius: cli.sync_radius,
        loss_pct,
        jitter_ms,
        join_token: cli.join_token.clone(),
        quiet: cli.quiet,
        priority: cli.priority,
        motions,
        directory,
        plane_xy,
        center,
        spacing,
        wander: cli.wander,
        height: cli.height,
        roam: cli.roam.then(|| RoamConfig {
            area,
            center,
            height: cli.height,
            slope,
            car_model,
            drivers: cli.drivers,
            aimers: cli.aimers,
            dip,
            dip_radius: cli.dip_radius,
            crowd_radius: cli.crowd_radius.clamp(5.0, 2_000.0),
            crowd_on_foot: cli.crowd_on_foot,
            least_ms: 750 / cli.rate.max(1) as u64,
            trace,
        }),
    });

    for index in 0..threads {
        let cfg = config.clone();
        let barrier = barrier.clone();
        let live = live.clone();
        workers.push(
            thread::Builder::new()
                .name(format!("pnet-load-{index}"))
                .spawn(move || run_thread(cfg, barrier, live, index))?,
        );
    }

    barrier.wait();
    let started = Instant::now();
    if !cli.quiet {
        println!(
            "{}",
            serde_json::json!({
                "event": "start",
                "clients": cli.clients,
                "index_offset": cli.index_offset,
                "threads": threads,
                "protocol": cli.protocol,
                "server": cli.server,
                "seconds": cli.seconds,
                "profile": cli.profile,
                "loss_pct": loss_pct,
                "jitter_ms": jitter_ms,
                "priority": cli.priority,
                "directory": cli.directory,
                "hotspots": cli.hotspots,
                "movers": cli.movers,
                "plane": cli.plane,
                "center": center,
                "spacing": spacing,
                "wander": cli.wander,
                "height": cli.height,
                "servers": servers.len(),
                "area": area,
                "crowd": crowd_bots,
                "models": models.iter().map(|m| format!("{m:016x}")).collect::<Vec<_>>(),
                "bind_ips": bind_ips.len(),
                "roam": cli.roam,
                "drivers": cli.drivers,
                "car_model": format!("{car_model:016x}"),
                "dip": dip,
                "dip_radius": cli.dip_radius,
            })
        );
    }
    // Without --steady the window is the whole run, join ramp included.
    let mut window = started;
    let mut synced_in_time = true;
    if cli.steady {
        while live.ready.load(Ordering::Relaxed) < cli.clients as u64 {
            if started.elapsed() >= Duration::from_secs(cli.ramp_seconds) {
                eprintln!(
                    "ramp: only {} of {} clients ready after {} s; measuring anyway",
                    live.ready.load(Ordering::Relaxed),
                    cli.clients,
                    cli.ramp_seconds
                );
                synced_in_time = false;
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        window = Instant::now();
    }
    let ramp_ms = started.elapsed().as_millis() as u64;
    live.phase.store(PHASE_MEASURE, Ordering::SeqCst);
    while window.elapsed() < Duration::from_secs(cli.seconds) {
        let left = Duration::from_secs(cli.seconds).saturating_sub(window.elapsed());
        thread::sleep(left.min(Duration::from_millis(1000)));
        if !cli.quiet {
            println!(
                "{}",
                serde_json::json!({
                    "event": "live",
                    "t_ms": started.elapsed().as_millis() as u64,
                    "welcomed": live.welcomed.load(Ordering::Relaxed),
                    "connected": live.connected.load(Ordering::Relaxed),
                    "synced": live.synced.load(Ordering::Relaxed),
                    "peers": live.peers.load(Ordering::Relaxed),
                    "snapshots": live.snapshots.load(Ordering::Relaxed),
                    "inputs": live.inputs.load(Ordering::Relaxed),
                    "transfers": live.transfers.load(Ordering::Relaxed),
                    "driving": live.driving.load(Ordering::Relaxed),
                    "running": live.walking.load(Ordering::Relaxed),
                    "travelled_km": live.travelled_m.load(Ordering::Relaxed) / 1000,
                    "claims_refused": live.claims_refused.load(Ordering::Relaxed),
                })
            );
        }
    }

    live.phase.store(PHASE_DONE, Ordering::SeqCst);
    let window_seconds = window.elapsed().as_secs_f64().max(0.001);

    let mut report = LoadReport {
        scene: cli.scene.clone(),
        state_wire: match protocol {
            Protocol::Compact => 0,
            Protocol::Game if v9_clients == cli.clients => {
                pnet_core::game_protocol::PROTOCOL_VERSION
            }
            Protocol::Game => cli.wire,
        },
        v9_clients,
        steady: cli.steady && synced_in_time,
        ramp_ms,
        window_seconds,
        protocol: cli.protocol.clone(),
        version: pnet_core::VERSION.into(),
        clients_requested: cli.clients,
        threads,
        seconds: cli.seconds,
        rate_hz: cli.rate,
        sync_radius_m: cli.sync_radius,
        profile: cli.profile.clone(),
        sim_loss_pct: loss_pct,
        sim_jitter_ms: jitter_ms,
        min_hz: cli.min_hz,
        min_sync_pct: cli.min_sync_pct,
        ..Default::default()
    };
    let mut rtts = Vec::new();
    let mut handshakes = Vec::new();
    let mut v9_snapshots = Vec::new();
    let mut echo_ms = vec![0u64; 101];
    let mut in_view: Vec<u32> = Vec::new();
    let mut v10_snapshots = Vec::new();
    let mut total = Mark::default();
    let mut gaps = Vec::new();
    let mut ages = Vec::new();
    let mut view = ViewStats::default();
    let mut transfer_ms = Hist::default();
    for worker in workers {
        let result = worker.join().expect("load thread panicked");
        report.clients_created += result.created;
        report.connected += result.connected;
        report.welcomed += result.welcomed;
        report.synced += result.synced;
        report.saw_peers += result.saw_peers;
        report.total_snapshots += result.snapshots;
        report.total_inputs += result.inputs;
        report.errors += result.errors;
        report.rejoins += result.rejoins;
        for (reason, count) in &result.lost {
            *report.lost.entry(reason.clone()).or_default() += count;
        }
        report.wan_dropped += result.wan_dropped;
        report.wan_delayed += result.wan_delayed;
        rtts.extend(result.rtts);
        handshakes.extend(result.handshakes);
        view.merge(&result.view);
        transfer_ms.merge(&result.transfer_ms);
        report.transfers += result.transfers;
        report.transfer_failures += result.transfer_failures;
        for (shard, count) in result.bots_per_shard {
            *report.bots_per_shard.entry(shard).or_default() += count;
        }
        for (sum, one) in echo_ms.iter_mut().zip(&result.echo_ms) {
            *sum += one;
        }
        in_view.extend(result.in_view);
        report.nameless_in_view += result.nameless;
        v9_snapshots.extend(result.v9_snapshots);
        v10_snapshots.extend(result.v10_snapshots);
        total = total.fold(result.window, |a, b| a + b);
        gaps.extend(result.longest_gaps_ms);
        ages.extend(result.checked.ages_ms);
        report.checked_entities += result.checked.entities;
        report.wrong_entities += result.checked.wrong;
        report.missing_entities += result.checked.missing;
        report.drivers_planned += result.drivers;
        report.driving += result.driving;
        report.claims_sent += result.claims_sent;
        report.claims_refused += result.claims_refused;
        report.drivers_on_foot += result.drivers_on_foot;
        for reason in result.claim_refusals {
            if report.claim_refusals.len() < 8 && !report.claim_refusals.contains(&reason) {
                report.claim_refusals.push(reason);
            }
        }
        report.travelled_km += result.travelled_m / 1000.0;
        report.roam_legs += result.legs;
        report.vehicle_inputs += result.vehicle_inputs;
    }
    report.roam = cli.roam;
    let clients = report.clients_created.max(1) as f64;
    let snapshots = total.snapshots.max(1) as f64;
    report.wire_bytes_per_snapshot = total.bytes_in as f64 / snapshots;
    report.state_bytes_per_snapshot =
        (total.state_bytes + total.npc_batch_bytes) as f64 / snapshots;
    report.down_kbps_per_client = total.bytes_in as f64 * 8.0 / 1000.0 / window_seconds / clients;
    report.up_kbps_per_client = total.bytes_out as f64 * 8.0 / 1000.0 / window_seconds / clients;
    report.npc_batch_bytes = total.npc_batch_bytes;
    report.keyframes = total.keyframes;
    let echo = |share: f64| {
        let all: u64 = echo_ms.iter().sum();
        let mut seen = 0;
        echo_ms
            .iter()
            .position(|count| {
                seen += count;
                all > 0 && seen as f64 >= all as f64 * share
            })
            .map_or(0, |bucket| bucket as u32 * 10 + 5)
    };
    (report.echo_ms_p50, report.echo_ms_p95, report.echo_ms_p99) = (echo(0.5), echo(0.95), echo(0.99));
    in_view.sort_unstable();
    if let Some(max) = in_view.last() {
        report.in_view_max = *max;
        report.in_view_p05 = in_view[in_view.len() / 20];
        report.in_view_avg = in_view.iter().map(|n| *n as f64).sum::<f64>() / in_view.len() as f64;
    }
    report.deltas = total.deltas;
    report.nacks = total.nacks;
    report.stale_frames = total.stale;
    report.missing_key_frames = total.missing_key;
    report.malformed_frames = total.malformed;
    gaps.sort_unstable();
    if let Some(worst) = gaps.last() {
        report.longest_gap_ms_max = *worst;
        report.longest_gap_ms_p50 = gaps[gaps.len() / 2];
    }
    ages.sort_unstable();
    if !ages.is_empty() {
        report.shown_age_ms_p50 = ages[ages.len() / 2];
        report.shown_age_ms_p95 = ages[(ages.len() * 95 / 100).min(ages.len() - 1)];
    }
    report.priority = cli.priority;
    if cli.priority {
        report.view = Some(ViewSummary::from(&view));
    }
    report.transfer_ms_p50 = transfer_ms.quantile(0.5);
    report.transfer_ms_p95 = transfer_ms.quantile(0.95);
    report.transfer_ms_max = transfer_ms.max;
    if !rtts.is_empty() {
        let sum: u64 = rtts.iter().map(|v| *v as u64).sum();
        report.rtt_avg_ms = sum as f64 / rtts.len() as f64;
        rtts.sort_unstable();
        report.rtt_p50_ms = rtts[rtts.len() / 2];
        report.rtt_p95_ms = rtts[(rtts.len() * 95 / 100).min(rtts.len() - 1)];
    }
    if !handshakes.is_empty() {
        handshakes.sort_unstable();
        let sum: u64 = handshakes.iter().map(|v| *v as u64).sum();
        report.handshake_clients = handshakes.len() as u64;
        report.handshake_avg_ms = sum as f64 / handshakes.len() as f64;
        report.handshake_p50_ms = handshakes[handshakes.len() / 2];
        report.handshake_p95_ms =
            handshakes[(handshakes.len() * 95 / 100).min(handshakes.len() - 1)];
        report.handshake_max_ms = handshakes[handshakes.len() - 1];
    }
    let seconds = window_seconds;
    let mut per_client_snapshots = [v9_snapshots.as_slice(), v10_snapshots.as_slice()].concat();
    if v9_clients > 0 && v9_clients < cli.clients {
        let median = |mut counts: Vec<u64>| {
            counts.sort_unstable();
            counts.get(counts.len() / 2).map(|count| *count as f64 / seconds)
        };
        report.snapshot_hz_p50_v9 = median(v9_snapshots);
        report.snapshot_hz_p50_v10 = median(v10_snapshots);
    }
    report.snapshot_hz = total.snapshots as f64 / clients / seconds;
    if !per_client_snapshots.is_empty() {
        per_client_snapshots.sort_unstable();
        let len = per_client_snapshots.len();
        report.snapshot_hz_p05 =
            per_client_snapshots[(len * 5 / 100).min(len - 1)] as f64 / seconds;
        report.snapshot_hz_p50 = per_client_snapshots[len / 2] as f64 / seconds;
        report.sessions_below_min_hz = per_client_snapshots
            .iter()
            .filter(|snapshots| **snapshots as f64 / seconds < cli.min_hz)
            .count() as u64;
    }
    report.rss_kb = rss_kb();

    let requested = cli.clients as u64;
    let created = report.clients_created as u64;
    // Every gate is explicit in the report, so a soak log says why it failed.
    let ok = report.clients_created == cli.clients
        && report.welcomed >= requested
        // At least 95% of the clients that were created must be synced.
        && report.synced * 100 >= created * 95
        && report.synced as f64 * 100.0 >= requested as f64 * cli.min_sync_pct
        && report.snapshot_hz >= cli.min_hz
        && report.snapshot_hz_p05 >= cli.min_hz
        && (!cli.steady || synced_in_time)
        && report.wrong_entities == 0
        && report.malformed_frames == 0;
    report.passed = ok;

    let text = serde_json::to_string_pretty(&report)?;
    if let Some(path) = &cli.report {
        std::fs::write(path, &text)?;
    }
    println!("{text}");

    if !ok {
        eprintln!(
            "FAIL: created={} welcomed={} synced={} avg_hz={:.2} p05_hz={:.2} below_min_hz={} \
             (need all clients created and welcomed, {:.1}% synced, {:.1} Hz average and p05)",
            report.clients_created,
            report.welcomed,
            report.synced,
            report.snapshot_hz,
            report.snapshot_hz_p05,
            report.sessions_below_min_hz,
            cli.min_sync_pct,
            cli.min_hz,
        );
        std::process::exit(1);
    }
    Ok(())
}

struct Config {
    pk: Vec<u8>,
    servers: Vec<SocketAddr>,
    /// Bots from `crowd_bots` on spread over this rectangle.
    area: Option<[f32; 4]>,
    crowd_bots: usize,
    models: Vec<u64>,
    bind_ips: Vec<IpAddr>,
    protocol: Protocol,
    crowd: bool,
    steady: bool,
    clients: usize,
    index_offset: usize,
    v9_clients: usize,
    wire: u16,
    decode_every: usize,
    rate: u64,
    far_rate: u64,
    join_rate: usize,
    threads: usize,
    base: usize,
    rem: usize,
    sync_radius: f32,
    loss_pct: f64,
    jitter_ms: u32,
    join_token: Option<String>,
    quiet: bool,
    priority: bool,
    motions: Arc<Vec<Motion>>,
    directory: Option<Arc<Directory>>,
    /// true: the game's map plane (x, y), height in z.
    plane_xy: bool,
    /// Centre and distance of the crowd's grid (with `area`).
    center: [f32; 2],
    spacing: f32,
    wander: f32,
    height: f32,
    roam: Option<RoamConfig>,
}

#[derive(Default)]
struct ThreadResult {
    view: ViewStats,
    transfer_ms: Hist,
    transfers: u64,
    transfer_failures: u64,
    bots_per_shard: std::collections::BTreeMap<String, u64>,
    created: usize,
    connected: u64,
    welcomed: u64,
    synced: u64,
    saw_peers: u64,
    snapshots: u64,
    inputs: u64,
    errors: u64,
    rejoins: u64,
    lost: BTreeMap<String, u64>,
    wan_dropped: u64,
    wan_delayed: u64,
    rtts: Vec<u32>,
    handshakes: Vec<u32>,
    /// Counters over the measured window.
    /// Bots looked at so far, when the results are added up.
    at: usize,
    /// Protocol 11: `Client::echo_ms` of every bot; players in view of the bots
    /// that read everything, and those whose name had not come.
    echo_ms: Vec<u64>,
    in_view: Vec<u32>,
    nameless: u64,
    v9_snapshots: Vec<u64>,
    /// Protocol 10 clients, and every client of a compact run.
    v10_snapshots: Vec<u64>,
    window: Mark,
    longest_gaps_ms: Vec<u64>,
    checked: Checked,
    drivers: u64,
    driving: u64,
    claims_sent: u64,
    claims_refused: u64,
    drivers_on_foot: u64,
    claim_refusals: Vec<String>,
    travelled_m: f64,
    legs: u64,
    vehicle_inputs: u64,
}

impl Config {
    /// Spread evenly, so both sides see the same mix of the scene.
    fn is_v9(&self, global: usize) -> bool {
        (global + 1) * self.v9_clients / self.clients != global * self.v9_clients / self.clients
    }

    fn motion(&self, global: usize) -> Motion {
        self.motions.get(global).copied().unwrap_or(Motion::Classic {
            center: [0.0, 0.0],
            radius: 6.0,
            phase: global as f32,
        })
    }
}

/// Connects bot `global`, the first time or again.
fn open_client(cfg: &Config, global: usize) -> Result<Client> {
    let server = match &cfg.directory {
        Some(directory) => {
            let (x, z, _) = cfg.motion(global).at(0.0);
            directory.server_for(x, z)
        }
        None => cfg.servers[global % cfg.servers.len()],
    };
    let local = (!cfg.bind_ips.is_empty()).then(|| cfg.bind_ips[global % cfg.bind_ips.len()]);
    let mut client = Client::new_bound(
        &cfg.pk,
        server,
        &format!("bot-{global}"),
        cfg.protocol,
        cfg.join_token.as_deref(),
        local,
    )?;
    if !cfg.models.is_empty() {
        client.set_look(0, cfg.models[global % cfg.models.len()]);
    }
    client.set_wan(cfg.loss_pct, cfg.jitter_ms);
    client.set_priority(cfg.priority);
    let game = cfg.protocol == Protocol::Game && !cfg.is_v9(global);
    client.set_state_v10(game && cfg.wire == 10);
    client.set_state_v11((game && cfg.wire == 11).then_some(if cfg.crowd {
        CellMode::State
    } else if global % cfg.decode_every == 0 {
        CellMode::Count
    } else {
        CellMode::Lite
    }));
    Ok(client)
}

/// A player's bridge joins again when it hears nothing for this long
/// (server/src/pnetbridge.rs). Before the Welcome it waits longer.
const SILENT_MS: u64 = 12_000;
const JOINING_MS: u64 = 30_000;
const REJOIN_AFTER_MS: u64 = 1_000;

/// A bot that is on its way in.
fn open_bot(cfg: &Config, global: usize) -> Result<Bot> {
    let client = open_client(cfg, global)?;
    // The constructor sends the init just before it returns.
    let handshake_started = Instant::now();
    let v9 = cfg.is_v9(global);
    // A map run's crowd is a square; the classic grid has 100 per row.
    let per_row = if cfg.area.is_some() {
        ((cfg.crowd_bots.max(1) as f64).sqrt().ceil() as usize).max(1)
    } else {
        100
    };
    let col = (global % per_row) as f32;
    let row = (global / per_row) as f32;
    let center = if let (Some(area), true) = (cfg.area, global >= cfg.crowd_bots) {
        area_point(global, area)
    } else if cfg.area.is_some() {
        let rows = cfg.crowd_bots.max(1).div_ceil(per_row) as f32;
        [
            cfg.center[0] + (col - (per_row as f32 - 1.0) / 2.0) * cfg.spacing,
            cfg.center[1] + (row - (rows - 1.0) / 2.0) * cfg.spacing,
        ]
    } else if cfg.plane_xy {
        // Centred on --center: 100 per row, as many rows as needed.
        let rows = cfg.clients.div_ceil(100) as f32;
        [
            cfg.center[0] + (col - 49.5) * cfg.spacing,
            cfg.center[1] + (row - (rows - 1.0) / 2.0) * cfg.spacing,
        ]
    } else {
        [(col - 50.0) * cfg.spacing, (row - 40.0) * cfg.spacing]
    };
    // A run over an area places its bots itself; the other scenes come from `plan_motions`.
    let motion = if cfg.area.is_some() {
        Motion::Classic { center, radius: cfg.wander, phase: global as f32 * 0.37 }
    } else {
        cfg.motion(global)
    };
    Ok(Bot {
        client,
        next: None,
        v9,
        crowd: cfg.crowd.then(|| CrowdBot::new(global)),
        roam: cfg.roam.as_ref().map(|roam| {
            RoamBot::new(global, center, cfg.area.is_none() || global < cfg.crowd_bots, roam)
        }),
        mark: Mark::default(),
        carried: Mark::default(),
        last_state_ms: 0,
        last_count: 0,
        longest_gap_ms: 0,
        seq: 0,
        motion,
        transfers: 0,
        transfer_failures: 0,
        snapshots_before: 0,
        inputs_before: 0,
        next_send_ms: (global as u64 % 100) * 10,
        ever_synced: false,
        ever_peer: false,
        handshake_started,
        handshake_ms: None,
        global,
        alive_ms: 0,
        rejoin_ms: None,
        rejoins: 0,
        lost: Vec::new(),
    })
}

fn run_thread(
    cfg: Arc<Config>,
    barrier: Arc<Barrier>,
    live: Arc<Live>,
    index: usize,
) -> ThreadResult {
    let mut result = ThreadResult::default();
    let count = cfg.base + usize::from(index < cfg.rem);
    let first = index * cfg.base + index.min(cfg.rem);
    let mut bots = Vec::with_capacity(count);
    // With --join-rate the bots of all threads together come at that rate.
    let due_ms = |i: usize| match cfg.join_rate {
        0 => 0,
        rate => (i * cfg.threads * 1_000 / rate) as u64,
    };
    let mut opened = 0;
    let mut open_due = |now: u64, bots: &mut Vec<Bot>, result: &mut ThreadResult| {
        while opened < count && due_ms(opened) <= now {
            match open_bot(&cfg, cfg.index_offset + first + opened) {
                Ok(mut bot) => {
                    bot.alive_ms = now;
                    bot.last_state_ms = now;
                    bot.next_send_ms += now;
                    bots.push(bot);
                    result.created += 1;
                }
                Err(_) => result.errors += 1,
            }
            opened += 1;
        }
    };
    open_due(0, &mut bots, &mut result);
    let mut ready = Ready::new(&bots.iter().map(|bot| &bot.client.socket).collect::<Vec<_>>());
    let mut round = 0usize;
    let mut fresh: Vec<usize> = Vec::new();
    barrier.wait();
    let start = Instant::now();
    let periods_ms = [cfg.rate, cfg.far_rate].map(|rate| (1_000 / rate.max(1)).max(1));
    let mut last_live = 0u64;
    let mut last_snapshots = 0u64;
    let mut last_inputs = 0u64;
    let mut last_welcomed = 0u64;
    let mut last_connected = 0u64;
    let mut last_synced = 0u64;
    let mut last_peers = 0u64;
    let mut last_ready = 0u64;
    let (mut last_driving, mut last_walking, mut last_travelled, mut last_refused) = (0u64, 0u64, 0u64, 0u64);
    let mut phase = PHASE_RAMP;
    let unix_start_ms =
        SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |at| at.as_secs_f64() * 1_000.0) - start.elapsed().as_secs_f64() * 1_000.0;

    loop {
        let now = start.elapsed().as_millis() as u64;
        let unix_ms = unix_start_ms + now as f64;
        let current = live.phase.load(Ordering::SeqCst);
        if phase == PHASE_RAMP && current != PHASE_RAMP {
            phase = PHASE_MEASURE;
            for bot in &mut bots {
                if cfg.steady {
                    bot.log_if_not_ready();
                }
                // A run without --steady starts here at zero.
                bot.mark = Mark::of(&bot.client);
                bot.last_state_ms = now;
                bot.longest_gap_ms = 0;
            }
        }
        if current == PHASE_DONE {
            break;
        }
        fresh.extend(bots.len()..{
            open_due(now, &mut bots, &mut result);
            bots.len()
        });
        for at in fresh.drain(..) {
            let bot: &Bot = &bots[at];
            ready.add(at, &bot.client.socket);
        }
        let has_data = ready.look();
        round = round.wrapping_add(1);
        for (at, bot) in bots.iter_mut().enumerate() {
            // Its timers (pings, retries) are looked at every tenth of a second.
            let events = if has_data[at] || !bot.client.welcomed || (at + round) % 5 == 0 {
                bot.client.tick(now)
            } else {
                Vec::new()
            };
            let count = bot.client.snapshots + bot.client.snapshots8;
            if count != bot.last_count {
                bot.last_count = count;
                bot.longest_gap_ms = bot
                    .longest_gap_ms
                    .max(now.saturating_sub(bot.last_state_ms));
                bot.last_state_ms = now;
                bot.alive_ms = now;
            }
            if bot.keep_connected(&cfg, now) {
                fresh.push(at);
                continue;
            }
            if let Some(crowd) = bot.crowd.as_mut() {
                let t = now as f32 / 1000.0;
                for event in &events {
                    crowd.on_event(event);
                    if phase == PHASE_MEASURE {
                        result.checked.event(event, crowd, t);
                    }
                }
                if bot.client.welcomed {
                    crowd.drive(&mut bot.client, now, cfg.rate);
                }
            }
            // A transfer order may arrive on the current session at any time,
            // including in the same tick as the claim answer that made it
            // current: take it from the client, not from this tick's events.
            if let Some(transfer) = bot.client.transfer.take() {
                if bot.next.is_some() {
                    bot.transfer_failures += 1;
                }
                {
                    // Connect to the new shard while the old session keeps
                    // the view alive (make before break).
                    if let Ok(addr) = transfer.addr.parse::<SocketAddr>() {
                        if let Ok(mut client) = Client::new_with_token(
                            &cfg.pk,
                            addr,
                            &bot.client.name.clone(),
                            cfg.protocol,
                            cfg.join_token.as_deref(),
                        ) {
                            client.set_wan(cfg.loss_pct, cfg.jitter_ms);
                            client.set_priority(cfg.priority);
                            bot.next = Some(NextHop {
                                client,
                                transfer,
                                claimed: false,
                                since_ms: now,
                            });
                        } else {
                            bot.transfer_failures += 1;
                        }
                    } else {
                        bot.transfer_failures += 1;
                    }
                }
            }
            let mut finished: Option<bool> = None;
            if let Some(hop) = bot.next.as_mut() {
                for event in hop.client.tick(now) {
                    if let ClientEvent::Claimed(status) = event {
                        finished = Some(status == 0);
                    }
                }
                if hop.client.welcomed && !hop.claimed {
                    hop.client
                        .claim(hop.transfer.player_id, &hop.transfer.secret);
                    hop.claimed = true;
                }
                if finished.is_none() && now.saturating_sub(hop.since_ms) > 10_000 {
                    finished = Some(false);
                }
            }
            match finished {
                Some(true) => {
                    let hop = bot.next.take().expect("hop in progress");
                    result.transfer_ms.record(now.saturating_sub(hop.since_ms));
                    result.view.merge(&bot.client.view.stats);
                    bot.snapshots_before += bot.client.snapshots + bot.client.snapshots8;
                    bot.inputs_before += bot.client.inputs_sent;
                    // The new session counts from zero: keep what this one
                    // received in the measured window.
                    let used = Mark::of(&bot.client).fold(bot.mark, u64::saturating_sub);
                    bot.carried = bot.carried.fold(used, |a, b| a + b);
                    bot.mark = Mark::default();
                    bot.last_count = 0;
                    bot.client = hop.client;
                    bot.transfers += 1;
                    live.transfers.fetch_add(1, Ordering::Relaxed);
                }
                Some(false) => {
                    bot.next = None;
                    bot.transfer_failures += 1;
                }
                None => {}
            }
            if bot.handshake_ms.is_none() && bot.client.welcomed {
                bot.handshake_ms = Some(
                    bot.handshake_started
                        .elapsed()
                        .as_millis()
                        .min(u32::MAX as u128) as u32,
                );
            }
            let period_ms = periods_ms[usize::from(cfg.area.is_some() && bot.global >= cfg.crowd_bots)];
            if let (Some(roam), Some(roam_cfg)) = (bot.roam.as_mut(), cfg.roam.as_ref()) {
                for event in &events {
                    roam.on_event(event);
                }
                if bot.client.welcomed && now >= bot.next_send_ms {
                    roam.drive(&mut bot.client, now, unix_ms, roam_cfg);
                    bot.next_send_ms = if now > bot.next_send_ms + period_ms * 4 {
                        now + period_ms
                    } else {
                        bot.next_send_ms + period_ms
                    };
                }
            }
            if bot.crowd.is_none()
                && bot.roam.is_none()
                && bot.client.welcomed
                && now >= bot.next_send_ms
            {
                bot.seq = bot.seq.wrapping_add(1);
                let t = now as f32 / 1000.0;
                let (a, b, yaw) = bot.motion.at(t);
                // The client sends y-up positions and turns them into the
                // game's z-up ones (proto8::to_game_position): the map plane
                // is x/z here and --height goes in y.
                let (x, y, z) = if cfg.plane_xy {
                    (a, cfg.height, b)
                } else {
                    (a, 0.0, b)
                };
                bot.client.send_input(&Input {
                    seq: bot.seq,
                    x,
                    y,
                    z,
                    yaw,
                    pitch: 0.0,
                    flags: 1 | 512,
                });
                bot.next_send_ms = if now > bot.next_send_ms + period_ms * 4 {
                    now + period_ms
                } else {
                    bot.next_send_ms + period_ms
                };
            }
            if !bot.ever_synced {
                if let (Some(sent), Some(echo)) = (bot.client.last_sent_input, bot.client.self_pos)
                {
                    let dx = sent[0] - echo[0];
                    let dz = sent[2] - echo[2];
                    if dx * dx + dz * dz <= cfg.sync_radius * cfg.sync_radius {
                        bot.ever_synced = true;
                    }
                }
            }
            if bot.client.peers_seen > 0 {
                bot.ever_peer = true;
            }
        }

        if now.saturating_sub(last_live) >= 250 {
            last_live = now;
            let connected = bots.iter().filter(|b| b.client.connected).count() as u64;
            let welcomed = bots.iter().filter(|b| b.client.welcomed).count() as u64;
            let synced = bots.iter().filter(|b| b.ever_synced).count() as u64;
            let peers = bots.iter().filter(|b| b.ever_peer).count() as u64;
            let ready = bots.iter().filter(|b| b.ready()).count() as u64;
            if cfg.roam.is_some() {
                let (mut driving, mut walking, mut travelled, mut refused) = (0u64, 0u64, 0f64, 0u64);
                for roam in bots.iter().filter_map(|b| b.roam.as_ref()) {
                    match roam.mode {
                        roam::Mode::Driving => driving += 1,
                        roam::Mode::Walking if roam.speed() > 0.0 => walking += 1,
                        _ => {}
                    }
                    travelled += roam.travelled_m;
                    refused += roam.claims_refused as u64;
                }
                let swap = |counter: &AtomicU64, last: &mut u64, now: u64| {
                    if now >= *last {
                        counter.fetch_add(now - *last, Ordering::Relaxed);
                    } else {
                        counter.fetch_sub(*last - now, Ordering::Relaxed);
                    }
                    *last = now;
                };
                swap(&live.driving, &mut last_driving, driving);
                swap(&live.walking, &mut last_walking, walking);
                swap(&live.travelled_m, &mut last_travelled, travelled as u64);
                swap(&live.claims_refused, &mut last_refused, refused);
            }
            live.ready
                .fetch_add(ready.saturating_sub(last_ready), Ordering::Relaxed);
            last_ready = last_ready.max(ready);
            let snapshots = bots
                .iter()
                .map(|b| b.snapshots_before + b.client.snapshots + b.client.snapshots8)
                .sum::<u64>();
            let inputs = bots
                .iter()
                .map(|b| b.inputs_before + b.client.inputs_sent)
                .sum::<u64>();
            live.connected
                .fetch_add(connected.saturating_sub(last_connected), Ordering::Relaxed);
            live.welcomed
                .fetch_add(welcomed.saturating_sub(last_welcomed), Ordering::Relaxed);
            live.synced
                .fetch_add(synced.saturating_sub(last_synced), Ordering::Relaxed);
            live.peers
                .fetch_add(peers.saturating_sub(last_peers), Ordering::Relaxed);
            live.snapshots
                .fetch_add(snapshots.saturating_sub(last_snapshots), Ordering::Relaxed);
            live.inputs
                .fetch_add(inputs.saturating_sub(last_inputs), Ordering::Relaxed);
            last_connected = connected;
            last_welcomed = welcomed;
            last_synced = synced;
            last_peers = peers;
            last_snapshots = snapshots;
            last_inputs = inputs;
        }
        // 50 rounds a second, less what this one took.
        let took = start.elapsed().as_millis() as u64 - now;
        thread::sleep(Duration::from_millis(20u64.saturating_sub(took).max(1)));
    }

    let end = start.elapsed().as_millis() as u64;
    for bot in &bots {
        result.view.merge(&bot.client.view.stats);
        result.transfers += bot.transfers as u64;
        result.transfer_failures += bot.transfer_failures as u64;
        *result
            .bots_per_shard
            .entry(bot.client.server.to_string())
            .or_default() += 1;
        let used = Mark::of(&bot.client)
            .fold(bot.mark, u64::saturating_sub)
            .fold(bot.carried, |a, b| a + b);
        result.window = result.window.fold(used, |a, b| a + b);
        // A client that went silent shows up here, not as a missing sample.
        result.longest_gaps_ms.push(
            bot.longest_gap_ms
                .max(end.saturating_sub(bot.last_state_ms)),
        );
        if let Some(cells) = bot.client.cells() {
            let echo = &bot.client.echo_ms;
            result.echo_ms.resize(101, 0);
            for (sum, one) in result.echo_ms.iter_mut().zip(echo) {
                *sum += *one as u64;
            }
            if !cfg.crowd && (cfg.index_offset + first + result.at) % cfg.decode_every == 0 {
                result.in_view.push(cells.players_seen().saturating_sub(1) as u32);
                result.nameless += cells.nameless() as u64;
            }
        }
        result.at += 1;
        if bot.v9 {
            result.v9_snapshots.push(used.snapshots);
        } else {
            result.v10_snapshots.push(used.snapshots);
        }
        if bot.client.connected {
            result.connected += 1;
        }
        if bot.client.welcomed {
            result.welcomed += 1;
        }
        if bot.ever_synced {
            result.synced += 1;
        }
        if bot.ever_peer {
            result.saw_peers += 1;
        }
        result.snapshots += bot.snapshots_before + bot.client.snapshots + bot.client.snapshots8;
        result.inputs += bot.inputs_before + bot.client.inputs_sent;
        if let Some(ms) = bot.handshake_ms {
            result.handshakes.push(ms);
        }
        result.errors += bot.client.errors;
        result.rejoins += bot.rejoins;
        for reason in &bot.lost {
            *result.lost.entry(reason.clone()).or_default() += 1;
        }
        result.wan_dropped += bot.client.wan_dropped;
        result.wan_delayed += bot.client.wan_delayed;
        if bot.client.connected {
            result.rtts.push(bot.client.rtt_ms);
        }
        if let Some(roam) = &bot.roam {
            if roam.driver {
                result.drivers += 1;
                if roam.gave_up {
                    result.drivers_on_foot += 1;
                }
            }
            if roam.mode == roam::Mode::Driving {
                result.driving += 1;
            }
            result.claims_sent += roam.claims_sent as u64;
            result.claims_refused += roam.claims_refused as u64;
            if let Some(reason) = &roam.last_refusal {
                if result.claim_refusals.len() < 5 && !result.claim_refusals.contains(reason) {
                    result.claim_refusals.push(reason.clone());
                }
            }
            result.travelled_m += roam.travelled_m;
            result.legs += roam.legs;
            result.vehicle_inputs += roam.vehicle_inputs;
        }
    }
    if !cfg.quiet {
        println!(
            "{}",
            serde_json::json!({
                "event": "thread_done",
                "thread": index,
                "created": result.created,
                "welcomed": result.welcomed,
                "synced": result.synced,
                "snapshots": result.snapshots,
            })
        );
    }
    result
}
