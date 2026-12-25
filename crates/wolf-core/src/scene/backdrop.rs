use crate::arithmetic::{DatabaseAddress, DatabaseKind, WolfInteger};
use crate::render_scene::{BlendMode, DrawQuad, QuadGeometry, RenderLayer, TextureRef, UvRect};
use crate::world::{DatabaseValue, WorldState};
use serde::{Deserialize, Serialize};

const fn default_parallax_none() -> i32 {
    -1
}

fn default_fog_none() -> i32 {
    -1
}

fn default_fog_opacity() -> i32 {
    255
}

fn normalize_fog_path(raw: &str) -> String {
    raw.trim().replace('\\', "/")
}

fn resolve_fog_image_dimensions_result(
    raw_path: &str,
    dimensions: &mut impl FnMut(&str) -> Result<[u32; 2], String>,
) -> Result<(String, [u32; 2]), String> {
    if raw_path.is_empty() {
        return Err(String::new());
    }
    let first_err = match dimensions(raw_path) {
        Ok(dims) => return Ok((raw_path.to_owned(), dims)),
        Err(err) => err,
    };
    let stripped = if raw_path
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("data/"))
    {
        let s = &raw_path[5..];
        if let Ok(dims) = dimensions(s) {
            return Ok((s.to_owned(), dims));
        }
        s
    } else {
        raw_path
    };
    if !stripped
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("picture/"))
    {
        let prefixed = format!("Picture/{stripped}");
        if let Ok(dims) = dimensions(&prefixed) {
            return Ok((prefixed, dims));
        }
    }
    Err(first_err)
}

/// Resolves a fog image path against `dimensions`, trying the normalized path directly first,
/// then stripping a leading `Data/` prefix (case-insensitive), then prepending `Picture/` when
/// not already under `Picture/`.
pub fn resolve_fog_image_dimensions(
    raw_path: &str,
    dimensions: &mut impl FnMut(&str) -> Result<[u32; 2], String>,
) -> Option<(String, [u32; 2])> {
    resolve_fog_image_dimensions_result(raw_path, dimensions).ok()
}

/// Native WOLF RPG Editor map parallax background (`遠景`, `imouto_game.exe` `0x4c85c0`,
/// `0x4c9100..0x4c92aa`, `0x4c7d60..0x4c81cf`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapParallaxState {
    /// Active parallax image path (empty = parallax disabled).
    #[serde(default)]
    pub path: String,
    /// Horizontal auto-scroll speed in 1/8-pixel units per tick (`Sys[67]`).
    #[serde(default)]
    pub scroll_x: i32,
    /// Vertical auto-scroll speed in 1/8-pixel units per tick (`Sys[68]`).
    #[serde(default)]
    pub scroll_y: i32,
    /// Camera-sync divisor (`0` = fixed to viewport, `1` = 1:1 with map camera, `2` = half-speed).
    #[serde(default)]
    pub map_sync: i32,
    /// Horizontal 1/8-pixel scroll accumulator.
    #[serde(default)]
    pub acc_x: i64,
    /// Vertical 1/8-pixel scroll accumulator.
    #[serde(default)]
    pub acc_y: i64,
    /// Last parallax ID synced with `Sys[66]` (`-1` none, `-3` inline, `>= 0` `SysDB[13]` row).
    #[serde(default = "default_parallax_none")]
    pub parallax_id: i32,
    /// Last synced `SysStr[30]` (`遠景の画像ﾌｧｲﾙ名`) value to detect runtime script overrides.
    #[serde(default)]
    pub last_sys_str30: String,
    /// Cached image dimensions `[width, height]` (0 = unresolved).
    #[serde(default)]
    pub image_size: [u32; 2],
}

impl Default for MapParallaxState {
    fn default() -> Self {
        Self {
            path: String::new(),
            scroll_x: 0,
            scroll_y: 0,
            map_sync: 0,
            acc_x: 0,
            acc_y: 0,
            parallax_id: -1,
            last_sys_str30: String::new(),
            image_size: [0, 0],
        }
    }
}

