//! What belongs to the whole cluster and to no single zone: looks, scripts,
//! chat commands, the admin menu and the admin API.
//!
//! One thread of the gateway runs the same `Extensions` a single server runs.
//! Its world is the merged world of all zones, so a resource, an admin menu or
//! `/v1/players` sees everybody. What changes something (a kick, a grant, the
//! clock) goes to the zone that owns it, or to every zone.

use super::*;
use crate::admin::{log_cursor, Overview, Realm};
use crate::extensions::mapkit::{MapConfig, Spot};
use crate::extensions::multimap::MultimapConfig;
use crate::extensions::{
    rights, AdminPlayer, WorldHold, NPC_ENGAGE_EVENT, VEHICLE_DAMAGE_EVENT, VEHICLE_MOVED_EVENT, VEHICLE_REMOVE_EVENT,
};
use crate::protocol::{ClientEvent, WorldEvent, WorldSnapshot};
use crate::lines::LogLine;
use crate::state::{AdminEntry, CompanionChatEntry, NamePolicy};
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
use std::sync::mpsc;

/// An order from the gateway to one zone.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) enum ZoneOrder {
    Kick { player_id: u64, reason: String },
    /// Kicks with the ban text; the gateway keeps the name.
    Ban { player_id: u64 },
    Grant { player_id: u64, amount: i64 },
    Transfer { from: u64, to: u64, amount: i64 },
    SetTime { hour: u32, minute: u32 },
    SetWeather { weather: u8 },
    /// An admin takes this player there (`Core::expect_at`).
    ExpectAt { player_id: u64, at: ProtoVec3 },
    /// What the admins hold: the clock, the weather.
    Hold(WorldHold),
    SpawnVehicle { model: u64, position: ProtoVec3 },
    /// For everybody, at a place, of this admin's (`Core::admin_spawn_vehicle`).
    SpawnVehicleHere { by: u64, model: u64, position: ProtoVec3, yaw: f32, keep: bool },
    /// The empty ones of this admin's go.
    TidyVehicles { by: u64 },
    RemoveVehicle { vehicle_id: u64 },
    /// Who may join, and the world of the cluster. Sent again every few
    /// seconds: a zone that restarted knows neither.
    Follow {
        policy: NamePolicy,
        world: Option<WorldSnapshot>,
        /// Owners of cars in this zone who are not on the server any more.
        gone: Option<Vec<u64>>,
        hold: WorldHold,
    },
    Stats,
    /// The newest lines of the zone's log after this one.
    Log { after: u64, limit: usize },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) enum OrderReply {
    Done(bool),
    Count(usize),
    Vehicle(Option<crate::protocol::VehicleSnapshot>),
    /// Tick, NPC statistics and anti-cheat counters as JSON.
    Stats { tick: u64, npc: String, anticheat: String },
    Log(Vec<LogLine>),
}

/// In the zone.
pub(super) fn carry_out(core: &Mutex<Core>, order: ZoneOrder) -> OrderReply {
    if let ZoneOrder::Log { after, limit } = order {
        return OrderReply::Log(crate::lines::since(after, limit));
    }
    let mut core = core.lock();
    OrderReply::Done(match order {
        ZoneOrder::Kick { player_id, reason } => core.kick_with_reason(player_id, &reason),
        ZoneOrder::Ban { player_id } => core.admin_ban(player_id),
        ZoneOrder::Grant { player_id, amount } => core.economy_grant(player_id, amount),
        ZoneOrder::Transfer { from, to, amount } => core.economy_transfer(from, to, amount),
        ZoneOrder::SetTime { hour, minute } => core.set_world_time(hour, minute),
        ZoneOrder::SetWeather { weather } => core.set_world_weather(weather),
        ZoneOrder::ExpectAt { player_id, at } => core.expect_at(player_id, at, crate::state::now_ms()),
        ZoneOrder::Hold(hold) => {
            core.hold_world(hold);
            true
        }
        ZoneOrder::SpawnVehicle { model, position } => {
            return OrderReply::Vehicle(core.spawn_vehicle(model, position));
        }
        ZoneOrder::TidyVehicles { by } => {
            return OrderReply::Count(core.admin_tidy_vehicles(by, crate::state::now_ms()));
        }
        ZoneOrder::SpawnVehicleHere { by, model, position, yaw, keep } => {
            let at_ms = crate::state::now_ms();
            return OrderReply::Vehicle(core.admin_spawn_vehicle(by, model, position, yaw, keep, at_ms));
        }
        ZoneOrder::RemoveVehicle { vehicle_id } => core.admin_remove_vehicle(vehicle_id, crate::state::now_ms()),
        ZoneOrder::Follow { policy, world, gone, hold } => {
            core.hold_world(hold);
            if *core.policy() != policy {
                core.set_policy(policy);
            }
            if let Some(world) = world {
                core.follow_world(&world);
            }
            if let Some(gone) = gone {
                core.set_owners_gone(gone.into_iter().collect());
            }
            true
        }
        ZoneOrder::Log { .. } => false,
        ZoneOrder::Stats => {
            return OrderReply::Stats {
                tick: core.current_tick(),
                npc: serde_json::to_string(&core.npc_stats()).unwrap_or_default(),
                anticheat: serde_json::to_string(&core.stats()).unwrap_or_default(),
            };
        }
    })
}

