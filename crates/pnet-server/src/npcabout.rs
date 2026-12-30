//! What the people and cars of the city look like, and what has happened to a
//! car of theirs (0.15).
//!
//! Until 0.15 the others got the model of somebody and nothing else: the same
//! man wore other clothes on every screen, and the red pickup of one player was
//! a white one for his friend. A car of the traffic that somebody had shot at
//! was whole for everybody else, and one that burnt out stood there as new.
//!
//! Now the game that runs one of them says it, and every game that shows a copy
//! asks for it, like for the cars of the players (`carlooks`):
//!
//! * `leonida:npc:about`, client to server, `[id, "look", damage, doing]` or
//!   `[id, "look", damage, doing, [x, y, z, heading]]`: this
//!   is how it is with one that my game runs. A car's look is that of
//!   `carlooks`, a person's is `L` and the number of the model's look in eight
//!   hex digits; "" when it is not known. The damage are the bits of a vehicle's
//!   flags (`mod/eagle-eye-gns.hpp`, `VehicleDamage`), 0 for a whole one. What
//!   somebody does is the name (a hash) of the title's scenario that he plays:
//!   he smokes, sits on a bench, leans on a wall; 0 for nothing of that kind.
//!   The four numbers after it are the title's spot for it, on the bench and not
//!   in front of it, in centimetres, and its heading in thousandths of a radian.
//!   Server to client: the same, for one that the client asked about, now and
//!   whenever it changes.
//! * `leonida:npc:who`, client to server, `[id, id, ...]`: I show these.
//!
//! Shared by `leonida-mp` and `pnet-server` like the rest of the extensions.

use super::carlooks::is_look;
use super::{Out, World};
use crate::protocol::ServerMessage;
use std::collections::HashMap;
use std::time::{Duration, Instant};

pub const NPC_ABOUT_EVENT: &str = "leonida:npc:about";
pub const NPC_WHO_EVENT: &str = "leonida:npc:who";

const MOST_ASKED: usize = 64;
/// Games that are told when one of them changes; the oldest makes room.
const MOST_GAMES: usize = 256;
const MOST: usize = 60_000;
/// One that nobody asked about or spoke of for that long is forgotten. The
/// games ask again every few minutes for those that they still show.
const FORGET: Duration = Duration::from_secs(12 * 60);
/// So long the server may not know yet whose game runs one of them.
const BELIEVE: Duration = Duration::from_secs(4);

#[derive(Clone, Debug, Default, PartialEq)]
struct Words {
    look: String,
    damage: u32,
    doing: u32,
    place: Option<Place>,
}
/// Where he does it: centimetres, and thousandths of a radian.
type Place = [i32; 4];
/// Farther than that from the middle of the world is nowhere.
const FARTHEST: i32 = 200_000_000;

struct One {
    words: Words,
    games: Vec<u64>,
    used: Instant,
}

struct Waiting {
    since: Instant,
    player: u64,
    id: u32,
    words: Words,
}

#[derive(Default)]
pub struct NpcAbout {
    all: HashMap<u32, One>,
    waiting: Vec<Waiting>,
    swept: Option<Instant>,
}

/// A person's look: the number that his model has for it.
fn is_person(text: &str) -> bool {
    text.len() == 9 && text.starts_with('L') && text.bytes().skip(1).all(|b| matches!(b, b'0'..=b'9' | b'A'..=b'F'))
}

fn told(id: u32, w: &Words) -> ServerMessage {
    let place = w.place.map_or(String::new(), |[x, y, z, heading]| format!(",[{x},{y},{z},{heading}]"));
    ServerMessage::ScriptEvent {
        name: NPC_ABOUT_EVENT.into(),
        payload: format!("[{id},\"{}\",{},{}{place}]", w.look, w.damage, w.doing),
    }
}

