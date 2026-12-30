use super::*;
use crate::extensions::{rights, WorldPlayer};

struct Town {
    players: Vec<(WorldPlayer, u64, u8)>,
}

impl Town {
    /// Players 1..=n, 1,000 m apart on a line; player 1 is at the origin.
    fn of(n: u64) -> Self {
        let players = (1..=n)
            .map(|id| {
                let player = WorldPlayer {
                    id,
                    name: format!("Player{id}"),
                    account: 0,
                    admin: false,
                    rights: 0,
                    position: Vec3::new((id - 1) as f32 * 1_000.0, 0.0, 10.0),
                    health: 100.0,
                    flags: 0,
                };
                (player, 0, 0)
            })
            .collect();
        Self { players }
    }
    /// All of them drive or run east at 20 m/s, but the first stands and
    /// faces west.
    fn spot_of(p: &WorldPlayer, vehicle: u64, seat: u8) -> Spot {
        Spot {
            id: p.id,
            position: p.position,
            velocity: Vec3::new(if p.id == 1 { 0.0 } else { 20.0 }, 0.0, 0.0),
            yaw: std::f32::consts::FRAC_PI_2,
            vehicle,
            seat,
            dead: p.health <= 0.0,
        }
    }
    fn at(&mut self, id: u64, x: f32, y: f32) {
        self.players[id as usize - 1].0.position = Vec3::new(x, y, 10.0);
    }
    fn sit(&mut self, id: u64, vehicle: u64, seat: u8) {
        self.players[id as usize - 1].1 = vehicle;
        self.players[id as usize - 1].2 = seat;
    }
}

impl World for Town {
    fn players(&self) -> Vec<WorldPlayer> {
        self.players.iter().map(|(p, ..)| p.clone()).collect()
    }
    fn player(&self, id: u64) -> Option<WorldPlayer> {
        self.players.get(id as usize - 1).map(|(p, ..)| p.clone())
    }
    fn spots(&self, each: &mut dyn FnMut(Spot)) {
        for (p, vehicle, seat) in &self.players {
            each(Self::spot_of(p, *vehicle, *seat));
        }
    }
    fn spot(&self, id: u64) -> Option<Spot> {
        self.players
            .get(id as usize - 1)
            .map(|(p, vehicle, seat)| Self::spot_of(p, *vehicle, *seat))
    }
    fn kick(&mut self, _: u64, _: &str) {}
    fn discard_vehicle(&mut self, _: u64, _: u64) -> Result<(), &'static str> {
        Ok(())
    }
    fn vehicle_damage(&mut self, _: u64, _: u64, _: u32, _: f32) -> Result<(), &'static str> {
        Ok(())
    }
}

struct Run {
    kit: MapKit,
    town: Town,
    now: Instant,
}

impl Run {
    fn new(players: u64) -> Self {
        let mut run = Self {
            kit: MapKit::new(MapConfig::default()),
            town: Town::of(players),
            now: Instant::now(),
        };
        for id in 1..=players {
            run.say(id, json!(["hello", 1]));
        }
        run
    }
    /// What a game says, and what everybody gets for it.
    fn say(&mut self, player: u64, message: Value) -> Vec<(u64, Value)> {
        let mut out = Vec::new();
        self.kit.request(&mut self.town, player, &message.to_string(), &mut out);
        read(out)
    }
    /// So many seconds go by.
    fn later(&mut self, seconds: u64) -> Vec<(u64, Value)> {
        let mut out = Vec::new();
        for _ in 0..seconds {
            self.now += Duration::from_secs(1);
            self.kit.tick_at(self.now, &mut self.town, &mut out);
        }
        read(out)
    }
    fn add(&mut self, player: u64, at: (f32, f32), who: &str) -> u32 {
        let got = self.say(player, json!(["add", 7, "heart", "red", at.0, at.1, 3.5, who, "Meet here"]));
        let ok = &got[0].1["ok"];
        assert_eq!(ok[0], 7, "{got:?}");
        ok[1].as_u64().unwrap() as u32
    }
}

fn read(out: Vec<Out>) -> Vec<(u64, Value)> {
    out.into_iter()
        .map(|o| match o {
            Out::To(player, ServerMessage::ScriptEvent { name, payload }) => {
                assert_eq!(name, MAP_EVENT);
                assert!(payload.len() <= MAX_SCRIPT_PAYLOAD, "{} bytes: {payload}", payload.len());
                (player, serde_json::from_str(&payload).expect("JSON"))
            }
            _ => panic!("only events to single players"),
        })
        .collect()
}

