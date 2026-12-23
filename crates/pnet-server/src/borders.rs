//! Moving zone borders: how the cluster keeps one crowded place from filling
//! one zone while the others idle.
//!
//! The configured zone rectangles are read as a tree of straight cuts. When a
//! zone holds clearly more players than the average, the cuts move towards the
//! places where every zone gets its share. Zones hand players over by position
//! as they always do, so people who stand together stay in one zone, except
//! along the cut itself. 0.10.8 moved players by id order instead: a crowd of
//! friends landed in four different zones and could not hit, hear or see each
//! other's characters.
//!
//! Pure code: the gateway feeds it positions and sends the new map to the zones.

use pnet_core::zone::{ZoneId, ZoneMap, ZoneRect};

/// Narrowest zone the planner makes. A crowd on one spot cannot be cut finer.
pub const MIN_ZONE_WIDTH: f32 = 16.0;
/// Start moving cuts above this share of the average load (and 64 players over it)...
const START_RATIO: f64 = 1.20;
const START_EXTRA: usize = 64;
/// ...and stop when the fullest zone is back below this one.
const STOP_RATIO: f64 = 1.08;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Axis {
    X,
    Y,
}

#[derive(Clone, Debug, PartialEq)]
enum Node {
    Leaf(ZoneId),
    Cut {
        axis: Axis,
        at: f32,
        low: Box<Node>,
        high: Box<Node>,
    },
}

#[derive(Clone, Copy, Debug)]
struct Area {
    min: [f32; 2],
    max: [f32; 2],
}

impl Axis {
    fn index(self) -> usize {
        match self {
            Axis::X => 0,
            Axis::Y => 1,
        }
    }
}

impl Node {
    /// Zones under this node that take players.
    fn leaves(&self, alive: &[ZoneId]) -> usize {
        match self {
            Node::Leaf(zone) => usize::from(alive.contains(zone)),
            Node::Cut { low, high, .. } => low.leaves(alive) + high.leaves(alive),
        }
    }

    /// The one side of a cut that is left when every zone on the other is dead.
    fn only_side<'a>(low: &'a Node, high: &'a Node, alive: &[ZoneId]) -> Option<&'a Node> {
        match (low.leaves(alive), high.leaves(alive)) {
            (0, 0) => None,
            (0, _) => Some(high),
            (_, 0) => Some(low),
            _ => None,
        }
    }

    /// Reads rectangles as straight cuts. `None` when no single line separates
    /// them (a pinwheel layout).
    fn from_rects(rects: &[ZoneRect]) -> Option<Node> {
        if rects.len() == 1 {
            return Some(Node::Leaf(rects[0].zone));
        }
        let mut best: Option<(usize, Axis, f32)> = None;
        for axis in [Axis::X, Axis::Y] {
            for rect in rects {
                let at = if axis == Axis::X { rect.min_x } else { rect.min_y };
                let side = |r: &ZoneRect| {
                    let (min, max) = if axis == Axis::X { (r.min_x, r.max_x) } else { (r.min_y, r.max_y) };
                    if max <= at {
                        Some(false)
                    } else if min >= at {
                        Some(true)
                    } else {
                        None
                    }
                };
                let sides: Option<Vec<bool>> = rects.iter().map(side).collect();
                let Some(sides) = sides else { continue };
                let high = sides.iter().filter(|high| **high).count();
                if high == 0 || high == rects.len() {
                    continue;
                }
                // The most even cut keeps the tree shallow.
                let uneven = high.abs_diff(rects.len() - high);
                if best.as_ref().map_or(true, |(other, _, _)| uneven < *other) {
                    best = Some((uneven, axis, at));
                }
            }
        }
        let (_, axis, at) = best?;
        let (low, high): (Vec<ZoneRect>, Vec<ZoneRect>) = rects
            .iter()
            .cloned()
            .partition(|r| if axis == Axis::X { r.max_x <= at } else { r.max_y <= at });
        Some(Node::Cut {
            axis,
            at,
            low: Box::new(Node::from_rects(&low)?),
            high: Box::new(Node::from_rects(&high)?),
        })
    }

    fn rects(&self, area: Area, alive: &[ZoneId], out: &mut Vec<ZoneRect>) {
        match self {
            Node::Leaf(zone) if !alive.contains(zone) => {}
            Node::Leaf(zone) => out.push(ZoneRect {
                zone: *zone,
                min_x: area.min[0],
                min_y: area.min[1],
                max_x: area.max[0],
                max_y: area.max[1],
            }),
            Node::Cut { axis, at, low, high } => {
                if let Some(side) = Node::only_side(low, high, alive) {
                    side.rects(area, alive, out);
                    return;
                }
                let i = axis.index();
                let mut below = area;
                below.max[i] = *at;
                low.rects(below, alive, out);
                let mut above = area;
                above.min[i] = *at;
                high.rects(above, alive, out);
            }
        }
    }

