use super::pathfind::{
    XyWeightedAstarOpts, build_xy_passability_and_cost, parse_xy_dir_mode, xy_dijkstra_costmap,
    xy_grid_astar, xy_weighted_astar,
};
use super::text_utils::{extract_slash_tag, parse_tag_int};
use super::xy_array::XyGridTarget;
use super::{VarContext, WorldState};
use crate::arithmetic::WolfInteger;
use std::collections::BTreeMap;
use std::fmt::Write;

impl WorldState {
    fn parse_optional_xy_input(
        &self,
        header_slashed: &str,
        num_tag: &str,
        str_tag: &str,
    ) -> Option<&BTreeMap<u32, BTreeMap<u32, i32>>> {
        if let Some(id_s) = extract_slash_tag(header_slashed, num_tag) {
            WolfInteger::parse_native_integer(id_s)
                .ok()
                .and_then(|k| self.xy_arrays_num.get(&k))
        } else if let Some(name) = extract_slash_tag(header_slashed, str_tag) {
            self.xy_arrays_str.get(name)
        } else {
            None
        }
    }

    pub(super) fn eval_122_find_path_dir(
        &mut self,
        rest: &str,
        ctx: VarContext,
        scene: Option<&crate::scene::MapScene>,
    ) -> String {
        let Some((header, _)) = rest.split_once(">>") else {
            return "<<Error>> Missing \">>\"".to_owned();
        };
        let allow_diag = header.starts_with('8');
        let h_slashed = format!("/{header}");
        let Some(sx) = extract_slash_tag(&h_slashed, "/SX=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
        else {
            return "<<Error>> Missing SX=".to_owned();
        };
        let Some(sy) = extract_slash_tag(&h_slashed, "/SY=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
        else {
            return "<<Error>> Missing SY=".to_owned();
        };
        let Some(ex) = extract_slash_tag(&h_slashed, "/EX=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
        else {
            return "<<Error>> Missing EX=".to_owned();
        };
        let Some(ey) = extract_slash_tag(&h_slashed, "/EY=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
        else {
            return "<<Error>> Missing EY=".to_owned();
        };
        let Some(sc) = scene else {
            return "<<NoMap>> Map Size = 0".to_owned();
        };
        let move_ev_raw = extract_slash_tag(&h_slashed, "/MOVE_EV=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
            .unwrap_or(-2);
        let actor_id = if move_ev_raw == -1 {
            ctx.event_id.map_or(-2, |id| id as i32)
        } else {
            move_ev_raw
        };
        let output_pos = h_slashed.contains("/POS");
        let output_step = h_slashed.contains("/STEP");
        let has_time = h_slashed.contains("/TIME");
        let max_len = extract_slash_tag(&h_slashed, "/LEN=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
            .filter(|&v| v > 0)
            .map(|v| v as usize);
        let out_target = if let Some(id_s) = extract_slash_tag(&h_slashed, "/OUTPUT_XY=")
            .or_else(|| extract_slash_tag(&h_slashed, "/XY="))
        {
            WolfInteger::parse_native_integer(id_s)
                .ok()
                .map(XyGridTarget::Num)
        } else {
            extract_slash_tag(&h_slashed, "/OUTPUT_XYN=")
                .or_else(|| extract_slash_tag(&h_slashed, "/XYN="))
                .map(|name| XyGridTarget::Str(name.to_owned()))
        };
        let mut out = sc.find_path_dir_query(
            actor_id,
            [sx, sy],
            [ex, ey],
            allow_diag,
            output_pos,
            max_len,
        );
        if !out.starts_with("<<") {
            if let Some(target) = out_target {
                let mut out_grid: BTreeMap<u32, BTreeMap<u32, i32>> = BTreeMap::new();
                if output_pos {
                    for (i, line) in out.lines().enumerate() {
                        if let Some((px, py)) = line.split_once(',')
                            && let (Ok(x), Ok(y)) = (px.parse::<i32>(), py.parse::<i32>())
                        {
                            let mut col = BTreeMap::new();
                            col.insert(0, x);
                            col.insert(1, y);
                            out_grid.insert(i as u32, col);
                        }
                    }
                } else {
                    for (i, ch) in out.chars().enumerate() {
                        if ch.is_ascii_digit() {
                            let mut col = BTreeMap::new();
                            col.insert(0, i32::from(ch as u8 - b'0'));
                            out_grid.insert(i as u32, col);
                        }
                    }
                }
                match target {
                    XyGridTarget::Num(id) => {
                        self.xy_arrays_num.insert(id, out_grid);
                    }
                    XyGridTarget::Str(name) => {
                        self.xy_arrays_str.insert(name, out_grid);
                    }
                }
            }
            if output_step {
                let steps = if out.is_empty() {
                    0
                } else if output_pos {
                    out.lines().count()
                } else {
                    out.chars().count()
                };
                out = steps.to_string();
            }
            if has_time {
                out.push_str("\nTIME=0ms/EXE=0");
            }
        }
        out
    }

    pub(super) fn eval_122_xy_find_path_dir(&mut self, rest: &str) -> String {
        let Some((header, _)) = rest.split_once(">>") else {
            return "<<Error>> Missing \">>\"".to_owned();
        };
        let (dir_tok, _) = header.split_once('/').unwrap_or((header, ""));
        let Some(dir_mode) = parse_xy_dir_mode(dir_tok) else {
            return "<<Error>> DIR => not 4, 8, 8+, 8++".to_owned();
        };
        let h_slashed = format!("/{header}");
        let Some(sx) = extract_slash_tag(&h_slashed, "/SX=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
        else {
            return "<<Error>> Missing SX=".to_owned();
        };
        let Some(sy) = extract_slash_tag(&h_slashed, "/SY=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
        else {
            return "<<Error>> Missing SY=".to_owned();
        };
        let Some(ex) = extract_slash_tag(&h_slashed, "/EX=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
        else {
            return "<<Error>> Missing EX=".to_owned();
        };
        let Some(ey) = extract_slash_tag(&h_slashed, "/EY=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
        else {
            return "<<Error>> Missing EY=".to_owned();
        };
        let output_pos = h_slashed.contains("/POS");
        let has_time = h_slashed.contains("/TIME");
        let output_step = h_slashed.contains("/STEP");
        let max_len = extract_slash_tag(&h_slashed, "/LEN=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
            .filter(|&v| v > 0)
            .map(|v| v as usize);
        let max_expansions = extract_slash_tag(&h_slashed, "/EXE=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
            .map_or(10_000usize, |v| v.clamp(1, 1_000_000) as usize);
        let out_target = if let Some(id_s) = extract_slash_tag(&h_slashed, "/OUTPUT_XY=") {
            WolfInteger::parse_native_integer(id_s)
                .ok()
                .map(XyGridTarget::Num)
        } else {
            extract_slash_tag(&h_slashed, "/OUTPUT_XYN=")
                .map(|name| XyGridTarget::Str(name.to_owned()))
        };

        let has_native_grid = h_slashed.contains("/OX_XY=")
            || h_slashed.contains("/OX_XYN=")
            || h_slashed.contains("/DIR_XY=")
            || h_slashed.contains("/DIR_XYN=")
            || h_slashed.contains("/COST_XY=")
            || h_slashed.contains("/COST_XYN=");

        if has_native_grid {
            let ox = self.parse_optional_xy_input(&h_slashed, "/OX_XY=", "/OX_XYN=");
            let dir = self.parse_optional_xy_input(&h_slashed, "/DIR_XY=", "/DIR_XYN=");
            let cost = self.parse_optional_xy_input(&h_slashed, "/COST_XY=", "/COST_XYN=");
            let grid = match build_xy_passability_and_cost(ox, dir, cost, dir_mode) {
                Ok(built) => built,
                Err(msg) => return msg,
            };
            let astar = xy_weighted_astar(
                &grid,
                &XyWeightedAstarOpts {
                    start: [sx, sy],
                    goal: [ex, ey],
                    allow_diag: dir_mode != 0,
                    output_pos,
                    output_step,
                    max_len,
                    budget: max_expansions,
                },
            );
            let mut result = astar.text;
            if let Some(target) = out_target
                && let Some(pts) = astar.points
            {
                let mut out_grid: BTreeMap<u32, BTreeMap<u32, i32>> = BTreeMap::new();
                if output_pos {
                    for (i, pt) in pts.into_iter().enumerate() {
                        let mut col = BTreeMap::new();
                        col.insert(0, pt[0]);
                        col.insert(1, pt[1]);
                        out_grid.insert(i as u32, col);
                    }
                } else if let Some(dirs_vec) = astar.dirs {
                    for (i, ch) in dirs_vec.into_iter().enumerate() {
                        let mut col = BTreeMap::new();
                        col.insert(0, i32::from(ch as u8 - b'0'));
                        out_grid.insert(i as u32, col);
                    }
                }
                match target {
                    XyGridTarget::Num(id) => {
                        self.xy_arrays_num.insert(id, out_grid);
                    }
                    XyGridTarget::Str(name) => {
                        self.xy_arrays_str.insert(name, out_grid);
                    }
                }
            }
            if has_time {
                let _ = write!(result, "\nTIME=0ms/EXE={}", astar.exe_count);
            }
            return result;
        }

        // Legacy compat `/XY=` / `/XYN=` grid (`-1` blocked, `>= 0` passable).
        let grid = if let Some(name) = extract_slash_tag(&h_slashed, "/XYN=") {
            self.xy_arrays_str.get(name)
        } else if let Some(id_s) = extract_slash_tag(&h_slashed, "/XY=") {
            WolfInteger::parse_native_integer(id_s)
                .ok()
                .and_then(|k| self.xy_arrays_num.get(&k))
        } else {
            None
        };
        let Some(grid) = grid else {
            return "<<NoXYarray>>\n".to_owned();
        };
        xy_grid_astar(
            grid,
            [sx, sy],
            [ex, ey],
            dir_mode != 0,
            output_pos,
            max_len,
            max_expansions,
        )
    }

    /// WOLF 3.5+ Pro `<<XY_MAKE_COSTMAP_DIR...>>` pure XY/XYN Dijkstra costmap generator
    /// (IDA `kalwud_exe/Game.exe` `0xA1C73E..0xA1DEB6` + WOLF 3.739 `sub_4290B0` fixed `jz`
    /// unreachable `-1` semantics).
    pub(super) fn eval_122_xy_make_costmap_dir(&mut self, rest: &str) -> String {
        let Some((header, _)) = rest.split_once(">>") else {
            return "<<Error>> Missing \">>\"".to_owned();
        };
        let (dir_tok, _) = header.split_once('/').unwrap_or((header, ""));
        let Some(dir_mode) = parse_xy_dir_mode(dir_tok) else {
            return "<<Error>> DIR => not 4, 8, 8+, 8++".to_owned();
        };
        let h_slashed = format!("/{header}");
        let Some(pos_max_cost) = h_slashed.find("/MAX_COST=") else {
            return "<<Error>> Missing /MAX_COST=\"".to_owned();
        };
        let max_cost = parse_tag_int(&h_slashed[pos_max_cost + "/MAX_COST=".len()..]).unwrap_or(0);
        let Some(rel_sx) = h_slashed[pos_max_cost..].find("SX=") else {
            return "<<Error>> Missing /SX=\"".to_owned();
        };
        let pos_sx = pos_max_cost + rel_sx;
        let sx = parse_tag_int(&h_slashed[pos_sx + "SX=".len()..]).unwrap_or(-1);
        let Some(rel_sy) = h_slashed[pos_sx..].find("/SY=") else {
            return "<<Error>> Missing /SY=\"".to_owned();
        };
        let pos_sy = pos_sx + rel_sy;
        let sy = parse_tag_int(&h_slashed[pos_sy + "/SY=".len()..]).unwrap_or(-1);
        let has_time = h_slashed.contains("/TIME");
        let exe_limit = extract_slash_tag(&h_slashed, "/EXE=")
            .and_then(|s| WolfInteger::parse_native_integer(s).ok())
            .map_or(2500usize, |v| v.clamp(0, 1_000_000) as usize);
        let out_target = if let Some(id_s) = extract_slash_tag(&h_slashed, "/OUTPUT_XY=") {
            WolfInteger::parse_native_integer(id_s)
                .ok()
                .map(XyGridTarget::Num)
        } else {
            extract_slash_tag(&h_slashed, "/OUTPUT_XYN=")
                .map(|name| XyGridTarget::Str(name.to_owned()))
        };

        let ox = self.parse_optional_xy_input(&h_slashed, "/OX_XY=", "/OX_XYN=");
        let dir = self.parse_optional_xy_input(&h_slashed, "/DIR_XY=", "/DIR_XYN=");
        let cost = self.parse_optional_xy_input(&h_slashed, "/COST_XY=", "/COST_XYN=");

        let grid = match build_xy_passability_and_cost(ox, dir, cost, dir_mode) {
            Ok(built) => built,
            Err(msg) => return msg,
        };
        let width = grid.width;
        let height = grid.height;

        if sx == -1 && sy == -1 {
            let mut res = "<<NoStartXY>>".to_owned();
            if has_time {
                res.push_str("\nTIME=0ms/EXE=0");
            }
            return res;
        }

        let (out_costs, exe_count) = xy_dijkstra_costmap(
            &grid,
            [sx, sy],
            i64::from(max_cost.max(0)),
            dir_mode != 0,
            exe_limit,
        );

        if let Some(target) = out_target {
            let mut out_grid: BTreeMap<u32, BTreeMap<u32, i32>> = BTreeMap::new();
            for x in 0..width {
                let mut col = BTreeMap::new();
                for y in 0..height {
                    col.insert(y as u32, out_costs[y + height * x]);
                }
                out_grid.insert(x as u32, col);
            }
            match target {
                XyGridTarget::Num(id) => {
                    self.xy_arrays_num.insert(id, out_grid);
                }
                XyGridTarget::Str(name) => {
                    self.xy_arrays_str.insert(name, out_grid);
                }
            }
        }

        // Row-major trailing-comma CSV (`0xA1DBD3..0xA1DE57`): `<out[0][y]>,...,<out[W-1][y]>,\n`.
        let mut out = String::with_capacity(width * height * 4);
        for y in 0..height {
            for x in 0..width {
                let _ = write!(out, "{},", out_costs[y + height * x]);
            }
            out.push('\n');
        }
        if has_time {
            let _ = write!(out, "\nTIME=0ms/EXE={exe_count}");
        }
        out
    }
}