/// The ids in the `add` rows (or `del`) a player got.
fn ids(got: &[(u64, Value)], player: u64, what: &str) -> Vec<u32> {
    let mut ids: Vec<u32> = got
        .iter()
        .filter(|(to, _)| *to == player)
        .filter_map(|(_, m)| m[what].as_array())
        .flatten()
        .map(|row| row.get(0).unwrap_or(row).as_u64().unwrap() as u32)
        .collect();
    ids.sort_unstable();
    ids
}

fn why(got: &[(u64, Value)]) -> String {
    got[0].1["no"][1].as_str().unwrap_or("").to_string()
}

#[test]
fn a_marker_goes_to_everybody_with_the_kit() {
    let mut run = Run::new(3);
    run.kit.left(3);
    let rules = run.say(1, json!(["hello", 1]));
    assert_eq!(rules[0].1["rules"]["who"], json!(["all", "near", "car"]));
    let id = run.add(1, (120.5, -44.25), "all");
    let got = run.later(1);
    assert_eq!(ids(&got, 1, "add"), [id]);
    assert_eq!(ids(&got, 2, "add"), [id]);
    assert!(ids(&got, 3, "add").is_empty(), "an older game hears nothing");
    let row = got.iter().find(|(to, m)| *to == 2 && m.get("add").is_some()).unwrap().1["add"][0].clone();
    assert_eq!(row, json!([id, 1, "heart", "red", 120.5, -44.3, 3.5, "all", "Meet here", "Player1"]));
    assert!(ids(&run.later(5), 2, "add").is_empty(), "once is enough");
    assert_eq!(
        run.kit.take_news(),
        [MapNews::Placed(
            1,
            json!({"id": id, "player": 1, "kind": "heart", "colour": "red", "label": "Meet here", "x": 120.5, "y": -44.25, "z": 3.5})
        )]
    );
    // Only its owner takes it away, or an admin.
    run.say(2, json!(["del", id]));
    assert!(run.later(1).iter().all(|(_, m)| m.get("del").is_none()));
    run.say(1, json!(["del", id]));
    assert_eq!(ids(&run.later(1), 2, "del"), [id]);
    let id = run.add(1, (0.0, 0.0), "all");
    run.later(1);
    run.town.players[1].0.rights = rights::TOOLS;
    run.say(2, json!(["del", id]));
    assert_eq!(ids(&run.later(1), 1, "del"), [id]);
}

#[test]
fn a_leaving_player_takes_their_markers_along() {
    let mut run = Run::new(2);
    let (a, b) = (run.add(1, (1.0, 1.0), "all"), run.add(1, (2.0, 2.0), "near"));
    assert_eq!(ids(&run.later(1), 2, "add"), [a]);
    run.kit.left(1);
    assert_eq!(ids(&run.later(1), 2, "del"), [a]);
    assert_eq!(run.kit.stats().markers, 0);
    assert!(run.kit.index.owner.is_empty() && run.kit.index.all.map.is_empty() && run.kit.index.near.map.is_empty());
    assert_eq!((run.kit.index.all.count, run.kit.index.near.count), (0, 0));
    assert_ne!(a, b);
}

