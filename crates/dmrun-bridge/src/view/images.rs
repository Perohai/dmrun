use super::*;

#[derive(PartialEq)]
pub(super) enum ImageHost {
    None,
    Area(u32),
    Turf(u32),
    Entity(u8, u32),
}

#[derive(PartialEq)]
pub(super) struct TurfImage {
    appearance: u32,
    host: ImageHost,
    visual: Vec<visual::Member>,
}

impl TurfImage {
    fn read(r: &mut Reader<'_>) -> Result<Self> {
        // Stock 516.1689: four-byte appearance, host tag (0=null, 1=obj, 2=mob, 4=area, 7=turf),
        // host reference, and vis_contents member list.
        let appearance = r.id()?;
        let host = match r.byte()? {
            0 => {
                let _ = r.id()?;
                ImageHost::None
            }
            kind @ (1 | 2) => ImageHost::Entity(kind, r.id()?),
            4 => ImageHost::Area(r.id()?),
            7 => ImageHost::Turf(r.id()?),
            _ => return Err("unsupported private image host"),
        };
        let visual = visual::members(r)?;
        r.end()?;
        Ok(Self { appearance, host, visual })
    }

    pub(super) fn appearance(&self) -> u32 {
        self.appearance
    }

    pub(super) fn host_entity(&self) -> Option<(u8, u32)> {
        match self.host {
            ImageHost::Entity(kind, id) => Some((kind, id)),
            _ => None,
        }
    }

    pub(super) fn visual(&self) -> &[visual::Member] {
        &self.visual
    }
}

impl MapView {
    pub(super) fn apply_image(&mut self, kind: u16, r: &mut Reader<'_>) -> Result<()> {
        let handle = r.id()?;
        if kind == 52 {
            r.end()?;
            self.animations.remove(&(13, handle));
            self.dirty |= self.images.remove(&handle).is_some();
            return Ok(());
        }
        let binding = TurfImage::read(r);
        let prev = self.images.get(&handle);
        if kind == 53 && prev.is_none() {
            return binding.map(|_| ());
        }
        if prev.is_none() && self.images.len() >= MAX_ENTITIES {
            return Err("private image cache limit reached");
        }
        // An unsupported retarget hides the old sprite. Keep the membership
        // so a later supported retarget can restore it without another add.
        let (image, result) = match binding {
            Ok(image) => (Some(image), Ok(())),
            Err(err) if prev.is_none() => return Err(err),
            Err(err) => (None, Err(err)),
        };
        if prev != Some(&image) {
            self.dirty = true;
            self.images.insert(handle, image);
        }
        result
    }

