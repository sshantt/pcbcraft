//! Resumable diagnostics over an immutable captured fill.
use super::*;
use crate::board::rules::Values;
use manufacturability::IslandCheck;

/// One zone or island cursor, retaining findings privately until the walk completes.
pub(in crate::board) struct Diagnostics {
    fill: Arc<Fill>,
    authored_index: BTreeMap<Uuid, usize>,
    clearance: Clearance,
    problems: Vec<Problem>,
    zone: usize,
    island: usize,
    shape: Option<IslandCheck>,
}

impl Diagnostics {
    pub(in crate::board) fn new(view: BoardView<'_>, geometry: &BoardGeometry, rules: Values, fill: Arc<Fill>) -> Result<Self, String> {
        // A successful pour already applied the authoring clearances. Repeat geometry checks
        // only where a request asks for more clearance than the cuts guaranteed.
        let authored_rules = view.effective_rules().values;
        let objects = if rules.clearance_nm > authored_rules.clearance_nm { obstacles(view, geometry)? } else { Vec::new() };
        let inset = (rules.edge_clearance_nm > authored_rules.edge_clearance_nm)
            .then(|| board_region(view)?.offset(-rules.edge_clearance_nm).map_err(|e| e.to_string()))
            .transpose()?;
        // Fabrication writes pours in the placement origin's frame unless an output setup names
        // another origin; rounding to the file's 1 nm grid differs between frames only at
        // half-nanometre ties.
        let frame = view.placement_origin().map_or(super::super::origin::Frame::BOARD_ZERO, |origin| origin.frame());
        let authored_index = view.zones().iter().enumerate().map(|(i, zone)| (zone.id, i)).collect();
        Ok(Self {
            problems: fill.problems.clone(),
            fill,
            authored_index,
            clearance: Clearance { rules, objects, inset, frame },
            zone: 0,
            island: 0,
            shape: None,
        })
    }

    pub(in crate::board) fn window_progress(&self) -> Option<usize> {
        self.shape.as_ref().and_then(IslandCheck::window_progress)
    }

    /// Advance at most one shape unit (angle scan, opening, window, seam unit or scrap),
    /// one previously existing clearance pass for an island, or one cursor transition.
    pub(in crate::board) fn step(&mut self, view: BoardView<'_>, canceled: Option<&AtomicBool>) -> Result<Option<Vec<Problem>>, String> {
        check_cancel(canceled)?;
        let Some(zone) = self.fill.zones.get(self.zone) else { return Ok(Some(std::mem::take(&mut self.problems))) };
        let authored = self.authored_index.get(&zone.id).and_then(|&i| view.zones().get(i)).ok_or("Missing authored fill zone")?;
        let Some(island) = zone.islands.get(self.island) else {
            self.zone += 1;
            self.island = 0;
            return Ok(None);
        };
        let shape = self.shape.get_or_insert_with(|| {
            IslandCheck::new(zone.id, authored.options.min_neck_width_nm.unwrap_or(self.clearance.rules.min_track_width_nm), authored.points[0])
        });
        if !shape.is_done() {
            shape.step(&island.region, &mut self.problems, canceled)?;
        } else {
            let later_zones = &self.fill.zones[self.zone + 1..];
            self.clearance.check(zone, authored, island, later_zones, &mut self.problems, canceled)?;
            self.shape = None;
            self.island += 1;
        }
        Ok(None)
    }
}

struct Clearance {
    rules: Values,
    objects: Vec<Obstacle>,
    inset: Option<Regions>,
    frame: super::super::origin::Frame,
}

impl Clearance {
    fn check(
        &self,
        zone: &ZoneFill,
        authored: &Zone,
        island: &Island,
        later_zones: &[ZoneFill],
        problems: &mut Vec<Problem>,
        canceled: Option<&AtomicBool>,
    ) -> Result<(), String> {
        let (rules, inset, objects) = (self.rules, &self.inset, &self.objects);
        if let Some(inset) = inset
            && !clip(&island.region, inset, Operation::Difference)?.is_empty()
        {
            problems.push(Problem {
                kind: ProblemKind::BoardEdge,
                zone: zone.id,
                message: "Filled copper violates the board-edge clearance.".into(),
                at: authored.points[0],
                items: Vec::new(),
            });
        }
        // Check in the same deterministic priority order used to build the cuts.
        // Expanding the earlier plane also avoids offsetting a more complex low-priority
        // island that was already carved around that plane.
        for other in later_zones.iter().filter(|other| other.net != zone.net && other.layer == zone.layer) {
            let guaranteed = zone.clearance_nm.max(other.clearance_nm);
            if rules.clearance_nm <= guaranteed - CLEARANCE_RESERVE_NM {
                continue;
            }
            for foreign in &other.islands {
                check_cancel(canceled)?;
                if tighter_zone_violation(&island.region, &foreign.region, rules.clearance_nm)? {
                    problems.push(Problem {
                        kind: ProblemKind::Clearance,
                        zone: zone.id,
                        message: "Filled copper violates another zone's clearance.".into(),
                        at: authored.points[0],
                        items: vec![other.id.to_string()],
                    });
                }
            }
        }
        // Check the same island conversion export uses in this frame.
        check_cancel(canceled)?;
        if let Err(refusal) = super::super::fabrication::check_pour_island(&island.region, self.frame) {
            problems.push(Problem {
                kind: ProblemKind::Fabrication,
                zone: zone.id,
                message: format!(
                    "Filled copper cannot be written to Gerber at {}: {} Fabrication export refuses this zone until the copper nearby changes.",
                    refusal.location(),
                    refusal.reason
                ),
                at: refusal.at,
                items: Vec::new(),
            });
        }
        let bounds = island.region.bounds_nm().ok_or("Retained island has no bounds.")?;
        for other in objects.iter().filter(|o| o.net != Some(zone.net) && o.object.layers.contains(&zone.layer)) {
            check_cancel(canceled)?;
            let guaranteed = other.clearance_nm.max(zone.clearance_nm - CLEARANCE_RESERVE_NM);
            if rules.clearance_nm > guaranteed
                && near(bounds, other.object.contour.bounds(), rules.clearance_nm as f64 + cuts::BOUND_RESERVE_NM)
                && intersects_copper(&island.region, &other.object.contour, rules.clearance_nm)
                    .map_err(|e| format!("Could not check clearance to {}: {e}", other.object.name))?
            {
                problems.push(Problem {
                    kind: ProblemKind::Clearance,
                    zone: zone.id,
                    message: "Filled copper violates another net's clearance.".into(),
                    at: other.object.at,
                    items: vec![other.object.name.clone()],
                });
            }
        }
        Ok(())
    }
}

/// Either dilation direction establishes the same pair clearance. Fall back to
/// offsetting the other member when a concave clipped loop cannot be offset.
fn tighter_zone_violation(a: &Regions, b: &Regions, clearance_nm: i64) -> Result<bool, String> {
    if let (Some(x), Some(y)) = (a.bounds_nm(), b.bounds_nm())
        && !near(x, y, clearance_nm as f64 + cuts::BOUND_RESERVE_NM)
    {
        return Ok(false);
    }
    let intersects = |within: &Regions, offsetting: &Regions| {
        let grown = offsetting.offset(clearance_nm).map_err(|e| format!("Could not expand a plane for clearance checking: {e}"))?;
        clip(within, &grown, Operation::Intersection)
            .map(|overlap| !overlap.is_empty())
            .map_err(|e| format!("Could not compare the expanded planes: {e}"))
    };
    intersects(b, a).or_else(|first| intersects(a, b).map_err(|second| format!("{first} / {second}")))
}