#[test]
fn what_does_not_fit_is_refused() {
    let mut run = Run::new(2);
    let mut add = |kind: &str, colour: &str, x: Value, who: &str| {
        why(&run.say(1, json!(["add", 1, kind, colour, x, 0.0, 0.0, who, ""])))
    };
    assert_eq!(add("throne", "red", json!(1), "all"), "unknown kind or colour");
    assert_eq!(add("star", "#ff0000", json!(1), "all"), "unknown kind or colour");
    assert_eq!(add("star", "red", json!(1e9), "all"), "not on the map");
    assert_eq!(add("star", "red", json!("here"), "all"), "not on the map");
    assert_eq!(add("star", "red", json!(1), "car"), "not in a vehicle");
    assert_eq!(add("star", "red", json!(1), "world"), "not allowed on this server");
    for _ in 0..10 {
        run.add(1, (0.0, 0.0), "all");
    }
    let got = run.say(1, json!(["add", 1, "star", "red", 0, 0, 0, "all", ""]));
    assert_eq!(why(&got), "too many markers");
    // All of them come in messages that fit; the names and labels are long.
    run.town.players[1].0.name = "\u{1F600}".repeat(16);
    for i in 0..10 {
        let label = "~r~<b>Wo wir uns heute alle treffen, um neun";
        let got = run.say(2, json!(["add", i, "triangle", "orange", -7999.94, 7999.94, 1234.5, "all", label]));
        assert!(got[0].1.get("ok").is_some(), "{got:?}");
    }
    let got = run.later(1);
    assert_eq!(ids(&got, 1, "add").len(), 20);
    let rows: Vec<&Value> = got.iter().filter(|(to, _)| *to == 1).filter_map(|(_, m)| m["add"].as_array()).flatten().collect();
    assert_eq!(rows[19][8], "Wo wir uns heute alle tr");
    for (text, clean) in [
        ("~r~Red ~INPUT_AIM~", "Red"),
        ("a ~ b ~ c < d", "a  c  d"),
        ("<font color='#fff'>x</font>", "x"),
        ("5 > 4 \u{1F600}~", "5  4 \u{1F600}"),
        ("~", ""),
    ] {
        assert_eq!(clean_label(text), clean);
    }
    // Junk says nothing and breaks nothing.
    for junk in [json!([]), json!({}), json!([1]), json!(["del"]), json!(["del", "x"]), json!(["way", 1]), json!(["way", 1, "b", 2])] {
        assert!(run.say(1, junk.clone()).is_empty(), "{junk}");
    }
    // A game that asks all the time is not heard.
    let answers = (0..60).filter(|_| !run.say(2, json!(["way?"])).is_empty()).count();
    assert!((1..=22).contains(&answers), "{answers}");
}

#[test]
fn the_server_decides_who_may_see_markers() {
    let mut run = Run::new(2);
    run.kit.config.markers = Reach::Car;
    run.town.sit(1, 70, 0);
    let rules = run.say(1, json!(["hello", 1]));
    assert_eq!(rules[0].1["rules"]["who"], json!(["car"]));
    let got = run.say(1, json!(["add", 1, "star", "red", 0, 0, 0, "all", ""]));
    assert_eq!(why(&got), "not allowed on this server");
    run.add(1, (0.0, 0.0), "car");
    run.town.players[0].0.rights = rights::IN_GAME;
    let rules = run.say(1, json!(["hello", 1]));
    assert_eq!(rules[0].1["rules"]["who"], json!(["all", "near", "car"]), "an admin may");
    run.add(1, (0.0, 0.0), "all");
    for (text, reach) in [("all", Reach::All), ("NEAR", Reach::Near), ("vehicle", Reach::Car), ("off", Reach::Off)] {
        assert_eq!(Reach::parse(text), Some(reach));
    }
    assert_eq!(Reach::parse("some"), None);
}

#[test]
fn markers_for_the_vehicle_and_for_people_near() {
    let mut run = Run::new(4);
    run.town.sit(1, 70, 0);
    run.town.sit(2, 70, 1);
    run.town.at(2, 0.0, 0.0);
    let car = run.add(1, (5_000.0, 0.0), "car");
    let got = run.later(1);
    assert_eq!((ids(&got, 1, "add"), ids(&got, 2, "add")), (vec![car], vec![car]));
    assert!(ids(&got, 3, "add").is_empty() && ids(&got, 4, "add").is_empty());
    // Player 2 gets out, player 3 gets in.
    run.town.sit(2, 0, 0);
    run.town.sit(3, 70, 1);
    let got = run.later(2);
    assert_eq!((ids(&got, 2, "del"), ids(&got, 3, "add")), (vec![car], vec![car]));
    // For people near: those near the marker, and those near its owner.
    let near = run.add(4, (900.0, 0.0), "near");
    run.town.at(1, 600.0, 0.0);
    run.town.at(3, 3_200.0, 100.0);
    run.town.at(2, 0.0, 0.0);
    let got = run.later(4);
    assert_eq!((ids(&got, 1, "add"), ids(&got, 3, "add")), (vec![near], vec![near]));
    assert!(ids(&got, 2, "add").is_empty(), "900 m from it, 3 km from its owner");
    run.town.at(1, 0.0, 0.0);
    assert_eq!(ids(&run.later(4), 1, "del"), [near]);
}

