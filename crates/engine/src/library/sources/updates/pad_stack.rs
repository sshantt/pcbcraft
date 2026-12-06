//! Reviewed bulk update of every project user referencing a pinned named pad-stack template.
//!
//! External footprint and part definitions remain immutable at their library addresses. Updating a
//! template derives project-owned `project-pad-stack` revisions for affected footprints (and
//! generic native parts without a bound manufacturer selection), preserving locked footprints by
//! default and leaving footprint-level or board-local unlinked pads untouched.
use super::{Catalog, Inventory, Key, Kind, Reference, latest_key};
use crate::{
    CommandError, Project, Session,
    board::{
        Board, Footprint,
        assignment::Assignment,
        clearance::index::Tree,
        definition::{FootprintDefinition, Key as DefinitionKey, PAD_STACK_TEMPLATE_FORMAT, RectPad},
        geometry::Contour,
        padstack::{self, LayerFeature},
        setup::BoardSetup,
        view::CopperLayers,
    },
    library::{
        check_id,
        parts::{PadStackTemplate, PartDefinition},
        sources::ResolvedPart,
    },
    part_instances::{Selection, storage},
    persistence::encode_documents,
    schematic::Point,
};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use uuid::Uuid;

/// Reserved project-only library namespace for footprints and generic parts derived by a
/// pad-stack template update so external library addresses remain immutable and conflict-free.
const PROJECT_PAD_STACK_LIBRARY: &str = "project-pad-stack";

/// Shared loose-end reply cap across all updated placements in one preview.
const MAX_LOOSE_ENDS: usize = 10_240;

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum EndKind {
    TrackStart,
    TrackEnd,
    Via,
}

#[derive(Serialize)]
struct LooseEnd {
    kind: EndKind,
    id: Uuid,
    layer: Option<Uuid>,
    at: Point,
    gap_nm: Option<f64>,
}

struct CopperEnd {
    kind: EndKind,
    id: Uuid,
    layer: Option<Uuid>,
    at: Point,
    radius: f64,
}

impl CopperEnd {
    /// Endpoint cap geometry matching `footprint_delta::End`.
    fn contour(&self) -> Contour {
        Contour::capsule(self.at, self.at, self.radius)
    }
}

struct BoardEnds {
    copper: Vec<CopperEnd>,
    index: Tree,
}

impl BoardEnds {
    /// Index straight track endpoints and through vias once per preview when any copper pad moves
    /// or changes shape/layers.
    fn new(board: &Board) -> Self {
        let copper: Vec<_> = board
            .tracks
            .iter()
            .flat_map(|track| {
                [(EndKind::TrackStart, track.start), (EndKind::TrackEnd, track.end)].map(|(kind, at)| CopperEnd {
                    kind,
                    id: track.id,
                    layer: Some(track.layer),
                    at,
                    radius: track.width_nm as f64 / 2.,
                })
            })
            .chain(board.vias.iter().map(|via| CopperEnd {
                kind: EndKind::Via,
                id: via.id,
                layer: None,
                at: via.at,
                radius: via.diameter_nm as f64 / 2.,
            }))
            .collect();
        let index = Tree::new(copper.iter().map(|end| end.contour().bounds()).collect());
        Self { copper, index }
    }
}

/// Per-layer copper contours of one placed pad so loose-end detection covers uniform and
/// layer-specific pad stacks accurately.
struct PlacedCopper {
    layers: BTreeMap<Uuid, Contour>,
    bounds: Option<[f64; 4]>,
}

impl PlacedCopper {
    /// Resolve every copper layer where `pad` carries copper at `placement`.
    fn resolve(pad: &RectPad, placement: &Footprint, setup: Option<&BoardSetup>) -> Self {
        let Some(setup) = setup else {
            return Self { layers: BTreeMap::new(), bounds: None };
        };
        let CopperLayers::Resolved { layers: resolved, .. } = CopperLayers::resolve(Some(setup), pad.copper, placement.bottom) else {
            return Self { layers: BTreeMap::new(), bounds: None };
        };
        let order = padstack::copper_order(setup);
        let default_contour = pad.land().place_on(pad.center, placement).contour();
        let mut layers: BTreeMap<Uuid, Contour> = resolved.into_iter().map(|id| (id, default_contour.clone())).collect();
        if let Some(stack) = &pad.pad_stack {
            for entry in &stack.copper {
                if let Some(layer_id) = entry.layer.resolve(&order, placement.bottom) {
                    match &entry.feature {
                        LayerFeature::Omitted => {
                            layers.remove(&layer_id);
                        }
                        LayerFeature::Shape { .. } => {
                            if let Some(land) = entry.feature.place_on(pad.center, placement) {
                                layers.insert(layer_id, land.contour());
                            }
                        }
                    }
                }
            }
        }
        let bounds = layers.values().map(Contour::bounds).reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]);
        Self { layers, bounds }
    }

    /// Check whether `end` loses copper contact when moving from `self` to `after`.
    fn lost_contact(&self, end: &CopperEnd, after: &Self) -> Option<LooseEnd> {
        let end_contour = end.contour();
        if let Some(layer) = end.layer {
            let before_contour = self.layers.get(&layer)?;
            if !before_contour.overlaps_segment(end.at, end.at, end.radius) {
                return None;
            }
            let gap_nm = after.layers.get(&layer).map(|contour| contour.gap(&end_contour));
            if gap_nm.is_some_and(|gap| gap <= 0.) {
                return None;
            }
            return Some(LooseEnd { kind: end.kind, id: end.id, layer: end.layer, at: end.at, gap_nm });
        }
        // Through via: check whether it previously contacted any copper layer of this pad and now
        // loses contact across all remaining copper layers.
        let touched_before = self.layers.values().any(|contour| contour.overlaps_segment(end.at, end.at, end.radius));
        if !touched_before {
            return None;
        }
        let mut min_gap: Option<f64> = None;
        for contour in after.layers.values() {
            let gap = contour.gap(&end_contour);
            if gap <= 0. {
                return None;
            }
            min_gap = Some(min_gap.map_or(gap, |best| best.min(gap)));
        }
        Some(LooseEnd { kind: end.kind, id: end.id, layer: None, at: end.at, gap_nm: min_gap })
    }
}

