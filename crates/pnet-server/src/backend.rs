//! Game rules behind the Praetor transport.
//!
//! This is deliberately thin. The accounts, character store, moderation,
//! anti-cheat, vehicles, NPCs and snapshots are the same `Core` used by the
//! legacy GNS listener. Praetor only moves the encoded messages.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use pnet_core::game_backend::{AppFrame, GameBackend, JoinTicket, Near};
use pnet_core::proto10::StateFrame;
use pnet_core::proto11::{moved_window_ms, CellFrame};
use pnet_core::ticket;
use tracing::{info, warn};

use crate::auth::{AuthError, Identity, SessionCache};
use crate::identity;
use crate::extensions::mapkit::Spot;
use crate::extensions::{AdminPlayer, ExtConfig, Extensions, Out, World, WorldPlayer};
use crate::mods::ModManifest;
use crate::protocol::{
    ClientEvent, ClientMessage, ServerMessage, Vec3, VehicleSnapshot, WorldEvent, WorldSnapshot,
    DEFAULT_VOICE_RANGE_METRES,
};
use crate::state::{now_ms, Core, EventScope, Guest, JoinError, NamePolicy};

const MAX_WELCOME_BODY: usize = 880;
/// With a character database, the progression file is written with every fourth
/// round of saves: each two minutes.
const BACKUP_EVERY: u32 = 4;

/// The full game core, shared with the admin and account HTTP API.
pub struct PraetorBackend {
    /// The last protocol 11 world, to tell who moved since.
    cells: Mutex<Option<Arc<CellFrame>>>,
    in_cluster: bool,
    core: Arc<Mutex<Core>>,
    sessions: Option<Arc<Mutex<SessionCache>>>,
    /// The account service whose tickets count here.
    who: Option<Arc<identity::Service>>,
    /// Nobody plays here by name alone.
    require_account: bool,
    mod_welcome: Vec<String>,
    voice_range: f32,
    last_save_ms: Mutex<u64>,
    save_round: Mutex<u32>,
    /// The moderation file and what it holds.
    moderation: Mutex<Option<(PathBuf, NamePolicy)>>,
    /// The progression file is being written.
    saving: Arc<AtomicBool>,
    /// The `leonida:population` event last sent: (when, a signature of who is on).
    population: Mutex<(u64, u64, Option<u64>)>,
    /// Protocol 9: appearance, player damage, Lua/JavaScript resources. Locked
    /// after the core, never before it.
    ext: Mutex<Extensions>,
    /// Frames made outside the tick (an admin action from the loopback API,
    /// such as a resource start): sent with the next tick.
    pending: Mutex<Vec<AppFrame>>,
}

/// The core as the extensions see it.
struct CoreWorld<'a>(&'a mut Core);

fn spot_of(id: u64, p: &crate::state::Player) -> Spot {
    Spot {
        id,
        position: p.position,
        velocity: p.velocity,
        yaw: p.yaw,
        vehicle: p.vehicle_id,
        seat: p.seat,
        dead: p.health <= 0.0,
    }
}

impl World for CoreWorld<'_> {
    fn players(&self) -> Vec<WorldPlayer> {
        self.0
            .players_view()
            .into_iter()
            .map(|p| WorldPlayer {
                id: p.id,
                name: p.name,
                account: p.account_id,
                admin: p.admin,
                rights: p.rights,
                position: p.position,
                health: p.health,
                flags: p.flags,
            })
            .collect()
    }

    fn player(&self, id: u64) -> Option<WorldPlayer> {
        self.0
            .snapshot_source()
            .players
            .get(&id)
            .map(|p| WorldPlayer {
                id,
                name: p.profile.name.clone(),
                account: p.account_id.unwrap_or(0),
                admin: self.0.player_rights(id) & crate::extensions::rights::IN_GAME != 0,
                rights: self.0.player_rights(id),
                position: p.position,
                health: p.health,
                flags: p.flags,
            })
            .or_else(|| {
                // A player of another zone who hit one of ours.
                self.0.guest().filter(|guest| guest.id == id).map(|guest| WorldPlayer {
                    id,
                    name: String::new(),
                    account: 0,
                    admin: false,
                    rights: 0,
                    position: guest.position,
                    health: guest.health,
                    flags: guest.flags,
                })
            })
    }

    fn spots(&self, each: &mut dyn FnMut(Spot)) {
        for (id, p) in self.0.snapshot_source().players {
            each(spot_of(*id, p));
        }
    }

    fn spot(&self, id: u64) -> Option<Spot> {
        let source = self.0.snapshot_source();
        let p = source.players.get(&id)?;
        Some(spot_of(id, p))
    }

    fn discard_vehicle(&mut self, player: u64, vehicle: u64) -> Result<(), &'static str> {
        self.0.discard_vehicle_at(player, vehicle, now_ms())
    }

    fn vehicle_damage(&mut self, player: u64, vehicle: u64, flags: u32, health: f32) -> Result<(), &'static str> {
        self.0.set_vehicle_damage_at(player, vehicle, flags, health, now_ms())
    }

    fn vehicle_moved(&mut self, player: u64, moved: &crate::extensions::EmptyMove) -> Result<(), &'static str> {
        self.0.move_empty_vehicle_at(player, moved, now_ms())
    }

    fn npc_engage(&mut self, player: u64, ids: &[u32]) -> Result<usize, &'static str> {
        self.0.npc_engage_at(player, ids, now_ms())
    }

    fn npc_owner(&self, id: u32) -> Option<u64> {
        self.0.npc_owner(id)
    }

    fn kick(&mut self, player: u64, reason: &str) {
        self.0.kick_with_reason(player, reason);
    }

    // ---- Admin menu (`leonida:admin`).

    fn admin_server_name(&self) -> String {
        self.0.server_name.clone()
    }

    fn admin_players(&self) -> Vec<AdminPlayer> {
        self.0
            .players_view()
            .into_iter()
            .map(|p| AdminPlayer {
                id: p.id,
                name: p.name,
                admin: p.admin,
                health: p.health,
                armor: p.armor,
                vehicle: p.vehicle_id,
                seat: p.seat,
                balance: p.balance,
            })
            .collect()
    }

    fn admin_ban(&mut self, player: u64) -> bool {
        self.0.admin_ban(player)
    }

    fn admin_expect_at(&mut self, player: u64, at: Vec3) {
        self.0.expect_at(player, at, now_ms());
    }

    fn admin_allow(&mut self, name: &str) -> bool {
        self.0.admin_allow(name)
    }

    fn admin_block(&mut self, name: &str) -> bool {
        self.0.admin_block(name)
    }

    fn admin_allowlist(&self) -> bool {
        self.0.allowlist_only()
    }

    fn admin_set_allowlist(&mut self, on: bool) {
        self.0.set_allowlist_only(on);
    }

    fn admin_world(&self) -> WorldSnapshot {
        self.0.world_snapshot()
    }

    fn admin_set_time(&mut self, hour: u32, minute: u32) -> bool {
        self.0.set_world_time(hour, minute)
    }

    fn admin_set_weather(&mut self, weather: u8) -> bool {
        self.0.set_world_weather(weather)
    }

    fn admin_held(&self) -> crate::extensions::WorldHold {
        self.0.world_held()
    }

    fn admin_hold(&mut self, hold: crate::extensions::WorldHold) -> bool {
        self.0.hold_world(hold);
        true
    }

    fn admin_vehicles(&self) -> Vec<VehicleSnapshot> {
        self.0.vehicle_snapshots()
    }

    fn admin_spawn_vehicle(&mut self, model: u64, at: Vec3) -> Option<VehicleSnapshot> {
        self.0.spawn_vehicle(model, at)
    }

    fn admin_spawn_vehicle_here(
        &mut self,
        by: u64,
        model: u64,
        at: Vec3,
        yaw: f32,
        keep: bool,
    ) -> Option<VehicleSnapshot> {
        self.0.admin_spawn_vehicle(by, model, at, yaw, keep, now_ms())
    }

    fn admin_tidy_vehicles(&mut self, by: u64) -> usize {
        self.0.admin_tidy_vehicles(by, now_ms())
    }

    fn admin_remove_vehicle(&mut self, vehicle: u64) -> bool {
        self.0.admin_remove_vehicle(vehicle, now_ms())
    }

    fn admin_grant(&mut self, player: u64, amount: i64) -> bool {
        self.0.economy_grant(player, amount)
    }

    fn admin_tick(&self) -> u64 {
        self.0.current_tick()
    }

    fn admin_npcs(&self) -> usize {
        self.0.npc_count()
    }

    fn admin_restart(&mut self) -> bool {
        // The menu's reply leaves with the next tick: ask for the restart a
        // moment later so the reply is on its way before the shard rebuilds.
        if crate::lifecycle::state() != crate::lifecycle::State::Running {
            return false;
        }
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(600));
            crate::lifecycle::request_restart();
        });
        true
    }

    fn admin_stop(&mut self) -> bool {
        if crate::lifecycle::state() != crate::lifecycle::State::Running {
            return false;
        }
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(600));
            crate::lifecycle::request_stop();
        });
        true
    }
}