    fn owner(&self, point: [f32; 2], alive: &[ZoneId]) -> ZoneId {
        let mut node = self;
        loop {
            match node {
                Node::Leaf(zone) => return *zone,
                Node::Cut { axis, at, low, high } => {
                    node = match Node::only_side(low, high, alive) {
                        Some(side) => side,
                        None if point[axis.index()] < *at => low,
                        None => high,
                    };
                }
            }
        }
    }

    /// The same tree with its cuts where every zone gets its share of `points`.
    fn fitted(&self, area: Area, alive: &[ZoneId], points: &mut [[f32; 2]]) -> Node {
        let Node::Cut { axis, at, low, high } = self else {
            return self.clone();
        };
        let i = axis.index();
        let (n_low, n_high) = (low.leaves(alive), high.leaves(alive));
        if n_low == 0 || n_high == 0 {
            let fit = |node: &Node, live: usize, points: &mut [[f32; 2]]| {
                Box::new(if live > 0 { node.fitted(area, alive, points) } else { node.clone() })
            };
            return Node::Cut {
                axis: *axis,
                at: *at,
                low: fit(low, n_low, points),
                high: fit(high, n_high, points),
            };
        }
        let (floor, ceiling) = (
            area.min[i] + MIN_ZONE_WIDTH * n_low as f32,
            area.max[i] - MIN_ZONE_WIDTH * n_high as f32,
        );
        let mut cut = *at;
        if points.len() >= 2 && floor < ceiling {
            let k = (points.len() * n_low / (n_low + n_high)).clamp(1, points.len() - 1);
            let order = |a: &[f32; 2], b: &[f32; 2]| a[i].total_cmp(&b[i]);
            let (below, pivot, _) = points.select_nth_unstable_by(k, order);
            let above = pivot[i];
            let under = below.iter().map(|p| p[i]).fold(f32::MIN, f32::max);
            // Halfway between the two neighbours, so neither stands on the cut.
            cut = under + (above - under) / 2.0;
        }
        // Also when nobody is here: the area may have moved under an old cut.
        if floor < ceiling {
            cut = cut.clamp(floor, ceiling);
        }
        let split = {
            let mut split = 0;
            for j in 0..points.len() {
                if points[j][i] < cut {
                    points.swap(split, j);
                    split += 1;
                }
            }
            split
        };
        let (lows, highs) = points.split_at_mut(split);
        let mut below = area;
        below.max[i] = cut;
        let mut above = area;
        above.min[i] = cut;
        Node::Cut {
            axis: *axis,
            at: cut,
            low: Box::new(low.fitted(below, alive, lows)),
            high: Box::new(high.fitted(above, alive, highs)),
        }
    }

    /// Every cut part of the way from here to `to` (same shape).
    fn towards(&self, to: &Node, part: f32) -> Node {
        match (self, to) {
            (
                Node::Cut { axis, at, low, high },
                Node::Cut {
                    at: at_to,
                    low: low_to,
                    high: high_to,
                    ..
                },
            ) => Node::Cut {
                axis: *axis,
                at: at + (at_to - at) * part,
                low: Box::new(low.towards(low_to, part)),
                high: Box::new(high.towards(high_to, part)),
            },
            _ => self.clone(),
        }
    }
}

/// What one round decided.
#[derive(Debug, Default, Clone)]
pub struct Round {
    /// Players in each zone under the borders before this round.
    pub loads: Vec<(ZoneId, usize)>,
    pub average: usize,
    /// Players whose zone changes with the new borders.
    pub moves: usize,
    /// The new map, when the borders move.
    pub map: Option<ZoneMap>,
}

/// Owns the current borders.
pub struct Borders {
    root: Node,
    area: Area,
    /// Zones that take players, sorted.
    alive: Vec<ZoneId>,
    active: bool,
}