#[test]
fn everybody_in_the_vehicle_has_the_same_destination() {
    let mut run = Run::new(4);
    let way = |got: &[(u64, Value)]| -> Vec<(u64, Value)> {
        got.iter().filter(|(_, m)| m.get("way").is_some()).map(|(to, m)| (*to, m["way"].clone())).collect()
    };
    // Outside of a vehicle it is one's own.
    assert!(run.say(1, json!(["way", 10, 20, 3])).is_empty());
    for (id, seat) in [(1, 0), (2, 1), (3, 2)] {
        run.town.sit(id, 70, seat);
        assert_eq!(way(&run.say(id, json!(["way?"]))), [(id, json!([70]))]);
    }
    // A passenger sets it: the others and they themselves hear it, in one order.
    let set = json!([70, 100.0, -50.0, 3.0, 2, "Player2"]);
    let got = way(&run.say(2, json!(["way", 100, -50, 3])));
    assert_eq!(got, [(1, set.clone()), (2, set.clone()), (3, set.clone())]);
    // Player 4 gets in afterwards and asks.
    run.town.sit(4, 70, 3);
    assert_eq!(way(&run.say(4, json!(["way?"]))), [(4, set)]);
    // Player 3 gets out and is not bothered any more; player 4 removes it.
    run.town.sit(3, 0, 0);
    let gone = json!([70, 4, "Player4"]);
    assert_eq!(way(&run.say(4, json!(["way"]))), [(1, gone.clone()), (2, gone.clone()), (4, gone)]);
    assert_eq!(way(&run.say(4, json!(["way"]))), [(4, json!([70, 4, "Player4"]))], "there is none left to remove");
    assert_eq!(
        run.kit.take_news(),
        [
            MapNews::Destination(2, 70, Some(Vec3::new(100.0, -50.0, 3.0))),
            MapNews::Destination(4, 70, None)
        ]
    );
    // Somebody whose game did not ask yet (they just sat down) gets it too.
    run.town.sit(3, 70, 2);
    run.later(1);
    assert_eq!(way(&run.say(1, json!(["way", 1, 2, 3]))).len(), 4);
    // Another vehicle has another one, and an empty one forgets.
    run.town.sit(3, 71, 0);
    assert_eq!(way(&run.say(3, json!(["way?"]))), [(3, json!([71]))]);
    for id in [1, 2, 4] {
        run.town.sit(id, 0, 0);
    }
    run.later(200);
    run.town.sit(1, 70, 0);
    assert_eq!(way(&run.say(1, json!(["way?"])))[0].1[1], 1.0, "kept for a while");
    run.later(10);
    run.town.sit(1, 0, 0);
    run.later(320);
    run.town.sit(1, 70, 0);
    assert_eq!(way(&run.say(1, json!(["way?"]))), [(1, json!([70]))], "forgotten");
}

#[test]
fn a_full_map_shows_the_nearest() {
    let mut run = Run::new(400);
    for id in 2..=400u64 {
        let (x, y) = ((id % 20) as f32 * 700.0 - 7_000.0, (id / 20) as f32 * 700.0 - 7_000.0);
        run.town.at(id, x, y);
        run.add(id, (x, y), "all");
        run.add(id, (x + 30.0, y), "all");
    }
    let far = run.add(1, (12_000.0, 12_000.0), "all");
    let got = run.later(1);
    let has = ids(&got, 1, "add");
    assert_eq!(has.len(), SHOWN);
    assert!(has.contains(&far), "one's own always");
    let away = |id: u32| flat(run.kit.markers[&id].at, Vec3::default());
    let worst = has.iter().filter(|id| **id != far).map(|id| away(*id)).fold(0.0, f32::max);
    let closer = run.kit.markers.keys().filter(|id| away(**id) < worst && !has.contains(id)).count();
    assert_eq!(closer, 0, "none that is nearer was left out");
    // On the other side of the map it is others.
    run.town.at(1, 6_000.0, 6_000.0);
    let got = run.later(4);
    assert!(ids(&got, 1, "del").len() > 50 && ids(&got, 1, "del").len() == ids(&got, 1, "add").len());
    // The people in one's vehicle come before what is near.
    run.town.sit(1, 9, 0);
    run.town.sit(2, 9, 1);
    let theirs = run.kit.index.owner[&2].clone();
    let got = run.later(4);
    assert!(theirs.iter().all(|id| run.kit.games[&1].has.contains(id)), "{got:?}");
}