/// Settings of the control part, from the gateway's arguments.
#[derive(Clone, Debug, Default)]
pub(super) struct ControlConfig {
    pub appearance_store: Option<PathBuf>,
    pub resources: Option<PathBuf>,
    pub resource_data: Option<PathBuf>,
    pub hot_reload: bool,
    pub moderation: Option<PathBuf>,
    pub pvp: bool,
    /// Comma-separated player names with the admin menu.
    pub admins: String,
    pub audit_log: Option<PathBuf>,
    pub map: MapConfig,
    pub multimap: MultimapConfig,
}

enum Job {
    Joined { player: u64, name: String },
    Left(u64),
    Message { player: u64, data: Vec<u8> },
    Op {
        op: String,
        args: Vec<Value>,
        answer: mpsc::Sender<Result<Value, String>>,
    },
    Resources(mpsc::Sender<(Vec<String>, Vec<String>)>),
}

struct ChatLog {
    next: u64,
    lines: VecDeque<CompanionChatEntry>,
}

/// The gateway's side: a queue to the control thread, and what others read.
pub(super) struct Control {
    jobs: Mutex<mpsc::Sender<Job>>,
    /// Taken by the control thread when it starts.
    inbox: Mutex<Option<mpsc::Receiver<Job>>>,
    config: ControlConfig,
    admins: HashSet<String>,
    /// Resources are running: chat and hits pass through them first.
    scripts: AtomicBool,
    /// Revision and encoded `Appearance` message per player.
    pub(super) live: RwLock<HashMap<u64, (u64, Arc<Vec<u8>>)>>,
    next_look: AtomicU64,
    chat: Mutex<ChatLog>,
    policy: Mutex<NamePolicy>,
    hold: Mutex<WorldHold>,
}

impl Control {
    pub(super) fn new(config: ControlConfig) -> Result<Self, String> {
        let policy = match &config.moderation {
            Some(path) => NamePolicy::load(path)?,
            None => NamePolicy::default(),
        };
        let admins = config
            .admins
            .split(',')
            .map(Core::normalized_name)
            .filter(|name| !name.is_empty())
            .collect();
        let (jobs, inbox) = mpsc::channel();
        Ok(Self {
            jobs: Mutex::new(jobs),
            inbox: Mutex::new(Some(inbox)),
            config,
            admins,
            scripts: AtomicBool::new(false),
            live: RwLock::new(HashMap::new()),
            next_look: AtomicU64::new(1),
            chat: Mutex::new(ChatLog {
                next: 1,
                lines: VecDeque::new(),
            }),
            policy: Mutex::new(policy),
            hold: Mutex::new(WorldHold::default()),
        })
    }

    fn send(&self, job: Job) {
        let _ = self.jobs.lock().send(job);
    }

    pub(super) fn joined(&self, player: u64, name: &str) {
        self.send(Job::Joined {
            player,
            name: name.to_string(),
        });
    }

    pub(super) fn left(&self, player: u64) {
        self.live.write().remove(&player);
        self.send(Job::Left(player));
    }

    pub(super) fn message(&self, player: u64, data: &[u8]) {
        self.send(Job::Message {
            player,
            data: data.to_vec(),
        });
    }

    pub(super) fn scripts_running(&self) -> bool {
        self.scripts.load(Ordering::Relaxed)
    }

    /// What this player may do as an admin (`extensions::rights`); the zones
    /// decide the same way (`Core::rights_for`).
    pub(super) fn rights(&self, name: &str, account: Option<u64>) -> u16 {
        let policy = self.policy.lock();
        if policy.admins.is_empty() && self.admins.is_empty() {
            return 0;
        }
        let key = Core::normalized_name(name);
        match policy.admin(&key, account) {
            Some(entry) => entry.rights_at(crate::state::now_ms()),
            None if self.admins.contains(&key) => rights::IN_GAME,
            None => 0,
        }
    }

    pub(super) fn policy(&self) -> NamePolicy {
        self.policy.lock().clone()
    }

    pub(super) fn held(&self) -> WorldHold {
        *self.hold.lock()
    }

    fn change_policy(&self, change: impl FnOnce(&mut NamePolicy)) {
        let mut policy = self.policy.lock();
        let before = policy.clone();
        change(&mut policy);
        if *policy == before {
            return;
        }
        if let Some(path) = &self.config.moderation {
            if let Err(error) = policy.save(path) {
                warn!("moderation save failed: {error}");
            }
        }
    }

    /// A chat line that goes to everybody, for the companion site.
    pub(super) fn heard(&self, data: &[u8]) {
        if let Ok(ServerMessage::Event(WorldEvent::Chat { from, name, text })) =
            bincode::deserialize::<ServerMessage>(data)
        {
            self.log_chat(name, text, from != 0);
        }
    }

    fn log_chat(&self, name: String, text: String, from_game: bool) -> CompanionChatEntry {
        let mut chat = self.chat.lock();
        let entry = CompanionChatEntry {
            id: chat.next,
            name,
            text,
            at: crate::state::now_ms(),
            from_game,
        };
        chat.next += 1;
        chat.lines.push_back(entry.clone());
        if chat.lines.len() > CHAT_LINES {
            chat.lines.pop_front();
        }
        entry
    }

    /// Sends one job and waits for its answer.
    fn ask<T>(&self, job: impl FnOnce(mpsc::Sender<T>) -> Job) -> Option<T> {
        let (answer, wait) = mpsc::channel();
        self.send(job(answer));
        wait.recv_timeout(OP_TIMEOUT).ok()
    }
}

