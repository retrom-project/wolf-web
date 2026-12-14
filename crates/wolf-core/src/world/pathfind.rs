use super::MAX_XY_ARRAY_CELLS;
use std::collections::BTreeMap;

pub(super) struct XyCostGrid {
    pub(super) width: usize,
    pub(super) height: usize,
    pub(super) pass: Vec<u8>,
    pub(super) costs: Vec<i32>,
}

pub(super) struct XyWeightedAstarOpts {
    pub(super) start: [i32; 2],
    pub(super) goal: [i32; 2],
    pub(super) allow_diag: bool,
    pub(super) output_pos: bool,
    pub(super) output_step: bool,
    pub(super) max_len: Option<usize>,
    pub(super) budget: usize,
}

pub(super) struct XyAstarResult {
    pub(super) text: String,
    pub(super) points: Option<Vec<[i32; 2]>>,
    pub(super) dirs: Option<Vec<char>>,
    pub(super) exe_count: usize,
}

pub(super) fn xy_grid_dims(grid: &BTreeMap<u32, BTreeMap<u32, i32>>) -> (usize, usize) {
    if grid.is_empty() {
        return (0, 0);
    }
    let w = grid.keys().next_back().map_or(0, |&k| k as usize + 1);
    let h = grid
        .values()
        .filter_map(|col| col.keys().next_back().copied())
        .max()
        .map_or(0, |k| k as usize + 1);
    (w, h)
}

pub(super) fn parse_xy_dir_mode(tok: &str) -> Option<u8> {
    match tok {
        "4" => Some(0),
        "8" => Some(1),
        "8+" => Some(2),
        "8++" => Some(3),
        _ => None,
    }
}

/// Remaps external `DIR_XY` passability bits into WOLF internal clockwise-from-Up passability byte
/// (IDA `kalwud_exe/Game.exe` `sub_A9F440`):
/// - bit0(0x01) Up -> 0x01, bit1(0x02) Left -> 0x40, bit2(0x04) Right -> 0x04, bit3(0x08) Down -> 0x10
/// - bit4(0x10) UL -> 0x80, bit5(0x20) UR -> 0x02, bit6(0x40) DL -> 0x20, bit7(0x80) DR -> 0x08
fn remap_dir_xy_bits(raw: i32, allow_diag: bool) -> u8 {
    let v = raw.clamp(0, 255) as u8;
    let mut m = 0u8;
    if (v & 0x01) != 0 {
        m |= 0x01; // Up
    }
    if (v & 0x02) != 0 {
        m |= 0x40; // Left
    }
    if (v & 0x04) != 0 {
        m |= 0x04; // Right
    }
    if (v & 0x08) != 0 {
        m |= 0x10; // Down
    }
    if allow_diag {
        if (v & 0x10) != 0 {
            m |= 0x80; // Up-Left
        }
        if (v & 0x20) != 0 {
            m |= 0x02; // Up-Right
        }
        if (v & 0x40) != 0 {
            m |= 0x20; // Down-Left
        }
        if (v & 0x80) != 0 {
            m |= 0x08; // Down-Right
        }
    }
    m
}

