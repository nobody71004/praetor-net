use super::*;
use crate::protocol::FLAG_ON_FOOT;

#[derive(Default)]
struct FakeWorld {
    players: Vec<WorldPlayer>,
    kicked: Vec<(u64, String)>,
    discarded: Vec<(u64, u64)>,
    damaged: Vec<(u64, u64, u32, f32)>,
    moved: Vec<(u64, EmptyMove)>,
    /// How often somebody asked for a copy of everybody.
    copies: std::cell::Cell<usize>,
    // ---- Admin menu state the fake core keeps.
    balances: HashMap<u64, i64>,
    banned: Vec<u64>,
    allowed: Vec<String>,
    blocked: Vec<String>,
    allowlist: bool,
    world: WorldSnapshot,
    vehicles: Vec<VehicleSnapshot>,
    grants: Vec<(u64, i64)>,
    next_vehicle: u64,
    /// The vehicle a player sits in.
    aboard: BTreeMap<u64, u64>,
    /// Whose game runs which of the people and cars of the city.
    npcs: BTreeMap<u32, u64>,
    held: WorldHold,
    expected: Vec<(u64, Vec3)>,
}

impl FakeWorld {
    fn with(players: &[(u64, &str, bool, f32)]) -> Self {
        Self {
            players: players
                .iter()
                .map(|(id, name, admin, x)| WorldPlayer {
                    id: *id,
                    name: name.to_string(),
                    account: if *id == 1 { 4242 } else { 0 },
                    admin: *admin,
                    rights: if *admin { rights::IN_GAME } else { 0 },
                    position: Vec3::new(*x, 0.0, 0.0),
                    health: 200.0,
                    flags: FLAG_ON_FOOT,
                })
                .collect(),
            ..Default::default()
        }
    }

    fn add(&mut self, id: u64, name: &str, x: f32) {
        self.players.extend(Self::with(&[(id, name, false, x)]).players);
    }
}

/// Ticks until the scripts' answer is out, the way a server does.
fn tick_until(ext: &mut Extensions, world: &mut FakeWorld, done: impl Fn(&[Out]) -> bool) -> Vec<Out> {
    let mut outs = Vec::new();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        outs.extend(ext.tick(world));
        if done(&outs) {
            return outs;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("the scripts' answer did not come: {outs:?}");
}

fn script_events(outs: &[Out]) -> Vec<(u64, String, String)> {
    outs.iter()
        .filter_map(|o| match o {
            Out::To(id, ServerMessage::ScriptEvent { name, payload }) => Some((*id, name.clone(), payload.clone())),
            _ => None,
        })
        .collect()
}

impl World for FakeWorld {
    fn players(&self) -> Vec<WorldPlayer> {
        self.copies.set(self.copies.get() + 1);
        self.players.clone()
    }
    fn player(&self, id: u64) -> Option<WorldPlayer> {
        self.players.iter().find(|p| p.id == id).cloned()
    }
    fn spots(&self, each: &mut dyn FnMut(Spot)) {
        for p in &self.players {
            let vehicle = self.aboard.get(&p.id).copied().unwrap_or(0);
            each(Spot { id: p.id, position: p.position, vehicle, ..Spot::default() });
        }
    }
    fn kick(&mut self, player: u64, reason: &str) {
        self.kicked.push((player, reason.to_string()));
    }
    fn discard_vehicle(&mut self, player: u64, vehicle: u64) -> Result<(), &'static str> {
        self.discarded.push((player, vehicle));
        Ok(())
    }
    fn vehicle_damage(&mut self, player: u64, vehicle: u64, flags: u32, health: f32) -> Result<(), &'static str> {
        self.damaged.push((player, vehicle, flags, health));
        Ok(())
    }
    fn vehicle_moved(&mut self, player: u64, moved: &EmptyMove) -> Result<(), &'static str> {
        self.moved.push((player, *moved));
        Ok(())
    }
    fn npc_owner(&self, id: u32) -> Option<u64> {
        self.npcs.get(&id).copied()
    }
    fn admin_server_name(&self) -> String {
        "Fake Server".into()
    }
    fn admin_players(&self) -> Vec<AdminPlayer> {
        self.players
            .iter()
            .map(|p| AdminPlayer {
                id: p.id,
                name: p.name.clone(),
                admin: p.admin,
                health: p.health,
                armor: 25.0,
                vehicle: 0,
                seat: 0,
                balance: *self.balances.get(&p.id).unwrap_or(&0),
            })
            .collect()
    }
    fn admin_ban(&mut self, player: u64) -> bool {
        if self.players.iter().any(|p| p.id == player) {
            self.banned.push(player);
            true
        } else {
            false
        }
    }
    fn admin_allow(&mut self, name: &str) -> bool {
        self.allowed.push(name.to_string());
        true
    }
    fn admin_block(&mut self, name: &str) -> bool {
        self.blocked.push(name.to_string());
        true
    }
    fn admin_allowlist(&self) -> bool {
        self.allowlist
    }
    fn admin_set_allowlist(&mut self, on: bool) {
        self.allowlist = on;
    }
    fn admin_world(&self) -> WorldSnapshot {
        self.world
    }
    fn admin_set_time(&mut self, hour: u32, minute: u32) -> bool {
        if hour > 23 || minute > 59 {
            return false;
        }
        self.world.clock_seconds = hour * 3600 + minute * 60;
        true
    }
    fn admin_set_weather(&mut self, weather: u8) -> bool {
        if weather > 8 {
            return false;
        }
        self.world.weather = weather;
        self.world.revision = self.world.revision.wrapping_add(1);
        true
    }
    fn admin_vehicles(&self) -> Vec<VehicleSnapshot> {
        self.vehicles.clone()
    }
    fn admin_spawn_vehicle(&mut self, model: u64, at: Vec3) -> Option<VehicleSnapshot> {
        if model == 0 || self.vehicles.len() >= 512 {
            return None;
        }
        self.next_vehicle += 1;
        let vehicle = fake_vehicle(self.next_vehicle, model, at, 0, Vec::new());
        self.vehicles.push(vehicle.clone());
        Some(vehicle)
    }
    fn admin_spawn_vehicle_here(&mut self, by: u64, model: u64, at: Vec3, yaw: f32, keep: bool) -> Option<VehicleSnapshot> {
        if !keep {
            self.admin_tidy_vehicles(by);
        }
        let id = self.admin_spawn_vehicle(model, at)?.id;
        let vehicle = self.vehicles.iter_mut().find(|v| v.id == id)?;
        vehicle.owner = by;
        vehicle.rotation.z = yaw;
        Some(vehicle.clone())
    }
    fn admin_tidy_vehicles(&mut self, by: u64) -> usize {
        let before = self.vehicles.len();
        self.vehicles.retain(|v| v.owner != by);
        before - self.vehicles.len()
    }
    fn admin_held(&self) -> WorldHold {
        self.held
    }
    fn admin_expect_at(&mut self, player: u64, at: Vec3) {
        self.expected.push((player, at));
    }
    fn admin_hold(&mut self, hold: WorldHold) -> bool {
        self.held = hold;
        true
    }
    fn admin_remove_vehicle(&mut self, vehicle: u64) -> bool {
        let before = self.vehicles.len();
        self.vehicles.retain(|v| v.id != vehicle);
        self.vehicles.len() != before
    }
    fn admin_grant(&mut self, player: u64, amount: i64) -> bool {
        if !self.players.iter().any(|p| p.id == player) {
            return false;
        }
        *self.balances.entry(player).or_insert(0) += amount;
        self.grants.push((player, amount));
        true
    }
    fn admin_tick(&self) -> u64 {
        4242
    }
    fn admin_npcs(&self) -> usize {
        7
    }
}