const CHAT_LINES: usize = 200;
const CHAT_INITIAL: usize = 50;
const CHAT_BATCH: usize = 100;
const OP_TIMEOUT: Duration = Duration::from_secs(10);
/// How often timers and ticks of the resources run.
const SCRIPT_TICK: Duration = Duration::from_millis(33);
/// The same without resources: only the looks are saved then.
const IDLE_TICK: Duration = Duration::from_millis(500);

/// Is this script event for the zone of its sender? The vehicle and NPC
/// reports are; everything else is the control thread's.
pub(super) fn zone_script_event(name: &[u8]) -> bool {
    name == VEHICLE_REMOVE_EVENT.as_bytes()
        || name == VEHICLE_DAMAGE_EVENT.as_bytes()
        || name == VEHICLE_MOVED_EVENT.as_bytes()
        || name == NPC_ENGAGE_EVENT.as_bytes()
}

fn spot_of(player: &PlayerState) -> Spot {
    Spot {
        id: player.id,
        position: proto_vec(player.position),
        velocity: proto_vec(player.velocity),
        yaw: player.yaw,
        vehicle: player.vehicle_id,
        seat: player.seat,
        dead: player.health <= 0.0,
    }
}

/// All zones as one world for the extensions.
struct ClusterWorld(Arc<ClusterBackend>);

impl ClusterWorld {
    fn seen(&self, player: &PlayerState, name: String) -> WorldPlayer {
        let bits = self.0.rights_of(player.id, &name);
        WorldPlayer {
            id: player.id,
            account: self.0.account_of(player.id),
            admin: bits & rights::IN_GAME != 0,
            rights: bits,
            name,
            position: proto_vec(player.position),
            health: player.health,
            flags: player.flags,
        }
    }
}

impl World for ClusterWorld {
    fn players(&self) -> Vec<WorldPlayer> {
        let Some(view) = self.0.merged_view() else {
            return Vec::new();
        };
        let names = self.0.names.lock().clone();
        view.raw
            .players
            .iter()
            .filter_map(|player| Some(self.seen(player, names.get(&player.id)?.clone())))
            .collect()
    }

    fn player(&self, id: u64) -> Option<WorldPlayer> {
        let name = self.0.names.lock().get(&id)?.clone();
        let view = self.0.merged_view()?;
        match view.player(id) {
            Some(player) => Some(self.seen(player, name)),
            // Joined, and not in a snapshot yet.
            None => Some(WorldPlayer {
                id,
                account: self.0.account_of(id),
                admin: self.0.rights_of(id, &name) & rights::IN_GAME != 0,
                rights: self.0.rights_of(id, &name),
                name,
                position: ProtoVec3::default(),
                health: 0.0,
                flags: 0,
            }),
        }
    }

    fn spots(&self, each: &mut dyn FnMut(Spot)) {
        if let Some(view) = self.0.merged_view() {
            for player in &view.raw.players {
                each(spot_of(player));
            }
        }
    }

    fn spot(&self, id: u64) -> Option<Spot> {
        self.0.merged_view()?.player(id).map(spot_of)
    }

    fn npc_owner(&self, id: u32) -> Option<u64> {
        let view = self.0.merged_view()?;
        let i = view.raw.npcs.binary_search_by_key(&id, |npc| npc.id).ok()?;
        Some(view.raw.npcs[i].owner)
    }

    fn kick(&mut self, player: u64, reason: &str) {
        let _ = self.0.order_for_player(
            player,
            ZoneOrder::Kick {
                player_id: player,
                reason: reason.to_string(),
            },
        );
    }

    fn admin_server_name(&self) -> String {
        self.0.server_name.clone()
    }

    fn admin_players(&self) -> Vec<AdminPlayer> {
        self.0
            .admin_players()
            .unwrap_or_default()
            .into_iter()
            .map(|p| AdminPlayer {
                admin: self.0.rights_of(p.id, &p.name) & rights::IN_GAME != 0,
                id: p.id,
                name: p.name,
                health: p.health,
                armor: p.armor,
                vehicle: p.vehicle_id,
                seat: p.seat,
                balance: p.balance,
            })
            .collect()
    }

    fn admin_ban(&mut self, player: u64) -> bool {
        self.0.ban(player).unwrap_or(false)
    }

    fn admin_expect_at(&mut self, player: u64, at: ProtoVec3) {
        let order = ZoneOrder::ExpectAt { player_id: player, at };
        if let Err(error) = self.0.order_for_player(player, order) {
            warn!("{error}");
        }
    }

    fn admin_allow(&mut self, name: &str) -> bool {
        self.0.allow_name(name)
    }

    fn admin_block(&mut self, name: &str) -> bool {
        self.0.block_name(name)
    }

    fn admin_allowlist(&self) -> bool {
        self.0.control.policy.lock().allowlist_only
    }

    fn admin_set_allowlist(&mut self, on: bool) {
        self.0.control.change_policy(|policy| policy.allowlist_only = on);
        self.0.push_policy();
    }

    fn admin_world(&self) -> WorldSnapshot {
        self.0.world()
    }

    fn admin_set_time(&mut self, hour: u32, minute: u32) -> bool {
        self.0.order_world(ZoneOrder::SetTime { hour, minute })
    }

    fn admin_set_weather(&mut self, weather: u8) -> bool {
        self.0.order_world(ZoneOrder::SetWeather { weather })
    }

    fn admin_held(&self) -> WorldHold {
        self.0.control.held()
    }

