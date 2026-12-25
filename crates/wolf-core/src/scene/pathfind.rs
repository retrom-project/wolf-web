use super::MapScene;
use super::passability::StepCheckOptions;
use super::tick::direction_delta;
use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;

/// Tuning options for [`MapScene::find_path_with_search_options`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathSearchOptions {
    pub half_height: bool,
    pub avoid_events: bool,
    pub local: bool,
    pub allow_diagonal: bool,
    /// `true` for Route `61`/`161` (`+15_000` A* node budget, `GamePro.exe` `0x42d263`).
    pub deep_search: bool,
}

impl MapScene {
    /// Evaluates `op=122 0x40200 <<FIND_PATH_DIR...>>` over the active map passability grid.
    pub fn find_path_dir_query(
        &self,
        actor_id: i32,
        start: [i32; 2],
        goal: [i32; 2],
        allow_diagonal: bool,
        output_pos: bool,
        max_len: Option<usize>,
    ) -> String {
        if self.width == 0 || self.height == 0 {
            return "<<NoMap>> Map Size = 0".to_owned();
        }
        if start == goal {
            return String::new();
        }
        let Some(steps) = self.find_path_with_options(
            actor_id,
            [start[0].saturating_mul(2), start[1].saturating_mul(2)],
            goal,
            false,
            true,
            false,
            allow_diagonal,
        ) else {
            return "<<NoPath>>".to_owned();
        };
        if let Some(limit) = max_len
            && limit > 0
            && steps.len() > limit
        {
            return "<<NoPath/TooFar>>".to_owned();
        }
        if output_pos {
            let mut out = String::new();
            for step in steps {
                if !out.is_empty() {
                    out.push('\n');
                }
                let _ = write!(out, "{},{}", step[0], step[1]);
            }
            out
        } else {
            let mut out = String::with_capacity(steps.len());
            let mut cur = start;
            let mw = self.width as i32;
            let mh = self.height as i32;
            for next in steps {
                let mut dx = next[0] - cur[0];
                let mut dy = next[1] - cur[1];
                if self.loop_axes[0] && dx.abs() > 1 {
                    dx = if dx > 0 { dx - mw } else { dx + mw };
                }
                if self.loop_axes[1] && dy.abs() > 1 {
                    dy = if dy > 0 { dy - mh } else { dy + mh };
                }
                let dir = match (dx.signum(), dy.signum()) {
                    (-1, 1) => '1',
                    (0, 1) => '2',
                    (1, 1) => '3',
                    (-1, 0) => '4',
                    (1, 0) => '6',
                    (-1, -1) => '7',
                    (0, -1) => '8',
                    (1, -1) => '9',
                    _ => continue,
                };
                out.push(dir);
                cur = next;
            }
            out
        }
    }

    /// Bounded A* grid search ported from `wolf-rs/crates/wolf-player/src/native_scene/route/path.rs`
    /// (`429370`): 500 base budget (`- 300` local), 100/101 orthogonal/diagonal step cost,
    /// deterministic priority queue without coordinate tie-breaking drift.
    pub fn find_path(
        &self,
        actor_id: i32,
        start_half: [i32; 2],
        goal_tile: [i32; 2],
        half: bool,
        avoid_events: bool,
        local: bool,
    ) -> Option<VecDeque<[i32; 2]>> {
        self.find_path_with_options(
            actor_id,
            start_half,
            goal_tile,
            half,
            avoid_events,
            local,
            self.directions_for_actor(actor_id) == 8,
        )
    }

    /// Bounded A* grid search with explicit `allow_diagonal` control (normal budget).
    pub fn find_path_with_options(
        &self,
        actor_id: i32,
        start_half: [i32; 2],
        goal_tile: [i32; 2],
        half: bool,
        avoid_events: bool,
        local: bool,
        allow_diagonal: bool,
    ) -> Option<VecDeque<[i32; 2]>> {
        self.find_path_with_search_options(
            actor_id,
            start_half,
            goal_tile,
            PathSearchOptions {
                half_height: half,
                avoid_events,
                local,
                allow_diagonal,
                deep_search: false,
            },
        )
    }

