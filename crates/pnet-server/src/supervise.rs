//! `pnet-server serve`: a cluster on one machine, started with one command.
//!
//! This process is the gateway. It starts the zones as child processes on
//! loopback ports with RPC keys it makes itself, starts a zone again when it
//! dies, and stops them all together. The zones save their players when their
//! standard input closes, so they also end, with a save, when this process is
//! killed.
//!
//! Everything a single server had works the same: one UDP port, one admin API,
//! accounts, resources, mods, the owner panel. `--legacy` still runs the single
//! process.

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use parking_lot::Mutex;
use pnet_core::client::Protocol;
use tracing::{info, warn};

use crate::cluster::{GatewayArgs, ZoneHost};
use crate::ServeArgs;

/// The middle of the map, where the first borders are cut. They move to where
/// the players are.
const CENTRE: [f32; 2] = [-322.8, 45.6];
/// Half the width and the height of the area the first cuts share out.
const EXTENT: [f32; 2] = [6_000.0, 7_000.0];
/// The outer edges: far outside anything a game can reach.
const EDGE: f32 = 100_000.0;
const STOP_WAIT: Duration = Duration::from_secs(20);

/// Why this command line needs the single process, if it does.
pub fn legacy_reason(args: &ServeArgs) -> Option<String> {
    if args.legacy {
        return Some("--legacy".into());
    }
    if Protocol::parse(&args.protocol).is_ok_and(|protocol| protocol != Protocol::Game) {
        return Some(format!("--protocol {} has no zones", args.protocol));
    }
    if args.handoff_port.is_some()
        || args.handoff_shard.is_some()
        || args.handoff_key.is_some()
        || !args.handoff_trust.is_empty()
        || args.handoff_report.is_some()
        || args.shard_id.is_some()
    {
        return Some("the --handoff options link single servers".into());
    }
    None
}

fn cores() -> usize {
    thread::available_parallelism().map_or(4, |cores| cores.get())
}

/// Most snapshot threads of each front. All fronts work at the same moment, so
/// 15 of them with 16 threads each only got in each other's way.
fn snap_threads_for(cores: usize, fronts: usize) -> usize {
    if fronts <= 1 {
        usize::MAX
    } else {
        cores.div_ceil(fronts).max(2)
    }
}

fn zone_count(args: &ServeArgs) -> Result<u16> {
    match args.zones {
        Some(zones @ 1..=64) => Ok(zones),
        Some(zones) => bail!("--zones must be 1 to 64, got {zones}"),
        None => {
            let cores = cores();
            let places = args.players.unwrap_or(args.sessions.saturating_mul(args.fronts));
            Ok(zones_for(cores, places))
        }
    }
}

/// How many zones `serve` starts when nobody says: one for two cores, and never more than one for 500 places, so a
/// server for 64 friends on a 32-thread PC runs two zones and not sixteen.
fn zones_for(cores: usize, places: usize) -> u16 {
    (cores / 2).min(places.div_ceil(500)).clamp(2, 16) as u16
}

/// `count` rectangles that cover the map without a gap, made by cutting the
/// longer side again and again.
pub fn split_map(count: u16) -> Vec<String> {
    fn cut(area: [f32; 4], first: u16, count: u16, out: &mut Vec<(u16, [f32; 4])>) {
        if count <= 1 {
            out.push((first, area));
            return;
        }
        let half = count / 2;
        let axis = usize::from(area[3] - area[1] > area[2] - area[0]);
        let at = area[axis] + (area[axis + 2] - area[axis]) * f32::from(half) / f32::from(count);
        let (mut low, mut high) = (area, area);
        low[axis + 2] = at;
        high[axis] = at;
        cut(low, first, half, out);
        cut(high, first + half, count - half, out);
    }
    let inner = [
        CENTRE[0] - EXTENT[0],
        CENTRE[1] - EXTENT[1],
        CENTRE[0] + EXTENT[0],
        CENTRE[1] + EXTENT[1],
    ];
    let mut zones = Vec::new();
    cut(inner, 1, count, &mut zones);
    zones
        .into_iter()
        .map(|(id, area)| {
            let side = |index: usize| {
                if area[index] == inner[index] {
                    if index < 2 {
                        -EDGE
                    } else {
                        EDGE
                    }
                } else {
                    area[index]
                }
            };
            format!("{id}={},{},{},{}", side(0), side(1), side(2), side(3))
        })
        .collect()
}

