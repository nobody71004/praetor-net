//! `--npc-owner FILE`: a bot that runs people and cars of the city the way a
//! real game did, for a test of their copies with one real game.
//!
//! The file is what the lab of LeonidaMP's game adapter writes with `ee npc record`
//! in a real game: every state that game told the server, with its time (`T,ms,id,kind,
//! model,x,y,z,vx,vy,vz,yaw,pitch,flags,vehicle,seat`), how each of them looks
//! and so on (`A,ms,id,damage,doing,look[,x,y,z,heading]`, since 0.6.0), and where its player
//! stood (`P,x,y,z`). The bot stands there, claims the same people and cars at
//! the times when they first appear, tells the same states at the same times,
//! and lets each of them go when its game had stopped telling of it. At the end
//! it begins again. Which number each of them has here is printed, so that what
//! the real game showed can be laid beside what was told.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use pnet_core::client::{Client, ClientEvent, Protocol};
use pnet_core::game_protocol as game;
use pnet_core::proto::KIND_APP8;

/// Nothing more of it for so long after its last state: it goes.
const GOES_AFTER_MS: u64 = 700;
const PAUSE_MS: u64 = 2500;
const CLAIMS_AT_ONCE: usize = 24;

struct Row {
    ms: u64,
    id: u32,
    state: game::NpcState,
}
struct One {
    kind: u8,
    model: u64,
    first: usize,
    last_ms: u64,
    /// How it looks and so on, from when on: what comes after its number in the
    /// words of `leonida:npc:about`.
    about: Vec<(u64, String)>,
}
struct Recording {
    place: game::Vec3,
    rows: Vec<Row>,
    ones: BTreeMap<u32, One>,
    length_ms: u64,
}

fn read(path: &Path) -> Result<Recording> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let mut place = None;
    let mut rows: Vec<(Row, u8, u64)> = Vec::new();
    let mut about: Vec<(u64, u32, String)> = Vec::new();
    for (line, fields) in text.lines().map(|l| l.split(',').collect::<Vec<_>>()).enumerate() {
        let number = |i: usize| -> Result<f32> {
            fields.get(i).and_then(|f| f.trim().parse().ok()).with_context(|| format!("line {}: field {i}", line + 1))
        };
        let whole = |i: usize, radix: u32| -> Result<u64> {
            fields
                .get(i)
                .and_then(|f| u64::from_str_radix(f.trim(), radix).ok())
                .with_context(|| format!("line {}: field {i}", line + 1))
        };
        match fields.first().map(|f| f.trim()) {
            Some("P") => place = Some(game::Vec3::new(number(1)?, number(2)?, number(3)?)),
            Some("A") => {
                let look = fields.get(5).map_or("", |f| f.trim());
                // The spot on which he does it, when the title had said it.
                let place: Vec<i32> = fields.iter().skip(6).filter_map(|f| f.trim().parse().ok()).collect();
                let place = if let [x, y, z, heading] = place[..] { format!(",[{x},{y},{z},{heading}]") } else { String::new() };
                about.push((
                    number(1)? as u64,
                    whole(2, 10)? as u32,
                    format!(",\"{look}\",{},{}{place}]", whole(3, 16)?, whole(4, 16)?),
                ));
            }
            Some("T") => {
                let ms = number(1)? as u64;
                let id = whole(2, 10)? as u32;
                let state = game::NpcState {
                    id,
                    position: game::Vec3::new(number(5)?, number(6)?, number(7)?),
                    velocity: game::Vec3::new(number(8)?, number(9)?, number(10)?),
                    yaw: number(11)?,
                    pitch: number(12)?,
                    flags: whole(13, 16)? as u32,
                    vehicle: whole(14, 10)? as u32,
                    seat: whole(15, 10)? as u8,
                };
                rows.push((Row { ms, id, state }, whole(3, 10)? as u8, whole(4, 16)?));
            }
            _ => {}
        }
    }
    let place = place.context("the recording does not say where its player stood")?;
    if rows.is_empty() {
        bail!("the recording has no states");
    }
    rows.sort_by_key(|(row, ..)| row.ms);
    let begin = rows[0].0.ms;
    let mut ones: BTreeMap<u32, One> = BTreeMap::new();
    for (at, (row, kind, model)) in rows.iter_mut().enumerate() {
        row.ms -= begin;
        let one = ones.entry(row.id).or_insert(One { kind: *kind, model: *model, first: at, last_ms: 0, about: Vec::new() });
        one.last_ms = row.ms;
    }
    about.sort_by_key(|(ms, ..)| *ms);
    for (ms, id, words) in about {
        if let Some(one) = ones.get_mut(&id) {
            one.about.push((ms.saturating_sub(begin), words));
        }
    }
    let length_ms = rows.last().map_or(0, |(row, ..)| row.ms) + PAUSE_MS;
    Ok(Recording { place, rows: rows.into_iter().map(|(row, ..)| row).collect(), ones, length_ms })
}

