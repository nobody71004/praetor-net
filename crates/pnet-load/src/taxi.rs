//! `--taxi X,Y`: one bot with a car, for a test with one real game.
//!
//! It waits at the wheel until somebody sits down beside it, drives a slow
//! round, stops, stays `HOLD` more, gets out and walks off for good. Every
//! change of the seats, as the server reports them, is printed with its time:
//! what the passenger's game does after that has to settle.
//!
//! `--taxi-plan` is another order of things: steps with a comma between them,
//! each with its seconds after a colon.
//!
//! - `wait`: at the wheel, until somebody sits beside it
//! - `drive:S`: its round, or the way in `--taxi-route`, for S seconds
//! - `hold:S`: it stands, and the bot sits at the wheel
//! - `out:S`: the bot gets out and stands beside the door
//! - `in:S`: it gets in again
//! - `off:S`: it walks away from the car
//! - `leave`: it leaves the game, also in the middle of a drive
//! - `gone`: nothing more comes from it, as when its PC is switched off
//!
//! `--taxi-route FILE` has one place a line, `x,y,z`, a tenth of a second
//! between two of them, and its end leads to its beginning. `--taxi-speed 2`
//! drives it twice as fast. It gets going and comes to a stop in two seconds.
//!
//! With `--mirror` it stays where it is, and its car wears what the car of the
//! same model wears that the player drives, preset and parts:
//! his game has to make the copy of this car the same as his own. With
//! `--open-doors S` as well its front doors stand open for S seconds, are shut
//! for as long, and so on.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use pnet_core::client::{Client, ClientEvent, Protocol};
use pnet_core::game_protocol as game;
use pnet_core::proto::KIND_APP8;

/// What it does without `--taxi-plan`.
const PLAN: &str = "wait,drive:12,hold:8,off:12";
/// The driver's body, a pedestrian of the game (the load test's bots wear it too).
const BODY: u64 = 0x6B13_B6B4_3F95_9856;
/// A slow round: 4 m/s on a circle of 9 m.
const SPEED: f32 = 4.0;
const CIRCLE_M: f32 = 9.0;
/// From standing to its speed, and back.
const PACE_S: f32 = 2.0;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Step {
    Settle,
    Claim,
    Wait,
    Drive,
    Hold,
    Out,
    In,
    Off,
    Leave,
    Silent,
    /// The plan is through.
    Done,
}

impl Step {
    fn at_the_wheel(self) -> bool {
        matches!(self, Step::Wait | Step::Drive | Step::Hold | Step::In)
    }
}

/// The plan as it stands in the command line.
fn plan_of(text: &str) -> Result<Vec<(Step, f32)>> {
    text.split(',')
        .map(|part| {
            let (name, seconds) = part.trim().split_once(':').unwrap_or((part.trim(), "0"));
            let step = match name {
                "wait" => Step::Wait,
                "drive" => Step::Drive,
                "hold" => Step::Hold,
                "out" => Step::Out,
                "in" => Step::In,
                "off" => Step::Off,
                "leave" => Step::Leave,
                "gone" => Step::Silent,
                _ => anyhow::bail!("a taxi knows nothing of \"{name}\""),
            };
            Ok((step, seconds.parse().with_context(|| format!("bad seconds in \"{part}\""))?))
        })
        .collect()
}

/// A way that somebody has driven, closed to a round.
struct Route {
    places: Vec<[f32; 3]>,
}

impl Route {
    const STEP_S: f32 = 0.1;

    fn read(text: &str) -> Result<Self> {
        let places = text
            .lines()
            .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
            .map(|line| {
                let at: Vec<f32> = line.split(',').map(|v| v.trim().parse()).collect::<std::result::Result<_, _>>()?;
                let [x, y, z] = at[..] else { anyhow::bail!("not a place: {line}") };
                Ok([x, y, z])
            })
            .collect::<Result<Vec<_>>>()?;
        anyhow::ensure!(places.len() > 8, "a way has more than eight places");
        Ok(Self { places })
    }

    /// Where it is `t` seconds after the beginning.
    fn at(&self, t: f32) -> [f32; 3] {
        let n = self.places.len();
        let along = (t / Self::STEP_S).rem_euclid(n as f32);
        let (i, part) = (along as usize % n, along.fract());
        let (a, b) = (self.places[i], self.places[(i + 1) % n]);
        [0, 1, 2].map(|k| a[k] + (b[k] - a[k]) * part)
    }

