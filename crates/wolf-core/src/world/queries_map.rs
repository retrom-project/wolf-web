use super::pathfind::xy_grid_dims;
use super::text_utils::{extract_slash_tag, parse_tag_int};
use super::xy_array::XyGridTarget;
use super::{DatabaseValue, MAX_XY_ARRAY_CELLS, VarContext, WorldState};
use crate::arithmetic::{DatabaseAddress, DatabaseKind, WolfInteger};
use std::collections::BTreeMap;

enum DataToXySource<'a> {
    Grid(BTreeMap<u32, BTreeMap<u32, i32>>),
    Scalar(i32),
    Db(DatabaseKind, usize),
    MapChip {
        scene: &'a crate::scene::MapScene,
        layer: i32,
        half: bool,
    },
    MapOx {
        scene: &'a crate::scene::MapScene,
        half: bool,
    },
    MapDir {
        scene: &'a crate::scene::MapScene,
        half: bool,
    },
    MapTag {
        scene: &'a crate::scene::MapScene,
        layer: Option<i32>,
        half: bool,
    },
}

fn parse_data_to_xy_op(header_slashed: &str) -> Option<(u8, &str, &str)> {
    if let Some(p) = header_slashed.find("/TO+=") {
        Some((
            1,
            &header_slashed[1..p],
            header_slashed[p + "/TO+=".len()..].trim_start_matches('/'),
        ))
    } else if let Some(p) = header_slashed.find("/TO-=") {
        Some((
            2,
            &header_slashed[1..p],
            header_slashed[p + "/TO-=".len()..].trim_start_matches('/'),
        ))
    } else if let Some(p) = header_slashed.find("/TO*=") {
        Some((
            3,
            &header_slashed[1..p],
            header_slashed[p + "/TO*=".len()..].trim_start_matches('/'),
        ))
    } else if let Some(p) = header_slashed.find("/TO/=") {
        Some((
            4,
            &header_slashed[1..p],
            header_slashed[p + "/TO/=".len()..].trim_start_matches('/'),
        ))
    } else if let Some(p) = header_slashed.find("/TO=") {
        Some((
            0,
            &header_slashed[1..p],
            header_slashed[p + "/TO=".len()..].trim_start_matches('/'),
        ))
    } else if let Some(p) = header_slashed.find("/TO/") {
        Some((
            0,
            &header_slashed[1..p],
            &header_slashed[p + "/TO/".len()..],
        ))
    } else {
        None
    }
}

fn apply_data_to_xy_op(cur: i32, sv: i32, op_mode: u8) -> i32 {
    match op_mode {
        1 => WolfInteger::clamp_2b(i64::from(cur) + i64::from(sv)),
        2 => WolfInteger::clamp_2b(i64::from(cur) - i64::from(sv)),
        3 => WolfInteger::clamp_2b(i64::from(cur) * i64::from(sv)),
        4 => {
            if sv == 0 {
                cur
            } else {
                cur / sv
            }
        }
        _ => sv,
    }
}