/// Turns the extensions' output into reliable app frames.
fn out_frames(core: &Core, outs: Vec<Out>) -> Vec<AppFrame> {
    let mut frames = Vec::new();
    for out in outs {
        match out {
            Out::To(player, message) => {
                if let Some(data) = encode(message) {
                    frames.push(AppFrame::to(player, data, true));
                }
            }
            Out::All(message) => {
                if let Some(data) = encode(message) {
                    frames.push(AppFrame::broadcast(data, true));
                }
            }
            Out::Others(skip, message) => {
                if let Some(data) = encode(message) {
                    for player in core.players_view() {
                        if player.id != skip {
                            frames.push(AppFrame::to(player.id, data.clone(), true));
                        }
                    }
                }
            }
        }
    }
    frames
}

/// Joins done before the world is free for others again, so a batch does not
/// hold up the snapshots of the zone.
const JOINS_PER_LOCK: usize = 64;

impl PraetorBackend {
    /// `NpcSnapshot` messages for every player, or only for `only` (the
    /// protocol 9 sessions; protocol 10 ones get NPCs in their state frames).
    fn npc_batches(&self, only: Option<&HashSet<u64>>) -> Vec<AppFrame> {
        if only.is_some_and(|set| set.is_empty()) {
            return Vec::new();
        }
        let core = self.core.lock();
        let now = now_ms();
        let ids: Vec<u64> = match only {
            Some(set) => set.iter().copied().collect(),
            None => core.players_view().into_iter().map(|player| player.id).collect(),
        };
        let mut frames = Vec::new();
        for id in ids {
            let Some(batch) = core.npc_snapshot_for(id, now) else {
                continue;
            };
            if batch.npcs.is_empty() {
                continue;
            }
            if let Some(data) = encode(ServerMessage::NpcSnapshot(batch)) {
                frames.push(AppFrame::to(id, data, false));
            }
        }
        frames
    }

    pub fn new(
        core: Arc<Mutex<Core>>,
        sessions: Option<Arc<Mutex<SessionCache>>>,
        mods: &[ModManifest],
        voice_range: f32,
    ) -> Self {
        Self {
            cells: Mutex::new(None),
            in_cluster: false,
            core,
            sessions,
            who: None,
            require_account: false,
            mod_welcome: mods
                .iter()
                .filter_map(|manifest| manifest.welcome.clone())
                .collect(),
            voice_range: if voice_range.is_finite() {
                voice_range.clamp(0.0, 500.0)
            } else {
                DEFAULT_VOICE_RANGE_METRES
            },
            last_save_ms: Mutex::new(now_ms()),
            save_round: Mutex::new(0),
            moderation: Mutex::new(None),
            saving: Arc::new(AtomicBool::new(false)),
            population: Mutex::new((0, 0, None)),
            ext: Mutex::new(Extensions::new(ExtConfig::default())),
            pending: Mutex::new(Vec::new()),
        }
    }

    /// Tickets of this account service count, and whether everybody needs one.
    pub fn with_identity(mut self, who: Option<Arc<identity::Service>>, required: bool) -> Self {
        self.who = who;
        self.require_account = required;
        self
    }

    /// Appearance storage, resources and the damage rules of this shard.
    pub fn with_extensions(self, config: ExtConfig) -> Self {
        *self.ext.lock() = Extensions::new(config);
        self
    }

    /// Bans, blocks and the allowlist come from this file and go back to it.
    pub fn with_moderation(self, path: &Path) -> Result<Self, String> {
        let policy = NamePolicy::load(path)?;
        if !policy.banned.is_empty() || !policy.blocked.is_empty() {
            info!("moderation: {} banned and {} blocked name(s)", policy.banned.len(), policy.blocked.len());
        }
        self.core.lock().set_policy(policy.clone());
        *self.moderation.lock() = Some((path.to_path_buf(), policy));
        Ok(self)
    }

    /// Admins from the website: in force and in the file at once.
    pub fn change_admins(&self, change: &mut dyn FnMut(&mut std::collections::BTreeMap<String, crate::state::AdminEntry>)) {
        let mut core = self.core.lock();
        core.change_admins(|admins| change(admins));
        self.save_moderation(&core);
    }

    fn save_moderation(&self, core: &Core) {
        let mut moderation = self.moderation.lock();
        let Some((path, saved)) = moderation.as_mut() else {
            return;
        };
        if saved == core.policy() {
            return;
        }
        match core.policy().save(path) {
            Ok(()) => *saved = core.policy().clone(),
            Err(error) => warn!("moderation save failed: {error}"),
        }
    }

    /// Starts every resource in the resources folder. Nobody is in the world
    /// yet, so client scripts go to players as they join.
    pub fn start_resources(&self) {
        let mut core = self.core.lock();
        let mut ext = self.ext.lock();
        let _ = ext.start_resources(&mut CoreWorld(&mut core));
        info!("resources running: {}", ext.resource_names().join(", "));
    }

    /// Runs one admin operation from outside the game loop: the same checks
    /// and answers as the in-game admin menu. The caller (the loopback admin
    /// API) is already authenticated. Frames the operation makes (resource
    /// scripts to players) go out with the next tick.
    pub fn admin_op(&self, op: &str, args: &[serde_json::Value]) -> Result<serde_json::Value, String> {
        let mut core = self.core.lock();
        let mut ext = self.ext.lock();
        let mut outs = Vec::new();
        let result = ext.admin_execute(&mut CoreWorld(&mut core), 0, op, args, &mut outs);
        let frames = out_frames(&core, outs);
        if !frames.is_empty() {
            self.pending.lock().extend(frames);
        }
        result
    }

    #[cfg(test)]
    pub fn core(&self) -> &Mutex<Core> {
        &self.core
    }

    /// This is one zone of a cluster.
    pub fn in_cluster(mut self) -> Self {
        self.in_cluster = true;
        self
    }

    /// Movement of many players under one lock. Every other message goes
    /// through `message`.
    /// Also says how long the lock was held.
    pub fn apply_moves(&self, moves: &[(u64, ClientMessage)]) -> (Vec<AppFrame>, std::time::Duration) {
        let mut core = self.core.lock();
        let started = std::time::Instant::now();
        for (player_id, message) in moves {
            match message {
                ClientMessage::Player(input) => {
                    core.apply_player_input(*player_id, input.clone());
                }
                ClientMessage::Vehicle(input) => {
                    core.apply_vehicle_input(*player_id, input.clone());
                }
                _ => {}
            }
        }
        (drain_events(&mut core), started.elapsed())
    }