/// The RPC keys of this machine's cluster, next to the server key. Made once.
fn rpc_keys(server_key: &Path) -> Result<(PathBuf, PathBuf)> {
    let dir = server_key.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let paths = (dir.join("rpc-gateway.key"), dir.join("rpc-peer.key"));
    if paths.0.is_file() && paths.1.is_file() {
        return Ok(paths);
    }
    match crate::cluster::make_rpc_keys(dir) {
        Ok(_) => {
            info!("made the cluster's RPC keys in {}", dir.display());
            Ok(paths)
        }
        // A service often may not write next to its server key. The keys only
        // matter to this process and its zones: new ones each time do as well.
        Err(error) => {
            let own = std::env::temp_dir().join(format!("pnet-cluster-{}", std::process::id()));
            crate::cluster::make_rpc_keys(&own)
                .with_context(|| format!("RPC keys: {error:#}; and not in {} either", own.display()))?;
            info!("RPC keys for this run in {} ({error:#})", own.display());
            Ok((own.join("rpc-gateway.key"), own.join("rpc-peer.key")))
        }
    }
}

/// Loopback ports that are free now. All are held open until every one is
/// found, so none comes twice.
fn free_ports(count: usize) -> Result<Vec<u16>> {
    let held: Vec<TcpListener> = (0..count)
        .map(|_| TcpListener::bind(("127.0.0.1", 0)))
        .collect::<std::io::Result<_>>()
        .context("find free loopback ports for the zones")?;
    held.iter()
        .map(|listener| Ok(listener.local_addr()?.port()))
        .collect()
}

struct Zones {
    program: PathBuf,
    /// Command line of each zone.
    lines: Vec<(u16, Vec<String>)>,
    ports: Vec<u16>,
    /// Passed in the environment: a command line is visible to every user.
    database_url: Option<String>,
    running: Arc<Mutex<Vec<(u16, Child)>>>,
    stopping: Arc<AtomicBool>,
    watcher: Option<JoinHandle<()>>,
}

fn spawn_zone(program: &Path, id: u16, line: &[String], database_url: Option<&str>) -> Result<Child> {
    let mut command = Command::new(program);
    command.args(line).stdin(Stdio::piped());
    if let Some(url) = database_url {
        command.env("PRAETOR_DATABASE_URL", url);
    }
    command
        .spawn()
        .with_context(|| format!("start zone {id} ({})", program.display()))
}

impl Zones {
    /// A zone opens its port when its characters are loaded. Players find the
    /// server when every zone is there.
    fn wait_until_ready(&self) -> Result<()> {
        let started = Instant::now();
        let mut said = Instant::now();
        let mut waiting = self.ports.clone();
        while !waiting.is_empty() {
            waiting.retain(|port| {
                let address = SocketAddr::from(([127, 0, 0, 1], *port));
                TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_err()
            });
            for (id, child) in self.running.lock().iter_mut() {
                if let Some(status) = child.try_wait()? {
                    bail!("zone {id} did not start ({status}); its reason is above");
                }
            }
            if said.elapsed() > Duration::from_secs(10) {
                said = Instant::now();
                info!("waiting for {} zone(s) since {} s", waiting.len(), started.elapsed().as_secs());
            }
            thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }
}

impl ZoneHost for Zones {
    fn start(&mut self) -> Result<()> {
        self.stopping.store(false, Ordering::SeqCst);
        {
            let mut running = self.running.lock();
            for (id, line) in &self.lines {
                running.push((*id, spawn_zone(&self.program, *id, line, self.database_url.as_deref())?));
            }
        }
        info!("{} zone process(es) started", self.lines.len());
        self.wait_until_ready()?;
        let (running, stopping) = (self.running.clone(), self.stopping.clone());
        let (program, lines, database_url) = (self.program.clone(), self.lines.clone(), self.database_url.clone());
        self.watcher = Some(thread::Builder::new().name("zone-watch".into()).spawn(move || {
            // Zone, when to start it again, and how often it died lately.
            let mut waiting: Vec<(u16, Instant)> = Vec::new();
            let mut deaths: Vec<(u16, Instant)> = Vec::new();
            while !stopping.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(200));
                let mut running = running.lock();
                if stopping.load(Ordering::SeqCst) {
                    return;
                }
                running.retain_mut(|(id, child)| match child.try_wait() {
                    Ok(Some(status)) => {
                        deaths.retain(|(_, at)| at.elapsed() < Duration::from_secs(120));
                        deaths.push((*id, Instant::now()));
                        let lately = deaths.iter().filter(|(zone, _)| zone == id).count() as u64;
                        let pause = Duration::from_secs((1 << lately.min(5)) / 2);
                        warn!("zone {id} ended ({status}); starting it again in {} s", pause.as_secs());
                        waiting.push((*id, Instant::now() + pause));
                        false
                    }
                    _ => true,
                });
                waiting.retain(|(id, at)| {
                    if Instant::now() < *at {
                        return true;
                    }
                    let Some((_, line)) = lines.iter().find(|(zone, _)| zone == id) else {
                        return false;
                    };
                    match spawn_zone(&program, *id, line, database_url.as_deref()) {
                        Ok(child) => {
                            running.push((*id, child));
                            false
                        }
                        Err(error) => {
                            warn!("{error:#}");
                            true
                        }
                    }
                });
            }
        })?);
        Ok(())
    }

    fn stop(&mut self) {
        self.stopping.store(true, Ordering::SeqCst);
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.join();
        }
        let mut running = std::mem::take(&mut *self.running.lock());
        for (_, child) in &mut running {
            drop(child.stdin.take());
        }
        let deadline = Instant::now() + STOP_WAIT;
        for (id, child) in &mut running {
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
                    _ => {
                        warn!("zone {id} did not stop in time; ending it");
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
        }
        info!("the zones have saved and stopped");
    }
}

