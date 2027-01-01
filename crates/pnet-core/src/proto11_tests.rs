use super::*;
use crate::game_protocol::{NpcSnapshot, Quat, SeatOccupant, VehicleSnapshot};
use crate::proto10::unquant_pos;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> f32 {
        self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 40) as f32 / (1u64 << 24) as f32
    }
    fn range(&mut self, a: f32, b: f32) -> f32 {
        a + self.next() * (b - a)
    }
}

fn player(id: u64, x: f32, y: f32, tick: u32) -> PlayerState {
    PlayerState {
        id,
        name: format!("player-{id}").into(),
        position: Vec3::new(x, y, 12.5),
        velocity: Vec3::new(3.0, -1.5, 0.0),
        yaw: 1.25,
        pitch: 0.1,
        health: 87.0,
        armor: 0.0,
        weapon: 17,
        flags: 5,
        vehicle_id: 0,
        seat: 0,
        seq: 1_000 + tick,
        age_ms: 20,
        character_hash: 77,
        model: 0xabcd_0000 + id,
        level: 3,
        xp: 1_234,
    }
}

fn world() -> WorldSnapshot {
    WorldSnapshot {
        clock_seconds: 43_200,
        day: 4,
        weather: 2,
        revision: 9,
    }
}

fn raw(players: Vec<PlayerState>, tick: u64) -> RawState {
    RawState {
        tick,
        server_time_ms: 1_800_000_000_000 + tick * 50,
        world: world(),
        players,
        vehicles: Vec::new(),
        npcs: Vec::new(),
    }
}

/// `n` players at random over a square, moving a little every frame.
fn crowd(n: usize, half: f32, tick: u32) -> Vec<PlayerState> {
    let mut rng = Rng(7);
    (0..n)
        .map(|i| {
            let (x, y) = (rng.range(-half, half), rng.range(-half, half));
            let t = tick as f32 * 0.05;
            player((1u64 << 32) + 1 + i as u64, x + (t + i as f32).sin(), y + (t + i as f32).cos(), tick)
        })
        .collect()
}

struct Line {
    session: CellSession,
    decoder: CellDecoder,
    me: u64,
    bytes: Vec<u64>,
    /// Without the names.
    states: Vec<u64>,
}

impl Line {
    fn new(me: u64) -> Self {
        Self {
            session: CellSession::default(),
            decoder: CellDecoder::default(),
            me,
            bytes: Vec::new(),
            states: Vec::new(),
        }
    }

    fn step(&mut self, frame: &CellFrame, number: u32, view: &CellView, mut lose: impl FnMut() -> bool) {
        let mut got = Vec::new();
        let mut plain = Vec::new();
        let sent = self
            .session
            .encode(frame, number, self.me, view, 50, &mut plain, |p| got.push(p.to_vec()))
            .expect("the player is in the frame");
        assert_eq!(sent.datagrams as usize, got.len());
        self.bytes.push(sent.bytes);
        self.states.push(sent.bytes - sent.name_bytes);
        for (i, datagram) in got.iter().enumerate() {
            assert!(datagram.len() <= MAX_PLAIN, "{} bytes", datagram.len());
            assert_eq!((datagram[5] as usize, datagram[6] as usize), (i, got.len()));
            if lose() {
                continue;
            }
            let answer = self.decoder.receive(datagram, number as u64 * 50, false);
            if let Some(want) = answer.want {
                assert_eq!(want[0], KIND_WANT11);
                assert!(self.session.on_want(&want[1..]));
            }
        }
        assert_eq!(self.decoder.stats.malformed, 0);
    }
}

fn near<'a>(all: &'a [PlayerState], me: &PlayerState, radius: f32) -> Vec<&'a PlayerState> {
    all.iter()
        .filter(|p| {
            let (dx, dy) = (p.position.x - me.position.x, p.position.y - me.position.y);
            dx * dx + dy * dy <= radius * radius
        })
        .collect()
}

