use super::*;
use crate::protocol::FLAG_ON_FOOT;

#[derive(Default)]
struct FakeWorld {
    players: Vec<WorldPlayer>,
    kicked: Vec<(u64, String)>,
    discarded: Vec<(u64, u64)>,
    damaged: Vec<(u64, u64, u32, f32)>,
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
}

impl FakeWorld {
    fn with(players: &[(u64, &str, bool, f32)]) -> Self {
        Self {
            players: players
                .iter()
                .map(|(id, name, admin, x)| WorldPlayer {
                    id: *id,
                    name: name.to_string(),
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
