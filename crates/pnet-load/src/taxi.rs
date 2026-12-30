//! `--taxi X,Y`: one bot with a car, for a test with one real game.
//!
//! It waits at the wheel until somebody sits down beside it, drives a slow
//! round, stops, stays `HOLD` more, gets out and walks off for good. Every
//! change of the seats, as the server reports them, is printed with its time:
//! what the passenger's game does after that has to settle.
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

const HOLD: Duration = Duration::from_secs(8);
const DRIVE: Duration = Duration::from_secs(12);
/// A slow round: 4 m/s on a circle of 9 m.
/// The driver's body, a pedestrian of the game (the load test's bots wear it too).
const BODY: u64 = 0x6B13_B6B4_3F95_9856;
const SPEED: f32 = 4.0;
const CIRCLE_M: f32 = 9.0;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Step {
    Settle,
    Claim,
    Wait,
    Drive,
    Hold,
    Gone,
}

pub fn run(
    server: std::net::SocketAddr,
    public_key: &Path,
    at: [f32; 2],
    height: f32,
    model: u64,
    mirror: bool,
    open_doors: u64,
    seconds: u64,
) -> Result<()> {
    let key = pnet_core::crypto::load_public(public_key)?;
    let mut client = Client::new(&key, server, "Taxi", Protocol::Game).context("start the taxi bot")?;
    client.set_state_v11(Some(pnet_core::client::CellMode::State));
    let start = Instant::now();
    let say = |text: String| println!("TAXI {:7.2} s: {text}", start.elapsed().as_secs_f32());
    let (mut step, mut since) = (Step::Settle, Instant::now());
    let (mut pos, mut yaw) = (at, 0.0f32);
    let (mut car, mut seq, mut vehicle_seq) = (0u64, 0u32, 0u32);
    let mut seats = String::from("nobody");
    let mut last = Instant::now();
    let mut welcomed = false;
    let mut asked = Instant::now();
    let mut wears = String::new();
    let mut doors_were = 0u8;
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
                                say(format!("has car {car}; waiting for a passenger"));
                                (step, since) = (Step::Wait, Instant::now());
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
                    let passenger = vehicle.occupants.iter().any(|o| o.player != client.player_id);
                    if step == Step::Wait && passenger && !mirror {
                        say("a passenger is in; driving a round".into());
                        (step, since) = (Step::Drive, Instant::now());
                    }
                }
                _ => {}
            }
        }
        if welcomed && last.elapsed() >= Duration::from_millis(50) {
            let dt = last.elapsed().as_secs_f32().min(0.2);
            last = Instant::now();
            let mut velocity = [0.0f32; 2];
            match step {
                Step::Settle if since.elapsed() > Duration::from_secs(2) => {
                    (step, since) = (Step::Claim, Instant::now() - Duration::from_secs(9));
                }
                Step::Claim if since.elapsed() > Duration::from_secs(3) => {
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
                Step::Drive => {
                    // Back where it began after whole rounds, so it stops at the same place.
                    yaw += SPEED / CIRCLE_M * dt;
                    velocity = [-yaw.sin() * SPEED, yaw.cos() * SPEED];
                    pos = [pos[0] + velocity[0] * dt, pos[1] + velocity[1] * dt];
                    if since.elapsed() > DRIVE {
                        say("stopped".into());
                        (step, since) = (Step::Hold, Instant::now());
                    }
                }
                Step::Hold if since.elapsed() > HOLD => {
                    say("gets out for good".into());
                    if let Ok(body) = game::encode(&game::ClientMessage::Event(game::ClientEvent::ExitVehicle)) {
                        client.send_raw_reliable(KIND_APP8, &body);
                    }
                    (step, since) = (Step::Gone, Instant::now());
                }
                Step::Gone if since.elapsed() < Duration::from_secs(12) => {
                    velocity = [1.5, 0.0];
                    pos[0] += velocity[0] * dt;
                }
                _ => {}
            }
            let driving = matches!(step, Step::Wait | Step::Drive | Step::Hold);
            let position = game::Vec3::new(pos[0], pos[1], height);
            let velocity = game::Vec3::new(velocity[0], velocity[1], 0.0);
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