#[test]
fn everything_arrives_exactly_when_it_fits() {
    let mut players = crowd(40, 200.0, 0);
    let car = VehicleSnapshot {
        id: (1 << 32) + 500,
        model: 0x1122_3344_5566_7788,
        position: Vec3::new(10.0, 20.0, 30.0),
        rotation: Quat { x: 0.0, y: 0.0, z: 0.0, w: 1.0 },
        velocity: Vec3::new(20.0, 0.0, 0.0),
        health: 640.0,
        doors: 3,
        honk: true,
        engine: true,
        flags: 0x8000_0001,
        driver: players[3].id,
        owner: players[3].id,
        occupants: vec![
            SeatOccupant { seat: 1, player: players[3].id },
            SeatOccupant { seat: 2, player: players[0].id },
        ],
        seq: 70_000,
        age_ms: 400,
    };
    for at in [0, 3] {
        players[at].position = car.position;
        players[at].vehicle_id = car.id;
        players[at].seat = 1 + (at == 0) as u8;
    }
    let npc = |id: u32, owner: u64, kind: u8, vehicle: u32| NpcSnapshot {
        id,
        kind,
        model: 0x99 + id as u64,
        owner,
        position: Vec3::new(-30.0, id as f32, 5.0),
        velocity: Vec3::default(),
        yaw: -2.0,
        pitch: 0.0,
        flags: 3,
        vehicle,
        seat: (vehicle != 0) as u8,
        age_ms: 90,
    };
    let me = players[0].id;
    let mut line = Line::new(me);
    for tick in 0..12 {
        let mut state = raw(players.clone(), tick);
        state.vehicles.push(car.clone());
        state.npcs = vec![npc(9, players[5].id, NPC_KIND_VEHICLE, 0), npc(4, me, NPC_KIND_PED, 0), npc(7, players[5].id, NPC_KIND_PED, 9)];
        let frame = CellFrame::from_raw(state, 1, None, 0);
        line.step(&frame, 100 + tick as u32, &CellView::default(), || false);
    }
    let state = line.decoder.state();
    assert_eq!(state.world, world());
    assert_eq!(state.players.len(), 40);
    for (got, sent) in state.players.iter().zip(&players) {
        let mut want = PlayerQ::from_state(sent.clone());
        assert!(got.age <= 170, "at least every fourth frame");
        want.age = got.age;
        if got.id != me {
            assert_eq!(got.seq & 255, want.seq & 255);
            want.seq = got.seq;
        }
        assert_eq!(got, &want);
    }
    let snapshot = state.to_snapshot();
    let got = &snapshot.vehicles[0];
    assert_eq!((got.id, got.model, got.owner, got.driver), (car.id, car.model, car.owner, car.driver));
    assert_eq!((got.health, got.doors, got.honk, got.engine, got.flags), (640.0, 3, true, true, 0x8000_0001));
    assert_eq!((got.occupants.len(), got.age_ms, got.seq & 255), (2, 400, 70_000 & 255));
    let batch = state.to_npc_batch();
    // My own NPC (4) is not told to me.
    assert_eq!(batch.npcs.iter().map(|n| n.id).collect::<Vec<_>>(), [7, 9]);
    assert_eq!((batch.npcs[1].kind, batch.npcs[0].vehicle, batch.npcs[0].owner), (NPC_KIND_VEHICLE, 9, players[5].id));
    assert!(batch.vehicle_density < 1.0 && batch.vehicle_density > 0.9);
    assert_eq!(batch.ped_density, 1.0, "the only one on foot is mine");
}

#[test]
fn a_small_server_sees_everyone_and_the_near_ones_in_every_frame() {
    let mut line = Line::new((1 << 32) + 1);
    for tick in 0..30u32 {
        let players = crowd(100, 240.0, tick);
        let me = players[0].clone();
        let frame = CellFrame::from_raw(raw(players.clone(), tick as u64), 1, None, 0);
        line.step(&frame, 5 + tick, &CellView::default(), || false);
        if tick < 9 {
            continue;
        }
        let state = line.decoder.state();
        for p in near(&players, &me, 350.0) {
            let got = state.players.iter().find(|q| q.id == p.id).expect("in range and seen");
            let far = ((p.position.x - me.position.x).powi(2) + (p.position.y - me.position.y).powi(2)).sqrt();
            let most = if far < 60.0 { 20 } else { 170 };
            assert!(got.age <= most, "player {} at {far:.0} m is {} ms old", p.id, got.age);
        }
    }
}

/// The more players, the slower the far ones: nobody in range is left out.
#[test]
fn nobody_in_range_is_missing() {
    for (n, half, slowest_ms) in [(400, 300.0, 500), (1_500, 400.0, 1_700)] {
        let mut line = Line::new((1 << 32) + 1);
        let mut worst_near = 0;
        for tick in 0..150u32 {
            let mut players = crowd(n, half, tick);
            players[0].position = Vec3::new(0.0, 0.0, 12.5);
            let me = players[0].clone();
            let frame = CellFrame::from_raw(raw(players.clone(), tick as u64), 2, None, 0);
            line.step(&frame, 5 + tick, &CellView::default(), || false);
            if tick < 90 {
                continue;
            }
            let state = line.decoder.state();
            for p in near(&players, &me, 350.0) {
                let got = state.players.iter().find(|q| q.id == p.id).unwrap_or_else(|| panic!("{n}: {} is missing", p.id));
                assert!(got.age <= slowest_ms, "{n}: {} ms old", got.age);
            }
            for p in near(&players, &me, 4.0) {
                let got = state.players.iter().find(|q| q.id == p.id).unwrap();
                worst_near = worst_near.max(got.age);
            }
        }
        assert_eq!(worst_near, 20, "{n}: who stands next to you is in every frame");
        let average = line.bytes.iter().skip(90).sum::<u64>() / 60;
        assert!(average < 3_100, "{n}: {average} bytes a frame");
    }
}

