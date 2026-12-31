//! Ordered edits to one connection's client.screen. The member carries its
//! screen appearance independently of the movable's map appearance.
use super::*;
use std::collections::VecDeque;

struct Member {
    kind: u8, // object/mob kinds as used by MapView and the click encoder
    reference: u32,
    serial: u16,
    appearance: u32,
}

impl Member {
    fn browser_id(&self) -> u64 {
        // An object may occur simultaneously on the map and on the HUD.
        browser_id(self.kind + 3, self.serial, self.reference)
    }
}

#[derive(Default)]
pub(super) struct Membership {
    entries: VecDeque<Member>,
    desynchronized: bool,
}

impl Membership {
    pub(super) fn appearances(&self) -> impl Iterator<Item = u32> + '_ {
        self.entries.iter().map(|m| m.appearance)
    }

    pub(super) fn entities(&self) -> impl Iterator<Item = (u8, u32)> + '_ {
        self.entries.iter().map(|m| (m.kind, m.reference))
    }

    pub(super) fn uses_any(&self, ids: &HashSet<u32>) -> bool {
        self.entries.iter().any(|m| ids.contains(&m.appearance))
    }

    pub(super) fn apply(&mut self, body: &[u8]) -> Result<()> {
        if self.desynchronized {
            return Err("screen list awaits a new session");
        }
        let result = self.edits(body);
        if result.is_err() {
            // Future deletes are positional. After a lost edit the indices
            // cannot safely be correlated with the upstream list.
            self.entries.clear();
            self.desynchronized = true;
        }
        result
    }

    fn edits(&mut self, body: &[u8]) -> Result<()> {
        let mut r = Reader(body);
        while !r.0.is_empty() {
            let op = r.byte()?;
            let end = usize::from(r.word()?);
            let consumed = body.len() - r.0.len();
            let mut record = Reader(
                r.take(
                    end.checked_sub(consumed)
                        .ok_or("invalid screen record end")?,
                )?,
            );
            match op {
                1 => {
                    let start = record.id()? as usize;
                    let count = usize::from(record.word()?);
                    let end = start.checked_add(count).ok_or("invalid screen removal")?;
                    if end > self.entries.len() {
                        return Err("invalid screen removal");
                    }
                    self.entries.drain(start..end);
                }
                2 | 3 => {
                    let kind = match record.byte()? {
                        2 => 1,
                        3 => 2,
                        _ => return Err("unsupported screen member kind"),
                    };
                    let member = Member {
                        kind,
                        reference: record.id()?,
                        serial: record.word()?,
                        appearance: record.id()?,
                    };
                    if op == 2 {
                        if self.entries.len() >= MAX_ENTITIES {
                            return Err("screen list limit reached");
                        }
                        self.entries.push_back(member);
                    } else {
                        let mut found = false;
                        for entry in &mut self.entries {
                            if (entry.kind, entry.reference, entry.serial)
                                == (member.kind, member.reference, member.serial)
                            {
                                entry.appearance = member.appearance;
                                found = true;
                            }
                        }
                        if !found {
                            return Err("screen appearance update has no member");
                        }
                    }
                }
                _ => return Err("unsupported screen list edit"),
            }
            record.end()?;
        }
        Ok(())
    }
}

impl MapView {
    fn screen_binding(&self, member: &Member) -> Option<(&Entity, &Appearance)> {
        let entity = self.entities.get(&(member.kind, member.reference))?;
        let app = self.apps.get(&member.appearance)?;
        (entity.serial == member.serial
            && entity.app.is_some()
            && app.visible_to(self.see_invisible)
            && (!app.screen_loc.is_empty() || app.appearance_flags & 128 != 0))
            .then_some((entity, app))
    }