    /// A message from a player who is in another zone about a player of this
    /// one. Only a hit can cross a border like that; everything else belongs to
    /// the sender's own zone.
    pub fn guest_message(&self, guest: Guest, data: &[u8]) -> Vec<AppFrame> {
        let Ok(message @ ClientMessage::Damage(_)) = bincode::deserialize::<ClientMessage>(data) else {
            return Vec::new();
        };
        let mut core = self.core.lock();
        core.set_guest(Some(guest));
        let (_, outs) = self
            .ext
            .lock()
            .on_message(&mut CoreWorld(&mut core), guest.id, &message);
        core.set_guest(None);
        out_frames(&core, outs)
    }

    /// Running resources and the resources on disk that can be started.
    pub fn resource_lists(&self) -> (Vec<String>, Vec<String>) {
        self.ext.lock().resource_lists()
    }

    /// Save online characters and progression before the process exits.
    pub fn shutdown(&self) {
        let mut core = self.core.lock();
        if let Err(error) = core.save_progression() {
            warn!("progression save failed at shutdown: {error}");
        }
        core.save_characters();
        self.save_moderation(&core);
        core.shutdown_character_store();
        info!("character store drained for shutdown");
        self.ext.lock().shutdown(&mut CoreWorld(&mut core));
    }

    /// Saves the progression file on its own thread. Skipped while the last
    /// save is still running.
    fn save_progression_later(&self, core: &mut Core) {
        if self.saving.swap(true, Ordering::AcqRel) {
            return;
        }
        let Some(save) = core.progression_changes() else {
            self.saving.store(false, Ordering::Release);
            return;
        };
        let (core, saving) = (self.core.clone(), self.saving.clone());
        let started = std::thread::Builder::new()
            .name("progression".into())
            .spawn(move || {
                match save.write() {
                    Ok(newer) => core.lock().adopt_progress(newer),
                    Err(error) => warn!("progression save failed: {error}"),
                }
                saving.store(false, Ordering::Release);
            });
        if let Err(error) = started {
            self.saving.store(false, Ordering::Release);
            warn!("progression save failed: {error}");
        }
    }

    /// Who sends this join: from a ticket of the account service, from a session in the database (launchers before 0.5.0), or
    /// nobody, where a name is enough.
    fn account(&self, token: &str) -> Result<Option<Identity>, String> {
        let token = token.trim();
        if self.in_cluster {
            if let Some(identity) = identity::vouched(token) {
                return Ok(Some(identity));
            }
        }
        if ticket::is_ticket(token) {
            if let Some(identity) = self.who.as_ref().map(|who| who.check(token)).transpose()?.flatten() {
                return Ok(Some(identity));
            }
        } else if let (Some(cache), false) = (&self.sessions, token.is_empty()) {
            return cache.lock().verify(token).map(Some).map_err(|error| error.message());
        }
        if self.sessions.is_some() || self.require_account {
            return Err(identity::SIGN_IN.into());
        }
        Ok(None)
    }

    /// Several joins with the world locked once (a zone's `JoinBatch`): with
    /// one lock per join each of them waited behind the messages of everybody
    /// who is already in, 0.6 ms a join when thousands arrive at once.
    /// An item is a name, a token, and whether the gateway knows somebody who plays under this name.
    pub fn join_many(&self, items: &[(String, String, bool)]) -> Vec<Result<JoinTicket, String>> {
        let accounts: Vec<_> = items.iter().map(|(_, token, _)| self.account(token)).collect();
        let mut out = Vec::with_capacity(items.len());
        let mut left = items.iter().zip(accounts).peekable();
        while left.peek().is_some() {
            let mut core = self.core.lock();
            for ((name, _, taken), account) in left.by_ref().take(JOINS_PER_LOCK) {
                out.push(account.and_then(|account| self.join_with(&mut core, account, name, *taken)));
            }
        }
        out
    }

    fn join_with(&self, core: &mut Core, account: Option<Identity>, name: &str, taken: bool) -> Result<JoinTicket, String> {
        let (player_id, profile, other_name) = core
            .join_as(name, account.as_ref(), taken)
            .map_err(|error| error.to_string())?;
        let welcome = core
            .welcome(player_id)
            .and_then(fit_welcome)
            .ok_or_else(|| "could not build Welcome".to_string())?;
        let mut frames = Vec::new();
        let greeting = self.mod_welcome.iter().map(|text| WorldEvent::Announcement { text: text.clone() });
        // A line of the chat, which games before 0.6.1 show on the screen as well: they keep an announcement for whoever opens the chat.
        let name = other_name.map(|name| WorldEvent::Chat { from: 0, name: "SERVER".into(), text: name.to_string() });
        for event in greeting.chain(name) {
            if let Some(data) = encode(ServerMessage::Event(event)) {
                frames.push(AppFrame::to(player_id, data, true));
            }
        }
        frames.extend(drain_events(core));
        let outs = self
            .ext
            .lock()
            .on_join(&mut CoreWorld(core), player_id, &profile.name);
        frames.extend(out_frames(core, outs));
        info!(player = player_id, "player joined as {}", profile.name);
        Ok(JoinTicket {
            player_id,
            name: profile.name,
            welcome,
            frames,
        })
    }
}

impl GameBackend for PraetorBackend {
    fn join_retry_ms(&self, reason: &str) -> u64 {
        // This server hears within two seconds (shard_sync.rs) that a player
        // left the other server, or that he signed in through it.
        if reason == JoinError::OnAnotherServer.to_string() {
            8_000
        } else if reason == AuthError::InvalidToken.message() {
            3_000
        } else if reason == identity::KEYS_COMING {
            10_000
        } else {
            0
        }
    }

    fn join(&self, _slot: u32, name: &str, token: &str) -> Result<JoinTicket, String> {
        let account = self.account(token)?;
        self.join_with(&mut self.core.lock(), account, name, false)
    }

    fn leave(&self, player_id: u64) -> Vec<AppFrame> {
        self.leave_many(&[player_id])
    }

    fn leave_many(&self, player_ids: &[u64]) -> Vec<AppFrame> {
        let mut core = self.core.lock();
        core.leave_many(player_ids);
        let mut frames = drain_events(&mut core);
        let mut ext = self.ext.lock();
        for player_id in player_ids {
            let outs = ext.on_leave(&mut CoreWorld(&mut core), *player_id);
            if !outs.is_empty() {
                frames.extend(out_frames(&core, outs));
            }
        }
        frames
    }