impl WorldState {
    pub(super) fn eval_122_make_event(
        &mut self,
        rest: &str,
        ctx: VarContext,
        scene: Option<&mut crate::scene::MapScene>,
    ) -> String {
        let Some((header, graphic)) = rest.split_once(">>") else {
            return "<<Error>> Missing \">>\"".to_owned();
        };
        let Some(y_pos) = header.find("/Y=") else {
            return "<<Error>> Missing \"/Y=\"".to_owned();
        };
        let x = parse_tag_int(&header[..y_pos]).unwrap_or(0);
        let tail = &header[y_pos..];
        let y = parse_tag_int(&tail["/Y=".len()..]).unwrap_or(0);
        let half = header.contains("/HALF");
        let one_by_one = header.contains("/1X1SIZE");
        let explicit_id =
            extract_slash_tag(tail, "/ID=").and_then(|s| WolfInteger::parse_native_integer(s).ok());
        let trigger = extract_slash_tag(tail, "/TR=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
            .and_then(|v| u8::try_from(v).ok());
        let extend = extract_slash_tag(tail, "/EXTEND=").and_then(|s| {
            let (ew, eh) = s.split_once(',')?;
            let w = WolfInteger::parse_native_integer(ew.trim())
                .ok()?
                .clamp(0, 255) as u8;
            let h = WolfInteger::parse_native_integer(eh.trim())
                .ok()?
                .clamp(0, 255) as u8;
            Some((w, h))
        });
        // IDA `0xa16ae3`: `/COPY=-1` clones the currently executing map event (`ThisEvent`).
        let copy_from = extract_slash_tag(tail, "/COPY=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
            .map(|id| {
                if id == -1 {
                    ctx.event_id.map_or(-1, |ev| ev as i32)
                } else {
                    id
                }
            });
        let shade = if let Some(s_str) = extract_slash_tag(tail, "/SHADE=") {
            let v = WolfInteger::parse_native_integer(s_str).unwrap_or(-1);
            if !(0..=255).contains(&v) {
                return "<<Error>> SHADE Limit 0-255".to_owned();
            }
            Some(v as u8)
        } else {
            None
        };
        let Some(sc) = scene else {
            return "<<NoMap>> Map Size = 0".to_owned();
        };
        let params = crate::scene::MakeEventParams {
            x,
            y,
            half,
            explicit_id,
            trigger,
            extend,
            copy_from,
            shade,
            one_by_one,
            graphic: graphic.to_owned(),
        };
        match sc.make_dynamic_event(params, self) {
            Ok((new_id, name, gfx)) => {
                self.actor_names.insert(new_id, name);
                self.actor_graphics.insert(new_id as i32, gfx);
                new_id.to_string()
            }
            Err(err) => err,
        }
    }

    pub(super) fn eval_122_data_to_xy(
        &mut self,
        rest: &str,
        scene: Option<&crate::scene::MapScene>,
    ) -> String {
        let Some((header, _tail)) = rest.split_once(">>") else {
            return "<<Error>> Missing \">>\"".to_owned();
        };
        let header_slashed = format!("/{header}");
        let Some((op_mode, before_to, after_to)) = parse_data_to_xy_op(&header_slashed) else {
            return "<<Error>> Missing \"TO(TO=) or TO+= or TO-= or TO*= or TO/=\"".to_owned();
        };

        let (src_tok, src_rest) = before_to.split_once('/').unwrap_or((before_to, ""));
        let src_opts = format!("/{src_rest}");
        let sx_opt = extract_slash_tag(&src_opts, "/SX=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok());
        let sy_opt = extract_slash_tag(&src_opts, "/SY=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok());
        let ex_opt = extract_slash_tag(&src_opts, "/EX=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok());
        let ey_opt = extract_slash_tag(&src_opts, "/EY=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok());
        let half = src_opts.contains("/HALF");
        let layer_opt = extract_slash_tag(&src_opts, "/LAYER=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok());

        let (source, default_ex, default_ey) =
            match self.resolve_data_to_xy_source(src_tok, sx_opt, sy_opt, half, layer_opt, scene) {
                Ok(resolved) => resolved,
                Err(err) => return err,
            };

        let sx = sx_opt.unwrap_or(0);
        let sy = sy_opt.unwrap_or(0);
        let to_slashed = format!("/{after_to}");
        let target = match self.resolve_data_to_xy_target(after_to, &to_slashed) {
            Ok(t) => t,
            Err(err) => return err,
        };

        let (eff_default_ex, eff_default_ey) =
            self.default_data_to_xy_end(&source, &target, sx, sy, default_ex, default_ey);
        let ex = ex_opt.unwrap_or(eff_default_ex);
        let ey = ey_opt.unwrap_or(eff_default_ey);
        if sx < 0 || sy < 0 || ex < sx {
            return "<<Error>> SX > EX".to_owned();
        }
        if ey < sy {
            return "<<Error>> SY > EY".to_owned();
        }

        let tx = extract_slash_tag(&to_slashed, "/TX=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
            .unwrap_or(0);
        let ty = extract_slash_tag(&to_slashed, "/TY=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
            .unwrap_or(0);
        if tx < 0 {
            return "<<Error>> \"TARGET_X\" < 0 ".to_owned();
        }
        if ty < 0 {
            return "<<Error>> \"TARGET_Y\" < 0 ".to_owned();
        }
        let w = (ex - sx + 1) as u32;
        let h = (ey - sy + 1) as u32;
        if (w as usize).saturating_mul(h as usize) > MAX_XY_ARRAY_CELLS {
            return "<<Error>> Size Over".to_owned();
        }

        // Snapshot source rectangle into a flat buffer before mutating target (overlap-safe).
        let mut values = Vec::with_capacity((w as usize) * (h as usize));
        for dx in 0..w {
            let x = sx + dx as i32;
            for dy in 0..h {
                let y = sy + dy as i32;
                values.push(self.sample_data_to_xy_cell(&source, x, y));
            }
        }

        let dst_grid = match target {
            XyGridTarget::Num(k) => self.xy_arrays_num.entry(k).or_default(),
            XyGridTarget::Str(name) => self.xy_arrays_str.entry(name).or_default(),
        };
        let mut idx = 0usize;
        for dx in 0..w {
            let tx_u = (tx as u32) + dx;
            let dst_col = dst_grid.entry(tx_u).or_default();
            for dy in 0..h {
                let ty_u = (ty as u32) + dy;
                let sv = values[idx];
                idx += 1;
                let cur = dst_col.get(&ty_u).copied().unwrap_or(0);
                dst_col.insert(ty_u, apply_data_to_xy_op(cur, sv, op_mode));
            }
        }
        format!("1 <<OK>>\n({sx},{sy})-({ex},{ey}) -> ({tx},{ty}) [{w}x{h}]")
    }

    fn resolve_data_to_xy_source<'a>(
        &self,
        src_tok: &str,
        sx_opt: Option<i32>,
        sy_opt: Option<i32>,
        half: bool,
        layer_opt: Option<i32>,
        scene: Option<&'a crate::scene::MapScene>,
    ) -> Result<(DataToXySource<'a>, i32, i32), String> {
        let grid_res = |grid: &BTreeMap<u32, BTreeMap<u32, i32>>| {
            let (gw, gh) = xy_grid_dims(grid);
            Ok((
                DataToXySource::Grid(grid.clone()),
                (gw as i32 - 1).max(0),
                (gh as i32 - 1).max(0),
            ))
        };
        if let Some(id_s) = src_tok.strip_prefix("XY=") {
            let Ok(k) = WolfInteger::parse_native_integer(id_s.trim()) else {
                return Err("<<Error>> DATA_NAME => not found".to_owned());
            };
            let Some(grid) = self.xy_arrays_num.get(&k) else {
                return Err("<<Error>> DATA_NAME => not found".to_owned());
            };
            return grid_res(grid);
        }
        if let Some(name) = src_tok.strip_prefix("XYN=") {
            let Some(grid) = self.xy_arrays_str.get(name) else {
                return Err("<<Error>> DATA_NAME => not found".to_owned());
            };
            return grid_res(grid);
        }
        if let Some(num_s) = src_tok.strip_prefix("NUM=") {
            let val = WolfInteger::parse_native_integer(num_s.trim()).unwrap_or(0);
            return Ok((
                DataToXySource::Scalar(val),
                sx_opt.unwrap_or(0),
                sy_opt.unwrap_or(0),
            ));
        }
        if let Some((kind, t_raw)) = src_tok
            .strip_prefix("CDB=")
            .map(|t| (DatabaseKind::Mutable, t))
            .or_else(|| {
                src_tok
                    .strip_prefix("SDB=")
                    .map(|t| (DatabaseKind::System, t))
            })
            .or_else(|| {
                src_tok
                    .strip_prefix("UDB=")
                    .map(|t| (DatabaseKind::User, t))
            })
        {
            let trimmed = t_raw.trim();
            let type_id = match trimmed.parse::<usize>() {
                Ok(n) => n,
                Err(_) => self
                    .resolve_type_name_expanded(kind, trimmed, VarContext::default(), 0)
                    .map_err(|_| "<<Error>> DATA_NAME => not found".to_owned())?,
            };
            let rows = self.databases.row_count(kind, type_id).unwrap_or(0);
            let fields = self.databases.field_count(kind, type_id).unwrap_or(0);
            return Ok((
                DataToXySource::Db(kind, type_id),
                (rows - 1).max(0),
                (fields - 1).max(0),
            ));
        }
        if let Some(map_res) = Self::resolve_data_to_xy_map_source(src_tok, half, layer_opt, scene)
        {
            return map_res;
        }
        if let Some(grid) = self.xy_arrays_str.get(src_tok) {
            return grid_res(grid);
        }
        if let Ok(k) = WolfInteger::parse_native_integer(src_tok)
            && let Some(grid) = self.xy_arrays_num.get(&k)
        {
            return grid_res(grid);
        }
        Err("<<Error>> DATA_NAME => not found".to_owned())
    }

    fn resolve_data_to_xy_map_source<'a>(
        src_tok: &str,
        half: bool,
        layer_opt: Option<i32>,
        scene: Option<&'a crate::scene::MapScene>,
    ) -> Option<Result<(DataToXySource<'a>, i32, i32), String>> {
        let is_map_chip = src_tok == "MAP_CHIP" || src_tok.starts_with("MAP_CHIP=");
        let is_map_tag = src_tok == "MAP_TAG" || src_tok.starts_with("MAP_TAG=");
        if !is_map_chip && !is_map_tag && src_tok != "MAP_OX" && src_tok != "MAP_DIR" {
            return None;
        }
        let Some(sc) = scene else {
            return Some(Err("<<NoMap>> Map Size = 0".to_owned()));
        };
        let scale = if half { 2 } else { 1 };
        let ex = (sc.width as i32 * scale - 1).max(0);
        let ey = (sc.height as i32 * scale - 1).max(0);
        let src = if is_map_chip {
            let layer = src_tok
                .strip_prefix("MAP_CHIP=")
                .and_then(|s| WolfInteger::parse_native_integer(s.trim()).ok())
                .or(layer_opt)
                .unwrap_or(0);
            DataToXySource::MapChip {
                scene: sc,
                layer,
                half,
            }
        } else if src_tok == "MAP_OX" {
            DataToXySource::MapOx { scene: sc, half }
        } else if src_tok == "MAP_DIR" {
            DataToXySource::MapDir { scene: sc, half }
        } else {
            let layer = src_tok
                .strip_prefix("MAP_TAG=")
                .and_then(|s| WolfInteger::parse_native_integer(s.trim()).ok())
                .or(layer_opt);
            DataToXySource::MapTag {
                scene: sc,
                layer,
                half,
            }
        };
        Some(Ok((src, ex, ey)))
    }

    fn resolve_data_to_xy_target(
        &self,
        after_to: &str,
        to_slashed: &str,
    ) -> Result<XyGridTarget, String> {
        if let Some(id_s) = extract_slash_tag(to_slashed, "/TARGET_XY=")
            .or_else(|| extract_slash_tag(to_slashed, "/XY="))
        {
            let Ok(k) = WolfInteger::parse_native_integer(id_s) else {
                return Err("<<Error>> TARGET_XY invalid".to_owned());
            };
            return Ok(XyGridTarget::Num(k));
        }
        if let Some(name) = extract_slash_tag(to_slashed, "/TARGET_XYN=")
            .or_else(|| extract_slash_tag(to_slashed, "/XYN="))
        {
            return Ok(XyGridTarget::Str(name.to_owned()));
        }
        let dst_name = after_to.split('/').next().unwrap_or("");
        if dst_name.is_empty() {
            return Err("<<Error>> Missing TARGET_XY".to_owned());
        }
        if !self.xy_arrays_str.contains_key(dst_name)
            && let Ok(k) = WolfInteger::parse_native_integer(dst_name)
        {
            Ok(XyGridTarget::Num(k))
        } else {
            Ok(XyGridTarget::Str(dst_name.to_owned()))
        }
    }

    fn default_data_to_xy_end(
        &self,
        source: &DataToXySource<'_>,
        target: &XyGridTarget,
        sx: i32,
        sy: i32,
        default_ex: i32,
        default_ey: i32,
    ) -> (i32, i32) {
        if !matches!(source, DataToXySource::Scalar(_)) {
            return (default_ex, default_ey);
        }
        let target_grid = match target {
            XyGridTarget::Num(k) => self.xy_arrays_num.get(k),
            XyGridTarget::Str(name) => self.xy_arrays_str.get(name),
        };
        if let Some(grid) = target_grid {
            let (tw, th) = xy_grid_dims(grid);
            if tw > 0 && th > 0 {
                return ((tw as i32 - 1).max(sx), (th as i32 - 1).max(sy));
            }
        }
        (default_ex, default_ey)
    }

    fn sample_data_to_xy_cell(&self, source: &DataToXySource<'_>, x: i32, y: i32) -> i32 {
        match source {
            DataToXySource::Grid(grid) => grid
                .get(&(x as u32))
                .and_then(|c| c.get(&(y as u32)))
                .copied()
                .unwrap_or(0),
            DataToXySource::Scalar(val) => *val,
            DataToXySource::Db(kind, type_id) => match self.databases.read_value(DatabaseAddress {
                kind: *kind,
                type_id: *type_id,
                row: x as usize,
                field: y as usize,
            }) {
                Ok(DatabaseValue::Number(n)) => n,
                Ok(DatabaseValue::Text(s)) => WolfInteger::parse_native_integer(&s).unwrap_or(0),
                Err(_) => 0,
            },
            DataToXySource::MapChip { scene, layer, half } => {
                let sel: u32 = match *layer {
                    1 => 6,
                    2 => 7,
                    3 => 24,
                    4 => 25,
                    _ => 5,
                };
                let flags = 0x2000 | (sel << 16) | if *half { 0x20 } else { 0 };
                scene.query_tile_124_ext(flags, x, y, None)
            }
            DataToXySource::MapOx { scene, half } => {
                let flags = 0x2000 | (3 << 16) | if *half { 0x20 } else { 0 };
                scene.query_tile_124_ext(flags, x, y, None)
            }
            DataToXySource::MapDir { scene, half } => {
                let flags = 0x2000 | (20 << 16) | if *half { 0x20 } else { 0 };
                scene.query_tile_124_ext(flags, x, y, None)
            }
            DataToXySource::MapTag { scene, layer, half } => {
                let sel: u32 = match *layer {
                    Some(0) => 8,
                    Some(1) => 9,
                    Some(2) => 10,
                    Some(3) => 26,
                    Some(4) => 27,
                    _ => 4,
                };
                let flags = 0x2000 | (sel << 16) | if *half { 0x20 } else { 0 };
                scene.query_tile_124_ext(flags, x, y, None)
            }
        }
    }
}
