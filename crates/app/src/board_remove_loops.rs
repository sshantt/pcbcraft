//! Review of Remove Loops: inspect parallel paths, choose retained routes, check reviewed
//! selections, and apply them in one Undo step.
//!
//! Previews and applies run on a background [`Queue<CopperEditJob>`] bound to the originating
//! board snapshot and revision so the UI stays responsive and Cancel drops unfinished work
//! without touching bytes or history.

use crate::{
    Dialog, PcbApp,
    board_drc::jobs::{Queue, Request},
    editor_view::{DocumentTarget, ViewId},
    live_editor::LiveEditor,
};
use egui::{Pos2, Rect, Shape, Stroke, Vec2};
use pcbcraft_chrome::{
    controls, shell,
    units::{self, Unit},
};
use pcbcraft_engine::{
    REMOVE_LOOPS,
    board::{
        arc::{Direction, geometry::ArcGeometry},
        track::{
            MIN_WIDTH_NM,
            preparation::{CopperEditJob, PreparedCopperEdit},
        },
        view::BoardView,
        work,
    },
    schematic::{GRID_NM, Point},
};
use pcbcraft_mcp::live::Editor as _;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Identifier for the non-modal floating Remove Loops review card.
const DIALOG_ID: &str = "remove_loops_dialog";
/// Maximum height of the candidate loops list before scrolling.
const CANDIDATES_HEIGHT: f32 = 256.0;
/// Fixed virtualized row height for each candidate loop card.
const LOOP_ROW_HEIGHT: f32 = 128.0;
/// Maximum height of the exclusions list before scrolling.
const EXCLUSIONS_HEIGHT: f32 = 120.0;
/// Chords per full circle when drawing circular tracks in the review overlay.
const CHORDS_PER_TURN: f64 = 48.0;
/// Shown when the board or revision changed after the preview opened.
const STALE: &str = "Board or revision changed. Cancel and run Remove Loops again.";

/// Which kind of background job is currently running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingKind {
    Preview,
    Apply,
}

/// Which row is currently focused for single-item highlighting and framing on the canvas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Focus {
    Loop(usize),
    Exclusion(usize),
}

/// One straight-track sub-segment span in board coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
struct TrackSpan {
    track: Uuid,
    start: Point,
    end: Point,
}

/// Surviving path reported for one candidate loop.
#[derive(Clone, Debug, Default, Deserialize)]
struct RetainedPath {
    #[serde(default)]
    tracks: Vec<Uuid>,
    #[serde(default)]
    arcs: Vec<Uuid>,
    #[serde(default)]
    vias: Vec<Uuid>,
    #[serde(default)]
    length_nm: u64,
    #[serde(default)]
    track_spans: Vec<TrackSpan>,
}

/// One candidate loop row from `loop_removal.loops`.
#[derive(Clone, Debug, Deserialize)]
struct LoopRow {
    #[serde(default)]
    selection: Option<Uuid>,
    #[serde(default)]
    exclusion: Option<String>,
    #[serde(default)]
    retained: RetainedPath,
    #[serde(default)]
    net: Option<String>,
    #[serde(default)]
    tracks: Vec<Uuid>,
    #[serde(default)]
    track_spans: Vec<TrackSpan>,
    #[serde(default)]
    tail_spans: Vec<TrackSpan>,
    #[serde(default)]
    arcs: Vec<Uuid>,
    #[serde(default)]
    vias: Vec<Uuid>,
    #[serde(default)]
    length_nm: u64,
}

/// One split-track summary entry from `loop_removal.split_tracks`.
#[derive(Clone, Debug, Deserialize)]
struct SplitTrackPreview {
    #[serde(default)]
    #[allow(dead_code)]
    original: Uuid,
}

/// Parsed `loop_removal` preview payload.
#[derive(Clone, Debug, Deserialize)]
struct Preview {
    #[serde(default)]
    loops: Vec<LoopRow>,
    #[serde(default)]
    exclusions: BTreeMap<Uuid, String>,
    #[serde(default)]
    split_tracks: Vec<SplitTrackPreview>,
    #[serde(default)]
    removed_teardrops: Vec<Uuid>,
}

/// Pre-tessellated copper path cached once per preview for bounded per-frame painting.
#[derive(Clone, Debug)]
struct CachedPath {
    layer: String,
    width_nm: i64,
    points: Vec<Point>,
    min: Point,
    max: Point,
}

/// Cached via marker geometry.
#[derive(Clone, Copy, Debug)]
struct CachedVia {
    at: Point,
    diameter_nm: i64,
}

/// Cached geometry and label anchors for one candidate loop row.
#[derive(Clone, Debug, Default)]
struct LoopOverlay {
    retained_paths: Vec<CachedPath>,
    retained_vias: Vec<CachedVia>,
    removed_paths: Vec<CachedPath>,
    removed_vias: Vec<CachedVia>,
    bounds: Option<(Point, Point)>,
    keep_label: Option<Point>,
    remove_label: Option<Point>,
    keep_via_label: Option<Point>,
    remove_via_label: Option<Point>,
}

/// Preformatted, locatable exclusion row.
#[derive(Clone, Debug)]
struct ExclusionRow {
    label: String,
    reason: String,
    paths: Vec<CachedPath>,
    vias: Vec<CachedVia>,
    bounds: Option<(Point, Point)>,
    anchor: Option<Point>,
}

/// De-duplicated overlay geometry and virtualized exclusion rows built once per preview.
#[derive(Clone, Debug, Default)]
struct OverlayCache {
    overview_retained_paths: Vec<CachedPath>,
    overview_retained_vias: Vec<CachedVia>,
    overview_removed_paths: Vec<CachedPath>,
    overview_removed_vias: Vec<CachedVia>,
    loops: Vec<LoopOverlay>,
    exclusions: Vec<ExclusionRow>,
}

/// User-initiated action inside the review dialog.
enum Action {
    Focus(Option<Focus>),
    KeepRetained(usize),
    KeepAlternate(usize),
    UseCanvasSelection,
    ClearKeep,
    Apply,
}

/// Active Remove Loops review bound to one board snapshot and revision.
pub(super) struct Edit {
    pub(super) view: ViewId,
    board: Uuid,
    snapshot: work::Source,
    unit: Unit,
    /// Optional `nets` scope carried from the initial command invocation.
    nets: Option<Value>,
    /// Explicit retained-path segment IDs (`keep_tracks`).
    keep_tracks: BTreeSet<Uuid>,
    /// Reviewed `selection` UUIDs checked by the user for Apply.
    selected: BTreeSet<Uuid>,
    /// Currently focused loop or exclusion row for isolated highlight and framing.
    focus: Option<Focus>,
    queue: Queue<CopperEditJob>,
    next_request: u64,
    pending: Option<(u64, PendingKind)>,
    preview: Option<Preview>,
    cache: OverlayCache,
    error: Option<String>,
    /// Last rendered screen rectangle of the floating review card, for uncovered-canvas framing.
    pub(super) rect: Rect,
}

