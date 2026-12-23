//! `--fighter X,Y`: armed bots, for a test with one real game.
//!
//! One bot for every body in `--model` (Jason without it): the first at X,Y,
//! the next ones 3 m further along Y each. The first one hits: every three
//! seconds it reports a hit on the nearest real player who is alive and within
//! 60 m, as a game does. It also runs two pedestrians beside it, as a game
//! does with the people around its player, until somebody who fights one gets
//! it from the server. The others only stand there. Every answer of the
//! server and every hit a bot takes is printed with its time. When its health
//! is gone it lies dead for five seconds and stands up again. The game on the
//! other side runs `autotest=harm`.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use pnet_core::client::{Client, ClientEvent, Protocol};
use pnet_core::game_protocol as game;
use pnet_core::proto::KIND_APP8;

const PISTOL_ID: u32 = 1;
const PISTOL_HASH: u32 = 0x5875_B5DC;
/// Jason, the body of a player who made no character.
const BODY: u64 = 0x6B13_B6B4_3F95_9856;
const APART_M: f32 = 3.0;
/// The two pedestrians it runs: their body, and where they stand from the bot.
const WALKER: u64 = 0x97B7_F232_50C4_2101;
const WALKERS: [[f32; 2]; 2] = [[2.5, -4.0], [4.5, -5.5]];
const EVERY: Duration = Duration::from_secs(3);
const DOWN: Duration = Duration::from_secs(5);
const RANGE_M: f32 = 60.0;
const AMOUNT: f32 = 3.0;

pub fn run(
    server: std::net::SocketAddr,
    public_key: &Path,
    at: [f32; 2],
    height: f32,
    models: &[u64],
    seconds: u64,
) -> Result<()> {
    let models = if models.is_empty() { vec![BODY] } else { models.to_vec() };
    std::thread::scope(|scope| {
        let bots: Vec<_> = models
            .iter()
            .enumerate()
            .map(|(number, model)| {
                let place = [at[0], at[1] + APART_M * number as f32];
                scope.spawn(move || one(server, public_key, place, height, *model, number, seconds))
            })
            .collect();
        bots.into_iter()
            .try_for_each(|bot| bot.join().unwrap_or_else(|_| anyhow::bail!("a fighter panicked")))
    })
}

