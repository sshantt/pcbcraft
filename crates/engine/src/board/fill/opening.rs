//! Morphological opening and resumable fallback on kernel-sized windows.
use super::{NECK_WINDOW_DEPTH, Operation, Regions, check_cancel, clip, cuts::BOUND_RESERVE_NM, rect};
use crate::board::clearance::index::Tree;
use std::sync::atomic::AtomicBool;

/// Open one island within the whole-profile kernel budget.
pub(super) fn open_island(island: &Regions, r: f64, canceled: Option<&AtomicBool>) -> Result<(Regions, Regions), String> {
    let grown = regrown(island, r, canceled)?;
    check_cancel(canceled)?;
    let kept = clip(&grown, island, Operation::Intersection)?;
    check_cancel(canceled)?;
    Ok((kept, clip(island, &grown, Operation::Difference)?))
}

fn regrown(material: &Regions, r: f64, canceled: Option<&AtomicBool>) -> Result<Regions, String> {
    check_cancel(canceled)?;
    let eroded = material.offset_distance(-r).map_err(|e| format!("Neck removal could not erode the fill: {e}"))?;
    check_cancel(canceled)?;
    eroded.offset_distance(r).map_err(|e| format!("Neck removal could not regrow the fill: {e}"))
}

/// Each step visits at most one window or advances seam merging by one unit. Depth-first
/// order matches the synchronous traversal, including the order of operands at a seam.
pub(super) struct WindowLoss {
    pending: Vec<([i64; 4], u32)>,
    split: u32,
    windows_visited: usize,
    pieces: Vec<Regions>,
    seams: Option<Seams>,
}

impl WindowLoss {
    pub(super) fn new(island: &Regions, split: u32) -> Result<Self, String> {
        let [x0, y0, x1, y1] = island.bounds_nm().ok_or("Zone fill island has no bounds.")?;
        let window = [x0.floor() as i64 - 1, y0.floor() as i64 - 1, x1.ceil() as i64 + 1, y1.ceil() as i64 + 1];
        Ok(Self { pending: vec![(window, 0)], split, windows_visited: 0, pieces: Vec::new(), seams: None })
    }

    pub(super) fn windows_visited(&self) -> usize {
        self.windows_visited
    }

    pub(super) fn step(&mut self, island: &Regions, r: f64, canceled: Option<&AtomicBool>) -> Result<Option<Vec<Regions>>, String> {
        check_cancel(canceled)?;
        let Some((window @ [x0, y0, x1, y1], depth)) = self.pending.pop() else {
            return self.seams.get_or_insert_with(|| Seams::new(std::mem::take(&mut self.pieces))).step(canceled);
        };
        self.windows_visited += 1;
        let divisible = depth < NECK_WINDOW_DEPTH && x1 - x0 >= 2 && y1 - y0 >= 2;
        if depth >= self.split || !divisible {
            let attempt = window_lost(island, r, window, canceled);
            // Cancellation must never turn into a request to subdivide and retry a profile.
            check_cancel(canceled)?;
            match attempt {
                Ok(pieces) => {
                    self.pieces.extend(pieces);
                    return Ok(None);
                }
                Err(error) if !divisible => return Err(error),
                Err(_) => {}
            }
        }
        let (xm, ym) = (x0 + (x1 - x0) / 2, y0 + (y1 - y0) / 2);
        self.pending.extend([[x0, y0, xm, ym], [xm, y0, x1, ym], [x0, ym, xm, y1], [xm, ym, x1, y1]].into_iter().rev().map(|w| (w, depth + 1)));
        Ok(None)
    }
}

/// Opening depends on material within `2r`; pad the window by that distance rounded up
/// plus one nanometre of reserve. Trim to the unpadded window before seam merging.
fn window_lost(island: &Regions, r: f64, [x0, y0, x1, y1]: [i64; 4], canceled: Option<&AtomicBool>) -> Result<Vec<Regions>, String> {
    let margin = (2. * r).ceil() as i64 + 1;
    let local = island
        .intersect_window([x0 - margin, y0 - margin, x1 + margin, y1 + margin])
        .map_err(|e| format!("Neck removal could not cut a fill window: {e}"))?;
    if local.is_empty() {
        return Ok(Vec::new());
    }
    let grown = regrown(&local, r, canceled)?;
    check_cancel(canceled)?;
    let removed = clip(&local, &grown, Operation::Difference).map_err(|e| format!("Neck removal could not separate removed necks: {e}"))?;
    check_cancel(canceled)?;
    let inside = clip(&removed, &rect([x0, y0, x1, y1])?, Operation::Intersection)
        .map_err(|e| format!("Neck removal could not cut removed necks to their window: {e}"))?;
    Ok(inside.islands().collect())
}

/// Index envelopes once. Discover a component a seed or neighbor query at a time, then
/// unite it in the same stable source order as the original batch merge. The kernel's
/// profile budget still bounds an individual union; it cannot be interrupted mid-call.
struct Seams {
    input: std::vec::IntoIter<Regions>,
    pieces: Vec<Regions>,
    bounds: Vec<[f64; 4]>,
    tree: Option<Tree>,
    visited: Vec<bool>,
    seed: usize,
    group: Vec<usize>,
    next: usize,
    merged: Vec<Regions>,
}

impl Seams {
    fn new(pieces: Vec<Regions>) -> Self {
        Self {
            input: pieces.into_iter(),
            pieces: Vec::new(),
            bounds: Vec::new(),
            tree: None,
            visited: Vec::new(),
            seed: 0,
            group: Vec::new(),
            next: 0,
            merged: Vec::new(),
        }
    }

    fn step(&mut self, canceled: Option<&AtomicBool>) -> Result<Option<Vec<Regions>>, String> {
        check_cancel(canceled)?;
        let Some(tree) = &self.tree else {
            if let Some(piece) = self.input.next() {
                if let Some(bounds) = piece.bounds_nm() {
                    self.pieces.push(piece);
                    self.bounds.push(bounds);
                    self.visited.push(false);
                }
            } else {
                self.tree = Some(Tree::new(self.bounds.clone()));
            }
            return Ok(None);
        };
        if let Some(&index) = self.group.get(self.next) {
            for neighbor in tree.candidates(self.bounds[index], BOUND_RESERVE_NM) {
                check_cancel(canceled)?;
                if !std::mem::replace(&mut self.visited[neighbor], true) {
                    self.group.push(neighbor);
                }
            }
            self.next += 1;
        } else if !self.group.is_empty() {
            self.group.sort_unstable();
            let mut shapes = Vec::with_capacity(self.group.len());
            for index in self.group.drain(..) {
                check_cancel(canceled)?;
                shapes.push(std::mem::take(&mut self.pieces[index]));
            }
            self.next = 0;
            let united = if shapes.len() == 1 {
                shapes.pop().unwrap_or_default()
            } else {
                Regions::union_all(&shapes).map_err(|e| format!("Neck removal could not join removed necks across windows: {e}"))?
            };
            check_cancel(canceled)?;
            self.merged.extend(united.islands());
        } else if let Some(visited) = self.visited.get_mut(self.seed) {
            if !std::mem::replace(visited, true) {
                self.group.push(self.seed);
            }
            self.seed += 1;
        } else {
            return Ok(Some(std::mem::take(&mut self.merged)));
        }
        Ok(None)
    }
}
