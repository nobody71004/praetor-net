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
//!    A stage that would save nothing is passed over: where nobody has much
//!    around him, a smaller view costs as much as a large one.
//! 3. The stage falls again when the one below should fit. That is an estimate,
//!    so it is a try: a stage that does not hold is left alone for a while,
//!    each time for twice as long, and a full server does not swing.
//! 4. The first stage is a gift: twice as many snapshots as anybody needs, for
//!    as long as most of the machine and of its line has nothing to do.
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
/// Passes that take longer than this many times their time are not a matter of
/// one stage more: the stage is the first at which they should take `AIM`.
const FAR_OVER: f32 = 1.5;
const AIM: f32 = 0.7;
/// Players do not all come within one second, whatever the first one looks like.
const GROWTH_MOST: f32 = 4.0;
/// The stage falls when the next lower one is expected to need less than this.
const FALL_AT: f32 = 0.75;
/// Below this the crowd is gone: no waiting, whatever happened before.
const PLENTY: f32 = 0.40;
/// The first stage ends and begins earlier than the others: it is only for a
/// server that has time and a line to spare.
const GIFT_ENDS: f32 = 0.45;
const GIFT_BEGINS: f32 = 0.35;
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

/// The longest time between two merges of the world, in snapshot passes: as
/// long as a player waits for his next snapshot, but not more than six passes
/// (100 ms at 30 snapshots a second), or those of a full server would be old
/// before they leave (`Beat::slowest`).
pub(super) fn beat(stage: usize) -> u32 {
    STAGES[stage].every.min(6)
}

/// One second of the cluster.
#[derive(Clone, Copy, Debug)]
pub(super) struct Second {
    /// Share of its time that the busiest front works: reading packets and
    /// running snapshot passes.
    pub pass: f32,
    /// Share of its passes that began late.
    pub late: f32,
    /// Merging the zones and encoding the world, as a share of its beat.
    pub merge: f32,
    /// Work of one snapshot on average, as a share of what the stage allows.
    pub filled: f32,
    /// Players now for every one of a second ago: with so many times the work
    /// the next second begins.
    pub growth: f32,
    /// Snapshots sent, as a share of those that everybody should have got.
    /// Sessions whose clients are silent get none and cost nothing, until the
    /// clients are back.
    pub served: f32,
    /// Share of the line that the snapshots took. 0 when nobody knows how much
    /// it carries.
    pub line: f32,
}

impl Default for Second {
    fn default() -> Self {
        Self {
            pass: 0.0,
            late: 0.0,
            merge: 0.0,
            filled: 1.0,
            growth: 1.0,
            served: 1.0,
            line: 0.0,
        }
    }
}