impl MapParallaxState {
    /// Loads map parallax configuration for `map_id` from `SysDB[0]` (field 4 = `ints[3]`
    /// `遠景番号`, field 7 = `strs[3]` inline spec) and `SysDB[13]` (`遠景` table), matching
    /// `imouto_game.exe` `0x4c85c0`.
    pub fn load_for_map(map_id: u32, world: &WorldState, prev: Option<&Self>) -> Self {
        let raw_id = world
            .databases
            .read_value(DatabaseAddress {
                kind: DatabaseKind::System,
                type_id: 0,
                row: map_id as usize,
                field: 4,
            })
            .ok()
            .and_then(|v| match v {
                DatabaseValue::Number(n) => Some(n),
                DatabaseValue::Text(_) => None,
            })
            .unwrap_or(-1);

        match raw_id {
            -2 => prev.cloned().unwrap_or_default(),
            -1 => Self::default(),
            -3 => {
                let raw_spec = world
                    .databases
                    .read_value(DatabaseAddress {
                        kind: DatabaseKind::System,
                        type_id: 0,
                        row: map_id as usize,
                        field: 7,
                    })
                    .ok()
                    .map_or_else(Default::default, DatabaseValue::into_text);
                let mut lines = raw_spec.split('\n').map(|l| l.trim_end_matches('\r'));
                let path = lines.next().unwrap_or("").trim().replace('\\', "/");
                let scroll_x = lines
                    .next()
                    .and_then(|s| WolfInteger::parse_native_integer(s).ok())
                    .unwrap_or(0);
                let scroll_y = lines
                    .next()
                    .and_then(|s| WolfInteger::parse_native_integer(s).ok())
                    .unwrap_or(0);
                let map_sync = lines
                    .next()
                    .and_then(|s| WolfInteger::parse_native_integer(s).ok())
                    .unwrap_or(0);
                Self {
                    path,
                    scroll_x,
                    scroll_y,
                    map_sync,
                    acc_x: 0,
                    acc_y: 0,
                    parallax_id: -3,
                    last_sys_str30: String::new(),
                    image_size: [0, 0],
                }
            }
            id if id >= 0 => Self::from_sysdb13_row(world, id),
            _ => Self::default(),
        }
    }

    fn from_sysdb13_row(world: &WorldState, row_id: i32) -> Self {
        let row = row_id as usize;
        let path = world
            .databases
            .read_value(DatabaseAddress {
                kind: DatabaseKind::System,
                type_id: 13,
                row,
                field: 0,
            })
            .ok()
            .map_or_else(Default::default, DatabaseValue::into_text)
            .trim()
            .replace('\\', "/");
        let read_int = |field: usize| -> i32 {
            world
                .databases
                .read_value(DatabaseAddress {
                    kind: DatabaseKind::System,
                    type_id: 13,
                    row,
                    field,
                })
                .ok()
                .and_then(|v| match v {
                    DatabaseValue::Number(n) => Some(n),
                    DatabaseValue::Text(_) => None,
                })
                .unwrap_or(0)
        };
        Self {
            path,
            scroll_x: read_int(1),
            scroll_y: read_int(2),
            map_sync: read_int(3),
            acc_x: 0,
            acc_y: 0,
            parallax_id: row_id,
            last_sys_str30: String::new(),
            image_size: [0, 0],
        }
    }

    /// Writes active parallax settings to WOLF system slots `Sys[66..=68]` and `SysStr[30]`
    /// (`遠景の画像ﾌｧｲﾙ名`, `imouto_game.exe` `0x44047a` `case 10`).
    pub fn sync_to_world(&mut self, world: &mut WorldState) {
        world.systems.set_number(66, self.parallax_id);
        world.systems.set_number(67, self.scroll_x);
        world.systems.set_number(68, self.scroll_y);
        let _ = world.systems.set_string(30, self.path.clone());
        self.last_sys_str30.clone_from(&self.path);
    }

