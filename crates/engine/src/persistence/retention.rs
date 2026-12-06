//! Keep a saved project's exact document bytes where an edit did not change them, so a save
//! with no changes gives zero diff and an edit changes only the documents it touched. Desktop
//! saves, the headless CLI and browser downloads share these checks.

use super::{Documents, ENTRY_POINT, document_format, project_board_path};

/// Replace each freshly encoded document in `documents` with its exact stored bytes from
/// `original` when the edit left it unchanged: `canonical` is the previous snapshot's current
/// encoding, compared document by document. A board document is looked up under `old_board`
/// when it moved to `new_board`. A managed document (entry point, board, sheet or instances)
/// keeps its stored bytes only when its format header matches the fresh encoding's, and a
/// schematic document (`project.json` or `sheets/*`) also requires matching object-UUID presence,
/// so Save upgrades older headers and never mixes UUID-bearing and UUID-less schematic records.
/// Fails only when the canonical entry point's board path cannot be read.
pub fn retain_unchanged_documents(
    documents: &mut Documents,
    canonical: &Documents,
    original: &Documents,
    old_board: Option<&str>,
    new_board: Option<&str>,
) -> Result<(), String> {
    let canonical_board = project_board_path(&canonical[ENTRY_POINT])?;
    for (path, bytes) in documents {
        let is_board = Some(path.as_str()) == new_board;
        let (comparison, source) =
            if is_board { (canonical_board.as_deref().unwrap_or(path), old_board.unwrap_or(path)) } else { (path.as_str(), path.as_str()) };
        if canonical.get(comparison) == Some(bytes)
            && let Some(retained) = original.get(source)
        {
            if bytes == retained {
                continue;
            }
            let managed = is_board || path == ENTRY_POINT || path.starts_with("sheets/") || path.ends_with("/instances.json");
            if !managed || same_managed_schema(path, retained, bytes) {
                bytes.clone_from(retained);
            }
        }
    }
    Ok(())
}

/// One schematic object record's optional `uuid` field, ignoring all other fields.
#[derive(serde::Deserialize)]
struct OptionalUuid {
    #[serde(default)]
    uuid: Option<serde::de::IgnoredAny>,
}

/// Whether any schematic object record in `records` carries a `uuid` field.
fn has_uuid(records: &[OptionalUuid]) -> bool {
    records.iter().any(|record| record.uuid.is_some())
}

/// Format header and component-UUID presence of `project.json`.
fn project_schema(bytes: &[u8]) -> Option<(String, bool)> {
    #[derive(serde::Deserialize)]
    struct ProjectHeader {
        format: String,
        #[serde(default)]
        components: Vec<OptionalUuid>,
    }
    let header: ProjectHeader = serde_json::from_slice(bytes).ok()?;
    Some((header.format, has_uuid(&header.components)))
}

/// Format header and schematic-object-UUID presence of one `sheets/*.json` document.
fn sheet_schema(bytes: &[u8]) -> Option<(String, bool)> {
    #[derive(serde::Deserialize)]
    struct SheetHeader {
        format: String,
        #[serde(default)]
        symbols: Vec<OptionalUuid>,
        #[serde(default)]
        wires: Vec<OptionalUuid>,
        #[serde(default)]
        junctions: Vec<OptionalUuid>,
        #[serde(default)]
        net_labels: Vec<OptionalUuid>,
        #[serde(default)]
        labels: Vec<OptionalUuid>,
        #[serde(default)]
        subsheets: Vec<OptionalUuid>,
    }
    let header: SheetHeader = serde_json::from_slice(bytes).ok()?;
    let uuids = has_uuid(&header.symbols)
        || has_uuid(&header.wires)
        || has_uuid(&header.junctions)
        || has_uuid(&header.net_labels)
        || has_uuid(&header.labels)
        || has_uuid(&header.subsheets);
    Some((header.format, uuids))
}

/// Whether `retained` and `bytes` share the same managed format header and, for schematic
/// documents, the same object-UUID presence.
fn same_managed_schema(path: &str, retained: &[u8], bytes: &[u8]) -> bool {
    if path == ENTRY_POINT {
        return project_schema(retained).is_some_and(|old| project_schema(bytes) == Some(old));
    }
    if path.starts_with("sheets/") {
        return sheet_schema(retained).is_some_and(|old| sheet_schema(bytes) == Some(old));
    }
    document_format(retained).is_some_and(|format| document_format(bytes).as_deref() == Some(format.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        PLACE_RESISTOR, Session,
        persistence::{decode_documents, encode_documents, encode_without_object_ids},
    };
    use serde_json::json;

    /// Even if a caller compares a UUID-bearing canonical snapshot against a UUID-less stored
    /// baseline, retention refuses to substitute UUID-less schematic documents back into a
    /// UUID-bearing save, while non-schematic documents and matching-UUID formatting stay retained.
    #[test]
    fn schematic_retention_refuses_to_drop_object_uuids_for_same_format_documents() {
        let mut session = Session::default();
        session.apply("project.new", &json!({"name": "Retention", "create_board": true})).unwrap();
        let revision = session.revision();
        session.apply(PLACE_RESISTOR, &json!({"x_nm": 0, "y_nm": 0, "expected_revision": revision})).unwrap();
        let snapshot = session.snapshot().unwrap();
        let canonical = encode_documents(snapshot.clone()).unwrap();
        let mut pre_uuid = encode_without_object_ids(&snapshot);
        let board_path = snapshot.board_document_path().unwrap();
        pre_uuid.get_mut(&board_path).unwrap().extend_from_slice(b"\n  ");
        let mut documents = canonical.clone();

        retain_unchanged_documents(&mut documents, &canonical, &pre_uuid, Some(&board_path), Some(&board_path)).unwrap();

        assert_eq!(documents[ENTRY_POINT], canonical[ENTRY_POINT], "project.json must keep its component UUIDs");
        for path in canonical.keys().filter(|path| path.starts_with("sheets/")) {
            assert_eq!(documents[path], canonical[path], "{path} must keep its schematic object UUIDs");
        }
        assert_eq!(documents[&board_path], pre_uuid[&board_path], "unrelated board bytes stay retained");
        let reopened = decode_documents(&documents).unwrap();
        assert!(reopened.saves_object_ids());

        // When UUID presence matches, custom whitespace in schematic documents is still retained.
        let mut formatted = canonical.clone();
        formatted.get_mut(ENTRY_POINT).unwrap().extend_from_slice(b"\n  ");
        for (_, bytes) in formatted.iter_mut().filter(|(path, _)| path.starts_with("sheets/")) {
            bytes.extend_from_slice(b"\n  ");
        }
        let mut retained = canonical.clone();
        retain_unchanged_documents(&mut retained, &canonical, &formatted, Some(&board_path), Some(&board_path)).unwrap();
        assert_eq!(retained[ENTRY_POINT], formatted[ENTRY_POINT]);
        for path in canonical.keys().filter(|path| path.starts_with("sheets/")) {
            assert_eq!(retained[path], formatted[path]);
        }
    }
}
