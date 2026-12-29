//! How much a server sends to each player, lowered in stages as it fills up.
//!
//! A server that runs out of time does not get slower for everybody at random:
//! it gives up detail first, then rate, and takes both back when there is room.
//! Who decides the stage is the owner of the server (`pnet-server`'s load
//! control); the snapshot passes only read it.
//!
//! What a stage allows is an average over all players (0.4.0). Somebody alone
//! on a road needs a few hundred bytes, somebody in a crowd of thousands could
//! use many times that. So those in crowds may have more than the average,
//! as long as everybody together stays within it (`Throttle::balance`).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering::Relaxed};
use std::sync::Mutex;

/// One stage: what a player gets while it holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stage {
    pub name: &'static str,
    /// Bytes of other players, cars and NPCs in one snapshot: on average in
    /// `STAGES`, at most in what `Throttle::now` gives.
    pub view_bytes: u32,
    /// A player gets a snapshot every this many passes.
    pub every: u32,
}

/// Passes per snapshot interval of the server (`ServerConfig::snapshot_hz`).
/// Two, so that a stage can also take away a third of the snapshots, half of
/// the players wait for the other pass, and what a player did reaches the
/// others sooner.
pub const PASSES: u32 = 2;

/// As much as fits one datagram next to the player's own part, nearly always.
/// A datagram costs the same work half full as full, so no stage sends less:
/// from here on it is the rate that falls.
const ONE_DATAGRAM: u32 = 920;

/// The most that one player gets in one snapshot, at any stage: 1.5 Mbit/s at
/// 30 a second. In a crowd of 1,500 it shows somebody 25 m away twelve times a
/// second; with 1,950 bytes it was three times.
pub const CROWD_BYTES: u32 = 6_100;

/// From an empty server to one at its limit: 60 snapshots a second while there
/// is plenty of everything (0.5.0), 30 with less and less in them, down to one
/// datagram each, then 20, 15, 10, 7.5 and 5 (for `snapshot_hz` 30).
///
/// The first one is about how old the others are on somebody's screen. What a
/// player does waits for the next snapshot, and he is shown as much later as two
/// of them are apart: with 60 a second that is 35 ms less, and two cars that
/// touch on one screen do it on the other one as well.
pub const STAGES: [Stage; 10] = [
    Stage { name: "swift", view_bytes: 3_500, every: 1 },
    Stage { name: "lavish", view_bytes: CROWD_BYTES, every: 2 },
    Stage { name: "wide", view_bytes: 3_500, every: 2 },
    Stage { name: "open", view_bytes: 1_950, every: 2 },
    Stage { name: "roomy", view_bytes: ONE_DATAGRAM, every: 2 },
    Stage { name: "busy", view_bytes: ONE_DATAGRAM, every: 3 },
    Stage { name: "crowded", view_bytes: ONE_DATAGRAM, every: 4 },
    Stage { name: "packed", view_bytes: ONE_DATAGRAM, every: 6 },
    Stage { name: "dense", view_bytes: ONE_DATAGRAM, every: 8 },
    Stage { name: "full", view_bytes: ONE_DATAGRAM, every: 12 },
];

/// Where a server stays that nobody controls ("open"), unless it has few
/// players and plenty of time (`Throttle::by_itself`).
const UNCONTROLLED: usize = 3;
/// So many players are few, and so much of its time is plenty.
const FEW: usize = 64;
const IDLE: f32 = 0.25;

/// Fixed work for a datagram, in bytes that cost as much.
const DATAGRAM_WORK: f32 = 900.0;
/// What comes with every snapshot: the player himself, and now and then a name.
const OWN_BYTES: f32 = 100.0;

#[derive(Debug)]
pub struct Throttle {
    stage: AtomicU8,
    /// Somebody sets the stage (`set_stage`).
    controlled: AtomicBool,
    /// The most that one player gets now.
    most: AtomicU32,
    /// Bytes a snapshot may have on average whatever the stage (the uplink's
    /// share).
    ceiling: AtomicU32,
    /// What each server that shares this throttle did since `take`.
    passes: Mutex<Vec<Passes>>,
}

/// The snapshots of one or many passes, names and own parts included.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sent {
    pub snapshots: u64,
    pub datagrams: u64,
    pub bytes: u64,
}

