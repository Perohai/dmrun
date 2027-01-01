use super::*;
use dmrun_protocol::byond_media::{decode_animate, AnimatePacket};

pub(super) struct Animation {
    received: f32,
    packet: AnimatePacket,
}

impl Animation {
    pub(super) fn appearances(&self) -> impl Iterator<Item = u32> + '_ {
        self.packet.steps.iter().flat_map(|step| [step.from_app, step.to_app])
    }

    pub(super) fn uses_any(&self, ids: &HashSet<u32>) -> bool {
        self.packet
            .steps
            .iter()
            .any(|step| ids.contains(&step.from_app) || ids.contains(&step.to_app))
    }
}

impl MapView {
    pub(super) fn apply_animation(&mut self, body: &[u8]) -> Result<()> {
        let packet = decode_animate(body).ok_or("unsupported animate frame")?;
        if !matches!(packet.atom_kind, 1..=3 | 13) {
            return Err("unsupported animation target");
        }
        let key = (packet.atom_kind, packet.atom_id);
        let received = self.time_ds();
        if packet.active == 1 && !packet.steps.is_empty() {
            if self.animations.len() >= MAX_ENTITIES && !self.animations.contains_key(&key) {
                return Err("native animation cache limit reached");
            }
            self.animations.insert(key, Animation { received, packet });
        } else {
            self.animations.remove(&key);
        }
        self.dirty = true;
        Ok(())
    }

    pub(super) fn append_animation<'a>(
        &self,
        key: (u8, u32),
        offset: [i16; 2],
        sprite: &mut Value,
        layers: &mut LayerView<'_, impl FnMut(u32) -> Option<&'a str>>,
    ) {
        let Some(animation) = self.animations.get(&key) else {
            return;
        };
        let bytes = animation.packet.steps.len() * 1024;
        if bytes > layers.bytes {
            return;
        }
        layers.bytes -= bytes;
        let mut tracks = Vec::new();
        let mut steps = Vec::new();
        let mut loops = 1;
        let mut mode = "base";
        let mut start = animation.received + animation.packet.elapsed_ds;
        let mut final_values = serde_json::Map::new();
        for (index, step) in animation.packet.steps.iter().enumerate() {
            layers.watched.extend([step.from_app, step.to_app]);
            let (Some(from), Some(to)) =
                (self.apps.get(&step.from_app), self.apps.get(&step.to_app))
            else {
                return;
            };
            if !from.visible_to(self.see_invisible) || !to.visible_to(self.see_invisible) {
                return;
            }
            let parallel = step.flags & 4 != 0;
            let extension_start = step
                .step_ext
                .filter(|&(flags, _)| flags & 0x4000 != 0)
                .map(|(_, time)| time);
            if index == 0 || parallel || extension_start.is_some() && step.chain_target.is_some() {
                if !steps.is_empty() {
                    tracks.push(json!({ "s": start, "l": loops, "st": std::mem::take(&mut steps), "mode": mode }));
                }
                let offset = if index == 0 {
                    animation.packet.elapsed_ds
                } else {
                    0.0
                };
                start =
                    animation.received + step.start_offset_ds.or(extension_start).unwrap_or(offset);
                mode = if index == 0 {
                    "base"
                } else if parallel {
                    "parallel"
                } else {
                    "replace"
                };
                loops = step.loops;
            }
            let values = changes(from, to, offset, &mut layers.icon);
            for (key, _, end) in &values {
                final_values.insert((*key).to_string(), end.clone());
            }
            steps.push(json!({ "t": step.duration_ds.max(0.0), "e": step.easing, "f": step.flags, "v": values }));
        }
        tracks.push(json!({ "s": start, "l": loops, "st": steps, "mode": mode }));
        if let Some(slice) = &animation.packet.slice {
            let original_start =
                animation.received + animation.packet.steps[0].start_offset_ds.unwrap_or(0.0);
            sprite["as"] = json!({ "start": animation.received, "phase": original_start + slice.offset_ds,
                "duration": slice.duration_ds, "loops": slice.loops });
        }
        sprite.as_object_mut().unwrap().extend(final_values);
        sprite["an"] = Value::Array(tracks);
    }
}

fn changes<'a>(
    from: &Appearance,
    to: &Appearance,
    step: [i16; 2],
    icon: &mut impl FnMut(u32) -> Option<&'a str>,
) -> Vec<(&'static str, Value, Value)> {
    let mut out = Vec::with_capacity(4);
    if from.slot != to.slot {
        let a = icon(from.slot).unwrap_or_default();
        let b = icon(to.slot).unwrap_or_default();
        if a != b {
            out.push(("i", json!(a), json!(b)));
        }
    }
    if from.state != to.state {
        out.push(("s", json!(from.state), json!(to.state)));
    }
    if from.dir != to.dir {
        out.push(("d", json!(from.dir), json!(to.dir)));
    }
    if from.maptext != to.maptext {
        out.push(("mt", json!(from.maptext), json!(to.maptext)));
    }
    if from.maptext_size[0] != to.maptext_size[0] {
        out.push(("mw", json!(from.maptext_size[0]), json!(to.maptext_size[0])));
    }
    if from.maptext_size[1] != to.maptext_size[1] {
        out.push(("mh", json!(from.maptext_size[1]), json!(to.maptext_size[1])));
    }
    if from.maptext_pos[0] != to.maptext_pos[0] {
        out.push(("mx", json!(from.maptext_pos[0]), json!(to.maptext_pos[0])));
    }
    if from.maptext_pos[1] != to.maptext_pos[1] {
        out.push(("my", json!(from.maptext_pos[1]), json!(to.maptext_pos[1])));
    }
    for (idx, field) in ["x", "y", "w", "z"].into_iter().enumerate() {
        if from.offset[idx] != to.offset[idx] {
            let s = i32::from(*step.get(idx).unwrap_or(&0));
            out.push((
                field,
                json!(i32::from(from.offset[idx]) + s),
                json!(i32::from(to.offset[idx]) + s),
            ));
        }
    }
    if from.rgba[3] != to.rgba[3] {
        out.push(("a", json!(from.rgba[3]), json!(to.rgba[3])));
    }
    let color_same = match (&from.matrix, &to.matrix) {
        (Some(a), Some(b)) => a == b,
        (None, None) => from.rgba[..3] == to.rgba[..3],
        _ => false,
    };
    if !color_same {
        let color = |app: &Appearance| {
            if let Some(matrix) = &app.matrix {
                json!(matrix)
            } else {
                let [r, g, b, _] = app.rgba;
                json!(format!("#{r:02x}{g:02x}{b:02x}"))
            }
        };
        let a = color(from);
        let b = color(to);
        if a != b {
            out.push(("c", a, b));
        }
    }
    if from.layer != to.layer {
        let a = json!(from.layer);
        let b = json!(to.layer);
        if a != b {
            out.push(("l", a, b));
        }
    }
    let identity = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0];
    let tr_from = from.transform.unwrap_or(identity);
    let tr_to = to.transform.unwrap_or(identity);
    if tr_from != tr_to {
        out.push(("tr", json!(tr_from), json!(tr_to)));
    }
    out
}