#[test]
fn a_packed_crowd_keeps_its_budget() {
    // 20,000 players in 200 x 200 m.
    let players = crowd(20_000, 100.0, 0);
    let frame = CellFrame::from_raw(raw(players.clone(), 0), 2, None, 0);
    for bytes in [900, 1_800, 2_600] {
        let view = CellView { bytes, ..CellView::default() };
        let mut line = Line::new(players[77].id);
        for number in 0..70 {
            line.step(&frame, 1 + number, &view, || false);
        }
        let late = &line.bytes[66..];
        // The budget, my own part, headers and the names still asked for.
        assert!(late.iter().all(|b| *b < bytes as u64 + 2_600), "{bytes}: {late:?}");
        assert!(line.decoder.players_seen() > bytes / 3, "{bytes}: sees {}", line.decoder.players_seen());
    }
}

#[test]
fn a_bad_line_loses_nobody() {
    let mut rng = Rng(99);
    let mut line = Line::new((1 << 32) + 1);
    for tick in 0..400u32 {
        let mut players = crowd(500, 300.0, tick);
        players[0].position = Vec3::new(0.0, 0.0, 12.5);
        let me = players[0].clone();
        let frame = CellFrame::from_raw(raw(players.clone(), tick as u64), 1, None, 0);
        line.step(&frame, 5 + tick, &CellView::default(), || rng.next() < 0.2);
        if tick < 200 {
            continue;
        }
        let state = line.decoder.state();
        let around = near(&players, &me, 350.0);
        let seen = around.iter().filter(|p| state.players.iter().any(|q| q.id == p.id)).count();
        assert!(seen * 100 >= around.len() * 97, "tick {tick}: {seen} of {}", around.len());
    }
}

/// A session that gets one frame in four still sees every slot of the slow rings.
#[test]
fn a_slow_line_sees_everyone_too() {
    let mut line = Line::new((1 << 32) + 1);
    let mut players = crowd(600, 300.0, 0);
    players[0].position = Vec3::new(0.0, 0.0, 12.5);
    let me = players[0].clone();
    for tick in 0..400u32 {
        if tick % 4 == 0 {
            let frame = CellFrame::from_raw(raw(players.clone(), tick as u64), 1, None, 0);
            line.step(&frame, 5 + tick, &CellView::default(), || false);
        }
    }
    let state = line.decoder.state();
    for p in near(&players, &me, 350.0) {
        assert!(state.players.iter().any(|q| q.id == p.id), "{} is missing", p.id);
    }
}

#[test]
fn who_leaves_is_gone_soon_and_a_new_name_arrives() {
    let mut line = Line::new((1 << 32) + 1);
    let mut players = crowd(30, 60.0, 0);
    for tick in 0..60u32 {
        if tick == 20 {
            players.remove(9);
            players[4].name = "renamed".into();
            players[5].model = 42;
        }
        let frame = CellFrame::from_raw(raw(players.clone(), tick as u64), 1, None, 0);
        line.step(&frame, 5 + tick, &CellView::default(), || false);
    }
    let state = line.decoder.state();
    assert_eq!(state.players.len(), 29);
    assert_eq!(&*state.players[4].name, "renamed");
    assert_eq!(state.players[5].model, 42);
}

#[test]
fn receivers_in_one_cell_get_the_same_bytes() {
    let players = crowd(3_000, 150.0, 0);
    let frame = CellFrame::from_raw(raw(players.clone(), 0), 1, None, 0);
    let mut plain = Vec::new();
    for p in &players {
        let mut session = CellSession::default();
        session.encode(&frame, 9, p.id, &CellView::default(), 50, &mut plain, |_| {}).unwrap();
    }
    let bodies: usize = frame.cache.iter().map(|shard| shard.lock().unwrap().len()).sum();
    assert!(bodies < 1_500, "{bodies} bodies for 3,000 receivers");
}

/// A pass covers one turn, or some, or more than there are when the server was
/// late: everybody gets one frame in `every` turns, and the count that the rings
/// go by goes on one at a time.
#[test]
fn passes_of_several_turns_leave_nobody_out() {
    let players = crowd(400, 900.0, 0);
    let ids: Vec<u64> = players.iter().map(|p| p.id).collect();
    let frame = CellFrame::from_raw(raw(players, 0), 1, None, 0);
    let mut rng = Rng(3);
    for every in [2u32, 3, 4, 6, 8, 12] {
        let mut sessions: Vec<CellSession> = ids.iter().map(|_| CellSession::default()).collect();
        let mut last: Vec<Option<(u32, u32)>> = vec![None; ids.len()];
        let mut number = 1_000u32;
        let mut frames = 0u32;
        for _ in 0..2_000 {
            let turns = 1 + (rng.next() * every as f32) as u32 % every;
            number += turns;
            for ((session, id), last) in sessions.iter_mut().zip(&ids).zip(&mut last) {
                if !session.is_turn(&frame, number, turns, *id, every) {
                    continue;
                }
                frames += 1;
                let common = session.common.unwrap();
                if let Some((before, at)) = last.replace((common, number)) {
                    assert_eq!(common, before + 1, "every {every}, {turns} turns");
                    assert!(number - at < 2 * every, "every {every}: {} turns without one", number - at);
                }
            }
        }
        let due = (number - 1_000) as f32 / every as f32 * ids.len() as f32;
        assert!((frames as f32 - due).abs() <= ids.len() as f32, "every {every}: {frames} of {due}");
    }
}

