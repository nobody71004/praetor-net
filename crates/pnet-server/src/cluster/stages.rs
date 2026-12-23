//! Load stages: what the cluster gives up, in which order, as it fills up, and
//! when it takes it back.
//!
//! A server that runs out of time without a plan gets slower for everybody at
//! once. This one measures how much of its time every part needs and acts
//! before any of them is late:
//!
//! 1. A zone carries its players alone while it has time to spare, however many
//!    they are. When its world is in use for more than `SHARE_AT` of the time,
//!    its borders move and the zones around it take players over.
//! 2. When the snapshots of the gateway need too much of their time, the stage
//!    rises: far players come less often, then everyone gets fewer snapshots a
//!    second (`pnet_core::throttle::STAGES`). Nobody is left out at any stage.
//! 3. The stage falls again when the one below should fit. That is an estimate,
//!    so it is a try: a stage that does not hold is left alone for a while,
//!    each time for twice as long, and a full server does not swing.
//!
//! Pure code: the gateway feeds it what it measured once a second.

use pnet_core::throttle::STAGES;

/// A zone busier than this asks its neighbours for help...
pub(super) const SHARE_AT: f32 = 0.45;
/// ...until it is below this and the zones are even.
const SHARE_UNTIL: f32 = 0.25;
/// A tick this late says the same, whatever the busy share is.
const LATE_MS: u32 = 40;

/// Share of its time a part may need before the stage rises.
const RISE_AT: f32 = 0.80;
/// The stage falls when the next lower one is expected to need less than this.
const FALL_AT: f32 = 0.75;
/// Below this the crowd is gone: no waiting, whatever happened before.
const PLENTY: f32 = 0.40;
/// Seconds in a row: a machine that others use too has bad moments of one or
/// two, and they are over before a lower rate could help.
const RISE_AFTER: u32 = 3;
/// How much one second counts in the average of the merges.
const MERGE_WEIGHT: f32 = 0.25;
/// Seconds in a row with room before the stage falls.
const FALL_AFTER: u32 = 3;
/// A stage that had to rise again within this many seconds did not hold.
const HELD: u32 = 30;
/// Seconds until the next try after one that did not hold, doubled each time.
const RETRY: u32 = 10;
const RETRY_MAX: u32 = 320;

/// The world is merged once per snapshot, or every second one when a stage
/// sends them further apart (`Beat::slowest`).
pub(super) fn beat(stage: usize) -> u32 {
    STAGES[stage].every.clamp(1, 2)
}

/// One second of the cluster.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Second {
    /// Share of its time that the busiest front works: reading packets and
    /// running snapshot passes.
    pub pass: f32,
    /// Share of its passes that began late.
    pub late: f32,
    /// Merging the zones and encoding the world, as a share of its beat.
    pub merge: f32,
}

#[derive(Debug, Default)]
pub(super) struct Stages {
    stage: usize,
    above: u32,
    below: u32,
    /// Seconds since the stage fell last.
    since_fall: Option<u32>,
    /// The wait after the last try that did not hold, and what is left of it.
    retry: u32,
    wait: u32,
    /// What merging would take of the shortest beat, averaged over seconds.
    merging: f32,
}

impl Stages {
    pub fn stage(&self) -> usize {
        self.stage
    }

    /// The stage for the next second.
    pub fn second(&mut self, now: Second) -> usize {
        // A long merge delays nobody by itself (`Beat` spaces them out), and only
        // a stage that merges less often helps against it.
        self.merging += (now.merge * beat(self.stage) as f32 - self.merging) * MERGE_WEIGHT;
        let merge_at = |stage: usize| {
            let helps = beat(stage) < beat(STAGES.len() - 1);
            if helps { self.merging / beat(stage) as f32 } else { 0.0 }
        };
        // One pass in three late: over the limit, whatever they cost.
        let need = now.pass.max(now.late * 2.7).max(merge_at(self.stage));
        self.wait = self.wait.saturating_sub(1);
        if let Some(since) = &mut self.since_fall {
            *since += 1;
            if *since > HELD {
                self.since_fall = None;
                self.retry = 0;
            }
        }
        if need > RISE_AT {
            self.above += 1;
            self.below = 0;
            // Far over: do not wait for the second opinion.
            if self.above >= RISE_AFTER || need > 1.5 {
                self.above = 0;
                self.stage = (self.stage + 1).min(STAGES.len() - 1);
                if self.since_fall.take().is_some() {
                    self.retry = (self.retry * 2).clamp(RETRY, RETRY_MAX);
                    self.wait = self.retry;
                }
            }
            return self.stage;
        }
        self.above = 0;
        if self.stage == 0 {
            return 0;
        }
        let dearer = STAGES[self.stage - 1].cost() / STAGES[self.stage].cost();
        let then = (now.pass * dearer).max(merge_at(self.stage - 1));
        if then < FALL_AT && now.late < 0.1 && (self.wait == 0 || then < PLENTY) {
            self.below += 1;
            if self.below >= FALL_AFTER {
                self.below = 0;
                self.stage -= 1;
                self.since_fall = Some(0);
            }
        } else {
            self.below = 0;
        }
        self.stage
    }
}

/// Whether the zones share their players, and why.
#[derive(Debug, Default)]
pub(super) struct Sharing {
    on: bool,
}

