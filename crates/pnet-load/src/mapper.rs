//! `--mapper X,Y`: bots that use the map kit (`leonida:map`, docs/MAP.md), for a test with one real game.
//!
//! * Four painters stand in a row at X,Y and put every kind of marker on the map, nine each, in a grid north of them. The
//!   last one is down for half of every minute.
//! * The chauffeur waits in a car beside them. Once somebody real sits in it, it sets a destination, changes it, and takes
//!   it away; whatever the passenger sets is printed.
//! * The rider gets into any vehicle a real player drives (seat 1), waits, and sets a destination of its own once.
//!
//! Every marker of a real player, every destination and every change of the seats is printed with its time.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use pnet_core::client::{CellMode, Client, ClientEvent, Protocol};
use pnet_core::game_protocol as game;
use pnet_core::proto::KIND_APP8;

const MAP: &str = "leonida:map";
const BODY: u64 = 0x6B13_B6B4_3F95_9856;
const PAINTERS: usize = 4;
const EACH: usize = 9;
const KINDS: [&str; 36] = [
    "star", "heart", "diamond", "circle", "square", "triangle", "danger", "attention", "info", "target", "cash", "chest", "gun", "car", "boat", "plane",
    "home", "food", "fuel", "clothes", "parking", "fish", "clock", "wanted", "fire", "skull", "party", "burger", "beer", "police", "camera", "eyes",
    "thumbsup", "bomb", "money", "phone",
];
const COLOURS: [&str; 10] = ["pink", "red", "orange", "yellow", "green", "teal", "blue", "purple", "white", "grey"];

#[derive(Clone, Copy, PartialEq)]
enum Role {
    Painter(usize),
    Chauffeur,
    Rider,
}

/// The bots' own numbers, so that they know who is real.
static OURS: [AtomicU64; PAINTERS + 2] = [const { AtomicU64::new(0) }; PAINTERS + 2];

#[allow(clippy::too_many_arguments)]
pub fn run(server: std::net::SocketAddr, public_key: &Path, at: [f32; 2], height: f32, car: u64, spacing: f32, tag: &str, seconds: u64) -> Result<()> {
    let roles: Vec<Role> = (0..PAINTERS).map(Role::Painter).chain([Role::Chauffeur, Role::Rider]).collect();
    std::thread::scope(|scope| {
        let bots: Vec<_> = roles
            .into_iter()
            .enumerate()
            .map(|(number, role)| scope.spawn(move || Bot::run(server, public_key, role, number, at, height, car, spacing, tag, seconds)))
            .collect();
        bots.into_iter().try_for_each(|bot| bot.join().unwrap_or_else(|_| anyhow::bail!("a map bot panicked")))
    })
}

fn upright(yaw: f32) -> game::Quat {
    let (sin, cos) = (yaw / 2.0).sin_cos();
    game::Quat { x: 0.0, y: 0.0, z: sin, w: cos }
}

struct Bot {
    client: Client,
    name: String,
    start: Instant,
}