/// What the servers did since the last look.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Taken {
    /// Of the busiest one: the share of its time that it worked (one thread
    /// reads the packets and runs the passes, so both count), and the share of
    /// passes that began late. Averages, so one bad moment of the machine is
    /// not a full server.
    pub pass: f32,
    pub late: f32,
    /// Of all of them.
    pub sent: Sent,
}

#[derive(Clone, Copy, Debug, Default)]
struct Passes {
    count: u32,
    /// The rest of the loop's work between the passes: reading what came in.
    other_us: u64,
    /// Those that began more than half a snapshot interval late.
    late: u32,
    took_us: u64,
    /// The time that all of them together were for.
    time_us: u64,
    sent: Sent,
}

impl Default for Throttle {
    fn default() -> Self {
        Self {
            stage: AtomicU8::new(UNCONTROLLED as u8),
            controlled: AtomicBool::new(false),
            most: AtomicU32::new(STAGES[UNCONTROLLED].view_bytes),
            ceiling: AtomicU32::new(u32::MAX),
            passes: Mutex::default(),
        }
    }
}

impl Sent {
    pub fn add(&mut self, other: Sent) {
        self.snapshots += other.snapshots;
        self.datagrams += other.datagrams;
        self.bytes += other.bytes;
    }

    /// Work for one of them, in `Stage::allowance`'s measure. `None` without any.
    pub fn work(&self) -> Option<f32> {
        (self.snapshots > 0)
            .then(|| (self.datagrams as f32 * DATAGRAM_WORK + self.bytes as f32) / self.snapshots as f32)
    }
}

impl Stage {
    /// Snapshots a second for a player, on a server that sends `snapshot_hz`
    /// when it has the time.
    pub fn hz(&self, snapshot_hz: u32) -> f64 {
        f64::from(snapshot_hz.max(1) * PASSES) / f64::from(self.every)
    }

    /// Milliseconds from one snapshot of a player to the next.
    pub fn interval_ms(&self, snapshot_hz: u32) -> u64 {
        u64::from(1_000 * self.every / (snapshot_hz.max(1) * PASSES))
    }

    /// How many times more rarely than usual this stage sends everybody who is
    /// not near, as a power of two. Twice as many snapshots are for those within
    /// 64 m; farther away nobody sees the difference.
    pub fn thin(&self) -> u32 {
        (PASSES / self.every.max(1)).max(1).ilog2()
    }

    /// Turns that one pass does together. Players far apart in time make small
    /// steps, but every pass also costs something by itself, and at five
    /// snapshots a second nobody needs sixty passes: the same players always
    /// come together, so each of them still gets his at even distances.
    pub fn stride(&self) -> u32 {
        (self.every / 4).max(1)
    }

    /// Work that one snapshot may take on average: its datagrams and the bytes
    /// in them.
    pub fn allowance(&self) -> f32 {
        self.view_bytes.div_ceil(1_024) as f32 * DATAGRAM_WORK + self.view_bytes as f32 + OWN_BYTES
    }

    /// Work of a second of this stage, to compare it with another, when every
    /// snapshot could use `wanted`.
    pub fn cost_of(&self, wanted: f32) -> f32 {
        self.allowance().min(wanted) / self.every as f32
    }

    /// The same when everybody has more around him than he can be told.
    pub fn cost(&self) -> f32 {
        self.cost_of(f32::MAX)
    }
}

impl Throttle {
    pub fn stage(&self) -> usize {
        (self.stage.load(Relaxed) as usize).min(STAGES.len() - 1)
    }

    pub fn set_stage(&self, stage: usize) {
        self.controlled.store(true, Relaxed);
        self.go_to(stage);
    }

    /// For a server without a load control, once a second: the first stage while
    /// it has few players and works little, else the usual one.
    pub fn by_itself(&self, players: usize) {
        if !self.controlled.load(Relaxed) {
            self.settle(players, self.take().pass);
        }
    }

    /// `busy`: the share of its time that it worked.
    fn settle(&self, players: usize, busy: f32) {
        // Not back and forth: it stays at the first one until it is clearly too much.
        let now = self.stage() == 0;
        let (few, idle) = if now { (FEW * 5 / 4, IDLE * 2.0) } else { (FEW, IDLE) };
        let stage = if players <= few && busy <= idle { 0 } else { UNCONTROLLED };
        if stage != self.stage() {
            self.go_to(stage);
            self.most.store(STAGES[stage].view_bytes, Relaxed);
        }
    }