fn read(payload: &str) -> Option<(u32, Words)> {
    let (id, look, damage, doing, place) = serde_json::from_str::<(u32, String, u32, u32, Place)>(payload)
        .map(|(id, look, damage, doing, place)| (id, look, damage, doing, Some(place)))
        .or_else(|_| serde_json::from_str::<(u32, String, u32, u32)>(payload).map(|(id, look, damage, doing)| (id, look, damage, doing, None)))
        .ok()?;
    let there = place.is_none_or(|p| p.iter().all(|v| (-FARTHEST..=FARTHEST).contains(v)));
    if id == 0 || !there || !(look.is_empty() || is_person(&look) || is_look(&look)) {
        return None;
    }
    Some((id, Words { look, damage, doing, place: place.filter(|_| doing != 0) }))
}

impl NpcAbout {
    /// How it is with one that this player's game runs. False: that is no such
    /// message.
    pub fn tell(&mut self, world: &dyn World, player: u64, payload: &str, out: &mut Vec<Out>) -> bool {
        let Some((id, words)) = read(payload) else {
            return false;
        };
        match world.npc_owner(id) {
            Some(owner) if owner == player => self.is(player, id, words, out),
            // It runs somewhere else by now, and that game says it.
            Some(_) => {}
            None if self.waiting.len() < 4_000 => {
                self.waiting.retain(|w| w.id != id || w.player != player);
                self.waiting.push(Waiting { since: Instant::now(), player, id, words });
            }
            None => {}
        }
        true
    }

    fn is(&mut self, player: u64, id: u32, mut words: Words, out: &mut Vec<Out>) {
        self.sweep(false);
        let now = Instant::now();
        let one = self.all.entry(id).or_insert_with(|| One { words: Words::default(), games: Vec::new(), used: now });
        one.used = now;
        // Not known any more is no news.
        if words.look.is_empty() {
            words.look.clone_from(&one.words.look);
        }
        if one.words == words {
            return;
        }
        for game in one.games.iter().filter(|game| **game != player) {
            out.push(Out::To(*game, told(id, &words)));
        }
        one.words = words;
    }

    /// This player's game shows these. False: that is no such message.
    pub fn ask(&mut self, world: &dyn World, player: u64, payload: &str, out: &mut Vec<Out>) -> bool {
        let Ok(ids) = serde_json::from_str::<Vec<u32>>(payload) else {
            return false;
        };
        if ids.is_empty() || ids.len() > MOST_ASKED {
            return false;
        }
        self.sweep(false);
        let now = Instant::now();
        for id in ids.into_iter().filter(|id| *id != 0) {
            let one = self.all.entry(id).or_insert_with(|| One { words: Words::default(), games: Vec::new(), used: now });
            one.used = now;
            if !one.games.contains(&player) {
                if one.games.len() >= MOST_GAMES {
                    one.games.retain(|game| world.player(*game).is_some());
                    if one.games.len() >= MOST_GAMES {
                        one.games.remove(0);
                    }
                }
                one.games.push(player);
            }
            out.push(Out::To(player, told(id, &one.words)));
        }
        true
    }

    /// Says what waited until the server knew whose game runs it.
    pub fn tick(&mut self, world: &dyn World, out: &mut Vec<Out>) {
        if self.waiting.is_empty() {
            return;
        }
        for w in std::mem::take(&mut self.waiting) {
            match world.npc_owner(w.id) {
                Some(owner) if owner == w.player => self.is(w.player, w.id, w.words, out),
                None if w.since.elapsed() < BELIEVE => self.waiting.push(w),
                _ => {}
            }
        }
    }

    fn sweep(&mut self, now: bool) {
        let due = self.swept.is_none_or(|at| at.elapsed() > Duration::from_secs(120));
        if !now && !due && self.all.len() < MOST {
            return;
        }
        self.swept = Some(Instant::now());
        self.all.retain(|_, one| one.used.elapsed() < FORGET);
        if self.all.len() >= MOST {
            let mut ages: Vec<Duration> = self.all.values().map(|one| one.used.elapsed()).collect();
            ages.sort_unstable();
            let oldest = ages[MOST / 2];
            self.all.retain(|_, one| one.used.elapsed() < oldest);
        }
    }

    #[cfg(test)]
    pub(super) fn known(&self) -> usize {
        self.all.len()
    }
}
