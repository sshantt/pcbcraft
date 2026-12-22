//! Body and surface geometry in a STEP file that the reader has no decoder for. The reader only
//! visits the solids and surface models it knows, so without this scan a file holding one of
//! them beside, say, a tessellated solid would read as complete.

use std::collections::BTreeSet;

use solidcore_record::step::product::{ItemKind, ProductStructure};
use solidcore_step::p21::{Entity, Exchange, Param};
use solidcore_step::topology::{is_body_item, is_solid_item};

use crate::{ErrorCode, RefusedItem};

/// Solid primitives and models whose type names follow no common pattern.
const BODIES: [&str; 17] = [
    "BLOCK",
    "BOOLEAN_RESULT",
    "BOXED_HALF_SPACE",
    "CONVEX_HEXAHEDRON",
    "ECCENTRIC_CONE",
    "ELLIPSOID",
    "FACETED_PRIMITIVE",
    "FACE_BASED_SURFACE_MODEL",
    "RECTANGULAR_PYRAMID",
    "RIGHT_ANGULAR_WEDGE",
    "RIGHT_CIRCULAR_CONE",
    "RIGHT_CIRCULAR_CYLINDER",
    "SOLID_REPLICA",
    "SPHERE",
    "TESSELLATED_SHELL",
    "TETRAHEDRON",
    "TORUS",
];

/// Surfaces with an extent of their own. An unbounded plane or cylinder in a representation is
/// construction geometry and is left out.
const SURFACES: [&str; 17] = [
    "BEZIER_SURFACE",
    "BOUNDED_SURFACE",
    "B_SPLINE_SURFACE",
    "B_SPLINE_SURFACE_WITH_KNOTS",
    "COMPLEX_TRIANGULATED_FACE",
    "COMPLEX_TRIANGULATED_SURFACE_SET",
    "CUBIC_BEZIER_TRIANGULATED_FACE",
    "CURVE_BOUNDED_SURFACE",
    "QUASI_UNIFORM_SURFACE",
    "RATIONAL_B_SPLINE_SURFACE",
    "RECTANGULAR_COMPOSITE_SURFACE",
    "RECTANGULAR_TRIMMED_SURFACE",
    "TESSELLATED_FACE",
    "TESSELLATED_SURFACE_SET",
    "TRIANGULATED_FACE",
    "TRIANGULATED_SURFACE_SET",
    "UNIFORM_SURFACE",
];

/// Every solid subtype the reader lacks, such as `EXTRUDED_AREA_SOLID` or `TESSELLATED_SOLID`.
fn unsupported_body(name: &str) -> bool {
    BODIES.contains(&name) || name.ends_with("_SOLID") || name.ends_with("_VOLUME") || name.starts_with("SOLID_WITH_")
}

/// A shell or face, which is geometry of its own unless a body uses it.
fn loose_part(name: &str) -> bool {
    name == "CONNECTED_FACE_SET" || is_body_item(name) && !is_solid_item(name)
}

/// The entities a record names directly or in a list.
fn references(params: &[Param]) -> impl Iterator<Item = u64> + '_ {
    params.iter().flat_map(|param| param.as_list().unwrap_or(std::slice::from_ref(param))).filter_map(Param::as_ref_id)
}

/// The first of an entity's record names that `matches`; a complex instance has several.
fn named(entity: &Entity, matches: impl Fn(&str) -> bool) -> Option<&str> {
    entity.records.iter().map(|record| record.name.as_str()).find(|name| matches(name))
}

/// List the unsupported geometry of a file, polling `cancelled` every `batch` entities.
///
/// Bodies, and shells or faces no body uses, are found anywhere in the file. Bare surfaces and
/// triangle sets are common helpers of annotations, so they count only as items (or members of
/// a geometric set) of a representation the product structure reaches, other than construction
/// geometry. A tessellation linked to exact topology only repeats it and is left out.
pub(super) fn find(exchange: &Exchange, structure: &ProductStructure, batch: usize, cancelled: &dyn Fn() -> bool) -> Option<Vec<RefusedItem>> {
    // The shells and faces that a listed body accounts for.
    let mut used: BTreeSet<u64> = BTreeSet::new();
    for (index, (&id, entity)) in exchange.entities.iter().enumerate() {
        if index.is_multiple_of(batch) && cancelled() {
            return None;
        }
        if is_solid_item(entity.name()) {
            used.insert(id);
        }
        for record in &entity.records {
            if is_solid_item(&record.name)
                || matches!(
                    record.name.as_str(),
                    "CLOSED_SHELL"
                        | "OPEN_SHELL"
                        | "ORIENTED_CLOSED_SHELL"
                        | "ORIENTED_OPEN_SHELL"
                        | "ORIENTED_FACE"
                        | "CONNECTED_FACE_SET"
                        | "FACE_BASED_SURFACE_MODEL"
                )
            {
                used.extend(references(&record.params));
            }
        }
    }
    // The link is an attribute of its own, not a member of the face or coordinate lists.
    let repeats_exact = |entity: &Entity| {
        entity.records.iter().any(|record| {
            (record.name.starts_with("TESSELLATED_") || record.name.contains("TRIANGULATED_"))
                && record.params.iter().filter_map(Param::as_ref_id).any(|id| used.contains(&id))
        })
    };
    let refuse = |id: u64, name: &str| RefusedItem {
        entity: id,
        code: ErrorCode::ModelUnsupportedEntity,
        message: format!("{name} geometry is not supported"),
    };
    let mut found = Vec::new();
    for (index, (&id, entity)) in exchange.entities.iter().enumerate() {
        if index.is_multiple_of(batch) && cancelled() {
            return None;
        }
        // The reader recognises a complex instance only by its first record.
        if is_solid_item(entity.name()) {
            continue;
        }
        let body = named(entity, |name| unsupported_body(name) || is_solid_item(name)).filter(|_| !repeats_exact(entity));
        if let Some(name) = body.or_else(|| named(entity, loose_part).filter(|_| !used.contains(&id))) {
            found.push(refuse(id, name));
        }
    }
    let mut visited = 0_usize;
    for representation in structure.representations.iter().filter(|r| r.kind != "CONSTRUCTIVE_GEOMETRY_REPRESENTATION") {
        for item in representation.items.iter().filter(|item| matches!(item.kind, ItemKind::Other(_))) {
            let Some(entity) = exchange.get(item.entity) else { continue };
            let members = entity
                .records
                .iter()
                .filter(|record| matches!(record.name.as_str(), "GEOMETRIC_SET" | "TESSELLATED_GEOMETRIC_SET"))
                .flat_map(|record| references(&record.params));
            for id in std::iter::once(item.entity).chain(members) {
                if visited.is_multiple_of(batch) && cancelled() {
                    return None;
                }
                visited += 1;
                let Some(entity) = exchange.get(id) else { continue };
                if let Some(name) = named(entity, |name| SURFACES.contains(&name)).filter(|_| !repeats_exact(entity)) {
                    found.push(refuse(id, name));
                }
            }
        }
    }
    Some(found)
}