#[test]
fn slots_cover_every_frame_once() {
    for log in 0..=MAX_LOG {
        let mut seen = [0u32; 64];
        for pass in 1_000..1_000 + (1 << log) {
            let (from, to) = slots(log, pass);
            for slot in from..to {
                seen[slot as usize] += 1;
            }
        }
        assert_eq!(seen, [1; 64], "rate 1/{}", 1 << log);
    }
}

#[test]
fn bad_datagrams_are_refused() {
    let players = crowd(200, 50.0, 0);
    let frame = CellFrame::from_raw(raw(players.clone(), 0), 1, None, 0);
    let mut session = CellSession::default();
    let mut all = Vec::new();
    let mut plain = Vec::new();
    session.encode(&frame, 9, players[0].id, &CellView::default(), 50, &mut plain, |p| all.push(p.to_vec()));
    let mut rng = Rng(3);
    for datagram in &all {
        for cut in 0..datagram.len() {
            CellDecoder::default().receive(&datagram[..cut], 0, false);
        }
        for _ in 0..4_000 {
            let mut bad = datagram.clone();
            for _ in 0..1 + (rng.next() * 4.0) as usize {
                let at = (rng.next() * bad.len() as f32) as usize % bad.len();
                bad[at] = (rng.next() * 256.0) as u8;
            }
            let mut decoder = CellDecoder::default();
            decoder.receive(&bad, 0, false);
            decoder.state();
        }
        let mut session = CellSession::default();
        for cut in 0..datagram.len() {
            session.on_want(&datagram[cut..]);
        }
        assert!(session.wanted.len() <= MAX_WANTED);
    }
}

/// `cargo test --release -p pnet-core cell_cost -- --ignored --nocapture`
#[test]
#[ignore]
fn cell_cost_at_60k_players() {
    use std::time::Instant;
    for (name, half) in [("over the map", 6_500.0), ("in 1 x 1 km", 500.0), ("in 300 x 300 m", 150.0)] {
        let players = crowd(60_000, half, 0);
        let start = Instant::now();
        let frame = CellFrame::from_raw(raw(players.clone(), 0), 1, None, 0);
        let build = start.elapsed();
        for level in 0..LEVELS {
            frame.layers[0].level(level);
        }
        let levels = start.elapsed() - build;
        let mut sessions: Vec<CellSession> = players.iter().map(|_| CellSession::default()).collect();
        let mut plain = Vec::new();
        for bytes in [1_950, 920] {
            let view = CellView { bytes, ..CellView::default() };
            let start = Instant::now();
            let mut sent = CellSent::default();
            for (session, p) in sessions.iter_mut().zip(&players) {
                let one = session.encode(&frame, 9, p.id, &view, 50, &mut plain, |p| {
                    std::hint::black_box(p);
                });
                let one = one.unwrap();
                sent.bytes += one.bytes;
                sent.datagrams += one.datagrams;
                sent.in_range += one.in_range;
            }
            let took = start.elapsed();
            println!(
                "60,000 players {name}, {bytes} bytes a frame: build {:.1} ms, all grids {:.1} ms, {:.2} us a receiver, {:.0} bytes, {:.2} datagrams, {:.0} players in range",
                build.as_secs_f64() * 1e3,
                levels.as_secs_f64() * 1e3,
                took.as_secs_f64() * 1e6 / 60_000.0,
                sent.bytes as f64 / 60_000.0,
                sent.datagrams as f64 / 60_000.0,
                sent.in_range as f64 / 60_000.0,
            );
        }
    }
}

/// Who stands still costs a record now and then, and is still there; when he
/// moves he is in the next frame.
#[test]
fn standing_players_cost_next_to_nothing() {
    let mut players = crowd(60, 50.0, 0);
    for p in &mut players {
        p.velocity = Vec3::default();
    }
    let mut line = Line::new((1 << 32) + 1);
    let mut before: Option<CellFrame> = None;
    let mut seen_move_after = None;
    for tick in 0..200u32 {
        for p in &mut players {
            p.seq += 1;
        }
        if tick == 150 {
            players[30].position.x += 1.0;
        }
        let frame = CellFrame::from_raw(raw(players.clone(), tick as u64), 1, before.as_ref(), 75);
        line.step(&frame, 5 + tick, &CellView::default(), || false);
        before = Some(frame);
        let state = line.decoder.state();
        if tick >= 9 {
            assert_eq!(state.players.len(), 60, "frame {tick}");
            assert!(state.players.iter().all(|p| p.age == 20), "a player who stands is up to date");
        }
        let him = state.players.iter().find(|p| p.id == players[30].id);
        if tick >= 150 && seen_move_after.is_none() && him.is_some_and(|p| p.pos == quant_pos(players[30].position)) {
            seen_move_after = Some(tick - 150);
        }
    }
    assert_eq!(seen_move_after, Some(0));
    let busy = line.bytes[1];
    let calm = line.bytes[60..140].iter().sum::<u64>() / 80;
    assert!(calm * 4 < busy, "{calm} bytes standing, {busy} moving");
}