    fn message(&self, player_id: u64, data: &[u8]) -> Vec<AppFrame> {
        let Ok(message) = bincode::deserialize::<ClientMessage>(data) else {
            return Vec::new();
        };
        let mut core = self.core.lock();
        let mut frames = Vec::new();
        let (handled, outs) = self
            .ext
            .lock()
            .on_message(&mut CoreWorld(&mut core), player_id, &message);
        frames.extend(out_frames(&core, outs));
        if handled {
            frames.extend(drain_events(&mut core));
            return frames;
        }
        match message {
            ClientMessage::Player(input) => {
                core.apply_player_input(player_id, input);
            }
            ClientMessage::Vehicle(input) => {
                core.apply_vehicle_input(player_id, input);
            }
            ClientMessage::Event(event) => {
                if let ClientEvent::Ping { client_time_ms } = event {
                    frames.push(AppFrame::to(
                        player_id,
                        encode(ServerMessage::Pong {
                            client_time_ms,
                            server_time_ms: now_ms(),
                        })
                        .unwrap_or_default(),
                        true,
                    ));
                } else {
                    let outcome = core.client_event(player_id, event);
                    for event in outcome.reply {
                        if let Some(data) = encode(ServerMessage::Event(event)) {
                            frames.push(AppFrame::to(player_id, data, true));
                        }
                    }
                    for event in outcome.broadcast {
                        event_frames(&core, event, &mut frames);
                    }
                }
            }
            ClientMessage::NpcClaim(claims) => {
                if !claims.is_empty() && claims.len() <= 256 {
                    let replies = core.npc_claim_at(player_id, &claims, now_ms());
                    if let Some(data) = encode(ServerMessage::NpcClaimed(replies)) {
                        frames.push(AppFrame::to(player_id, data, true));
                    }
                }
            }
            ClientMessage::NpcStates(batch) => {
                if batch.states.len() <= 512 {
                    core.npc_states_at(player_id, &batch, now_ms());
                }
            }
            ClientMessage::NpcGone { ids } => {
                if let Some(event) = core.npc_gone(player_id, &ids) {
                    if let Some(data) = encode(ServerMessage::Event(event)) {
                        frames.push(AppFrame::broadcast(data, true));
                    }
                }
            }
            ClientMessage::VoicePacket { sequence, opus } => {
                if !opus.is_empty() && opus.len() <= crate::protocol::VOICE_MAX_PACKET_BYTES {
                    let targets = core.voice_targets(player_id, self.voice_range);
                    if let Some(data) = encode(ServerMessage::VoicePacket {
                        player_id,
                        sequence,
                        opus,
                    }) {
                        for target in targets {
                            frames.push(AppFrame::to(target, data.clone(), false));
                        }
                    }
                }
            }
            ClientMessage::Hello { .. } | ClientMessage::VoicePcm { .. } => {}
            // Handled by the extensions above.
            ClientMessage::SetAppearance(_)
            | ClientMessage::Damage(_)
            | ClientMessage::ScriptEvent { .. } => {}
        }
        frames.extend(drain_events(&mut core));
        frames
    }

    fn welcome(&self, player_id: u64) -> Option<Vec<u8>> {
        self.core.lock().welcome(player_id).and_then(fit_welcome)
    }

    fn snapshot(&self, player_id: u64) -> Option<Vec<u8>> {
        let core = self.core.lock();
        encode(ServerMessage::Snapshot(core.snapshot_for(player_id)?))
    }

    fn snapshot_frame(&self) -> Option<Arc<StateFrame>> {
        // The core is locked for the copy only. Quantising, sorting and the
        // grid run after it is free again.
        let raw = self.core.lock().raw_state();
        Some(Arc::new(StateFrame::build(raw)))
    }

    fn cell_frame(&self) -> Option<Arc<CellFrame>> {
        let raw = self.core.lock().raw_state();
        let mut before = self.cells.lock();
        // One process has two stages: 60 snapshots a second, and 20 or more.
        let frame = Arc::new(CellFrame::from_raw(raw, 1, before.as_deref(), moved_window_ms(50, 0, 25)));
        *before = Some(frame.clone());
        Some(frame)
    }

    fn tick(&self) -> Vec<AppFrame> {
        let mut frames = std::mem::take(&mut *self.pending.lock());
        let mut core = self.core.lock();
        core.tick();
        let mut events = drain_events(&mut core);
        frames.append(&mut events);
        let outs = self.ext.lock().tick(&mut CoreWorld(&mut core));
        frames.extend(out_frames(&core, outs));
        for (player_id, reason) in core.take_kicks() {
            if let Some(data) = encode(ServerMessage::Kick {
                reason: reason.chars().take(200).collect(),
            }) {
                frames.push(AppFrame::kick(player_id, data));
            }
            core.leave(player_id);
        }
        let now = now_ms();
        // In a cluster the gateway tells the games how many are online.
        if !self.in_cluster {
            if let Some(frame) = self.population_frame(&core, now) {
                frames.push(frame);
            }
        }
        let mut last = self.last_save_ms.lock();
        if now.saturating_sub(*last) >= 30_000 {
            *last = now;
            core.save_characters();
            self.save_moderation(&core);
            // With a character database the file is a backup.
            let mut round = self.save_round.lock();
            *round += 1;
            let every = if core.accounts_enabled() { BACKUP_EVERY } else { 1 };
            if *round % every == 0 {
                self.save_progression_later(&mut core);
            }
        }
        frames
    }

    fn periodic(&self) -> Vec<AppFrame> {
        self.npc_batches(None)
    }

    fn periodic_for(&self, players: &HashSet<u64>) -> Vec<AppFrame> {
        self.npc_batches(Some(players))
    }

    fn label(&self) -> &'static str {
        "game"
    }
}

fn encode(message: ServerMessage) -> Option<Vec<u8>> {
    bincode::serialize(&message).ok()
}

/// Whether a client message is a movement sample: on foot or at the wheel, the
/// second and third kind of `ClientMessage`.
pub fn is_move(data: &[u8]) -> bool {
    matches!(data, [1 | 2, 0, 0, 0, ..])
}

/// `leonida:population` goes as one reliable message, which must fit one datagram (900 bytes of body): the names
/// are listed only while the whole list fits this budget, the count always goes.
pub const POPULATION_LIST_BYTES: usize = 700;
/// At most one `leonida:population` a second, and one at least every 30 s.
const POPULATION_MIN_MS: u64 = 1_000;
const POPULATION_REFRESH_MS: u64 = 30_000;
/// So long after a change the list goes out once more.
const POPULATION_AGAIN_MS: u64 = 2_500;

fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `{"players":N,"list":[[id,"name"],...]}`: everyone on the server, for the console and the chat panel (0.10.5).
/// The list is left out when it does not fit POPULATION_LIST_BYTES; a game then counts on N alone.
pub fn population_payload(roster: &[(u64, String)]) -> String {
    let mut list = String::from(",\"list\":[");
    for (i, (id, name)) in roster.iter().enumerate() {
        if i > 0 {
            list.push(',');
        }
        list.push_str(&format!("[{},{}]", id, json_string(name)));
        if list.len() > POPULATION_LIST_BYTES {
            break;
        }
    }
    list.push(']');
    let mut out = format!("{{\"players\":{}", roster.len());
    if list.len() <= POPULATION_LIST_BYTES {
        out.push_str(&list);
    }
    out.push('}');
    out
}

impl PraetorBackend {
    /// Snapshots carry only the players within each game's view radius, so the games could not tell how many people
    /// were on the server (0.10.4 consoles said "1 player" with a friend across the map). Tell every game, as a
    /// script event: when someone joins or leaves (at most once a second), once more a little later for whoever was still
    /// on his way in, and every 30 s. Games before 0.10.5 hand it to their client scripts, which have no handler for it.
    fn population_frame(&self, core: &Core, now: u64) -> Option<AppFrame> {
        let mut last = self.population.lock();
        if now.saturating_sub(last.0) < POPULATION_MIN_MS {
            return None;
        }
        let roster = core.roster();
        let mut signature: u64 = 0xcbf2_9ce4_8422_2325 ^ roster.len() as u64;
        for (id, _) in &roster {
            signature = (signature ^ id).wrapping_mul(0x0000_0100_0000_01b3);
        }
        let again = signature == last.1;
        if again
            && now.saturating_sub(last.0) < POPULATION_REFRESH_MS
            && last.2.is_none_or(|changed| now.saturating_sub(changed) < POPULATION_AGAIN_MS)
        {
            return None;
        }
        *last = (now, signature, (!again).then_some(now));
        if roster.is_empty() {
            return None;
        }
        if !again {
            info!(players = roster.len(), "population sent to every game");
        }
        encode(ServerMessage::ScriptEvent {
            name: "leonida:population".into(),
            payload: population_payload(&roster),
        })
        .map(|data| AppFrame::broadcast(data, true))
    }
}

