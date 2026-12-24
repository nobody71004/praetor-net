//! When a client's own state goes to the server.
//!
//! A datagram costs the server the same work whatever is in it, and a full
//! server reads more of them than it sends: at 60,000 players it was three to
//! four times as many. So a client tells what others can see, when they can
//! see it:
//!
//! * While the player moves, as often as the server passes it on
//!   (`Client::input_spacing_ms`).
//! * Four times a second while nothing changes, once the server has heard it
//!   three times: the one that says "I stopped" may get lost, and the others
//!   would see the player run on.
//! * In a vehicle half as often: where the player is follows from the
//!   vehicle's own state, which its driver sends.
//! * At once, within the caller's own limit, when something happens: a shot, a
//!   jump, another weapon, a hit taken, a door.
//!
//! And its number says when it was taken ([`stamp`]).

use crate::game_protocol::{PlayerInput, Vec3, VehicleInput};

/// A state's number counts two milliseconds of the server's clock from here:
/// 22 December 2026, in Unix milliseconds.
pub const STAMP_EPOCH_MS: f64 = 1_798_000_000_000.0;
pub const STAMP_UNIT_MS: f64 = 2.0;

/// The number of a state that was taken at `ms` (Unix milliseconds of the
/// server, as well as the client knows them; from there on by a steady clock).
/// Always newer than `last`, and never with the same last eight bits: those are
/// all that others get (`proto11`), and they take equal ones for one state. With
/// them they know the time between two states, whatever the way did to it.
pub fn stamp(ms: f64, last: u32) -> u32 {
    let mut n = ticks(ms);
    if last != 0 && n.wrapping_sub(last) as i32 <= 0 {
        n = last.wrapping_add(1);
    }
    if last != 0 && n.wrapping_sub(last) & 255 == 0 {
        n = n.wrapping_add(1);
    }
    n.max(1)
}

/// Milliseconds from `ms` to the moment its number says: move the position
/// along by that, and nothing is lost to the rounding.
pub fn stamp_rest_ms(ms: f64, stamp: u32) -> f64 {
    let whole = ((ms - STAMP_EPOCH_MS) / STAMP_UNIT_MS).floor();
    let off = (stamp.wrapping_sub(ticks(ms)) as i32 as f64 + whole) * STAMP_UNIT_MS - (ms - STAMP_EPOCH_MS);
    if off.abs() <= 4.0 * STAMP_UNIT_MS {
        off
    } else {
        0.0
    }
}

fn ticks(ms: f64) -> u32 {
    ((ms - STAMP_EPOCH_MS).max(0.0) / STAMP_UNIT_MS) as u64 as u32
}

/// Between two states that say the same.
const STILL_MS: u64 = 250;
/// How often the same is said at the usual pace first.
const REPEATS: u8 = 2;
/// Between two states of somebody in a vehicle, at most.
const SEATED_MS: u64 = 500;
/// Between two events while the server asks for less.
const EVENT_MS: u64 = 100;
/// What a client sends confirms what it received, up to 32 datagrams back. It
/// does not wait until that many came.
const UNCONFIRMED: u32 = 12;

/// What decides besides the state itself.
#[derive(Clone, Copy, Debug, Default)]
pub struct Need {
    pub now_ms: u64,
    /// The caller's own limit.
    pub least_ms: u64,
    /// What the server asks for (`Client::input_spacing_ms`).
    pub asked_ms: u64,
    /// Datagrams that came since the last one went out
    /// (`Client::unconfirmed`).
    pub unconfirmed: u32,
}

/// Paces the player's state and that of the vehicle they drive.
#[derive(Debug, Default)]
pub struct Pace {
    /// The last state that went out, when, and how often it had been said.
    player: Option<(PlayerInput, u64, u8)>,
    vehicle: Option<(VehicleInput, u64, u8)>,
}

fn near(a: Vec3, b: Vec3, within: f32) -> bool {
    (a.x - b.x).abs() < within && (a.y - b.y).abs() < within && (a.z - b.z).abs() < within
}