impl Bot {
    fn say(&self, text: impl std::fmt::Display) {
        println!("{} {:7.2} s: {text}", self.name.to_uppercase(), self.start.elapsed().as_secs_f32());
    }
    fn map(&mut self, row: String) {
        let event = game::ClientMessage::ScriptEvent { name: MAP.into(), payload: row };
        if let Ok(body) = game::encode(&event) {
            self.client.send_raw_reliable(KIND_APP8, &body);
        }
    }
    fn event(&mut self, event: game::ClientEvent) {
        if let Ok(body) = game::encode(&game::ClientMessage::Event(event)) {
            self.client.send_raw_reliable(KIND_APP8, &body);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn run(server: std::net::SocketAddr, public_key: &Path, role: Role, number: usize, at: [f32; 2], height: f32, car_model: u64, spacing: f32, tag: &str, seconds: u64) -> Result<()> {
        let key = pnet_core::crypto::load_public(public_key)?;
        let name = match role {
            Role::Painter(n) => format!("Painter{}{tag}", n + 1),
            Role::Chauffeur => format!("Chauffeur{tag}"),
            Role::Rider => format!("Rider{tag}"),
        };
        let mut client = Client::new(&key, server, &name, Protocol::Game).context("start a map bot")?;
        client.set_state_v11(Some(CellMode::State));
        let mut bot = Bot { client, name, start: Instant::now() };
        let place = match role {
            Role::Painter(n) => [at[0] + 2.0 * n as f32, at[1]],
            Role::Chauffeur => [at[0] + 14.0, at[1]],
            Role::Rider => [at[0] - 3.0, at[1]],
        };
        let mut pos = game::Vec3::new(place[0], place[1], height);
        let (mut welcomed, mut last, mut seq, mut vehicle_seq) = (None::<Instant>, Instant::now(), 0u32, 0u32);
        let (mut asked, mut drawn, mut good, mut refused) = (false, 0usize, 0usize, 0usize);
        // The vehicle they are in and their seat; the chauffeur's own.
        let (mut car, mut seat, mut claimed) = (0u64, 0u8, Instant::now());
        let (mut company, mut step) = (None::<Instant>, 0);
        let mut seats = String::new();
        while bot.start.elapsed() < Duration::from_secs(seconds) {
            let now = bot.start.elapsed().as_millis() as u64;
            for event in bot.client.tick(now) {
                match event {
                    ClientEvent::Welcome8 { server_name, .. } => {
                        welcomed = Some(Instant::now());
                        OURS[number].store(bot.client.player_id, Ordering::Relaxed);
                        bot.say(format!("joined {server_name} as {}", bot.client.player_id));
                    }
                    ClientEvent::Failed(reason) => anyhow::bail!("{} lost its server: {reason}", bot.name),
                    ClientEvent::App { kind, data } if kind == KIND_APP8 => match pnet_core::proto8::decode_server(&data) {
                        Some(game::ServerMessage::ScriptEvent { name, payload }) if name == MAP => {
                            let Ok(serde_json::Value::Object(all)) = serde_json::from_str(&payload) else { continue };
                            for (key, value) in all {
                                match key.as_str() {
                                    "ok" => good += 1,
                                    "no" => {
                                        refused += 1;
                                        bot.say(format!("refused: {value}"));
                                    }
                                    "rules" => bot.say(format!("rules {value}")),
                                    "way" => bot.say(format!("destination {value}")),
                                    // One of the painters tells what everybody gets; the two in cars what theirs do.
                                    "add" if role != Role::Painter(1) => {
                                        let ours: Vec<u64> = OURS.iter().map(|id| id.load(Ordering::Relaxed)).collect();
                                        for row in value.as_array().into_iter().flatten() {
                                            if row.get(1).and_then(serde_json::Value::as_u64).is_some_and(|owner| !ours.contains(&owner)) && !matches!(role, Role::Painter(2..)) {
                                                bot.say(format!("a marker {row}"));
                                            }
                                        }
                                    }
                                    "del" if role == Role::Painter(0) => bot.say(format!("markers gone {value}")),
                                    _ => {}
                                }
                            }
                        }
                        Some(game::ServerMessage::Event(game::WorldEvent::VehicleClaimed { vehicle_id, .. })) => {
                            car = vehicle_id;
                            bot.say(format!("has car {car}"));
                        }
                        Some(game::ServerMessage::Event(game::WorldEvent::VehicleEnterRejected { reason, .. })) => {
                            bot.say(format!("may not get in: {reason}"));
                            if role == Role::Rider {
                                car = 0;
                                claimed = Instant::now() + Duration::from_secs(3);
                            }
                        }
                        Some(game::ServerMessage::Event(game::WorldEvent::VehicleRemoved { vehicle_id })) if vehicle_id == car => {
                            bot.say("the car is gone");
                            car = 0;
                        }
                        _ => {}
                    },
                    ClientEvent::State { state, .. } if !matches!(role, Role::Painter(_)) => {
                        let snapshot = state.to_snapshot();
                        let ours: Vec<u64> = OURS.iter().map(|id| id.load(Ordering::Relaxed)).collect();
                        let me = bot.client.player_id;
                        if role == Role::Rider && car == 0 && Instant::now() > claimed {
                            // A real player at the wheel with nobody on seat 1.
                            let found = snapshot.vehicles.iter().find(|v| {
                                v.occupants.iter().any(|o| o.seat == 0 && !ours.contains(&o.player)) && !v.occupants.iter().any(|o| o.seat == 1)
                            });
                            if let Some(v) = found {
                                (car, seat, pos) = (v.id, 1, v.position);
                                bot.say(format!("gets into vehicle {car}"));
                                bot.event(game::ClientEvent::EnterVehicle { vehicle_id: car, seat: 1 });
                                claimed = Instant::now();
                            }
                        }
                        let Some(v) = snapshot.vehicles.iter().find(|v| v.id == car) else { continue };
                        if role == Role::Rider {
                            pos = v.position;
                        }
                        let mut now: Vec<String> = v.occupants.iter().map(|o| format!("{}@{}", o.player, o.seat)).collect();
                        now.sort();
                        let now = now.join(" ");
                        if now != seats {
                            bot.say(format!("seats of {car}: {seats} -> {now}"));
                            seats = now;
                        }
                        let real = v.occupants.iter().any(|o| !ours.contains(&o.player)) && v.occupants.iter().any(|o| o.player == me);
                        if real && company.is_none() {
                            company = Some(Instant::now());
                            step = 0;
                            bot.map("[\"way?\"]".into());
                        } else if !real && company.is_some() {
                            company = None;
                            if role == Role::Rider && claimed.elapsed() > Duration::from_secs(4) {
                                bot.say("the driver left; gets out");
                                bot.event(game::ClientEvent::ExitVehicle);
                                (car, claimed) = (0, Instant::now() + Duration::from_secs(4));
                            }
                        }
                    }
                    _ => {}
                }
            }
            let since = welcomed.map_or(Duration::ZERO, |t| t.elapsed());
            if since > Duration::from_secs(2) && !asked {
                asked = true;
                bot.map("[\"hello\",1]".into());
                if role == Role::Chauffeur {
                    bot.event(game::ClientEvent::ClaimVehicle {
                        claim: 1,
                        model: car_model,
                        position: pos,
                        rotation: upright(0.0),
                        seat: 0,
                        npc: 0,
                    });
                }
            }
            if let Role::Painter(n) = role {
                // One every 1.2 s: within what the server gives a player.
                if asked && drawn < EACH && since > Duration::from_millis(3500 + 2100 * drawn as u64) {
                    let i = n * EACH + drawn;
                    drawn += 1;
                    let (x, y) = (at[0] + spacing * ((i % 9) as f32 - 4.0), at[1] + spacing * ((i / 9) as f32 + 1.0));
                    bot.map(format!("[\"add\",{},\"{}\",\"{}\",{x:.2},{y:.2},{height:.2},\"all\",\"\"]", i + 1, KINDS[i], COLOURS[i % COLOURS.len()]));
                }
                if drawn == EACH && good + refused >= EACH && step == 0 {
                    step = 1;
                    bot.say(format!("{good} of {EACH} markers are on the map"));
                }
            }
            if let Some(from) = company {
                let far = |dx: f32, dy: f32| format!("[\"way\",{:.2},{:.2},{height:.2}]", at[0] + dx, at[1] + dy);
                let due = |s: u64| from.elapsed() > Duration::from_secs(s);
                if step == 0 && due(6) {
                    step = 1;
                    bot.say("sets a destination");
                    bot.map(if role == Role::Chauffeur { far(260.0, 180.0) } else { far(-220.0, 240.0) });
                } else if step == 1 && role == Role::Chauffeur && due(20) {
                    step = 2;
                    bot.say("changes the destination");
                    bot.map(far(-150.0, 320.0));
                } else if step == 2 && due(45) {
                    step = 3;
                    bot.say("takes the destination away");
                    bot.map("[\"way\"]".into());
                }
            }
            if welcomed.is_some() && last.elapsed() >= Duration::from_millis(50) {
                last = Instant::now();
                seq = seq.wrapping_add(1);
                let seated = car != 0;
                // The last painter is down for the second half of every minute.
                let down = role == Role::Painter(PAINTERS - 1) && since.as_secs() % 60 >= 30;
                bot.client.send_game_player(&game::PlayerInput {
                    seq,
                    position: pos,
                    velocity: game::Vec3::default(),
                    yaw: 0.0,
                    pitch: 0.0,
                    health: if down { 0.0 } else { 200.0 },
                    armor: 0.0,
                    weapon: 0,
                    flags: if seated { game::FLAG_IN_VEHICLE } else { game::FLAG_ON_FOOT },
                    vehicle_id: car,
                    seat,
                    character_hash: 0,
                    model: BODY,
                });
                if role == Role::Chauffeur && seated {
                    vehicle_seq = vehicle_seq.wrapping_add(1);
                    let input = game::ClientMessage::Vehicle(game::VehicleInput {
                        seq: vehicle_seq,
                        vehicle_id: car,
                        position: pos,
                        rotation: upright(0.0),
                        velocity: game::Vec3::default(),
                        health: 1000.0,
                        doors: 0,
                        honk: false,
                        engine: true,
                        flags: 1,
                    });
                    if let Ok(body) = game::encode(&input) {
                        bot.client.send_raw_data(KIND_APP8, &body);
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(4));
        }
        bot.client.close();
        bot.say("done");
        Ok(())
    }
}