/// Allocate deterministic `project-pad-stack` footprint and part definitions without colliding
/// with any existing pinned definition in `project` or earlier derivations in the same batch.
struct DerivedAllocator {
    existing_footprints: BTreeMap<DefinitionKey, Arc<FootprintDefinition>>,
    derived_footprints: BTreeMap<DefinitionKey, Arc<FootprintDefinition>>,
    existing_parts: BTreeMap<DefinitionKey, Arc<PartDefinition>>,
    derived_parts: BTreeMap<DefinitionKey, Arc<PartDefinition>>,
}

impl DerivedAllocator {
    /// Collect every currently pinned footprint and part definition so derived revisions never
    /// collide with live, baseline, schematic-only or native-part definitions.
    fn from_project(project: &Project) -> Self {
        let mut existing_footprints = project.board.definitions.clone();
        for (key, def) in &project.schematic_packages.definitions {
            existing_footprints.entry(key.clone()).or_insert_with(|| Arc::clone(def));
        }
        let mut existing_parts = BTreeMap::new();
        for component in project.components() {
            if let Some(selection) = &component.part {
                let part = &selection.resolved.definition;
                existing_parts.entry((part.library.clone(), part.id.clone(), part.revision)).or_insert_with(|| Arc::clone(part));
                for fp in selection.resolved.footprints.values() {
                    existing_footprints.entry(fp.key()).or_insert_with(|| Arc::clone(fp));
                }
            }
        }
        Self { existing_footprints, derived_footprints: BTreeMap::new(), existing_parts, derived_parts: BTreeMap::new() }
    }

    /// Derive a project-owned footprint with every pad referencing `from_ref` updated to
    /// `to_template`. Pads with `pad_stack_template: None` or another template are untouched.
    fn derive_footprint(
        &mut self,
        old_def: &FootprintDefinition,
        from_ref: &Reference,
        to_template: &PadStackTemplate,
    ) -> Result<Arc<FootprintDefinition>, String> {
        let old_key = old_def.key();
        if let Some(cached) = self.derived_footprints.get(&old_key) {
            return Ok(Arc::clone(cached));
        }
        let mut next = old_def.clone();
        let mut touched = 0usize;
        for pad in &mut next.pads {
            if pad.pad_stack_template.as_ref() == Some(from_ref) {
                to_template.apply_to_pad(pad);
                touched += 1;
            }
        }
        if touched == 0 {
            return Err("Footprint definition does not reference the selected pad-stack template.".into());
        }
        next.format = PAD_STACK_TEMPLATE_FORMAT.into();
        let derived_id = derived_item_id(&old_def.library, &old_def.id)?;
        next.library = PROJECT_PAD_STACK_LIBRARY.into();
        next.id = derived_id.clone();

        // Reuse an existing identical project-pad-stack revision if one is already pinned.
        let mut max_rev = 0u32;
        for ((lib, id, rev), existing) in &self.existing_footprints {
            if lib == PROJECT_PAD_STACK_LIBRARY && id == &derived_id {
                max_rev = max_rev.max(*rev);
                let mut probe = next.clone();
                probe.revision = *rev;
                if existing.as_ref() == &probe {
                    let reused = Arc::clone(existing);
                    self.derived_footprints.insert(old_key, Arc::clone(&reused));
                    return Ok(reused);
                }
            }
        }
        next.revision = max_rev.checked_add(1).ok_or("Derived footprint revision counter overflowed.")?;
        next.validate()?;
        let arc = Arc::new(next);
        self.existing_footprints.insert(arc.key(), Arc::clone(&arc));
        self.derived_footprints.insert(old_key, Arc::clone(&arc));
        Ok(arc)
    }