impl Borders {
    /// `None` when the configured rectangles are not made of straight cuts or
    /// there is only one zone: those clusters keep their fixed borders.
    pub fn new(map: &ZoneMap) -> Option<Self> {
        let rects: Vec<ZoneRect> = map.zones().filter_map(|zone| map.rect(zone).cloned()).collect();
        if rects.len() < 2 {
            return None;
        }
        let area = Area {
            min: [
                rects.iter().map(|r| r.min_x).fold(f32::MAX, f32::min),
                rects.iter().map(|r| r.min_y).fold(f32::MAX, f32::min),
            ],
            max: [
                rects.iter().map(|r| r.max_x).fold(f32::MIN, f32::max),
                rects.iter().map(|r| r.max_y).fold(f32::MIN, f32::max),
            ],
        };
        // A hole in the configured map would be filled by a moving cut.
        let covered: f64 = rects
            .iter()
            .map(|r| (r.max_x - r.min_x) as f64 * (r.max_y - r.min_y) as f64)
            .sum();
        let whole = (area.max[0] - area.min[0]) as f64 * (area.max[1] - area.min[1]) as f64;
        if (covered - whole).abs() > whole * 1e-4 {
            return None;
        }
        Some(Self {
            root: Node::from_rects(&rects)?,
            area,
            alive: rects.iter().map(|r| r.zone).collect(),
            active: false,
        })
    }

    /// Whether no zone holds clearly more players than the others.
    pub fn even(&self) -> bool {
        !self.active
    }

    /// The zones that answer. When it changes, the next round returns a map
    /// without the dead ones: their neighbours take over the area.
    fn set_alive(&mut self, alive: &[ZoneId]) -> bool {
        let mut alive = alive.to_vec();
        alive.sort_unstable();
        alive.dedup();
        if alive.is_empty() || alive == self.alive {
            return false;
        }
        self.alive = alive;
        true
    }

    pub fn map(&self) -> Option<ZoneMap> {
        let mut rects = Vec::new();
        self.root.rects(self.area, &self.alive, &mut rects);
        ZoneMap::new(rects).ok()
    }

    fn loads(&self, points: &[[f32; 2]]) -> Vec<(ZoneId, usize)> {
        let mut loads: Vec<(ZoneId, usize)> = self.alive.iter().map(|zone| (*zone, 0)).collect();
        for point in points {
            let zone = self.root.owner(*point, &self.alive);
            if let Ok(i) = loads.binary_search_by_key(&zone, |(zone, _)| *zone) {
                loads[i].1 += 1;
            }
        }
        loads
    }

    /// One round over the players' positions. At most `max_moves` players
    /// change zone in it; the borders go the rest of the way in later rounds.
    /// `share`: whether crowded zones may push their borders (a zone that died
    /// or came back moves them either way).
    pub fn round(&mut self, points: &[[f32; 2]], alive: &[ZoneId], share: bool, max_moves: usize) -> Round {
        let points: Vec<[f32; 2]> = points
            .iter()
            .copied()
            .filter(|p| p[0].is_finite() && p[1].is_finite())
            .collect();
        if self.set_alive(alive) {
            let mut scratch = points.clone();
            self.root = self.root.fitted(self.area, &self.alive, &mut scratch);
            let loads = self.loads(&points);
            return Round {
                average: points.len() / loads.len().max(1),
                loads,
                moves: points.len(),
                map: self.map(),
            };
        }
        let loads = self.loads(&points);
        let average = points.len() / loads.len().max(1);
        let fullest = loads.iter().map(|(_, n)| *n).max().unwrap_or(0);
        let mut round = Round {
            loads,
            average,
            ..Default::default()
        };
        let over = |ratio: f64| fullest as f64 > average as f64 * ratio && fullest > average + START_EXTRA / 2;
        self.active = if self.active {
            over(STOP_RATIO)
        } else {
            over(START_RATIO) && fullest > average + START_EXTRA
        };
        if !share || !self.active {
            return round;
        }
        let mut scratch = points.clone();
        let wanted = self.root.fitted(self.area, &self.alive, &mut scratch);
        if wanted == self.root {
            return round;
        }
        let mut part = 1.0f32;
        for _ in 0..8 {
            let next = self.root.towards(&wanted, part);
            let moves = points
                .iter()
                .filter(|p| next.owner(**p, &self.alive) != self.root.owner(**p, &self.alive))
                .count();
            if moves <= max_moves || part < 0.01 {
                if moves == 0 && part >= 1.0 {
                    // Nobody would change zone: leave the borders alone.
                    return round;
                }
                let before = std::mem::replace(&mut self.root, next);
                match self.map() {
                    Some(map) => {
                        round.moves = moves;
                        round.map = Some(map);
                    }
                    None => self.root = before,
                }
                return round;
            }
            // Moves grow with the distance: aim for the budget, then check again.
            part *= (max_moves as f32 / moves as f32).clamp(0.1, 0.8);
        }
        round
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [ZoneId; 4] = [ZoneId(1), ZoneId(2), ZoneId(3), ZoneId(4)];

    fn grid(split_x: f32, split_y: f32) -> ZoneMap {
        let rect = |zone, min_x, min_y, max_x, max_y| ZoneRect {
            zone: ZoneId(zone),
            min_x,
            min_y,
            max_x,
            max_y,
        };
        ZoneMap::new(vec![
            rect(1, -6000.0, -7000.0, split_x, split_y),
            rect(2, split_x, -7000.0, 6000.0, split_y),
            rect(3, -6000.0, split_y, split_x, 7000.0),
            rect(4, split_x, split_y, 6000.0, 7000.0),
        ])
        .unwrap()
    }

    fn noise(seed: &mut u64) -> f32 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        (*seed % 1_000_000) as f32 / 1_000_000.0
    }

