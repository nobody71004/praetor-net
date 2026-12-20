//! Zone identity helpers for a sharded pnet world.
//!
//! Every zone gets a small non-zero id. Entities spawned in a zone carry that
//! zone in their id, so ids stay unique when a player or vehicle moves to
//! another zone. The id is an origin tag only: it does not say where the
//! entity is now. Routing always uses the gateway's live owner table.
//!
//! Zone 0 is the legacy single-server mode and keeps the old sequential ids.

use serde::{Deserialize, Serialize};

/// Zone id 0 is reserved for the legacy single-server world.
pub const LEGACY_ZONE: u16 = 0;
/// Highest zone id that fits both the player/vehicle and NPC id layouts.
pub const MAX_ZONE_ID: u16 = 0x0FFF;
/// Local part of a tagged NPC id (20 bits).
const NPC_LOCAL_MASK: u32 = 0x000F_FFFF;

/// A zone in one logical open-world map.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ZoneId(pub u16);

impl ZoneId {
    pub fn new(value: u16) -> Self {
        Self(value)
    }
}

impl std::fmt::Display for ZoneId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// Tag a local player or vehicle counter with its origin zone.
///
/// Zone 0 returns the local value unchanged, so the legacy server keeps ids
/// 1, 2, 3, ...
pub fn entity_id(zone: ZoneId, local: u32) -> u64 {
    if zone.0 == LEGACY_ZONE {
        local as u64
    } else {
        ((zone.0 as u64) << 32) | local as u64
    }
}

/// Tag a local NPC counter with its origin zone. Zone 0 keeps the old ids.
pub fn npc_id(zone: ZoneId, local: u32) -> u32 {
    if zone.0 == LEGACY_ZONE {
        local
    } else {
        ((zone.0 as u32) << 20) | (local & NPC_LOCAL_MASK)
    }
}

/// Origin zone of a tagged player/vehicle id. For legacy ids this is zone 0.
pub fn origin_zone_entity(id: u64) -> ZoneId {
    if id >> 32 == 0 {
        ZoneId(LEGACY_ZONE)
    } else {
        ZoneId((id >> 32) as u16)
    }
}

/// Origin zone of a tagged NPC id.
pub fn origin_zone_npc(id: u32) -> ZoneId {
    ZoneId((id >> 20) as u16)
}

/// Local part of a tagged player/vehicle id.
pub fn local_entity_id(id: u64) -> u32 {
    if id >> 32 == 0 {
        id as u32
    } else {
        (id & 0xFFFF_FFFF) as u32
    }
}

/// Local part of a tagged NPC id.
pub fn local_npc_id(id: u32) -> u32 {
    if id >> 20 == 0 {
        id
    } else {
        id & NPC_LOCAL_MASK
    }
}

/// A rectangular zone on the horizontal (x, y) plane, in metres.
/// The lower bound is inclusive and the upper bound is exclusive.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ZoneRect {
    pub zone: ZoneId,
    pub min_x: f32,
    pub min_y: f32,
    pub max_x: f32,
    pub max_y: f32,
}

impl ZoneRect {
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x.is_finite()
            && y.is_finite()
            && x >= self.min_x
            && x < self.max_x
            && y >= self.min_y
            && y < self.max_y
    }

    fn validate(&self) -> Result<(), String> {
        if self.zone.0 == LEGACY_ZONE || self.zone.0 > MAX_ZONE_ID {
            return Err(format!(
                "zone id {} is out of range 1..={MAX_ZONE_ID}",
                self.zone.0
            ));
        }
        if ![self.min_x, self.min_y, self.max_x, self.max_y]
            .iter()
            .all(|v| v.is_finite())
        {
            return Err(format!("zone {} rectangle is not finite", self.zone));
        }
        if self.max_x <= self.min_x || self.max_y <= self.min_y {
            return Err(format!("zone {} rectangle has no area", self.zone));
        }
        Ok(())
    }

    fn overlaps(&self, other: &ZoneRect) -> bool {
        self.min_x < other.max_x
            && other.min_x < self.max_x
            && self.min_y < other.max_y
            && other.min_y < self.max_y
    }
}

/// Non-overlapping zone rectangles that cover the playable map.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ZoneMap {
    rects: Vec<ZoneRect>,
}

impl ZoneMap {
    pub fn new(mut rects: Vec<ZoneRect>) -> Result<Self, String> {
        if rects.is_empty() {
            return Err("zone map needs at least one zone".into());
        }
        rects.sort_by_key(|rect| rect.zone);
        for rect in &rects {
            rect.validate()?;
        }
        for pair in rects.windows(2) {
            if pair[0].zone == pair[1].zone {
                return Err(format!("zone {} appears more than once", pair[0].zone));
            }
        }
        for (index, left) in rects.iter().enumerate() {
            for right in &rects[index + 1..] {
                if left.overlaps(right) {
                    return Err(format!(
                        "zones {} and {} overlap",
                        left.zone, right.zone
                    ));
                }
            }
        }
        Ok(Self { rects })
    }