    /// Derive a project-owned generic part selection whose footprints referencing `from_ref`
    /// move to their derived `project-pad-stack` counterparts. Manufacturer-bound selections are
    /// refused because their MPN record pins the exact external part revision.
    fn derive_part_selection(
        &mut self,
        selection: &Selection,
        from_ref: &Reference,
        to_template: &Arc<PadStackTemplate>,
        label: &str,
    ) -> Result<Option<Selection>, String> {
        let old_resolved = &selection.resolved;
        let uses_template = old_resolved
            .footprints
            .values()
            .any(|fp| fp.pads.iter().any(|pad| pad.pad_stack_template.as_ref() == Some(from_ref)));
        if !uses_template {
            return Ok(None);
        }
        if selection.manufacturer.is_some() {
            return Err(format!(
                "{label}: This native part carries an orderable manufacturer selection bound to the exact part revision; \
                 update the native part revision or clear the manufacturer selection before updating its pad-stack template."
            ));
        }
        let mut next_def = (*old_resolved.definition).clone();
        let mut next_footprints = BTreeMap::new();
        for (pkg_id, fp) in &old_resolved.footprints {
            let updated_fp = if fp.pads.iter().any(|pad| pad.pad_stack_template.as_ref() == Some(from_ref)) {
                self.derive_footprint(fp, from_ref, to_template)?
            } else {
                Arc::clone(fp)
            };
            if let Some(pkg) = next_def.packages.get_mut(pkg_id) {
                pkg.footprint = Reference { library: updated_fp.library.clone(), id: updated_fp.id.clone(), revision: updated_fp.revision };
            }
            next_footprints.insert(pkg_id.clone(), updated_fp);
        }

        let old_part_key = (
            old_resolved.definition.library.clone(),
            old_resolved.definition.id.clone(),
            old_resolved.definition.revision,
        );
        let derived_part_def = if let Some(cached) = self.derived_parts.get(&old_part_key) {
            Arc::clone(cached)
        } else {
            let derived_id = derived_item_id(&old_resolved.definition.library, &old_resolved.definition.id)?;
            next_def.library = PROJECT_PAD_STACK_LIBRARY.into();
            next_def.id = derived_id.clone();
            let mut max_rev = 0u32;
            let mut found = None;
            for ((lib, id, rev), existing) in &self.existing_parts {
                if lib == PROJECT_PAD_STACK_LIBRARY && id == &derived_id {
                    max_rev = max_rev.max(*rev);
                    let mut probe = next_def.clone();
                    probe.revision = *rev;
                    if existing.as_ref() == &probe {
                        found = Some(Arc::clone(existing));
                        break;
                    }
                }
            }
            let arc = if let Some(reused) = found {
                reused
            } else {
                next_def.revision = max_rev.checked_add(1).ok_or("Derived part revision counter overflowed.")?;
                next_def.validate()?;
                let arc = Arc::new(next_def);
                self.existing_parts.insert((arc.library.clone(), arc.id.clone(), arc.revision), Arc::clone(&arc));
                arc
            };
            self.derived_parts.insert(old_part_key, Arc::clone(&arc));
            arc
        };

        // Rebuild resolved pad_stacks strictly from the derived footprints so pruned templates
        // are not kept artificially alive.
        let mut needed_keys = BTreeSet::new();
        for fp in next_footprints.values() {
            for r in fp.pad_stack_template_refs() {
                needed_keys.insert((r.library, r.id, r.revision));
            }
        }
        let mut next_pad_stacks = BTreeMap::new();
        let to_key = to_template.key();
        for key in needed_keys {
            if key == to_key {
                next_pad_stacks.insert(key, Arc::clone(to_template));
            } else if let Some(existing) = old_resolved.pad_stacks.get(&key) {
                next_pad_stacks.insert(key, Arc::clone(existing));
            } else {
                return Err(format!("Missing pinned pad-stack template {}/{} r{} for derived native part.", key.0, key.1, key.2));
            }
        }
        let resolved = ResolvedPart {
            definition: derived_part_def,
            symbol: old_resolved.symbol.clone(),
            category: old_resolved.category.clone(),
            footprints: next_footprints,
            pad_stacks: next_pad_stacks,
        };
        let next_selection = Selection { resolved: Arc::new(resolved), ..selection.clone() };
        next_selection.validate()?;
        Ok(Some(next_selection))
    }
}

/// Produce a deterministic, valid native ID (`1..=64` `[a-z0-9-]`, no leading/trailing `-`)
/// that remains stable in length across repeated template updates.
fn derived_item_id(library: &str, id: &str) -> Result<String, String> {
    if library == PROJECT_PAD_STACK_LIBRARY {
        check_id(id)?;
        return Ok(id.to_owned());
    }
    let combined = format!("{library}-{id}");
    if combined.len() <= 64 && check_id(&combined).is_ok() {
        return Ok(combined);
    }
    let hash = format!("{:x}", Sha256::digest(format!("{library}/{id}").as_bytes()));
    let suffix = &hash[..8];
    let prefix_max = 64 - 1 - suffix.len();
    let trimmed = combined.chars().take(prefix_max).collect::<String>();
    let prefix = trimmed.trim_end_matches('-');
    let candidate = if prefix.is_empty() { format!("p-{suffix}") } else { format!("{prefix}-{suffix}") };
    check_id(&candidate)?;
    Ok(candidate)
}