    fn crowd(n: usize, x: f32, y: f32, size: f32, seed: &mut u64) -> Vec<[f32; 2]> {
        (0..n)
            .map(|_| [x + (noise(seed) - 0.5) * size, y + (noise(seed) - 0.5) * size])
            .collect()
    }

    fn settle(borders: &mut Borders, points: &[[f32; 2]], max_moves: usize) -> (usize, usize) {
        let mut rounds = 0;
        let mut worst = 0;
        while rounds < 200 {
            let round = borders.round(points, &borders.alive.clone(), true, max_moves);
            if round.map.is_none() {
                break;
            }
            worst = worst.max(round.moves);
            rounds += 1;
        }
        (rounds, worst)
    }

    #[test]
    fn a_crowd_in_one_corner_is_shared_by_every_zone() {
        let mut seed = 7;
        // 8,000 people on 300 x 300 m, deep inside zone 1, and 400 elsewhere.
        let mut points = crowd(8_000, -3000.0, -3000.0, 300.0, &mut seed);
        points.extend(crowd(400, 0.0, 0.0, 11_000.0, &mut seed));
        let mut borders = Borders::new(&grid(0.0, 0.0)).unwrap();
        assert!(borders.loads(&points)[0].1 > 8_000);
        settle(&mut borders, &points, usize::MAX);
        let loads = borders.loads(&points);
        let average = points.len() / 4;
        for (zone, load) in &loads {
            assert!((*load as f64) < average as f64 * 1.1, "zone {zone}: {loads:?}");
            assert!((*load as f64) > average as f64 * 0.9, "zone {zone}: {loads:?}");
        }
    }

    #[test]
    fn neighbours_stay_in_one_zone() {
        let mut seed = 11;
        let points = crowd(8_000, -3000.0, -3000.0, 300.0, &mut seed);
        let mut borders = Borders::new(&grid(0.0, 0.0)).unwrap();
        settle(&mut borders, &points, usize::MAX);
        // Of the pairs less than 10 m apart, how many are cut?
        let (mut pairs, mut cut) = (0u32, 0u32);
        for (i, a) in points.iter().enumerate().step_by(7) {
            for b in &points[i + 1..] {
                if (a[0] - b[0]).hypot(a[1] - b[1]) < 10.0 {
                    pairs += 1;
                    cut += u32::from(borders.root.owner(*a, &ALL) != borders.root.owner(*b, &ALL));
                }
            }
        }
        let share = f64::from(cut) / f64::from(pairs);
        // Moving players by id cuts 75% of them with four zones.
        assert!(share < 0.05, "{cut} of {pairs} close pairs are cut ({share:.3})");
    }

    #[test]
    fn a_round_moves_at_most_its_budget_and_still_gets_there() {
        let mut seed = 3;
        let points = crowd(20_000, 2500.0, 2500.0, 900.0, &mut seed);
        let mut borders = Borders::new(&grid(0.0, 0.0)).unwrap();
        let (rounds, worst) = settle(&mut borders, &points, 1_500);
        assert!(rounds > 1 && rounds < 60, "{rounds} rounds");
        assert!(worst <= 1_500, "{worst} moves in one round");
        let fullest = borders.loads(&points).iter().map(|(_, n)| *n).max().unwrap();
        assert!(fullest < 5_600, "fullest zone {fullest}");
    }

    #[test]
    fn a_quiet_or_even_world_keeps_its_borders() {
        let mut seed = 5;
        let mut borders = Borders::new(&grid(0.0, 0.0)).unwrap();
        // 40 friends in one zone: no reason to cut the group.
        assert!(borders.round(&crowd(40, -3000.0, -3000.0, 50.0, &mut seed), &ALL, true, 1_000).map.is_none());
        // 20,000 spread over the map.
        assert!(borders.round(&crowd(20_000, 0.0, 0.0, 11_000.0, &mut seed), &ALL, true, 1_000).map.is_none());
        assert!(borders.round(&[], &ALL, true, 1_000).map.is_none());
    }