    /// Applies a direct runtime write to `SysS[30]` (`遠景の画像ﾌｧｲﾙ名`), supporting both
    /// 1-line (`"path"`) and newline-delimited 2/3/4-line specs (`"path\nscroll_x\nscroll_y\nmap_sync"`),
    /// and keeping `Sys[66]` (`-1` when cleared, `-2` when custom) linked to `SysS[30]` like fog.
    fn apply_inline_spec(&mut self, raw: &str, world: &mut WorldState) {
        let mut lines = raw.split('\n').map(|l| l.trim_end_matches('\r'));
        let path = normalize_fog_path(lines.next().unwrap_or(""));
        let _ = world.systems.set_string(30, path.clone());
        self.last_sys_str30.clone_from(&path);
        self.acc_x = 0;
        self.acc_y = 0;
        self.image_size = [0, 0];
        if path.is_empty() {
            self.path.clear();
            self.parallax_id = -1;
            world.systems.set_number(66, -1);
            return;
        }
        self.path = path;
        if let Some(sx_str) = lines.next() {
            let sx = WolfInteger::parse_native_integer(sx_str.trim()).unwrap_or(0);
            self.scroll_x = sx;
            world.systems.set_number(67, sx);
        }
        if let Some(sy_str) = lines.next() {
            let sy = WolfInteger::parse_native_integer(sy_str.trim()).unwrap_or(0);
            self.scroll_y = sy;
            world.systems.set_number(68, sy);
        }
        if let Some(sync_str) = lines.next() {
            let sync = WolfInteger::parse_native_integer(sync_str.trim())
                .unwrap_or(0)
                .clamp(-999, 999);
            self.map_sync = sync;
        }
        self.parallax_id = -2;
        world.systems.set_number(66, -2);
    }

    /// Reconciles runtime script changes to `Sys[66..=68]` and `SysStr[30]`.
    pub fn sync_from_world(&mut self, world: &mut WorldState) {
        let sys66 = world.systems.number(66);
        let sys_str30 = world.systems.string(30).to_owned();
        if sys66 != self.parallax_id {
            if sys66 == -1 {
                *self = Self::default();
                self.sync_to_world(world);
                return;
            } else if sys66 >= 0 {
                *self = Self::from_sysdb13_row(world, sys66);
                self.sync_to_world(world);
                return;
            } else if sys66 == -2 {
                if sys_str30 != self.last_sys_str30 {
                    self.apply_inline_spec(&sys_str30, world);
                } else {
                    self.path = normalize_fog_path(&sys_str30);
                    self.acc_x = 0;
                    self.acc_y = 0;
                    self.image_size = [0, 0];
                    self.parallax_id = -2;
                    let _ = world.systems.set_string(30, self.path.clone());
                    self.last_sys_str30.clone_from(&self.path);
                }
            } else {
                self.path.clear();
                self.acc_x = 0;
                self.acc_y = 0;
                self.image_size = [0, 0];
                self.parallax_id = sys66;
            }
        } else if sys_str30 != self.last_sys_str30 {
            self.apply_inline_spec(&sys_str30, world);
        }
        self.scroll_x = world.systems.number(67);
        self.scroll_y = world.systems.number(68);
    }

    /// Advances the 1/8-pixel scroll accumulators by 1 tick (`imouto_game.exe` `0x4c9100`).
    pub fn tick(&mut self) {
        if self.path.is_empty() {
            return;
        }
        self.acc_x = self.acc_x.wrapping_add(i64::from(self.scroll_x));
        self.acc_y = self.acc_y.wrapping_add(i64::from(self.scroll_y));
        if self.image_size[0] > 0 {
            let period_x = i64::from(self.image_size[0]) * 8;
            self.acc_x = self.acc_x.rem_euclid(period_x);
        }
        if self.image_size[1] > 0 {
            let period_y = i64::from(self.image_size[1]) * 8;
            self.acc_y = self.acc_y.rem_euclid(period_y);
        }
    }

    /// Emits seamlessly tiled [`DrawQuad`]s on [`RenderLayer::MapParallax`] across `viewport`
    /// (`imouto_game.exe` `0x4c7d60..0x4c81cf`).
    pub fn emit_quads(
        &self,
        viewport: [u32; 2],
        camera_px: [i32; 2],
        dimensions: &mut impl FnMut(&str) -> Result<[u32; 2], String>,
        out: &mut Vec<DrawQuad>,
    ) {
        let _ = self.emit_quads_checked(viewport, camera_px, dimensions, out);
    }