/// When the next state is due after one that was at `last`, or `None` before
/// that. The game makes one every frame or two, so the time that counts is
/// when one was due, not when one came: else every wait would be rounded up.
fn due(need: &Need, last: u64, event: bool, still: bool, share: u64) -> Option<u64> {
    let moving = need.asked_ms.max(need.least_ms);
    let wait = if event {
        need.least_ms.max(need.asked_ms.min(EVENT_MS))
    } else if need.unconfirmed >= UNCONFIRMED {
        moving
    } else if still {
        moving.max(STILL_MS)
    } else {
        (moving * share).min(moving.max(SEATED_MS))
    };
    let late = need.now_ms.checked_sub(last + wait)?;
    Some(if event || late > wait / 2 { need.now_ms } else { last + wait })
}

impl Pace {
    /// Whether this state of the player goes out now.
    pub fn player(&mut self, input: &PlayerInput, need: Need) -> bool {
        let mut said = 0;
        let at = self.player.as_ref().map_or(Some(need.now_ms), |(last, sent, before)| {
            let event = last.flags != input.flags
                || last.weapon != input.weapon
                || last.vehicle_id != input.vehicle_id
                || last.seat != input.seat
                || last.model != input.model
                || last.character_hash != input.character_hash
                || (last.health - input.health).abs() >= 1.0
                || (last.armor - input.armor).abs() >= 1.0;
            let still = near(last.position, input.position, 0.01)
                && near(last.velocity, input.velocity, 0.05)
                && (last.yaw - input.yaw).abs() < 0.01
                && (last.pitch - input.pitch).abs() < 0.01;
            let share = if input.vehicle_id != 0 { 2 } else { 1 };
            said = if still { before.saturating_add(1) } else { 0 };
            due(&need, *sent, event, said > REPEATS, share)
        });
        if let Some(at) = at {
            self.player = Some((input.clone(), at, said));
        }
        at.is_some()
    }

    /// Whether this state of the vehicle goes out now.
    pub fn vehicle(&mut self, input: &VehicleInput, need: Need) -> bool {
        let mut said = 0;
        let at = self.vehicle.as_ref().map_or(Some(need.now_ms), |(last, sent, before)| {
            let event = last.vehicle_id != input.vehicle_id
                || last.doors != input.doors
                || last.honk != input.honk
                || last.engine != input.engine
                || last.flags != input.flags
                || (last.health - input.health).abs() >= 1.0;
            let (a, b) = (last.rotation, input.rotation);
            let turned = (a.x - b.x).abs() + (a.y - b.y).abs() + (a.z - b.z).abs() + (a.w - b.w).abs();
            let still = near(last.position, input.position, 0.01) && near(last.velocity, input.velocity, 0.05) && turned < 0.002;
            said = if still { before.saturating_add(1) } else { 0 };
            due(&need, *sent, event, said > REPEATS, 1)
        });
        if let Some(at) = at {
            self.vehicle = Some((input.clone(), at, said));
        }
        at.is_some()
    }

    /// Another session: everything is news to it.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::game_protocol::{Quat, FLAG_JUMPING, FLAG_ON_FOOT};

    fn player(x: f32) -> PlayerInput {
        PlayerInput {
            seq: 0,
            position: Vec3::new(x, 0.0, 0.0),
            velocity: Vec3::new(0.0, 0.0, 0.0),
            yaw: 0.0,
            pitch: 0.0,
            health: 100.0,
            armor: 0.0,
            weapon: 0,
            flags: FLAG_ON_FOOT,
            vehicle_id: 0,
            seat: 0,
            character_hash: 1,
            model: 1,
        }
    }

    /// States that go out in ten seconds when the game makes one every 33 ms.
    fn in_ten_seconds(asked_ms: u64, unconfirmed: u32, mut state: impl FnMut(u64) -> PlayerInput) -> usize {
        let mut pace = Pace::default();
        (0..10_000u64)
            .step_by(33)
            .filter(|&now_ms| pace.player(&state(now_ms), Need { now_ms, least_ms: 25, asked_ms, unconfirmed }))
            .count()
    }