/// Keep Welcome to one Praetor reliable frame. Snapshots carry the full player
/// and vehicle view, so this convenience list may be cut: vehicles come first,
/// then as many players as still fit.
pub(crate) fn fit_welcome(mut message: ServerMessage) -> Option<Vec<u8>> {
    let ServerMessage::Welcome {
        peers, vehicles, ..
    } = &mut message
    else {
        return None;
    };
    let (all_peers, all_vehicles) = (std::mem::take(peers), std::mem::take(vehicles));
    // Adding up the sizes once. Building the whole message again for every
    // entry too many made one join on a full server take milliseconds.
    let empty = bincode::serialized_size(&message).ok()? as usize;
    let mut room = MAX_WELCOME_BODY.checked_sub(empty)?;
    let kept_vehicles = take_fitting(all_vehicles.iter(), &mut room);
    let kept_peers = if kept_vehicles == all_vehicles.len() {
        take_fitting(all_peers.iter(), &mut room)
    } else {
        0
    };
    if let ServerMessage::Welcome {
        peers, vehicles, ..
    } = &mut message
    {
        *vehicles = all_vehicles.into_iter().take(kept_vehicles).collect();
        *peers = all_peers.into_iter().take(kept_peers).collect();
    }
    bincode::serialize(&message).ok()
}