#[test]
fn where_the_others_are() {
    let mut run = Run::new(3);
    run.town.at(1, 0.0, 0.0);
    run.town.at(2, 100.0, 0.0);
    run.town.at(3, -4_000.4, 2_000.6);
    let got = run.later(3);
    let text = got.iter().find(|(to, m)| *to == 1 && m.get("far").is_some()).unwrap().1["far"].as_str().unwrap().to_string();
    // Player 2 is in sight, so the snapshots have them. Player 3 goes east,
    // three quarters of a turn, at 20 m/s.
    let part = |v: i16| v.to_le_bytes();
    let bytes = [&[3u8, 0, 0, 0, 0][..], &part(-4_000), &part(2_001), &[192, 40, 0]].concat();
    assert_eq!(text, "AwAAAABg8NEHwCgA");
    assert_eq!(bytes, [3, 0, 0, 0, 0, 0x60, 0xF0, 0xD1, 0x07, 192, 40, 0]);
    // Nobody else any more: said once.
    run.town.at(3, 10.0, 0.0);
    let got = run.later(8);
    let empty: Vec<_> = got.iter().filter(|(to, m)| *to == 1 && m.get("far").is_some()).collect();
    assert_eq!(empty.len(), 1, "{got:?}");
    assert_eq!(empty[0].1["far"], "");
    // Not on a server that does not want it.
    run.town.at(3, 5_000.0, 0.0);
    run.kit.config.players = false;
    assert!(run.later(8).iter().all(|(_, m)| m.get("far").is_none()));
}

/// The players in all parts of what one game got under `key`: id, x, y, turn,
/// speed, flags.
fn unpack(got: &[(u64, Value)], player: u64, key: &str) -> Vec<(u64, i16, i16, u8, u8, u8)> {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut bytes = Vec::new();
    for text in got.iter().filter(|(to, _)| *to == player).filter_map(|(_, m)| m[key].as_str()) {
        for four in text.as_bytes().chunks(4) {
            let word = four.iter().fold(0u32, |word, c| word << 6 | DIGITS.iter().position(|d| d == c).unwrap() as u32);
            bytes.extend_from_slice(&word.to_be_bytes()[1..]);
        }
    }
    assert_eq!(bytes.len() % 12, 0);
    bytes
        .chunks(12)
        .map(|b| {
            let id = u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], 0, 0, 0]);
            (id, i16::from_le_bytes([b[5], b[6]]), i16::from_le_bytes([b[7], b[8]]), b[9], b[10], b[11])
        })
        .collect()
}

#[test]
fn everybody_on_a_small_server_and_one_per_vehicle() {
    let mut run = Run::new(120);
    for id in 1..=120 {
        run.town.at(id, (id % 12) as f32 * 1_000.0, (id / 12) as f32 * 1_000.0);
    }
    run.town.players[1].0.health = 0.0;
    // Players 10, 11 and 12 share a car; so do 20 and the one who looks.
    for (id, vehicle, seat) in [(10, 5, 1), (11, 5, 0), (12, 5, 2), (20, 6, 0), (1, 6, 1)] {
        run.town.sit(id, vehicle, seat);
    }
    let got = run.later(1);
    let parts: Vec<_> = got.iter().filter(|(to, m)| *to == 1 && m.get("far").is_some()).map(|(_, m)| m["part"].clone()).collect();
    assert_eq!(parts, [json!([1, 3]), json!([2, 3]), json!([3, 3])]);
    let far = unpack(&got, 1, "far");
    let ids: Vec<u64> = far.iter().map(|p| p.0).collect();
    // Of 119 others the two passengers and the driver of one's own car are left out.
    assert_eq!(ids.len(), 116);
    assert!(!ids.contains(&10) && !ids.contains(&12) && !ids.contains(&20));
    let of = |id: u64| *far.iter().find(|p| p.0 == id).unwrap();
    assert_eq!(of(11).5, 1 | 2 << 4, "in a vehicle, two ride along");
    assert_eq!(of(2).5, 2, "dead");
    assert_eq!((of(3).1, of(3).3, of(3).4), (3_000, 192, 40));
}