impl std::fmt::Debug for Edit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoveLoops")
            .field("view", &self.view)
            .field("board", &self.board)
            .field("revision", &self.snapshot.revision())
            .field("selected", &self.selected.len())
            .finish_non_exhaustive()
    }
}

/// Canonical span key so identical segments in either endpoint order de-duplicate.
type SpanKey = (Uuid, i64, i64, i64, i64);

fn canonical_span_key(track: Uuid, start: Point, end: Point) -> SpanKey {
    let a = (start.x_nm, start.y_nm);
    let b = (end.x_nm, end.y_nm);
    if a <= b { (track, a.0, a.1, b.0, b.1) } else { (track, b.0, b.1, a.0, a.1) }
}

fn points_bounds(points: &[Point]) -> (Point, Point) {
    let mut min_x = i64::MAX;
    let mut min_y = i64::MAX;
    let mut max_x = i64::MIN;
    let mut max_y = i64::MIN;
    for &p in points {
        min_x = min_x.min(p.x_nm);
        min_y = min_y.min(p.y_nm);
        max_x = max_x.max(p.x_nm);
        max_y = max_y.max(p.y_nm);
    }
    (Point { x_nm: min_x, y_nm: min_y }, Point { x_nm: max_x, y_nm: max_y })
}

fn extend_bounds(bounds: &mut Option<(Point, Point)>, min: Point, max: Point) {
    match bounds {
        Some((bmin, bmax)) => {
            bmin.x_nm = bmin.x_nm.min(min.x_nm);
            bmin.y_nm = bmin.y_nm.min(min.y_nm);
            bmax.x_nm = bmax.x_nm.max(max.x_nm);
            bmax.y_nm = bmax.y_nm.max(max.y_nm);
        }
        None => *bounds = Some((min, max)),
    }
}

fn via_bounds(via: CachedVia) -> (Point, Point) {
    let half = (via.diameter_nm / 2).max(500_000);
    (
        Point { x_nm: via.at.x_nm.saturating_sub(half), y_nm: via.at.y_nm.saturating_sub(half) },
        Point { x_nm: via.at.x_nm.saturating_add(half), y_nm: via.at.y_nm.saturating_add(half) },
    )
}

fn path_midpoint(path: &CachedPath) -> Option<Point> {
    if path.points.is_empty() {
        return None;
    }
    if path.points.len() == 2 {
        let a = path.points[0];
        let b = path.points[1];
        return Some(Point { x_nm: a.x_nm / 2 + b.x_nm / 2, y_nm: a.y_nm / 2 + b.y_nm / 2 });
    }
    path.points.get(path.points.len() / 2).copied()
}

fn track_len_nm(start: Point, end: Point) -> i64 {
    let dx = (end.x_nm - start.x_nm) as f64;
    let dy = (end.y_nm - start.y_nm) as f64;
    dx.hypot(dy).round() as i64
}

fn cached_straight(board: BoardView<'_>, track_id: Uuid, start: Point, end: Point) -> Option<CachedPath> {
    let index = board.tracks().binary_search_by_key(&track_id, |t| t.id).ok()?;
    let track = &board.tracks()[index];
    let points = vec![start, end];
    let (min, max) = points_bounds(&points);
    Some(CachedPath { layer: track.layer.to_string(), width_nm: track.width_nm, points, min, max })
}

fn cached_arc(board: BoardView<'_>, arc_id: Uuid) -> Option<CachedPath> {
    let arcs = board.arc_tracks();
    let index = arcs.binary_search_by_key(&arc_id, |a| a.id).ok()?;
    let arc = &arcs[index];
    let points = arc_chords(arc.center, arc.start, arc.end, arc.direction);
    let (min, max) = points_bounds(&points);
    Some(CachedPath { layer: arc.layer.to_string(), width_nm: arc.width_nm, points, min, max })
}

fn cached_via(board: BoardView<'_>, via_id: Uuid) -> Option<CachedVia> {
    let index = board.vias().binary_search_by_key(&via_id, |v| v.id).ok()?;
    let via = &board.vias()[index];
    Some(CachedVia { at: via.at, diameter_nm: via.diameter_nm })
}

