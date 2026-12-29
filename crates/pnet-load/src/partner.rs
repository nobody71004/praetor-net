//! `--partner X,Y`: one bot with a car, for a test of cars beside each other
//! with one real game (`autotest=freeroam-cars`).
//!
//! It waits near X,Y until a player's car stands still, and puts a car of the
//! same model `AHEAD_M` in front of it, pointing the same way. Then:
//!
//! 1. it stands,
//! 2. drives away in a straight line and comes back in reverse,
//! 3. waits to be run into, takes its share of the push as a real game would,
//!    and rolls out,
//! 4. gets out and walks aside, and tells how the empty car goes from there: only
//!    another game can move it then.
//!
//! Its states are numbered by the clock and sent sixty times a second, as a
//! game's are.

use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use pnet_core::client::{Client, ClientEvent, Protocol};
use pnet_core::game_protocol as game;
use pnet_core::pace;
use pnet_core::proto::KIND_APP8;
use pnet_core::proto10::true_rotation;

const BODY: u64 = 0x6B13_B6B4_3F95_9856;
const AHEAD_M: f32 = 14.0;
/// From the middle of one car to the middle of the other when they touch.
const LENGTH_M: f32 = 5.0;
/// Rolling out after a push, in m/s².
const ROLL: f32 = 4.0;
/// What two equal cars keep of a crash: a little more than half goes over.
const SHARE: f32 = 0.55;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Step {
    Look,
    Claim,
    Stand,
    Round,
    Ready,
    Pushed,
    Rest,
    Out,
}

/// Away and back: where it is after `t` seconds, and how fast.
fn round(t: f32) -> Option<(f32, f32)> {
    const UP: f32 = 4.0;
    const TOP: f32 = 12.0;
    const HOLD: f32 = 2.5;
    const DOWN: f32 = 5.0;
    const WAIT: f32 = 1.6;
    let (t1, t2) = (TOP / UP, TOP / DOWN);
    let one = t1 + HOLD + t2;
    let way = |t: f32| {
        if t < t1 {
            (UP * t * t / 2.0, UP * t)
        } else if t < t1 + HOLD {
            (TOP * t1 / 2.0 + TOP * (t - t1), TOP)
        } else {
            let left = (one - t).max(0.0);
            (TOP * t1 / 2.0 + TOP * HOLD + TOP * t2 / 2.0 - DOWN * left * left / 2.0, DOWN * left)
        }
    };
    let far = way(one).0;
    match t {
        t if t < one => Some(way(t)),
        t if t < one + WAIT => Some((far, 0.0)),
        t if t < 2.0 * one + WAIT => {
            let (s, v) = way(t - one - WAIT);
            Some((far - s, -v))
        }
        _ => None,
    }
}

fn forward(q: game::Quat) -> [f32; 3] {
    [2.0 * (q.x * q.y - q.w * q.z), 1.0 - 2.0 * (q.x * q.x + q.z * q.z), 2.0 * (q.y * q.z + q.w * q.x)]
}

fn yaw_of(f: [f32; 3]) -> f32 {
    (-f[0]).atan2(f[1])
}