/// From this on somebody could have used more.
const FILLED: f32 = 0.9;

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
        let pass = now.pass * now.growth.clamp(1.0, GROWTH_MOST);
        // One pass in three late: over the limit, whatever they cost.
        let line = now.line * now.growth.clamp(1.0, GROWTH_MOST);
        let need = pass.max(now.late * 2.7).max(merge_at(self.stage));
        // The line is minded where the bytes of a snapshot are (`set_ceiling`);
        // twice as many of them are not worth much of it.
        let gift_over = self.stage == 0 && need.max(line) > GIFT_ENDS;
        self.wait = self.wait.saturating_sub(1);
        if let Some(since) = &mut self.since_fall {
            *since += 1;
            if *since > HELD {
                self.since_fall = None;
                self.retry = 0;
            }
        }
        if need > RISE_AT || gift_over {
            self.above += 1;
            self.below = 0;
            // Far over: do not wait for the second opinion.
            if self.above >= RISE_AFTER || need > FAR_OVER {
                self.above = 0;
                self.stage = self.leaner(now.filled, pass);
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
        // What one snapshot takes now is all that anybody wants, unless it is
        // all that he may have.
        let spent = STAGES[self.stage].allowance() * now.filled.min(1.0);
        let wanted = if now.filled < FILLED { spent } else { f32::MAX };
        let dearer = STAGES[self.stage - 1].cost_of(wanted) / STAGES[self.stage].cost_of(wanted);
        let of = |share: f32| share / now.served.clamp(0.05, 1.0) * dearer;
        let then = of(pass).max(merge_at(self.stage - 1));
        let (then, limit, plenty) = if self.stage == 1 {
            (then.max(of(line)), GIFT_BEGINS, GIFT_BEGINS / 2.0)
        } else {
            (then, FALL_AT, PLENTY)
        };
        if then < limit && now.late < 0.1 && (self.wait == 0 || then < plenty) {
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

    /// The next stage that costs less than this one, or far enough less when
    /// the passes take many times what they may. One stage a second was too
    /// slow for that: 60,000 players came within half a minute on 24 December
    /// 2026, a pass took fifty times its time, and by the time the last stage
    /// was reached thousands had heard nothing for so long that they had given
    /// up and were joining again.
    fn leaner(&self, filled: f32, pass: f32) -> usize {
        let last = STAGES.len() - 1;
        let spent = STAGES[self.stage].allowance() * filled.min(1.0);
        let less = if pass > FAR_OVER { AIM / pass } else { 0.98 };
        let now = STAGES[self.stage].cost_of(spent);
        (self.stage + 1..last).find(|stage| STAGES[*stage].cost_of(spent) < now * less).unwrap_or(last)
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

    /// The clients of a server that stood still for a moment do not answer: their
    /// sessions get nothing, and the passes cost nothing. The clients are about
    /// to come back.
    #[test]
    fn silent_sessions_are_not_room() {
        let mut stages = Stages::default();
        let full = stages.second(pass(50.0));
        for _ in 0..30 {
            assert_eq!(stages.second(Second { served: 0.05, ..pass(0.05) }), full);
        }
        // They are gone for good.
        for _ in 0..FALL_AFTER * STAGES.len() as u32 {
            stages.second(pass(0.01));
        }
        assert_eq!(stages.stage(), 0);
    }

    /// Everybody is alone on a road: a smaller view would save nothing, so the
    /// first thing that a full server does is to send less often.
    #[test]
    fn a_stage_that_saves_nothing_is_passed_over() {
        let mut stages = Stages::default();
        let alone = |stage: usize| 1_300.0 / STAGES[stage].allowance();
        let second = |stages: &mut Stages, pass: f32| {
            let filled = alone(stages.stage());
            stages.second(Second { pass, filled, ..Second::default() })
        };
        for _ in 0..RISE_AFTER {
            second(&mut stages, 0.9);
        }
        assert_eq!(STAGES[stages.stage()].name, "lavish", "first the gift");
        for _ in 0..RISE_AFTER {
            second(&mut stages, 0.9);
        }
        assert_eq!(STAGES[stages.stage()].name, "busy");
        // It takes all of them back when there is time, however far that is.
        for _ in 0..(FALL_AFTER * 5) {
            second(&mut stages, 0.45);
        }
        assert_eq!(stages.stage(), 1);
        // Half of the time at 30 a second is not too much for any of them, but
        // for twice as many it is.
        for _ in 0..100 {
            assert_eq!(second(&mut stages, 0.5), 1);
        }
    }

    /// Twice as many snapshots are only for a server that has nothing better to do.
    #[test]
    fn the_first_stage_is_for_who_has_plenty() {
        let mut stages = Stages::default();
        for _ in 0..100 {
            assert_eq!(stages.second(pass(0.4)), 0, "it has time");
        }
        for _ in 1..RISE_AFTER {
            assert_eq!(stages.second(pass(0.5)), 0);
        }
        assert_eq!(stages.second(pass(0.5)), 1, "half of its time is too much for it");
        // Half of that would be 25 % at 30 a second, and it stays there: 50 % again.
        for _ in 0..100 {
            assert_eq!(stages.second(pass(0.5 * STAGES[1].cost() / STAGES[0].cost())), 1);
        }
        for _ in 0..FALL_AFTER {
            stages.second(pass(0.05));
        }
        assert_eq!(stages.stage(), 0);
        // It has time, but its line does not.
        for _ in 0..RISE_AFTER {
            stages.second(Second { line: 0.6, ..pass(0.05) });
        }
        assert_eq!(stages.stage(), 1);
        for _ in 0..100 {
            assert_eq!(stages.second(Second { line: 0.34, ..pass(0.04) }), 1);
        }
        for _ in 0..FALL_AFTER {
            stages.second(Second { line: 0.02, ..pass(0.02) });
        }
        assert_eq!(stages.stage(), 0);
        // A full line alone makes no other stage rise: the bytes in a snapshot are limited by it.
        let mut stages = Stages { stage: 3, ..Stages::default() };
        for _ in 0..20 {
            assert_eq!(stages.second(Second { line: 1.0, ..pass(0.7) }), 3);
        }
    }

    #[test]
    fn the_stage_rises_before_the_server_is_late_and_falls_when_there_is_room() {
        let mut stages = Stages { stage: 1, ..Stages::default() };
        for _ in 0..100 {
            assert_eq!(stages.second(pass(0.7)), 1, "70 % is fine");
        }
        for _ in 1..RISE_AFTER {
            assert_eq!(stages.second(pass(0.9)), 1, "a bad second is not a trend");
        }
        assert_eq!(stages.second(pass(0.9)), 2);
        // At once when it is far over, and as many stages as it takes.
        let far = stages.second(pass(2.0));
        assert!(STAGES[far].cost() * 2.0 / STAGES[2].cost() < AIM && STAGES[far - 1].cost() * 2.0 / STAGES[2].cost() >= AIM, "{far}");
        // The stage below would need more than there is: it stays.
        for _ in 0..50 {
            assert_eq!(stages.second(pass(FALL_AT * STAGES[far].cost() / STAGES[far - 1].cost() * 1.02)), far);
        }
        let mut seconds = 0;
        while stages.stage() > 0 {
            stages.second(pass(0.1));
            seconds += 1;
        }
        assert_eq!(seconds, far as u32 * FALL_AFTER);
        assert_eq!(stages.second(pass(50.0)), STAGES.len() - 1, "a flood of players");
        // Thousands are coming: what is enough now is not in a second.
        let mut stages = Stages { stage: 1, ..Stages::default() };
        assert_eq!(stages.second(pass(0.6)), 1);
        assert!(stages.second(Second { growth: 3.0, ..pass(0.6) }) > 2);
        // Late for another reason than its own work: one stage.
        let mut stages = Stages { stage: 1, ..Stages::default() };
        assert_eq!(stages.second(Second { pass: 0.5, late: 1.0, ..Second::default() }), 2);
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
        let mut sent = 0.0;
        for second in 0..600u32 {
            let stage = stages.stage();
            let ten = STAGES.iter().position(|stage| stage.hz(30) == 10.0).unwrap();
            // One datagram for everybody, whatever the stage: they are all over the map.
            let filled = STAGES[ten].allowance() / STAGES[stage].allowance();
            let busy = 0.25 * STAGES[ten].every as f32 / STAGES[stage].every as f32;
            let merge = 0.18 * beat(ten) as f32 / beat(stage) as f32;
            let bad = second % 10 < 2;
            stages.second(Second {
                pass: if bad { (busy * 1.9).max(0.87) } else { busy },
                late: if bad { 0.13 } else { 0.0 },
                merge: if bad { 1.3 } else { merge },
                filled,
                ..Second::default()
            });
            sent += STAGES[stages.stage()].hz(30);
        }
        assert!(sent / 600.0 > 19.0, "{} a second", sent / 600.0);
    }

    /// Merges that really take too long: they get rarer, once, and that is all.
    #[test]
    fn long_merges_lower_the_rate_only_as_far_as_it_helps() {
        let mut stages = Stages::default();
        for _ in 0..300 {
            // 70 ms each.
            let merge = 4.2 / beat(stages.stage()) as f32;
            stages.second(Second { pass: 0.1, merge, ..Second::default() });
        }
        assert_eq!(STAGES[stages.stage()].hz(30), 10.0);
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