    /// Same as [`Self::emit_quads`], returning `Some(err)` only if all candidate paths failed.
    pub(crate) fn emit_quads_checked(
        &self,
        viewport: [u32; 2],
        camera_px: [i32; 2],
        dimensions: &mut impl FnMut(&str) -> Result<[u32; 2], String>,
        out: &mut Vec<DrawQuad>,
    ) -> Option<String> {
        if self.path.is_empty() || viewport[0] == 0 || viewport[1] == 0 {
            return None;
        }
        let (resolved_path, dims) = match dimensions(&self.path) {
            Ok(d) => (self.path.as_str(), d),
            Err(first_err) => {
                if self
                    .path
                    .get(..5)
                    .is_some_and(|p| p.eq_ignore_ascii_case("data/"))
                    && let Ok(d) = dimensions(&self.path[5..])
                {
                    (&self.path[5..], d)
                } else {
                    return Some(first_err);
                }
            }
        };
        let [img_w, img_h] = dims;
        if img_w == 0 || img_h == 0 {
            return None;
        }
        if img_w == 1 && img_h == 1 {
            out.push(DrawQuad {
                layer: RenderLayer::MapParallax,
                texture: TextureRef::ImagePath(resolved_path.to_owned()),
                uv: UvRect::FULL,
                geometry: QuadGeometry::Rect {
                    x: 0.0,
                    y: 0.0,
                    width: viewport[0] as f32,
                    height: viewport[1] as f32,
                },
                rotation: 0.0,
                opacity: 255,
                rgb_tint: [0, 0, 0],
                blend: BlendMode::Normal,
                masked: false,
            });
            return None;
        }
        let period_x = i64::from(img_w) * 8;
        let period_y = i64::from(img_h) * 8;
        let cam_x = if self.map_sync != 0 {
            (-i64::from(camera_px[0]) * 8) / i64::from(self.map_sync)
        } else {
            0
        };
        let cam_y = if self.map_sync != 0 {
            (-i64::from(camera_px[1]) * 8) / i64::from(self.map_sync)
        } else {
            0
        };
        let px_off_x = ((self.acc_x.wrapping_add(cam_x)).rem_euclid(period_x) >> 3) as i32;
        let px_off_y = ((self.acc_y.wrapping_add(cam_y)).rem_euclid(period_y) >> 3) as i32;
        let iw = img_w as i32;
        let ih = img_h as i32;
        let start_x = if px_off_x == 0 { 0 } else { px_off_x - iw };
        let start_y = if px_off_y == 0 { 0 } else { px_off_y - ih };
        let vw = viewport[0] as i32;
        let vh = viewport[1] as i32;
        let mut y = start_y;
        while y < vh {
            let mut x = start_x;
            while x < vw {
                out.push(DrawQuad {
                    layer: RenderLayer::MapParallax,
                    texture: TextureRef::ImagePath(resolved_path.to_owned()),
                    uv: UvRect::FULL,
                    geometry: QuadGeometry::Rect {
                        x: x as f32,
                        y: y as f32,
                        width: img_w as f32,
                        height: img_h as f32,
                    },
                    rotation: 0.0,
                    opacity: 255,
                    rgb_tint: [0, 0, 0],
                    blend: BlendMode::Normal,
                    masked: false,
                });
                x = x.saturating_add(iw);
            }
            y = y.saturating_add(ih);
        }
        None
    }
}

/// Native WOLF RPG Editor foreground map fog (`フォグ`, `imouto_game.exe` `0x4c92b0..0x4ca96b`).
///
/// Controlled by `Sys[61]` (fog ID: `-1` disabled, `-2` custom `SysS[31]`, `>= 0` `SysDB[13]` row),
/// `Sys[62]` (X scroll in 1/8 px/tick), `Sys[63]` (Y scroll in 1/8 px/tick), `Sys[64]` (blend mode:
/// `<= 0` Normal, `1` Add, `2` Sub, `>= 3` Multiply), `Sys[65]` (opacity `0..=255`, boot default
/// `255`), and `SysS[31]` (`フォグの画像ﾌｧｲﾙ名`). Unlike parallax (`遠景`), map transfers
/// (`LoadMap` `0x4498c0`) never reset Fog; it persists across map changes until scripts alter
/// `Sys[61]` or `SysS[31]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapFogState {
    /// Active fog image path (empty = fog disabled).
    #[serde(default)]
    pub path: String,
    /// Horizontal auto-scroll speed in 1/8-pixel units per tick (`Sys[62]`).
    #[serde(default)]
    pub scroll_x: i32,
    /// Vertical auto-scroll speed in 1/8-pixel units per tick (`Sys[63]`).
    #[serde(default)]
    pub scroll_y: i32,
    /// Camera-sync divisor (`0` = fixed to viewport, `1` = 1:1 with map camera, `2` = half-speed).
    #[serde(default)]
    pub map_sync: i32,
    /// Active blend selector (`Sys[64]`: `<= 0` Normal, `1` Add, `2` Sub, `>= 3` Multiply).
    #[serde(default)]
    pub blend_mode: i32,
    /// Active opacity (`Sys[65]`, clamped `0..=255` on draw; native boot default `255`).
    #[serde(default = "default_fog_opacity")]
    pub opacity: i32,
    /// Horizontal 1/8-pixel scroll accumulator.
    #[serde(default)]
    pub acc_x: i64,
    /// Vertical 1/8-pixel scroll accumulator.
    #[serde(default)]
    pub acc_y: i64,
    /// Last fog ID synced with `Sys[61]` (`-1` none, `-2` custom `SysS[31]`, `>= 0` `SysDB[13]` row).
    #[serde(default = "default_fog_none")]
    pub fog_id: i32,
    /// Last synced `SysS[31]` (`フォグの画像ﾌｧｲﾙ名`) value to detect runtime script writes.
    #[serde(default)]
    pub last_sys_str31: String,
    /// Cached image dimensions `[width, height]` (`0` = unresolved).
    #[serde(default)]
    pub image_size: [u32; 2],
}