    /// `mod/tests/playout_test.cpp` has the same for the game's side.
    #[test]
    fn a_number_is_a_moment() {
        let day = STAMP_EPOCH_MS + 86_400_000.0;
        assert_eq!(stamp(day, 0), 43_200_000);
        assert_eq!(stamp(day + 33.0, 43_200_000), 43_200_016);
        assert!((stamp_rest_ms(day + 33.0, 43_200_016) + 1.0).abs() < 1e-3);
        // Twice in one moment, back in time, exactly a round later.
        assert_eq!(stamp(day, 43_200_000), 43_200_001);
        assert_eq!(stamp(day - 500.0, 43_200_000), 43_200_001);
        assert_eq!(stamp(day + 512.0, 43_200_000), 43_200_257);
        // They go round after 99 days.
        let around = STAMP_EPOCH_MS + 4_294_967_296.0 * STAMP_UNIT_MS;
        let before = stamp(around - 10.0, 0);
        let after = stamp(around + 30.0, before);
        assert!(before > 4_294_967_000 && after < 100, "{before} {after}");
        assert!(stamp_rest_ms(around + 31.0, after) <= 0.0);
    }

    #[test]
    fn a_moving_player_is_told_as_often_as_it_is_passed_on() {
        let run = |now: u64| player(now as f32 * 0.005);
        assert_eq!(in_ten_seconds(0, 0, run), 304, "all of them");
        assert!((95..=101).contains(&in_ten_seconds(100, 0, run)));
        assert!((37..=41).contains(&in_ten_seconds(250, 0, run)));
        // In a vehicle half of them.
        let ride = |now: u64| PlayerInput { vehicle_id: 7, seat: 1, ..player(now as f32 * 0.02) };
        assert!((150..=153).contains(&in_ten_seconds(0, 0, ride)));
        assert!((19..=21).contains(&in_ten_seconds(250, 0, ride)));
    }

    #[test]
    fn one_who_stands_is_told_four_times_a_second() {
        assert!((39..=43).contains(&in_ten_seconds(0, 0, |_| player(5.0))));
        // Unless what came has to be confirmed.
        assert_eq!(in_ten_seconds(0, 12, |_| player(5.0)), 304);
    }

    #[test]
    fn what_happens_goes_out_at_once() {
        let need = |now_ms: u64, asked_ms: u64| Need { now_ms, least_ms: 25, asked_ms, unconfirmed: 0 };
        let mut pace = Pace::default();
        // Where somebody stopped is said three times, then rarely.
        for now in [1_000, 1_033, 1_066] {
            assert!(pace.player(&player(0.0), need(now, 0)));
        }
        assert!(!pace.player(&player(0.0), need(1_100, 0)));
        assert!(!pace.player(&player(0.0), need(1_250, 0)));
        let jump = PlayerInput { flags: FLAG_ON_FOOT | FLAG_JUMPING, ..player(0.0) };
        assert!(pace.player(&jump, need(1_266, 0)));
        // A hit, while the server asks for four a second.
        let hurt = PlayerInput { health: 80.0, ..jump.clone() };
        assert!(!pace.player(&hurt, need(1_300, 250)), "ten a second at most then");
        assert!(pace.player(&hurt, need(1_370, 250)));
        // A new session starts over.
        pace.reset();
        assert!(pace.player(&hurt, need(1_371, 250)));
    }

    #[test]
    fn a_parked_car_is_told_less_often_than_a_moving_one() {
        let car = |x: f32, honk: bool| VehicleInput {
            seq: 0,
            vehicle_id: 7,
            position: Vec3::new(x, 0.0, 0.0),
            rotation: Quat { x: 0.0, y: 0.0, z: 0.0, w: 1.0 },
            velocity: Vec3::new(0.0, 0.0, 0.0),
            health: 1000.0,
            doors: 0,
            honk,
            engine: true,
            flags: 1,
        };
        let count = |speed: f32| {
            let mut pace = Pace::default();
            (0..10_000u64)
                .step_by(33)
                .filter(|&now_ms| pace.vehicle(&car(now_ms as f32 * speed, false), Need { now_ms, least_ms: 25, ..Need::default() }))
                .count()
        };
        assert_eq!(count(0.02), 304);
        assert!((39..=43).contains(&count(0.0)));
        let mut pace = Pace::default();
        assert!(pace.vehicle(&car(0.0, false), Need { now_ms: 1_000, least_ms: 25, ..Need::default() }));
        assert!(pace.vehicle(&car(0.0, true), Need { now_ms: 1_033, least_ms: 25, ..Need::default() }), "the horn");
    }
}