    #[test]
    fn everybody_on_one_spot_does_not_break_the_map() {
        let points = vec![[100.0f32, 100.0f32]; 5_000];
        let mut borders = Borders::new(&grid(0.0, 0.0)).unwrap();
        for _ in 0..20 {
            if let Some(map) = borders.round(&points, &ALL, true, 2_000).map {
                assert_eq!(map.len(), 4);
                assert!(map.owner_at(100.0, 100.0).is_some());
                for zone in map.zones() {
                    let r = map.rect(zone).unwrap();
                    assert!(r.max_x - r.min_x >= MIN_ZONE_WIDTH - 0.01 && r.max_y - r.min_y >= MIN_ZONE_WIDTH - 0.01);
                }
            }
        }
        // Not-a-number positions are ignored.
        assert!(borders.round(&[[f32::NAN, 1.0], [f32::INFINITY, 2.0]], &ALL, true, 10).map.is_none());
    }

    #[test]
    fn a_dead_zone_is_taken_over_and_gets_its_area_back() {
        let mut seed = 21;
        let mut points = crowd(4_000, 0.0, 0.0, 11_000.0, &mut seed);
        let mut borders = Borders::new(&grid(0.0, 0.0)).unwrap();
        for dead in ALL {
            let left: Vec<ZoneId> = ALL.iter().copied().filter(|zone| *zone != dead).collect();
            // Even with load sharing off.
            let map = borders.round(&points, &left, false, 100).map.expect("a map without the dead zone");
            assert_eq!(map.len(), 3);
            assert!(!map.contains_zone(dead));
            assert!(points.iter().all(|p| map.owner_at(p[0], p[1]).is_some_and(|zone| zone != dead)));
            assert!(borders.round(&points, &left, false, 100).map.is_none(), "nothing more to do");
            let map = borders.round(&points, &ALL, false, 100).map.expect("a map with every zone");
            assert_eq!(map.len(), 4);
            let fullest = borders.loads(&points).iter().map(|(_, n)| *n).max().unwrap();
            assert!(fullest < 1_200, "{fullest}");
        }
        // Two dead at once, and the crowd moves meanwhile.
        borders.round(&points, &[ZoneId(1), ZoneId(4)], true, 100);
        points = crowd(4_000, -5000.0, -6000.0, 300.0, &mut seed);
        for _ in 0..100 {
            borders.round(&points, &[ZoneId(1), ZoneId(4)], true, 1_000);
        }
        assert_eq!(borders.map().unwrap().len(), 2);
        assert_eq!(borders.round(&points, &ALL, true, 100).map.unwrap().len(), 4);
        // Nobody answers: the map stays as it is.
        assert!(borders.round(&points, &[], true, 100).map.is_none() || borders.map().unwrap().len() == 4);
    }

    #[test]
    fn only_straight_cut_maps_move() {
        let rect = |zone, min_x, min_y, max_x, max_y| ZoneRect { zone: ZoneId(zone), min_x, min_y, max_x, max_y };
        assert!(Borders::new(&ZoneMap::new(vec![rect(1, 0.0, 0.0, 1.0, 1.0)]).unwrap()).is_none());
        // A pinwheel: no single line separates it.
        let pinwheel = ZoneMap::new(vec![
            rect(1, 0.0, 0.0, 2.0, 1.0),
            rect(2, 2.0, 0.0, 3.0, 2.0),
            rect(3, 1.0, 2.0, 3.0, 3.0),
            rect(4, 0.0, 1.0, 1.0, 3.0),
            rect(5, 1.0, 1.0, 2.0, 2.0),
        ])
        .unwrap();
        assert!(Borders::new(&pinwheel).is_none());
        // A hole in the map.
        let hole = ZoneMap::new(vec![rect(1, 0.0, 0.0, 1.0, 1.0), rect(2, 5.0, 0.0, 6.0, 1.0)]).unwrap();
        assert!(Borders::new(&hole).is_none());
        // 8 zones, 4 by 2.
        let eight = ZoneMap::new((0..8).map(|i| {
            let (x, y) = ((i % 4) as f32 * 1000.0, (i / 4) as f32 * 1000.0);
            rect(i as u16 + 1, x, y, x + 1000.0, y + 1000.0)
        }).collect()).unwrap();
        let mut borders = Borders::new(&eight).unwrap();
        let mut seed = 9;
        let points = crowd(16_000, 500.0, 500.0, 400.0, &mut seed);
        settle(&mut borders, &points, usize::MAX);
        let fullest = borders.loads(&points).iter().map(|(_, n)| *n).max().unwrap();
        assert!(fullest < 2_300, "fullest of 8 zones: {fullest}");
    }
}