    pub(super) fn append_screen<'a>(
        &self,
        snap: &mut Snapshot,
        layers: &mut LayerView<'_, impl FnMut(u32) -> Option<&'a str>>,
    ) {
        for member in &self.screen.entries {
            let Some((entity, app)) = self.screen_binding(member) else {
                continue;
            };
            let id = member.browser_id();
            if snap.screen.contains_key(&id) {
                continue;
            }
            let mut sprite = layers.render(member.appearance, app, entity.dir.unwrap_or(app.dir));
            entity.place_sprite(app, &mut sprite);
            entity.append_particles(&mut sprite, &mut layers.icon);
            let placement = visual::Placement { host: id, location: None };
            self.append_visual(layers, &entity.visual, &mut sprite, &mut vec![visual::Member::Entity(member.kind, member.reference)], placement, &mut snap.visual_picks);
            self.append_animation((member.kind + 1, member.reference), entity.step, &mut sprite, layers);
            snap.screen
                .insert(id, json!([id, app.screen_loc, app.name, sprite]));
            snap.screen_order.push(id);
        }
    }

    pub(in crate::bridge) fn pick_at(&self, id: u64, screen_loc: Option<&str>) -> Option<Target> {
        if let Some(target) = self.pick(id) {
            return Some(target);
        }
        let snapshot = self.last.as_ref()?;
        if let Some(pick) = snapshot.visual_picks.entries.get(&id) {
            let [x, y] = match pick.location {
                Some(location) => location,
                None => match screen_loc {
                    Some(sl) => self.screen_coordinates(snapshot, sl)?,
                    None => self.fallback_screen_coordinates(snapshot, None)?,
                },
            };
            return Some(Target { kind: pick.kind, reference: pick.reference, x, y });
        }
        let row = snapshot.screen.get(&id)?;
        let member = self.screen.entries.iter().find(|m| m.browser_id() == id)?;
        let (_, app) = self.screen_binding(member)?;
        if row[3]["m"] == 0 || app.mouse == 0 {
            return None;
        }
        let [x, y] = match screen_loc {
            Some(sl) => self.screen_coordinates(snapshot, sl)?,
            None => self.fallback_screen_coordinates(snapshot, Some(&app.screen_loc))?,
        };
        Some(Target { kind: member.kind, reference: member.reference, x, y })
    }

    fn screen_coordinates(&self, snapshot: &Snapshot, screen_loc: &str) -> Option<[u16; 2]> {
        let (col, line) = screen_loc.split_once(',')?;
        let geo = self.geometry?;
        let icon_size = self.icon_size();
        let world_coord = |axis: usize, part: &str| {
            let (tile, pixel) = match part.split_once(':') {
                Some((t, p)) => (t.parse::<u16>().ok()?, p.parse::<u16>().ok()?),
                None => (part.parse::<u16>().ok()?, 1),
            };
            let radius = snapshot.radius[axis];
            if !(1..=2 * radius + 1).contains(&tile) || !(1..=icon_size[axis]).contains(&pixel) {
                return None;
            }
            let max = i32::from(geo.world[axis]);
            if max <= 0 {
                return None;
            }
            let coord = i32::from(snapshot.camera[axis]) + i32::from(tile) - i32::from(radius);
            Some(coord.clamp(1, max) as u16)
        };
        Some([world_coord(0, col)?, world_coord(1, line)?])
    }

    /// Fallback 1-based turf location for HUD clicks that omit an explicit `"sl"`
    /// field: derive from the HUD atom's numeric `screen_loc` (e.g. `"1,1"`) when
    /// possible, otherwise use the camera's own tile clamped to world bounds.
    fn fallback_screen_coordinates(
        &self,
        snapshot: &Snapshot,
        app_screen_loc: Option<&str>,
    ) -> Option<[u16; 2]> {
        if let Some(sl) = app_screen_loc {
            if let Some(coords) = self.screen_coordinates(snapshot, sl.trim()) {
                return Some(coords);
            }
        }
        let max = self.geometry.map(|g| g.world).unwrap_or([u16::MAX, u16::MAX]);
        if max[0] == 0 || max[1] == 0 {
            return None;
        }
        Some([
            (i32::from(snapshot.camera[0]) + 1).clamp(1, i32::from(max[0])) as u16,
            (i32::from(snapshot.camera[1]) + 1).clamp(1, i32::from(max[1])) as u16,
        ])
    }
}

#[cfg(test)]
#[path = "screen_tests.rs"]
mod tests;