/// Compare two pad-stack templates and return the deterministic list of changed physical aspects.
fn describe_template_changes(before: &PadStackTemplate, after: &PadStackTemplate) -> Vec<&'static str> {
    let mut changes = Vec::new();
    if (before.width_nm, before.height_nm) != (after.width_nm, after.height_nm) {
        changes.push("resized");
    }
    if (&before.shape, before.corner_radius_nm) != (&after.shape, after.corner_radius_nm) {
        changes.push("shape");
    }
    if before.copper != after.copper {
        changes.push("copper_layers");
    }
    if before.drill_nm != after.drill_nm || before.plated_slot != after.plated_slot {
        changes.push("drill");
    }
    if before.pad_stack != after.pad_stack {
        changes.push("pad_stack");
    }
    changes
}

/// Describe physical changes on one pad after applying `to_template`.
fn describe_pad_changes(before: &RectPad, after: &RectPad) -> (Vec<&'static str>, bool) {
    let mut changes = Vec::new();
    let resized = (before.width_nm, before.height_nm) != (after.width_nm, after.height_nm);
    let shape = (&before.shape, before.corner_radius_nm) != (&after.shape, after.corner_radius_nm);
    let layers = before.copper != after.copper;
    let drill = before.drill_nm != after.drill_nm || before.plated_slot != after.plated_slot;
    let stack = before.pad_stack != after.pad_stack || before.opposite_copper != after.opposite_copper;
    let copper_stack_changed =
        before.pad_stack.as_ref().map(|s| &s.copper) != after.pad_stack.as_ref().map(|s| &s.copper) || before.opposite_copper != after.opposite_copper;
    if resized {
        changes.push("resized");
    }
    if shape {
        changes.push("shape");
    }
    if layers {
        changes.push("copper_layers");
    }
    if drill {
        changes.push("drill");
    }
    if stack {
        changes.push("pad_stack");
    }
    let check_contact = resized || shape || layers || copper_stack_changed;
    (changes, check_contact)
}

/// Format an immutable footprint definition key as the public JSON address object.
fn footprint_address(key: &DefinitionKey) -> Key {
    Key { library: key.0.clone(), kind: Kind::Footprint, id: key.1.clone(), revision: key.2 }
}

/// Resolve the display reference of a schematic-owned or baseline-retained component.
fn component_reference(project: &Project, ordinal: u64) -> Option<String> {
    project
        .components
        .get(&ordinal)
        .map(|component| component.reference().to_owned())
        .or_else(|| project.board.baseline.as_ref().and_then(|b| b.components.get(&ordinal)).map(|c| c.reference.clone()))
}

struct PlannedPlacementUpdate {
    footprint_id: u64,
    owner: Option<u64>,
    old_key: DefinitionKey,
    new_def: Arc<FootprintDefinition>,
    new_selection: Option<Selection>,
}

struct PlannedAssignmentUpdate {
    component: u64,
    old_key: DefinitionKey,
    new_def: Arc<FootprintDefinition>,
    new_selection: Option<Selection>,
}

struct UpdatePlan {
    from_key: Key,
    to_key: Key,
    from_digest: String,
    to_digest: String,
    template_changes: Vec<&'static str>,
    users: Vec<Value>,
    updated_count: usize,
    updated_pad_count: usize,
    skipped_locked_count: usize,
    skipped_local_only_count: usize,
    loose_end_count: usize,
    candidate: Option<Project>,
}