    fn admin_hold(&mut self, hold: WorldHold) -> bool {
        *self.0.control.hold.lock() = hold;
        self.0.order_everywhere(ZoneOrder::Hold(hold))
    }

    fn admin_vehicles(&self) -> Vec<crate::protocol::VehicleSnapshot> {
        self.0
            .merged_view()
            .map(|view| view.raw.vehicles.iter().map(proto_vehicle_snapshot).collect())
            .unwrap_or_default()
    }

    fn admin_spawn_vehicle(&mut self, model: u64, at: ProtoVec3) -> Option<crate::protocol::VehicleSnapshot> {
        self.0.spawn_vehicle_at(at, ZoneOrder::SpawnVehicle { model, position: at })
    }

    fn admin_spawn_vehicle_here(
        &mut self,
        by: u64,
        model: u64,
        at: ProtoVec3,
        yaw: f32,
        keep: bool,
    ) -> Option<crate::protocol::VehicleSnapshot> {
        // The ones from before may stand in another part of the map.
        if !keep {
            self.admin_tidy_vehicles(by);
        }
        let order = ZoneOrder::SpawnVehicleHere { by, model, position: at, yaw, keep: true };
        self.0.spawn_vehicle_at(at, order)
    }

    fn admin_tidy_vehicles(&mut self, by: u64) -> usize {
        let mut removed = 0;
        for zone in self.0.live_zones() {
            match self.0.order(zone, ZoneOrder::TidyVehicles { by }) {
                Ok(OrderReply::Count(count)) => removed += count,
                Ok(_) => {}
                Err(error) => warn!("{error}"),
            }
        }
        removed
    }

    fn admin_remove_vehicle(&mut self, vehicle: u64) -> bool {
        let order = ZoneOrder::RemoveVehicle { vehicle_id: vehicle };
        match self.0.merged_view().and_then(|view| view.vehicle_zone(vehicle)) {
            Some(zone) => matches!(self.0.order(zone, order), Ok(OrderReply::Done(true))),
            None => false,
        }
    }

    fn admin_grant(&mut self, player: u64, amount: i64) -> bool {
        self.0
            .order_for_player(player, ZoneOrder::Grant { player_id: player, amount })
            .unwrap_or(false)
    }

    fn admin_tick(&self) -> u64 {
        self.0.merged_view().map(|view| view.raw.tick).unwrap_or_default()
    }

    fn admin_npcs(&self) -> usize {
        self.0.merged_view().map(|view| view.raw.npcs.len()).unwrap_or_default()
    }

    fn admin_restart(&mut self) -> bool {
        lifecycle_soon(crate::lifecycle::request_restart)
    }

    fn admin_stop(&mut self) -> bool {
        lifecycle_soon(crate::lifecycle::request_stop)
    }
}

/// The menu's reply leaves first.
fn lifecycle_soon(request: fn() -> bool) -> bool {
    if crate::lifecycle::state() != crate::lifecycle::State::Running {
        return false;
    }
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(600));
        request();
    });
    true
}

impl ClusterBackend {
    pub(super) fn order(&self, zone: ZoneId, order: ZoneOrder) -> Result<OrderReply, String> {
        let link = self
            .by_zone
            .get(&zone)
            .ok_or_else(|| format!("zone {zone} is not configured"))?;
        match link.request(&ZoneRequest::Order { order }) {
            Ok(ZoneReply::Order { reply }) => Ok(reply),
            Ok(ZoneReply::Error { message }) => Err(format!("zone {zone}: {message}")),
            Ok(other) => Err(format!("zone {zone}: unexpected answer to an order: {other:?}")),
            Err(error) => Err(format!("zone {zone}: {error}")),
        }
    }

    /// The account that somebody has signed in with. 0: none.
    fn account_of(&self, player_id: u64) -> u64 {
        self.accounts_of.lock().get(&player_id).copied().unwrap_or(0)
    }

    fn rights_of(&self, player_id: u64, name: &str) -> u16 {
        let account = self.accounts_of.lock().get(&player_id).copied();
        self.control.rights(name, account)
    }

    /// The zones that answer, so one dead zone does not hold an order up.
    fn live_zones(&self) -> Vec<ZoneId> {
        self.zones
            .iter()
            .map(|(zone, _)| *zone)
            .filter(|zone| self.zone_healthy(*zone))
            .collect()
    }

    /// True when any zone carried it out.
    fn order_everywhere(&self, order: ZoneOrder) -> bool {
        let mut done = false;
        for zone in self.live_zones() {
            match self.order(zone, order.clone()) {
                Ok(OrderReply::Done(ok)) => done |= ok,
                Ok(_) => {}
                Err(error) => warn!("{error}"),
            }
        }
        done
    }

    /// The zone of the player is asked first. While he crosses a border, his
    /// route may be a moment behind, so the others are asked too.
    pub(super) fn order_for_player(&self, player_id: u64, order: ZoneOrder) -> Result<bool, String> {
        let owner = self.owner_zone(player_id);
        let mut zones: Vec<ZoneId> = owner.into_iter().collect();
        zones.extend(self.live_zones().into_iter().filter(|zone| Some(*zone) != owner));
        let mut problem = None;
        for zone in zones {
            match self.order(zone, order.clone()) {
                Ok(OrderReply::Done(true)) => return Ok(true),
                Ok(_) => {}
                // The owner's silence must not read as "not online".
                Err(error) => problem = problem.or(Some(error)),
            }
        }
        problem.map_or(Ok(false), Err)
    }