    /// Bounded A* grid search with explicit [`PathSearchOptions`].
    pub fn find_path_with_search_options(
        &self,
        actor_id: i32,
        start_half: [i32; 2],
        goal_tile: [i32; 2],
        opts: PathSearchOptions,
    ) -> Option<VecDeque<[i32; 2]>> {
        let half = opts.half_height;
        let avoid_events = opts.avoid_events;
        let local = opts.local;
        let allow_diagonal = opts.allow_diagonal;
        let deep_search = opts.deep_search;
        let mw = self.width as i32;
        let mh = self.height as i32;
        if !(0..mw).contains(&goal_tile[0]) || !(0..mh).contains(&goal_tile[1]) {
            return None;
        }
        let start = [
            start_half[0] / 2,
            start_half[1] / 2 + i32::from(!half && start_half[1] % 2 == 1),
        ];
        if start == goal_tile {
            return Some(VecDeque::new());
        }
        let delta = [
            i64::from(goal_tile[0]) - i64::from(start_half[0] / 2),
            i64::from(goal_tile[1]) - i64::from(start_half[1] / 2),
        ];
        let extra = if deep_search { 15_000 } else { 0 };
        let budget = (2 * (delta[0] * delta[0] + delta[1] * delta[1]) + 500 + extra
            - if local { 300 } else { 0 })
        .max(0) as usize;
        let dirs: &[i16] = if allow_diagonal {
            &[8, 9, 6, 3, 2, 1, 4, 7]
        } else {
            &[8, 6, 2, 4]
        };
        let heuristic = |p: [i32; 2]| -> i64 {
            let d = [
                axis_dist(goal_tile[0], p[0], mw, self.loop_axes[0]),
                axis_dist(goal_tile[1], p[1], mh, self.loop_axes[1]),
            ];
            if allow_diagonal {
                d[0] * d[0] + d[1] * d[1]
            } else {
                d[0] + d[1]
            }
        };

        let mut open = Vec::new();
        heap_push(
            &mut open,
            OpenNode {
                pos: start,
                priority: heuristic(start),
            },
        );
        let mut dist: BTreeMap<[i32; 2], i64> = BTreeMap::from([(start, 0)]);
        let mut prev: BTreeMap<[i32; 2], [i32; 2]> = BTreeMap::new();

        for _ in 0..budget {
            let current = heap_pop(&mut open)?;
            if current.pos == goal_tile {
                let mut path = VecDeque::from([goal_tile]);
                let mut cur = goal_tile;
                while cur != start {
                    cur = *prev.get(&cur)?;
                    path.push_front(cur);
                    if path.len() > dist.len() {
                        return None;
                    }
                }
                path.pop_front();
                return Some(path);
            }
            let base_cost = dist[&current.pos];
            for &dir in dirs {
                let d = direction_delta(dir);
                let mut next = [current.pos[0] + d[0], current.pos[1] + d[1]];
                if self.loop_axes[0] && mw > 0 {
                    next[0] = next[0].rem_euclid(mw);
                }
                if self.loop_axes[1] && mh > 0 {
                    next[1] = next[1].rem_euclid(mh);
                }
                if !(0..mw).contains(&next[0]) || !(0..mh).contains(&next[1]) {
                    continue;
                }
                let ok = self.can_step(
                    actor_id,
                    [current.pos[0] * 2, current.pos[1] * 2],
                    [next[0] * 2, next[1] * 2],
                    dir,
                    StepCheckOptions {
                        through: false,
                        half_height: half,
                        step_width: 2,
                        avoid_events: avoid_events && next != goal_tile,
                    },
                );
                if !ok {
                    continue;
                }
                let next_cost = base_cost + if d[0] != 0 && d[1] != 0 { 101 } else { 100 };
                if dist.get(&next).is_some_and(|&old| next_cost >= old) {
                    continue;
                }
                dist.insert(next, next_cost);
                prev.insert(next, current.pos);
                heap_push(
                    &mut open,
                    OpenNode {
                        pos: next,
                        priority: next_cost + heuristic(next),
                    },
                );
            }
        }
        None
    }
}

fn axis_dist(a: i32, b: i32, limit: i32, loops: bool) -> i64 {
    let diff = (i64::from(a) - i64::from(b)).abs();
    if loops && limit > 0 {
        diff.min(i64::from(limit) - diff)
    } else {
        diff
    }
}

#[derive(Clone, Copy)]
struct OpenNode {
    pos: [i32; 2],
    priority: i64,
}

fn heap_push(heap: &mut Vec<OpenNode>, node: OpenNode) {
    let mut hole = heap.len();
    heap.push(node);
    while hole > 0 {
        let parent = (hole - 1) / 2;
        if heap[parent].priority <= node.priority {
            break;
        }
        heap[hole] = heap[parent];
        hole = parent;
    }
    heap[hole] = node;
}

fn heap_pop(heap: &mut Vec<OpenNode>) -> Option<OpenNode> {
    let root = *heap.first()?;
    let last = heap.pop()?;
    if heap.is_empty() {
        return Some(root);
    }
    let mut hole = 0;
    while hole * 2 + 1 < heap.len() {
        let left = hole * 2 + 1;
        let right = left + 1;
        let child = if right < heap.len() && heap[right].priority <= heap[left].priority {
            right
        } else {
            left
        };
        heap[hole] = heap[child];
        hole = child;
    }
    while hole > 0 {
        let parent = (hole - 1) / 2;
        if heap[parent].priority <= last.priority {
            break;
        }
        heap[hole] = heap[parent];
        hole = parent;
    }
    heap[hole] = last;
    Some(root)
}