/// Preview or apply a bulk update for every eligible project user referencing one pinned
/// named pad-stack template revision.
///
/// Preview is read-only and returns the exact affected footprints, per-pad geometry changes,
/// loose copper endpoints, skipped locked or locally-overridden footprints, and a confirmation
/// digest bound to the project revision, catalog generation, target template digest, lock flag
/// and affected change set. Apply revalidates every guard and publishes one atomic undo step.
pub(in crate::library::sources) fn run(session: &mut Session, params: &Value, apply: bool) -> Result<Value, CommandError> {
    let project = session.project.as_deref().ok_or_else(|| CommandError::Unavailable("no project is open".into()))?;
    session.check_revision(params)?;

    let library = params["library"].as_str().unwrap_or_default();
    let definition = params["definition"].as_str().unwrap_or_default();
    check_id(library).and_then(|()| check_id(definition)).map_err(CommandError::InvalidParams)?;
    let definition_revision = params["definition_revision"]
        .as_u64()
        .and_then(|rev| u32::try_from(rev).ok())
        .filter(|&rev| rev > 0)
        .ok_or_else(|| CommandError::InvalidParams("Invalid pad-stack template revision.".into()))?;
    let target_revision = params
        .get("target_revision")
        .map(|value| {
            value
                .as_u64()
                .and_then(|rev| u32::try_from(rev).ok())
                .filter(|&rev| rev > 0)
                .ok_or_else(|| CommandError::InvalidParams("Invalid target pad-stack template revision.".into()))
        })
        .transpose()?;
    if target_revision.is_some_and(|target| target <= definition_revision) {
        return Err(CommandError::InvalidParams("Target revision must be newer than the pinned pad-stack template revision.".into()));
    }
    let include_locked = params["include_locked"] == true;

    let plan = plan_update(project, session.libraries(), library, definition, definition_revision, target_revision, include_locked)?;
    let project_id = project.id();
    let board_id = project.board_target().map(|target| target.board);
    let catalog_generation = session.libraries().generation();
    let baseline_present = project.board.baseline.is_some();
    let preview_digest = (plan.updated_count > 0).then(|| {
        format!(
            "{:x}",
            Sha256::digest(
                json!([
                    project_id,
                    session.revision(),
                    catalog_generation,
                    &plan.from_key,
                    &plan.to_key,
                    &plan.to_digest,
                    include_locked,
                    &plan.users,
                    baseline_present,
                ])
                .to_string()
                .as_bytes()
            )
        )
    });

    if apply {
        let Some(expected_digest) = preview_digest.as_deref() else {
            return Err(CommandError::InvalidParams(if plan.skipped_locked_count > 0 {
                "All footprints using this pad-stack template are locked; pass include_locked: true to update them.".into()
            } else {
                "No eligible linked pads reference this pad-stack template.".into()
            }));
        };
        if params["preview"].as_str() != Some(expected_digest) {
            return Err(CommandError::InvalidParams(
                "Pad-stack template update no longer matches the reviewed preview; preview again.".into(),
            ));
        }
        let candidate = plan
            .candidate
            .ok_or_else(|| CommandError::Unavailable("Prepared pad-stack template update candidate is unavailable.".into()))?;
        let watermarked = Project::with_allocation_watermark(Arc::new(candidate.clone()), project.numeric_id_high_water);
        encode_documents(watermarked).map_err(CommandError::InvalidParams)?;
        session.change(candidate)?;
    }

    Ok(json!({
        "project": project_id,
        "board": board_id,
        "revision": session.revision(),
        "catalog_generation": catalog_generation,
        "from": plan.from_key,
        "to": plan.to_key,
        "from_digest": plan.from_digest,
        "to_digest": plan.to_digest,
        "include_locked": include_locked,
        "template_changes": plan.template_changes,
        "updated_count": plan.updated_count,
        "updated_pad_count": plan.updated_pad_count,
        "skipped_locked_count": plan.skipped_locked_count,
        "skipped_local_only_count": plan.skipped_local_only_count,
        "loose_end_count": plan.loose_end_count,
        "users": plan.users,
        "preview": preview_digest,
        "applied": apply,
    }))
}