fn fake_vehicle(id: u64, model: u64, at: Vec3, driver: u64, occupants: Vec<crate::protocol::SeatOccupant>) -> VehicleSnapshot {
    VehicleSnapshot {
        id,
        model,
        position: at,
        rotation: crate::protocol::Quat::IDENTITY,
        velocity: Vec3::new(0.0, 0.0, 0.0),
        health: 1000.0,
        doors: 0,
        honk: false,
        engine: false,
        flags: 0,
        driver,
        owner: 0,
        occupants,
        seq: 0,
        age_ms: 0,
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lmp-ext-{tag}-{}-{:?}", std::process::id(), std::thread::current().id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn look(items: &[u32], revision: u32) -> Appearance {
    Appearance {
        model: 0x13bb_5f76_1689_9f6d,
        gender: 1,
        items: items.to_vec(),
        revision,
    }
}

fn chat_texts(out: &[Out]) -> Vec<(Option<u64>, String)> {
    out.iter()
        .filter_map(|o| match o {
            Out::To(id, ServerMessage::Event(WorldEvent::Chat { text, .. })) => Some((Some(*id), text.clone())),
            Out::All(ServerMessage::Event(WorldEvent::Chat { text, .. })) => Some((None, text.clone())),
            _ => None,
        })
        .collect()
}

#[test]
fn appearance_is_relayed_stored_and_sent_to_late_joiners() {
    let dir = temp_dir("look");
    let store = dir.join("appearances.json");
    let config = ExtConfig {
        appearance_store: Some(store.clone()),
        ..Default::default()
    };
    let mut world = FakeWorld::with(&[(1, "Alpha", false, 0.0), (2, "Beta", false, 1.0)]);
    let mut ext = Extensions::new(config.clone());
    ext.on_join(&mut world, 1, "Alpha");
    let (handled, out) = ext.on_message(&mut world, 1, &ClientMessage::SetAppearance(look(&[10, 20, 20, 30], 1)));
    assert!(handled);
    match &out[..] {
        [Out::Others(1, ServerMessage::Appearance { player_id: 1, appearance })] => {
            assert_eq!(appearance.items, vec![10, 20, 30], "duplicates next to each other are dropped");
        }
        other => panic!("{other:?}"),
    }
    // A late joiner gets Alpha's look.
    let out = ext.on_join(&mut world, 2, "Beta");
    assert!(out.iter().any(|o| matches!(o, Out::To(2, ServerMessage::Appearance { player_id: 1, .. }))));
    ext.save_now(&mut world);
    assert!(store.is_file());

    // After a server restart Alpha's stored look reaches the others when Alpha joins.
    let mut ext = Extensions::new(config);
    let out = ext.on_join(&mut world, 7, "alpha");
    match &out[..] {
        [Out::Others(7, ServerMessage::Appearance { player_id: 7, appearance })] => assert_eq!(appearance.items, vec![10, 20, 30]),
        other => panic!("{other:?}"),
    }
}

#[test]
fn bad_or_spammed_appearances_are_refused() {
    let mut world = FakeWorld::with(&[(1, "Alpha", false, 0.0)]);
    let mut ext = Extensions::new(ExtConfig::default());
    ext.on_join(&mut world, 1, "Alpha");
    let too_many: Vec<u32> = (0..=MAX_APPEARANCE_ITEMS as u32).collect();
    assert!(ext.on_message(&mut world, 1, &ClientMessage::SetAppearance(look(&too_many, 1))).1.is_empty());
    let mut no_model = look(&[1], 1);
    no_model.model = 0;
    assert!(ext.on_message(&mut world, 1, &ClientMessage::SetAppearance(no_model)).1.is_empty());
    let mut accepted = 0;
    for revision in 0..10 {
        if !ext.on_message(&mut world, 1, &ClientMessage::SetAppearance(look(&[1], revision))).1.is_empty() {
            accepted += 1;
        }
    }
    assert_eq!(accepted, 4, "four quick changes, then the limit");
    assert_eq!(ext.stats.appearances_rejected, 2 + 6);
}

fn hit(target: u64, amount: f32, melee: bool, from_x: f32, at_x: f32) -> ClientMessage {
    ClientMessage::Damage(DamageReport {
        target,
        weapon: 0x1b06_d571,
        amount,
        bone: 31086,
        melee,
        from: Vec3::new(from_x, 0.0, 0.0),
        at: Vec3::new(at_x, 0.0, 0.0),
    })
}

fn accepted(out: &[Out]) -> Option<bool> {
    out.iter().find_map(|o| match o {
        Out::To(_, ServerMessage::DamageResult { accepted, .. }) => Some(*accepted),
        _ => None,
    })
}

#[test]
fn hits_in_range_reach_the_victim_and_bad_hits_do_not() {
    let mut world = FakeWorld::with(&[(1, "Alpha", false, 0.0), (2, "Beta", false, 4.0), (3, "Far", false, 900.0)]);
    let mut ext = Extensions::new(ExtConfig::default());
    let (_, out) = ext.on_message(&mut world, 1, &hit(2, 30.0, false, 0.0, 4.0));
    assert!(out.iter().any(|o| matches!(o, Out::To(2, ServerMessage::Damaged { attacker: 1, amount, .. }) if *amount == 30.0)));
    assert_eq!(accepted(&out), Some(true));
    // Melee works within a few metres.
    let (_, out) = ext.on_message(&mut world, 1, &hit(2, 10.0, true, 0.0, 4.0));
    assert_eq!(accepted(&out), Some(true));
    // Out of range, self damage, absurd amounts and made-up positions are refused.
    assert_eq!(accepted(&ext.on_message(&mut world, 1, &hit(3, 10.0, false, 0.0, 900.0)).1), Some(false));
    assert_eq!(accepted(&ext.on_message(&mut world, 1, &hit(1, 10.0, false, 0.0, 0.0)).1), Some(false));
    assert_eq!(accepted(&ext.on_message(&mut world, 1, &hit(2, 5000.0, false, 0.0, 4.0)).1), Some(false));
    assert_eq!(accepted(&ext.on_message(&mut world, 1, &hit(2, 10.0, false, 400.0, 4.0)).1), Some(false));
    // A dead victim takes no more hits.
    world.players[1].flags |= FLAG_DEAD;
    assert_eq!(accepted(&ext.on_message(&mut world, 1, &hit(2, 10.0, false, 0.0, 4.0)).1), Some(false));
    world.players[1].flags &= !FLAG_DEAD;
    // Melee is rate limited.
    let mut melee_ok = 0;
    for _ in 0..10 {
        if accepted(&ext.on_message(&mut world, 1, &hit(2, 5.0, true, 0.0, 4.0)).1) == Some(true) {
            melee_ok += 1;
        }
    }
    assert!(melee_ok <= 3, "{melee_ok}");
    assert!(ext.stats.hits_rejected >= 5);
}

#[test]
fn pvp_off_refuses_every_hit() {
    let mut world = FakeWorld::with(&[(1, "Alpha", false, 0.0), (2, "Beta", false, 4.0)]);
    let mut ext = Extensions::new(ExtConfig {
        pvp: false,
        looks_by_interest: false,
        ..Default::default()
    });
    assert_eq!(accepted(&ext.on_message(&mut world, 1, &hit(2, 30.0, false, 0.0, 4.0)).1), Some(false));
}

fn write_resource(dir: &Path, name: &str, files: &[(&str, &str)], manifest: &str) {
    let root = dir.join(name);
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("resource.json"), manifest).unwrap();
    for (path, text) in files {
        fs::write(root.join(path), text).unwrap();
    }
}