impl Default for MapFogState {
    fn default() -> Self {
        Self {
            path: String::new(),
            scroll_x: 0,
            scroll_y: 0,
            map_sync: 0,
            blend_mode: 0,
            opacity: 255,
            acc_x: 0,
            acc_y: 0,
            fog_id: -1,
            last_sys_str31: String::new(),
            image_size: [0, 0],
        }
    }
}

impl MapFogState {
    /// Loads a fog preset row from `SysDB[13]` (`遠景画像`, shared with parallax; `0x4c9c5f..0x4c9d10`).
    fn from_sysdb13_row(world: &WorldState, row_id: i32) -> Self {
        let row = row_id as usize;
        let path = world
            .databases
            .read_value(DatabaseAddress {
                kind: DatabaseKind::System,
                type_id: 13,
                row,
                field: 0,
            })
            .ok()
            .map(DatabaseValue::into_text)
            .map_or_else(Default::default, |s| normalize_fog_path(&s));
        let read_int = |field: usize| -> i32 {
            world
                .databases
                .read_value(DatabaseAddress {
                    kind: DatabaseKind::System,
                    type_id: 13,
                    row,
                    field,
                })
                .ok()
                .and_then(|v| match v {
                    DatabaseValue::Number(n) => Some(n),
                    DatabaseValue::Text(_) => None,
                })
                .unwrap_or(0)
        };
        Self {
            path,
            scroll_x: read_int(1),
            scroll_y: read_int(2),
            map_sync: read_int(3),
            blend_mode: 0,
            opacity: 255,
            acc_x: 0,
            acc_y: 0,
            fog_id: row_id,
            last_sys_str31: String::new(),
            image_size: [0, 0],
        }
    }

    /// Maps `Sys[64]` (`ﾌｫｸﾞ描画ﾀｲﾌﾟ`) to [`BlendMode`] (`imouto_game.exe` `0x4c92fc..0x4c9505`).
    pub const fn effective_blend_mode(&self) -> BlendMode {
        match self.blend_mode {
            ..=0 => BlendMode::Normal,
            1 => BlendMode::Add,
            2 => BlendMode::Sub,
            _ => BlendMode::Multiply,
        }
    }

    /// Clamps `Sys[65]` (`ﾌｫｸﾞ不透明度`) to `0..=255` (`imouto_game.exe` `0x4c9305..0x4c9370`).
    pub const fn effective_opacity(&self) -> u8 {
        if self.opacity <= 0 {
            0
        } else if self.opacity >= 255 {
            255
        } else {
            self.opacity as u8
        }
    }

    /// Writes active fog state to WOLF system slots `Sys[61..=65]` and `SysS[31]`.
    pub fn sync_to_world(&mut self, world: &mut WorldState) {
        world.systems.set_number(61, self.fog_id);
        world.systems.set_number(62, self.scroll_x);
        world.systems.set_number(63, self.scroll_y);
        world.systems.set_number(64, self.blend_mode);
        world.systems.set_number(65, self.opacity);
        let _ = world.systems.set_string(31, self.path.clone());
        self.last_sys_str31.clone_from(&self.path);
    }