/// Resolve the pinned and target templates, classify every project user referencing `from_ref`,
/// compute per-pad deltas and loose copper endpoints, and build + validate the candidate snapshot.
fn plan_update(
    project: &Project,
    catalog: &Catalog,
    library: &str,
    definition: &str,
    definition_revision: u32,
    target_revision: Option<u32>,
    include_locked: bool,
) -> Result<UpdatePlan, CommandError> {
    let invalid = |msg: String| CommandError::InvalidParams(msg);
    let inventory = Inventory::from_project(project).map_err(invalid)?;
    let from_key = Key { library: library.into(), kind: Kind::PadStack, id: definition.into(), revision: definition_revision };
    let from_ref = Reference { library: library.into(), id: definition.into(), revision: definition_revision };
    let from_pinned = inventory
        .item(&from_key)
        .ok_or_else(|| invalid(format!("Pad-stack template {library}/{definition} r{definition_revision} is not pinned in this project.")))?;
    let from_status = inventory.status(from_pinned, catalog);
    if from_status == "Project-only" {
        return Err(invalid("Project-only pad-stack templates have no external source revision to update from.".into()));
    }
    if from_status == "Conflict" {
        return Err(invalid("Pinned pad-stack template conflicts with its loaded immutable address.".into()));
    }
    let from_template = project
        .pad_stacks
        .get(&(from_ref.library.clone(), from_ref.id.clone(), from_ref.revision))
        .cloned()
        .or_else(|| from_pinned.pad_stack())
        .ok_or_else(|| invalid("Pinned pad-stack template record is unavailable.".into()))?;
    let from_digest = format!("{:x}", from_pinned.digest);

    let to_key = match target_revision {
        Some(rev) => Key { revision: rev, ..from_key.clone() },
        None => {
            let latest = latest_key(&from_key, catalog)
                .filter(|key| key.revision > from_key.revision)
                .ok_or_else(|| invalid("No newer loaded revision is available for this pad-stack template.".into()))?;
            latest.clone()
        }
    };
    if catalog.conflicting(&to_key) {
        return Err(invalid("Target pad-stack template revision conflicts across loaded library sources.".into()));
    }
    let to_item = catalog
        .item(&to_key)
        .map_err(|_| invalid(format!("Target pad-stack template {}/{} r{} is not loaded in any library source.", to_key.library, to_key.id, to_key.revision)))?;
    let to_template = to_item.pad_stack().ok_or_else(|| invalid("Target library item is not a pad-stack template.".into()))?;
    if inventory.item(&to_key).is_some_and(|existing| existing.canonical != to_item.canonical)
        || project.pad_stacks.get(&to_template.key()).is_some_and(|existing| existing != &to_template)
    {
        return Err(invalid("Target pad-stack template content conflicts with another project pin at that address.".into()));
    }
    let to_digest = format!("{:x}", to_item.digest);
    let template_changes = describe_template_changes(&from_template, &to_template);

    let mut allocator = DerivedAllocator::from_project(project);
    let mut users = Vec::new();
    let mut placement_updates = Vec::new();
    let mut assignment_updates = Vec::new();
    let mut handled_components = BTreeSet::new();
    let mut updated_count = 0usize;
    let mut updated_pad_count = 0usize;
    let mut skipped_locked_count = 0usize;
    let mut skipped_local_only_count = 0usize;
    let mut loose_end_count = 0usize;
    let mut ends: Option<BoardEnds> = None;

    // 1. Inspect placed footprints on the board in deterministic footprint-ID order.
    if project.board_target().is_some() {
        let mut placements: Vec<&Footprint> = project.board.footprints().iter().collect();
        placements.sort_by_key(|footprint| footprint.id);
        let setup = project.board.setup.as_ref();
        for footprint in placements {
            let Some(old_key) = footprint.key() else {
                continue;
            };
            let Some(old_def) = project.board.definition_for(footprint) else {
                continue;
            };
            let template_pads: Vec<&RectPad> = old_def.pads.iter().filter(|pad| pad.pad_stack_template.as_ref() == Some(&from_ref)).collect();
            if template_pads.is_empty() {
                continue;
            }
            let owner = footprint.schematic_owner();
            let part_instance = owner.map(|id| format!("component-{id}"));
            let reference = owner.and_then(|id| component_reference(project, id)).or_else(|| footprint.board_reference.clone());
            let label = match (&reference, &part_instance) {
                (Some(r), Some(id)) => format!("{r} ({id})"),
                (Some(r), None) => format!("{r} (footprint-{})", footprint.id),
                (None, Some(id)) => id.clone(),
                (None, None) => format!("footprint-{}", footprint.id),
            };
            if let Some(owner_id) = owner {
                handled_components.insert(owner_id);
                if let Some(assignment) = project.board.assignments.get(&owner_id)
                    && assignment.key() != old_key
                {
                    return Err(invalid(format!(
                        "{label}: Placed footprint differs from its assigned package; apply or reconcile the pending package change before updating pad-stack templates."
                    )));
                }
            }

            let mut linked_pads = Vec::new();
            let mut local_pads_unchanged = Vec::new();
            for pad in &template_pads {
                if footprint.pad_overrides.contains_key(&pad.number) {
                    local_pads_unchanged.push(pad.number.clone());
                } else {
                    linked_pads.push(*pad);
                }
            }

            if linked_pads.is_empty() {
                skipped_local_only_count += 1;
                users.push(json!({
                    "status": "skipped_local_only",
                    "placed": true,
                    "locked": footprint.locked,
                    "board_only": footprint.board_reference.is_some(),
                    "pending_removal": footprint.pending_removal(project),
                    "part_instance": part_instance,
                    "reference": reference,
                    "footprint": format!("footprint-{}", footprint.id),
                    "from_footprint": footprint_address(&old_key),
                    "to_footprint": Value::Null,
                    "updated_pads": [],
                    "local_pads_unchanged": local_pads_unchanged,
                    "pads": [],
                }));
                continue;
            }

            if footprint.locked && !include_locked {
                skipped_locked_count += 1;
                users.push(json!({
                    "status": "skipped_locked",
                    "placed": true,
                    "locked": true,
                    "board_only": footprint.board_reference.is_some(),
                    "pending_removal": footprint.pending_removal(project),
                    "part_instance": part_instance,
                    "reference": reference,
                    "footprint": format!("footprint-{}", footprint.id),
                    "from_footprint": footprint_address(&old_key),
                    "to_footprint": Value::Null,
                    "updated_pads": linked_pads.iter().map(|pad| pad.number.as_str()).collect::<Vec<_>>(),
                    "local_pads_unchanged": local_pads_unchanged,
                    "pads": [],
                }));
                continue;
            }

            if !project.board.teardrops.is_empty() {
                return Err(CommandError::Unavailable(crate::board::teardrop::UNSUPPORTED.into()));
            }
            if !local_pads_unchanged.is_empty() && from_template.copper != to_template.copper {
                return Err(invalid(format!(
                    "{label}: Board-local pad override on pad {} uses a different copper binding than the target pad-stack template; reset or update that override first.",
                    local_pads_unchanged[0]
                )));
            }
            if setup.is_none() && to_template.pad_stack.is_some() {
                return Err(CommandError::Unavailable(
                    "Initialize Board Setup (pcb.initialize_board_setup) before updating to a pad-stack template with per-layer overrides: it needs a configured copper stackup."
                        .into(),
                ));
            }

            let new_def = allocator.derive_footprint(old_def, &from_ref, &to_template).map_err(invalid)?;
            let new_selection = match owner.and_then(|id| project.components.get(&id)).and_then(|c| c.part.as_ref()) {
                Some(selection) => allocator.derive_part_selection(selection, &from_ref, &to_template, &label).map_err(invalid)?,
                None => None,
            };

            let mut pad_reports = Vec::new();
            let mut updated_pad_numbers = Vec::new();
            for old_pad in linked_pads {
                let Some(new_pad) = new_def.pads.iter().find(|pad| pad.number == old_pad.number) else {
                    continue;
                };
                let (changes, check_contact) = describe_pad_changes(old_pad, new_pad);
                let mut loose_ends = Vec::new();
                if check_contact && setup.is_some() {
                    let before_copper = PlacedCopper::resolve(old_pad, footprint, setup);
                    let after_copper = PlacedCopper::resolve(new_pad, footprint, setup);
                    if let Some(bounds) = before_copper.bounds {
                        let board_ends = ends.get_or_insert_with(|| BoardEnds::new(&project.board));
                        for idx in board_ends.index.candidates(bounds, 0.) {
                            if let Some(loose) = before_copper.lost_contact(&board_ends.copper[idx], &after_copper) {
                                if loose_end_count == MAX_LOOSE_ENDS {
                                    return Err(CommandError::CapExceeded(format!(
                                        "Pad-stack update preview exceeds the {MAX_LOOSE_ENDS} loose-end row limit; no partial report was returned."
                                    )));
                                }
                                loose_end_count += 1;
                                loose_ends.push(loose);
                            }
                        }
                    }
                }
                updated_pad_numbers.push(old_pad.number.clone());
                pad_reports.push(json!({
                    "number": old_pad.number,
                    "changes": changes,
                    "before_drill_nm": old_pad.drill_nm,
                    "after_drill_nm": new_pad.drill_nm,
                    "before_width_nm": old_pad.width_nm,
                    "after_width_nm": new_pad.width_nm,
                    "before_height_nm": old_pad.height_nm,
                    "after_height_nm": new_pad.height_nm,
                    "loose_ends": loose_ends,
                }));
            }

            updated_count += 1;
            updated_pad_count += updated_pad_numbers.len();
            users.push(json!({
                "status": "update",
                "placed": true,
                "locked": footprint.locked,
                "board_only": footprint.board_reference.is_some(),
                "pending_removal": footprint.pending_removal(project),
                "part_instance": part_instance,
                "reference": reference,
                "footprint": format!("footprint-{}", footprint.id),
                "from_footprint": footprint_address(&old_key),
                "to_footprint": footprint_address(&new_def.key()),
                "updated_pads": updated_pad_numbers,
                "local_pads_unchanged": local_pads_unchanged,
                "pads": pad_reports,
            }));
            placement_updates.push(PlannedPlacementUpdate { footprint_id: footprint.id, owner, old_key, new_def, new_selection });
        }
    }

    // 2. Inspect unplaced package assignments (board assignments without a placement, or
    // schematic-only package assignments when no board exists).
    for (&ordinal, assignment) in project.package_assignments() {
        if handled_components.contains(&ordinal) {
            continue;
        }
        let old_key = assignment.key();
        let Some(old_def) = project.assignment_definition(&old_key) else {
            continue;
        };
        let template_pads: Vec<&RectPad> = old_def.pads.iter().filter(|pad| pad.pad_stack_template.as_ref() == Some(&from_ref)).collect();
        if template_pads.is_empty() {
            continue;
        }
        let part_instance = format!("component-{ordinal}");
        let reference = component_reference(project, ordinal);
        let label = match &reference {
            Some(r) => format!("{r} ({part_instance})"),
            None => part_instance.clone(),
        };
        let new_def = allocator.derive_footprint(old_def, &from_ref, &to_template).map_err(invalid)?;
        let new_selection = match project.components.get(&ordinal).and_then(|c| c.part.as_ref()) {
            Some(selection) => allocator.derive_part_selection(selection, &from_ref, &to_template, &label).map_err(invalid)?,
            None => None,
        };

        let mut pad_reports = Vec::new();
        let mut updated_pad_numbers = Vec::new();
        for old_pad in template_pads {
            let Some(new_pad) = new_def.pads.iter().find(|pad| pad.number == old_pad.number) else {
                continue;
            };
            let (changes, _) = describe_pad_changes(old_pad, new_pad);
            updated_pad_numbers.push(old_pad.number.clone());
            pad_reports.push(json!({
                "number": old_pad.number,
                "changes": changes,
                "before_drill_nm": old_pad.drill_nm,
                "after_drill_nm": new_pad.drill_nm,
                "before_width_nm": old_pad.width_nm,
                "after_width_nm": new_pad.width_nm,
                "before_height_nm": old_pad.height_nm,
                "after_height_nm": new_pad.height_nm,
                "loose_ends": [],
            }));
        }

        updated_count += 1;
        updated_pad_count += updated_pad_numbers.len();
        users.push(json!({
            "status": "update",
            "placed": false,
            "locked": false,
            "board_only": false,
            "pending_removal": false,
            "part_instance": part_instance,
            "reference": reference,
            "footprint": Value::Null,
            "from_footprint": footprint_address(&old_key),
            "to_footprint": footprint_address(&new_def.key()),
            "updated_pads": updated_pad_numbers,
            "local_pads_unchanged": [],
            "pads": pad_reports,
        }));
        assignment_updates.push(PlannedAssignmentUpdate { component: ordinal, old_key, new_def, new_selection });
    }

    let candidate = if updated_count > 0 {
        let mut next = project.clone();
        Arc::make_mut(&mut next.pad_stacks).insert(to_template.key(), Arc::clone(&to_template));
        apply_planned_updates(&mut next, placement_updates, assignment_updates).map_err(invalid)?;
        validate_candidate(&next)?;
        Some(next)
    } else {
        None
    };

    Ok(UpdatePlan {
        from_key,
        to_key,
        from_digest,
        to_digest,
        template_changes,
        users,
        updated_count,
        updated_pad_count,
        skipped_locked_count,
        skipped_local_only_count,
        loose_end_count,
        candidate,
    })
}