    fn go_to(&self, stage: usize) {
        let stage = stage.min(STAGES.len() - 1);
        let (old, new) = (&STAGES[self.stage()], &STAGES[stage]);
        if new.view_bytes < old.view_bytes {
            // At once, and not when the next second shows that it is too much.
            let most = self.most.load(Relaxed) as f32 * new.allowance() / old.allowance();
            self.most.store((most as u32).max(ONE_DATAGRAM), Relaxed);
        }
        self.stage.store(stage as u8, Relaxed);
    }

    pub fn set_ceiling(&self, bytes: u32) {
        self.ceiling.store(bytes.max(200), Relaxed);
    }

    /// How much those who could use the most get from now on, so that all
    /// snapshots together take what the stage allows. `sent`: those of the
    /// last second.
    pub fn balance(&self, sent: Sent) {
        let Some(work) = sent.work() else {
            return;
        };
        let bytes = sent.bytes as f32 / sent.snapshots as f32;
        let ceiling = self.ceiling.load(Relaxed);
        let room = (STAGES[self.stage()].allowance() / work).min(ceiling as f32 / bytes.max(1.0));
        let most = self.most.load(Relaxed) as f32 * room.clamp(0.6, 1.25);
        self.most.store((most as u32).clamp(ONE_DATAGRAM.min(ceiling), CROWD_BYTES), Relaxed);
    }

    /// One snapshot pass of the server that calls itself `server`: how long it
    /// took, how long that server worked on other things since the last one,
    /// whether it began late, the time that it was for (as many turns as it
    /// covered), and what it sent.
    pub fn passed(&self, server: usize, took_us: u64, other_us: u64, late: bool, time_us: u64, sent: Sent) {
        let mut passes = self.passes.lock().unwrap_or_else(|e| e.into_inner());
        if passes.len() <= server {
            passes.resize(server + 1, Passes::default());
        }
        let one = &mut passes[server];
        one.count += 1;
        one.late += late as u32;
        one.took_us += took_us;
        one.other_us += other_us;
        one.time_us += time_us;
        one.sent.add(sent);
    }

    pub fn take(&self) -> Taken {
        let passes = std::mem::take(&mut *self.passes.lock().unwrap_or_else(|e| e.into_inner()));
        let mut taken = Taken::default();
        for one in passes.iter().filter(|one| one.count > 0) {
            let took = (one.took_us + one.other_us) as f32 / one.time_us.max(1) as f32;
            taken.pass = taken.pass.max(took);
            taken.late = taken.late.max(one.late as f32 / one.count as f32);
            taken.sent.add(one.sent);
        }
        taken
    }