/// Builds WOLF internal `(width, height, pass_mask, cost)` flat arrays (indexed by `y + height * x`)
/// from optional `/OX_XY(N)=`, `/DIR_XY(N)=`, `/COST_XY(N)=` 2D arrays per §4.2.2 (`sub_4296F0`,
/// `sub_A9F3D0`, `sub_A9F440`, `sub_A9F500`, `sub_A9F640`).
pub(super) fn build_xy_passability_and_cost(
    ox: Option<&BTreeMap<u32, BTreeMap<u32, i32>>>,
    dir: Option<&BTreeMap<u32, BTreeMap<u32, i32>>>,
    cost: Option<&BTreeMap<u32, BTreeMap<u32, i32>>>,
    dir_mode: u8,
) -> Result<XyCostGrid, String> {
    let (ox_w, ox_h) = ox.map_or((0, 0), xy_grid_dims);
    let (dir_w, dir_h) = dir.map_or((0, 0), xy_grid_dims);
    let (cost_w, cost_h) = cost.map_or((0, 0), xy_grid_dims);
    let width = ox_w.max(dir_w).max(cost_w);
    let height = ox_h.max(dir_h).max(cost_h);
    if width == 0 || height == 0 {
        return Err("<<NoMap>> Map Size = 0".to_owned());
    }
    let total = width.saturating_mul(height);
    if total > MAX_XY_ARRAY_CELLS {
        return Err("<<Error>> Size Over".to_owned());
    }

    let mut pass = vec![0xFFu8; total];
    let allow_diag = dir_mode != 0;

    if let Some(ox_grid) = ox
        && ox_w > 0
        && ox_h > 0
    {
        let ox_at = |x: i32, y: i32| -> i32 {
            ox_grid
                .get(&(x as u32))
                .and_then(|c| c.get(&(y as u32)))
                .copied()
                .unwrap_or(0)
        };
        for x in 0..width {
            for y in 0..height {
                let idx = y + height * x;
                if ox_at(x as i32, y as i32) != 0 {
                    pass[idx] = 0x00;
                    continue;
                }
                let mut m = 0u8;
                let xi = x as i32;
                let yi = y as i32;
                let in_b = |nx: i32, ny: i32| {
                    nx >= 0 && ny >= 0 && (nx as usize) < width && (ny as usize) < height
                };
                // Orthogonal neighbors
                for (dx, dy, bit) in [
                    (0i32, -1i32, 0x01u8),
                    (1, 0, 0x04),
                    (0, 1, 0x10),
                    (-1, 0, 0x40),
                ] {
                    let (nx, ny) = (xi + dx, yi + dy);
                    if in_b(nx, ny) && ox_at(nx, ny) == 0 {
                        m |= bit;
                    }
                }
                // Diagonal neighbors with corner rules: 8 (both flanks), 8+ (either flank), 8++ (unrestricted)
                if allow_diag {
                    for (dx, dy, bit) in [
                        (1i32, -1i32, 0x02u8),
                        (1, 1, 0x08),
                        (-1, 1, 0x20),
                        (-1, -1, 0x80),
                    ] {
                        let (nx, ny) = (xi + dx, yi + dy);
                        if in_b(nx, ny) && ox_at(nx, ny) == 0 {
                            let f1 = ox_at(xi + dx, yi) == 0;
                            let f2 = ox_at(xi, yi + dy) == 0;
                            let ok = match dir_mode {
                                1 => f1 && f2,
                                2 => f1 || f2,
                                3 => true,
                                _ => false,
                            };
                            if ok {
                                m |= bit;
                            }
                        }
                    }
                }
                pass[idx] = m;
            }
        }
    }

    if let Some(dir_grid) = dir
        && dir_w > 0
        && dir_h > 0
    {
        let has_ox = ox.is_some() && ox_w > 0 && ox_h > 0;
        for x in 0..width {
            for y in 0..height {
                let raw = dir_grid
                    .get(&(x as u32))
                    .and_then(|c| c.get(&(y as u32)))
                    .copied()
                    .unwrap_or(0);
                let remapped = remap_dir_xy_bits(raw, allow_diag);
                let idx = y + height * x;
                if has_ox {
                    pass[idx] &= remapped;
                } else {
                    pass[idx] = remapped;
                }
            }
        }
    }

    let mut costs = vec![1i32; total];
    if let Some(cost_grid) = cost
        && cost_w > 0
        && cost_h > 0
    {
        for x in 0..width {
            let col = cost_grid.get(&(x as u32));
            let col_max_y = col.and_then(|c| c.keys().next_back().copied());
            for y in 0..height {
                let idx = y + height * x;
                if let Some(v) = col.and_then(|c| c.get(&(y as u32))).copied() {
                    costs[idx] = v;
                } else if col_max_y.is_some_and(|my| (y as u32) < my) {
                    costs[idx] = 0;
                } else {
                    costs[idx] = 1;
                }
            }
        }
    }

    Ok(XyCostGrid {
        width,
        height,
        pass,
        costs,
    })
}

