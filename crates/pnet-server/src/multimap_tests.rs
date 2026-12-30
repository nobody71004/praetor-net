use std::io::{Cursor, Write};
use std::net::TcpStream;

use super::super::{Out, World, WorldPlayer};
use super::folder::read_folder;
use super::*;

struct Two {
    admin: u64,
}
impl World for Two {
    fn players(&self) -> Vec<WorldPlayer> {
        (1..=2).filter_map(|id| self.player(id)).collect()
    }
    fn player(&self, id: u64) -> Option<WorldPlayer> {
        Some(WorldPlayer { id, name: format!("p{id}"), account: 0, admin: id == self.admin, rights: if id == self.admin { super::super::rights::WORLD } else { 0 }, position: Vec3::default(), health: 200.0, flags: 0 })
    }
    fn kick(&mut self, _: u64, _: &str) {}
}

/// A map of one square, so many metres wide, whose ground is that high.
fn package(name: &str, wide: f32, ground: f32, info: lmap::Info) -> Vec<u8> {
    long_package(name, wide, ground, info, 0)
}
/// The same with so many bytes of something else in it.
fn long_package(name: &str, wide: f32, ground: f32, info: lmap::Info, more: u32) -> Vec<u8> {
    let mut w = lmap::Writer::new(Cursor::new(Vec::new()), lmap::Info { name: name.into(), ..info }).unwrap();
    if more > 0 {
        let mut dice = 0x2545_f491u32;  // nothing that packs well
        let noise: Vec<u8> = std::iter::repeat_with(|| {
            dice ^= dice << 13;
            dice ^= dice >> 17;
            dice ^= dice << 5;
            dice as u8
        })
        .take(more as usize)
        .collect();
        w.blob(&noise, 0).unwrap();
    }
    let h = wide / 2.0;
    let shape = lmap::Shape { corners: vec![[-h, -h, ground], [h, -h, ground], [h, h, ground], [-h, h, ground]], triangles: vec![[0, 1, 2], [0, 2, 3]], grounds: vec![0, 0] };
    let solid = w.blob(&shape.put(), 0).unwrap();
    w.cells.push(lmap::Cell { low: [-h, -h, ground], high: [h, h, ground], far: lmap::NONE, solid, triangles: 2, ..Default::default() });
    for (x, heading) in [(1.0, 90.0), (2.0, 0.0)] {
        w.spots.push(lmap::Spot { at: [x, 0.0, ground], heading, ..Default::default() });
    }
    for (kind, called) in [(lmap::spot::VEHICLE, "start_0"), (lmap::spot::PLACE, "garage"), (lmap::spot::PLACE, ""), (lmap::spot::PICKUP, "medkit")] {
        let called = w.name(called);
        w.spots.push(lmap::Spot { at: [3.0, 0.0, ground], heading: 10.0, kind, name: called, ..Default::default() });
    }
    // Harbours have a picture of themselves, and arenas say that they have one and do not.
    if name == "harbour" {
        let jpeg = [&[0xffu8, 0xd8, 0xff][..], b"a harbour"].concat();
        w.info.picture = Some(w.packed_blob([7; 32], jpeg.len(), 0, 0, &jpeg).unwrap());
    } else if name == "arena" {
        w.info.picture = Some(99);
    }
    w.finish().unwrap().into_inner()
}
fn folder(name: &str, files: &[(&str, Vec<u8>)]) -> PathBuf {
    // Tests run beside each other: each has one of its own.
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let folder = std::env::temp_dir().join(format!("leonida-maps-{name}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    std::fs::remove_dir_all(&folder).ok();
    std::fs::create_dir_all(&folder).unwrap();
    for (file, bytes) in files {
        std::fs::write(folder.join(file), bytes).unwrap();
    }
    folder
}
fn three() -> PathBuf {
    let sea = lmap::Info { title: "Harbour".into(), author: "Somebody".into(), water: Some(6.0), hour: Some(17.5), ..Default::default() };
    folder(
        "three",
        &[
            ("b.lmap", package("harbour", 4000.0, 8.0, sea)),
            ("a.LMAP", package("arena", 200.0, -30.0, lmap::Info::default())),
            ("c.lmap", package("cloud", 100.0, 0.0, lmap::Info { in_the_sky: true, ..Default::default() })),
            ("d.lmap", package("arena", 100.0, 0.0, lmap::Info::default())),
            ("broken.lmap", b"LMAP but not really".to_vec()),
            ("notes.txt", b"nothing".to_vec()),
        ],
    )
}
fn told(out: &[Out]) -> Vec<Value> {
    out.iter()
        .filter_map(|o| match o {
            Out::To(_, ServerMessage::ScriptEvent { name, payload }) if name == MAPS_EVENT => Some(serde_json::from_str(payload).unwrap()),
            _ => None,
        })
        .collect()
}

#[test]
fn every_map_has_a_place_of_its_own() {
    let folder = three();
    let maps = Maps::new(MultimapConfig { folder: Some(folder.clone()), ..Default::default() });
    let names: Vec<_> = maps.places().iter().map(|p| (p.id, p.name.as_str())).collect();
    assert_eq!(names, [(1, "arena"), (2, "harbour"), (3, "cloud")], "in the order of the files; a second arena and what is broken are left out");
    // Nobody in one can see another, and all are far from the game's own land.
    for (i, a) in maps.places().iter().enumerate() {
        assert!(a.in_world([a.low[0], 0.0, 0.0]).x > 10_000.0);
        for b in &maps.places()[i + 1..] {
            let apart = |k: usize| {
                let of = |p: &Place| ([p.at.x, p.at.y][k] + p.low[k], [p.at.x, p.at.y][k] + p.high[k]);
                (of(b).0 - of(a).1).max(of(a).0 - of(b).1)
            };
            assert!(apart(0).max(apart(1)) >= BETWEEN - 2.0, "{} and {}", a.name, b.name);
        }
    }
    // The ground of one without a sea is above the water; the sea of the other is the world's; the third is up in the sky.
    assert_eq!(maps.places()[0].begin(0).0.z, 4.0);
    assert!(maps.places().iter().all(|p| !p.city));
    assert_eq!(maps.places()[1].at.z, -6.0);
    assert_eq!(maps.places()[2].at.z, 600.0);
    let middle = maps.places()[1].in_world([1500.0, -1900.0, 8.0]);
    assert_eq!(maps.at(middle).map(|p| p.id), Some(2));
    assert!(maps.at(Vec3::new(0.0, 0.0, 30.0)).is_none());
    assert_eq!(maps.find("HARBOUR").map(|p| p.id), Some(2));
    assert_eq!(maps.find("cl").map(|p| p.id), Some(3));
    assert_eq!(maps.find("2").map(|p| p.id), Some(2));
    assert!(maps.find("").is_none() && maps.find("x").is_none());
    std::fs::remove_dir_all(folder).ok();
}

#[test]
fn wishes_are_heard() {
    let folder = three();
    std::fs::write(folder.join("maps.json"), r#"{"maps": {"arena": {"title": "The arena", "at": [500, 600, 70], "turn": 90, "hour": 3, "travel": "admins"}}}"#).unwrap();
    let mut maps = Maps::new(MultimapConfig { folder: Some(folder.clone()), ..Default::default() });
    let arena = maps.places()[0].clone();
    assert_eq!((arena.title.as_str(), arena.at, arena.hour), ("The arena", Vec3::new(500.0, 600.0, 70.0), Some(3.0)));
    // Turned to the left by a quarter: its east is the world's north.
    let (at, heading) = arena.begin(0);
    assert!((at.x - 500.0).abs() < 1e-3 && (at.y - 601.0).abs() < 1e-3 && (at.z - 40.0).abs() < 1e-3 && (heading - 180.0).abs() < 1e-3, "{at:?} {heading}");
    assert!(arena.has(Vec3::new(500.0, 699.0, 41.0), 2.0) && !arena.has(Vec3::new(500.0, 720.0, 41.0), 2.0));
    let mut out = Vec::new();
    let world = Two { admin: 2 };
    maps.request(&world, 1, r#"["hello",1]"#, &mut out);
    out.clear();
    maps.request(&world, 1, r#"["go",1]"#, &mut out);
    assert!(told(&out)[0].get("not").is_some(), "only admins go there by themselves");
    std::fs::write(folder.join("maps.json"), "{ not json").unwrap();
    assert_eq!(Maps::new(MultimapConfig { folder: Some(folder.clone()), ..Default::default() }).places().len(), 3, "a broken file does not take the maps away");
    std::fs::remove_dir_all(folder).ok();
}

#[test]
fn a_map_can_stand_in_the_city() {
    let folder = three();
    let config = || MultimapConfig { folder: Some(folder.clone()), ..Default::default() };
    let world = Two { admin: 2 };
    let mut maps = Maps::new(config());
    let mut out = Vec::new();
    let own = (maps.places()[0].at, maps.places()[0].turn);
    for player in [1, 2] {
        maps.request(&world, player, r#"["hello",1]"#, &mut out);
    }
    maps.tick(&mut out);
    out.clear();
    // Not everybody may do that, and it has to fit.
    let refused = |maps: &mut Maps, player: u64, ask: &str| {
        let mut out = Vec::new();
        assert!(maps.request(&world, player, ask, &mut out));
        let answers = told(&out);
        answers.len() == 1 && answers[0].get("not").is_some()
    };
    assert!(refused(&mut maps, 1, r#"["put",1,100,200,30,45]"#));
    assert!(refused(&mut maps, 2, r#"["put",1,10950,200,30,45]"#), "it would stand half in the sea, where nothing is");
    assert!(refused(&mut maps, 2, r#"["put",1,100,200,90000,45]"#));
    for bad in [r#"["put",9,1,2,3,4]"#, r#"["put",1,1,2]"#, r#"["put",1,1,2,"x",4]"#, r#"["put"]"#] {
        assert!(!maps.request(&world, 2, bad, &mut out), "{bad}");
    }
    assert!(!maps.tick(&mut out) && !maps.places()[0].city && maps.places()[0].at == own.0);
    out.clear();
    assert!(maps.request(&world, 2, r#"["put",1,100.123,200,30,405]"#, &mut out));
    let place = maps.places()[0].clone();
    assert_eq!((place.at, place.turn, place.city), (Vec3::new(100.12, 200.0, 30.0), 45.0, true));
    // Everybody hears of that one alone, and scripts of the whole list.
    let news = told(&out);
    assert_eq!(out.len(), 2);
    for one in &news {
        let one = &one["now"];
        assert_eq!((one["id"].as_u64(), one["city"].as_bool(), one["turn"].as_f64(), one["at"][0].as_f64()), (Some(1), Some(true), Some(45.0), Some(100.12)));
        assert!(one["hash"].is_string() && one["url"].is_string());
    }
    assert!(maps.tick(&mut out) && !maps.tick(&mut out));
    assert_eq!(maps.for_scripts()[0]["city"], true);
    let begin = maps.begin_at(1).0;
    assert!(place.has(begin, 1.0), "people begin in it, wherever it stands: {begin:?}");
    // What has a name on it goes along, for scripts.
    let marks = maps.marks_for_scripts()["arena"].clone();
    assert_eq!(marks.as_array().map(Vec::len), Some(2), "only what has a name and is no weapon that lies about: {marks}");
    assert_eq!((marks[0]["name"].as_str(), marks[0]["vehicle"].as_bool(), marks[1]["name"].as_str(), marks[1]["vehicle"].as_bool()), (Some("start_0"), Some(true), Some("garage"), Some(false)));
    let at = |k: &str| marks[0][k].as_f64().unwrap() as f32;
    assert!((at("x") - 100.12 - 3.0 * 45f32.to_radians().cos()).abs() < 1e-3 && (at("y") - 200.0 - 3.0 * 45f32.to_radians().sin()).abs() < 1e-3 && at("z") == 0.0 && at("heading") == 55.0, "{marks}");
    // The same place once more is nothing new.
    out.clear();
    maps.request(&world, 2, r#"["put",1,100.123,200,30,45]"#, &mut out);
    assert!(out.is_empty());
    // It stays there: after the next start, and when the list is read anew by somebody who does not know yet.
    assert_eq!(Maps::new(config()).places()[0].at, place.at);
    let old = folder::read_folder(&folder);
    maps.request(&world, 2, r#"["put",1,-300,50,3,0]"#, &mut out);
    maps.set(old);
    assert_eq!((maps.places()[0].at, maps.places()[0].city), (Vec3::new(-300.0, 50.0, 3.0), true));
    // Another version of it stands where the old one stood.
    std::fs::write(folder.join("a.LMAP"), package("arena", 260.0, -30.0, lmap::Info::default())).unwrap();
    assert_eq!(Maps::new(config()).places()[0].at.x, -300.0);
    // And back to the sea, to the very same place.
    out.clear();
    maps.request(&world, 2, r#"["put",1]"#, &mut out);
    assert_eq!((maps.places()[0].at, maps.places()[0].turn, maps.places()[0].city), (own.0, own.1, false));
    assert!(told(&out)[0]["now"].get("city").is_none());
    assert_eq!(Maps::new(config()).places()[0].at, own.0);
    // A script does the same; the chat's word asks the admin's game first.
    maps.script(MapsCall::Place { map: "arena".into(), at: Some((Vec3::new(5.0, 6.0, 7.0), 90.0)), by: "test".into() }, &mut out);
    assert_eq!((maps.places()[0].at, maps.places()[0].turn), (Vec3::new(5.0, 6.0, 7.0), 90.0));
    maps.script(MapsCall::Place { map: "arena".into(), at: None, by: "test".into() }, &mut out);
    assert!(!maps.places()[0].city);
    out.clear();
    assert!(maps.put_before(2, 1, &mut out).is_ok() && maps.put_before(3, 1, &mut out).is_err() && maps.put_before(2, 9, &mut out).is_err());
    assert_eq!(told(&out), [json!({ "here": 1 })]);
    // Where maps.json says it stands, it stands.
    std::fs::write(folder.join("maps.json"), r#"{"maps": {"arena": {"at": [500, 600, 70]}, "harbour": {"at": [9000, 0, 0]}}}"#).unwrap();
    let mut maps = Maps::new(config());
    assert!(maps.places()[0].city && !maps.places()[1].city, "the harbour is four kilometres wide and reaches into the sea");
    maps.request(&world, 2, r#"["hello",1]"#, &mut out);
    assert!(refused(&mut maps, 2, r#"["put",1,100,200,30,45]"#) && refused(&mut maps, 2, r#"["put",1]"#));
    assert!(maps.put_before(2, 1, &mut out).is_err());
    std::fs::remove_dir_all(folder).ok();
}

#[test]
fn everybody_can_begin_on_a_map() {
    let folder = three();
    let world = Two { admin: 2 };
    let first = |maps: &mut Maps, player: u64| {
        let mut out = Vec::new();
        assert!(maps.request(&world, player, r#"["hello",1]"#, &mut out));
        told(&out).into_iter().find(|m| m.get("go").is_some())
    };
    assert!(first(&mut Maps::new(MultimapConfig { folder: Some(folder.clone()), ..Default::default() }), 1).is_none(), "without a word they begin in the city");
    std::fs::write(folder.join("maps.json"), r#"{"begin": "harbour"}"#).unwrap();
    let mut maps = Maps::new(MultimapConfig { folder: Some(folder.clone()), ..Default::default() });
    let one = first(&mut maps, 1).expect("whoever joins is sent there");
    assert_eq!((one["go"][0].as_u64(), one["first"].as_bool()), (Some(2), Some(true)));
    assert!(first(&mut maps, 1).is_none(), "only once");
    let two = first(&mut maps, 2).unwrap();
    assert_ne!(one["go"], two["go"], "not into each other");
    maps.left(1);
    assert!(first(&mut maps, 1).is_some(), "and again when he joins again");
    let mut maps = Maps::new(MultimapConfig { folder: Some(folder.clone()), begin: Some("arena".into()), ..Default::default() });
    assert_eq!(first(&mut maps, 1).unwrap()["go"][0], 1, "the word of whoever starts the server goes first");
    let mut maps = Maps::new(MultimapConfig { folder: Some(folder.clone()), begin: Some("nowhere".into()), ..Default::default() });
    assert!(first(&mut maps, 1).is_none(), "a map that is not there keeps nobody out");
    std::fs::remove_dir_all(folder).ok();
}

#[test]
fn a_game_hears_of_all_maps_and_goes_from_one_to_the_other() {
    let folder = three();
    let mut maps = Maps::new(MultimapConfig { folder: Some(folder.clone()), url: Some("https://files.example/maps/".into()), ..Default::default() });
    let world = Two { admin: 2 };
    let mut out = Vec::new();
    // Whoever has not said hello has an older game: nothing is sent to it, and nobody is sent anywhere.
    assert!(maps.send(1, 1, None, 0.0, &mut out).is_err());
    assert!(maps.request(&world, 1, r#"["hello",1]"#, &mut out));
    let all = told(&out);
    assert_eq!(all.len(), 4);
    assert_eq!(all[3]["maps"], 3);
    let harbour = &all[1]["map"];
    assert_eq!((harbour["name"].as_str(), harbour["title"].as_str(), harbour["by"].as_str(), harbour["hour"].as_f64()), (Some("harbour"), Some("Harbour"), Some("Somebody"), Some(17.5)));
    assert_eq!(harbour["url"].as_str().unwrap(), format!("https://files.example/maps/{}.lmap", harbour["hash"].as_str().unwrap()));
    let (at, long) = (harbour["picture"][0].as_u64().unwrap() as usize, harbour["picture"][1].as_u64().unwrap() as usize);
    let file = package("harbour", 4000.0, 8.0, lmap::Info { title: "Harbour".into(), author: "Somebody".into(), water: Some(6.0), hour: Some(17.5), ..Default::default() });
    assert_eq!(&file[at..at + long], b"\xff\xd8\xffa harbour", "a game takes it out of the file as it is");
    assert!(all[0]["map"]["name"] == "arena" && all[0]["map"].get("picture").is_none());
    assert!(out.iter().all(|o| matches!(o, Out::To(1, ServerMessage::ScriptEvent { payload, .. }) if payload.len() <= MAX_SCRIPT_PAYLOAD)));
    out.clear();
    assert!(maps.request(&world, 1, r#"["go",2]"#, &mut out));
    let first = told(&out)[0]["go"].clone();
    assert_eq!(first[0], 2);
    assert_eq!(maps.at(Vec3::new(first[1].as_f64().unwrap() as f32, first[2].as_f64().unwrap() as f32, first[3].as_f64().unwrap() as f32)).map(|p| p.id), Some(2));
    out.clear();
    maps.request(&world, 1, r#"["go",2]"#, &mut out);
    assert_ne!(told(&out)[0]["go"], first, "the next one begins somewhere else");
    assert!(maps.request(&world, 1, r#"["in",2]"#, &mut out));
    assert!(maps.request(&world, 1, r#"["in",2]"#, &mut out));
    assert!(maps.request(&world, 1, r#"["no",1,"no room on the disk"]"#, &mut out));
    assert_eq!(maps.people()["harbour"], 1);
    assert!(maps.request(&world, 1, r#"["in",0]"#, &mut out));
    assert_eq!(
        maps.take_news(),
        [MapsNews::Entered(1, "harbour".into()), MapsNews::Failed(1, "arena".into(), "no room on the disk".into()), MapsNews::Left(1, "harbour".into())]
    );
    // What makes no sense is nobody's.
    for bad in ["", "{}", "[]", r#"["go"]"#, r#"["in",9]"#, r#"["go",-1]"#, r#"["what",1]"#] {
        assert!(!maps.request(&world, 1, bad, &mut out), "{bad}");
    }
    out.clear();
    maps.script(MapsCall::Go { player: 1, map: "arena".into(), at: Some(Vec3::new(5.0, 0.0, -30.0)), heading: 45.0, by: "test".into() }, &mut out);
    let go = told(&out)[0]["go"].clone();
    assert_eq!((go[0].as_u64(), go[3].as_f64(), go[4].as_f64()), (Some(1), Some(4.0), Some(45.0)), "a script's place is one on the map");
    out.clear();
    maps.script(MapsCall::Go { player: 1, map: String::new(), at: None, heading: 0.0, by: "test".into() }, &mut out);
    assert_eq!(told(&out)[0]["go"], json!([0]));
    maps.left(1);
    assert_eq!(maps.people()["harbour"], 0);
    std::fs::remove_dir_all(folder).ok();
}

fn get(at: &str, path: &str, range: Option<&str>) -> (u16, String, Vec<u8>) {
    let mut s = TcpStream::connect(at).unwrap();
    s.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
    let range = range.map(|r| format!("Range: {r}\r\n")).unwrap_or_default();
    write!(s, "GET {path} HTTP/1.1\r\nHost: x\r\n{range}Connection: close\r\n\r\n").unwrap();
    let mut all = Vec::new();
    s.read_to_end(&mut all).unwrap();
    let end = all.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&all[..end]).to_string();
    (head.split(' ').nth(1).unwrap().parse().unwrap(), head, all[end + 4..].to_vec())
}

#[test]
fn files_are_given_out_whole_and_in_stretches() {
    // As long as a real one: a server may want to send that in chunks, without saying how long it is.
    let bytes = long_package("arena", 200.0, 0.0, lmap::Info::default(), 120_000);
    let folder = folder("http", &[("a.lmap", bytes.clone()), ("secret.txt", b"secret".to_vec())]);
    let places = read_folder(&folder);
    let server = give_out("127.0.0.1", 0, &shelf(&places)).unwrap();
    let at = server.server_addr().to_ip().unwrap().to_string();
    let path = format!("/maps/{}.lmap", places[0].hash);
    let (status, head, body) = get(&at, &path, None);
    assert!(status == 200 && body == bytes && head.to_ascii_lowercase().contains("accept-ranges: bytes"), "{head}");
    let (_, head, body) = get(&at, &path, Some("bytes=100-90099"));
    assert!(body == bytes[100..90_100] && head.contains("Content-Length: 90000"), "{head}");
    let (status, head, body) = get(&at, &path, Some("bytes=10-29"));
    assert!(status == 206 && body == bytes[10..30] && head.contains(&format!("bytes 10-29/{}", bytes.len())), "{head}");
    assert_eq!(get(&at, &path, Some("bytes=-16")).2, bytes[bytes.len() - 16..]);
    assert_eq!(get(&at, &path, Some("bytes=999999999-")).0, 416);
    for other in ["/", "/maps/", "/maps/secret.txt", "/maps/../secret.txt", "/maps/a.lmap", "/maps/..%2fa.lmap"] {
        assert_eq!(get(&at, other, None).0, 404, "{other}");
    }
    // The file is another one now: it is not that map any more.
    std::fs::write(folder.join("a.lmap"), b"something else").unwrap();
    assert_eq!(get(&at, &path, None).0, 404);
    std::fs::remove_dir_all(folder).ok();
}

#[test]
fn stretches_are_read_as_they_are_meant() {
    assert_eq!(stretch("bytes=0-0", 10), Some((0, 1)));
    assert_eq!(stretch("bytes=5-", 10), Some((5, 5)));
    assert_eq!(stretch("bytes=5-100", 10), Some((5, 5)));
    assert_eq!(stretch("bytes=-3", 10), Some((7, 3)));
    assert_eq!(stretch("bytes=-30", 10), Some((0, 10)));
    for bad in ["bytes=10-", "bytes=3-2", "bytes=a-b", "items=0-1", "bytes=-0", "bytes=0-1,3-4", "bytes=", "bytes=-"] {
        assert_eq!(stretch(bad, 10), None, "{bad}");
    }
    assert_eq!(stretch("bytes=0-", 0), None);
}

fn ids(maps: &[Place]) -> Vec<(u32, &str)> {
    maps.iter().map(|p| (p.id, p.name.as_str())).collect()
}

#[test]
fn a_map_keeps_its_place_and_its_number() {
    let folder = three();
    let before = read_folder(&folder);
    // The first one goes, another comes: the others stay where they were, and nobody gets the number that was somebody's.
    std::fs::remove_file(folder.join("a.LMAP")).unwrap();
    std::fs::remove_file(folder.join("d.lmap")).unwrap();
    std::fs::write(folder.join("0.lmap"), package("zoo", 300.0, 0.0, lmap::Info::default())).unwrap();
    let after = read_folder(&folder);
    assert_eq!(ids(&after), [(2, "harbour"), (3, "cloud"), (4, "zoo")]);
    for p in &after[..2] {
        assert_eq!(p.at, before.iter().find(|q| q.name == p.name).unwrap().at);
    }
    // It comes back, and is where it was; it has grown by some metres, and still is.
    std::fs::write(folder.join("arena.lmap"), package("arena", 260.0, -30.0, lmap::Info::default())).unwrap();
    let back = read_folder(&folder);
    assert_eq!((back[0].id, back[0].name.as_str(), back[0].at), (1, "arena", before[0].at));
    // Now it is as large as a city, and would stand in the others.
    std::fs::write(folder.join("arena.lmap"), package("arena", 9000.0, -30.0, lmap::Info::default())).unwrap();
    let large = read_folder(&folder);
    assert!(large[0].id == 1 && large[0].at != before[0].at);
    assert_eq!(large[1].at, before[1].at);
    // Up in the sky: another height, the same place.
    std::fs::write(folder.join("0.lmap"), package("zoo", 300.0, 0.0, lmap::Info { in_the_sky: true, ..Default::default() })).unwrap();
    let sky = read_folder(&folder);
    let (was, is) = (&after[2], sky.iter().find(|p| p.name == "zoo").unwrap());
    assert_eq!((is.at.x, is.at.y, is.at.z), (was.at.x, was.at.y, 600.0));
    // Where somebody wants one to stand, no other one does.
    let taken = is.at;
    std::fs::write(folder.join("maps.json"), format!(r#"{{"maps": {{"cloud": {{"at": [{}, {}, 9], "turn": 45}}}}}}"#, taken.x + 400.0, taken.y)).unwrap();
    std::fs::write(folder.join("new.lmap"), package("new", 100.0, 0.0, lmap::Info::default())).unwrap();
    let wished = read_folder(&folder);
    let cloud = wished.iter().find(|p| p.name == "cloud").unwrap().at;
    assert_eq!((cloud.x, cloud.z), (taken.x + 400.0, 9.0));
    let new = wished.iter().find(|p| p.name == "new").unwrap().at;
    assert!((new.x - cloud.x).abs().max((new.y - cloud.y).abs()) > BETWEEN);
    // Without the wish it is home again.
    std::fs::remove_file(folder.join("maps.json")).unwrap();
    assert_eq!(read_folder(&folder).iter().find(|p| p.name == "cloud").unwrap().at, before[2].at);
    std::fs::remove_dir_all(folder).ok();
}

#[test]
fn many_maps_stand_near_each_other() {
    let files: Vec<(String, Vec<u8>)> = (0..30).map(|i| (format!("{i:02}.lmap"), package(&format!("m{i:02}"), 200.0 + (i % 4) as f32 * 700.0, 0.0, lmap::Info::default()))).collect();
    let folder = folder("many", &files.iter().map(|(n, b)| (n.as_str(), b.clone())).collect::<Vec<_>>());
    let all = read_folder(&folder);
    assert_eq!(all.len(), 30);
    for p in &all {
        assert!(p.at.x + p.low[0] > 13_990.0 && p.at.x.hypot(p.at.y) < 34_000.0, "{}: {:?}", p.name, p.at);
    }
    std::fs::remove_dir_all(folder).ok();
}

/// Looks until it is so, and says what every look brought.
fn until(maps: &mut Maps, out: &mut Vec<Out>, what: impl Fn(&Maps) -> bool) -> bool {
    let begin = Instant::now();
    while begin.elapsed() < Duration::from_secs(20) {
        if maps.tick(out) && what(maps) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}
/// Like `Maps::new`, but it looks ten times a second.
fn quick(config: MultimapConfig) -> Maps {
    let folder = config.folder.clone().unwrap();
    let builder = config.builder.clone();
    let mut maps = Maps::new(config);
    maps.keeper = Some(folder::Keeper::start(folder, builder, Duration::from_millis(100)));
    maps
}

#[test]
fn a_map_that_comes_while_the_server_runs_is_there() {
    let folder = folder("later", &[("a.lmap", package("arena", 200.0, 0.0, lmap::Info::default()))]);
    let mut maps = quick(MultimapConfig { folder: Some(folder.clone()), ..Default::default() });
    let (world, mut out) = (Two { admin: 2 }, Vec::new());
    maps.request(&world, 1, r#"["hello",1]"#, &mut out);
    out.clear();
    // A second one: whoever is there hears the whole list again.
    std::fs::write(folder.join("b.lmap"), package("harbour", 300.0, 0.0, lmap::Info::default())).unwrap();
    assert!(until(&mut maps, &mut out, |m| m.places().len() == 2));
    let all = told(&out);
    assert_eq!((all.len(), all[0]["map"]["name"].as_str(), all[1]["map"]["name"].as_str(), all[2]["maps"].as_u64()), (3, Some("arena"), Some("harbour"), Some(2)));
    // Another version of the first one, at the same place and with the same number.
    let before = maps.places()[0].clone();
    out.clear();
    std::fs::write(folder.join("a.lmap"), package("arena", 220.0, 1.0, lmap::Info::default())).unwrap();
    assert!(until(&mut maps, &mut out, |m| m.places()[0].hash != before.hash));
    let now = &maps.places()[0];
    assert_eq!((now.id, now.at), (before.id, before.at));
    // And one goes.
    std::fs::remove_file(folder.join("b.lmap")).unwrap();
    assert!(until(&mut maps, &mut out, |m| m.places().len() == 1));
    assert!(maps.send(1, 2, None, 0.0, &mut out).is_err() && maps.send(1, 1, None, 0.0, &mut out).is_ok());
    drop(maps);
    std::fs::remove_dir_all(folder).ok();
}

#[cfg(unix)]
#[test]
fn a_package_is_made_of_what_somebody_puts_there() {
    use std::os::unix::fs::PermissionsExt;
    let folder = folder("raw", &[]);
    // It stands for `multimap`: what it makes is what lies beside it, and it writes down with which words it was called.
    let tools = self::folder("tools", &[("ready", package("dust", 200.0, 0.0, lmap::Info::default())), ("multimap", b"#!/bin/sh\necho \"$@\" >> \"$0.log\"\nif grep -q broken \"$2\"; then echo '  1.0 s  reading' >&2; echo 'multimap: it is broken' >&2; exit 1; fi\nsleep 0.3; cp \"$(dirname \"$0\")/ready\" \"$4\"\n".to_vec())]);
    let program = tools.join("multimap");
    let builder = folder::Builder { program: program.clone(), first: Vec::new() };
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut maps = quick(MultimapConfig { folder: Some(folder.clone()), builder: Some(builder.clone()), ..Default::default() });
    let mut out = Vec::new();
    std::fs::write(folder.join("de_dust.bsp"), b"a map").unwrap();
    std::fs::write(folder.join("bad.zip"), b"broken").unwrap();
    std::fs::write(folder.join("readme.txt"), b"nothing").unwrap();
    assert!(until(&mut maps, &mut out, |m| m.places().len() == 1), "a package has been made of it, and is there");
    assert!(folder.join("de_dust.lmap").is_file());
    let calls = || std::fs::read_to_string(tools.join("multimap.log")).unwrap_or_default().lines().map(String::from).collect::<Vec<_>>();
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(calls().len(), 2, "each of them once, also the one that is broken: {:?}", calls());
    // The same server again: nothing to do. Another file, or other words for it: it is made anew.
    drop(maps);
    let mut maps = quick(MultimapConfig { folder: Some(folder.clone()), builder: Some(builder), ..Default::default() });
    assert_eq!(maps.places().len(), 1);
    std::fs::remove_file(folder.join("bad.zip")).unwrap();
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(calls().len(), 2);
    std::fs::write(folder.join("maps.json"), r#"{"build": {"de_dust.bsp": ["--title", "Dust"]}}"#).unwrap();
    let begin = Instant::now();
    while calls().len() < 3 && begin.elapsed() < Duration::from_secs(10) {
        maps.tick(&mut out);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(calls()[2].ends_with("de_dust.lmap --title Dust"), "{:?}", calls());
    drop(maps);
    std::fs::remove_dir_all(folder).ok();
    std::fs::remove_dir_all(tools).ok();
}