    pub(super) fn world(&self) -> WorldSnapshot {
        self.merged_view()
            .map(|view| view.world())
            .unwrap_or_default()
    }

    /// Change the time or the weather in every zone, and wait (on the control
    /// thread, at most half a second) until the merged world shows it: whoever
    /// asked reads the world right after, and would still see the old one.
    fn order_world(&self, order: ZoneOrder) -> bool {
        let before = self.world().revision;
        if !self.order_everywhere(order) {
            return false;
        }
        let until = Instant::now() + Duration::from_millis(500);
        while self.world().revision == before && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    fn push_policy(&self) {
        self.order_everywhere(ZoneOrder::Follow {
            policy: self.control.policy(),
            world: None,
            gone: None,
            hold: self.control.held(),
        });
    }

    pub(super) fn ban(&self, player_id: u64) -> Result<bool, String> {
        let name = self.names.lock().get(&player_id).cloned();
        let done = self.order_for_player(player_id, ZoneOrder::Ban { player_id })?;
        if let (true, Some(name)) = (done, name) {
            let account = self.accounts_of.lock().get(&player_id).copied();
            self.control.change_policy(|policy| policy.ban(&Core::normalized_name(&name), account));
            self.push_policy();
        }
        Ok(done)
    }

    fn allow_name(&self, name: &str) -> bool {
        let Some(name) = Core::clean_name(name) else {
            return false;
        };
        self.control
            .change_policy(|policy| policy.allow(&Core::normalized_name(&name)));
        self.push_policy();
        true
    }

    fn lift_name(&self, name: &str) -> bool {
        let Some(name) = Core::clean_name(name) else {
            return false;
        };
        let mut lifted = false;
        self.control.change_policy(|policy| lifted = policy.lift(&Core::normalized_name(&name)));
        self.push_policy();
        lifted
    }

    fn block_name(&self, name: &str) -> bool {
        let Some(name) = Core::clean_name(name) else {
            return false;
        };
        let key = Core::normalized_name(&name);
        self.control.change_policy(|policy| policy.block(&key));
        self.push_policy();
        let online: Vec<u64> = self
            .names
            .lock()
            .iter()
            .filter(|(_, name)| Core::normalized_name(name) == key)
            .map(|(id, _)| *id)
            .collect();
        for player_id in online {
            let _ = self.order_for_player(
                player_id,
                ZoneOrder::Kick {
                    player_id,
                    reason: "blocked by a server administrator".into(),
                },
            );
        }
        true
    }

    fn spawn_vehicle_at(&self, position: ProtoVec3, order: ZoneOrder) -> Option<crate::protocol::VehicleSnapshot> {
        let zone = self
            .map
            .read()
            .owner_at(position.x, position.y)
            .filter(|zone| self.zone_healthy(*zone))
            .or_else(|| self.live_zones().first().copied())?;
        match self.order(zone, order) {
            Ok(OrderReply::Vehicle(vehicle)) => vehicle,
            Ok(_) => None,
            Err(error) => {
                warn!("{error}");
                None
            }
        }
    }

    /// One frame for everybody.
    fn broadcast(&self, data: Vec<u8>) {
        for queue in &self.front_queues {
            queue.lock().push(AppFrame::broadcast(data.clone(), true));
        }
    }

    /// Sends what the extensions want sent; looks go to those who are near.
    fn send_outs(&self, outs: Vec<Out>) {
        let mut frames = Vec::new();
        for out in outs {
            match out {
                Out::Others(player, message @ ServerMessage::Appearance { .. }) => {
                    if let Ok(data) = bincode::serialize(&message) {
                        let revision = self.control.next_look.fetch_add(1, Ordering::Relaxed);
                        self.control.live.write().insert(player, (revision, Arc::new(data)));
                    }
                }
                Out::To(player, message) => {
                    if let Ok(data) = bincode::serialize(&message) {
                        frames.push(AppFrame::to(player, data, true));
                    }
                }
                Out::All(message) => {
                    if let Ok(data) = bincode::serialize(&message) {
                        if matches!(message, ServerMessage::Event(WorldEvent::Chat { .. })) {
                            self.control.heard(&data);
                        }
                        self.broadcast(data);
                    }
                }
                Out::Others(skip, message) => {
                    if let Ok(data) = bincode::serialize(&message) {
                        let others: Vec<u64> = self.fronts_of.read().keys().copied().filter(|id| *id != skip).collect();
                        frames.extend(others.into_iter().map(|id| AppFrame::to(id, data.clone(), true)));
                    }
                }
            }
        }
        if !frames.is_empty() {
            self.queue_frames(frames);
        }
    }
}

/// Runs the extensions for the whole cluster. The packet loops only queue: a
/// slow script or zone holds up nobody.
pub(super) fn spawn_control(backend: std::sync::Weak<ClusterBackend>) -> Option<JoinHandle<()>> {
    let shared = backend.upgrade()?;
    let inbox = shared.control.inbox.lock().take()?;
    drop(shared);
    thread::Builder::new()
        .name("cluster-control".into())
        .spawn(move || {
            let mut ext = {
                let Some(shared) = backend.upgrade() else {
                    return;
                };
                let config = shared.control.config.clone();
                let mut ext = Extensions::new(ExtConfig {
                    appearance_store: config.appearance_store,
                    resources_dir: config.resources,
                    resource_data_dir: config.resource_data,
                    hot_reload: config.hot_reload,
                    pvp: config.pvp,
                    looks_by_interest: true,
                    audit_log: config.audit_log,
                    map: config.map,
                    multimap: config.multimap,
                });
                let mut world = ClusterWorld(shared.clone());
                let outs = ext.start_resources(&mut world);
                shared.send_outs(outs);
                info!("resources running: {}", ext.resource_names().join(", "));
                ext
            };
            let mut last_tick = Instant::now();
            loop {
                let job = inbox.recv_timeout(SCRIPT_TICK.saturating_sub(last_tick.elapsed()).max(Duration::from_millis(1)));
                let Some(shared) = backend.upgrade() else {
                    return;
                };
                let mut world = ClusterWorld(shared.clone());
                if shared.stop.load(Ordering::Relaxed) {
                    ext.shutdown(&mut world);
                    return;
                }
                let mut outs = Vec::new();
                match job {
                    Ok(Job::Joined { player, name }) => outs = ext.on_join(&mut world, player, &name),
                    Ok(Job::Left(player)) => outs = ext.on_leave(&mut world, player),
                    Ok(Job::Message { player, data }) => {
                        if let Ok(message) = bincode::deserialize::<ClientMessage>(&data) {
                            let (handled, more) = ext.on_message(&mut world, player, &message);
                            outs = more;
                            if !handled {
                                shared.to_own_zone(player, data);
                            }
                        }
                    }
                    Ok(Job::Op { op, args, answer }) => {
                        let _ = answer.send(ext.admin_execute(&mut world, 0, &op, &args, &mut outs));
                    }
                    Ok(Job::Resources(answer)) => {
                        let _ = answer.send(ext.resource_lists());
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
                let running = !ext.resource_names().is_empty();
                shared.control.scripts.store(running, Ordering::Relaxed);
                if last_tick.elapsed() >= if running { SCRIPT_TICK } else { IDLE_TICK } {
                    last_tick = Instant::now();
                    outs.extend(ext.tick(&mut world));
                }
                shared.send_outs(outs);
            }
        })
        .ok()
}

/// The admin API of a cluster, over restarts. While the server is stopped it
/// has no players and nothing can be done.
pub(super) struct ClusterRealm(pub(super) BackendSlot);

impl ClusterRealm {
    fn now(&self) -> Option<ClusterNow> {
        self.0.lock().clone().map(ClusterNow)
    }
}

const STOPPED: &str = "the server is stopped";

impl Realm for ClusterRealm {
    fn overview(&self) -> Overview {
        self.now().map(|now| now.overview()).unwrap_or_default()
    }
    fn players(&self) -> Result<Vec<PlayerAdminView>, String> {
        self.now().ok_or(STOPPED)?.players()
    }
    fn player_names(&self) -> Vec<String> {
        self.now().map(|now| now.player_names()).unwrap_or_default()
    }
    fn characters(&self) -> Result<Vec<CharacterRow>, String> {
        self.now().ok_or(STOPPED)?.characters()
    }
    fn vehicles(&self) -> Vec<crate::protocol::VehicleSnapshot> {
        self.now().map(|now| now.vehicles()).unwrap_or_default()
    }
    fn resources(&self) -> (Vec<String>, Vec<String>) {
        self.now().map(|now| now.resources()).unwrap_or_default()
    }
    fn op(&self, op: &str, args: &[Value]) -> Result<Value, (u16, String)> {
        self.now().ok_or((503, STOPPED.to_string()))?.op(op, args)
    }
    fn kick(&self, player_id: u64, reason: &str) -> Result<bool, String> {
        self.now().ok_or(STOPPED)?.kick(player_id, reason)
    }
    fn ban(&self, player_id: u64) -> Result<bool, String> {
        self.now().ok_or(STOPPED)?.0.ban(player_id)
    }
    fn allow(&self, name: &str) -> bool {
        self.now().is_some_and(|now| now.0.allow_name(name))
    }
    fn block(&self, name: &str) -> bool {
        self.now().is_some_and(|now| now.0.block_name(name))
    }
    fn lift(&self, name: &str) -> bool {
        self.now().is_some_and(|now| now.0.lift_name(name))
    }
    fn policy(&self) -> NamePolicy {
        self.now().map(|now| now.0.control.policy()).unwrap_or_default()
    }
    fn set_allowlist(&self, on: bool) {
        if let Some(now) = self.now() {
            ClusterWorld(now.0).admin_set_allowlist(on);
        }
    }
    fn set_paused(&self, why: &str) {
        if let Some(now) = self.now() {
            now.0.control.change_policy(|policy| policy.paused = why.to_string());
            now.0.push_policy();
        }
    }
    fn spawn_vehicle(&self, model: u64, at: ProtoVec3) -> Option<crate::protocol::VehicleSnapshot> {
        self.now()?.0.spawn_vehicle_at(at, ZoneOrder::SpawnVehicle { model, position: at })
    }
    fn grant(&self, player_id: u64, amount: i64) -> bool {
        self.now().is_some_and(|now| now.grant(player_id, amount))
    }
    fn transfer(&self, from: u64, to: u64, amount: i64) -> bool {
        self.now().is_some_and(|now| now.transfer(from, to, amount))
    }
    fn chat_since(&self, after: u64) -> (Vec<CompanionChatEntry>, u64) {
        self.now().map(|now| now.chat_since(after)).unwrap_or_default()
    }
    fn chat_post(&self, name: &str, text: &str) -> Option<CompanionChatEntry> {
        self.now()?.chat_post(name, text)
    }
    fn admins(&self) -> (BTreeMap<String, AdminEntry>, Vec<String>) {
        let Some(now) = self.now() else {
            return Default::default();
        };
        let mut fixed: Vec<String> = now.0.control.admins.iter().cloned().collect();
        fixed.sort();
        (now.0.control.policy().admins, fixed)
    }
    fn change_admins(&self, change: &mut dyn FnMut(&mut BTreeMap<String, AdminEntry>)) -> bool {
        let Some(now) = self.now() else {
            return false;
        };
        now.0.control.change_policy(|policy| change(&mut policy.admins));
        now.0.push_policy();
        true
    }
    /// The gateway's lines and every zone's, by time.
    fn log_since(&self, cursor: &str, limit: usize) -> (Vec<(String, LogLine)>, String) {
        let mut read = log_cursor(cursor);
        let mut lines: Vec<(String, LogLine)> = Vec::new();
        let mut take = |source: String, more: Vec<LogLine>| {
            if let Some(last) = more.last() {
                read.insert(source.clone(), last.id);
            }
            lines.extend(more.into_iter().map(|line| (source.clone(), line)));
        };
        let known = log_cursor(cursor);
        let after = |source: &str| known.get(source).copied().unwrap_or(0);
        take("gateway".into(), crate::lines::since(after("gateway"), limit));
        if let Some(now) = self.now() {
            for zone in now.0.live_zones() {
                let source = format!("zone {}", zone.0);
                // A zone that restarted counts from 1 again.
                let mut from = after(&source);
                for _ in 0..2 {
                    match now.0.order(zone, ZoneOrder::Log { after: from.saturating_sub(1), limit: limit + 1 }) {
                        Ok(OrderReply::Log(more)) if from == 0 || more.first().is_some_and(|line| line.id == from) => {
                            take(source.clone(), more.into_iter().filter(|line| line.id > from).collect());
                            break;
                        }
                        Ok(OrderReply::Log(_)) => from = 0,
                        _ => break,
                    }
                }
            }
        }
        lines.sort_by(|(_, left), (_, right)| left.at.cmp(&right.at));
        if lines.len() > limit {
            lines.drain(..lines.len() - limit);
        }
        let mut read: Vec<String> = read.into_iter().map(|(name, id)| format!("{name}:{id}")).collect();
        read.sort();
        (lines, read.join(","))
    }
}

struct ClusterNow(Arc<ClusterBackend>);

impl ClusterNow {
    fn overview(&self) -> Overview {
        let mut out = Overview {
            server: self.0.server_name.clone(),
            players: self.0.names.lock().len(),
            admins: self.0.control.admins.len() + self.0.control.policy.lock().admins.len(),
            world: self.0.world(),
            ..Default::default()
        };
        {
            let policy = self.0.control.policy.lock();
            out.allowlist_only = policy.allowlist_only;
            out.paused = policy.paused.clone();
            out.allowed = policy.allowed.len();
            out.blocked = policy.blocked.len();
        }
        if let Some(view) = self.0.merged_view() {
            out.vehicles = view.raw.vehicles.len();
            out.npcs = view.raw.npcs.len();
        }
        let (mut npc, mut anticheat) = (Value::Null, Value::Null);
        for zone in self.0.live_zones() {
            if let Ok(OrderReply::Stats { tick, npc: n, anticheat: a }) = self.0.order(zone, ZoneOrder::Stats) {
                out.tick = out.tick.max(tick);
                add_numbers(&mut npc, serde_json::from_str(&n).unwrap_or(Value::Null));
                add_numbers(&mut anticheat, serde_json::from_str(&a).unwrap_or(Value::Null));
            }
        }
        out.npc = npc;
        out.anticheat = anticheat;
        out.load = self.0.load_now().json();
        out
    }

    fn players(&self) -> Result<Vec<PlayerAdminView>, String> {
        self.0.admin_players()
    }

    fn player_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.0.names.lock().values().cloned().collect();
        names.sort();
        names
    }

    fn characters(&self) -> Result<Vec<CharacterRow>, String> {
        self.0.admin_characters()
    }

    fn vehicles(&self) -> Vec<crate::protocol::VehicleSnapshot> {
        ClusterWorld(self.0.clone()).admin_vehicles()
    }

    fn resources(&self) -> (Vec<String>, Vec<String>) {
        self.0.control.ask(Job::Resources).unwrap_or_default()
    }

    fn op(&self, op: &str, args: &[Value]) -> Result<Value, (u16, String)> {
        let (op, args) = (op.to_string(), args.to_vec());
        match self.0.control.ask(|answer| Job::Op { op, args, answer }) {
            Some(result) => result.map_err(|error| (409, error)),
            None => Err((503, "the cluster did not answer in time".into())),
        }
    }

    fn kick(&self, player_id: u64, reason: &str) -> Result<bool, String> {
        self.0.order_for_player(
            player_id,
            ZoneOrder::Kick {
                player_id,
                reason: reason.to_string(),
            },
        )
    }

    fn grant(&self, player_id: u64, amount: i64) -> bool {
        ClusterWorld(self.0.clone()).admin_grant(player_id, amount)
    }

    /// Both in one zone: one step there. In two zones: the money leaves first,
    /// and comes back when the other side does not take it.
    fn transfer(&self, from: u64, to: u64, amount: i64) -> bool {
        let (Some(source), Some(target)) = (self.0.owner_zone(from), self.0.owner_zone(to)) else {
            return false;
        };
        if source == target {
            let order = ZoneOrder::Transfer { from, to, amount };
            return matches!(self.0.order(source, order), Ok(OrderReply::Done(true)));
        }
        let enough = self
            .0
            .admin_players()
            .unwrap_or_default()
            .iter()
            .any(|player| player.id == from && player.balance >= amount);
        if !enough || !self.grant(from, -amount) {
            return false;
        }
        if self.grant(to, amount) {
            return true;
        }
        if !self.grant(from, amount) {
            warn!("transfer of {amount} from {from} to {to} failed half way; {from} is owed {amount}");
        }
        false
    }

    fn chat_since(&self, after: u64) -> (Vec<CompanionChatEntry>, u64) {
        let chat = self.0.control.chat.lock();
        let limit = if after == 0 { CHAT_INITIAL } else { CHAT_BATCH };
        let mut lines: Vec<CompanionChatEntry> =
            chat.lines.iter().rev().take_while(|line| line.id > after).take(limit).cloned().collect();
        lines.reverse();
        (lines, chat.next - 1)
    }

    fn chat_post(&self, name: &str, text: &str) -> Option<CompanionChatEntry> {
        let name = Core::clean_companion_name(name)?;
        let text = Core::clean_chat_text(text)?;
        let message = ServerMessage::Event(WorldEvent::Chat {
            from: 0,
            name: name.clone(),
            text: text.clone(),
        });
        let data = bincode::serialize(&message).ok()?;
        self.0.broadcast(data);
        Some(self.0.control.log_chat(name, text, false))
    }
}

/// Adds the numbers of two JSON objects with the same fields.
fn add_numbers(sum: &mut Value, more: Value) {
    match (sum, more) {
        (sum @ Value::Null, more) => *sum = more,
        (Value::Object(sum), Value::Object(more)) => {
            for (key, value) in more {
                add_numbers(sum.entry(key).or_insert(Value::Null), value);
            }
        }
        (Value::Number(sum), Value::Number(more)) => {
            *sum = match (sum.as_u64(), more.as_u64()) {
                (Some(a), Some(b)) => a.saturating_add(b).into(),
                _ => serde_json::Number::from_f64(sum.as_f64().unwrap_or(0.0) + more.as_f64().unwrap_or(0.0))
                    .unwrap_or_else(|| 0.into()),
            };
        }
        _ => {}
    }
}

/// Where a client's script event or chat line goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Words {
    /// A command, an admin request or a script event: the control thread's.
    Control,
    /// Plain chat: through the scripts when there are any.
    Chat,
    Zone,
}

pub(super) fn words(data: &[u8]) -> Words {
    match bincode::deserialize::<ClientMessage>(data) {
        Ok(ClientMessage::ScriptEvent { name, .. }) if zone_script_event(name.as_bytes()) => Words::Zone,
        Ok(ClientMessage::ScriptEvent { .. }) => Words::Control,
        Ok(ClientMessage::Event(ClientEvent::Chat { text })) if text.trim_start().starts_with('/') => Words::Control,
        Ok(ClientMessage::Event(ClientEvent::Chat { .. })) => Words::Chat,
        _ => Words::Zone,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extensions::ADMIN_EVENT;

    #[test]
    fn script_events_and_commands_go_to_the_control_thread() {
        let script = |name: &str| {
            bincode::serialize(&ClientMessage::ScriptEvent {
                name: name.into(),
                payload: "[1]".into(),
            })
            .unwrap()
        };
        let chat = |text: &str| bincode::serialize(&ClientMessage::Event(ClientEvent::Chat { text: text.into() })).unwrap();
        assert_eq!(words(&script(ADMIN_EVENT)), Words::Control);
        assert_eq!(words(&script("shop:buy")), Words::Control);
        assert_eq!(words(&script(NPC_ENGAGE_EVENT)), Words::Zone);
        assert_eq!(words(&script(VEHICLE_DAMAGE_EVENT)), Words::Zone);
        assert_eq!(words(&script(VEHICLE_MOVED_EVENT)), Words::Zone);
        assert_eq!(words(&chat("hello")), Words::Chat);
        assert_eq!(words(&chat("/resources")), Words::Control);
    }

    #[test]
    fn numbers_of_the_zones_add_up() {
        let mut sum = Value::Null;
        add_numbers(&mut sum, serde_json::json!({"a": 1, "b": {"c": 2.5}, "s": "x"}));
        add_numbers(&mut sum, serde_json::json!({"a": 4, "b": {"c": 1.0}, "s": "x"}));
        assert_eq!(sum, serde_json::json!({"a": 5, "b": {"c": 3.5}, "s": "x"}));
    }

    #[test]
    fn a_ban_outlives_a_restart() {
        let dir = std::env::temp_dir().join(format!("pnet-moderation-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = ControlConfig {
            moderation: Some(dir.join("moderation.json")),
            admins: " Alice ,bob".into(),
            ..Default::default()
        };
        let control = Control::new(config.clone()).unwrap();
        assert!(control.rights("ALICE", None) != 0 && control.rights("Bob", Some(3)) != 0 && control.rights("", None) == 0);
        control.change_policy(|policy| {
            policy.banned.insert("mallory".into());
        });
        assert!(Control::new(config.clone()).unwrap().policy().banned.contains("mallory"));
        std::fs::write(dir.join("moderation.json"), "{ half").unwrap();
        assert!(Control::new(config).is_err(), "a broken file must not lift the bans");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