pub(super) fn xy_dijkstra_costmap(
    grid: &XyCostGrid,
    start: [i32; 2],
    max_cost: i64,
    allow_diag: bool,
    budget: usize,
) -> (Vec<i32>, usize) {
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;

    let width = grid.width;
    let height = grid.height;
    let pass = &grid.pass;
    let costs = &grid.costs;

    let total = width * height;
    let mut g_score = vec![i64::MAX; total];
    let mut out = vec![-1i32; total];
    if start[0] < 0 || start[1] < 0 || (start[0] as usize) >= width || (start[1] as usize) >= height
    {
        return (out, 0);
    }

    let dirs: &[(i32, i32, u8)] = if allow_diag {
        &[
            (0, -1, 0x01),
            (1, -1, 0x02),
            (1, 0, 0x04),
            (1, 1, 0x08),
            (0, 1, 0x10),
            (-1, 1, 0x20),
            (-1, 0, 0x40),
            (-1, -1, 0x80),
        ]
    } else {
        &[(0, -1, 0x01), (1, 0, 0x04), (0, 1, 0x10), (-1, 0, 0x40)]
    };

    let start_idx = (start[1] as usize) + height * (start[0] as usize);
    g_score[start_idx] = 0;
    let mut open: BinaryHeap<Reverse<(i64, usize, i32, i32)>> = BinaryHeap::new();
    open.push(Reverse((0, 0, start[0], start[1])));
    let mut seq = 1usize;
    let mut exe_count = 0usize;

    while exe_count < budget {
        let Some(Reverse((prio, _, cx, cy))) = open.pop() else {
            break;
        };
        exe_count += 1;
        let cur_idx = (cy as usize) + height * (cx as usize);
        let cur_g = g_score[cur_idx];
        if prio > cur_g {
            continue;
        }
        let mask = pass[cur_idx];
        for &(dx, dy, bit) in dirs {
            if (mask & bit) == 0 {
                continue;
            }
            let nx = cx + dx;
            let ny = cy + dy;
            if nx < 0 || ny < 0 || (nx as usize) >= width || (ny as usize) >= height {
                continue;
            }
            let next_idx = (ny as usize) + height * (nx as usize);
            let tentative_g = cur_g.saturating_add(i64::from(costs[next_idx]));
            if tentative_g < g_score[next_idx] && tentative_g <= max_cost {
                g_score[next_idx] = tentative_g;
                open.push(Reverse((tentative_g, seq, nx, ny)));
                seq += 1;
            }
        }
    }

    // WOLF 3.739 fixed `jz` extraction (`sub_4290B0`): unreachable cells -> `-1`.
    for (slot, &g) in out.iter_mut().zip(g_score.iter()) {
        *slot = if g == i64::MAX { -1 } else { g as i32 };
    }
    (out, exe_count)
}

