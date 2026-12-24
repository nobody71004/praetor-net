//! Transport hook for a full authoritative game core.
//!
//! The default `pnet-server` game path carries a small built-in world. A
//! production shard can instead provide a `GameBackend`: the transport keeps
//! its handshake, reliable channel, congestion control and fragmentation, and
//! the backend owns the game rules, accounts, snapshots and moderation.
//!
//! Messages are opaque protocol-8 bincode bytes. That keeps this crate free of
//! a dependency on the game server and lets both sides use their existing
//! types.

use std::collections::HashSet;
use std::sync::Arc;

use crate::proto10::StateFrame;
use crate::proto11::CellFrame;

/// One reliable or unreliable application message.
#[derive(Clone, Debug)]
pub struct AppFrame {
    /// `None` broadcasts to every joined player; `Some(id)` sends to one
    /// authoritative player id.
    pub target: Option<u64>,
    /// A bincode `ServerMessage` body, without the `KIND_APP8` prefix.
    pub data: Vec<u8>,
    pub reliable: bool,
    /// Send the frame, then stop snapshots for that session. Used for a Kick.
    pub close: bool,
    /// Zone servers only: this frame is for the players around a place, in
    /// every zone. The gateway knows who that is and sends it to them; a
    /// server that emits frames itself never sees one.
    pub near: Option<Near>,
}

/// The players within `radius` metres of (`x`, `y`), and `also` (0: nobody).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Near {
    pub x: f32,
    pub y: f32,
    pub radius: f32,
    pub also: u64,
}

impl AppFrame {
    pub fn broadcast(data: Vec<u8>, reliable: bool) -> Self {
        Self {
            target: None,
            data,
            reliable,
            close: false,
            near: None,
        }
    }

    pub fn to(target: u64, data: Vec<u8>, reliable: bool) -> Self {
        Self {
            target: Some(target),
            data,
            reliable,
            close: false,
            near: None,
        }
    }

    pub fn kick(target: u64, data: Vec<u8>) -> Self {
        Self {
            target: Some(target),
            data,
            reliable: true,
            close: true,
            near: None,
        }
    }

    pub fn near(near: Near, data: Vec<u8>) -> Self {
        Self {
            target: None,
            data,
            reliable: true,
            close: false,
            near: Some(near),
        }
    }

    /// Ends the session without a Kick, so the game's bridge joins again by
    /// itself (0.10.9 bridges at once, older ones after 12 s of silence).
    pub fn rejoin(target: u64) -> Self {
        Self::kick(target, Vec::new())
    }
}

/// Result of admitting one session.
#[derive(Clone, Debug)]
pub struct JoinTicket {
    pub player_id: u64,
    /// The authoritative name. Accounts may resolve a different name from the
    /// one the client asked for.
    pub name: String,
    /// A bincode `ServerMessage::Welcome` body.
    pub welcome: Vec<u8>,
    pub frames: Vec<AppFrame>,
}

/// The reason a backend gives when a join was accepted but is still being
/// worked on elsewhere (a cluster gateway asks its zone off the packet loop).
/// The server keeps the Hello and asks again every few milliseconds, for as
/// long as `join_retry_ms` allows, without logging each wait.
pub const JOIN_PENDING: &str = "join pending";

/// The game rules behind the transport. Every method is `&self` so snapshot
/// threads can call it; an implementation uses its own lock.
pub trait GameBackend: Send + Sync {
    fn join(&self, slot: u32, name: &str, token: &str) -> Result<JoinTicket, String>;
    /// For how many milliseconds a join refused for this reason is worth trying
    /// again before the player hears of it. At most 8,000 count.
    fn join_retry_ms(&self, _reason: &str) -> u64 {
        0
    }
    fn leave(&self, player_id: u64) -> Vec<AppFrame>;

    /// Several players leave together.
    fn leave_many(&self, player_ids: &[u64]) -> Vec<AppFrame> {
        player_ids.iter().flat_map(|id| self.leave(*id)).collect()
    }
    /// Handles a decoded protocol-8 client message (Player, Vehicle, Event,
    /// voice or NPC data).
    fn message(&self, player_id: u64, data: &[u8]) -> Vec<AppFrame>;
    /// Rebuilds a Welcome for a client that retries Hello.
    fn welcome(&self, player_id: u64) -> Option<Vec<u8>>;
    /// A bincode `ServerMessage::Snapshot` for one player.
    fn snapshot(&self, player_id: u64) -> Option<Vec<u8>>;
    /// The whole world for one snapshot pass, for protocol 10 sessions. Called
    /// once per pass on the packet loop, never from a snapshot worker: copy the
    /// state under the lock, release it, then call `StateFrame::build`.
    ///
    /// `None` keeps protocol 10 sessions on `snapshot()` and `periodic()`.
    fn snapshot_frame(&self) -> Option<Arc<StateFrame>> {
        None
    }
    /// The same for protocol 11 sessions: the world encoded once for everybody.
    fn cell_frame(&self) -> Option<Arc<CellFrame>> {
        None
    }
    /// Called once per server tick. Returns events and kicks.
    fn tick(&self) -> Vec<AppFrame>;
    /// Called at 10 Hz. Used for NPC snapshots and other extra channels. A
    /// protocol 10 session does not get the `NpcSnapshot` messages from here:
    /// its state frames carry the NPCs.
    fn periodic(&self) -> Vec<AppFrame>;
    /// `periodic` for these players only: the joined sessions that are not on
    /// protocol 10, the only ones that use the `NpcSnapshot` messages. The
    /// default builds everything and the server drops the rest; a backend that
    /// builds one batch per player should build only these (0.10.7: with two
    /// protocol 9 game clients among 1,000 protocol 10 bots, the gateway built
    /// and serialised 1,000 NPC batches ten times a second to send two).
    fn periodic_for(&self, players: &HashSet<u64>) -> Vec<AppFrame> {
        let _ = players;
        self.periodic()
    }

    /// Players online and the player capacity for the registry heartbeat,
    /// when this server is one of several UDP fronts of one process (a cluster
    /// gateway). `None` publishes this server's own session count.
    fn population(&self) -> Option<(u32, u32)> {
        None
    }

    /// A short label for status output.
    fn label(&self) -> &'static str {
        "game"
    }
}