fn one(
    server: std::net::SocketAddr,
    public_key: &Path,
    at: [f32; 2],
    height: f32,
    model: u64,
    number: usize,
    seconds: u64,
) -> Result<()> {
    let key = pnet_core::crypto::load_public(public_key)?;
    let name = if number == 0 { "Fighter".to_string() } else { format!("Fighter{}", number + 1) };
    let mut client = Client::new(&key, server, &name, Protocol::Game).context("start the fighter bot")?;
    client.set_state_v10(true);
    let start = Instant::now();
    let say = |text: String| println!("{} {:7.2} s: {text}", name.to_uppercase(), start.elapsed().as_secs_f32());
    let here = game::Vec3::new(at[0], at[1], height);
    let (mut welcomed, mut health, mut died) = (false, 100.0f32, None::<Instant>);
    let (mut seq, mut last, mut fired) = (0u32, Instant::now(), Instant::now());
    let mut target: Option<(u64, game::Vec3, f32, u32)> = None;
    let (mut accepted, mut refused, mut taken) = (0u32, 0u32, 0u32);
    let mut last_health = f32::NAN;
    // Shared pedestrians: (id, place), asked for once after the join.
    let (mut walkers, mut walker_seq): (Vec<(u32, game::Vec3)>, u32) = (Vec::new(), 0);
    let (mut joined_at, mut claimed) = (Instant::now(), number != 0);
    let spot = |i: usize| game::Vec3::new(at[0] + WALKERS[i][0], at[1] + WALKERS[i][1], height);
    while start.elapsed() < Duration::from_secs(seconds) {
        for event in client.tick(start.elapsed().as_millis() as u64) {
            match event {
                ClientEvent::Welcome8 { server_name, .. } => {
                    welcomed = true;
                    joined_at = Instant::now();
                    say(format!("joined {server_name}"));
                }
                ClientEvent::Failed(reason) => {
                    say(format!("FAILED {reason}"));
                    anyhow::bail!("the fighter lost its server: {reason}");
                }
                ClientEvent::App { kind, data } if kind == KIND_APP8 => match pnet_core::proto8::decode_server(&data) {
                    Some(game::ServerMessage::Damaged { attacker, weapon, amount, .. }) => {
                        taken += 1;
                        if died.is_none() {
                            health = (health - amount).max(0.0);
                        }
                        say(format!("hit by {attacker} for {amount:.0} (weapon {weapon:08x}); health {health:.0}"));
                        if health <= 0.0 && died.is_none() {
                            died = Some(Instant::now());
                            say("down".into());
                        }
                    }
                    Some(game::ServerMessage::DamageResult { accepted: ok, reason, .. }) => {
                        if ok {
                            accepted += 1;
                        } else {
                            refused += 1;
                            say(format!("the server refused the hit: {reason}"));
                        }
                    }
                    Some(game::ServerMessage::NpcClaimed(replies)) => {
                        for reply in replies {
                            say(format!("pedestrian {}: id {} (reason {})", reply.key, reply.id, reply.reason));
                            if reply.id != 0 {
                                walkers.push((reply.id, spot(reply.key as usize - 1)));
                            }
                        }
                    }
                    Some(game::ServerMessage::Event(game::WorldEvent::NpcOwner { ids, owner })) => {
                        if owner != client.player_id && walkers.iter().any(|(id, _)| ids.contains(id)) {
                            say(format!("pedestrian(s) {ids:?} went to player {owner}"));
                            walkers.retain(|(id, _)| !ids.contains(id));
                        }
                    }
                    Some(game::ServerMessage::Event(game::WorldEvent::NpcRemoved { ids, reason })) => {
                        if walkers.iter().any(|(id, _)| ids.contains(id)) {
                            say(format!("pedestrian(s) {ids:?} are gone (reason {reason})"));
                            walkers.retain(|(id, _)| !ids.contains(id));
                        }
                    }
                    _ => {}
                },
                ClientEvent::State { state, .. } => {
                    let me = client.player_id;
                    let snapshot = state.to_snapshot();
                    target = snapshot
                        .players
                        .iter()
                        .filter(|p| p.id != me && !p.name.starts_with("Fighter"))
                        .map(|p| (p.id, p.position, p.health, p.flags))
                        .min_by(|a, b| here.distance_sq(a.1).total_cmp(&here.distance_sq(b.1)));
                    if let Some((id, _, now, flags)) = target {
                        if now != last_health {
                            say(format!("player {id}: health {now:.0}, flags {flags:#x}"));
                            last_health = now;
                        }
                    }
                }
                _ => {}
            }
        }
        if died.is_some_and(|at| at.elapsed() > DOWN) {
            (died, health) = (None, 100.0);
            say("up again".into());
        }
        if welcomed && !claimed && joined_at.elapsed() > Duration::from_secs(2) {
            claimed = true;
            let claims = (0..WALKERS.len())
                .map(|i| game::NpcClaim {
                    key: i as u32 + 1,
                    kind: game::NPC_KIND_PED,
                    model: WALKER,
                    position: spot(i),
                    yaw: 0.0,
                    vehicle_key: 0,
                    seat: 0,
                })
                .collect();
            if let Ok(body) = game::encode(&game::ClientMessage::NpcClaim(claims)) {
                client.send_raw_reliable(KIND_APP8, &body);
            }
        }
        if welcomed && last.elapsed() >= Duration::from_millis(50) {
            last = Instant::now();
            seq = seq.wrapping_add(1);
            if seq % 2 == 0 && !walkers.is_empty() {
                walker_seq += 1;
                let states = walkers
                    .iter()
                    .map(|(id, position)| game::NpcState {
                        id: *id,
                        position: *position,
                        velocity: game::Vec3::default(),
                        yaw: 0.0,
                        pitch: 0.0,
                        flags: game::FLAG_ON_FOOT,
                        vehicle: 0,
                        seat: 0,
                    })
                    .collect();
                let batch = game::NpcStateBatch { seq: walker_seq, states };
                if let Ok(body) = game::encode(&game::ClientMessage::NpcStates(batch)) {
                    client.send_raw_data(KIND_APP8, &body);
                }
            }
            let yaw = target.map_or(0.0, |(_, p, ..)| (-(p.x - here.x)).atan2(p.y - here.y));
            client.send_game_player(&game::PlayerInput {
                seq,
                position: here,
                velocity: game::Vec3::default(),
                yaw,
                pitch: 0.0,
                health,
                armor: 0.0,
                weapon: PISTOL_ID,
                flags: game::FLAG_ON_FOOT | if died.is_some() { game::FLAG_DEAD } else { 0 },
                vehicle_id: 0,
                seat: 0,
                character_hash: 0,
                model,
            });
        }
        if let (true, None, Some((id, at, alive, flags))) = (number == 0 && fired.elapsed() >= EVERY, died, target) {
            fired = Instant::now();
            if alive > 0.0 && flags & game::FLAG_DEAD == 0 && here.distance_sq(at).sqrt() <= RANGE_M {
                let hit = game::ClientMessage::Damage(game::DamageReport {
                    target: id,
                    weapon: PISTOL_HASH,
                    amount: AMOUNT,
                    bone: 0,
                    melee: false,
                    from: here,
                    at,
                });
                if let Ok(body) = game::encode(&hit) {
                    client.send_raw_reliable(KIND_APP8, &body);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    client.close();
    say(format!("done: {accepted} hits accepted, {refused} refused, {taken} taken"));
    Ok(())
}