#[test]
fn an_open_map_shows_who_is_where_it_looks() {
    let mut run = Run::new(2_000);
    for id in 2..=2_000 {
        run.town.at(id, if id % 2 == 0 { -9_000.0 } else { 9_000.0 }, id as f32);
    }
    let got = run.later(1);
    assert_eq!(unpack(&got, 1, "far").len(), FAR);
    run.say(1, json!(["look", 9_000, 500]));
    let far = unpack(&run.later(1), 1, "far");
    assert_eq!(far.len(), LOOKED);
    assert!(far.iter().all(|p| p.1 == 9_000));
    // Every second, until the map is closed.
    assert_eq!(unpack(&run.later(1), 1, "far").len(), LOOKED);
    run.say(1, json!(["look", -9_000, 500]));
    assert!(unpack(&run.later(1), 1, "far").iter().all(|p| p.1 == -9_000));
    run.later(4);
    assert!(unpack(&run.later(10), 1, "far").len() <= 2 * FAR);
    // Nonsense changes nothing.
    run.say(1, json!(["look", "here"]));
    run.say(1, json!(["look", 1e9, 0]));
    assert!(run.kit.games[&1].looks_at.is_none_or(|(_, until)| until <= run.now));
}

#[test]
fn a_player_keeps_an_eye_on_others() {
    let mut run = Run::new(6);
    run.say(1, json!(["track", 3, 5, 1, 777]));
    let got = run.later(1);
    // In sight or not, and never oneself.
    assert_eq!(unpack(&got, 1, "seen").iter().map(|p| (p.0, p.1)).collect::<Vec<_>>(), [(3, 2_000), (5, 4_000)]);
    assert!(got.iter().any(|(to, m)| *to == 1 && m["gone"] == json!([777])));
    assert!(got.iter().all(|(to, m)| *to == 1 || m.get("seen").is_none()));
    run.town.at(3, 50.0, 60.0);
    let got = run.later(1);
    assert_eq!(unpack(&got, 1, "seen")[0].1, 50);
    assert!(got.iter().all(|(_, m)| m.get("gone").is_none()), "said once");
    run.say(1, json!(["track"]));
    assert!(run.later(3).iter().all(|(_, m)| m.get("seen").is_none()));
}

#[test]
fn names_and_a_search_for_them() {
    let mut run = Run::new(30);
    assert_eq!(run.say(1, json!(["who", 2, 999, 7])), [(1, json!({"names": [[2, "Player2"], [7, "Player7"]]}))]);
    assert!(run.say(1, json!(["who", 999])).is_empty());
    let got = run.say(1, json!(["find", "PLAYER2"]));
    // Two, and 20 to 29: the shortest first, eight of them.
    assert_eq!((got[0].1["of"].clone(), got[0].1["found"][0].clone()), (json!(11), json!([2, "Player2", 1_000, 0])));
    assert_eq!(got[0].1["found"].as_array().unwrap().len(), 8);
    assert_eq!(run.say(1, json!(["find", "nobody"])), [(1, json!({"found": [], "of": 0}))]);
    assert!(run.say(1, json!(["find", "  "])).is_empty());
    // Not on a server that does not want it.
    run.kit.config.players = false;
    for ask in [json!(["find", "Player2"]), json!(["who", 2]), json!(["track", 2]), json!(["look", 1, 2])] {
        assert!(run.say(1, ask).is_empty());
    }
    assert!(run.kit.games[&1].tracks.is_empty());
}

