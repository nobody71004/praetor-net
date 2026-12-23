//! How much a server sends to each player, lowered in stages as it fills up.
//!
//! A server that runs out of time does not get slower for everybody at random:
//! it gives up detail first, then rate, and takes both back when there is room.
//! Who decides the stage is the owner of the server (`pnet-server`'s load
//! control); the snapshot passes only read it.

use std::sync::atomic::{AtomicU32, AtomicU8, Ordering::Relaxed};
use std::sync::Mutex;

/// One stage: what a player gets while it holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stage {
    pub name: &'static str,
    /// Bytes of other players, cars and NPCs in one snapshot.
    pub view_bytes: u32,
    /// Snapshots are sent every this many passes.
    pub every: u32,
}

/// As much as fits one datagram next to the player's own part, nearly always.
/// A datagram costs the same work half full as full, so no stage sends less:
/// from here on it is the rate that falls.
const ONE_DATAGRAM: u32 = 920;

/// From an empty server to one at its limit.
pub const STAGES: [Stage; 5] = [
    Stage { name: "open", view_bytes: 1_950, every: 1 },
    Stage { name: "busy", view_bytes: ONE_DATAGRAM, every: 1 },
    Stage { name: "crowded", view_bytes: ONE_DATAGRAM, every: 2 },
    Stage { name: "packed", view_bytes: ONE_DATAGRAM, every: 3 },
    Stage { name: "full", view_bytes: ONE_DATAGRAM, every: 4 },
];

#[derive(Debug)]
pub struct Throttle {
    stage: AtomicU8,
    /// Most bytes a snapshot may have whatever the stage (the uplink's share).
    ceiling: AtomicU32,
    /// What each server that shares this throttle did since `take`.
    passes: Mutex<Vec<Passes>>,
}

#[derive(Clone, Copy, Debug, Default)]
struct Passes {
    count: u32,
    /// The rest of the loop's work between the passes: reading what came in.
    other_us: u64,
    /// Those that began more than half an interval late.
    late: u32,
    took_us: u64,
    period_us: u64,
}

impl Default for Throttle {
    fn default() -> Self {
        Self {
            stage: AtomicU8::new(0),
            ceiling: AtomicU32::new(u32::MAX),
            passes: Mutex::default(),
        }
    }
}

impl Stage {
    /// What a second of this stage costs, to compare it with another: the
    /// datagrams, the bytes in them, and how often.
    pub fn cost(&self) -> f32 {
        let datagrams = self.view_bytes.div_ceil(1_024);
        (datagrams * 900 + self.view_bytes) as f32 / self.every as f32
    }
}

impl Throttle {
    pub fn stage(&self) -> usize {
        (self.stage.load(Relaxed) as usize).min(STAGES.len() - 1)
    }

    pub fn set_stage(&self, stage: usize) {
        self.stage.store(stage.min(STAGES.len() - 1) as u8, Relaxed);
    }

    pub fn set_ceiling(&self, bytes: u32) {
        self.ceiling.store(bytes.max(200), Relaxed);
    }

    /// One snapshot pass of the server that calls itself `server`: how long it
    /// took, how long that server worked on other things since the last one,
    /// and how late it began.
    pub fn passed(&self, server: usize, took_us: u64, other_us: u64, behind_us: u64, period_us: u64) {
        let mut passes = self.passes.lock().unwrap_or_else(|e| e.into_inner());
        if passes.len() <= server {
            passes.resize(server + 1, Passes::default());
        }
        let one = &mut passes[server];
        one.count += 1;
        one.late += (behind_us * 2 > period_us) as u32;
        one.took_us += took_us;
        one.other_us += other_us;
        one.period_us = period_us;
    }

    /// Of the busiest server since the last call: the share of its time that
    /// it worked (one thread reads the packets and runs the passes, so both
    /// count), and the share of passes that began late. Averages, so
    /// one bad moment of the machine is not a full server.
    pub fn take(&self) -> (f32, f32) {
        let passes = std::mem::take(&mut *self.passes.lock().unwrap_or_else(|e| e.into_inner()));
        passes.iter().filter(|one| one.count > 0).fold((0.0, 0.0), |(pass, late): (f32, f32), one| {
            let took = (one.took_us + one.other_us) as f32 / one.count as f32 / one.period_us.max(1) as f32;
            (pass.max(took), late.max(one.late as f32 / one.count as f32))
        })
    }

    pub fn now(&self) -> Stage {
        let stage = STAGES[self.stage()];
        Stage {
            view_bytes: stage.view_bytes.min(self.ceiling.load(Relaxed)),
            ..stage
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_stage_costs_less_than_the_one_before() {
        assert!(STAGES.windows(2).all(|pair| pair[1].cost() < pair[0].cost()));
        let throttle = Throttle::default();
        throttle.set_stage(99);
        assert_eq!(throttle.now().name, "full");
        throttle.set_ceiling(500);
        assert_eq!(throttle.now().view_bytes, 500);
        // Two servers: the busier one counts, on average over its passes.
        for n in 0..10 {
            throttle.passed(0, 5_000, 0, 0, 50_000);
            throttle.passed(3, if n == 0 { 190_000 } else { 10_000 }, 10_000, if n < 3 { 40_000 } else { 0 }, 50_000);
        }
        let (pass, late) = throttle.take();
        assert!((pass - 0.76).abs() < 0.01 && (late - 0.3).abs() < 0.01, "{pass} {late}");
        assert_eq!(throttle.take(), (0.0, 0.0));
    }
}