    /// Applies a direct runtime write to `SysS[31]` (`imouto_game.exe` `0x4ca0a0..0x4ca96b`),
    /// supporting both 1-line (`"path"`) and newline-delimited 2/3/4-line specs
    /// (`"path\nscroll_x\nscroll_y\nmap_sync"` with `map_sync` clamped to `-999..=999`).
    fn apply_inline_spec(&mut self, raw: &str, world: &mut WorldState) {
        let mut lines = raw.split('\n').map(|l| l.trim_end_matches('\r'));
        let path = normalize_fog_path(lines.next().unwrap_or(""));
        let _ = world.systems.set_string(31, path.clone());
        self.last_sys_str31.clone_from(&path);
        self.acc_x = 0;
        self.acc_y = 0;
        self.image_size = [0, 0];
        if path.is_empty() {
            self.path.clear();
            self.fog_id = -1;
            world.systems.set_number(61, -1);
            return;
        }
        self.path = path;
        if let Some(sx_str) = lines.next() {
            let sx = WolfInteger::parse_native_integer(sx_str.trim()).unwrap_or(0);
            self.scroll_x = sx;
            world.systems.set_number(62, sx);
        }
        if let Some(sy_str) = lines.next() {
            let sy = WolfInteger::parse_native_integer(sy_str.trim()).unwrap_or(0);
            self.scroll_y = sy;
            world.systems.set_number(63, sy);
        }
        if let Some(sync_str) = lines.next() {
            let sync = WolfInteger::parse_native_integer(sync_str.trim())
                .unwrap_or(0)
                .clamp(-999, 999);
            self.map_sync = sync;
        }
        self.fog_id = -2;
        world.systems.set_number(61, -2);
    }

    /// Reconciles runtime script changes to `Sys[61..=65]` and `SysS[31]` (`imouto_game.exe`
    /// `0x4c92bd..0x4c92e2`, `0x4c9b50..0x4c9ee3`, `0x4ca0a0..0x4ca96b`).
    pub fn sync_from_world(&mut self, world: &mut WorldState) {
        let sys61 = world.systems.number(61);
        let sys_str31 = world.systems.string(31).to_owned();
        if sys61 != self.fog_id {
            if sys61 == -1 {
                self.path.clear();
                self.acc_x = 0;
                self.acc_y = 0;
                self.image_size = [0, 0];
                self.fog_id = -1;
                let _ = world.systems.set_string(31, String::new());
                self.last_sys_str31.clear();
            } else if sys61 >= 0 {
                let loaded = Self::from_sysdb13_row(world, sys61);
                self.path = loaded.path;
                self.scroll_x = loaded.scroll_x;
                self.scroll_y = loaded.scroll_y;
                self.map_sync = loaded.map_sync;
                self.acc_x = 0;
                self.acc_y = 0;
                self.image_size = [0, 0];
                self.fog_id = sys61;
                world.systems.set_number(62, self.scroll_x);
                world.systems.set_number(63, self.scroll_y);
                let _ = world.systems.set_string(31, self.path.clone());
                self.last_sys_str31.clone_from(&self.path);
            } else if sys61 == -2 {
                if sys_str31 != self.last_sys_str31 {
                    self.apply_inline_spec(&sys_str31, world);
                } else {
                    self.path = normalize_fog_path(&sys_str31);
                    self.acc_x = 0;
                    self.acc_y = 0;
                    self.image_size = [0, 0];
                    self.fog_id = -2;
                    let _ = world.systems.set_string(31, self.path.clone());
                    self.last_sys_str31.clone_from(&self.path);
                }
            } else {
                self.path.clear();
                self.acc_x = 0;
                self.acc_y = 0;
                self.image_size = [0, 0];
                self.fog_id = sys61;
            }
        } else if sys_str31 != self.last_sys_str31 {
            self.apply_inline_spec(&sys_str31, world);
        }
        self.scroll_x = world.systems.number(62);
        self.scroll_y = world.systems.number(63);
        self.blend_mode = world.systems.number(64);
        self.opacity = world.systems.number(65);
    }