/// Build the de-duplicated overview, per-loop overlays, and readable exclusion rows once per preview.
fn build_overlay_cache(preview: &Preview, board: BoardView<'_>, unit: Unit) -> OverlayCache {
    let mut cache = OverlayCache::default();
    let mut seen_ret_spans = BTreeSet::new();
    let mut seen_ret_arcs = BTreeSet::new();
    let mut seen_ret_vias = BTreeSet::new();
    let mut seen_rem_spans = BTreeSet::new();
    let mut seen_rem_arcs = BTreeSet::new();
    let mut seen_rem_vias = BTreeSet::new();

    for row in &preview.loops {
        let mut lo = LoopOverlay::default();
        let mut loop_ret_spans = BTreeSet::new();
        let mut loop_rem_spans = BTreeSet::new();

        // Retained straight spans (or whole tracks if span geometry is absent).
        if !row.retained.track_spans.is_empty() {
            for &span in &row.retained.track_spans {
                let key = canonical_span_key(span.track, span.start, span.end);
                if loop_ret_spans.insert(key)
                    && let Some(path) = cached_straight(board, span.track, span.start, span.end)
                {
                    extend_bounds(&mut lo.bounds, path.min, path.max);
                    if seen_ret_spans.insert(key) {
                        cache.overview_retained_paths.push(path.clone());
                    }
                    lo.retained_paths.push(path);
                }
            }
        } else {
            for &id in &row.retained.tracks {
                if let Ok(idx) = board.tracks().binary_search_by_key(&id, |t| t.id) {
                    let track = &board.tracks()[idx];
                    let key = canonical_span_key(id, track.start, track.end);
                    if loop_ret_spans.insert(key)
                        && let Some(path) = cached_straight(board, id, track.start, track.end)
                    {
                        extend_bounds(&mut lo.bounds, path.min, path.max);
                        if seen_ret_spans.insert(key) {
                            cache.overview_retained_paths.push(path.clone());
                        }
                        lo.retained_paths.push(path);
                    }
                }
            }
        }

        // Surviving tails of any straight track split by this loop stay solid on the board.
        for &span in &row.tail_spans {
            let key = canonical_span_key(span.track, span.start, span.end);
            if loop_ret_spans.insert(key)
                && let Some(path) = cached_straight(board, span.track, span.start, span.end)
            {
                extend_bounds(&mut lo.bounds, path.min, path.max);
                if seen_ret_spans.insert(key) {
                    cache.overview_retained_paths.push(path.clone());
                }
                lo.retained_paths.push(path);
            }
        }

        for &id in &row.retained.arcs {
            if let Some(path) = cached_arc(board, id) {
                extend_bounds(&mut lo.bounds, path.min, path.max);
                if seen_ret_arcs.insert(id) {
                    cache.overview_retained_paths.push(path.clone());
                }
                lo.retained_paths.push(path);
            }
        }
        for &id in &row.retained.vias {
            if let Some(via) = cached_via(board, id) {
                let (vmin, vmax) = via_bounds(via);
                extend_bounds(&mut lo.bounds, vmin, vmax);
                if seen_ret_vias.insert(id) {
                    cache.overview_retained_vias.push(via);
                }
                lo.retained_vias.push(via);
            }
        }

        // Proposed removed straight spans, plus any straight track in `row.tracks` not covered by
        // `row.track_spans` (such as collapsed corner stubs or reports without span geometry).
        let mut spanned_tracks = BTreeSet::new();
        for &span in &row.track_spans {
            spanned_tracks.insert(span.track);
            let key = canonical_span_key(span.track, span.start, span.end);
            if loop_rem_spans.insert(key)
                && let Some(path) = cached_straight(board, span.track, span.start, span.end)
            {
                extend_bounds(&mut lo.bounds, path.min, path.max);
                if seen_rem_spans.insert(key) {
                    cache.overview_removed_paths.push(path.clone());
                }
                lo.removed_paths.push(path);
            }
        }
        for &id in &row.tracks {
            if spanned_tracks.contains(&id) {
                continue;
            }
            if let Ok(idx) = board.tracks().binary_search_by_key(&id, |t| t.id) {
                let track = &board.tracks()[idx];
                let key = canonical_span_key(id, track.start, track.end);
                if loop_rem_spans.insert(key)
                    && let Some(path) = cached_straight(board, id, track.start, track.end)
                {
                    extend_bounds(&mut lo.bounds, path.min, path.max);
                    if seen_rem_spans.insert(key) {
                        cache.overview_removed_paths.push(path.clone());
                    }
                    lo.removed_paths.push(path);
                }
            }
        }

        for &id in &row.arcs {
            if let Some(path) = cached_arc(board, id) {
                extend_bounds(&mut lo.bounds, path.min, path.max);
                if seen_rem_arcs.insert(id) {
                    cache.overview_removed_paths.push(path.clone());
                }
                lo.removed_paths.push(path);
            }
        }
        for &id in &row.vias {
            if let Some(via) = cached_via(board, id) {
                let (vmin, vmax) = via_bounds(via);
                extend_bounds(&mut lo.bounds, vmin, vmax);
                if seen_rem_vias.insert(id) {
                    cache.overview_removed_vias.push(via);
                }
                lo.removed_vias.push(via);
            }
        }

        lo.keep_label = lo.retained_paths.get(lo.retained_paths.len() / 2).and_then(path_midpoint);
        lo.remove_label = lo.removed_paths.get(lo.removed_paths.len() / 2).and_then(path_midpoint);
        lo.keep_via_label = lo.retained_vias.first().map(|v| v.at);
        lo.remove_via_label = lo.removed_vias.first().map(|v| v.at);
        cache.loops.push(lo);
    }

    let layer_names: BTreeMap<Uuid, String> =
        board.setup().map(|setup| setup.layers().iter().map(|layer| (layer.id, layer.name.clone())).collect()).unwrap_or_default();
    let layer_label = |id: Uuid| layer_names.get(&id).map(String::as_str).unwrap_or("unknown layer");

    for (&id, reason) in &preview.exclusions {
        let mut paths = Vec::new();
        let mut vias = Vec::new();
        let mut bounds = None;
        let mut anchor = None;
        let label = if let Ok(idx) = board.tracks().binary_search_by_key(&id, |t| t.id) {
            let track = &board.tracks()[idx];
            let len = units::label(track_len_nm(track.start, track.end), unit);
            if let Some(path) = cached_straight(board, id, track.start, track.end) {
                extend_bounds(&mut bounds, path.min, path.max);
                anchor = path_midpoint(&path);
                paths.push(path);
            }
            format!("Track on {} ({len}): {reason}", layer_label(track.layer))
        } else if let Ok(idx) = board.arc_tracks().binary_search_by_key(&id, |a| a.id) {
            let arc = &board.arc_tracks()[idx];
            if let Some(path) = cached_arc(board, id) {
                extend_bounds(&mut bounds, path.min, path.max);
                anchor = path_midpoint(&path);
                paths.push(path);
            }
            format!("Arc on {}: {reason}", layer_label(arc.layer))
        } else if let Some(via) = cached_via(board, id) {
            let x = units::label(via.at.x_nm, unit);
            let y = units::label(via.at.y_nm, unit);
            let (vmin, vmax) = via_bounds(via);
            extend_bounds(&mut bounds, vmin, vmax);
            anchor = Some(via.at);
            vias.push(via);
            format!("Via ({x}, {y}): {reason}")
        } else {
            format!("{id}: {reason}")
        };
        cache.exclusions.push(ExclusionRow { label, reason: reason.clone(), paths, vias, bounds, anchor });
    }

    cache
}

impl Edit {
    /// Stable automation target prefix `remove_loops:<view>`.
    fn scope(&self) -> String {
        format!("remove_loops:{}", self.view.0)
    }

    /// The dialog's Cancel target reported by `editor.inspect`.
    pub(crate) fn dismiss_target(&self) -> String {
        format!("{}:cancel", self.scope())
    }

    /// Whether the board snapshot and revision match the preview's originating state.
    pub(super) fn current(&self, session: &pcbcraft_engine::Session) -> bool {
        self.snapshot.is_current(session)
    }

    /// Whether this review's canvas overlay should draw on `board` right now.
    pub(super) fn matches_board(&self, board: Uuid, session: &pcbcraft_engine::Session) -> bool {
        self.board == board && self.current(session)
    }