/// Traffic: a car's record comes with every frame, that of who sits in it with one in four, unless he has something to
/// tell. Getting in, getting out and aiming are there at once.
#[test]
fn who_rides_along_costs_less_and_tells_what_he_does_at_once() {
    const CARS: usize = 12;
    let scene = |tick: u32, busy: Option<usize>, out: Option<usize>| {
        let mut world = raw(Vec::new(), tick as u64);
        world.players.push(player((1 << 32) + 1, 0.0, 0.0, tick));
        for n in 0..CARS {
            let (id, car) = ((1 << 32) + 10 + n as u64, (1 << 32) + 500 + n as u64);
            let at = Vec3::new(n as f32 * 4.0 - 24.0, tick as f32 * 0.9 - 40.0, 12.0);
            let mut driver = player(id, at.x, at.y, tick);
            (driver.velocity, driver.weapon, driver.flags) = (Vec3::new(0.0, 18.0, 0.0), 0, crate::game_protocol::FLAG_IN_VEHICLE);
            if out != Some(n) {
                (driver.vehicle_id, driver.seat) = (car, 1);
            }
            if busy == Some(n) {
                driver.flags |= FLAG_AIMING;
            }
            world.players.push(driver);
            world.vehicles.push(VehicleSnapshot {
                id: car,
                model: 0x77,
                position: at,
                rotation: Quat { x: 0.0, y: 0.0, z: 0.0, w: 1.0 },
                velocity: Vec3::new(0.0, 18.0, 0.0),
                health: 1_000.0,
                engine: true,
                honk: false,
                doors: 0,
                flags: 0,
                driver: if out == Some(n) { 0 } else { id },
                owner: id,
                occupants: if out == Some(n) { Vec::new() } else { vec![SeatOccupant { seat: 1, player: id }] },
                seq: 1_000 + tick,
                age_ms: 20,
            });
        }
        world
    };
    let mut names: HashMap<u64, Arc<str>> = HashMap::new();
    let mut line = Line::new((1 << 32) + 1);
    let mut before: Option<CellFrame> = None;
    let mut records = Vec::new();
    let mut heard = |line: &mut Line, world: RawState, before: &mut Option<CellFrame>, tick: u32| {
        let mut world = world;
        for p in &mut world.players {
            // A server keeps one name for a player, and does not make a new one each time.
            p.name = names.entry(p.id).or_insert_with(|| p.name.clone()).clone();
        }
        let frame = CellFrame::from_raw(world, 1, before.as_ref(), 75);
        let was = line.decoder.stats.records;
        line.step(&frame, 5 + tick, &CellView::default(), || false);
        records.push(line.decoder.stats.records - was);
        *before = Some(frame);
    };
    for tick in 0..80u32 {
        heard(&mut line, scene(tick, None, None), &mut before, tick);
        if tick >= 9 {
            let state = line.decoder.state();
            assert_eq!((state.players.len(), state.vehicles.len()), (CARS + 1, CARS), "frame {tick}");
            assert!(state.vehicles.iter().all(|v| v.age == 20), "the cars are in every frame");
            for p in state.players.iter().filter(|p| p.id != (1 << 32) + 1) {
                assert!(p.age <= 20 + 3 * 50 && p.vehicle_id == p.id + 490 && p.seat == 1);
            }
        }
    }
    // He aims out of the window: in this frame, and in every one after it.
    for tick in 80..90u32 {
        heard(&mut line, scene(tick, Some(3), None), &mut before, tick);
        let him = line.decoder.state().players.into_iter().find(|p| p.id == (1 << 32) + 13).unwrap();
        assert!(him.flags & FLAG_AIMING != 0 && him.age == 20, "frame {tick}: {} ms old", him.age);
    }
    // And somebody gets out.
    for tick in 90..100u32 {
        heard(&mut line, scene(tick, None, Some(5)), &mut before, tick);
        let him = line.decoder.state().players.into_iter().find(|p| p.id == (1 << 32) + 15).unwrap();
        assert!(him.vehicle_id == 0 && him.age == 20, "frame {tick}: {} ms old", him.age);
    }
    let calm = records[20..80].iter().sum::<u64>() as f32 / 60.0;
    let all = 1.0 + 2.0 * CARS as f32;
    assert!(calm < 1.0 + 1.35 * CARS as f32 && calm > 1.0 + 1.15 * CARS as f32, "{calm:.1} records a frame of {all}");
}

fn walker_of(id: u32, at: Vec3, speed: Vec3, age_ms: u16) -> NpcSnapshot {
    NpcSnapshot {
        id,
        kind: NPC_KIND_PED,
        owner: (1 << 32) + 2,
        model: 0xBEE1,
        position: at,
        velocity: speed,
        yaw: 0.4,
        pitch: 0.0,
        flags: 257,
        vehicle: 0,
        seat: 0,
        age_ms,
    }
}