pub fn run(server: std::net::SocketAddr, public_key: &Path, file: &Path, seconds: u64) -> Result<()> {
    let all = read(file)?;
    let key = pnet_core::crypto::load_public(public_key)?;
    let mut client = Client::new(&key, server, "Owner", Protocol::Game).context("start the owner bot")?;
    client.set_state_v10(true);
    let start = Instant::now();
    let say = |text: String| println!("OWNER {:7.2} s: {text}", start.elapsed().as_secs_f32());
    let cars = all.ones.values().filter(|one| one.kind == game::NPC_KIND_VEHICLE).count();
    say(format!("{} people and {cars} cars, {} states in {} s", all.ones.len() - cars, all.rows.len(), all.length_ms / 1000));
    let mut welcomed: Option<Instant> = None;
    let (mut seq, mut last_input) = (0u32, Instant::now());
    let (mut batch, mut next_key) = (0u32, 1u32);
    // The batches are numbered by a clock that counts two milliseconds, as adapters do since 0.15.
    let stamp = |last: u32| ((start.elapsed().as_millis() / 2) as u32).wrapping_add(1).max(last.wrapping_add(1));
    // In this round: the claim's key and the server's number of each one, by its number in the recording.
    let (mut keys, mut numbers, mut asked): (HashMap<u32, u32>, HashMap<u32, u32>, HashMap<u32, u32>) = Default::default();
    let mut said: HashMap<u32, usize> = HashMap::new();
    let (mut round, mut row) = (0u64, 0usize);
    let (mut told, mut refused) = (0u64, 0u64);
    while start.elapsed() < Duration::from_secs(seconds) {
        for event in client.tick(start.elapsed().as_millis() as u64) {
            match event {
                ClientEvent::Welcome8 { server_name, .. } => {
                    welcomed = Some(Instant::now() + Duration::from_secs(2));
                    say(format!("joined {server_name}"));
                }
                ClientEvent::Failed(reason) => {
                    say(format!("FAILED {reason}"));
                    bail!("the owner lost its server: {reason}");
                }
                ClientEvent::App { kind, data } if kind == KIND_APP8 => match pnet_core::proto8::decode_server(&data) {
                    Some(game::ServerMessage::NpcClaimed(replies)) => {
                        for reply in replies {
                            let Some(id) = asked.remove(&reply.key) else { continue };
                            if reply.id == 0 {
                                refused += 1;
                                say(format!("round {round}: {id} was refused (reason {})", reply.reason));
                            } else {
                                numbers.insert(id, reply.id);
                                say(format!("round {round}: {id} is #{} here", reply.id));
                            }
                        }
                    }
                    Some(game::ServerMessage::Event(game::WorldEvent::NpcOwner { ids, owner })) if owner != client.player_id => {
                        numbers.retain(|_, number| !ids.contains(number));
                    }
                    Some(game::ServerMessage::Event(game::WorldEvent::NpcRemoved { ids, .. })) => {
                        numbers.retain(|_, number| !ids.contains(number));
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        if let Some(from) = welcomed.filter(|from| Instant::now() >= *from) {
            let mut now = from.elapsed().as_millis() as u64;
            if now / all.length_ms > round {
                let gone: Vec<u32> = numbers.drain().map(|(_, number)| number).collect();
                if !gone.is_empty() {
                    if let Ok(body) = game::encode(&game::ClientMessage::NpcGone { ids: gone }) {
                        client.send_raw_reliable(KIND_APP8, &body);
                    }
                }
                round = now / all.length_ms;
                (keys, asked) = Default::default();
                said.clear();
                row = 0;
                say(format!("round {round}; {told} states told so far, {refused} refused"));
            }
            now %= all.length_ms;
            // Whoever appears in the next moment, cars before the people in them.
            let mut claims = Vec::new();
            for pass in [game::NPC_KIND_VEHICLE, game::NPC_KIND_PED] {
                for (id, one) in all.ones.iter().filter(|(_, one)| one.kind == pass) {
                    let first = &all.rows[one.first];
                    if keys.contains_key(id) || first.ms > now + 300 || one.last_ms < now || claims.len() >= CLAIMS_AT_ONCE {
                        continue;
                    }
                    let vehicle_key = if first.state.vehicle == 0 { 0 } else { *keys.get(&first.state.vehicle).unwrap_or(&0) };
                    if first.state.vehicle != 0 && vehicle_key == 0 {
                        continue;
                    }
                    let key = next_key;
                    next_key += 1;
                    keys.insert(*id, key);
                    asked.insert(key, *id);
                    claims.push(game::NpcClaim {
                        key,
                        kind: one.kind,
                        model: one.model,
                        position: first.state.position,
                        yaw: first.state.yaw,
                        vehicle_key,
                        seat: first.state.seat,
                    });
                }
            }
            if !claims.is_empty() {
                if let Ok(body) = game::encode(&game::ClientMessage::NpcClaim(claims)) {
                    client.send_raw_reliable(KIND_APP8, &body);
                }
            }
            let mut states = Vec::new();
            while row < all.rows.len() && all.rows[row].ms <= now {
                let next = &all.rows[row];
                row += 1;
                let Some(number) = numbers.get(&next.id) else { continue };
                let vehicle = if next.state.vehicle == 0 { 0 } else { *numbers.get(&next.state.vehicle).unwrap_or(&0) };
                states.push(game::NpcState { id: *number, vehicle, ..next.state.clone() });
            }
            if !states.is_empty() {
                told += states.len() as u64;
                batch = stamp(batch);
                if let Ok(body) = game::encode(&game::ClientMessage::NpcStates(game::NpcStateBatch { seq: batch, states })) {
                    client.send_raw_data(KIND_APP8, &body);
                }
            }
            // How they look and so on: the last word on each of them, once it has its number.
            for (id, one) in &all.ones {
                let (Some(number), done) = (numbers.get(id), said.get(id).copied().unwrap_or(0)) else { continue };
                let due = one.about.iter().take_while(|(ms, _)| *ms <= now).count();
                if due <= done {
                    continue;
                }
                said.insert(*id, due);
                let event = game::ClientMessage::ScriptEvent {
                    name: "leonida:npc:about".into(),
                    payload: format!("[{number}{}", one.about[due - 1].1),
                };
                if let Ok(body) = game::encode(&event) {
                    client.send_raw_reliable(KIND_APP8, &body);
                }
            }
            let gone: Vec<u32> = all
                .ones
                .iter()
                .filter(|(id, one)| now > one.last_ms + GOES_AFTER_MS && numbers.contains_key(id))
                .map(|(id, _)| *id)
                .collect();
            if !gone.is_empty() {
                let ids = gone.iter().filter_map(|id| numbers.remove(id)).collect();
                if let Ok(body) = game::encode(&game::ClientMessage::NpcGone { ids }) {
                    client.send_raw_reliable(KIND_APP8, &body);
                }
            }
        }
        if welcomed.is_some() && last_input.elapsed() >= Duration::from_millis(50) {
            last_input = Instant::now();
            seq = seq.wrapping_add(1);
            client.send_game_player(&game::PlayerInput {
                seq,
                position: all.place,
                velocity: game::Vec3::default(),
                yaw: 0.0,
                pitch: 0.0,
                health: 100.0,
                armor: 0.0,
                weapon: 0,
                flags: game::FLAG_ON_FOOT,
                vehicle_id: 0,
                seat: 0,
                character_hash: 0,
                model: 0,
            });
        }
        std::thread::sleep(Duration::from_millis(3));
    }
    client.close();
    say(format!("done: {told} states told, {refused} refused"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_recording_is_read_in_the_order_of_time() {
        let file = std::env::temp_dir().join(format!("pnet-owner-{}.csv", std::process::id()));
        std::fs::write(
            &file,
            "P,-322.8,45.8,3.4\nA,1250,7,0,ACFD4A25,L5D4BA9DE\nT,1200.5,7,0,97B7F23250C42101,1,2,3,0.5,0,0,1.5,0,1,0,0\nT,1000,9,1,65A46D35B8A9CFAD,4,5,6,8,0,0,0,0,0,0,0\nT,1300,7,0,97B7F23250C42101,1.1,2,3,0.5,0,0,1.5,0,1,9,1\n",
        )
        .unwrap();
        let all = read(&file).unwrap();
        std::fs::remove_file(&file).ok();
        assert_eq!(all.rows.iter().map(|row| (row.ms, row.id)).collect::<Vec<_>>(), [(0, 9), (200, 7), (300, 7)]);
        assert_eq!((all.ones[&7].first, all.ones[&7].last_ms, all.ones[&9].kind), (1, 300, 1));
        assert_eq!((all.rows[2].state.vehicle, all.rows[2].state.seat, all.place.x), (9, 1, -322.8));
        assert_eq!(all.length_ms, 300 + PAUSE_MS);
        assert_eq!(all.ones[&7].about, [(250, ",\"L5D4BA9DE\",0,2902280741]".to_string())]);
    }
}