    /// Build `pcb.remove_loops` parameters for either a read-only preview or an explicit Apply.
    fn request_params(&self, apply: bool) -> Value {
        let mut object = serde_json::Map::new();
        object.insert("board".into(), json!(self.board));
        object.insert("expected_revision".into(), json!(self.snapshot.revision()));
        if let Some(nets) = &self.nets {
            object.insert("nets".into(), nets.clone());
        }
        if !self.keep_tracks.is_empty() {
            object.insert("keep_tracks".into(), json!(self.keep_tracks));
        }
        if apply {
            object.insert("selected".into(), json!(self.selected));
        } else {
            object.insert("dry_run".into(), json!(true));
        }
        Value::Object(object)
    }

    /// Count eligible candidate rows in the current preview.
    fn eligible_count(&self) -> usize {
        self.preview.as_ref().map_or(0, |preview| preview.loops.iter().filter(|row| row.selection.is_some()).count())
    }

    /// Count active cached overlay items `(retained_copper, removed_copper, retained_vias, removed_vias)`.
    /// Uses the same de-duplicated cache as [`Self::paint_canvas`].
    #[cfg(test)]
    pub(super) fn visible_counts(&self, _board: BoardView<'_>, hidden: &BTreeSet<String>) -> (usize, usize, usize, usize) {
        if self.preview.is_none() {
            return (0, 0, 0, 0);
        }
        match self.focus {
            Some(Focus::Loop(idx)) => {
                let Some(lo) = self.cache.loops.get(idx) else { return (0, 0, 0, 0) };
                (
                    lo.retained_paths.iter().filter(|p| !hidden.contains(&p.layer)).count(),
                    lo.removed_paths.iter().filter(|p| !hidden.contains(&p.layer)).count(),
                    lo.retained_vias.len(),
                    lo.removed_vias.len(),
                )
            }
            Some(Focus::Exclusion(idx)) => {
                let Some(excl) = self.cache.exclusions.get(idx) else { return (0, 0, 0, 0) };
                (excl.paths.iter().filter(|p| !hidden.contains(&p.layer)).count(), 0, excl.vias.len(), 0)
            }
            None => (
                self.cache.overview_retained_paths.iter().filter(|p| !hidden.contains(&p.layer)).count(),
                self.cache.overview_removed_paths.iter().filter(|p| !hidden.contains(&p.layer)).count(),
                self.cache.overview_retained_vias.len(),
                self.cache.overview_removed_vias.len(),
            ),
        }
    }

    /// Straight segments currently scheduled for dashed removal painting on visible layers.
    #[cfg(test)]
    pub(super) fn removed_span_segments(&self, hidden: &BTreeSet<String>) -> Vec<(Point, Point)> {
        let paths = match self.focus {
            Some(Focus::Loop(idx)) => self.cache.loops.get(idx).map_or(&[][..], |lo| &lo.removed_paths),
            Some(Focus::Exclusion(_)) => &[][..],
            None => &self.cache.overview_removed_paths,
        };
        paths.iter().filter(|p| !hidden.contains(&p.layer) && p.points.len() == 2).map(|p| (p.points[0], p.points[1])).collect()
    }

    /// Straight segments currently scheduled for solid retained/staying painting on visible layers.
    #[cfg(test)]
    pub(super) fn retained_span_segments(&self, hidden: &BTreeSet<String>) -> Vec<(Point, Point)> {
        let paths = match self.focus {
            Some(Focus::Loop(idx)) => self.cache.loops.get(idx).map_or(&[][..], |lo| &lo.retained_paths),
            Some(Focus::Exclusion(idx)) => self.cache.exclusions.get(idx).map_or(&[][..], |ex| &ex.paths),
            None => &self.cache.overview_retained_paths,
        };
        paths.iter().filter(|p| !hidden.contains(&p.layer) && p.points.len() == 2).map(|p| (p.points[0], p.points[1])).collect()
    }

    /// Currently focused loop index, if any.
    #[cfg(test)]
    pub(super) fn focused_loop(&self) -> Option<usize> {
        match self.focus {
            Some(Focus::Loop(idx)) => Some(idx),
            _ => None,
        }
    }