impl Sharing {
    /// `busy`, `late_ms`: of the busiest zone. `even`: no zone holds clearly
    /// more players than the others.
    pub fn round(&mut self, share_at: f32, busy: f32, late_ms: u32, even: bool) -> bool {
        self.on = if self.on {
            !(even && busy < SHARE_UNTIL.min(share_at))
        } else {
            busy >= share_at || late_ms >= LATE_MS
        };
        self.on
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pass(share: f32) -> Second {
        Second {
            pass: share,
            ..Second::default()
        }
    }

    #[test]
    fn the_stage_rises_before_the_server_is_late_and_falls_when_there_is_room() {
        let mut stages = Stages::default();
        for _ in 0..100 {
            assert_eq!(stages.second(pass(0.7)), 0, "70 % is fine");
        }
        for _ in 1..RISE_AFTER {
            assert_eq!(stages.second(pass(0.9)), 0, "a bad second is not a trend");
        }
        assert_eq!(stages.second(pass(0.9)), 1);
        // At once when it is far over.
        assert_eq!(stages.second(pass(2.0)), 2);
        // The stage below would need more than there is: it stays.
        for _ in 0..50 {
            assert_eq!(stages.second(pass(0.5)), 2);
        }
        let mut seconds = 0;
        while stages.stage() > 0 {
            stages.second(pass(0.1));
            seconds += 1;
        }
        assert_eq!(seconds, 2 * FALL_AFTER);
        // It never passes the last stage.
        for _ in 0..50 {
            stages.second(pass(5.0));
        }
        assert_eq!(stages.stage(), STAGES.len() - 1);
    }

    /// The same load at every stage must settle, not swing between two stages.
    #[test]
    fn a_steady_load_settles() {
        for load in [0.5f32, 0.9, 1.3, 2.0, 3.5] {
            let mut stages = Stages::default();
            let mut last = 0;
            let mut changes = 0;
            for second in 0..600 {
                let need = load * STAGES[stages.stage()].cost() / STAGES[0].cost();
                let stage = stages.second(pass(need));
                if second > 60 && stage != last {
                    changes += 1;
                }
                last = stage;
            }
            assert_eq!(changes, 0, "load {load} swings");
        }
    }

    /// The estimate is only that: a stage that turns out dearer than expected
    /// is tried less and less often, and is taken at once when there is room.
    #[test]
    fn a_stage_that_does_not_hold_is_left_alone() {
        let mut stages = Stages::default();
        for _ in 0..RISE_AFTER * STAGES.len() as u32 {
            stages.second(pass(0.9));
        }
        let top = stages.stage();
        assert_eq!(top, STAGES.len() - 1);
        // Every stage below the last needs 95 % here, though 70 % was expected.
        let expected = 0.7 * STAGES[top].cost() / STAGES[top - 1].cost();
        let mut tries = vec![];
        for second in 0..1_800u32 {
            let before = stages.stage();
            let now = stages.second(pass(if before == top { expected } else { 0.95 }));
            if now < before {
                tries.push(second);
            }
        }
        assert!((5..=10).contains(&tries.len()), "{tries:?}");
        assert!(tries[tries.len() - 1] - tries[tries.len() - 2] >= RETRY_MAX, "{tries:?}");
        // The crowd goes home: no waiting for the next try.
        while stages.stage() < top {
            stages.second(pass(0.95));
        }
        for _ in 0..FALL_AFTER * top as u32 {
            stages.second(pass(0.05));
        }
        assert_eq!(stages.stage(), 0);
    }

    /// 16,000 players on a machine that others use too, as measured on
    /// 22 December 2026: a quarter of the time at 10 a second, and every ten
    /// seconds two in which everything takes far longer.
    #[test]
    fn hiccups_of_the_machine_do_not_lower_the_rate() {
        let mut stages = Stages::default();
        let mut sent = 0;
        for second in 0..600u32 {
            let stage = stages.stage();
            let busy = 0.25 * STAGES[stage].cost() / STAGES[2].cost();
            let merge = 0.18 * 2.0 / beat(stage) as f32;
            let bad = second % 10 < 2;
            stages.second(Second {
                pass: if bad { (busy * 1.9).max(0.87) } else { busy },
                late: if bad { 0.13 } else { 0.0 },
                merge: if bad { 1.3 } else { merge },
            });
            sent += 20 / STAGES[stages.stage()].every;
        }
        assert!(sent as f32 / 600.0 > 19.0, "{} a second", sent as f32 / 600.0);
    }

    /// Merges that really take too long: they get rarer, once, and that is all.
    #[test]
    fn long_merges_lower_the_rate_only_as_far_as_it_helps() {
        let mut stages = Stages::default();
        for _ in 0..300 {
            let merge = 1.4 / beat(stages.stage()) as f32;
            stages.second(Second { pass: 0.1, late: 0.0, merge });
        }
        assert_eq!(stages.stage(), 2);
    }

    #[test]
    fn a_zone_works_alone_until_it_is_busy() {
        let mut sharing = Sharing::default();
        // 50,000 players in one zone that has time to spare: no sharing.
        assert!(!sharing.round(SHARE_AT, 0.40, 5, false));
        assert!(sharing.round(SHARE_AT, 0.50, 5, false));
        // It goes on until the zones are even and the load is well below.
        assert!(sharing.round(SHARE_AT, 0.20, 0, false));
        assert!(sharing.round(SHARE_AT, 0.30, 0, true));
        assert!(!sharing.round(SHARE_AT, 0.20, 0, true));
        assert!(sharing.round(SHARE_AT, 0.10, 200, true), "a tick that comes late");
    }
}