    /// Advances the 1/8-pixel fog scroll accumulators by 1 tick (`imouto_game.exe` `0x4c9ef0`).
    pub fn tick(&mut self) {
        if self.path.is_empty() {
            return;
        }
        self.acc_x = self.acc_x.wrapping_add(i64::from(self.scroll_x));
        self.acc_y = self.acc_y.wrapping_add(i64::from(self.scroll_y));
        if self.image_size[0] > 0 {
            let period_x = i64::from(self.image_size[0]) * 8;
            self.acc_x = self.acc_x.rem_euclid(period_x);
        }
        if self.image_size[1] > 0 {
            let period_y = i64::from(self.image_size[1]) * 8;
            self.acc_y = self.acc_y.rem_euclid(period_y);
        }
    }

    /// Emits seamlessly tiled [`DrawQuad`]s on [`RenderLayer::MapFog`] across `viewport`
    /// (`imouto_game.exe` `0x4c92b0..0x4c9b4b`).
    pub fn emit_quads(
        &self,
        viewport: [u32; 2],
        camera_px: [i32; 2],
        dimensions: &mut impl FnMut(&str) -> Result<[u32; 2], String>,
        out: &mut Vec<DrawQuad>,
    ) {
        let _ = self.emit_quads_checked(viewport, camera_px, dimensions, out);
    }

    /// Same as [`Self::emit_quads`], returning `Some(err)` only if all candidate paths failed.
    pub(crate) fn emit_quads_checked(
        &self,
        viewport: [u32; 2],
        camera_px: [i32; 2],
        dimensions: &mut impl FnMut(&str) -> Result<[u32; 2], String>,
        out: &mut Vec<DrawQuad>,
    ) -> Option<String> {
        let opacity = self.effective_opacity();
        if self.path.is_empty() || opacity == 0 || viewport[0] == 0 || viewport[1] == 0 {
            return None;
        }
        let (resolved_path, [img_w, img_h]) =
            match resolve_fog_image_dimensions_result(&self.path, dimensions) {
                Ok(resolved) => resolved,
                Err(err) => return Some(err),
            };
        if img_w == 0 || img_h == 0 {
            return None;
        }
        let blend = self.effective_blend_mode();
        if img_w == 1 && img_h == 1 {
            out.push(DrawQuad {
                layer: RenderLayer::MapFog,
                texture: TextureRef::ImagePath(resolved_path),
                uv: UvRect::FULL,
                geometry: QuadGeometry::Rect {
                    x: 0.0,
                    y: 0.0,
                    width: viewport[0] as f32,
                    height: viewport[1] as f32,
                },
                rotation: 0.0,
                opacity,
                rgb_tint: [0, 0, 0],
                blend,
                masked: false,
            });
            return None;
        }
        let period_x = i64::from(img_w) * 8;
        let period_y = i64::from(img_h) * 8;
        let cam_x = if self.map_sync != 0 {
            (-i64::from(camera_px[0]) * 8) / i64::from(self.map_sync)
        } else {
            0
        };
        let cam_y = if self.map_sync != 0 {
            (-i64::from(camera_px[1]) * 8) / i64::from(self.map_sync)
        } else {
            0
        };
        let px_off_x = ((self.acc_x.wrapping_add(cam_x)).rem_euclid(period_x) >> 3) as i32;
        let px_off_y = ((self.acc_y.wrapping_add(cam_y)).rem_euclid(period_y) >> 3) as i32;
        let iw = img_w as i32;
        let ih = img_h as i32;
        let start_x = if px_off_x == 0 { 0 } else { px_off_x - iw };
        let start_y = if px_off_y == 0 { 0 } else { px_off_y - ih };
        let vw = viewport[0] as i32;
        let vh = viewport[1] as i32;
        let mut y = start_y;
        while y < vh {
            let mut x = start_x;
            while x < vw {
                out.push(DrawQuad {
                    layer: RenderLayer::MapFog,
                    texture: TextureRef::ImagePath(resolved_path.clone()),
                    uv: UvRect::FULL,
                    geometry: QuadGeometry::Rect {
                        x: x as f32,
                        y: y as f32,
                        width: img_w as f32,
                        height: img_h as f32,
                    },
                    rotation: 0.0,
                    opacity,
                    rgb_tint: [0, 0, 0],
                    blend,
                    masked: false,
                });
                x = x.saturating_add(iw);
            }
            y = y.saturating_add(ih);
        }
        None
    }
}