pub fn run(server: std::net::SocketAddr, public_key: &Path, name: &str, at: [f32; 2], height: f32, seconds: u64) -> Result<()> {
    let key = pnet_core::crypto::load_public(public_key)?;
    let mut client = Client::new(&key, server, name, Protocol::Game).context("start the partner bot")?;
    client.set_state_v11(Some(pnet_core::client::CellMode::State));
    let start = Instant::now();
    let say = |text: String| println!("PARTNER {:7.2} s: {text}", start.elapsed().as_secs_f32());
    let mut step = Step::Look;
    let mut since = Instant::now();
    let mut feet = [at[0], at[1], height];
    // Where the car was put, which way it points, and how far along it is.
    let (mut base, mut turn, mut dir, mut model) = ([0.0f32; 3], game::Quat { x: 0.0, y: 0.0, z: 0.0, w: 1.0 }, [0.0f32, 1.0, 0.0], 0u64);
    let (mut s, mut v) = (0.0f32, 0.0f32);
    let (mut other, mut still_since): (Option<(f32, f32)>, Option<(u64, Instant)>) = (None, None);
    let mut touching = false;
    let (mut car, mut seq, mut vehicle_seq) = (0u64, 0u32, 0u32);
    let mut empty: Option<([f32; 3], [f32; 3], f32)> = None; // where it was left, where it is, the largest step
    let (mut told, mut last, mut next) = (Instant::now(), Instant::now(), Instant::now());
    let mut welcomed = false;
    while start.elapsed() < Duration::from_secs(seconds) {
        for event in client.tick(start.elapsed().as_millis() as u64) {
            match event {
                ClientEvent::Welcome8 { server_name, .. } => {
                    welcomed = true;
                    say(format!("joined {server_name}; waiting for a car that stands still"));
                }
                ClientEvent::Failed(reason) => {
                    say(format!("FAILED {reason}"));
                    anyhow::bail!("the partner lost its server: {reason}");
                }
                ClientEvent::App { kind, data } if kind == KIND_APP8 => {
                    if let Some(game::ServerMessage::Event(event)) = pnet_core::proto8::decode_server(&data) {
                        match event {
                            game::WorldEvent::VehicleClaimed { vehicle_id, .. } if step == Step::Claim => {
                                car = vehicle_id;
                                say(format!("car {car} stands at {:.1}, {:.1}, {:.1}", base[0], base[1], base[2]));
                                (step, since) = (Step::Stand, Instant::now());
                            }
                            game::WorldEvent::VehicleEnterRejected { reason, .. } => say(format!("refused: {reason}")),
                            game::WorldEvent::VehicleRemoved { vehicle_id } if vehicle_id == car && car != 0 => say("the car is gone".into()),
                            _ => {}
                        }
                    }
                }
                ClientEvent::State { state, .. } => {
                    let snapshot = state.to_snapshot();
                    let theirs = snapshot.vehicles.iter().find(|x| x.id != car && x.occupants.iter().any(|o| o.seat == 0 && o.player != client.player_id));
                    if let Some(x) = theirs {
                        let speed = (x.velocity.x.powi(2) + x.velocity.y.powi(2)).sqrt();
                        if step == Step::Look {
                            // Turned on the spot counts as moved. A snapshot has the adapter's form of a rotation, radians taken
                            // for degrees; what is sent has it too, but the nose of the car is in the real one.
                            let (now, was) = (true_rotation(x.rotation), true_rotation(turn));
                            let turned = (now.x * was.x + now.y * was.y + now.z * was.z + now.w * was.w).abs() < 0.9999;
                            turn = x.rotation;
                            match still_since {
                                Some((id, at)) if id == x.id && speed < 0.15 && !turned => {
                                    if at.elapsed() > Duration::from_secs(5) {
                                        (model, dir) = (x.model, forward(now));
                                        base = [
                                            x.position.x + dir[0] * AHEAD_M,
                                            x.position.y + dir[1] * AHEAD_M,
                                            x.position.z + dir[2] * AHEAD_M,
                                        ];
                                        feet = base;
                                        say(format!("found car {} ({:016x}); mine goes {AHEAD_M} m in front of it", x.id, x.model));
                                        // Not at once: the server has to know first that this player is there.
                                        (step, since) = (Step::Claim, Instant::now() - Duration::from_secs(2));
                                    }
                                }
                                _ => still_since = (speed < 0.15).then(|| (x.id, Instant::now())),
                            }
                        }
                        let along = (x.position.x - base[0]) * dir[0] + (x.position.y - base[1]) * dir[1];
                        other = Some((along, x.velocity.x * dir[0] + x.velocity.y * dir[1]));
                    }
                    if let (Step::Out, Some(mine)) = (step, snapshot.vehicles.iter().find(|x| x.id == car)) {
                        let now = [mine.position.x, mine.position.y, mine.position.z];
                        let (left, was, largest) = empty.get_or_insert((now, now, 0.0));
                        let far = |a: [f32; 3], b: [f32; 3]| (a[0] - b[0]).hypot(a[1] - b[1]).hypot(a[2] - b[2]);
                        *largest = largest.max(far(now, *was));
                        *was = now;
                        if told.elapsed() > Duration::from_millis(500) {
                            told = Instant::now();
                            say(format!("the empty car is {:.2} m from where it was left; largest step {:.2} m", far(now, *left), largest));
                        }
                    }
                }
                _ => {}
            }
        }
        if welcomed && Instant::now() >= next {
            next = Instant::now() + Duration::from_micros(16_000);
            let dt = last.elapsed().as_secs_f32().min(0.1);
            last = Instant::now();
            match step {
                Step::Claim if since.elapsed() > Duration::from_secs(3) => {
                    since = Instant::now();
                    let claim = game::ClientMessage::Event(game::ClientEvent::ClaimVehicle {
                        claim: 1,
                        model,
                        position: game::Vec3::new(base[0], base[1], base[2]),
                        rotation: turn,
                        seat: 0,
                        npc: 0,
                    });
                    if let Ok(body) = game::encode(&claim) {
                        client.send_raw_reliable(KIND_APP8, &body);
                    }
                }
                Step::Stand if since.elapsed() > Duration::from_secs(8) => {
                    say("drives away and comes back".into());
                    (step, since) = (Step::Round, Instant::now());
                }
                Step::Round => match round(since.elapsed().as_secs_f32()) {
                    Some(now) => (s, v) = now,
                    None => {
                        (s, v) = (0.0, 0.0);
                        say("is back; run into me".into());
                        (step, since) = (Step::Ready, Instant::now());
                    }
                },
                Step::Ready | Step::Pushed => {
                    if let Some((along, speed)) = other {
                        // The word on the other car is a moment old.
                        let gap = s - (along + speed * 0.04);
                        if !touching && gap < LENGTH_M && speed - v > 0.5 {
                            touching = true;
                            let closing = speed - v;
                            v += closing * SHARE;
                            say(format!("hit at {closing:.1} m/s; rolls off at {v:.1}"));
                            (step, since) = (Step::Pushed, Instant::now());
                        }
                        touching &= gap < LENGTH_M + 0.3;
                    }
                    s += v * dt;
                    v = (v.abs() - ROLL * dt).max(0.0) * v.signum();
                    let late = step == Step::Ready && since.elapsed() > Duration::from_secs(90);
                    if (step == Step::Pushed && v == 0.0) || late {
                        say(if late { "nobody came".into() } else { format!("rests {s:.2} m further") });
                        (step, since) = (Step::Rest, Instant::now());
                    }
                }
                Step::Rest if since.elapsed() > Duration::from_secs(5) => {
                    if let Ok(body) = game::encode(&game::ClientMessage::Event(game::ClientEvent::ExitVehicle)) {
                        client.send_raw_reliable(KIND_APP8, &body);
                    }
                    say("gets out and walks aside; the car is empty".into());
                    (step, since) = (Step::Out, Instant::now());
                    feet = [base[0] + dir[0] * s, base[1] + dir[1] * s, base[2] + dir[2] * s];
                }
                _ => {}
            }
            let driving = matches!(step, Step::Stand | Step::Round | Step::Ready | Step::Pushed | Step::Rest);
            let mut velocity = [0.0f32; 3];
            if driving {
                velocity = [dir[0] * v, dir[1] * v, dir[2] * v];
                feet = [base[0] + dir[0] * s, base[1] + dir[1] * s, base[2] + dir[2] * s + 0.45];
            } else if step == Step::Out && since.elapsed() < Duration::from_secs(8) {
                velocity = [dir[1] * 1.5, -dir[0] * 1.5, 0.0];
                feet = [feet[0] + velocity[0] * dt, feet[1] + velocity[1] * dt, feet[2]];
            }
            let unix_ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64() * 1_000.0).unwrap_or_default();
            let there = |from: [f32; 3], number: u32| {
                let rest = (pace::stamp_rest_ms(unix_ms, number) / 1_000.0) as f32;
                game::Vec3::new(from[0] + velocity[0] * rest, from[1] + velocity[1] * rest, from[2] + velocity[2] * rest)
            };
            seq = pace::stamp(unix_ms, seq);
            client.send_game_player(&game::PlayerInput {
                seq,
                position: there(feet, seq),
                velocity: game::Vec3::new(velocity[0], velocity[1], velocity[2]),
                yaw: yaw_of(dir),
                pitch: 0.0,
                health: 200.0,
                armor: 0.0,
                weapon: 0,
                flags: if driving { game::FLAG_IN_VEHICLE } else { game::FLAG_ON_FOOT },
                vehicle_id: if driving { car } else { 0 },
                seat: 0,
                character_hash: 0,
                model: BODY,
            });
            if driving {
                vehicle_seq = pace::stamp(unix_ms, vehicle_seq);
                let input = game::ClientMessage::Vehicle(game::VehicleInput {
                    seq: vehicle_seq,
                    vehicle_id: car,
                    position: there([feet[0], feet[1], feet[2] - 0.45], vehicle_seq),
                    rotation: turn,
                    velocity: game::Vec3::new(velocity[0], velocity[1], velocity[2]),
                    health: 1000.0,
                    doors: 0,
                    honk: false,
                    engine: true,
                    flags: 1,
                });
                if let Ok(body) = game::encode(&input) {
                    client.send_raw_data(KIND_APP8, &body);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    client.close();
    say("done".into());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn away_and_back_without_a_jump() {
        let (mut t, mut was, mut far) = (0.0f32, (0.0f32, 0.0f32), 0.0f32);
        while let Some(now) = round(t) {
            assert!((now.0 - was.0 - (now.1 + was.1) / 2.0 * 0.01).abs() < 0.002, "at {t}: {was:?} -> {now:?}");
            assert!((now.1 - was.1).abs() < 0.06);
            far = far.max(now.0);
            was = now;
            t += 0.01;
        }
        assert!(was.0.abs() < 0.02 && was.1.abs() < 0.06 && (60.0..65.0).contains(&far), "{was:?}, {far}");
    }

    #[test]
    fn forward_is_the_nose_of_the_car() {
        let half = 0.4f32;
        let q = game::Quat { x: 0.0, y: 0.0, z: half.sin(), w: half.cos() };
        let f = forward(q);
        assert!((yaw_of(f) - 0.8).abs() < 1e-4 && f[2].abs() < 1e-6, "{f:?}");
        // As it comes in a snapshot.
        let f = forward(true_rotation(pnet_core::proto10::adapter_rotation(q)));
        assert!((yaw_of(f) - 0.8).abs() < 1e-3 && f[2].abs() < 1e-3, "{f:?}");
    }
}