    /// Its speed there, over four tenths of a second, so that no step between two places shows.
    fn speed(&self, t: f32) -> [f32; 3] {
        let (a, b) = (self.at(t - 0.2), self.at(t + 0.2));
        [0, 1, 2].map(|k| (b[k] - a[k]) / 0.4)
    }
}

pub fn run(
    server: std::net::SocketAddr,
    public_key: &Path,
    at: [f32; 2],
    height: f32,
    model: u64,
    mirror: bool,
    open_doors: u64,
    plan: Option<&str>,
    route: Option<&Path>,
    faster: f32,
    seconds: u64,
) -> Result<()> {
    let plan = plan_of(plan.unwrap_or(PLAN))?;
    let route = match route {
        Some(file) => Some(Route::read(&std::fs::read_to_string(file).with_context(|| format!("read {}", file.display()))?)?),
        None => None,
    };
    let mut height = height;
    let (mut next, mut way_s, mut pace) = (0usize, 0.0f32, 0.0f32);
    let key = pnet_core::crypto::load_public(public_key)?;
    let mut client = Client::new(&key, server, "Taxi", Protocol::Game).context("start the taxi bot")?;
    client.set_state_v11(Some(pnet_core::client::CellMode::State));
    let start = Instant::now();
    let say = |text: String| println!("TAXI {:7.2} s: {text}", start.elapsed().as_secs_f32());
    let (mut step, mut since) = (Step::Settle, Instant::now());
    let (mut pos, mut yaw) = (at, 0.0f32);
    if let Some(way) = &route {
        let (from, to) = (way.at(0.0), way.speed(0.3));
        (pos, height, yaw) = ([from[0], from[1]], from[2], (-to[0]).atan2(to[1]));
    }
    let (mut car, mut seq, mut vehicle_seq) = (0u64, 0u32, 0u32);
    let mut seats = String::from("nobody");
    let mut last = Instant::now();
    let mut welcomed = false;
    let mut asked = Instant::now();
    let mut wears = String::new();
    let mut doors_were = 0u8;
    let mut passenger = false;
    let script_event = |name: &str, payload: String| {
        game::encode(&game::ClientMessage::ScriptEvent {
            name: name.into(),
            payload,
        })
        .unwrap_or_default()
    };
    while start.elapsed() < Duration::from_secs(seconds) {
        for event in client.tick(start.elapsed().as_millis() as u64) {
            match event {
                ClientEvent::Welcome8 { server_name, .. } => {
                    welcomed = true;
                    since = Instant::now();
                    say(format!("joined {server_name}"));
                }
                ClientEvent::Failed(reason) => {
                    say(format!("FAILED {reason}"));
                    anyhow::bail!("the taxi lost its server: {reason}");
                }
                ClientEvent::App { kind, data } if kind == KIND_APP8 => {
                    let message = pnet_core::proto8::decode_server(&data);
                    if let Some(game::ServerMessage::ScriptEvent { name, payload }) = &message {
                        let look = serde_json::from_str::<(u64, String)>(payload).ok().filter(|(vehicle, look)| *vehicle != car && !look.is_empty());
                        if let Some((vehicle, look)) = look.filter(|_| mirror && name == "leonida:vehicle:look" && car != 0) {
                            if look != wears {
                                let (head, parts) = look.split_at(look.len().min(18));
                                say(format!("vehicle {vehicle} wears {head} and {} parts: mine too", parts.len() / 4));
                                client.send_raw_reliable(KIND_APP8, &script_event("leonida:vehicle:look", format!("[{car},\"{look}\"]")));
                                wears = look;
                            }
                        }
                    }
                    if let Some(game::ServerMessage::Event(event)) = message {
                        match event {
                            game::WorldEvent::VehicleClaimed { vehicle_id, .. } => {
                                car = vehicle_id;
                                say(format!("has car {car}"));
                                (next, step, since) = (0, Step::Claim, Instant::now());
                            }
                            game::WorldEvent::VehicleEnterRejected { reason, .. } => say(format!("refused: {reason}")),
                            game::WorldEvent::VehicleRemoved { vehicle_id } if vehicle_id == car => {
                                say("the car is gone".into())
                            }
                            _ => {}
                        }
                    }
                }
                ClientEvent::State { state, .. } if car != 0 => {
                    let snapshot = state.to_snapshot();
                    if mirror && asked.elapsed() > Duration::from_secs(1) {
                        asked = Instant::now();
                        let others: Vec<String> =
                            snapshot.vehicles.iter().filter(|v| v.id != car && v.model == model).take(40).map(|v| v.id.to_string()).collect();
                        if !others.is_empty() {
                            client.send_raw_reliable(KIND_APP8, &script_event("leonida:vehicle:looks", format!("[{}]", others.join(","))));
                        }
                    }
                    let Some(vehicle) = snapshot.vehicles.iter().find(|v| v.id == car) else {
                        continue;
                    };
                    let mut now: Vec<String> = vehicle
                        .occupants
                        .iter()
                        .map(|o| format!("{}{}", if o.player == client.player_id { "taxi " } else { "" }, o.player) + &format!("@{}", o.seat))
                        .collect();
                    now.sort();
                    let now = if now.is_empty() { "nobody".to_string() } else { now.join(" ") };
                    if now != seats {
                        say(format!("seats: {seats} -> {now}"));
                        seats = now;
                    }
                    passenger = vehicle.occupants.iter().any(|o| o.player != client.player_id);
                }
                _ => {}
            }
        }
        if welcomed && last.elapsed() >= Duration::from_millis(50) {
            let dt = last.elapsed().as_secs_f32().min(0.2);
            last = Instant::now();
            let mut velocity = [0.0f32; 3];
            if step == Step::Settle && since.elapsed() > Duration::from_secs(2) {
                (step, since) = (Step::Claim, Instant::now() - Duration::from_secs(9));
            }
            if step == Step::Claim && car == 0 && since.elapsed() > Duration::from_secs(3) {
                since = Instant::now();
                let claim = game::ClientMessage::Event(game::ClientEvent::ClaimVehicle {
                    claim: 1,
                    model,
                    position: game::Vec3::new(pos[0], pos[1], height),
                    rotation: crate::upright(yaw),
                    seat: 0,
                    npc: 0,
                });
                if let Ok(body) = game::encode(&claim) {
                    client.send_raw_reliable(KIND_APP8, &body);
                }
            }
            // The next thing of the plan: when this one's time is over, and the first as soon as it has its car.
            let lasts = next.checked_sub(1).and_then(|i| plan.get(i)).map_or(0.0, |(_, s)| *s);
            let over = match step {
                _ if next > plan.len() => false,
                Step::Settle => false,
                Step::Claim => car != 0,
                Step::Wait => passenger && !mirror,
                _ => since.elapsed().as_secs_f32() >= lasts,
            };
            if over {
                let was_in = step.at_the_wheel();
                step = plan.get(next).map_or(Step::Done, |(s, _)| *s);
                let for_s = plan.get(next).map_or(0.0, |(_, s)| *s);
                (next, since) = (next + 1, Instant::now());
                say(match step {
                    Step::Wait => "waiting for a passenger".into(),
                    Step::Done => "nothing more to do".into(),
                    _ => format!("{step:?} for {for_s:.0} s at {:.1}, {:.1}", pos[0], pos[1]).to_lowercase(),
                });
                let event = match (was_in, step.at_the_wheel()) {
                    (true, false) if matches!(step, Step::Out | Step::Off) => Some(game::ClientEvent::ExitVehicle),
                    (false, true) => Some(game::ClientEvent::EnterVehicle { vehicle_id: car, seat: 0 }),
                    _ => None,
                };
                if let Some(body) = event.and_then(|e| game::encode(&game::ClientMessage::Event(e)).ok()) {
                    client.send_raw_reliable(KIND_APP8, &body);
                }
                match step {
                    // Beside the driver's door.
                    Step::Out | Step::Off => pos = [pos[0] - yaw.cos() * 1.9, pos[1] - yaw.sin() * 1.9],
                    Step::In => pos = [pos[0] + yaw.cos() * 1.9, pos[1] + yaw.sin() * 1.9],
                    Step::Leave => break,
                    Step::Silent => return Ok(()), // without a word to the server
                    Step::Done if was_in => step = Step::Hold,
                    _ => {}
                }
            }
            pace = match step {
                Step::Drive => (pace + dt / PACE_S).min(1.0),
                _ if step.at_the_wheel() => (pace - dt / PACE_S).max(0.0),
                _ => 0.0,
            };
            match step {
                _ if pace > 0.0 => match &route {
                    Some(way) => {
                        way_s += dt * faster * pace;
                        let (here, speed) = (way.at(way_s), way.speed(way_s));
                        (pos, height) = ([here[0], here[1]], here[2]);
                        velocity = speed.map(|v| v * faster * pace);
                        if speed[0].hypot(speed[1]) > 0.8 {
                            yaw = (-speed[0]).atan2(speed[1]);
                        }
                    }
                    None => {
                        let speed = SPEED * faster * pace;
                        yaw += speed / CIRCLE_M * dt;
                        velocity = [-yaw.sin() * speed, yaw.cos() * speed, 0.0];
                        pos = [pos[0] + velocity[0] * dt, pos[1] + velocity[1] * dt];
                    }
                },
                Step::Off => {
                    velocity = [1.5, 0.0, 0.0];
                    pos[0] += velocity[0] * dt;
                }
                _ => {}
            }
            let driving = car != 0 && step.at_the_wheel();
            let position = game::Vec3::new(pos[0], pos[1], height);
            let velocity = game::Vec3::new(velocity[0], velocity[1], velocity[2]);
            seq = seq.wrapping_add(1);
            client.send_game_player(&game::PlayerInput {
                seq,
                position,
                velocity,
                yaw,
                pitch: 0.0,
                health: 200.0,
                armor: 0.0,
                weapon: 0,
                flags: if driving { game::FLAG_IN_VEHICLE } else { game::FLAG_ON_FOOT },
                vehicle_id: if driving { car } else { 0 },
                seat: 0,
                character_hash: 0,
                // The game draws a player only once it knows their body.
                model: BODY,
            });
            if driving {
                vehicle_seq = vehicle_seq.wrapping_add(1);
                let open = open_doors > 0 && step == Step::Wait && since.elapsed().as_secs() / open_doors % 2 == 1;
                let doors = if open { 0b101 } else { 0 };  // front left and front right, by the title's numbers
                if doors != doors_were {
                    doors_were = doors;
                    say(format!("its doors {}", if open { "open" } else { "shut" }));
                }
                let input = game::ClientMessage::Vehicle(game::VehicleInput {
                    seq: vehicle_seq,
                    vehicle_id: car,
                    position,
                    rotation: crate::upright(yaw),
                    velocity,
                    health: 1000.0,
                    doors,
                    honk: false,
                    engine: true,
                    flags: 1,
                });
                if let Ok(body) = game::encode(&input) {
                    client.send_raw_data(KIND_APP8, &body);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    client.close();
    say("done".into());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plan_is_read_from_the_command_line() {
        let plan = plan_of("wait, drive:70,hold:4,out:20,in:3,leave").unwrap();
        assert_eq!(plan.len(), 6);
        assert_eq!(plan[1], (Step::Drive, 70.0));
        assert!(plan[4].0.at_the_wheel() && !plan[3].0.at_the_wheel());
        assert!(plan_of(PLAN).is_ok());
        assert!(plan_of("fly:3").is_err() && plan_of("drive:fast").is_err());
    }

    #[test]
    fn a_way_goes_round_and_its_end_leads_to_its_beginning() {
        let text: String = (0..100)
            .map(|i| {
                let a = i as f32 / 100.0 * std::f32::consts::TAU;
                format!("{},{},3\n", 50.0 * a.cos(), 50.0 * a.sin())
            })
            .collect();
        let way = Route::read(&text).unwrap();
        for k in 0..250 {
            let t = k as f32 * 0.1 + 0.03;
            let (at, speed) = (way.at(t), way.speed(t));
            assert!((at[0].hypot(at[1]) - 50.0).abs() < 0.1, "{at:?}");
            // 2 pi 50 m in 10 s
            assert!((speed[0].hypot(speed[1]) - 31.4).abs() < 0.5, "{speed:?}");
        }
        assert!(Route::read("1,2\n").is_err() && Route::read("1,2,3").is_err());
    }
}