/// A game tells of its pedestrians nine times a second, and there are sixty frames. Each state goes out once, in the first
/// frame that has it, however often frames are left out for somebody, and nobody is taken for gone when none comes for a while.
#[test]
fn what_is_no_news_is_not_said_again() {
    const FRAME_MS: u64 = 17;
    const WALKERS: u32 = 40;
    // `gets`: which frames this receiver gets.
    let run = |gets: &dyn Fn(u32) -> bool| {
        let mut line = Line::new((1 << 32) + 1);
        let mut before: Option<CellFrame> = None;
        let name: Arc<str> = "me".into();
        let (mut worst, mut said, mut frames, mut news) = (0u64, 0u64, 0u32, 0u64);
        for tick in 0..720u32 {
            let now = tick as u64 * FRAME_MS;
            let mut world = raw(Vec::new(), 0);
            world.server_time_ms += now;
            let mut me = player((1 << 32) + 1, 0.0, 0.0, tick);
            me.name = name.clone();
            me.age_ms = 0;
            world.players.push(me);
            for n in 0..WALKERS {
                // From second 8 to 10 the owner's game hangs.
                let heard = if (8_000..10_000).contains(&now) { 8_000 } else { now };
                // Each has its own moment.
                let state = heard.saturating_sub(n as u64 * 7) / 112 * 112 + n as u64 * 7;
                let state = state.min(now);
                let way = state as f32 / 1000.0;
                let (sin, cos) = (n as f32 * 0.7).sin_cos();
                let at = Vec3::new(sin * 30.0 + way * 1.2, cos * 30.0 + way * 0.5, 12.0);
                world.npcs.push(walker_of(700 + n, at, Vec3::new(1.2, 0.5, 0.0), (now - state) as u16));
            }
            let frame = CellFrame::from_raw(world, 1, before.as_ref(), moved_window_ms(17, 1, 17));
            if gets(tick) {
                let was = line.decoder.stats.records;
                line.step(&frame, 5 + tick, &CellView { thin: 1, bytes: 3_500, ..CellView::default() }, || false);
                // Without his own part, and himself among those in his cell.
                let records = line.decoder.stats.records - was - 2;
                let state = line.decoder.state();
                if tick > 60 {
                    assert_eq!(state.npcs.len(), WALKERS as usize, "frame {tick}");
                    // What he has is what there is.
                    for npc in &state.npcs {
                        let real = frame.raw().npcs.iter().find(|n| n.id as u64 == npc.id).unwrap();
                        let off = (unquant_pos(npc.pos).x - real.position.x).hypot(unquant_pos(npc.pos).y - real.position.y);
                        if off > 0.015 && std::env::var_os("SHOW").is_some() {
                            println!("frame {tick} at {now} ms: {} is {off:.3} m off, state {} ms old", npc.id, real.age_ms);
                        }
                        worst = worst.max((off * 1000.0) as u64);
                    }
                }
                if (120..460).contains(&tick) {
                    said += records;
                    frames += 1;
                }
            }
            if (120..460).contains(&tick) {
                news += frame.news[NPCS as usize].iter().filter(|since| since.serial == frame.serial).count() as u64;
            }
            before = Some(frame);
        }
        (worst, said, frames, news)
    };
    // Every frame: exactly what is new.
    let (worst, said, frames, news) = run(&|_| true);
    assert!(worst <= 15, "{worst} mm off");
    assert_eq!(said, news, "records and states in {frames} frames");
    // Every second and every third, as on a fuller server.
    for every in [2, 3] {
        let (worst, said, _, news) = run(&|tick| tick % every == 0);
        assert!(worst <= 15, "one in {every}: {worst} mm off");
        assert!(said <= news * 140 / 100, "one in {every}: {said} records for {news} states");
    }
    // And a line that gets them unevenly.
    let (worst, _, _, _) = run(&|tick| tick.wrapping_mul(2_654_435_761) >> 30 != 0);
    assert!(worst <= 15, "uneven: {worst} mm off");
}

/// The states of a client from before 0.5.0 come thirty times a second: near by each is sent once, not in both frames.
#[test]
fn thirty_states_a_second_are_thirty_records() {
    let names: Vec<Arc<str>> = (0..20).map(|n| format!("p{n}").into()).collect();
    let mut line = Line::new((1 << 32) + 1);
    let mut before: Option<CellFrame> = None;
    let mut said = 0;
    for tick in 0..240u32 {
        let mut world = raw(Vec::new(), 0);
        world.server_time_ms += tick as u64 * 17;
        for n in 0..20u32 {
            // Half of them in the odd frames.
            let state = if n == 0 { tick } else { (tick + n % 2) / 2 };
            let mut p = player((1 << 32) + 1 + n as u64, n as f32 * 2.0 + state as f32 * 0.1, 3.0, state);
            p.name = names[n as usize].clone();
            p.age_ms = if n == 0 { 0 } else { ((tick + n % 2) % 2) as u16 * 17 };
            world.players.push(p);
        }
        let frame = CellFrame::from_raw(world, 1, before.as_ref(), moved_window_ms(17, 1, 17));
        let was = line.decoder.stats.records;
        line.step(&frame, 5 + tick, &CellView { thin: 1, bytes: 3_500, ..CellView::default() }, || false);
        if tick >= 120 {
            said += line.decoder.stats.records - was - 1;
            for p in line.decoder.state().players {
                let real = frame.raw().players.iter().find(|q| q.id == p.id).unwrap();
                assert_eq!(p.seq & 255, real.seq & 255, "frame {tick}: he has the newest state");
            }
        }
        before = Some(frame);
    }
    // Himself in every frame, as he is new in every one, and the others in every other.
    assert!((120 + 19 * 60..=120 + 19 * 62).contains(&said), "{said} records in 120 frames");
}