#[test]
fn scripts_mark_things_too() {
    let mut run = Run::new(3);
    let shop = |seconds: f64| {
        check_marker(&json!({"x": 10, "y": 20, "icon": "cash", "color": "#22cc88", "label": "Shop", "seconds": seconds}), true)
    };
    let mut out = Vec::new();
    let id = next_id();
    run.kit.script(MapCall::Add { id, resource: "shops".into(), def: shop(0.0).unwrap() }, &mut out);
    let only = next_id();
    let def = check_marker(&json!({"x": 1, "y": 2, "player": 2}), true).unwrap();
    assert_eq!((def["kind"].clone(), def["colour"].clone()), (json!("star"), json!("pink")));
    run.kit.script(MapCall::Add { id: only, resource: "shops".into(), def }, &mut out);
    let got = run.later(1);
    assert_eq!((ids(&got, 1, "add"), ids(&got, 2, "add")), (vec![id], vec![id, only]));
    // No player removes it, another resource does not either.
    run.say(1, json!(["del", id]));
    run.say(1, json!(["clear"]));
    run.kit.script(MapCall::Remove { resource: "other".into(), id: Some(id) }, &mut out);
    assert!(ids(&run.later(1), 1, "del").is_empty());
    // It moves: who has it gets the new line at once.
    let def = check_marker(&json!({"x": 50, "label": "Open"}), false).unwrap();
    run.kit.script(MapCall::Change { id, resource: "shops".into(), def }, &mut out);
    let got = read(std::mem::take(&mut out));
    assert_eq!(got.len(), 3);
    assert_eq!(got[0].1["add"][0], json!([id, 0, "cash", "#22cc88", 50.0, 20.0, 0.0, "all", "Open", "shops"]));
    // A destination goes to the player's game, which shares it like its own.
    run.kit.script(MapCall::Destination { player: 3, at: Some(Vec3::new(1.0, 2.0, 3.0)), by: "taxi".into() }, &mut out);
    assert_eq!(read(std::mem::take(&mut out)), [(3, json!({"go": [1.0, 2.0, 3.0, "taxi"]}))]);
    run.kit.script(MapCall::Remove { resource: "shops".into(), id: None }, &mut out);
    let got = run.later(1);
    assert_eq!((ids(&got, 1, "del"), ids(&got, 2, "del")), (vec![id], vec![id, only]));
    // What a script gets wrong is told in words.
    for (def, says) in [
        (json!({"x": 1}), "map: a marker needs y"),
        (json!({"x": "a", "y": 1}), "map: x is \"a\", not a place on the map"),
        (json!(5), "map: a marker is a table with x and y"),
    ] {
        assert_eq!(check_marker(&def, true).unwrap_err(), says);
    }
    assert!(check_marker(&json!({"x": 1, "y": 1, "kind": "throne"}), true).unwrap_err().starts_with("map: no kind \"throne\"; there are star, heart"));
    assert!(check_marker(&json!({"x": 1, "y": 1, "colour": "#12"}), true).is_err());
}

#[test]
fn markers_run_out() {
    let mut run = Run::new(1);
    run.kit.config.lifetime = Duration::from_secs(30);
    let id = run.add(1, (1.0, 1.0), "all");
    run.later(20);
    assert_eq!(run.kit.stats().markers, 1);
    assert_eq!(ids(&run.later(20), 1, "del"), [id]);
}

/// cargo test --release -- --ignored --nocapture sixty_thousand
#[test]
#[ignore = "takes a few seconds"]
fn sixty_thousand_players() {
    let mut run = Run::new(60_000);
    let mut seed = 7u32;
    let mut random = |span: f32| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 8) as f32 / 16_777_216.0 * span - span / 2.0
    };
    for id in 1..=60_000u64 {
        // Half of them in two crowds, in cars of three.
        let (x, y) = match id % 4 {
            0 => (random(600.0) - 3_000.0, random(600.0)),
            1 => (random(600.0) + 2_000.0, random(600.0)),
            _ => (random(14_000.0), random(14_000.0)),
        };
        run.town.at(id, x, y);
        run.town.sit(id, id / 3 + 1, (id % 3) as u8);
    }
    for id in 1..=60_000u64 {
        run.add(id, (random(14_000.0), random(14_000.0)), if id % 5 == 0 { "near" } else { "all" });
    }
    let mut longest = Duration::ZERO;
    let (mut sent, mut bytes, mut spent) = (0usize, 0usize, Duration::ZERO);
    let began = Instant::now();
    let mut ticks = 0;
    // 33 ms apart, as with resources running.
    while ticks < 600 {
        ticks += 1;
        run.now += Duration::from_millis(33);
        let mut out = Vec::new();
        let start = Instant::now();
        run.kit.tick_at(run.now, &mut run.town, &mut out);
        let took = start.elapsed();
        longest = longest.max(took);
        spent += took;
        sent += out.len();
        bytes += out.iter().map(|o| match o {
            Out::To(_, ServerMessage::ScriptEvent { payload, .. }) => payload.len(),
            _ => 0,
        }).sum::<usize>();
    }
    let looked = run.kit.games.values().filter(|g| g.looked.is_some()).count();
    println!(
        "60,000 players, 60,000 markers, 20 s of ticks: {spent:?} in total, the longest {longest:?}; {sent} messages, {} KB; {looked} players looked at ({:?})",
        bytes / 1024,
        began.elapsed()
    );
    assert!(longest < Duration::from_millis(150));
}