    /// Paint solid retained copper, dashed proposed removed copper, distinct via markers,
    /// and matching labels over the board canvas on visible layers.
    /// Uses the pre-built de-duplicated cache and culls off-screen items before allocating.
    pub(super) fn paint_canvas(
        &self,
        painter: &egui::Painter,
        rect: Rect,
        camera: &crate::canvas_camera::Camera,
        _board: BoardView<'_>,
        hidden: &BTreeSet<String>,
    ) {
        if self.preview.is_none() || !rect.is_positive() {
            return;
        }
        let tokens = pcbcraft_chrome::Tokens::get();
        let retained_color = tokens.schematic_wire;
        let removed_color = tokens.error;
        let excluded_color = tokens.schematic_highlight;
        let scale = camera.unit_step() / GRID_NM as f32;

        // Model-space viewport AABB for zero-allocation off-screen culling.
        let corner_a = camera.unsnapped(rect.min, rect);
        let corner_b = camera.unsnapped(rect.max, rect);
        let margin_nm = (24.0 / scale.max(1e-9)).round() as i64;
        let view_min = Point {
            x_nm: corner_a.x_nm.min(corner_b.x_nm).saturating_sub(margin_nm),
            y_nm: corner_a.y_nm.min(corner_b.y_nm).saturating_sub(margin_nm),
        };
        let view_max = Point {
            x_nm: corner_a.x_nm.max(corner_b.x_nm).saturating_add(margin_nm),
            y_nm: corner_a.y_nm.max(corner_b.y_nm).saturating_add(margin_nm),
        };
        let visible_aabb = |min: Point, max: Point, pad_nm: i64| -> bool {
            max.x_nm.saturating_add(pad_nm) >= view_min.x_nm
                && min.x_nm.saturating_sub(pad_nm) <= view_max.x_nm
                && max.y_nm.saturating_add(pad_nm) >= view_min.y_nm
                && min.y_nm.saturating_sub(pad_nm) <= view_max.y_nm
        };

        let paint_path = |path: &CachedPath, color: egui::Color32, dashed: bool, emphasized: bool| {
            if hidden.contains(&path.layer) || !visible_aabb(path.min, path.max, path.width_nm) {
                return;
            }
            let points: Vec<Pos2> = path.points.iter().map(|&point| camera.screen(point, rect)).collect();
            let bounds = Rect::from_points(&points);
            let stroke = Stroke::new(if emphasized { 3.0 } else { 2.0 }, color);
            let width = path.width_nm as f32 * scale;
            if width > stroke.width && rect.intersects(bounds.expand(width)) {
                painter.add(Shape::line(points.clone(), Stroke::new(width, color.gamma_multiply(if emphasized { 0.45 } else { 0.25 }))));
            }
            let collapsed = !points.is_empty() && bounds.width().max(bounds.height()) < 1.0;
            let margin = if collapsed && dashed { 2.5 * stroke.width } else { stroke.width };
            if !rect.intersects(bounds.expand(margin)) {
                return;
            }
            if collapsed {
                if dashed {
                    painter.circle_stroke(bounds.center(), 2.0 * stroke.width, stroke);
                } else {
                    painter.circle_filled(bounds.center(), stroke.width, color);
                }
                return;
            }
            if dashed {
                painter.extend(Shape::dashed_line(&points, stroke, 6.0, 4.0));
            } else {
                painter.add(Shape::line(points, stroke));
            }
        };

        let paint_via = |via: CachedVia, color: egui::Color32, removed: bool, emphasized: bool| {
            let half = via.diameter_nm / 2;
            if !visible_aabb(via.at, via.at, half) {
                return;
            }
            let center = camera.screen(via.at, rect);
            let radius = (via.diameter_nm as f32 * scale * 0.5).max(4.0);
            let stroke = Stroke::new(if emphasized { 2.5 } else { 1.75 }, color);
            if !rect.intersects(Rect::from_center_size(center, Vec2::splat(2.0 * radius + stroke.width))) {
                return;
            }
            painter.circle_filled(center, radius, color.gamma_multiply(if emphasized { 0.45 } else { 0.25 }));
            if removed {
                let edge: Vec<Pos2> = (0..=24).map(|step| center + radius * Vec2::angled(step as f32 * std::f32::consts::TAU / 24.0)).collect();
                painter.extend(Shape::dashed_line(&edge, stroke, 4.0, 3.0));
                let arm = radius * 0.65;
                painter.line_segment([center + Vec2::new(-arm, -arm), center + Vec2::new(arm, arm)], stroke);
                painter.line_segment([center + Vec2::new(-arm, arm), center + Vec2::new(arm, -arm)], stroke);
            } else {
                painter.circle_stroke(center, radius, stroke);
            }
        };

        let paint_badge = |anchor: Point, offset: Vec2, text: &str, color: egui::Color32| {
            let pos = camera.screen(anchor, rect) + offset;
            if !rect.expand(48.0).contains(pos) {
                return;
            }
            let galley = painter.layout_no_wrap(text.to_owned(), egui::FontId::proportional(11.0), color);
            let box_rect = Rect::from_center_size(pos, galley.size() + Vec2::new(8.0, 4.0));
            painter.rect(box_rect, 3.0, tokens.panel.gamma_multiply(0.92), Stroke::new(1.0, color), egui::StrokeKind::Outside);
            painter.galley(box_rect.min + Vec2::new(4.0, 2.0), galley, color);
        };

        match self.focus {
            Some(Focus::Loop(idx)) => {
                if let Some(lo) = self.cache.loops.get(idx) {
                    for path in &lo.retained_paths {
                        paint_path(path, retained_color, false, true);
                    }
                    for &via in &lo.retained_vias {
                        paint_via(via, retained_color, false, true);
                    }
                    for path in &lo.removed_paths {
                        paint_path(path, removed_color, true, true);
                    }
                    for &via in &lo.removed_vias {
                        paint_via(via, removed_color, true, true);
                    }
                    if let Some(pt) = lo.keep_label {
                        paint_badge(pt, Vec2::new(0.0, -14.0), "Keep", retained_color);
                    }
                    if let Some(pt) = lo.remove_label {
                        paint_badge(pt, Vec2::new(0.0, 14.0), "Remove", removed_color);
                    }
                    if let Some(pt) = lo.keep_via_label {
                        paint_badge(pt, Vec2::new(0.0, -18.0), "Keep via", retained_color);
                    }
                    if let Some(pt) = lo.remove_via_label {
                        paint_badge(pt, Vec2::new(0.0, 18.0), "Remove via", removed_color);
                    }
                }
            }
            Some(Focus::Exclusion(idx)) => {
                if let Some(excl) = self.cache.exclusions.get(idx) {
                    for path in &excl.paths {
                        paint_path(path, excluded_color, false, true);
                    }
                    for &via in &excl.vias {
                        paint_via(via, excluded_color, false, true);
                    }
                    if let Some(pt) = excl.anchor {
                        paint_badge(pt, Vec2::new(0.0, -14.0), &format!("Excluded: {}", excl.reason), excluded_color);
                    }
                }
            }
            None => {
                for path in &self.cache.overview_retained_paths {
                    paint_path(path, retained_color, false, false);
                }
                for &via in &self.cache.overview_retained_vias {
                    paint_via(via, retained_color, false, false);
                }
                for path in &self.cache.overview_removed_paths {
                    paint_path(path, removed_color, true, false);
                }
                for &via in &self.cache.overview_removed_vias {
                    paint_via(via, removed_color, true, false);
                }
            }
        }
    }
}

/// Tessellate a circular arc into chords for canvas overlay painting.
fn arc_chords(center: Point, start: Point, end: Point, direction: Direction) -> Vec<Point> {
    let Ok(geometry) = ArcGeometry::from_stroke(center, start, end, direction, MIN_WIDTH_NM) else { return vec![start, end] };
    let turn = match direction {
        Direction::Clockwise => geometry.sweep(),
        Direction::Counterclockwise => -geometry.sweep(),
    };
    let pieces = ((turn.abs() / std::f64::consts::TAU * CHORDS_PER_TURN).ceil() as usize).max(1);
    let between = (1..pieces).map(|piece| {
        let angle = geometry.start_angle() + turn * piece as f64 / pieces as f64;
        let along = |from: i64, part: f64| (from as f64 + geometry.radius() * part).round() as i64;
        Point { x_nm: along(center.x_nm, angle.cos()), y_nm: along(center.y_nm, angle.sin()) }
    });
    std::iter::once(start).chain(between).chain([end]).collect()
}

/// Compact item summary for a retained or proposed-removed path.
fn item_summary(tracks: usize, arcs: usize, vias: usize) -> String {
    let mut parts = Vec::new();
    if tracks > 0 {
        parts.push(if tracks == 1 { "1 track".to_owned() } else { format!("{tracks} tracks") });
    }
    if arcs > 0 {
        parts.push(if arcs == 1 { "1 arc".to_owned() } else { format!("{arcs} arcs") });
    }
    if vias > 0 {
        parts.push(if vias == 1 { "1 via".to_owned() } else { format!("{vias} vias") });
    }
    if parts.is_empty() { "0 items".to_owned() } else { parts.join(", ") }
}

/// Parse an optional UUID array parameter (`keep_tracks`) into a set.
fn parse_uuid_set(value: Option<&Value>) -> BTreeSet<Uuid> {
    value.and_then(Value::as_array).into_iter().flatten().filter_map(|item| item.as_str().and_then(|s| Uuid::parse_str(s).ok())).collect()
}