/// Apply all planned derived footprint, assignment, baseline and native-part updates to `candidate`,
/// then prune obsolete footprint definitions and unreferenced pad-stack templates.
fn apply_planned_updates(
    candidate: &mut Project,
    placement_updates: Vec<PlannedPlacementUpdate>,
    assignment_updates: Vec<PlannedAssignmentUpdate>,
) -> Result<(), String> {
    let has_board = candidate.board_target().is_some();
    for update in placement_updates {
        let new_key = update.new_def.key();
        {
            let board = Arc::make_mut(&mut candidate.board);
            board.definitions.insert(new_key.clone(), Arc::clone(&update.new_def));
            board.update_pad_stack_footprint(update.footprint_id, &new_key)?;
            if let Some(owner) = update.owner {
                if let Some(assignment) = board.assignments.get_mut(&owner)
                    && assignment.key() == update.old_key
                {
                    assignment.library = new_key.0.clone();
                    assignment.definition = new_key.1.clone();
                    assignment.definition_revision = new_key.2;
                }
                if let Some(baseline) = &mut board.baseline
                    && let Some(historical) = Arc::make_mut(baseline).components.get_mut(&owner)
                    && let Some(package) = &mut historical.package
                    && package.library.as_deref() == Some(update.old_key.0.as_str())
                    && package.definition == update.old_key.1
                    && package.revision == update.old_key.2
                {
                    package.library = Some(new_key.0.clone());
                    package.definition = new_key.1.clone();
                    package.revision = new_key.2;
                }
            }
        }
        if let (Some(owner), Some(selection)) = (update.owner, update.new_selection) {
            let component = Arc::make_mut(&mut candidate.components)
                .get_mut(&owner)
                .ok_or_else(|| format!("Part instance component-{owner} disappeared during preparation."))?;
            component.part = Some(selection);
        }
    }

    for update in assignment_updates {
        let new_key = update.new_def.key();
        if has_board {
            let board = Arc::make_mut(&mut candidate.board);
            board.definitions.insert(new_key.clone(), Arc::clone(&update.new_def));
            if let Some(assignment) = board.assignments.get_mut(&update.component) {
                assignment.library = new_key.0.clone();
                assignment.definition = new_key.1.clone();
                assignment.definition_revision = new_key.2;
            }
            if let Some(baseline) = &mut board.baseline
                && let Some(historical) = Arc::make_mut(baseline).components.get_mut(&update.component)
                && let Some(package) = &mut historical.package
                && package.library.as_deref() == Some(update.old_key.0.as_str())
                && package.definition == update.old_key.1
                && package.revision == update.old_key.2
            {
                package.library = Some(new_key.0.clone());
                package.definition = new_key.1.clone();
                package.revision = new_key.2;
            }
        } else {
            let packages = Arc::make_mut(&mut candidate.schematic_packages);
            packages.definitions.insert(new_key.clone(), Arc::clone(&update.new_def));
            if let Some(assignment) = packages.assignments.get_mut(&update.component) {
                assignment.library = new_key.0.clone();
                assignment.definition = new_key.1.clone();
                assignment.definition_revision = new_key.2;
            }
        }
        if let Some(selection) = update.new_selection {
            let component = Arc::make_mut(&mut candidate.components)
                .get_mut(&update.component)
                .ok_or_else(|| format!("Part instance component-{} disappeared during preparation.", update.component))?;
            component.part = Some(selection);
        }
    }

    if has_board {
        let board = Arc::make_mut(&mut candidate.board);
        let used = board.used_package_keys();
        board.definitions.retain(|key, _| used.contains(key));
    } else {
        let packages = Arc::make_mut(&mut candidate.schematic_packages);
        let used: BTreeSet<_> = packages.assignments.values().map(Assignment::key).collect();
        packages.definitions.retain(|key, _| used.contains(key));
    }
    candidate.prune_pad_stacks();
    Ok(())
}

/// Verify board pad stacks, baseline asset consistency, pinned inventory and native part
/// storage invariants before returning a preview digest or publishing an apply transaction.
fn validate_candidate(candidate: &Project) -> Result<(), CommandError> {
    if candidate.board_target().is_some() {
        padstack::validate_board(&candidate.board).map_err(CommandError::InvalidParams)?;
        if let Some(baseline) = &candidate.board.baseline {
            baseline.validate().map_err(CommandError::InvalidParams)?;
            baseline.validate_assets(candidate).map_err(CommandError::InvalidParams)?;
        }
    }
    Inventory::from_project(candidate).map_err(CommandError::InvalidParams)?;
    storage::validate_project(candidate).map_err(CommandError::InvalidParams)?;
    Ok(())
}