pub(super) fn xy_weighted_astar(grid: &XyCostGrid, opts: &XyWeightedAstarOpts) -> XyAstarResult {
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;

    let width = grid.width;
    let height = grid.height;
    let pass = &grid.pass;
    let costs = &grid.costs;
    let start = opts.start;
    let goal = opts.goal;
    let allow_diag = opts.allow_diag;
    let output_step = opts.output_step;
    let budget = opts.budget;

    if start == goal {
        let text = if output_step {
            "0".to_owned()
        } else {
            String::new()
        };
        return XyAstarResult {
            text,
            points: Some(Vec::new()),
            dirs: Some(Vec::new()),
            exe_count: 0,
        };
    }
    let in_b =
        |p: [i32; 2]| p[0] >= 0 && p[1] >= 0 && (p[0] as usize) < width && (p[1] as usize) < height;
    if !in_b(start) || !in_b(goal) {
        return XyAstarResult {
            text: "<<NoPath>>".to_owned(),
            points: None,
            dirs: None,
            exe_count: 0,
        };
    }

    let dirs: &[(i32, i32, u8, char)] = if allow_diag {
        &[
            (0, -1, 0x01, '8'),
            (1, -1, 0x02, '9'),
            (1, 0, 0x04, '6'),
            (1, 1, 0x08, '3'),
            (0, 1, 0x10, '2'),
            (-1, 1, 0x20, '1'),
            (-1, 0, 0x40, '4'),
            (-1, -1, 0x80, '7'),
        ]
    } else {
        &[
            (0, -1, 0x01, '8'),
            (1, 0, 0x04, '6'),
            (0, 1, 0x10, '2'),
            (-1, 0, 0x40, '4'),
        ]
    };

    let min_cost = costs.iter().copied().min().unwrap_or(1).max(0) as i64;
    let h_est = |p: [i32; 2]| -> i64 {
        if min_cost == 0 {
            return 0;
        }
        let dx = i64::from((goal[0] - p[0]).abs());
        let dy = i64::from((goal[1] - p[1]).abs());
        let steps = if allow_diag { dx.max(dy) } else { dx + dy };
        steps.saturating_mul(min_cost)
    };

    let total = width * height;
    let mut g_score = vec![i64::MAX; total];
    let mut came_from: Vec<Option<([i32; 2], char)>> = vec![None; total];
    let start_idx = (start[1] as usize) + height * (start[0] as usize);
    let goal_idx = (goal[1] as usize) + height * (goal[0] as usize);
    g_score[start_idx] = 0;

    let mut open: BinaryHeap<Reverse<(i64, usize, [i32; 2])>> = BinaryHeap::new();
    open.push(Reverse((h_est(start), 0, start)));
    let mut seq = 1usize;
    let mut exe_count = 0usize;

    while exe_count < budget {
        let Some(Reverse((_, _, cur))) = open.pop() else {
            break;
        };
        exe_count += 1;
        let cur_idx = (cur[1] as usize) + height * (cur[0] as usize);
        if cur_idx == goal_idx {
            return reconstruct_xy_astar_result(&came_from, height, opts, exe_count);
        }
        let cur_g = g_score[cur_idx];
        let mask = pass[cur_idx];
        for &(dx, dy, bit, ch) in dirs {
            if (mask & bit) == 0 {
                continue;
            }
            let next = [cur[0] + dx, cur[1] + dy];
            if !in_b(next) {
                continue;
            }
            let next_idx = (next[1] as usize) + height * (next[0] as usize);
            let cand_g = cur_g.saturating_add(i64::from(costs[next_idx]));
            if cand_g < g_score[next_idx] {
                g_score[next_idx] = cand_g;
                came_from[next_idx] = Some((cur, ch));
                open.push(Reverse((cand_g.saturating_add(h_est(next)), seq, next)));
                seq += 1;
            }
        }
    }

    let text = if exe_count >= budget && !open.is_empty() {
        "<<NoPath/TooFar>>".to_owned()
    } else {
        "<<NoPath>>".to_owned()
    };
    XyAstarResult {
        text,
        points: None,
        dirs: None,
        exe_count,
    }
}

fn reconstruct_xy_astar_result(
    came_from: &[Option<([i32; 2], char)>],
    height: usize,
    opts: &XyWeightedAstarOpts,
    exe_count: usize,
) -> XyAstarResult {
    let mut path_dirs = Vec::new();
    let mut path_pts = Vec::new();
    let mut node = opts.goal;
    while let Some((prev, ch)) = came_from[(node[1] as usize) + height * (node[0] as usize)] {
        path_dirs.push(ch);
        path_pts.push(node);
        node = prev;
    }
    path_dirs.reverse();
    path_pts.reverse();
    if let Some(limit) = opts.max_len
        && limit > 0
        && path_dirs.len() > limit
    {
        return XyAstarResult {
            text: "<<NoPath/TooFar>>".to_owned(),
            points: None,
            dirs: None,
            exe_count,
        };
    }
    let text = if opts.output_step {
        path_dirs.len().to_string()
    } else if opts.output_pos {
        path_pts
            .iter()
            .map(|p| format!("{},{}", p[0], p[1]))
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        path_dirs.iter().collect()
    };
    XyAstarResult {
        text,
        points: Some(path_pts),
        dirs: Some(path_dirs),
        exe_count,
    }
}