/// With sixty snapshots a second only those near by come twice as often as with thirty.
#[test]
fn twice_as_many_frames_are_for_those_near_by() {
    let count = |thin: u32| {
        let mut line = Line::new((1 << 32) + 1);
        let mut heard = [0u32; 3];
        for tick in 0..128u32 {
            let players = crowd(100, 240.0, tick);
            let me = players[0].clone();
            let frame = CellFrame::from_raw(raw(players.clone(), tick as u64), 1, None, 0);
            line.step(&frame, 5 + tick, &CellView { thin, bytes: 6_100, ..CellView::default() }, || false);
            if tick < 32 {
                continue;
            }
            for p in line.decoder.state().players.iter().filter(|p| p.id != me.id && p.age == 20) {
                let at = players.iter().find(|q| q.id == p.id).unwrap().position;
                let far = (at.x - me.position.x).hypot(at.y - me.position.y);
                heard[if far < 55.0 { 0 } else if far > 280.0 { 2 } else { 1 }] += 1;
            }
        }
        heard
    };
    let (usual, swift) = (count(0), count(1));
    assert_eq!(usual[0], swift[0], "near: in every frame of both");
    assert!(swift[0] > 96 && usual[2] > 0);
    let less = swift[2] as f32 / usual[2] as f32;
    assert!((0.4..0.62).contains(&less), "far: {usual:?} {swift:?}");
}

/// A receiver who misses a frame now and then is soon in step with the others,
/// and one who misses them in a rhythm still gets every slot of the slowest ring.
#[test]
fn phases_come_together_and_leave_no_slot_out() {
    // Two who joined at different times and one who missed a frame.
    let (mut a, mut b) = (Phase::default(), Phase::default());
    for n in 100..140 {
        a.next(n);
    }
    for n in 140..160 {
        let one = a.next(n);
        if n != 150 {
            assert_eq!(one, b.next(n), "frame {n}");
        }
    }
    // Somebody who was away for a while: in step again after a round.
    for n in 200..200 + 2 * PHASES {
        b.next(n);
    }
    assert_eq!(b.next(400 - 72), 400 - 72);
    for every in 2..40u32 {
        for sends in [true, false] {
            // `sends`: one frame in `every` comes; else: all but that one.
            let mut line = Phase::default();
            let mut last = [0u32; PHASES as usize];
            let mut count = 0;
            for n in 1_000..1_000 + 40 * PHASES * every {
                if (n % every == 0) != sends {
                    continue;
                }
                count += 1;
                last[(line.next(n) % PHASES) as usize] = count;
                if count > 4 * PHASES {
                    let worst = last.iter().map(|at| count - at).max().unwrap();
                    assert!(worst <= 3 * PHASES + 8, "every {every} {sends}: a slot waits {worst} frames");
                }
            }
        }
    }
}