/// How many items from the front fit into `room` bytes.
fn take_fitting<'a, T: serde::Serialize + 'a>(
    items: impl Iterator<Item = &'a T>,
    room: &mut usize,
) -> usize {
    let mut kept = 0;
    for item in items {
        match bincode::serialized_size(item) {
            Ok(size) if size as usize <= *room => {
                *room -= size as usize;
                kept += 1;
            }
            _ => break,
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{SessionCache, SessionInfo};
    use crate::protocol::{
        ClientEvent, ClientMessage, NpcClaim, NpcState, NpcStateBatch, PlayerInput, ServerMessage,
        Vec3, WorldEvent, NPC_KIND_PED, NPC_OK,
    };
    use pnet_core::game_backend::GameBackend;

    fn backend() -> PraetorBackend {
        let core = Arc::new(Mutex::new(Core::new("Test", 0)));
        PraetorBackend::new(core, None, &[], 60.0)
    }

    fn frames_for(frames: &[AppFrame], player: u64) -> Vec<ServerMessage> {
        frames
            .iter()
            .filter(|frame| frame.target.is_none() || frame.target == Some(player))
            .filter_map(|frame| bincode::deserialize::<ServerMessage>(&frame.data).ok())
            .collect()
    }

    fn walk(backend: &PraetorBackend, player: u64, x: f32) {
        let input = ClientMessage::Player(PlayerInput {
            seq: 1,
            position: Vec3::new(x, 0.0, 0.0),
            velocity: Vec3::default(),
            yaw: 0.0,
            pitch: 0.0,
            health: 200.0,
            armor: 0.0,
            weapon: 0,
            flags: 1,
            vehicle_id: 0,
            seat: 0,
            character_hash: 0,
            model: 9,
        });
        backend.message(player, &bincode::serialize(&input).unwrap());
    }

    /// What scripts send on a join or a client event comes with a later tick.
    fn tick_until(backend: &PraetorBackend, player: u64, done: impl Fn(&ServerMessage) -> bool) {
        for _ in 0..1_000 {
            if frames_for(&backend.tick(), player).iter().any(&done) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("the scripts' answer did not come");
    }

    #[test]
    fn protocol_9_appearance_damage_and_scripts_through_the_live_backend() {
        use crate::protocol::{Appearance, DamageReport};
        let dir = std::env::temp_dir().join(format!("pnet-v9-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let res = dir.join("resources").join("demo");
        std::fs::create_dir_all(&res).unwrap();
        std::fs::write(
            res.join("resource.json"),
            r#"{"server_scripts": ["s.lua", "s.js"], "client_scripts": ["c.js"]}"#,
        )
        .unwrap();
        std::fs::write(
            res.join("s.lua"),
            r#"onNet("ping", function(source, n) emitClient("pong", source, n * 2) end)
               on("playerJoined", function(id, name) sendChat(-1, "welcome " .. name) end)"#,
        )
        .unwrap();
        std::fs::write(res.join("s.js"), r#"registerCommand("where", (src) => { const p = getPlayerPosition(src); sendChat(src, "x=" + p.x); });"#).unwrap();
        std::fs::write(res.join("c.js"), "onNet('pong', (n) => emitServer('thanks', n));").unwrap();

        let core = Arc::new(Mutex::new(Core::new("Test", 0)));
        let backend = PraetorBackend::new(core, None, &[], 60.0).with_extensions(ExtConfig {
            appearance_store: Some(dir.join("appearances.json")),
            resources_dir: Some(dir.join("resources")),
            resource_data_dir: Some(dir.join("data")),
            pvp: true,
            looks_by_interest: false,
            audit_log: None,
            map: Default::default(),
            multimap: Default::default(),
            hot_reload: false,
        });
        backend.start_resources();
        let alpha = backend.join(0, "Alpha", "").expect("alpha");
        let alpha_frames = frames_for(&alpha.frames, alpha.player_id);
        assert!(alpha_frames.iter().any(|m| matches!(m, ServerMessage::ResourceStart { name, .. } if name == "demo")));
        assert!(alpha_frames.iter().any(|m| matches!(m, ServerMessage::ResourceChunk { name, .. } if name == "demo")));
        tick_until(&backend, alpha.player_id, |m| {
            matches!(m, ServerMessage::Event(WorldEvent::Chat { text, .. }) if text == "welcome Alpha")
        });
        walk(&backend, alpha.player_id, 10.0);

        // Alpha's look reaches Bravo when Bravo joins.
        let look = Appearance { model: 0x13bb_5f76_1689_9f6d, gender: 1, items: vec![1, 2, 3], revision: 1 };
        backend.message(alpha.player_id, &bincode::serialize(&ClientMessage::SetAppearance(look.clone())).unwrap());
        let bravo = backend.join(1, "Bravo", "").expect("bravo");
        let bravo_frames = frames_for(&bravo.frames, bravo.player_id);
        assert!(bravo_frames.iter().any(|m| matches!(m, ServerMessage::Appearance { player_id, appearance } if *player_id == alpha.player_id && *appearance == look)));
        walk(&backend, bravo.player_id, 13.0);

        // Alpha shoots Bravo: Bravo is told, Alpha gets the result.
        let shot = ClientMessage::Damage(DamageReport {
            target: bravo.player_id,
            weapon: 7,
            amount: 25.0,
            bone: 1,
            melee: false,
            from: Vec3::new(10.0, 0.0, 0.0),
            at: Vec3::new(13.0, 0.0, 0.0),
        });
        let frames = backend.message(alpha.player_id, &bincode::serialize(&shot).unwrap());
        assert!(frames_for(&frames, bravo.player_id)
            .iter()
            .any(|m| matches!(m, ServerMessage::Damaged { attacker, amount, .. } if *attacker == alpha.player_id && *amount == 25.0)));
        assert!(frames_for(&frames, alpha.player_id)
            .iter()
            .any(|m| matches!(m, ServerMessage::DamageResult { accepted: true, .. })));

        // A client net event reaches the server script and its answer comes back.
        let ping = ClientMessage::ScriptEvent { name: "ping".into(), payload: "[21]".into() };
        backend.message(bravo.player_id, &bincode::serialize(&ping).unwrap());
        tick_until(&backend, bravo.player_id, |m| {
            matches!(m, ServerMessage::ScriptEvent { name, payload } if name == "pong" && payload == "[42]")
        });
        // A JavaScript command reads the core's position.
        let chat = ClientMessage::Event(ClientEvent::Chat { text: "/where".into() });
        let frames = backend.message(bravo.player_id, &bincode::serialize(&chat).unwrap());
        assert!(frames_for(&frames, bravo.player_id)
            .iter()
            .any(|m| matches!(m, ServerMessage::Event(WorldEvent::Chat { text, .. }) if text == "x=13")));
        backend.shutdown();
        assert!(dir.join("appearances.json").is_file());
    }

    /// What a protocol 10 client reconstructs from this backend's state frame.
    fn through_state_wire(
        backend: &PraetorBackend,
        player: u64,
    ) -> (
        pnet_core::game_protocol::ServerSnapshot,
        pnet_core::game_protocol::NpcSnapshotBatch,
    ) {
        use pnet_core::proto10::{Scratch, StateDecoder, StateEncoder, StateLimits};
        let frame = backend.snapshot_frame().expect("frame");
        let mut body = Vec::new();
        StateEncoder::default()
            .encode(
                &frame,
                1,
                player,
                &StateLimits::default(),
                0,
                50,
                &mut Scratch::default(),
                &mut body,
            )
            .expect("player is in the frame");
        let mut decoder = StateDecoder::default();
        assert!(decoder.receive(&body, 0).applied);
        let state = decoder.latest().unwrap();
        (state.to_snapshot(), state.to_npc_batch())
    }

    #[test]
    fn state_frame_matches_the_protocol_9_snapshot_field_for_field() {
        use crate::protocol::{Quat, VehicleInput, NPC_KIND_VEHICLE};
        let backend = backend();
        let send = |player: u64, message: ClientMessage| {
            frames_for(
                &backend.message(player, &bincode::serialize(&message).unwrap()),
                player,
            )
        };
        let players: Vec<u64> = (0..6)
            .map(|slot| {
                backend
                    .join(slot, &format!("Player {slot}"), "")
                    .unwrap()
                    .player_id
            })
            .collect();
        for (at, player) in players.iter().enumerate() {
            let at = at as f32;
            send(
                *player,
                ClientMessage::Player(PlayerInput {
                    seq: 40 + at as u32,
                    // The last one stands out of everybody's interest radius.
                    position: Vec3::new(
                        if at == 5.0 { 900.0 } else { 100.0 + at * 4.13 },
                        50.0,
                        20.0,
                    ),
                    velocity: Vec3::new(1.5, -0.25, 0.0),
                    yaw: -2.5 + at,
                    pitch: 0.3,
                    health: 150.5,
                    armor: 33.0,
                    weapon: 12,
                    flags: crate::protocol::FLAG_ON_FOOT | crate::protocol::FLAG_AIMING,
                    vehicle_id: 0,
                    seat: 0,
                    character_hash: 0xabc0 + at as u32,
                    model: 0x13bb_5f76_1689_9f6d,
                }),
            );
        }
        // Player 1 drives a claimed car, player 2 rides in it.
        let claimed = send(
            players[0],
            ClientMessage::Event(ClientEvent::ClaimVehicle {
                claim: 9,
                model: 0x65a4_6d35_b8a9_cfad,
                position: Vec3::new(101.0, 50.0, 20.0),
                rotation: Quat::IDENTITY,
                seat: 0,
                npc: 0,
            }),
        );
        let vehicle_id = claimed
            .iter()
            .find_map(|message| match message {
                ServerMessage::Event(WorldEvent::VehicleClaimed { vehicle_id, .. }) => {
                    Some(*vehicle_id)
                }
                _ => None,
            })
            .expect("claimed");
        send(
            players[1],
            ClientMessage::Event(ClientEvent::EnterVehicle {
                vehicle_id,
                seat: 1,
            }),
        );
        send(
            players[0],
            ClientMessage::Vehicle(VehicleInput {
                seq: 3,
                vehicle_id,
                position: Vec3::new(101.5, 50.5, 20.0),
                // 73.7 degrees the way the adapter sends it: 1.287 radians taken for degrees.
                rotation: Quat {
                    x: 0.0,
                    y: 8.7e-6,
                    z: 0.011_230,
                    w: 0.999_937,
                },
                velocity: Vec3::new(4.0, 0.0, 0.0),
                health: 912.25,
                doors: 5,
                honk: true,
                engine: true,
                flags: 0x8100_0003,
            }),
        );
        // A parked server vehicle that never got an update.
        backend
            .core
            .lock()
            .spawn_vehicle(0x77, Vec3::new(110.0, 60.0, 20.0));
        let npc = |key, kind, x| NpcClaim {
            key,
            kind,
            model: 0x1000 + key as u64,
            position: Vec3::new(x, 70.0, 20.0),
            yaw: 1.0,
            vehicle_key: 0,
            seat: 0,
        };
        send(
            players[2],
            ClientMessage::NpcClaim(vec![
                npc(1, NPC_KIND_PED, 105.0),
                npc(2, NPC_KIND_VEHICLE, 120.0),
                NpcClaim {
                    vehicle_key: 2,
                    ..npc(3, NPC_KIND_PED, 120.0)
                },
            ]),
        );

        let near = |a: f32, b: f32, limit: f32| (a - b).abs() <= limit;
        for player in &players {
            let old = match bincode::deserialize(&backend.snapshot(*player).unwrap()).unwrap() {
                ServerMessage::Snapshot(snapshot) => snapshot,
                _ => panic!("expected Snapshot"),
            };
            let (new, npcs) = through_state_wire(&backend, *player);
            assert_eq!(new.tick, old.tick);
            assert_eq!(
                (
                    new.world.clock_seconds,
                    new.world.day,
                    new.world.weather,
                    new.world.revision
                ),
                (
                    old.world.clock_seconds,
                    old.world.day,
                    old.world.weather,
                    old.world.revision
                )
            );
            let mut want = old.players;
            want.sort_by_key(|p| p.id);
            assert_eq!(new.players.len(), want.len(), "player {player}");
            for (got, want) in new.players.iter().zip(&want) {
                assert_eq!(
                    (got.id, &got.name, got.weapon, got.flags, got.vehicle_id, got.seat),
                    (want.id, &want.name, want.weapon, want.flags, want.vehicle_id, want.seat)
                );
                assert_eq!(
                    (got.seq, got.character_hash, got.model, got.level, got.xp),
                    (want.seq, want.character_hash, want.model, want.level, want.xp)
                );
                assert_eq!((got.health, got.armor), (want.health, want.armor));
                assert!(near(got.position.x, want.position.x, 0.011));
                assert!(near(got.position.y, want.position.y, 0.011));
                assert!(near(got.position.z, want.position.z, 0.011));
                assert!(near(got.velocity.x, want.velocity.x, 0.0051));
                assert!(near(got.velocity.y, want.velocity.y, 0.0051));
                assert!(near(got.yaw, want.yaw, 1e-3) && near(got.pitch, want.pitch, 1e-3));
                // Built a moment apart from the old snapshot.
                assert!(got.age_ms.abs_diff(want.age_ms) < 1_000);
            }
            let mut want = old.vehicles;
            want.sort_by_key(|v| v.id);
            assert_eq!(new.vehicles.len(), want.len(), "player {player}");
            for (got, want) in new.vehicles.iter().zip(&want) {
                assert_eq!(
                    (got.id, got.model, got.health, got.doors, got.honk, got.engine),
                    (want.id, want.model, want.health, want.doors, want.honk, want.engine)
                );
                assert_eq!(
                    (got.flags, got.driver, got.owner, got.seq),
                    (want.flags, want.driver, want.owner, want.seq)
                );
                let seats = |list: Vec<(u8, u64)>| {
                    let mut list = list;
                    list.sort_unstable();
                    list
                };
                assert_eq!(
                    seats(got.occupants.iter().map(|o| (o.seat, o.player)).collect()),
                    seats(want.occupants.iter().map(|o| (o.seat, o.player)).collect())
                );
                assert_eq!(got.age_ms == u16::MAX, want.age_ms == u16::MAX);
                assert!(near(got.position.x, want.position.x, 0.011));
                // Half a degree of the real heading.
                assert!(near(got.rotation.z, want.rotation.z, 8.0e-5));
            }
            let old_batch = backend.core.lock().npc_snapshot_for(*player, now_ms()).unwrap();
            let mut want = old_batch.npcs;
            want.sort_by_key(|n| n.id);
            assert_eq!(npcs.npcs.len(), want.len(), "player {player}");
            for (got, want) in npcs.npcs.iter().zip(&want) {
                assert_eq!(
                    (got.id, got.kind, got.model, got.owner, got.flags, got.vehicle, got.seat),
                    (want.id, want.kind, want.model, want.owner, want.flags, want.vehicle, want.seat)
                );
                assert!(near(got.position.x, want.position.x, 0.011));
                assert!(near(got.yaw, want.yaw, 1e-3));
            }
            assert!(near(npcs.ped_density, old_batch.ped_density, 1e-5));
            assert!(near(npcs.vehicle_density, old_batch.vehicle_density, 1e-5));
        }
        // The fixture really covers the interesting cases.
        let (seen, batch) = through_state_wire(&backend, players[1]);
        assert_eq!((seen.players.len(), seen.vehicles.len()), (5, 2));
        assert_eq!(batch.npcs.len(), 3);
        assert_eq!(through_state_wire(&backend, players[2]).1.npcs.len(), 0);
        assert_eq!(through_state_wire(&backend, players[5]).0.players.len(), 1);
    }

    #[test]
    fn state_frames_share_player_names() {
        let backend = backend();
        backend.join(0, "Alice", "").unwrap();
        let a = backend.snapshot_frame().unwrap();
        let b = backend.snapshot_frame().unwrap();
        assert!(Arc::ptr_eq(&a.players[0].name, &b.players[0].name));
        backend.leave(1);
        assert!(backend.snapshot_frame().unwrap().players.is_empty());
    }

    #[test]
    fn every_game_learns_how_many_players_are_on_the_server() {
        let backend = backend();
        let alice = backend.join(0, "Alice", "").expect("join").player_id;
        let bob = backend.join(1, "Bob \"B\"", "").expect("join").player_id;
        // The first tick tells everyone: two players, both by name (a quote in a name stays valid JSON).
        let frames = backend.tick();
        for player in [alice, bob] {
            let got = frames_for(&frames, player).into_iter().find_map(|m| match m {
                ServerMessage::ScriptEvent { name, payload } if name == "leonida:population" => Some(payload),
                _ => None,
            });
            assert_eq!(
                got.as_deref(),
                Some(format!("{{\"players\":2,\"list\":[[{alice},\"Alice\"],[{bob},\"Bob \\\"B\\\"\"]]}}").as_str()),
                "player {player}"
            );
        }
        // Nothing changed: no second one within the 30 s refresh.
        std::thread::sleep(std::time::Duration::from_millis(1_100));
        assert!(!frames_for(&backend.tick(), alice).iter().any(|m| matches!(m, ServerMessage::ScriptEvent { name, .. } if name == "leonida:population")));
        // Bob leaves: Alice hears it at the next tick a second on.
        backend.leave(bob);
        let frames = backend.tick();
        let got = frames_for(&frames, alice).into_iter().find_map(|m| match m {
            ServerMessage::ScriptEvent { name, payload } if name == "leonida:population" => Some(payload),
            _ => None,
        });
        assert_eq!(got, Some(format!("{{\"players\":1,\"list\":[[{alice},\"Alice\"]]}}")));
        // A crowded server sends the count alone, in one datagram.
        let many: Vec<(u64, String)> = (1..=300).map(|i| (i, format!("Player{i:04}"))).collect();
        let payload = population_payload(&many);
        assert_eq!(payload, "{\"players\":300}");
    }

    #[test]
    fn join_chat_snapshot_and_kick_stay_on_the_core() {
        let backend = backend();
        let ticket = backend.join(0, "Alice", "").expect("join");
        assert_eq!(ticket.player_id, 1);
        let welcome: ServerMessage = bincode::deserialize(&ticket.welcome).expect("welcome");
        match welcome {
            ServerMessage::Welcome { player_id, .. } => assert_eq!(player_id, 1),
            _ => panic!("expected Welcome"),
        }

        let input = ClientMessage::Player(PlayerInput {
            seq: 1,
            position: Vec3::new(10.0, 20.0, 0.0),
            velocity: Vec3::default(),
            yaw: 0.0,
            pitch: 0.0,
            health: 100.0,
            armor: 0.0,
            weapon: 0,
            flags: 1,
            vehicle_id: 0,
            seat: 0,
            character_hash: 7,
            model: 9,
        });
        backend.message(1, &bincode::serialize(&input).unwrap());
        let snapshot: ServerMessage =
            bincode::deserialize(&backend.snapshot(1).expect("snapshot")).expect("snapshot decode");
        match snapshot {
            ServerMessage::Snapshot(snapshot) => {
                let me = snapshot.players.iter().find(|p| p.id == 1).expect("self");
                assert_eq!((me.position.x, me.position.y), (10.0, 20.0));
                assert_eq!(me.character_hash, 7);
                assert_eq!(me.model, 9);
            }
            _ => panic!("expected Snapshot"),
        }

        let chat = ClientMessage::Event(ClientEvent::Chat {
            text: "hello".into(),
        });
        let frames = backend.message(1, &bincode::serialize(&chat).unwrap());
        assert!(frames.iter().any(|frame| {
            matches!(
                bincode::deserialize::<ServerMessage>(&frame.data),
                Ok(ServerMessage::Event(WorldEvent::Chat { text, .. })) if text == "hello"
            )
        }));

        backend.core.lock().admin_kick(1);
        let frames = backend.tick();
        assert!(frames.iter().any(|frame| {
            frame.close
                && frame.target == Some(1)
                && matches!(
                    bincode::deserialize::<ServerMessage>(&frame.data),
                    Ok(ServerMessage::Kick { .. })
                )
        }));
    }

    #[test]
    fn accounts_and_mod_welcome_use_the_same_backend() {
        let core = Arc::new(Mutex::new(Core::new("Test", 0)));
        core.lock().enable_test_accounts();
        let mut cache = SessionCache::default();
        let token = "a".repeat(64);
        cache.insert(&SessionInfo {
            account_id: 7,
            token: token.clone(),
            username: "alice".into(),
            display_name: "Alice".into(),
            expires_at_ms: now_ms() + 60_000,
        });
        let mods = vec![ModManifest {
            name: "welcome".into(),
            welcome: Some("Welcome to the test".into()),
            vehicles: Vec::new(),
        }];
        let backend = PraetorBackend::new(core, Some(Arc::new(Mutex::new(cache))), &mods, 60.0);

        assert!(backend.join(0, "Alice", "").is_err());
        let ticket = backend.join(0, "Alice", &token).expect("account join");
        assert_eq!(ticket.player_id, 1);
        assert!(ticket.frames.iter().any(|frame| {
            matches!(
                bincode::deserialize::<ServerMessage>(&frame.data),
                Ok(ServerMessage::Event(WorldEvent::Announcement { text }))
                    if text == "Welcome to the test"
            )
        }));
    }

    #[test]
    fn mod_vehicle_is_in_the_welcome() {
        let core = Arc::new(Mutex::new(Core::new("Test", 0)));
        let mods = vec![ModManifest {
            name: "cars".into(),
            welcome: None,
            vehicles: vec![crate::mods::ModVehicleSpawn {
                model: 0x65a4_6d35_b8a9_cfad,
                x: 1.0,
                y: 2.0,
                z: 0.0,
            }],
        }];
        apply_mod_vehicles(&core, &mods);
        let backend = PraetorBackend::new(core, None, &mods, 60.0);
        let ticket = backend.join(0, "Alice", "").expect("join");
        match bincode::deserialize::<ServerMessage>(&ticket.welcome).expect("welcome") {
            ServerMessage::Welcome { vehicles, .. } => {
                assert_eq!(vehicles.len(), 1);
                assert_eq!(vehicles[0].model, 0x65a4_6d35_b8a9_cfad);
            }
            _ => panic!("expected Welcome"),
        }
    }

    #[test]
    fn two_players_agree_on_shared_npc_state_through_live_backend() {
        let backend = backend();
        let alpha = backend.join(0, "Alpha", "").expect("alpha join");
        let bravo = backend.join(1, "Bravo", "").expect("bravo join");
        assert_eq!(alpha.player_id, 1);
        assert_eq!(bravo.player_id, 2);

        let input = |seq, x| {
            ClientMessage::Player(PlayerInput {
                seq,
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
                character_hash: 7,
                model: 9,
            })
        };
        backend.message(
            alpha.player_id,
            &bincode::serialize(&input(1, 10.0)).unwrap(),
        );
        backend.message(
            bravo.player_id,
            &bincode::serialize(&input(1, 11.0)).unwrap(),
        );

        let claim = ClientMessage::NpcClaim(vec![NpcClaim {
            key: 1,
            kind: NPC_KIND_PED,
            model: 0x1234_5678_9abc_def0,
            position: Vec3::new(12.0, 0.0, 0.0),
            yaw: 0.0,
            vehicle_key: 0,
            seat: 0,
        }]);
        let mut npc_id = 0;
        for frame in backend.message(alpha.player_id, &bincode::serialize(&claim).unwrap()) {
            if let Ok(ServerMessage::NpcClaimed(replies)) =
                bincode::deserialize::<ServerMessage>(&frame.data)
            {
                let reply = replies.first().expect("claim reply");
                assert_eq!(reply.key, 1);
                assert_eq!(reply.reason, NPC_OK);
                npc_id = reply.id;
            }
        }
        assert_ne!(npc_id, 0, "Alpha did not receive an accepted NpcClaim");

        let state = NpcState {
            id: npc_id,
            position: Vec3::new(12.5, 0.0, 0.0),
            velocity: Vec3::new(1.0, 0.0, 0.0),
            yaw: 0.25,
            pitch: 0.0,
            flags: 256,
            vehicle: 0,
            seat: 0,
        };
        let update = ClientMessage::NpcStates(NpcStateBatch {
            seq: 1,
            states: vec![state.clone()],
        });
        backend.message(alpha.player_id, &bincode::serialize(&update).unwrap());

        let replica = backend
            .periodic()
            .into_iter()
            .find_map(|frame| {
                if frame.target != Some(bravo.player_id) {
                    return None;
                }
                let ServerMessage::NpcSnapshot(batch) =
                    bincode::deserialize::<ServerMessage>(&frame.data).ok()?
                else {
                    return None;
                };
                batch
                    .npcs
                    .into_iter()
                    .find(|npc| npc.id == npc_id && npc.position == state.position)
            })
            .expect("Bravo did not receive the shared NPC state");

        // The owner keeps its local NPC; the backend snapshot returns only
        // other players' NPCs. The accepted owner claim plus the replica's
        // exact state is the two-player contract.
        assert_eq!(replica.id, npc_id);
        assert_eq!(replica.owner, alpha.player_id);
        assert_eq!(replica.kind, NPC_KIND_PED);
        assert_eq!(replica.model, 0x1234_5678_9abc_def0);
        assert_eq!(replica.position, state.position);
        assert_eq!(replica.velocity, state.velocity);
        assert_eq!(replica.yaw, state.yaw);
        assert_eq!(replica.pitch, state.pitch);
        assert_eq!(replica.flags, state.flags);
        assert_eq!(replica.vehicle, state.vehicle);
        assert_eq!(replica.seat, state.seat);
    }
}

fn drain_events(core: &mut Core) -> Vec<AppFrame> {
    let events = core.take_events();
    let mut frames = Vec::new();
    for event in events {
        event_frames(core, event, &mut frames);
    }
    frames
}

/// World events sent to every player, to one player, and to the players near
/// a vehicle (with the reliable frames that took), since start. The zone
/// stats line and `event_stats` report them.
static EVENTS_ALL: AtomicU64 = AtomicU64::new(0);
static EVENTS_ONE: AtomicU64 = AtomicU64::new(0);
static EVENTS_NEAR: AtomicU64 = AtomicU64::new(0);
static EVENTS_NEAR_FRAMES: AtomicU64 = AtomicU64::new(0);

/// `(to everyone, to one player, near a vehicle, frames for those)` since
/// start.
pub fn event_stats() -> (u64, u64, u64, u64) {
    (
        EVENTS_ALL.load(Ordering::Relaxed),
        EVENTS_ONE.load(Ordering::Relaxed),
        EVENTS_NEAR.load(Ordering::Relaxed),
        EVENTS_NEAR_FRAMES.load(Ordering::Relaxed),
    )
}

/// One world event as reliable frames for the players it concerns
/// (`Core::event_scope`): vehicle events go to the players who can see the
/// vehicle, a claim's answer to its claimer, the rest to everyone.
fn event_frames(core: &Core, event: WorldEvent, frames: &mut Vec<AppFrame>) {
    let scope = core.event_scope(&event);
    let Some(data) = encode(ServerMessage::Event(event)) else {
        return;
    };
    match scope {
        // A zone sees only its own players: the gateway finds everyone near
        // the place, on both sides of a border.
        EventScope::Near {
            position,
            radius,
            also,
        } if core.zone_id().0 != 0 => {
            EVENTS_NEAR.fetch_add(1, Ordering::Relaxed);
            frames.push(AppFrame::near(
                Near {
                    x: position.x,
                    y: position.y,
                    radius,
                    also,
                },
                data,
            ));
        }
        EventScope::All => {
            EVENTS_ALL.fetch_add(1, Ordering::Relaxed);
            frames.push(AppFrame::broadcast(data, true));
        }
        EventScope::Player(player_id) => {
            EVENTS_ONE.fetch_add(1, Ordering::Relaxed);
            frames.push(AppFrame::to(player_id, data, true));
        }
        EventScope::Near {
            position,
            radius,
            also,
        } => {
            let mut players = core.players_near(position, radius);
            if also != 0 && !players.contains(&also) {
                players.push(also);
            }
            EVENTS_NEAR.fetch_add(1, Ordering::Relaxed);
            EVENTS_NEAR_FRAMES.fetch_add(players.len() as u64, Ordering::Relaxed);
            for player_id in players {
                frames.push(AppFrame::to(player_id, data.clone(), true));
            }
        }
    }
}

/// Load data-only manifests and spawn their fixed vehicles.
pub fn apply_mod_vehicles(core: &Arc<Mutex<Core>>, mods: &[ModManifest]) {
    let mut core = core.lock();
    for manifest in mods {
        for vehicle in &manifest.vehicles {
            core.spawn_vehicle(
                vehicle.model,
                crate::protocol::Vec3::new(vehicle.x, vehicle.y, vehicle.z),
            );
        }
    }
}