    /// The stage, with the most that one snapshot may show.
    pub fn now(&self) -> Stage {
        Stage {
            view_bytes: self.most.load(Relaxed),
            ..STAGES[self.stage()]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_player_gets_as_many_as_the_stage_says() {
        let hz: Vec<f64> = STAGES.iter().map(|stage| stage.hz(30)).collect();
        assert_eq!(hz, [60.0, 30.0, 30.0, 30.0, 30.0, 20.0, 15.0, 10.0, 7.5, 5.0]);
        let ms: Vec<u64> = STAGES.iter().map(|stage| stage.interval_ms(30)).collect();
        assert_eq!(ms, [16, 33, 33, 33, 33, 50, 66, 100, 133, 200]);
        assert_eq!(STAGES[1].interval_ms(20), 50);
        let thin: Vec<u32> = STAGES.iter().map(Stage::thin).collect();
        assert_eq!(thin, [1, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn a_small_server_is_swift_by_itself() {
        let throttle = Throttle::default();
        assert_eq!(throttle.now().name, "open");
        throttle.settle(40, 0.05);
        assert_eq!((throttle.now().name, throttle.now().view_bytes), ("swift", 3_500));
        throttle.settle(70, 0.4);
        assert_eq!(throttle.now().name, "swift", "a little more is no reason");
        throttle.settle(70, 0.6);
        assert_eq!((throttle.now().name, throttle.now().view_bytes), ("open", 1_950));
        throttle.settle(70, 0.1);
        assert_eq!(throttle.now().name, "open", "more than a few");
        throttle.settle(500, 0.01);
        assert_eq!(throttle.now().name, "open");
        // It looks at what it did itself.
        throttle.passed(0, 9_000, 1_000, false, 16_667, Sent::default());
        throttle.by_itself(3);
        assert_eq!(throttle.now().name, "open");
        throttle.passed(0, 100, 50, false, 16_667, Sent::default());
        throttle.by_itself(3);
        assert_eq!(throttle.now().name, "swift");
        // Who has a load control decides.
        throttle.set_stage(2);
        throttle.by_itself(3);
        assert_eq!(throttle.now().name, "wide");
    }

    #[test]
    fn every_stage_costs_less_than_the_one_before() {
        assert!(STAGES.windows(2).all(|pair| pair[1].cost() < pair[0].cost()));
        // Where nobody has much around him only the rate counts.
        assert!(STAGES.windows(2).all(|pair| (pair[1].cost_of(1_300.0) < pair[0].cost_of(1_300.0)) == (pair[1].every > pair[0].every)));
        // Twice as many snapshots, and never more work than one stage can give.
        assert!(STAGES[0].cost() < 1.3 * STAGES[1].cost());
        // A server that nobody controls stays as it was.
        let throttle = Throttle::default();
        assert_eq!((throttle.now().name, throttle.now().view_bytes), ("open", 1_950));
        throttle.set_stage(99);
        assert_eq!(throttle.now().name, "full");
        // Two servers: the busier one counts, on average over its passes.
        let sent = Sent { snapshots: 10, datagrams: 11, bytes: 9_000 };
        for n in 0..10 {
            throttle.passed(0, 5_000, 0, false, 50_000, sent);
            throttle.passed(3, if n == 0 { 190_000 } else { 10_000 }, 10_000, n < 3, 50_000, sent);
        }
        let taken = throttle.take();
        assert!((taken.pass - 0.76).abs() < 0.01 && (taken.late - 0.3).abs() < 0.01, "{taken:?}");
        assert_eq!(taken.sent, Sent { snapshots: 200, datagrams: 220, bytes: 180_000 });
        assert_eq!(throttle.take(), Taken::default());
        assert_eq!(Sent::default().work(), None);
    }

    /// What `share` of the players in a crowd and the others get while the
    /// server is at `stage`: seconds later, and all of them on average.
    fn settle(throttle: &Throttle, share: f32, alone: u32, seconds: u32) -> (u32, f32) {
        let mut average = 0.0;
        for _ in 0..seconds {
            let most = throttle.now().view_bytes;
            let one = |bytes: u32| (bytes.div_ceil(1_024) as f32, bytes as f32 + 60.0);
            let (crowd, other) = (one(most), one(alone.min(most)));
            let of = |a: f32, b: f32| (a * share + b * (1.0 - share)) * 10_000.0;
            let sent = Sent {
                snapshots: 10_000,
                datagrams: of(crowd.0, other.0) as u64,
                bytes: of(crowd.1, other.1) as u64,
            };
            average = sent.work().unwrap();
            throttle.balance(sent);
        }
        (throttle.now().view_bytes, average)
    }

    #[test]
    fn a_crowd_gets_what_the_others_do_not_need() {
        let full = STAGES.len() - 1;
        let throttle = Throttle::default();
        throttle.set_stage(full);
        // One in twenty stands in a crowd, on a server at its limit.
        let (most, average) = settle(&throttle, 0.05, 500, 60);
        assert!(most > 4_000, "{most}");
        assert!(average < STAGES[full].allowance() * 1.05, "{average}");
        // All of them do: then nobody gets more than the stage gives.
        let (most, average) = settle(&throttle, 1.0, 0, 60);
        assert!((ONE_DATAGRAM..=1_200).contains(&most), "{most}");
        assert!(average < STAGES[full].allowance() * 1.1, "{average}");
        // An empty server gives as much as a player can use.
        throttle.set_stage(1);
        assert_eq!(settle(&throttle, 1.0, 0, 60).0, CROWD_BYTES);
        // A lower stage takes it back at once.
        throttle.set_stage(4);
        assert!(throttle.now().view_bytes <= 1_100, "{}", throttle.now().view_bytes);
    }

    #[test]
    fn nobody_gets_more_than_the_line_carries() {
        let throttle = Throttle::default();
        throttle.set_stage(1);
        throttle.set_ceiling(1_500);
        let (most, _) = settle(&throttle, 1.0, 0, 60);
        assert!((1_200..=1_600).contains(&most), "{most}");
        // Those alone leave theirs to the crowd.
        let (most, _) = settle(&throttle, 0.1, 400, 60);
        assert_eq!(most, CROWD_BYTES);
        throttle.set_ceiling(500);
        let (most, _) = settle(&throttle, 1.0, 0, 60);
        assert!((400..=600).contains(&most), "{most}");
    }
}