/// Actions collected during one frame of the Remove Loops review card.
struct DialogActions {
    action: Option<Action>,
    cancel: bool,
}

impl PcbApp {
    /// Open the Remove Loops review from Command Search using the supplied preview parameters.
    /// Validation errors return immediately to Command Search without opening the dialog.
    pub(super) fn begin_remove_loops_from_command(&mut self, ctx: &egui::Context, mut params: Value) -> Result<(), String> {
        if let Some(reason) = (LiveEditor { app: self, ctx }).refusal(REMOVE_LOOPS) {
            return Err(reason);
        }
        if let Some(object) = params.as_object_mut() {
            if !object.contains_key("board")
                && let Some(target) = self.views.active.board.target
            {
                object.insert("board".into(), json!(target.board));
            }
            object.insert("dry_run".into(), json!(true));
        }
        let nets = params.get("nets").cloned();
        let keep_tracks = parse_uuid_set(params.get("keep_tracks"));
        let job = self.session.prepare_copper_edit_owned(REMOVE_LOOPS, params).map_err(|error| error.to_string())?;
        let snapshot = job.source().clone();
        let board = snapshot.target().board;
        // Command Search can start on a schematic or name a different board. Frame and
        // navigate the actual review target, not the document that happened to be open.
        let target = DocumentTarget::Board(snapshot.target());
        if self.views.active.target() != Some(target) {
            self.views
                .open_document(self.views.active.id(), target, &self.session)
                .ok_or_else(|| "Open the board in PCB Layout to review loops.".to_owned())?;
        }
        #[cfg(not(target_arch = "wasm32"))]
        self.views.active.board.compare.leave_earlier();
        let mut queue = Queue::default();
        queue.submit(Request { id: 0, job });
        self.message = None;
        self.dialog = Dialog::RemoveLoops(Box::new(Edit {
            view: self.views.active.id(),
            board,
            snapshot,
            unit: self.preferences.units,
            nets,
            keep_tracks,
            selected: BTreeSet::new(),
            focus: None,
            queue,
            next_request: 1,
            pending: Some((0, PendingKind::Preview)),
            preview: None,
            cache: OverlayCache::default(),
            error: None,
            rect: Rect::NOTHING,
        }));
        self.repaint_editors(ctx);
        Ok(())
    }

    /// Selected straight and circular track IDs on the active board view, when showing `board`.
    fn selected_board_copper_for_keep(&self, board: Uuid) -> BTreeSet<Uuid> {
        let Some(target) = self.views.active.board.target.filter(|target| target.board == board) else {
            return BTreeSet::new();
        };
        let Some(view) = self.session.project().and_then(|project| project.board_view(target)) else {
            return BTreeSet::new();
        };
        self.views
            .active
            .board
            .tracks
            .selected
            .iter()
            .filter(|id| view.tracks().binary_search_by_key(*id, |t| t.id).is_ok() || view.arc_tracks().binary_search_by_key(*id, |a| a.id).is_ok())
            .copied()
            .collect()
    }

    /// Frame the currently focused loop or exclusion in the canvas area left free by the dialog.
    fn frame_remove_loops_focus(&mut self, ctx: &egui::Context, edit: &Edit) {
        let bounds = match edit.focus {
            Some(Focus::Loop(idx)) => edit.cache.loops.get(idx).and_then(|lo| lo.bounds),
            Some(Focus::Exclusion(idx)) => edit.cache.exclusions.get(idx).and_then(|ex| ex.bounds),
            None => None,
        };
        if let Some((min_pt, max_pt)) = bounds
            && let Some(view) = self.views.view_mut(edit.view)
        {
            let a = view.camera.screen(min_pt, Rect::ZERO);
            let b = view.camera.screen(max_pt, Rect::ZERO);
            view.camera.request_frame(Rect::from_two_pos(a, b));
            self.repaint_editors(ctx);
        }
    }