    pub fn rect(&self, zone: ZoneId) -> Option<&ZoneRect> {
        self.rects.iter().find(|rect| rect.zone == zone)
    }

    pub fn zones(&self) -> impl Iterator<Item = ZoneId> + '_ {
        self.rects.iter().map(|rect| rect.zone)
    }

    pub fn contains_zone(&self, zone: ZoneId) -> bool {
        self.rect(zone).is_some()
    }

    /// Zone that owns this position, or `None` when outside the map.
    pub fn owner_at(&self, x: f32, y: f32) -> Option<ZoneId> {
        self.rects
            .iter()
            .find(|rect| rect.contains(x, y))
            .map(|rect| rect.zone)
    }

    pub fn len(&self) -> usize {
        self.rects.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rects.is_empty()
    }
}

/// Parse one `ID=MINX,MINY,MAXX,MAXY` zone rectangle spec.
pub fn parse_rect_spec(spec: &str) -> Result<ZoneRect, String> {
    let (id, bounds) = spec
        .split_once('=')
        .ok_or_else(|| format!("zone rect '{spec}' must be ID=MINX,MINY,MAXX,MAXY"))?;
    let zone: u16 = id
        .trim()
        .parse()
        .map_err(|_| format!("zone id '{id}' is not a number"))?;
    let parts: Vec<&str> = bounds.split(',').collect();
    if parts.len() != 4 {
        return Err(format!(
            "zone rect '{spec}' must have four numbers MINX,MINY,MAXX,MAXY"
        ));
    }
    let parse = |text: &str| -> Result<f32, String> {
        text.trim()
            .parse::<f32>()
            .map_err(|_| format!("zone rect '{spec}' has an invalid number '{text}'"))
    };
    let rect = ZoneRect {
        zone: ZoneId(zone),
        min_x: parse(parts[0])?,
        min_y: parse(parts[1])?,
        max_x: parse(parts[2])?,
        max_y: parse(parts[3])?,
    };
    rect.validate()?;
    Ok(rect)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_zone_keeps_sequential_ids() {
        assert_eq!(entity_id(ZoneId(0), 7), 7);
        assert_eq!(npc_id(ZoneId(0), 7), 7);
        assert_eq!(origin_zone_entity(7), ZoneId(0));
        assert_eq!(origin_zone_npc(7), ZoneId(0));
        assert_eq!(local_entity_id(7), 7);
        assert_eq!(local_npc_id(7), 7);
    }

    #[test]
    fn zone_tags_keep_ids_unique() {
        let a = entity_id(ZoneId(1), 1);
        let b = entity_id(ZoneId(2), 1);
        assert_ne!(a, b);
        assert_eq!(origin_zone_entity(a), ZoneId(1));
        assert_eq!(origin_zone_entity(b), ZoneId(2));
        assert_eq!(local_entity_id(a), 1);
        assert_eq!(local_entity_id(b), 1);

        let na = npc_id(ZoneId(1), 1);
        let nb = npc_id(ZoneId(2), 1);
        assert_ne!(na, nb);
        assert_eq!(origin_zone_npc(na), ZoneId(1));
        assert_eq!(origin_zone_npc(nb), ZoneId(2));
        assert_eq!(local_npc_id(na), 1);
        assert_eq!(local_npc_id(nb), 1);
        assert_eq!(npc_id(ZoneId(MAX_ZONE_ID), 1) >> 20, MAX_ZONE_ID as u32);
    }

    #[test]
    fn zone_map_finds_owner_and_rejects_bad_maps() {
        let map = ZoneMap::new(vec![
            parse_rect_spec("1=-100,-100,100,100").unwrap(),
            parse_rect_spec("2=100,-100,300,100").unwrap(),
        ])
        .unwrap();
        assert_eq!(map.owner_at(-100.0, -100.0), Some(ZoneId(1)));
        assert_eq!(map.owner_at(99.99, 0.0), Some(ZoneId(1)));
        assert_eq!(map.owner_at(100.0, 0.0), Some(ZoneId(2)));
        assert_eq!(map.owner_at(-100.01, 0.0), None);
        assert_eq!(map.owner_at(f32::NAN, 0.0), None);

        assert!(ZoneMap::new(vec![]).is_err());
        assert!(parse_rect_spec("0=0,0,1,1").is_err());
        assert!(parse_rect_spec("1=10,0,10,10").is_err());
        assert!(ZoneMap::new(vec![parse_rect_spec("1=0,0,10,10").unwrap()]).is_ok());
        assert!(parse_rect_spec("1=0,0,10").is_err());
        assert!(parse_rect_spec("x=0,0,1,1").is_err());
        assert!(ZoneMap::new(vec![
            parse_rect_spec("1=0,0,100,100").unwrap(),
            parse_rect_spec("2=50,50,150,150").unwrap(),
        ])
        .is_err());
    }
}