/// Whom he aims at comes in every frame, however crowded it is and however far away he stands, with his car. Nobody can
/// follow somebody who is out of his range.
#[test]
fn who_is_watched_comes_in_every_frame() {
    let view = CellView { bytes: 920, ..CellView::default() };
    let me = (1u64 << 32) + 1;
    let place = |tick: u32| {
        let mut all = crowd(3_000, 150.0, tick);
        all[0].position = Vec3::new(1.0, 1.0, 12.5);
        all[7].position = Vec3::new(120.0 + tick as f32 * 0.1, 60.0, 12.5);
        all[8].position = Vec3::new(-90.0, 100.0 - tick as f32, 12.5);
        all[9].position = Vec3::new(900.0, 60.0, 12.5);
        let car = VehicleSnapshot {
            id: (1 << 32) + 9_000,
            model: 7,
            position: all[8].position,
            rotation: Quat { x: 0.0, y: 0.0, z: 0.0, w: 1.0 },
            velocity: Vec3::new(0.0, -20.0, 0.0),
            health: 1000.0,
            doors: 0,
            honk: false,
            engine: true,
            flags: 0,
            driver: all[8].id,
            owner: all[8].id,
            occupants: vec![SeatOccupant { seat: 1, player: all[8].id }],
            age_ms: 12,
            seq: 3 + tick,
        };
        all[8].vehicle_id = car.id;
        all[8].seat = 1;
        let mut state = raw(all, tick as u64);
        state.vehicles = vec![car];
        CellFrame::from_raw(state, 1, None, 0)
    };
    let (far, driver, away) = (me + 7, me + 8, me + 9);
    let mut line = Line::new(me);
    for tick in 0..200u32 {
        line.step(&place(tick), tick + 1, &view, || false);
    }
    let rate = |line: &mut Line, from: u32, watch: Option<&[u64]>| {
        let mut fresh = [0u32; 3];
        for tick in from..from + 60 {
            if let Some(ids) = watch.filter(|_| tick % 10 == 0) {
                assert!(line.session.on_watch(&encode_watch(ids)));
            }
            line.step(&place(tick), tick + 1, &view, || false);
            for (n, id) in [far, driver, away].iter().enumerate() {
                fresh[n] += line.decoder.players.get(id).is_some_and(|seen| seen.number == tick + 1) as u32;
            }
        }
        fresh
    };
    let before = rate(&mut line, 200, None);
    assert!(before[0] < 20 && before[1] < 20 && before[2] == 0, "{before:?}");
    let bytes: u64 = line.states[200..].iter().sum::<u64>() / 60;
    let watched = rate(&mut line, 260, Some(&[far, driver, away, 5]));
    // The second one waits when the frame is full to the last bytes.
    assert!(watched[0] == 60 && watched[1] >= 55 && watched[2] == 0, "{watched:?}");
    let car = &line.decoder.vehicles[&((1 << 32) + 9_000)];
    assert_eq!(car.number, 320);
    assert!((crate::proto10::unquant_pos(car.e.pos).y - (100.0 - 319.0)).abs() < 0.02);
    let more: u64 = line.states[260..].iter().sum::<u64>() / 60;
    assert!(more < bytes + 160, "{bytes} bytes a frame, {more} with them");
    assert!(line.decoder.stats.watched >= 115);
    // Nobody asks any more: it ends by itself.
    let after = rate(&mut line, 320, None);
    assert!(after[0] < 50, "{after:?}");
    let later = rate(&mut line, 380, None);
    assert!(later[0] < 20 && later[1] < 20, "{later:?}");
    // What nobody sends.
    let mut session = CellSession::default();
    assert!(!session.on_watch(&[]) && !session.on_watch(&[7, 1, 2, 3, 4, 5, 6, 7]) && !session.on_watch(&[2, 1]));
    assert!(session.on_watch(&[0]) && session.on_watch(&[2, 9, 9]));
    assert_eq!(session.watched.len(), 1);
}

/// How often a player in a crowd hears of the others, by distance: for the choice of `throttle::STAGES`.
#[test]
#[ignore]
fn how_fresh_the_others_are_in_a_crowd() {
    let bins = [6.0f32, 12.0, 25.0, 50.0, 100.0, 200.0, 351.0];
    println!("{:>7} {:>6} {:>6} | {:>7} {:>5} | frames between two states of somebody up to so many metres away: {bins:?}", "players", "half m", "view B", "bytes", "dgr.");
    for (n, half) in [(60usize, 60.0f32), (200, 60.0), (500, 60.0), (1_500, 60.0), (1_500, 160.0), (4_000, 160.0), (12_000, 300.0)] {
        for bytes in [920usize, 1_950, 3_000, 4_050, 6_100] {
            let view = CellView { bytes, ..CellView::default() };
            let mut line = Line::new((1u64 << 32) + 1);
            let mut last: std::collections::HashMap<u64, u32> = Default::default();
            let mut gaps = [(0u64, 0u64); 7];
            let mut datagrams = 0;
            let mut all = crowd(n, half, 0);
            all[0].position = Vec3::new(1.0, 1.0, 12.5);
            for number in 0..400u32 {
                let mut now = crowd(n, half, number);
                now[0].position = Vec3::new(1.0, 1.0, 12.5);
                let frame = CellFrame::from_raw(raw(now, number as u64), 1, None, 0);
                let before = line.decoder.stats.datagrams;
                line.step(&frame, number + 1, &view, || false);
                if number < 140 {
                    continue;
                }
                datagrams += line.decoder.stats.datagrams - before;
                for (id, seen) in &line.decoder.players {
                    if *id == line.me {
                        continue;
                    }
                    if let Some(old) = last.insert(*id, seen.number) {
                        if old != seen.number {
                            let at = crate::proto10::unquant_pos(seen.e.pos);
                            let far = ((at.x - 1.0).powi(2) + (at.y - 1.0).powi(2)).sqrt();
                            let bin = bins.iter().position(|b| far <= *b).unwrap_or(6);
                            gaps[bin].0 += (seen.number - old) as u64;
                            gaps[bin].1 += 1;
                        }
                    }
                }
            }
            let sent: u64 = line.bytes[140..].iter().sum::<u64>() / 260;
            let each: Vec<String> = gaps
                .iter()
                .map(|(sum, count)| if *count == 0 { "    -".into() } else { format!("{:5.1}", *sum as f64 / *count as f64) })
                .collect();
            println!("{n:>7} {half:>6} {bytes:>6} | {sent:>7} {:>5.1} | {}", datagrams as f64 / 260.0, each.join(" "));
        }
    }
}