pub(super) fn xy_grid_astar(
    grid: &BTreeMap<u32, BTreeMap<u32, i32>>,
    start: [i32; 2],
    goal: [i32; 2],
    allow_diag: bool,
    output_pos: bool,
    max_len: Option<usize>,
    max_expansions: usize,
) -> String {
    use std::cmp::Reverse;
    use std::collections::{BinaryHeap, HashMap};
    if start == goal {
        return String::new();
    }
    if start[0] < 0 || start[1] < 0 || goal[0] < 0 || goal[1] < 0 {
        return "<<NoPath>>".to_owned();
    }
    let max_x = grid.keys().next_back().copied().unwrap_or(0) as i32;
    let max_y = grid
        .values()
        .filter_map(|c| c.keys().next_back().copied())
        .max()
        .unwrap_or(0) as i32;
    let bound_x = max_x.max(start[0]).max(goal[0]);
    let bound_y = max_y.max(start[1]).max(goal[1]);
    let cell_cost = |x: i32, y: i32| -> Option<i64> {
        if x < 0 || y < 0 || x > bound_x || y > bound_y {
            return None;
        }
        let val = grid
            .get(&(x as u32))
            .and_then(|c| c.get(&(y as u32)))
            .copied()
            .unwrap_or(0);
        if val < 0 {
            None
        } else {
            Some(i64::from(val.max(1)))
        }
    };
    if cell_cost(goal[0], goal[1]).is_none() {
        return "<<NoPath>>".to_owned();
    }
    let dirs: &[(i32, i32, char)] = if allow_diag {
        &[
            (0, -1, '8'),
            (1, -1, '9'),
            (1, 0, '6'),
            (1, 1, '3'),
            (0, 1, '2'),
            (-1, 1, '1'),
            (-1, 0, '4'),
            (-1, -1, '7'),
        ]
    } else {
        &[(0, -1, '8'), (1, 0, '6'), (0, 1, '2'), (-1, 0, '4')]
    };
    let h_est = |p: [i32; 2]| -> i64 {
        let dx = i64::from((goal[0] - p[0]).abs());
        let dy = i64::from((goal[1] - p[1]).abs());
        if allow_diag { dx.max(dy) } else { dx + dy }
    };
    let mut open: BinaryHeap<Reverse<(i64, usize, [i32; 2])>> = BinaryHeap::new();
    let mut g_score: HashMap<[i32; 2], i64> = HashMap::new();
    let mut came_from: HashMap<[i32; 2], ([i32; 2], char)> = HashMap::new();
    g_score.insert(start, 0);
    open.push(Reverse((h_est(start), 0, start)));
    let mut seq = 1usize;
    let mut expanded = 0usize;
    while let Some(Reverse((_, _, cur))) = open.pop() {
        if cur == goal {
            let mut path_dirs = Vec::new();
            let mut path_pts = Vec::new();
            let mut node = goal;
            while let Some(&(prev, ch)) = came_from.get(&node) {
                path_dirs.push(ch);
                path_pts.push(node);
                node = prev;
            }
            path_dirs.reverse();
            path_pts.reverse();
            if let Some(limit) = max_len
                && limit > 0
                && path_dirs.len() > limit
            {
                return "<<NoPath/TooFar>>".to_owned();
            }
            return if output_pos {
                path_pts
                    .into_iter()
                    .map(|p| format!("{},{}", p[0], p[1]))
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                path_dirs.into_iter().collect()
            };
        }
        expanded += 1;
        if expanded >= max_expansions {
            return "<<NoPath/TooFar>>".to_owned();
        }
        let cur_g = g_score[&cur];
        for &(dx, dy, ch) in dirs {
            let next = [cur[0] + dx, cur[1] + dy];
            let Some(step_cost) = cell_cost(next[0], next[1]) else {
                continue;
            };
            let cand_g = cur_g.saturating_add(step_cost);
            if g_score.get(&next).is_none_or(|&old| cand_g < old) {
                g_score.insert(next, cand_g);
                came_from.insert(next, (cur, ch));
                open.push(Reverse((cand_g + h_est(next), seq, next)));
                seq += 1;
            }
        }
    }
    "<<NoPath>>".to_owned()
}