    pub(super) fn append_images<'a>(
        &self,
        snap: &mut Snapshot,
        grid: &Grid,
        world: [u16; 2],
        z: u16,
        layers: &mut LayerView<'_, impl FnMut(u32) -> Option<&'a str>>,
    ) {
        let width = u32::from(world[0]);
        let area = width * u32::from(world[1]);
        if area == 0 {
            return;
        }
        let mut overridden = HashSet::new();
        for (&reference, image) in &self.images {
            let Some(image) = image else { continue };
            match image.host {
                ImageHost::None => continue,
                ImageHost::Area(area_id) => {
                    layers.watched.insert(image.appearance);
                    let Some(app) = self.apps.get(&image.appearance) else {
                        continue;
                    };
                    if !app.visible_to(self.see_invisible) {
                        continue;
                    }
                    let [cx, cy] = snap.camera;
                    let [rx, ry] = snap.radius;
                    let mut cached_base: Option<Value> = None;
                    for y in cy.saturating_sub(ry)..=cy.saturating_add(ry).min(world[1] - 1) {
                        for x in cx.saturating_sub(rx)..=cx.saturating_add(rx).min(world[0] - 1) {
                            if grid.index(x, y).and_then(|i| grid.areas[i]) != Some(area_id) {
                                continue;
                            }
                            let turf_ref = u32::from(x) | (u32::from(y) << 16);
                            let turf_host = browser_id(3, z, turf_ref);
                            if !snap.rows.contains_key(&turf_host) {
                                continue;
                            }
                            if app.image_override {
                                overridden.insert(browser_id(7, z, turf_ref));
                            }
                            let id = browser_id(9, (reference & 0xffff) as u16, turf_ref);
                            let sprite = if image.visual.is_empty() {
                                cached_base
                                    .get_or_insert_with(|| {
                                        let mut base = layers.render(image.appearance, app, app.dir);
                                        self.append_animation((13, reference), [0; 2], &mut base, layers);
                                        base
                                    })
                                    .clone()
                            } else {
                                let mut sprite = layers.render(image.appearance, app, app.dir);
                                let placement = visual::Placement {
                                    host: turf_host,
                                    location: Some([x + 1, y + 1]),
                                };
                                self.append_visual(
                                    layers,
                                    &image.visual,
                                    &mut sprite,
                                    &mut Vec::new(),
                                    placement,
                                    &mut snap.visual_picks,
                                );
                                self.append_animation((13, reference), [0; 2], &mut sprite, layers);
                                sprite
                            };
                            snap.insert_row(
                                id,
                                json!([id, x + 1, y + 1, 0u8, "", sprite, 0, turf_host]),
                            );
                        }
                    }
                }
                ImageHost::Turf(turf) => {
                    if turf / area != u32::from(z) {
                        continue;
                    }
                    let cell = turf % area;
                    let (x, y) = ((cell % width) as u16, (cell / width) as u16);
                    let host = browser_id(3, z, u32::from(x) | (u32::from(y) << 16));
                    if !snap.rows.contains_key(&host) {
                        continue;
                    }
                    layers.watched.insert(image.appearance);
                    let Some(app) = self.apps.get(&image.appearance) else {
                        continue;
                    };
                    if !app.visible_to(self.see_invisible) {
                        continue;
                    }
                    if app.image_override {
                        overridden.insert(host);
                    }
                    let id = browser_id(6, 0, reference);
                    let mut sprite = layers.render(image.appearance, app, app.dir);
                    if !image.visual.is_empty() {
                        let placement = visual::Placement {
                            host,
                            location: Some([x + 1, y + 1]),
                        };
                        self.append_visual(
                            layers,
                            &image.visual,
                            &mut sprite,
                            &mut Vec::new(),
                            placement,
                            &mut snap.visual_picks,
                        );
                    }
                    self.append_animation((13, reference), [0; 2], &mut sprite, layers);
                    snap.insert_row(id, json!([id, x + 1, y + 1, 0u8, "", sprite, 0, host]));
                }
                ImageHost::Entity(kind, entity_id) => {
                    let Some(e) = self.entities.get(&(kind, entity_id)) else {
                        continue;
                    };
                    let Some([x, y]) = e.on_map_pos(z, world) else {
                        continue;
                    };
                    let host = browser_id(kind, e.serial, entity_id);
                    if !snap.rows.contains_key(&host) {
                        continue;
                    }
                    // A later type 38 can resolve this image even when the first
                    // snapshot lacks its palette entry.
                    layers.watched.insert(image.appearance);
                    let Some(app) = self.apps.get(&image.appearance) else {
                        continue;
                    };
                    if !app.visible_to(self.see_invisible) {
                        continue;
                    }
                    if app.image_override {
                        overridden.insert(host);
                    }
                    // The browser draws the image at its host and sends clicks to the
                    // host id. Images never become independent click targets.
                    let id = browser_id(6, 0, reference);
                    let mut sprite = layers.render(image.appearance, app, app.dir);
                    if !image.visual.is_empty() {
                        let placement = visual::Placement {
                            host,
                            location: Some([x + 1, y + 1]),
                        };
                        self.append_visual(
                            layers,
                            &image.visual,
                            &mut sprite,
                            &mut Vec::new(),
                            placement,
                            &mut snap.visual_picks,
                        );
                    }
                    self.append_animation((13, reference), [0; 2], &mut sprite, layers);
                    snap.insert_row(id, json!([id, x + 1, y + 1, kind, "", sprite, 0, host]));
                }
            }
        }
        if !overridden.is_empty() {
            for host in &overridden {
                snap.rows.remove(host);
            }
            snap.row_order.retain(|id| !overridden.contains(id));
        }
    }
}