impl Drop for Zones {
    fn drop(&mut self) {
        if !self.running.lock().is_empty() {
            self.stop();
        }
    }
}

/// Players one front is meant for on a large server. It could hold twice as
/// many, but one thread reads what they send and starts their snapshots.
const PER_FRONT: usize = 4_000;

/// UDP fronts and the sessions of each for this many players. Fronts on one
/// port get their players by a hash of the address, so not all the same
/// number: there are a tenth more places than players.
fn fronts_for(players: usize) -> (usize, usize) {
    let most = pnet_core::world::SLOT_COUNT;
    let fronts = players.div_ceil(PER_FRONT).clamp(1, 16);
    let sessions = if fronts == 1 { players } else { (players * 11).div_ceil(fronts * 10) };
    (fronts, sessions.clamp(1, most))
}

pub fn run(args: ServeArgs) -> Result<()> {
    let count = zone_count(&args)?;
    let (fronts, sessions) = match args.players {
        Some(0) => bail!("--players must be at least 1"),
        Some(players) if players > crate::protocol::MAX_PLAYERS => {
            bail!("--players must be at most {}, got {players}", crate::protocol::MAX_PLAYERS)
        }
        Some(players) => fronts_for(players),
        None => (args.fronts, args.sessions),
    };
    let map = split_map(count);
    let ports = free_ports(count as usize)?;
    let (gateway_key, peer_key) = rpc_keys(&args.key)?;
    let database_url = crate::database_url_from(args.database_url.clone());
    // Servers that share an account database know each other by this name.
    let cluster_id: String = args
        .public_address
        .clone()
        .unwrap_or_else(|| format!("{}:{}", args.name, args.port))
        .chars()
        .map(|c| if c.is_whitespace() || c.is_control() || c == '/' { '-' } else { c })
        .rev()
        .take(63)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let lines = (1..=count)
        .map(|id| {
            let mut line: Vec<String> = vec!["zone".into(), "--with-parent".into(), "--no-admin".into()];
            let mut set = |flag: &str, value: String| line.extend([flag.to_string(), value]);
            set("--id", id.to_string());
            set("--port", ports[usize::from(id) - 1].to_string());
            set("--gateway-key", text(&gateway_key));
            set("--peer-key", text(&peer_key));
            for rect in &map {
                set("--map", rect.clone());
            }
            for (other, port) in (1..=count).zip(&ports).filter(|(other, _)| *other != id) {
                set("--peer", format!("{other}=127.0.0.1:{port}"));
            }
            set("--progression", text(&args.progression));
            set("--starting-balance", args.starting_balance.to_string());
            set("--admins", args.admins.clone());
            set("--owners", args.owners.clone());
            set("--ac-strikes", args.ac_strikes.to_string());
            set("--ac-window-seconds", args.ac_window_seconds.to_string());
            set("--cluster-id", cluster_id.clone());
            set("--mods-dir", text(&args.mods_dir));
            if args.no_pvp {
                line.push("--no-pvp".into());
            }
            if args.quiet {
                line.push("--quiet".into());
            }
            (id, line)
        })
        .collect();
    let zones = Zones {
        program: std::env::current_exe().context("find this program")?,
        lines,
        ports: ports.clone(),
        database_url: database_url.clone(),
        running: Arc::new(Mutex::new(Vec::new())),
        stopping: Arc::new(AtomicBool::new(false)),
        watcher: None,
    };
    info!(
        zones = count,
        fronts,
        sessions,
        "cluster mode, a gateway and {count} zone(s); --legacy runs one process"
    );
    let gateway = GatewayArgs {
        bind: args.bind,
        port: args.port,
        key: args.key,
        gateway_key,
        zones: map,
        endpoints: (1..=count)
            .zip(&ports)
            .map(|(id, port)| format!("{id}=127.0.0.1:{port}"))
            .collect(),
        initial_zone: None,
        sessions,
        fronts,
        players: args.players,
        front_ports: Vec::new(),
        shared_port: fronts > 1 && pnet_core::server::can_share_port(),
        join_spread_at: 1_024,
        fixed_borders: false,
        balance_zones: false,
        balance_interval_ms: 1_000,
        share_at: args.share_at,
        uplink_mbit: args.uplink_mbit,
        voice_range: args.voice_range,
        appearance_store: args.appearance_store,
        tick_hz: args.tick_hz,
        snapshot_hz: args.snapshot_hz,
        seconds: args.seconds,
        name: args.name,
        quiet: args.quiet,
        admin_port: Some(args.admin_port).filter(|_| crate::admin_token().is_some()),
        admin_bind: args.admin_bind,
        audit_log: args.audit_log,
        radius: args.radius,
        entities: args.entities,
        vehicle_radius: args.vehicle_radius,
        vehicles: args.vehicles,
        legacy_entities: None,
        legacy_vehicles: None,
        snap_threads: args.snap_threads.min(snap_threads_for(cores(), fronts)),
        handshake_workers: args.handshake_workers,
        hs_per_ip: args.hs_per_ip,
        join_public_key: args.join_public_key,
        allow_open: args.allow_open,
        master_url: args.master_url,
        master_token: args.master_token,
        master_official_token: args.master_official_token,
        master_interval: args.master_interval,
        public_address: args.public_address,
        region: args.region,
        registry_name: args.registry_name,
        registry_version: args.registry_version,
        public_key: args.public_key,
        metrics: args.metrics,
        metrics_bind: args.metrics_bind,
        metrics_port: args.metrics_port,
        report: args.report,
        no_state_v10: args.no_state_v10,
        no_state_v11: args.no_state_v11,
        compress_snapshots: args.compress_snapshots,
        database_url,
        resources: args.resources,
        resource_data: args.resource_data,
        moderation: args.moderation,
        no_pvp: args.no_pvp,
        map: args.map,
        multimap: args.multimap,
        hot_reload: args.hot_reload,
        admins: args.admins,
        owners: args.owners,
        identity: args.identity,
    };
    crate::cluster::run_gateway_with(gateway, Some(Box::new(zones)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pnet_core::zone::{parse_rect_spec, ZoneMap};

    #[test]
    fn small_servers_get_few_zones() {
        assert_eq!(zones_for(32, 64), 2);
        assert_eq!(zones_for(32, 2_000), 4);
        assert_eq!(zones_for(32, 8_192), 16);
        assert_eq!(zones_for(56, 65_536), 16);
        assert_eq!(zones_for(4, 8_192), 2);
        assert_eq!(zones_for(1, 1), 2);
        assert_eq!(fronts_for(64), (1, 64));
        assert_eq!(fronts_for(2_000), (1, 2_000));
        assert_eq!(fronts_for(8_000), (2, 4_400));
        assert_eq!(fronts_for(60_000), (15, 4_400));
        assert_eq!(snap_threads_for(56, 15), 4);
        assert_eq!(snap_threads_for(8, 2), 4);
        assert!(snap_threads_for(4, 1) >= 32);
        for players in [1usize, 100, 7_447, 7_448, 30_000, 65_536] {
            let (fronts, sessions) = fronts_for(players);
            assert!(fronts <= 16 && sessions <= 8_192 && fronts * sessions >= players, "{players}: {fronts} x {sessions}");
        }
    }

    #[test]
    fn the_map_is_shared_out_without_gaps() {
        for count in [1, 2, 3, 4, 7, 16, 64] {
            let rects = split_map(count);
            assert_eq!(rects.len(), usize::from(count));
            let map = ZoneMap::new(rects.iter().map(|rect| parse_rect_spec(rect).unwrap()).collect()).unwrap();
            for x in [-90_000.0, -6_300.0, -322.8, 0.0, 45.0, 5_000.0, 90_000.0] {
                for y in [-90_000.0, -6_900.0, 45.6, 3_000.0, 90_000.0] {
                    assert!(map.owner_at(x, y).is_some(), "{count} zones: nobody owns {x},{y}");
                }
            }
            if count > 1 {
                assert!(crate::borders::Borders::new(&map).is_some(), "{count} zones: the borders cannot move");
            }
        }
    }
}