#[test]
fn resources_run_commands_filter_chat_talk_to_clients_and_ship_client_scripts() {
    let dir = temp_dir("res");
    let resources = dir.join("resources");
    let big_client = format!("-- {}\nprint('client lua')\n", "x".repeat(2000));
    write_resource(
        &resources,
        "demo",
        &[
            (
                "server.lua",
                r#"
                registerCommand("hello", function(source, args, raw)
                    sendChat(source, "hello " .. getPlayerName(source) .. " " .. (args[1] or ""))
                end)
                registerCommand("secret", function(source) sendChat(-1, "secret ran") end, true)
                onNet("ping", function(source, n) emitClient("pong", source, n + 1) end)
                on("playerJoined", function(id, name) kvpSet("last", name) end)
                "#,
            ),
            ("server.js", r#"on("chatMessage", (id, name, text) => !text.includes("spam"));"#),
            ("client.lua", big_client.as_str()),
            ("client.js", "onNet('pong', (n) => emitServer('done', n));"),
        ],
        r#"{"description": "test", "server_scripts": ["server.lua", "server.js"], "client_scripts": ["client.lua", "client.js"]}"#,
    );
    write_resource(&resources, "_disabled", &[("a.lua", "error('should not run')")], r#"{"server_scripts": ["a.lua"]}"#);
    write_resource(&resources, "broken", &[], r#"{"server_scripts": ["../escape.lua"]}"#);
    let config = ExtConfig {
        resources_dir: Some(resources.clone()),
        resource_data_dir: Some(dir.join("data")),
        ..Default::default()
    };
    let mut world = FakeWorld::with(&[(1, "Alpha", true, 0.0), (2, "Beta", false, 3.0)]);
    let mut ext = Extensions::new(config);
    ext.start_resources(&mut world);
    assert_eq!(ext.resource_names(), vec!["demo".to_string()]);

    // The joining player gets the client scripts in order, and they add up.
    let out = ext.on_join(&mut world, 2, "Beta");
    let mut files: Vec<(String, u32)> = Vec::new();
    let mut hash = 0;
    let mut bodies: BTreeMap<u16, Vec<u8>> = BTreeMap::new();
    for o in &out {
        match o {
            Out::To(2, ServerMessage::ResourceStart { name, files: f, hash: h }) => {
                assert_eq!(name, "demo");
                files = f.clone();
                hash = *h;
            }
            Out::To(2, ServerMessage::ResourceChunk { file, offset, data, .. }) => {
                let body = bodies.entry(*file).or_default();
                assert_eq!(*offset as usize, body.len());
                assert!(data.len() <= RESOURCE_CHUNK_BYTES);
                body.extend_from_slice(data);
            }
            _ => {}
        }
    }
    assert_eq!(files.iter().map(|f| f.0.as_str()).collect::<Vec<_>>(), vec!["client.lua", "client.js"]);
    assert_eq!(bodies[&0], big_client.as_bytes());
    assert_eq!(fnv1a64(&[&bodies[&0], &bodies[&1]]), hash);
    assert!(out.iter().filter(|o| matches!(o, Out::To(2, ServerMessage::ResourceChunk { .. }))).count() >= 4);

    // A script command answers in chat; an unknown one goes on as chat.
    let (handled, out) = ext.on_message(&mut world, 2, &ClientMessage::Event(ClientEvent::Chat { text: "/hello there".into() }));
    assert!(handled);
    assert_eq!(chat_texts(&out), vec![(Some(2), "hello Beta there".into())]);
    let (handled, _) = ext.on_message(&mut world, 2, &ClientMessage::Event(ClientEvent::Chat { text: "/unknown".into() }));
    assert!(!handled);
    // A restricted command is for admins only.
    let (_, out) = ext.on_message(&mut world, 2, &ClientMessage::Event(ClientEvent::Chat { text: "/secret".into() }));
    assert_eq!(chat_texts(&out), vec![(Some(2), "/secret is for server admins".into())]);
    let (_, out) = ext.on_message(&mut world, 1, &ClientMessage::Event(ClientEvent::Chat { text: "/secret".into() }));
    assert_eq!(chat_texts(&out), vec![(None, "secret ran".into())]);

    // The JavaScript chat filter holds back spam; normal chat goes to the core.
    assert!(ext.on_message(&mut world, 2, &ClientMessage::Event(ClientEvent::Chat { text: "buy spam now".into() })).0);
    assert!(!ext.on_message(&mut world, 2, &ClientMessage::Event(ClientEvent::Chat { text: "hi all".into() })).0);

    // A client net event reaches the server script, which answers that client.
    let (handled, out) = ext.on_message(
        &mut world,
        2,
        &ClientMessage::ScriptEvent {
            name: "ping".into(),
            payload: "[41]".into(),
        },
    );
    assert!(handled);
    assert!(out.is_empty(), "the server does not wait for the scripts here");
    let out = tick_until(&mut ext, &mut world, |outs| !outs.is_empty());
    assert_eq!(script_events(&out), vec![(2, "pong".into(), "[42]".into())]);
    // Bad payloads are refused.
    // The freeroam menu's own event is the server's, never a script's.
    let remove = |payload: &str| ClientMessage::ScriptEvent { name: VEHICLE_REMOVE_EVENT.into(), payload: payload.into() };
    let seen = ext.stats.script_events_in;
    assert!(ext.on_message(&mut world, 2, &remove("[41]")).0);
    assert_eq!(world.discarded, vec![(2, 41)]);
    for bad in ["[]", "[-1]", "[\"41\"]", "41", "{}", "[41,2]", "nonsense"] {
        assert!(ext.on_message(&mut world, 2, &remove(bad)).0, "{bad}");
    }
    assert_eq!(world.discarded.len(), 1);
    let damage = |payload: &str| ClientMessage::ScriptEvent { name: VEHICLE_DAMAGE_EVENT.into(), payload: payload.into() };
    assert!(ext.on_message(&mut world, 2, &damage("[41,2148532225,812.5]")).0);
    assert_eq!(world.damaged, vec![(2, 41, 2_148_532_225, 812.5)]);
    for bad in ["[]", "[41]", "[41,-1,5]", "[41,4294967296,5]", "[41,1,\"x\"]", "[41,1,null]", "nonsense"] {
        assert!(ext.on_message(&mut world, 2, &damage(bad)).0, "{bad}");
    }
    assert_eq!(world.damaged.len(), 1);
    let moved = |payload: &str| ClientMessage::ScriptEvent { name: VEHICLE_MOVED_EVENT.into(), payload: payload.into() };
    assert!(ext.on_message(&mut world, 2, &moved("[41,7,1.5,-2.25,30,0,0,0.6,0.8,3,-0.5,0]")).0);
    let there = EmptyMove {
        vehicle: 41,
        seq: 7,
        position: Vec3::new(1.5, -2.25, 30.0),
        rotation: Quat { x: 0.0, y: 0.0, z: 0.6, w: 0.8 },
        velocity: Vec3::new(3.0, -0.5, 0.0),
    };
    assert_eq!(world.moved, vec![(2, there)]);
    for bad in ["[]", "[41,7,1,2,3,0,0,0,1]", "[41,-7,1,2,3,0,0,0,1,0,0,0]", "[41,7,1,2,\"3\",0,0,0,1,0,0,0]", "[41,7,1,2,null,0,0,0,1,0,0,0]"] {
        assert!(ext.on_message(&mut world, 2, &moved(bad)).0, "{bad}");
    }
    assert_eq!(world.moved.len(), 1);
    // Why a driver is out of his car is written down, and nothing else comes of it.
    let out_of = |payload: &str| ClientMessage::ScriptEvent { name: DRIVER_OUT_EVENT.into(), payload: payload.into() };
    let rejected = ext.stats.script_events_rejected;
    let good = "[true,19.3,\"the car burns\",41,1726.8,767.2,2.9,12.5,0,867,0,0,2,\"fire ragdoll\",\"cause 1B0E2F4C by himself\"]";
    let (handled, out) = ext.on_message(&mut world, 2, &out_of(good));
    assert!(handled && out.is_empty());
    assert_eq!(ext.stats.script_events_rejected, rejected);
    for bad in ["[]", "[1,19.3]", "nonsense", &good.replace("19.3", "null"), &good.replace("the car burns", &"x".repeat(500))] {
        assert!(ext.on_message(&mut world, 2, &out_of(bad)).0, "{bad}");
    }
    assert_eq!(ext.stats.script_events_rejected, rejected + 5);
    ext.on_message(&mut world, 2, &out_of(good));
    assert_eq!(ext.stats.script_events_rejected, rejected + 5);
    ext.on_message(&mut world, 2, &out_of(good));
    assert_eq!(ext.stats.script_events_rejected, rejected + 6, "six at once are enough");
    assert_eq!(ext.stats.script_events_in, seen);
    ext.stats.script_events_rejected = 0;

    let (_, out) = ext.on_message(&mut world, 2, &ClientMessage::ScriptEvent { name: "ping".into(), payload: "not json".into() });
    assert!(out.is_empty());
    assert_eq!(ext.stats.script_events_rejected, 1);

    // Admins can restart a resource; players cannot.
    let (_, out) = ext.on_message(&mut world, 2, &ClientMessage::Event(ClientEvent::Chat { text: "/restart demo".into() }));
    assert_eq!(chat_texts(&out), vec![(Some(2), "/restart is for server admins with the right to run resources".into())]);
    let (_, out) = ext.on_message(&mut world, 1, &ClientMessage::Event(ClientEvent::Chat { text: "/restart demo".into() }));
    assert!(out.iter().any(|o| matches!(o, Out::All(ServerMessage::ResourceStop { name }) if name == "demo")));
    assert!(out.iter().any(|o| matches!(o, Out::All(ServerMessage::ResourceStart { name, .. }) if name == "demo")));
    assert!(chat_texts(&out).contains(&(Some(1), "started demo".into())));

    // Script data survives a save.
    ext.save_now(&mut world);
    let saved = fs::read_to_string(dir.join("data").join("demo.json")).unwrap();
    assert!(saved.contains("Beta"), "{saved}");
}

#[test]
fn script_kick_and_player_damage_veto() {
    let dir = temp_dir("veto");
    let resources = dir.join("resources");
    write_resource(
        &resources,
        "rules",
        &[(
            "rules.lua",
            r#"
            on("playerDamage", function(attacker, victim, amount, weapon, melee) return not melee end)
            registerCommand("boot", function(source, args) kickPlayer(tonumber(args[1]), "booted") end, true)
            "#,
        )],
        r#"{"server_scripts": ["rules.lua"]}"#,
    );
    let mut world = FakeWorld::with(&[(1, "Alpha", true, 0.0), (2, "Beta", false, 2.0)]);
    let mut ext = Extensions::new(ExtConfig {
        resources_dir: Some(resources),
        ..Default::default()
    });
    ext.start_resources(&mut world);
    assert_eq!(accepted(&ext.on_message(&mut world, 1, &hit(2, 10.0, true, 0.0, 2.0)).1), Some(false));
    assert_eq!(accepted(&ext.on_message(&mut world, 1, &hit(2, 10.0, false, 0.0, 2.0)).1), Some(true));
    ext.on_message(&mut world, 1, &ClientMessage::Event(ClientEvent::Chat { text: "/boot 2".into() }));
    assert_eq!(world.kicked, vec![(2, "booted".to_string())]);
}

fn scripted(tag: &str, lua: &str, world: &mut FakeWorld) -> Extensions {
    let resources = temp_dir(tag).join("resources");
    write_resource(&resources, "test", &[("server.lua", lua)], r#"{"server_scripts": ["server.lua"]}"#);
    let mut ext = Extensions::new(ExtConfig {
        resources_dir: Some(resources),
        ..Default::default()
    });
    ext.start_resources(world);
    assert_eq!(ext.resource_names(), vec!["test".to_string()]);
    ext
}

/// Names change, and somebody else may have them then: a script keeps what belongs to a player under his account.
#[test]
fn scripts_know_a_player_by_his_account() {
    let mut world = FakeWorld::with(&[(1, "Alpha", false, 0.0), (2, "Beta", false, 3.0)]);
    let mut ext = scripted(
        "account",
        r#"
        registerCommand("who", function(source)
            local all = {}
            for _, p in ipairs(getPlayers()) do all[#all + 1] = p.name .. "=" .. type(p.account) .. ":" .. tostring(p.account) end
            sendChat(source, table.concat(all, " ") .. " " .. tostring(getPlayerAccount(1)) .. " " .. tostring(getPlayerAccount(2))
                .. " " .. tostring(getPlayerAccount(99)) .. " " .. (getPlayerAccount(2) or getPlayerName(2)))
        end)
        "#,
        &mut world,
    );
    let (handled, out) = ext.on_message(&mut world, 1, &ClientMessage::Event(ClientEvent::Chat { text: "/who".into() }));
    assert!(handled);
    assert_eq!(chat_texts(&out), vec![(Some(1), "Alpha=string:4242 Beta=nil:nil 4242 nil nil Beta".into())]);
}

/// A rush of joins used to stop the server: each one copied every player and
/// waited for the scripts. 8,000 at once took 7.8 s.
#[test]
fn joins_and_leaves_do_not_wait_for_slow_scripts() {
    let mut world = FakeWorld::default();
    let mut ext = scripted(
        "rush",
        r#"
        local heard = 0
        on("playerJoined", function(id, name)
            heard = heard + 1
            local x = 0
            for i = 1, 200000 do x = x + i % 7 end
            emitClient("joined", id, heard, getPlayerName(id) == name)
        end)
        on("playerDropped", function(id, name) emitClient("left", id, name, getPlayerName(id) == nil) end)
        "#,
        &mut world,
    );
    let before = world.copies.get();
    let start = Instant::now();
    for id in 1..=200 {
        world.add(id, &format!("p{id}"), id as f32);
        ext.on_join(&mut world, id, &format!("p{id}"));
    }
    world.players.retain(|p| p.id != 7);
    ext.on_leave(&mut world, 7);
    let took = start.elapsed();
    assert_eq!(world.copies.get(), before, "a join must not copy every player");

    let outs = tick_until(&mut ext, &mut world, |outs| outs.len() == 201);
    assert!(took * 4 < start.elapsed(), "200 joins waited {took:?} for the scripts");
    let events = script_events(&outs);
    for (index, (id, name, payload)) in events.iter().take(200).enumerate() {
        assert_eq!((*id, name.as_str()), (index as u64 + 1, "joined"));
        assert_eq!(*payload, format!("[{},true]", index + 1), "in order, and the scripts know the player");
    }
    assert_eq!(events[200], (7, "left".into(), r#"["p7",true]"#.into()));
}

/// Scripts that run while the server goes on still read real positions, and
/// many of them share one copy of the world.
#[test]
fn posted_scripts_read_live_positions_from_few_copies() {
    let mut world = FakeWorld::default();
    let mut ext = scripted(
        "where",
        r#"
        onNet("where", function(id)
            local p = getPlayerPosition(id)
            emitClient("at", id, p.x, getPlayerHealth(id), isPlayerAdmin(id))
        end)
        "#,
        &mut world,
    );
    for id in 1..=50 {
        world.add(id, &format!("p{id}"), 0.0);
        ext.on_join(&mut world, id, &format!("p{id}"));
    }
    // Everybody moves after the join; the scripts must not see the old place.
    for player in &mut world.players {
        player.position.x = player.id as f32 * 10.0;
        player.admin = player.id == 3;
    }
    let before = world.copies.get();
    for id in 1..=50 {
        let ask = ClientMessage::ScriptEvent {
            name: "where".into(),
            payload: "[]".into(),
        };
        assert!(ext.on_message(&mut world, id, &ask).0);
    }
    let outs = tick_until(&mut ext, &mut world, |outs| outs.len() == 50);
    for (id, name, payload) in script_events(&outs) {
        let place: Vec<Value> = serde_json::from_str(&payload).unwrap();
        assert_eq!(name, "at");
        assert_eq!(place[0].as_f64(), Some(id as f64 * 10.0));
        assert_eq!(place[1].as_f64(), Some(200.0));
        assert_eq!(place[2].as_bool(), Some(id == 3));
    }
    assert!(world.copies.get() - before <= 10, "{} copies for 50 scripts", world.copies.get() - before);
}

/// A command waits for its script, so it reads the world as it is now.
#[test]
fn commands_see_the_world_as_it_is_and_earlier_answers_come_first() {
    let mut world = FakeWorld::with(&[(1, "Alpha", false, 5.0)]);
    let mut ext = scripted(
        "now",
        r#"
        on("playerJoined", function(id) sendChat(id, "welcome") end)
        registerCommand("at", function(id) sendChat(id, "at " .. getPlayerPosition(id).x .. " " .. tostring(isPlayerAdmin(id))) end)
        "#,
        &mut world,
    );
    ext.on_join(&mut world, 1, "Alpha");
    let ask = |ext: &mut Extensions, world: &mut FakeWorld| {
        let chat = ClientMessage::Event(ClientEvent::Chat { text: "/at".into() });
        chat_texts(&ext.on_message(world, 1, &chat).1)
    };
    assert_eq!(
        ask(&mut ext, &mut world),
        vec![(Some(1), "welcome".into()), (Some(1), "at 5.0 false".into())]
    );
    world.players[0].position.x = 6.5;
    world.players[0].admin = true;
    assert_eq!(ask(&mut ext, &mut world), vec![(Some(1), "at 6.5 true".into())]);
}

/// What an admin may do is asked for every operation, in the menu and in the chat.
#[test]
fn an_admin_only_does_what_he_has_the_right_to() {
    let mut world = FakeWorld::with(&[(1, "Mod", true, 0.0), (2, "Beta", false, 1.0)]);
    world.players[0].rights = rights::PLAYERS;
    let audit = std::env::temp_dir().join(format!("ext-audit-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&audit);
    let mut ext = Extensions::new(ExtConfig { audit_log: Some(audit.clone()), ..Default::default() });
    let told = |outs: &[Out]| {
        outs.iter().find_map(|out| match out {
            Out::To(1, ServerMessage::ScriptEvent { name, payload }) if name == ADMIN_RIGHTS_EVENT => Some(payload.clone()),
            _ => None,
        })
    };
    let joined = ext.on_join(&mut world, 1, "Mod");
    assert!(told(&joined).unwrap().contains(&format!("\"rights\":{}", rights::PLAYERS)));
    assert!(told(&ext.on_join(&mut world, 2, "Beta")).is_none());
    let mut ask = |world: &mut FakeWorld, player: u64, request: &str| {
        let (_, outs) = ext.on_message(world, player, &ClientMessage::ScriptEvent { name: ADMIN_EVENT.into(), payload: request.into() });
        outs.iter()
            .find_map(|out| match out {
                Out::To(_, ServerMessage::ScriptEvent { name, payload }) if name == ADMIN_REPLY_EVENT => Some(payload.clone()),
                _ => None,
            })
            .unwrap()
    };
    assert!(ask(&mut world, 1, r#"[1,"status"]"#).contains("\"ok\":true"));
    assert!(ask(&mut world, 1, r#"[2,"grant",2,100]"#).contains("without the right"));
    assert!(ask(&mut world, 1, r#"[3,"restart"]"#).contains("without the right"));
    assert!(ask(&mut world, 1, r#"[4,"kick",2]"#).contains("\"ok\":true"));
    assert!(ask(&mut world, 2, r#"[5,"kick",1]"#).contains("not mark you as an admin"));
    // The server's own operation is not for anybody in the game.
    assert!(ask(&mut world, 1, r#"[6,"_rights",2]"#).contains("\"ok\":false"));
    assert_eq!(world.kicked.len(), 1);
    let written = std::fs::read_to_string(&audit).unwrap();
    assert_eq!(written.lines().count(), 1, "{written}");
    assert!(written.contains("\"action\":\"kick\"") && written.contains("[in the game: Mod]"), "{written}");
    let (_, outs) = ext.on_message(&mut world, 1, &ClientMessage::Event(ClientEvent::Chat { text: "/stop demo".into() }));
    let text = format!("{outs:?}");
    assert!(text.contains("right to run resources"), "{text}");
    let _ = std::fs::remove_file(audit);
}

/// One request of the F4 menu and its answer.
fn admin_asks(ext: &mut Extensions, world: &mut FakeWorld, player: u64, request: &str) -> Value {
    let message = ClientMessage::ScriptEvent { name: ADMIN_EVENT.into(), payload: request.into() };
    let (_, outs) = ext.on_message(world, player, &message);
    let text = outs
        .iter()
        .find_map(|out| match out {
            Out::To(_, ServerMessage::ScriptEvent { name, payload }) if name == ADMIN_REPLY_EVENT => Some(payload.clone()),
            _ => None,
        })
        .expect("an answer");
    assert!(text.len() <= MAX_SCRIPT_PAYLOAD, "{} bytes", text.len());
    serde_json::from_str(&text).expect("JSON")
}

/// The menu says where a vehicle goes; the ones from before make room unless
/// the admin keeps them, and one request takes them all away.
#[test]
fn an_admin_puts_vehicles_where_he_wants_them() {
    let mut world = FakeWorld::with(&[(1, "Admin", true, 5.0), (2, "Beta", false, 1.0)]);
    let mut ext = Extensions::new(ExtConfig::default());
    ext.on_join(&mut world, 1, "Admin");
    let put = r#"[1,"spawn_vehicle","4892be1f9e76de37",10.5,-20.25,3.5,90,false]"#;
    let first = admin_asks(&mut ext, &mut world, 1, put);
    assert_eq!(first["ok"], true, "{first}");
    assert_eq!(first["data"]["model"], "4892be1f9e76de37");
    let car = &world.vehicles[0];
    assert_eq!((car.position.x, car.position.y, car.position.z), (10.5, -20.25, 3.5));
    assert_eq!((car.owner, car.rotation.z), (1, 90.0));
    // Without `keep` the last one goes, with it both stay.
    admin_asks(&mut ext, &mut world, 1, put);
    assert_eq!(world.vehicles.len(), 1);
    admin_asks(&mut ext, &mut world, 1, &put.replace("false", "true"));
    assert_eq!(world.vehicles.len(), 2);
    // Just the model, as before: beside the admin, the server's own.
    admin_asks(&mut ext, &mut world, 1, r#"[2,"spawn_vehicle","4892be1f9e76de37"]"#);
    assert_eq!((world.vehicles[2].owner, world.vehicles[2].position.x), (0, 5.0));
    let gone = admin_asks(&mut ext, &mut world, 1, r#"[3,"tidy_vehicles"]"#);
    assert_eq!(gone["data"]["removed"], 2);
    assert_eq!(world.vehicles.len(), 1);
    for wrong in [
        r#"[4,"spawn_vehicle","4892be1f9e76de37",10.5,"x",3.5]"#,
        r#"[5,"spawn_vehicle","0",1,2,3]"#,
        r#"[6,"spawn_vehicle"]"#,
    ] {
        assert_eq!(admin_asks(&mut ext, &mut world, 1, wrong)["ok"], false, "{wrong}");
    }
    assert_eq!(admin_asks(&mut ext, &mut world, 2, put)["ok"], false);
    assert_eq!(world.vehicles.len(), 1);
}

#[test]
fn an_admin_holds_the_clock_and_the_weather() {
    let mut world = FakeWorld::with(&[(1, "Admin", true, 0.0)]);
    let mut ext = Extensions::new(ExtConfig::default());
    ext.on_join(&mut world, 1, "Admin");
    let said = admin_asks(&mut ext, &mut world, 1, r#"[1,"hold_time",true]"#);
    assert_eq!((&said["data"]["clock_held"], &said["data"]["weather_held"]), (&Value::Bool(true), &Value::Bool(false)));
    admin_asks(&mut ext, &mut world, 1, r#"[2,"hold_weather",true]"#);
    assert_eq!(world.held, WorldHold { clock: true, weather: true });
    admin_asks(&mut ext, &mut world, 1, r#"[3,"hold_time",false]"#);
    assert_eq!(world.held, WorldHold { clock: false, weather: true });
    assert_eq!(admin_asks(&mut ext, &mut world, 1, r#"[4,"hold_time"]"#)["ok"], false);
}

/// To a player, and a player to the admin: his game is told where, and the
/// server knows that he is about to be there.
#[test]
fn an_admin_goes_to_a_player_and_brings_him() {
    let mut world = FakeWorld::with(&[(1, "Admin", true, 5.0), (2, "Beta", false, 900.0)]);
    let mut ext = Extensions::new(ExtConfig::default());
    ext.on_join(&mut world, 1, "Admin");
    let there = admin_asks(&mut ext, &mut world, 1, r#"[1,"where",2]"#);
    assert_eq!((&there["data"]["name"], there["data"]["x"].as_f64()), (&Value::String("Beta".into()), Some(900.0)));
    let message = ClientMessage::ScriptEvent { name: ADMIN_EVENT.into(), payload: r#"[2,"bring",2]"#.into() };
    let (_, outs) = ext.on_message(&mut world, 1, &message);
    let events = script_events(&outs);
    let (_, _, told) = events.iter().find(|(id, name, _)| *id == 2 && name == ADMIN_BRING_EVENT).expect("Beta's game is told");
    let told: Value = serde_json::from_str(told).unwrap();
    assert_eq!((told["x"].as_f64(), &told["by"]), (Some(6.5), &Value::String("Admin".into())));
    assert_eq!(world.expected.len(), 1);
    assert_eq!((world.expected[0].0, world.expected[0].1.x), (2, 6.5));
    for wrong in [r#"[3,"bring",1]"#, r#"[4,"bring",77]"#, r#"[5,"where",77]"#, r#"[6,"where"]"#] {
        assert_eq!(admin_asks(&mut ext, &mut world, 1, wrong)["ok"], false, "{wrong}");
    }
    assert_eq!(admin_asks(&mut ext, &mut world, 2, r#"[7,"where",1]"#)["ok"], false);
}

/// Who sits in a car says what it wears; every game that shows it hears that,
/// at once and when it changes, and nobody else can say it.
#[test]
fn a_car_looks_the_same_for_everybody() {
    use carlooks::{VEHICLE_LOOKS_EVENT, VEHICLE_LOOK_EVENT};
    let mut world = FakeWorld::with(&[(1, "Driver", false, 0.0), (2, "Friend", false, 5.0), (3, "Late", false, 9.0)]);
    let mut ext = Extensions::new(ExtConfig::default());
    for (id, name) in [(1, "Driver"), (2, "Friend"), (3, "Late")] {
        ext.on_join(&mut world, id, name);
    }
    let mut say = |world: &mut FakeWorld, player: u64, name: &str, payload: &str| {
        let (handled, outs) = ext.on_message(world, player, &ClientMessage::ScriptEvent { name: name.into(), payload: payload.into() });
        assert!(handled);
        script_events(&outs)
    };
    let look = |vehicle: u64, look: &str| format!("[{vehicle},\"{look}\"]");
    // The friend's game wants to show the car before anybody said what it wears: it hears that, too.
    let nothing = |vehicle: u64| (2, VEHICLE_LOOK_EVENT.to_string(), look(vehicle, ""));
    assert_eq!(say(&mut world, 2, VEHICLE_LOOKS_EVENT, "[71,72]"), vec![nothing(71), nothing(72)]);
    world.aboard.insert(1, 71);
    let first = look(71, "A547B790:06540D01:AAADgvwA");
    assert_eq!(say(&mut world, 1, VEHICLE_LOOK_EVENT, &first), vec![(2, VEHICLE_LOOK_EVENT.to_string(), first.clone())]);
    // The same again is no news. Another paint is.
    assert!(say(&mut world, 1, VEHICLE_LOOK_EVENT, &first).is_empty());
    let second = look(71, "A547B790:00000000:AAADwP_u");
    assert_eq!(say(&mut world, 1, VEHICLE_LOOK_EVENT, &second), vec![(2, VEHICLE_LOOK_EVENT.to_string(), second.clone())]);
    // Who comes later asks and gets it as it is now.
    assert_eq!(say(&mut world, 3, VEHICLE_LOOKS_EVENT, "[71]"), vec![(3, VEHICLE_LOOK_EVENT.to_string(), second.clone())]);
    // Nobody paints a car from outside, and only names of parts go through.
    assert!(say(&mut world, 3, VEHICLE_LOOK_EVENT, &look(71, "00000000:BADBADBA:")).is_empty());
    for bad in ["", "xyz", "A547B790:06540D01", "A547B790:06540D0G:", "a547b790:06540d01:", "A547B790;06540D01:", "A547B790:06540D01:AAA", "A547B790:06540D01:AA+D", "D4F4F125,9ECDD611"] {
        assert!(!carlooks::is_look(bad), "{bad}");
        assert!(say(&mut world, 1, VEHICLE_LOOK_EVENT, &look(71, bad)).is_empty(), "{bad}");
    }
    for bad in ["[71]", "[0,\"A547B790:06540D01:AAAD\"]", "nonsense"] {
        assert!(say(&mut world, 1, VEHICLE_LOOK_EVENT, bad).is_empty(), "{bad}");
    }
    // The longest one fits into a message, whatever number the vehicle has.
    let longest = format!("A547B790:06540D01:{}", "AZ-_".repeat(176));
    assert!(carlooks::is_look(&longest) && !carlooks::is_look(&(longest.clone() + "AAAA")));
    assert!(look(u64::MAX, &longest).len() <= MAX_SCRIPT_PAYLOAD);
    let many = format!("[{}]", (1..=41).map(|i| i.to_string()).collect::<Vec<_>>().join(","));
    assert!(say(&mut world, 3, VEHICLE_LOOKS_EVENT, &many).is_empty());
    // His game is a moment ahead of the server: it counts as soon as he sits there for it too.
    let third = look(72, "00000000:11111111:");
    assert!(say(&mut world, 1, VEHICLE_LOOK_EVENT, &third).is_empty());
    world.aboard.insert(1, 72);
    assert_eq!(script_events(&ext.tick(&mut world)), vec![(2, VEHICLE_LOOK_EVENT.to_string(), third)]);
    assert_eq!(ext.cars.known(), 2);
}

/// The game that runs somebody of the city says what he looks like and what
/// has happened to his car; every game that shows a copy hears it, at once and
/// when it changes, and nobody else can say it.
#[test]
fn the_city_looks_the_same_for_everybody() {
    use npcabout::{NPC_ABOUT_EVENT, NPC_WHO_EVENT};
    let mut world = FakeWorld::with(&[(1, "Owner", false, 0.0), (2, "Friend", false, 5.0), (3, "Late", false, 9.0)]);
    world.npcs.extend([(7, 1), (8, 1), (9, 2)]);
    let mut ext = Extensions::new(ExtConfig::default());
    for (id, name) in [(1, "Owner"), (2, "Friend"), (3, "Late")] {
        ext.on_join(&mut world, id, name);
    }
    let mut say = |world: &mut FakeWorld, player: u64, name: &str, payload: &str| {
        let (handled, outs) = ext.on_message(world, player, &ClientMessage::ScriptEvent { name: name.into(), payload: payload.into() });
        assert!(handled);
        script_events(&outs)
    };
    let to = |player: u64, payload: &str| (player, NPC_ABOUT_EVENT.to_string(), payload.to_string());
    // A copy is there before anything was said about the real one.
    assert_eq!(say(&mut world, 2, NPC_WHO_EVENT, "[7,8]"), vec![to(2, "[7,\"\",0,0]"), to(2, "[8,\"\",0,0]")]);
    let man = "[7,\"L5D4BA9DE\",0,0]";
    assert_eq!(say(&mut world, 1, NPC_ABOUT_EVENT, man), vec![to(2, man)]);
    assert!(say(&mut world, 1, NPC_ABOUT_EVENT, man).is_empty(), "the same again is no news");
    let car = "[8,\"A547B790:06540D01:AAADgvwA\",0,0]";
    assert_eq!(say(&mut world, 1, NPC_ABOUT_EVENT, car), vec![to(2, car)]);
    // Somebody shoots at it. What it looks like stays known when the game cannot say it at the moment.
    let shot = "[8,\"A547B790:06540D01:AAADgvwA\",2148532227,0]";
    assert_eq!(say(&mut world, 1, NPC_ABOUT_EVENT, "[8,\"\",2148532227,0]"), vec![to(2, shot)]);
    assert_eq!(say(&mut world, 3, NPC_WHO_EVENT, "[8]"), vec![to(3, shot)]);
    // He lights a cigarette, and that is news too.
    let smoker = "[7,\"L5D4BA9DE\",0,2902334117]";
    assert_eq!(say(&mut world, 1, NPC_ABOUT_EVENT, smoker), vec![to(2, smoker)]);
    // He sits down, and the others hear on which bench; when he gets up there is no bench any more.
    let sits = "[7,\"L5D4BA9DE\",0,1214770627,[-32285,4561,-340,1571]]";
    assert_eq!(say(&mut world, 1, NPC_ABOUT_EVENT, sits), vec![to(2, sits)]);
    assert!(say(&mut world, 1, NPC_ABOUT_EVENT, sits).is_empty());
    assert_eq!(say(&mut world, 1, NPC_ABOUT_EVENT, "[7,\"\",0,0,[-32285,4561,-340,1571]]"), vec![to(2, man)]);
    // Only the game that runs him says it.
    assert!(say(&mut world, 3, NPC_ABOUT_EVENT, "[7,\"L00000001\",0,0]").is_empty());
    world.npcs.insert(7, 2);
    assert!(say(&mut world, 1, NPC_ABOUT_EVENT, "[7,\"L00000001\",0,0]").is_empty(), "he runs elsewhere by now");
    // To the one who says it nothing goes back.
    assert!(say(&mut world, 2, NPC_ABOUT_EVENT, "[7,\"L00000002\",0,0]").is_empty());
    for bad in ["[7,\"L0000001\",0,0]", "[7,\"l00000001\",0,0]", "[7,\"red\",0,0]", "[0,\"L00000001\",0,0]", "[7,\"L00000001\"]", "[7,\"L00000001\",-1,0]", "[7,\"L00000001\",0]", "[]", "[7,\"L00000001\",0,5,[1,2,3]]", "[7,\"L00000001\",0,5,[1,2,3,4000000000]]", "[7,\"L00000001\",0,5,[1,2,3,300000000]]", "[7,\"L00000001\",0,5,\"there\"]"] {
        assert!(say(&mut world, 2, NPC_ABOUT_EVENT, bad).is_empty(), "{bad}");
        assert!(say(&mut world, 2, NPC_WHO_EVENT, bad).is_empty(), "{bad}");
    }
    // His game is a moment ahead of the server, which has not heard of this one yet.
    assert!(say(&mut world, 1, NPC_ABOUT_EVENT, "[10,\"L00000003\",0,0]").is_empty());
    assert_eq!(say(&mut world, 3, NPC_WHO_EVENT, "[10]"), vec![to(3, "[10,\"\",0,0]")]);
    world.npcs.insert(10, 1);
    assert_eq!(script_events(&ext.tick(&mut world)), vec![to(3, "[10,\"L00000003\",0,0]")]);
    assert_eq!(ext.npcs.known(), 3);
}

/// However many resources there are, the menu sees every one: page after page.
#[test]
fn the_menu_sees_every_resource() {
    let resources = temp_dir("many").join("resources");
    let names: Vec<String> = (0..70).map(|i| format!("resource-with-a-long-name-{i:02}")).collect();
    for name in &names {
        let dir = resources.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("resource.json"), format!("{{\"name\":\"{name}\",\"version\":\"1.0.0\"}}")).unwrap();
    }
    let mut world = FakeWorld::with(&[(1, "Admin", true, 0.0)]);
    let mut ext = Extensions::new(ExtConfig { resources_dir: Some(resources), ..Default::default() });
    ext.on_join(&mut world, 1, "Admin");
    let (mut seen, mut offset, mut pages) = (Vec::new(), 0, 0);
    loop {
        let page = admin_asks(&mut ext, &mut world, 1, &format!("[1,\"resources\",{offset}]"));
        let data = &page["data"];
        assert_eq!(data["total_available"], 70);
        seen.extend(data["available"].as_array().unwrap().iter().map(|n| n.as_str().unwrap().to_string()));
        offset = data["next"].as_u64().unwrap();
        pages += 1;
        if offset == 0 {
            break;
        }
    }
    assert_eq!(seen, names, "{pages} pages");
    assert!(pages > 3);
}

/// Puts the parts of `leonida:ui` events together again, the way a game does.
fn ui_calls(events: &[(u64, String, String)]) -> Vec<(u64, String, Value)> {
    let mut calls = Vec::new();
    let mut parts: BTreeMap<(u64, u64), Vec<String>> = BTreeMap::new();
    for (player, name, payload) in events {
        if name != UI_EVENT {
            continue;
        }
        assert!(payload.len() <= MAX_SCRIPT_PAYLOAD, "{} bytes", payload.len());
        let (resource, id, part, count, text): (String, u64, usize, usize, String) = serde_json::from_str(payload).expect("a part");
        let list = parts.entry((*player, id)).or_default();
        assert_eq!(list.len(), part, "in order");
        list.push(text);
        if list.len() == count {
            calls.push((*player, resource, serde_json::from_str(&list.concat()).expect("the whole call")));
        }
    }
    calls
}

#[test]
fn a_server_script_opens_a_panel_and_hears_the_player() {
    let mut world = FakeWorld::with(&[(4, "Vee", false, 0.0)]);
    let mut ext = scripted(
        "ui",
        r#"
        registerCommand("shop", function(source)
          local rows = {}
          for i = 1, 60 do rows[i] = { id = "item" .. i, label = "Pistol \"No. " .. i .. "\" – très bon", right = "$" .. i * 100 } end
          local shop = ui.open(source, { id = "shop", title = "Guns", focus = true, children = {
            { type = "list", id = "guns", items = rows, onSelect = function(who, id)
              ui.open(who, { id = "shop", title = "You want " .. id }) end } } })
          shop:set("guns", { rows = 9 })
        end)
        "#,
        &mut world,
    );
    let (_, outs) = ext.on_message(&mut world, 4, &ClientMessage::Event(ClientEvent::Chat { text: "/shop".into() }));
    let calls = ui_calls(&script_events(&outs));
    assert_eq!((calls[0].0, calls[0].1.as_str()), (4, "test"));
    assert_eq!(calls[0].2["op"], "open");
    assert_eq!(calls[0].2["def"]["children"][0]["items"][59]["label"], "Pistol \"No. 60\" – très bon");
    assert_eq!(calls[1].2, serde_json::json!({"op": "set", "panel": "shop", "node": "guns", "def": {"rows": 9}}));

    // The player picks a row in the game.
    ext.on_message(
        &mut world,
        4,
        &ClientMessage::ScriptEvent {
            name: UI_EVENT.into(),
            payload: r#"["test","shop","guns","select","item7"]"#.into(),
        },
    );
    let outs = tick_until(&mut ext, &mut world, |outs| !ui_calls(&script_events(outs)).is_empty());
    assert_eq!(ui_calls(&script_events(&outs))[0].2["def"]["title"], "You want item7");

    // The panels go with the resource.
    let closes = |outs: &[Out]| outs.iter().any(|o| matches!(o, Out::All(ServerMessage::ScriptEvent { name, .. }) if name == UI_EVENT));
    let outs = ext.stop_resource(&mut world, "test");
    if !closes(&outs) {
        tick_until(&mut ext, &mut world, closes);
    }
}

/// The same resource in both languages: a marker for everybody, one for the
/// player who asks, a command that sends a taxi's passenger somewhere, and
/// what players do on the map.
#[test]
fn a_server_script_marks_the_map_and_hears_the_players() {
    let lua = r##"
        local shop = map.marker({ x = 10, y = 20, z = 3, icon = "cash", colour = "#22cc88", label = "Shop" })
        registerCommand("open", function() shop:set({ label = "Open" }):set({ colour = "green" }) end)
        registerCommand("close", function() shop:remove() end)
        registerCommand("mine", function(source) map.marker({ x = 1, y = 2, player = source, kind = "home" }) end)
        registerCommand("taxi", function(source) map.destination(source, { x = 5, y = 6, z = 7 }) end)
        registerCommand("nowhere", function(source) map.destination(source) end)
        registerCommand("wrong", function() map.marker({ x = 1 }) end)
        on("markerPlaced", function(player, m) sendChat(-1, player .. " placed " .. m.kind .. " " .. m.label .. " at " .. m.x) end)
        on("markerRemoved", function(player, id) sendChat(-1, player .. " removed one") end)
        on("destinationSet", function(player, vehicle, at) sendChat(-1, player .. " in " .. vehicle .. " to " .. (at and at.x or "nowhere")) end)
    "##;
    let js = r##"
        const shop = map.marker({ x: 10, y: 20, z: 3, icon: "cash", colour: "#22cc88", label: "Shop" });
        registerCommand("open", () => shop.set({ label: "Open" }).set({ colour: "green" }));
        registerCommand("close", () => shop.remove());
        registerCommand("mine", (source) => { map.marker({ x: 1, y: 2, player: source, kind: "home" }); });
        registerCommand("taxi", (source) => map.destination(source, { x: 5, y: 6, z: 7 }));
        registerCommand("nowhere", (source) => map.destination(source));
        registerCommand("wrong", () => { map.marker({ x: 1 }); });
        on("markerPlaced", (player, m) => sendChat(-1, `${player} placed ${m.kind} ${m.label} at ${m.x}`));
        on("markerRemoved", (player) => sendChat(-1, `${player} removed one`));
        on("destinationSet", (player, vehicle, at) => sendChat(-1, `${player} in ${vehicle} to ${at ? at.x : "nowhere"}`));
    "##;
    for (file, code) in [("server.lua", lua), ("server.js", js)] {
        let mut world = FakeWorld::with(&[(4, "Vee", false, 0.0), (5, "Jay", false, 100.0)]);
        let resources = temp_dir("map").join("resources");
        write_resource(&resources, "test", &[(file, code)], &format!(r#"{{"server_scripts": ["{file}"]}}"#));
        let mut ext = Extensions::new(ExtConfig {
            resources_dir: Some(resources),
            ..Default::default()
        });
        ext.start_resources(&mut world);
        let game = |payload: &str| ClientMessage::ScriptEvent { name: MAP_EVENT.into(), payload: payload.into() };
        let maps = |outs: &[Out], player: u64| -> Vec<Value> {
            script_events(outs)
                .into_iter()
                .filter(|(to, name, _)| *to == player && name == MAP_EVENT)
                .map(|(_, _, payload)| serde_json::from_str(&payload).unwrap())
                .collect()
        };
        let has = |outs: &[Out], player: u64, what: &str| maps(outs, player).into_iter().find(|m| m.get(what).is_some()).map(|m| m[what].clone());
        let said = |text: &'static str| move |outs: &[Out]| chat_texts(outs).iter().any(|(_, line)| line.contains(text));

        let (handled, outs) = ext.on_message(&mut world, 4, &game(r#"["hello",1]"#));
        assert!(handled && has(&outs, 4, "rules").is_some());
        let outs = tick_until(&mut ext, &mut world, |outs| has(outs, 4, "add").is_some());
        let row = has(&outs, 4, "add").unwrap()[0].clone();
        assert_eq!(row.as_array().unwrap()[1..], serde_json::json!([0, 0, "cash", "#22cc88", 10.0, 20.0, 3.0, "all", "Shop", "test"]).as_array().unwrap()[1..]);
        assert!(maps(&outs, 5).is_empty(), "{file}: player 5's game does not know the kit");

        let command = |ext: &mut Extensions, world: &mut FakeWorld, text: &str| {
            ext.on_message(world, 4, &ClientMessage::Event(ClientEvent::Chat { text: text.into() })).1
        };
        command(&mut ext, &mut world, "/open");
        let outs = tick_until(&mut ext, &mut world, |outs| maps(outs, 4).iter().any(|m| m["add"][0][3] == "green"));
        assert!(maps(&outs, 4).iter().any(|m| m["add"][0][8] == "Open"), "{file}: {outs:?}");
        command(&mut ext, &mut world, "/mine");
        let outs = tick_until(&mut ext, &mut world, |outs| has(outs, 4, "add").is_some());
        assert_eq!(has(&outs, 4, "add").unwrap()[0][2], "home");
        command(&mut ext, &mut world, "/taxi");
        let outs = tick_until(&mut ext, &mut world, |outs| has(outs, 4, "go").is_some());
        assert_eq!(has(&outs, 4, "go").unwrap(), serde_json::json!([5.0, 6.0, 7.0, "test"]));
        command(&mut ext, &mut world, "/nowhere");
        let outs = tick_until(&mut ext, &mut world, |outs| has(outs, 4, "go").is_some());
        assert_eq!(has(&outs, 4, "go").unwrap(), serde_json::json!([]));
        command(&mut ext, &mut world, "/wrong");

        // What the player does on their map reaches the script.
        let (_, outs) = ext.on_message(&mut world, 4, &game(r#"["add",1,"skull","red",-30.5,1,2,"all","Boss"]"#));
        let id = has(&outs, 4, "ok").unwrap()[1].as_u64().unwrap();
        tick_until(&mut ext, &mut world, said("4 placed skull Boss at -30.5"));
        ext.on_message(&mut world, 4, &game(&format!(r#"["del",{id}]"#)));
        tick_until(&mut ext, &mut world, said("4 removed one"));
        world.aboard.insert(4, 77);
        ext.on_message(&mut world, 4, &game(r#"["way",250,1,2]"#));
        tick_until(&mut ext, &mut world, said("4 in 77 to 250"));
        ext.on_message(&mut world, 4, &game(r#"["way"]"#));
        tick_until(&mut ext, &mut world, said("4 in 77 to nowhere"));

        // The script's markers go when it stops.
        command(&mut ext, &mut world, "/close");
        tick_until(&mut ext, &mut world, |outs| has(outs, 4, "del").is_some());
        ext.stop_resource(&mut world, "test");
        tick_until(&mut ext, &mut world, |outs| has(outs, 4, "del").is_some());
        assert_eq!(ext.stats.map.markers, 0);
    }
}

/// Ticks until somebody is told something about a hot reload, five seconds at most: what the admin reads, and everything that went out.
fn reloaded(ext: &mut Extensions, world: &mut FakeWorld) -> (String, Vec<Out>) {
    let end = Instant::now() + Duration::from_secs(5);
    let mut all = Vec::new();
    while Instant::now() < end {
        all.extend(ext.tick(world));
        let told: Vec<(Option<u64>, String)> = all
            .iter()
            .filter_map(|o| match o {
                Out::To(id, ServerMessage::Event(WorldEvent::Chat { name, text, .. })) if name == "Hot reload" => Some((Some(*id), text.clone())),
                Out::All(ServerMessage::Event(WorldEvent::Chat { name, text, .. })) if name == "Hot reload" => Some((None, text.clone())),
                _ => None,
            })
            .collect();
        if let [(whom, text)] = &told[..] {
            assert_eq!(*whom, Some(1), "only the admin hears of it");
            return (text.clone(), all);
        }
        assert!(told.len() < 2, "{told:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
    (String::new(), all)
}
/// Nothing happens for a second.
fn quiet(ext: &mut Extensions, world: &mut FakeWorld) -> bool {
    let end = Instant::now() + Duration::from_millis(1300);
    while Instant::now() < end {
        if !ext.tick(world).is_empty() {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}
fn says(ext: &mut Extensions, world: &mut FakeWorld, line: &str) -> String {
    let (_, out) = ext.on_message(world, 2, &ClientMessage::Event(ClientEvent::Chat { text: line.into() }));
    chat_texts(&out).into_iter().map(|t| t.1).collect::<Vec<_>>().join(" | ")
}
fn sent(out: &[Out]) -> Vec<(String, Vec<String>)> {
    out.iter()
        .filter_map(|o| match o {
            Out::All(ServerMessage::ResourceStart { name, files, .. }) => Some((name.clone(), files.iter().map(|f| f.0.clone()).collect())),
            Out::All(ServerMessage::ResourceStop { name }) => Some((name.clone(), Vec::new())),
            _ => None,
        })
        .collect()
}

#[test]
fn hot_reload_a_saved_script_runs_and_a_mistake_in_one_does_not() {
    let dir = temp_dir("hot");
    let resources = dir.join("resources");
    let counts = |word: &str| format!("local n = 0\nregisterCommand(\"{}\", function(source)\n  n = n + 1\n  sendChat(source, \"{word} \" .. n)\nend)\n", if word == "other" { "other" } else { "say" });
    let manifest = r#"{"server_scripts": ["server.lua"], "client_scripts": ["hud.js"]}"#;
    write_resource(&resources, "demo", &[("server.lua", &counts("one")), ("hud.js", "onTick(() => {});")], manifest);
    write_resource(&resources, "other", &[("server.lua", &counts("other"))], r#"{"server_scripts": ["server.lua"]}"#);
    let mut world = FakeWorld::with(&[(1, "Alpha", true, 0.0), (2, "Beta", false, 3.0)]);
    let mut ext = Extensions::new(ExtConfig { resources_dir: Some(resources.clone()), hot_reload: true, ..Default::default() });
    ext.start_resources(&mut world);
    assert_eq!((says(&mut ext, &mut world, "/say"), says(&mut ext, &mut world, "/other")), ("one 1".into(), "other 1".into()));
    let demo = resources.join("demo");
    let write = |file: &str, text: &str| fs::write(demo.join(file), text).unwrap();

    // The server's part: it starts again, and the games get the client scripts again as well.
    write("server.lua", &counts("two"));
    let (text, out) = reloaded(&mut ext, &mut world);
    assert!(text.starts_with("demo: server.lua: started again ("), "{text}");
    assert_eq!(sent(&out), vec![("demo".to_string(), vec![]), ("demo".to_string(), vec!["hud.js".to_string()])]);
    assert_eq!((says(&mut ext, &mut world, "/say"), says(&mut ext, &mut world, "/other")), ("two 1".into(), "other 2".into()), "the other one was left alone");

    // A mistake changes nothing: what runs goes on, with what it knows.
    write("server.lua", "registerCommand(\"say\", function(source)\n  sendChat(source, \"three\"\nend)\n");
    let (text, out) = reloaded(&mut ext, &mut world);
    assert_eq!(text, "demo: server.lua:3: ')' expected (to close '(' at line 2) near 'end'; the one from before goes on");
    assert!(sent(&out).is_empty());
    assert_eq!(says(&mut ext, &mut world, "/say"), "two 2");
    write("hud.js", "onTick(() => { drawText('a', 0.5 });");
    let (text, out) = reloaded(&mut ext, &mut world);
    assert!(text.starts_with("demo: server.lua:3: "), "both have one now, and the first is told: {text}");
    assert!(sent(&out).is_empty());
    write("server.lua", &counts("two"));
    let (text, out) = reloaded(&mut ext, &mut world);
    assert!(text.starts_with("demo: hud.js: SyntaxError: ") && text.ends_with(" at line 1, col 34; the one from before goes on"), "{text}");
    assert!(sent(&out).is_empty());

    // Only the games' part is another one: the server's goes on.
    write("hud.js", "onTick(() => { drawText('a', 0.5, 0.5); });");
    let (text, out) = reloaded(&mut ext, &mut world);
    assert!(text.starts_with("demo: hud.js: the games have it, the server's part goes on ("), "{text}");
    assert_eq!(sent(&out), vec![("demo".to_string(), vec!["hud.js".to_string()])]);
    assert_eq!(says(&mut ext, &mut world, "/say"), "two 3");
    // Whoever joins later gets that one.
    let join = ext.on_join(&mut world, 2, "Beta");
    let body: Vec<u8> = join.iter().filter_map(|o| if let Out::To(2, ServerMessage::ResourceChunk { data, .. }) = o { Some(data.clone()) } else { None }).flatten().collect();
    assert!(String::from_utf8_lossy(&body).contains("0.5, 0.5"));

    // It can be read, but not run: the one from before runs again.
    write("server.lua", "local nothing = nil\nnothing.more = 1\n");
    let (text, _) = reloaded(&mut ext, &mut world);
    assert_eq!(text, "demo: server.lua:2: attempt to index a nil value (local 'nothing'); the one from before runs again");
    assert_eq!(says(&mut ext, &mut world, "/say"), "two 1");
    write("server.lua", &counts("four"));
    assert!(reloaded(&mut ext, &mut world).0.contains("started again"));
    assert_eq!(says(&mut ext, &mut world, "/say"), "four 1");

    // Saved again as it was, or a file that no list names: nothing.
    write("server.lua", &counts("four"));
    write("README.md", "How it works");
    assert!(quiet(&mut ext, &mut world));
    assert_eq!(says(&mut ext, &mut world, "/say"), "four 2");
}

#[test]
fn hot_reload_folders_come_and_go_and_a_stopped_one_stays_stopped() {
    let dir = temp_dir("hotfolders");
    let resources = dir.join("resources");
    fs::create_dir_all(&resources).unwrap();
    let mut world = FakeWorld::with(&[(1, "Alpha", true, 0.0), (2, "Beta", false, 3.0)]);
    let mut ext = Extensions::new(ExtConfig { resources_dir: Some(resources.clone()), hot_reload: true, ..Default::default() });
    ext.start_resources(&mut world);
    assert!(ext.resource_names().is_empty());
    let say = |word: &str| format!("registerCommand('say', function(source) sendChat(source, '{word}') end)");

    // A new folder. What its list names is not all there yet: the one who copies it is told, and with the last file it starts.
    write_resource(&resources, "fresh", &[("a.lua", &say("a"))], r#"{"server_scripts": ["a.lua", "b.lua"]}"#);
    let (text, _) = reloaded(&mut ext, &mut world);
    assert!(text.starts_with("fresh: b.lua: "), "{text}");
    fs::write(resources.join("fresh/b.lua"), say("b")).unwrap();
    assert_eq!(reloaded(&mut ext, &mut world).0, "fresh: is new here: started");
    assert_eq!((ext.resource_names(), says(&mut ext, &mut world, "/say")), (vec!["fresh".to_string()], "b".to_string()));

    // Another list, then one that cannot be read.
    fs::write(resources.join("fresh/resource.json"), r#"{"server_scripts": ["b.lua", "a.lua"]}"#).unwrap();
    assert!(reloaded(&mut ext, &mut world).0.starts_with("fresh: resource.json: started again"));
    assert_eq!(says(&mut ext, &mut world, "/say"), "a");
    fs::write(resources.join("fresh/resource.json"), r#"{"server_scripts": ["b.lua", "#).unwrap();
    let (text, _) = reloaded(&mut ext, &mut world);
    assert_eq!(text, "fresh: resource.json: EOF while parsing a value at line 1 column 29; the one from before goes on");
    fs::write(resources.join("fresh/resource.json"), r#"{"server_scripts": ["a.lua"], "description": "one"}"#).unwrap();
    assert!(reloaded(&mut ext, &mut world).0.starts_with("fresh: b.lua: started again"));

    // An admin stops it: a change does not start it, he does.
    let admin = |ext: &mut Extensions, world: &mut FakeWorld, line: &str| ext.on_message(world, 1, &ClientMessage::Event(ClientEvent::Chat { text: line.into() }));
    admin(&mut ext, &mut world, "/stop fresh");
    fs::write(resources.join("fresh/a.lua"), say("c")).unwrap();
    let end = Instant::now() + Duration::from_millis(1300);
    while Instant::now() < end {
        ext.tick(&mut world);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(ext.resource_names().is_empty());
    admin(&mut ext, &mut world, "/start fresh");
    assert_eq!(says(&mut ext, &mut world, "/say"), "c");
    fs::write(resources.join("fresh/a.lua"), say("d")).unwrap();
    assert!(reloaded(&mut ext, &mut world).0.contains("started again"));
    assert_eq!(says(&mut ext, &mut world, "/say"), "d");

    // The folder is taken out of the way.
    fs::rename(resources.join("fresh"), resources.join("_fresh")).unwrap();
    assert_eq!(reloaded(&mut ext, &mut world).0, "fresh: is no longer in the folder: stopped");
    assert!(ext.resource_names().is_empty());
}

#[test]
fn without_hot_reload_a_saved_script_waits_for_an_admin() {
    let dir = temp_dir("cold");
    let resources = dir.join("resources");
    write_resource(&resources, "demo", &[("a.lua", "registerCommand('say', function(s) sendChat(s, 'old') end)")], r#"{"server_scripts": ["a.lua"]}"#);
    let mut world = FakeWorld::with(&[(1, "Alpha", true, 0.0), (2, "Beta", false, 3.0)]);
    let mut ext = Extensions::new(ExtConfig { resources_dir: Some(resources.clone()), ..Default::default() });
    ext.start_resources(&mut world);
    fs::write(resources.join("demo/a.lua"), "registerCommand('say', function(s) sendChat(s, 'new') end)").unwrap();
    assert!(quiet(&mut ext, &mut world));
    assert_eq!(says(&mut ext, &mut world, "/say"), "old");
    ext.on_message(&mut world, 1, &ClientMessage::Event(ClientEvent::Chat { text: "/restart demo".into() }));
    assert_eq!(says(&mut ext, &mut world, "/say"), "new");
}