    /// Draw the Remove Loops review dialog, handle retained-path choices and subset selection,
    /// and apply only explicitly checked selections against the preview revision.
    pub(super) fn remove_loops_dialog(&mut self, ctx: &egui::Context, mut edit: Box<Edit>) {
        let current = edit.current(&self.session);
        let mut ready: Option<PreparedCopperEdit> = None;
        if let Some(completion) = edit.queue.poll() {
            if let Some((pending_id, kind)) = edit.pending
                && completion.id == pending_id
            {
                edit.pending = None;
                match completion.report {
                    Ok(Some(Ok(prepared))) => match kind {
                        PendingKind::Preview => {
                            if let Some(loop_removal) = prepared.loop_removal() {
                                let report = loop_removal.report(edit.board, true);
                                match serde_json::from_value::<Preview>(report) {
                                    Ok(preview) => {
                                        let valid: BTreeSet<Uuid> = preview.loops.iter().filter_map(|row| row.selection).collect();
                                        edit.selected.retain(|id| valid.contains(id));
                                        edit.focus = None;
                                        edit.cache = self
                                            .session
                                            .project()
                                            .and_then(|project| project.board_view(edit.snapshot.target()))
                                            .map(|board| build_overlay_cache(&preview, board, edit.unit))
                                            .unwrap_or_default();
                                        edit.preview = Some(preview);
                                        edit.error = None;
                                    }
                                    Err(error) => edit.error = Some(error.to_string()),
                                }
                            } else {
                                edit.error = Some("Loop review returned no report.".into());
                            }
                        }
                        PendingKind::Apply => {
                            if prepared.is_effectful() && prepared.source().is_current(&self.session) {
                                ready = Some(prepared);
                            } else {
                                edit.error = Some(STALE.into());
                            }
                        }
                    },
                    Ok(Some(Err(error))) => edit.error = Some(error.to_string()),
                    Ok(None) => edit.error = Some("Loop review was canceled.".into()),
                    Err(message) => edit.error = Some(message),
                }
            }
            self.repaint_editors(ctx);
        }

        let busy = edit.queue.busy() || ready.is_some();
        let scope = edit.scope();
        let dismiss_target = edit.dismiss_target();
        let canvas_copper = self.selected_board_copper_for_keep(edit.board);
        let eligible = edit.eligible_count();
        let selected_count = edit.selected.len();
        let can_apply = current && !busy && selected_count > 0;
        let mut actions = DialogActions { action: None, cancel: false };
        let state = &mut actions;
        let prev_rect = edit.rect;
        let viewport = ctx.content_rect();
        let margin = 12.0;
        let width = 620.0_f32.min((viewport.width() - 2.0 * margin).max(240.0));
        let max_height = (viewport.height() - 2.0 * margin).max(160.0);
        let default_pos = Pos2::new((viewport.right() - width - margin).max(viewport.left() + margin), viewport.top() + 56.0);
        let mut header_close = false;

        let area_response = egui::Area::new(egui::Id::unique(DIALOG_ID))
            .order(egui::Order::Foreground)
            .default_pos(default_pos)
            .movable(true)
            .constrain(true)
            .show(ctx, |ui| {
                egui::Frame::window(ui.style()).inner_margin(egui::Margin::same(16)).show(ui, |ui| {
                    ui.set_width((width - 32.0).max(200.0));
                    ui.set_max_height(max_height);
                    ui.horizontal(|ui| {
                        ui.strong("Remove Loops");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if controls::named_button(ui, true, "×", format!("{scope}:close")).clicked() {
                                header_close = true;
                            }
                        });
                    });
                    ui.separator();
                    egui::ScrollArea::vertical()
                        .id_salt("remove_loops_body")
                        .max_height((max_height - 104.0).max(120.0))
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            let net_scope = match edit.nets.as_ref().and_then(Value::as_array) {
                                Some(nets) => format!("{} selected net{}", nets.len(), if nets.len() == 1 { "" } else { "s" }),
                                None => "All nets".to_owned(),
                            };
                            let keep_note = if edit.keep_tracks.is_empty() {
                                "no keep_tracks set".to_owned()
                            } else {
                                format!("keep_tracks: {}", edit.keep_tracks.len())
                            };
                            ui.label(format!("Revision {} · {net_scope} · {keep_note}", edit.snapshot.revision()));
                            ui.label(shell::dim(
                                "Canvas: solid = retained/staying, dashed = proposed removal, solid ring = retained via, dashed × = removed via.",
                            ));
                            if let Some(preview) = &edit.preview {
                                ui.label(format!(
                                    "Selected: {selected_count} of {eligible} eligible · Split tracks: {} · Removed teardrops: {}",
                                    preview.split_tracks.len(),
                                    preview.removed_teardrops.len(),
                                ));
                            }

                            if !canvas_copper.is_empty() || !edit.keep_tracks.is_empty() || edit.focus.is_some() {
                                ui.horizontal_wrapped(|ui| {
                                    if !canvas_copper.is_empty()
                                        && controls::named_button(
                                            ui,
                                            current && !busy,
                                            "Use canvas selection as keep_tracks",
                                            format!("{scope}:use_selection"),
                                        )
                                        .clicked()
                                    {
                                        state.action = Some(Action::UseCanvasSelection);
                                    }
                                    if !edit.keep_tracks.is_empty()
                                        && controls::named_button(ui, current && !busy, "Clear keep_tracks", format!("{scope}:clear_keep")).clicked()
                                    {
                                        state.action = Some(Action::ClearKeep);
                                    }
                                    if edit.focus.is_some()
                                        && controls::named_button(ui, true, "Show all loops", format!("{scope}:show_all")).clicked()
                                    {
                                        state.action = Some(Action::Focus(None));
                                    }
                                });
                            }

                            if !current {
                                ui.label(shell::error(STALE));
                            }
                            if busy {
                                let status = match edit.pending {
                                    Some((_, PendingKind::Apply)) => "Applying selected loops…",
                                    _ => "Searching for loops…",
                                };
                                ui.label(status);
                                let fraction = edit.queue.progress().map_or(0.0, |progress| progress.completed as f32 / progress.total.max(1) as f32);
                                controls::progress(ui, "remove_loops", fraction);
                            }
                            if let Some(error) = &edit.error {
                                ui.label(shell::error(error.as_str()));
                            }

                            if let Some(preview) = &edit.preview {
                                ui.add_space(4.0);
                                if preview.loops.is_empty() {
                                    ui.label("No redundant loops found.");
                                } else {
                                    egui::ScrollArea::vertical()
                                        .id_salt("remove_loops_candidates")
                                        .max_height(CANDIDATES_HEIGHT)
                                        .auto_shrink([false, true])
                                        .show_rows(ui, LOOP_ROW_HEIGHT, preview.loops.len(), |ui, rows| {
                                            for index in rows {
                                                let row = &preview.loops[index];
                                                let net = row.net.as_deref().unwrap_or("No net");
                                                let focused = edit.focus == Some(Focus::Loop(index));
                                                ui.allocate_ui_with_layout(
                                                    Vec2::new(ui.available_width(), LOOP_ROW_HEIGHT),
                                                    egui::Layout::top_down(egui::Align::Min),
                                                    |ui| {
                                                        ui.group(|ui| {
                                                            ui.horizontal(|ui| {
                                                                if let Some(selection_id) = row.selection {
                                                                    let mut checked = edit.selected.contains(&selection_id);
                                                                    ui.add_enabled_ui(current && !busy, |ui| {
                                                                        if controls::named_checkbox(
                                                                            ui,
                                                                            &mut checked,
                                                                            &format!("Loop {} · {net}", index + 1),
                                                                            format!("{scope}:select:{index}"),
                                                                        )
                                                                        .changed()
                                                                        {
                                                                            if checked {
                                                                                edit.selected.insert(selection_id);
                                                                            } else {
                                                                                edit.selected.remove(&selection_id);
                                                                            }
                                                                        }
                                                                    });
                                                                    let focus_label = if focused { "Showing" } else { "Show on board" };
                                                                    if controls::named_button(ui, true, focus_label, format!("{scope}:focus:{index}"))
                                                                        .clicked()
                                                                    {
                                                                        state.action = Some(Action::Focus(if focused {
                                                                            None
                                                                        } else {
                                                                            Some(Focus::Loop(index))
                                                                        }));
                                                                    }
                                                                } else if ui
                                                                    .selectable_label(
                                                                        focused,
                                                                        egui::RichText::new(format!("Loop {} · {net}", index + 1)).strong(),
                                                                    )
                                                                    .clicked()
                                                                {
                                                                    state.action =
                                                                        Some(Action::Focus(if focused { None } else { Some(Focus::Loop(index)) }));
                                                                }
                                                            });
                                                            if let Some(selection_id) = row.selection {
                                                                ui.add(
                                                                    egui::Label::new(
                                                                        egui::RichText::new(format!("Selection ID: {selection_id}")).monospace(),
                                                                    )
                                                                    .truncate(),
                                                                );
                                                            }
                                                            let retained_len = units::label(row.retained.length_nm as i64, edit.unit);
                                                            let removed_len = units::label(row.length_nm as i64, edit.unit);
                                                            ui.add(
                                                                egui::Label::new(format!(
                                                                    "Retained (solid): {retained_len} ({})",
                                                                    item_summary(
                                                                        row.retained.tracks.len(),
                                                                        row.retained.arcs.len(),
                                                                        row.retained.vias.len()
                                                                    )
                                                                ))
                                                                .truncate(),
                                                            );
                                                            ui.add(
                                                                egui::Label::new(format!(
                                                                    "Proposed removal (dashed): {removed_len} ({})",
                                                                    item_summary(row.tracks.len(), row.arcs.len(), row.vias.len())
                                                                ))
                                                                .truncate(),
                                                            );
                                                            if let Some(reason) = &row.exclusion {
                                                                ui.add(egui::Label::new(shell::error(format!("Excluded: {reason}"))).truncate());
                                                            }
                                                            let has_retained = !row.retained.tracks.is_empty() || !row.retained.arcs.is_empty();
                                                            let has_alternate = !row.tracks.is_empty() || !row.arcs.is_empty();
                                                            if has_retained || has_alternate {
                                                                ui.horizontal(|ui| {
                                                                    if has_retained
                                                                        && controls::named_button(
                                                                            ui,
                                                                            current && !busy,
                                                                            "Keep retained path",
                                                                            format!("{scope}:keep_retained:{index}"),
                                                                        )
                                                                        .clicked()
                                                                    {
                                                                        state.action = Some(Action::KeepRetained(index));
                                                                    }
                                                                    if has_alternate
                                                                        && controls::named_button(
                                                                            ui,
                                                                            current && !busy,
                                                                            "Keep alternate path",
                                                                            format!("{scope}:keep_alternate:{index}"),
                                                                        )
                                                                        .clicked()
                                                                    {
                                                                        state.action = Some(Action::KeepAlternate(index));
                                                                    }
                                                                });
                                                            }
                                                        });
                                                    },
                                                );
                                            }
                                        });
                                }

                                if !edit.cache.exclusions.is_empty() {
                                    ui.add_space(6.0);
                                    ui.strong(format!("Exclusions ({})", edit.cache.exclusions.len()));
                                    let row_height = ui.text_style_height(&egui::TextStyle::Body) + 6.0;
                                    egui::ScrollArea::vertical()
                                        .id_salt("remove_loops_exclusions")
                                        .max_height(EXCLUSIONS_HEIGHT)
                                        .auto_shrink([false, true])
                                        .show_rows(ui, row_height, edit.cache.exclusions.len(), |ui, rows| {
                                            for index in rows {
                                                let excl = &edit.cache.exclusions[index];
                                                let focused = edit.focus == Some(Focus::Exclusion(index));
                                                if ui
                                                    .add(egui::Button::selectable(focused, excl.label.as_str()).truncate())
                                                    .on_hover_text(&excl.label)
                                                    .clicked()
                                                {
                                                    state.action = Some(Action::Focus(if focused { None } else { Some(Focus::Exclusion(index)) }));
                                                }
                                            }
                                        });
                                }
                            }
                        });
                    ui.separator();
                    ui.horizontal(|ui| {
                        if controls::named_button(ui, can_apply, "Apply", format!("{scope}:apply")).clicked() {
                            state.action = Some(Action::Apply);
                        }
                        state.cancel = controls::named_button(ui, true, "Cancel", dismiss_target.clone()).clicked();
                    });
                });
            });
        edit.rect = area_response.response.rect;
        if edit.rect != prev_rect {
            ctx.request_repaint();
        }
        let closing = header_close || ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape));

        // Even on the frame Apply finishes, dismissal wins over publication.
        if closing || actions.cancel {
            edit.queue.cancel();
            self.repaint_editors(ctx);
            return;
        }

        if current && let Some(prepared) = ready {
            match self.session.commit_copper_edit(prepared) {
                Ok(_) => {
                    self.views.sync(&self.session);
                    self.message = None;
                    self.file_notice = None;
                    self.repaint_editors(ctx);
                    return;
                }
                Err(error) => edit.error = Some(error.to_string()),
            }
        } else if let Some(action) = actions.action {
            match action {
                Action::Focus(next) => {
                    edit.focus = next;
                    self.frame_remove_loops_focus(ctx, &edit);
                    self.repaint_editors(ctx);
                }
                Action::KeepRetained(index) if current => {
                    if let Some(row) = edit.preview.as_ref().and_then(|p| p.loops.get(index)) {
                        for id in row.tracks.iter().chain(&row.arcs) {
                            edit.keep_tracks.remove(id);
                        }
                        edit.keep_tracks.extend(row.retained.tracks.iter().chain(&row.retained.arcs).copied());
                    }
                    self.submit_remove_loops_job(&mut edit, PendingKind::Preview);
                }
                Action::KeepAlternate(index) if current => {
                    if let Some(row) = edit.preview.as_ref().and_then(|p| p.loops.get(index)) {
                        for id in row.retained.tracks.iter().chain(&row.retained.arcs) {
                            edit.keep_tracks.remove(id);
                        }
                        edit.keep_tracks.extend(row.tracks.iter().chain(&row.arcs).copied());
                    }
                    self.submit_remove_loops_job(&mut edit, PendingKind::Preview);
                }
                Action::UseCanvasSelection if current => {
                    edit.keep_tracks = canvas_copper;
                    self.submit_remove_loops_job(&mut edit, PendingKind::Preview);
                }
                Action::ClearKeep if current => {
                    edit.keep_tracks.clear();
                    self.submit_remove_loops_job(&mut edit, PendingKind::Preview);
                }
                Action::Apply if can_apply => {
                    self.submit_remove_loops_job(&mut edit, PendingKind::Apply);
                }
                _ => {}
            }
        }

        if edit.queue.busy() {
            ctx.request_repaint_after(std::time::Duration::from_millis(8));
        }
        self.dialog = Dialog::RemoveLoops(edit);
    }

    /// Submit a preview or apply job for the active Remove Loops review.
    fn submit_remove_loops_job(&self, edit: &mut Edit, kind: PendingKind) {
        let apply = kind == PendingKind::Apply;
        if !apply {
            edit.selected.clear();
            edit.focus = None;
            edit.preview = None;
            edit.cache = OverlayCache::default();
        }
        edit.error = None;
        let params = edit.request_params(apply);
        match self.session.prepare_copper_edit_owned(REMOVE_LOOPS, params) {
            Ok(job) => {
                let id = edit.next_request;
                edit.next_request += 1;
                edit.pending = Some((id, kind));
                edit.queue.submit(Request { id, job });
            }
            Err(error) => edit.error = Some(error.to_string()),
        }
    }
}
