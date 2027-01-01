//! Three-way merge of two edited copies of one project by object identity.
//!
//! The inputs are the saved documents of a common ancestor and both copies. Objects are matched
//! by their saved IDs, never by position or name. New numbered objects of the second copy that
//! collide with the first copy's get fresh numbers first ([`identity`]); then each document is
//! merged record by record ([`three_way`]). The result is decoded like any opened project, so a
//! combination that no longer fits together is refused as a whole. Nothing is read from or
//! written to disk here, and the inputs are never changed.
//!
//! See `docs/design/multiboard-storage.md`, "Merging allocation metadata".

mod identity;
#[cfg(test)]
mod tests;
mod three_way;

use crate::{
    Project,
    board::update::{self, Baseline, Package},
    design_rules::Rule,
    directives::{AppliedClass, AppliedDirectives, AppliedPair, AppliedRule, Entry},
    nets::{ClassBinding, Pair, State},
    persistence::{
        COMMENT_FLAG_FORMATS, Documents, SIMULATION_SETUP_PATH, UNUSED_DOCUMENT, decode_documents, decode_merge_trial, encode_documents,
        newest_format, oldest_written_format, simulation_setup_flagged,
    },
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    sync::Arc,
};
use three_way::Merger;
use uuid::Uuid;

const ENTRY_POINT: &str = "project.json";

/// One of the two edited copies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    /// The first copy. Its object numbers are kept.
    Ours,
    /// The second copy. Its new object numbers change when they collide.
    Theirs,
}

/// Why two edits cannot both be taken.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cause {
    /// Both copies changed these fields of one object, or the object as a whole when empty.
    Changed(Vec<String>),
    /// One copy deleted what the other changed.
    Deleted(Side),
    /// Parts of both copies have this reference designator.
    Designator(String),
}

/// One conflict, or one that was settled for the chosen side.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conflict {
    /// The object in words, with its ID and, for a part or footprint, its reference.
    pub object: String,
    pub cause: Cause,
}

impl fmt::Display for Conflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let object = &self.object;
        match &self.cause {
            Cause::Changed(fields) if fields.is_empty() => write!(f, "{object} changed on both sides"),
            Cause::Changed(fields) => write!(f, "{object} changed on both sides: {}", fields.join(", ")),
            Cause::Deleted(Side::Ours) => write!(f, "{object} was deleted in ours and changed in theirs"),
            Cause::Deleted(Side::Theirs) => write!(f, "{object} was deleted in theirs and changed in ours"),
            Cause::Designator(reference) => write!(f, "{object} both have the reference {reference}"),
        }
    }
}

/// The result of a merge without open conflicts.
#[derive(Debug)]
pub struct Merged {
    /// The documents to write. The first copy's own bytes when there was nothing to take over.
    pub documents: Documents,
    /// Conflicts that were settled for the preferred side.
    pub settled: Vec<Conflict>,
    /// How many of the second copy's new objects may have new numbers; zero when none collided.
    pub renumbered: u64,
}

/// Why nothing was merged.
#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    /// An input cannot be merged, or the merged project does not fit together.
    Invalid(String),
    /// Edits that need a choice, in document order.
    Conflicts(Vec<Conflict>),
}

impl From<String> for Refusal {
    fn from(message: String) -> Self {
        Self::Invalid(message)
    }
}

/// Parsed documents by path. Files that are not JSON are compared as bytes only.
type Parsed = BTreeMap<String, Value>;

/// Merge `theirs` into `ours`, both edited from `base`. With `prefer`, every conflict is settled
/// for that side and reported; without it any conflict refuses the merge.
///
/// All three must be the same project and store the object number counter, which every project
/// saved since format 8 does. Returns the first copy's documents unchanged when `theirs` has no
/// edits or the same ones.
pub fn merge(base: &Documents, ours: &Documents, theirs: &Documents, prefer: Option<Side>) -> Result<Merged, Refusal> {
    let open = |name: &str, documents: &Documents| decode_documents(documents).map_err(|error| format!("{name} could not be opened: {error}"));
    let (base_project, our_project, their_project) = (open("The base", base)?, open("Ours", ours)?, open("Theirs", theirs)?);
    if our_project.id() != base_project.id() || their_project.id() != base_project.id() {
        return Err(Refusal::Invalid("The three copies are not the same project: their project IDs differ.".into()));
    }
    let unchanged = |documents: &Documents| Merged { documents: documents.clone(), settled: Vec::new(), renumbered: 0 };
    if theirs == base || theirs == ours {
        return Ok(unchanged(ours));
    }
    if ours == base {
        return Ok(unchanged(theirs));
    }

    let (base_json, our_json, mut their_json) = (parse(base)?, parse(ours)?, parse(theirs)?);
    let counter = |name: &str, documents: &Parsed| {
        let value = documents.get(ENTRY_POINT).and_then(|entry| entry["numeric_id_high_water"].as_u64());
        value.ok_or_else(|| format!("{name} has an older format without an object counter. Open and save it once, then merge again."))
    };
    let (from, our_last, their_last) = (counter("The base", &base_json)?, counter("Ours", &our_json)?, counter("Theirs", &their_json)?);
    if our_last < from || their_last < from {
        return Err(Refusal::Invalid("A copy has used fewer object numbers than the base, so it was not edited from that base.".into()));
    }
    let new = identity::Renumber { after: from, last: their_last, shift: our_last - from };
    let renumbered = if new.needed() { their_last - from } else { 0 };
    if new.needed() {
        for (path, document) in &mut their_json {
            new.document(path, document)?;
        }
    }

    // The counter is set below; until then it must not look like an edit.
    if let Some(entry) = their_json.get_mut(ENTRY_POINT) {
        entry["numeric_id_high_water"] = json!(our_last);
    }

    let mut merger = Merger::new(prefer, [&base_json, &our_json, &their_json]);
    let mut merged = Parsed::new();
    let mut documents = Documents::new();
    let paths: BTreeSet<&String> = base.keys().chain(ours.keys()).chain(theirs.keys()).collect();
    for path in paths {
        if path.ends_with(".json") {
            let value = merger.document(path, base_json.get(path), our_json.get(path), their_json.get(path));
            merged.extend(value.map(|value| (path.clone(), value)));
        } else {
            let bytes = merger.bytes(path, base.get(path), ours.get(path), theirs.get(path));
            documents.extend(bytes.or_else(|| embedded_model(path, [ours, theirs])).map(|bytes| (path.clone(), bytes.clone())));
        }
    }
    drop_linked_models(&merged, &mut documents);
    restore_definitions(&mut merged, [&our_json, &their_json]);
    if let Some(entry) = merged.get_mut(ENTRY_POINT) {
        entry["numeric_id_high_water"] = json!(our_last + (their_last - from));
        designators(entry, &our_json, prefer, &mut merger);
    }
    let setup_dropped = drop_exhausted_setup(&mut merged);
    let has_setup = merged.contains_key(SIMULATION_SETUP_PATH);
    let owns_comments = our_project.owns_comments || their_project.owns_comments;
    if let Some(entry) = merged.get_mut(ENTRY_POINT) {
        project_markers(entry, has_setup, owns_comments);
        class_catalog_format(entry);
    }
    reference_numbers(&mut merged, &our_json);
    generated_numbers(&mut merged, &our_json);
    // Open conflicts come first: they need a choice whatever else would refuse the merge. With a
    // preference the pending-update check below still runs before anything is published.
    let (conflicts, settled) = merger.finish();
    if !conflicts.is_empty() {
        return Err(Refusal::Conflicts(conflicts));
    }
    let accepted = accepted_state(&mut merged, [&base_json, &our_json, &their_json], [&our_project, &their_project])?;

    let mut merged_applied: Option<AppliedDirectives> = None;
    for (path, document) in &mut merged {
        if path == "board.json" || path.ends_with("/board.json") {
            // Only newer headers allow the explicit history bit. Carry it outside the trial
            // documents so a downgrade can open under /60, which records it implicitly.
            if let Some(fields) = document.as_object_mut() {
                fields.remove("pad_override_format");
                // Carry merged directive ownership across trial decoding so
                // `reconcile_directive_ownership` can reconcile it against the merged rules,
                // classes and pairs before final validation and encoding.
                if let Some(applied) = fields.remove("applied_directives") {
                    let parsed: AppliedDirectives = serde_json::from_value(applied).map_err(|error| format!("{path}: {error}"))?;
                    if parsed.is_empty() {
                        return Err(Refusal::Invalid(format!("{path}: applied directives require a board and a nonempty record")));
                    }
                    merged_applied = Some(parsed);
                }
            }
            // Disjoint resets can remove the last custom limits even though both inputs used rules/2.
            if let Some(rules) = document.get_mut("rules")
                && let Ok(settings) = serde_json::from_value::<crate::board::rules::Settings>(rules.clone())
            {
                rules["format"] = json!(settings.values.saved_format());
            }
        }
    }
    let dropped_rules = losing_directive_rules(&base_project, &our_project, &their_project, merged_applied.as_ref());
    let dropped_pairs = losing_directive_pairs(&base_project, &our_project, &their_project, merged_applied.as_ref());
    let emptied_pair_paths = drop_losing_directive_artifacts(&mut merged, &dropped_rules, &dropped_pairs);
    for (path, document) in &merged {
        documents.insert(path.clone(), serde_json::to_vec(document).map_err(|error| format!("{path}: {error}"))?);
    }
    let fits = |error| format!("The merged project does not fit together: {error}");
    let mut mixed = mixed_formats(&our_json, &their_json);
    // The project header also states what other documents hold, so it can need another format while
    // both copies have the same one: it may claim the dropped setup document, current and rise
    // targets that were on board-owned nets and that the copies cleared between them, or assets
    // retained only by substitutions. With Embed and variants, even unchanged variant files can
    // need a new header if board or local-library footprints stop packaging the same STEP bytes.
    let instances_changed = mixed.iter().any(|path| path == "instances.json" || path.ends_with("/instances.json"));
    let variants_changed = mixed.iter().any(|path| path.starts_with("variants/"));
    let variant_storage = merged.get(ENTRY_POINT).is_some_and(|entry| !entry["model_storage"].is_null() && !entry["assembly_variants"].is_null());
    let header_changed = setup_dropped || instances_changed || variants_changed || variant_storage || !emptied_pair_paths.is_empty();
    if header_changed && !mixed.iter().any(|path| path == ENTRY_POINT) {
        mixed.push(ENTRY_POINT.to_owned());
    }
    for path in emptied_pair_paths {
        if !mixed.iter().any(|existing| existing == &path) {
            mixed.push(path);
        }
    }
    let mut project = open_merged(&mut documents, &mixed, owns_comments).map_err(fits)?;
    if let Some(applied) = merged_applied {
        Arc::make_mut(&mut Arc::make_mut(&mut project).board).applied_directives = Arc::new(applied);
    }
    // Either copy's claim on the `comments` folder stays, also when no comment is left. A format
    // that was only tried to open the project, such as `/79`, adds no claim of its own.
    if project.owns_comments != owns_comments {
        Arc::make_mut(&mut project).owns_comments = owns_comments;
    }
    // Preserve either copy's history, not the incidental choice of a trial board header.
    let pad_history = our_project.board.pad_override_format || their_project.board.pad_override_format;
    if project.board.pad_override_format != pad_history {
        Arc::make_mut(&mut Arc::make_mut(&mut project).board).pad_override_format = pad_history;
    }
    reconcile_directive_ownership(&base_project, &our_project, &their_project, &mut project);
    if let Some(packages) = accepted {
        project = accept(project, &packages).map_err(fits)?;
    }
    let documents = encode_documents(project).map_err(fits)?;
    decode_documents(&documents).map_err(fits)?;
    Ok(Merged { documents, settled, renumbered })
}

/// Parse every JSON document.
fn parse(documents: &Documents) -> Result<Parsed, String> {
    documents
        .iter()
        .filter(|(path, _)| path.ends_with(".json"))
        .map(|(path, bytes)| serde_json::from_slice(bytes).map(|value| (path.clone(), value)).map_err(|error| format!("{path}: {error}")))
        .collect()
}

/// The folders of pinned library files. A reference names its item but not always its kind, so a
/// name is looked up in each, and [`decode_pruned`] drops what the project does not use.
const LIBRARY_KINDS: &[&str] = &["symbols", "footprints", "parts", "categories", "manufacturer-parts", "models"];

/// Keep a pinned library file that one copy dropped with its last use while the other copy started
/// to use it, with everything it pins in turn: a part's category, footprints and models, say.
/// Files are restored from either copy until every name the merged documents pin is present or
/// found in neither. A file that no merged record names stays dropped.
fn restore_definitions(merged: &mut Parsed, sides: [&Parsed; 2]) {
    let mut used = BTreeSet::new();
    merged.values().for_each(|document| collect_definitions(document, &mut used));
    let mut pending: Vec<String> = used.iter().cloned().collect();
    while let Some(name) = pending.pop() {
        for kind in LIBRARY_KINDS {
            let path = format!("library/{kind}/{name}.json");
            if merged.contains_key(&path) {
                continue;
            }
            let Some(document) = sides.iter().find_map(|side| side.get(&path)) else { continue };
            let mut found = BTreeSet::new();
            collect_definitions(document, &mut found);
            pending.extend(found.into_iter().filter(|name| used.insert(name.clone())));
            merged.insert(path, document.clone());
        }
    }
}

/// The bytes of the embedded 3D model at `path` from whichever copy still carries them, when the
/// merge dropped them. A copy that deleted the last part using a model drops its bytes, while the
/// other copy can have added another part using it. A model's path names the SHA-256 of its
/// bytes, so both copies hold the same bytes. Opening the merged project adopts them only for a
/// surviving Embed record they verify against, and the next save leaves out any other, so bytes
/// restored for a model nothing uses are not written. `None` for any other path.
fn embedded_model<'d>(path: &str, sides: [&'d Documents; 2]) -> Option<&'d Vec<u8>> {
    if !crate::persistence::assets::is_model_asset_path(path) {
        return None;
    }
    sides.into_iter().find_map(|side| side.get(path))
}

/// Remove every embedded 3D model's bytes from `documents` when the merged entry point stores no
/// `model_storage`, so every model is linked: one copy switched to Link and the other left the
/// setting alone, say. A project that links every model holds no model bytes, and its format
/// refuses them, so bytes kept by [`embedded_model`] or added by the other copy would otherwise
/// refuse the merge. With any Embed choice left nothing is removed here; opening the project keeps
/// only the bytes a surviving Embed record uses.
fn drop_linked_models(merged: &Parsed, documents: &mut Documents) {
    let linked = merged.get(ENTRY_POINT).is_some_and(|entry| entry.get("model_storage").is_none_or(Value::is_null));
    if linked {
        documents.retain(|path, _| !crate::persistence::assets::is_model_asset_path(path));
    }
}

/// Drop only pinned definitions the decoder reports as unused. Besides a file restored under
/// the wrong kind, this can be a file both copies still need: clearing different substitutions
/// can remove the last two uses of the same part and model. Other errors still refuse the merge.
fn decode_pruned(documents: &mut Documents) -> Result<Arc<Project>, String> {
    loop {
        let error = match decode_merge_trial(documents) {
            Ok(project) => return Ok(project),
            Err(error) => error,
        };
        let Some(path) = error.strip_suffix(&format!(": {UNUSED_DOCUMENT}")) else { return Err(error) };
        let kind = path.strip_prefix("library/").and_then(|name| name.split_once('/')).map(|(kind, _)| kind);
        if !kind.is_some_and(|kind| LIBRARY_KINDS.contains(&kind)) || documents.remove(path).is_none() {
            return Err(error);
        }
    }
}

/// The documents whose merged format may need to change: both copies hold them with a format of
/// one kind and differ, in that format, such as `pcbcraft-board/69` and `pcbcraft-board/71`, or in
/// their records under one format. Two copies that each deleted a different drawing both save
/// `pcbcraft-sheet/18`, which needs a drawing, while the merged sheet has none.
fn mixed_formats(ours: &Parsed, theirs: &Parsed) -> Vec<String> {
    let family = |format: &str| format.rsplit_once('/').map(|(family, _)| family.to_owned());
    ours.iter()
        .filter_map(|(path, document)| {
            let other = theirs.get(path)?;
            let (left, right) = (document["format"].as_str()?, other["format"].as_str()?);
            (document != other && family(left).is_some() && family(left) == family(right)).then(|| path.clone())
        })
        .collect()
}

/// Open the merged documents. The merge keeps the newer of two formats, but the records of both
/// copies together can need another one: a zone minimum width (format 69) and a zone on several
/// layers (format 70) are both held only by format 75, while a sheet whose drawing one copy
/// deleted and whose wire lock the other removed needs the plain sheet format, older than either.
///
/// When the first attempt fails with an error that names a document in `mixed` (see
/// [`mixed_formats`]), by its file name
/// or its kind of format, that document is tried under the other formats of its kind that this
/// version writes: later ones first, then earlier ones. The first format under which the error
/// no longer names the document is kept, and the next error is handled the same way with every
/// choice so far in place, so several documents can each move to the format they need. Each
/// document changes at most once, which bounds the attempts. Encoding afterwards writes the
/// lowest format that holds the result. Returns the first error when no combination opens; then
/// every header is as merged.
fn open_merged(documents: &mut Documents, mixed: &[String], owns_comments: bool) -> Result<Arc<Project>, String> {
    let first = match decode_pruned(documents) {
        Ok(project) => return Ok(project),
        Err(error) => error,
    };
    let originals: Vec<(String, Vec<u8>)> = mixed.iter().filter_map(|path| Some((path.clone(), documents.get(path)?.clone()))).collect();
    let mut error = first.clone();
    let mut settled = BTreeSet::new();
    'next: loop {
        for (path, original) in &originals {
            if settled.contains(path) || !names_document(&error, path, original) {
                continue;
            }
            let Ok(mut document) = serde_json::from_slice::<Value>(original) else { continue };
            for format in other_formats(document["format"].as_str().unwrap_or_default()) {
                document["format"] = json!(format);
                if path == ENTRY_POINT {
                    project_markers(&mut document, documents.contains_key(SIMULATION_SETUP_PATH), owns_comments);
                }
                documents.insert(path.clone(), serde_json::to_vec(&document).map_err(|failure| format!("{path}: {failure}"))?);
                match decode_pruned(documents) {
                    Ok(project) => return Ok(project),
                    Err(next) if !names_document(&next, path, original) => {
                        settled.insert(path.clone());
                        error = next;
                        continue 'next;
                    }
                    Err(_) => {}
                }
            }
            documents.insert(path.clone(), original.clone());
        }
        break;
    }
    for (path, original) in originals {
        documents.insert(path, original);
    }
    Err(first)
}

/// Remove the merged Simulation setup document when no sheet's setup survives, as when each copy
/// reset a different sheet's setup, and say whether it was removed. A project keeps the document
/// only while it holds a setup, so an empty one would refuse the merge. Any surviving setup keeps
/// the document as merged.
fn drop_exhausted_setup(merged: &mut Parsed) -> bool {
    let exhausted = merged.get(SIMULATION_SETUP_PATH).is_some_and(|document| match document.get("sheets") {
        None | Some(Value::Null) => true,
        Some(Value::Object(sheets)) => sheets.is_empty(),
        Some(Value::Array(sheets)) => sheets.is_empty(),
        Some(_) => false,
    });
    if exhausted {
        merged.remove(SIMULATION_SETUP_PATH);
    }
    exhausted
}

/// Rebuild ownership markers for the candidate format before decoding. Neither copy need
/// have a marker: /74 claims the setup document implicitly and /79 claims the comments folder
/// implicitly, even when its last comment has been deleted.
fn project_markers(entry: &mut Value, has_setup: bool, owns_comments: bool) {
    let format = entry["format"].as_str().unwrap_or_default();
    let setup = has_setup && simulation_setup_flagged(format);
    let comments = owns_comments && COMMENT_FLAG_FORMATS.contains(&format);
    let Some(fields) = entry.as_object_mut() else { return };
    for (key, required) in [("simulation_setup", setup), ("comments", comments)] {
        if required {
            fields.insert(key.into(), json!(true));
        } else {
            fields.remove(key);
        }
    }
}

/// Give the merged net-class catalog the one format its classes select. The merge keeps the newer
/// of two catalog formats, but the classes of both copies together can need another one: a copy
/// that removed every class-to-class clearance and one that added thermal settings need
/// `pcbcraft-net-classes/2`, not `/6`. A catalog that does not parse is left for the decoder to refuse.
fn class_catalog_format(entry: &mut Value) {
    let Some(catalog) = entry.get_mut("net_classes") else { return };
    let Ok(parsed) = serde_json::from_value::<crate::net_classes::Catalog>(catalog.clone()) else { return };
    catalog["format"] = json!(parsed.content_format());
}

/// Whether `error` is about the document at `path`, whose bytes are `bytes`: it names the
/// document's file, such as `board.json`, or its kind of format, such as `pcbcraft-project/`.
fn names_document(error: &str, path: &str, bytes: &[u8]) -> bool {
    let file = path.rsplit('/').next().unwrap_or(path);
    let family = serde_json::from_slice::<Value>(bytes)
        .ok()
        .and_then(|document| document["format"].as_str().and_then(|format| format.split_once('/')).map(|(family, _)| format!("{family}/")));
    error.contains(file) || family.is_some_and(|family| error.contains(&family))
}

/// The formats of the kind of `format` that this version writes, other than `format` itself:
/// the later ones in ascending order, then the earlier ones in descending order. Empty for a
/// tag without a number or of another kind than the project, instances, sheet and board
/// documents.
fn other_formats(format: &str) -> Vec<String> {
    let number = |tag: &str| tag.rsplit_once('/').and_then(|(family, number)| Some((family.to_owned(), number.parse::<u64>().ok()?)));
    let (Some((family, from)), Some((_, newest)), Some((_, oldest))) =
        (number(format), newest_format(format).and_then(number), oldest_written_format(format).and_then(number))
    else {
        return Vec::new();
    };
    (from + 1..=newest).chain((oldest..from).rev()).map(|number| format!("{family}/{number}")).collect()
}

/// Collect `library/name.rN` of every record that pins a library item: a placed symbol or
/// footprint by `library`, `definition` and its revision, or a `{library, id, revision}` reference
/// such as a part, category, manufacturer part or model.
fn collect_definitions(value: &Value, used: &mut BTreeSet<String>) {
    match value {
        Value::Object(fields) => {
            let revision = fields.get("definition_revision").or_else(|| fields.get("revision")).and_then(Value::as_u64);
            let name = fields.get("definition").and_then(Value::as_str).or_else(|| fields.get("id").and_then(Value::as_str));
            if let (Some(library), Some(name), Some(revision)) = (fields.get("library").and_then(Value::as_str), name, revision) {
                used.insert(format!("{library}/{name}.r{revision}"));
            }
            fields.values().for_each(|value| collect_definitions(value, used));
        }
        Value::Array(items) => items.iter().for_each(|value| collect_definitions(value, used)),
        _ => {}
    }
}

/// Report designators that only the merge made ambiguous. A settled one keeps the preferred
/// side's part and gives the other the next free number, so neither part is lost.
fn designators(entry: &mut Value, ours: &Parsed, prefer: Option<Side>, merger: &mut Merger) {
    let Some(parts) = entry["components"].as_array_mut() else { return };
    let ours = ours.get(ENTRY_POINT).and_then(|entry| entry["components"].as_array()).into_iter().flatten();
    let ours: BTreeMap<Option<u64>, &Value> = ours.map(|part| (part["id"].as_u64(), &part["reference"])).collect();
    let mut holders: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (index, part) in parts.iter().enumerate() {
        holders.entry(part["reference"].as_str().unwrap_or_default().to_owned()).or_default().push(index);
    }
    let mut taken: BTreeSet<String> = holders.keys().cloned().collect();
    for (reference, indices) in holders.iter().filter(|(_, indices)| indices.len() > 1) {
        // The second copy gave a part this reference unless the first copy already shows it there.
        let theirs = |index: usize| ours.get(&parts[index]["id"].as_u64()) != Some(&&parts[index]["reference"]);
        let (second, first): (Vec<usize>, Vec<usize>) = indices.iter().copied().partition(|index| theirs(*index));
        if first.is_empty() || second.is_empty() {
            continue;
        }
        let names = indices.iter().map(|index| format!("component-{}", parts[*index]["id"])).collect::<Vec<_>>().join(" and ");
        merger.report(Conflict { object: names, cause: Cause::Designator(reference.clone()) });
        let moved = match prefer {
            Some(Side::Theirs) => first,
            Some(Side::Ours) => second,
            None => continue,
        };
        let prefix = reference.trim_end_matches(|c: char| c.is_ascii_digit()).to_owned();
        for index in moved {
            let Some(number) = (1_u64..).find(|number| !taken.contains(&format!("{prefix}{number}"))) else { continue };
            let free = format!("{prefix}{number}");
            parts[index]["reference"] = json!(free);
            taken.insert(free);
        }
    }
}

/// Each part also has an automatic number that is unique among the parts with its prefix, whatever
/// reference it shows. Both copies gave their new parts the same ones. The first copy keeps its
/// numbers and the other parts move past the highest, so the next new part continues from there.
fn reference_numbers(merged: &mut Parsed, ours: &Parsed) {
    let prefixes: BTreeMap<String, String> = merged
        .iter()
        .filter_map(|(path, document)| {
            let name = path.strip_prefix("library/symbols/")?.strip_suffix(".json")?;
            Some((name.to_owned(), document["reference_prefix"].as_str()?.to_owned()))
        })
        .collect();
    let prefix = |part: &Value| {
        let name = format!("{}/{}.r{}", part["library"].as_str()?, part["definition"].as_str()?, part["definition_revision"]);
        prefixes.get(&name).cloned()
    };
    let known: BTreeSet<u64> =
        ours.get(ENTRY_POINT).and_then(|entry| entry["components"].as_array()).into_iter().flatten().filter_map(|part| part["id"].as_u64()).collect();
    let Some(parts) = merged.get_mut(ENTRY_POINT).and_then(|entry| entry["components"].as_array_mut()) else { return };
    let mut used: BTreeMap<String, BTreeSet<u64>> = BTreeMap::new();
    let (first, second): (Vec<&mut Value>, Vec<&mut Value>) =
        parts.iter_mut().partition(|part| part["id"].as_u64().is_some_and(|id| known.contains(&id)));
    for part in first.into_iter().chain(second) {
        let (Some(prefix), Some(number)) = (prefix(part), part["reference_number"].as_u64()) else { continue };
        let used = used.entry(prefix).or_default();
        if !used.insert(number) {
            let next = used.last().map_or(1, |last| last + 1);
            used.insert(next);
            part["reference_number"] = json!(next);
        }
    }
}

/// The registry that holds net records: with the board's instances, or in the project document.
fn registries(documents: &mut Parsed) -> impl Iterator<Item = &mut Value> {
    documents.values_mut().filter_map(|document| {
        let owner = if document.get("schematic_instances").is_some() { &mut document["schematic_instances"] } else { document };
        owner.get_mut("net_registry")?.get_mut("records")
    })
}

/// Generated net numbers are allocated like object numbers, so both copies use the same ones for
/// their new nets. The first copy keeps its numbers and the other nets move past the highest.
fn generated_numbers(merged: &mut Parsed, ours: &Parsed) {
    let mut ours = ours.clone();
    let kept: BTreeMap<String, u64> = registries(&mut ours)
        .flat_map(|records| records.as_array().into_iter().flatten())
        .filter_map(|record| Some((record["id"].as_str()?.to_owned(), record["generated_number"].as_u64()?)))
        .collect();
    for records in registries(merged) {
        let Some(records) = records.as_array_mut() else { continue };
        let mut last = records.iter().filter_map(|record| record["generated_number"].as_u64()).max().unwrap_or(0);
        let used: BTreeSet<u64> = kept.values().copied().collect();
        for record in records {
            let Some(number) = record["generated_number"].as_u64() else { continue };
            if record["id"].as_str().is_some_and(|id| !kept.contains_key(id)) && used.contains(&number) {
                last += 1;
                record["generated_number"] = json!(last);
            }
        }
    }
}

/// The board document of a project with a board.
fn board(documents: &Parsed) -> Option<&Value> {
    documents.iter().find(|(path, _)| path.as_str() == "board.json" || path.ends_with("/board.json")).map(|(_, document)| document)
}

/// Prepare the state the board last accepted from the schematic. It lists whole nets, so two
/// copies that each accepted a part on the same net cannot be combined row by row. When both
/// changed it, and neither has an update waiting, the merged board accepts the merged schematic:
/// this returns the packages to accept it with and leaves a state without nets in the document.
///
/// Refuses when one copy still has changes waiting for Update PCB, because the merge could then
/// accept something nobody reviewed.
fn accepted_state(merged: &mut Parsed, sides: [&Parsed; 3], projects: [&Arc<Project>; 2]) -> Result<Option<Value>, Refusal> {
    let [base, ours, theirs] = sides.map(|side| board(side).and_then(|board| board.get("baseline")));
    let (Some(ours), Some(theirs)) = (ours, theirs) else { return Ok(None) };
    if ours == theirs || Some(ours) == base || Some(theirs) == base {
        return Ok(None);
    }
    for (project, name) in projects.into_iter().zip(["Ours", "Theirs"]) {
        let Some(accepted) = &project.board.baseline else { continue };
        let proposed = Baseline::proposed(project, &Baseline::current_choices(project), accepted.source.clone())?;
        if !update::preview(accepted, &proposed)?.is_noop() {
            return Err(Refusal::Invalid(format!(
                "Both copies updated the board from the schematic, and {} has more changes waiting. Run Update PCB there, save, and merge again.",
                name.to_lowercase()
            )));
        }
    }
    let path = merged.keys().find(|path| path.as_str() == "board.json" || path.ends_with("/board.json")).cloned();
    let Some(baseline) = path.and_then(|path| merged.get_mut(&path)).and_then(|board| board.get_mut("baseline")) else { return Ok(None) };
    // The newest format without net names; the accepted one is chosen again by `accept`.
    baseline["format"] = json!(update::QUANTITY_FORMAT);
    baseline["nets"] = json!([]);
    Ok(Some(baseline["components"].clone()))
}

/// Accept the merged schematic on the merged board, with the packages both copies had accepted.
fn accept(project: Arc<Project>, components: &Value) -> Result<Arc<Project>, String> {
    let mut packages = BTreeMap::new();
    for (component, part) in components.as_object().into_iter().flatten() {
        let Some(package) = part.get("package").filter(|package| !package.is_null()) else { continue };
        let component: u64 = component.parse().map_err(|_| format!("invalid accepted component {component}"))?;
        packages.insert(component, serde_json::from_value::<Package>(package.clone()).map_err(|error| error.to_string())?);
    }
    let source = update::capture_source(&project).map_err(|error| error.to_string())?;
    let baseline = Baseline::proposed(&project, &packages, source)?;
    let mut project = (*project).clone();
    Arc::make_mut(&mut project.board).baseline = Some(Arc::new(baseline));
    Ok(Arc::new(project))
}

/// Combined ownership of one `(origin, class)` binding across all directive rows that manage it.
struct ClassOwnership {
    owns_origin: bool,
    origin_owners: Vec<Uuid>,
    detached_descendants: BTreeSet<Uuid>,
}

impl ClassOwnership {
    fn from_applied(classes: &[AppliedClass]) -> BTreeMap<(Uuid, Uuid), Self> {
        let mut grouped: BTreeMap<(Uuid, Uuid), Self> = BTreeMap::new();
        for item in classes {
            grouped
                .entry((item.net, item.class))
                .and_modify(|entry| {
                    if !item.origin_detached {
                        entry.owns_origin = true;
                        entry.origin_owners.push(item.directive);
                    }
                    entry.detached_descendants.retain(|net| item.detached_descendants.contains(net));
                })
                .or_insert_with(|| Self {
                    owns_origin: !item.origin_detached,
                    origin_owners: (!item.origin_detached).then_some(item.directive).into_iter().collect(),
                    detached_descendants: item.detached_descendants.clone(),
                });
        }
        grouped
    }

    fn owns(&self, net: Uuid, origin: Uuid) -> bool {
        if net == origin { self.owns_origin } else { !self.detached_descendants.contains(&net) }
    }
}

/// Reconcile directive-managed board artifacts against manual takeovers, concurrent manual
/// creations, and opposite-side deletions of the last directive owners.
fn reconcile_directive_ownership(base: &Project, ours: &Project, theirs: &Project, merged: &mut Arc<Project>) {
    reconcile_directive_classes(base, ours, theirs, merged);
    reconcile_directive_rules(base, ours, theirs, merged);
    reconcile_directive_pairs(base, ours, theirs, merged);
}

fn active_binding(project: &Project, net: Uuid, binding: &ClassBinding) -> bool {
    project
        .net_registry
        .canonical_record(net)
        .is_some_and(|record| matches!(record.state, State::Active {}) && record.class_bindings.binary_search(binding).is_ok())
}

fn owns_binding(map: &BTreeMap<(Uuid, Uuid), ClassOwnership>, net: Uuid, binding: &ClassBinding) -> bool {
    map.get(&(binding.origin, binding.class)).is_some_and(|entry| entry.owns(net, binding.origin))
}

fn is_manual_binding(project: &Project, owned: &BTreeMap<(Uuid, Uuid), ClassOwnership>, net: Uuid, binding: &ClassBinding) -> bool {
    active_binding(project, net, binding) && !owns_binding(owned, net, binding)
}

fn requested_classes(project: &Project) -> BTreeSet<(Uuid, Uuid, Uuid)> {
    let mut requested = BTreeSet::new();
    for directive in project.schematic_directives() {
        for entry in &directive.entries {
            if let Entry::Class { class } = entry {
                requested.insert((directive.id, directive.net, *class));
            }
        }
    }
    requested
}

fn lost_by_owner_deletion(
    base_owned: &BTreeMap<(Uuid, Uuid), ClassOwnership>,
    side: &Project,
    side_owned: &BTreeMap<(Uuid, Uuid), ClassOwnership>,
    side_requested: &BTreeSet<(Uuid, Uuid, Uuid)>,
    net: Uuid,
    binding: &ClassBinding,
) -> bool {
    let Some(entry) = base_owned.get(&(net, binding.class)) else { return false };
    !active_binding(side, net, binding)
        && !owns_binding(side_owned, net, binding)
        && entry.origin_owners.iter().all(|&directive| !side_requested.contains(&(directive, net, binding.class)))
}

/// Reconcile active net-class bindings and directive class ownership across a three-way merge:
/// restore bindings manually taken over on one side while deleted on the other, preserve active
/// origin bindings backed by a surviving non-detached directive owner when the opposite side lost
/// the binding solely by deleting its previous directive owners, detach directive ownership when
/// either side contributed a new or detached manual binding, and prune orphaned bindings whose
/// last directive owners vanished on opposite sides without either copy detaching them.
fn reconcile_directive_classes(base: &Project, ours: &Project, theirs: &Project, merged: &mut Arc<Project>) {
    if base.board.applied_directives.classes.is_empty() && merged.board.applied_directives.classes.is_empty() {
        return;
    }
    let base_owned = ClassOwnership::from_applied(&base.board.applied_directives.classes);
    let ours_owned = ClassOwnership::from_applied(&ours.board.applied_directives.classes);
    let theirs_owned = ClassOwnership::from_applied(&theirs.board.applied_directives.classes);
    let merged_owned = ClassOwnership::from_applied(&merged.board.applied_directives.classes);
    let (ours_requested, theirs_requested) = if !base_owned.is_empty() && !merged_owned.is_empty() {
        (requested_classes(ours), requested_classes(theirs))
    } else {
        (BTreeSet::new(), BTreeSet::new())
    };
    let orphaned = |net: Uuid, binding: &ClassBinding| {
        owns_binding(&base_owned, net, binding)
            && owns_binding(&ours_owned, net, binding)
            && owns_binding(&theirs_owned, net, binding)
            && !owns_binding(&merged_owned, net, binding)
    };
    let contributed_manual = |side: &Project, side_owned: &BTreeMap<(Uuid, Uuid), ClassOwnership>, net: Uuid, binding: &ClassBinding| {
        is_manual_binding(side, side_owned, net, binding) && !is_manual_binding(base, &base_owned, net, binding)
    };

    let mut restore: BTreeMap<Uuid, BTreeSet<ClassBinding>> = BTreeMap::new();
    let mut revoke_origins: BTreeSet<(Uuid, Uuid)> = BTreeSet::new();
    let mut detach_descendants: BTreeMap<(Uuid, Uuid), BTreeSet<Uuid>> = BTreeMap::new();
    let mut needs_prune = false;

    for record in merged.net_registry.records.iter() {
        if !matches!(record.state, State::Active {}) {
            continue;
        }
        let net = record.id;
        if !base_owned.is_empty()
            && let Some(base_record) = base.net_registry.canonical_record(net)
            && matches!(base_record.state, State::Active {})
        {
            let ours_same = ours.net_registry.canonical_record(net) == Some(base_record);
            let theirs_same = theirs.net_registry.canonical_record(net) == Some(base_record);
            for binding in &base_record.class_bindings {
                if record.class_bindings.binary_search(binding).is_ok() || !owns_binding(&base_owned, net, binding) {
                    continue;
                }
                let ours_took_over = ours_same && !owns_binding(&ours_owned, net, binding) && !active_binding(theirs, net, binding);
                let theirs_took_over = theirs_same && !owns_binding(&theirs_owned, net, binding) && !active_binding(ours, net, binding);
                if ours_took_over || theirs_took_over {
                    restore.entry(net).or_default().insert(binding.clone());
                    if owns_binding(&merged_owned, net, binding) {
                        if binding.origin == net {
                            revoke_origins.insert((net, binding.class));
                        } else {
                            detach_descendants.entry((binding.origin, binding.class)).or_default().insert(net);
                        }
                    }
                    continue;
                }
                if binding.origin != net || !owns_binding(&merged_owned, net, binding) {
                    continue;
                }
                let ours_retained_owner = ours_same
                    && owns_binding(&ours_owned, net, binding)
                    && lost_by_owner_deletion(&base_owned, theirs, &theirs_owned, &theirs_requested, net, binding);
                let theirs_retained_owner = theirs_same
                    && owns_binding(&theirs_owned, net, binding)
                    && lost_by_owner_deletion(&base_owned, ours, &ours_owned, &ours_requested, net, binding);
                if ours_retained_owner || theirs_retained_owner {
                    restore.entry(net).or_default().insert(binding.clone());
                }
            }
        }
        for binding in &record.class_bindings {
            if !merged_owned.is_empty()
                && owns_binding(&merged_owned, net, binding)
                && (contributed_manual(ours, &ours_owned, net, binding) || contributed_manual(theirs, &theirs_owned, net, binding))
            {
                if binding.origin == net {
                    revoke_origins.insert((net, binding.class));
                } else {
                    detach_descendants.entry((binding.origin, binding.class)).or_default().insert(net);
                }
            } else if !base_owned.is_empty() && orphaned(net, binding) {
                needs_prune = true;
            }
        }
    }
    for (&(origin, class), ownership) in &merged_owned {
        if !ownership.owns_origin {
            continue;
        }
        let binding = ClassBinding { class, origin };
        if let Some(record) = merged.net_registry.canonical_record(origin)
            && matches!(record.state, State::Active {})
            && record.class_bindings.binary_search(&binding).is_err()
            && !restore.get(&origin).is_some_and(|bindings| bindings.contains(&binding))
        {
            revoke_origins.insert((origin, class));
        }
    }

    if restore.is_empty() && revoke_origins.is_empty() && detach_descendants.is_empty() && !needs_prune {
        return;
    }

    let project = Arc::make_mut(merged);
    if !restore.is_empty() || needs_prune {
        let registry = Arc::make_mut(&mut project.net_registry);
        let records = Arc::make_mut(&mut registry.records);
        for record in records.iter_mut() {
            if !matches!(record.state, State::Active {}) {
                continue;
            }
            let net = record.id;
            if needs_prune && !record.class_bindings.is_empty() {
                record.class_bindings.retain(|binding| !orphaned(net, binding));
            }
            if let Some(restored) = restore.remove(&net) {
                for binding in restored {
                    if let Err(pos) = record.class_bindings.binary_search(&binding) {
                        record.class_bindings.insert(pos, binding);
                    }
                }
            }
        }
    }
    if !detach_descendants.is_empty() {
        let classes = &mut Arc::make_mut(&mut Arc::make_mut(&mut project.board).applied_directives).classes;
        for item in classes.iter_mut() {
            if let Some(nets) = detach_descendants.get(&(item.net, item.class)) {
                item.detached_descendants.extend(nets.iter().copied());
            }
        }
    }
    if !revoke_origins.is_empty() || !detach_descendants.is_empty() {
        let records = project.net_registry.records.clone();
        AppliedDirectives::revoke_class_on_net(&mut project.board, &records, &revoke_origins);
    }
}

fn find_rule(project: &Project, id: Uuid) -> Option<&Arc<Rule>> {
    project.design_rules().binary_search_by_key(&id, |rule| rule.id).ok().map(|index| &project.design_rules()[index])
}

/// Rule UUIDs created solely as one side's directive-managed rule whose `(directive, property)`
/// ownership row lost a settled merge conflict and that did not exist in the base or opposite
/// copy. Dropping these before trial decoding prevents rejected directive branches from leaving
/// orphaned effective rules without touching base, manual or independently added rules.
fn losing_directive_rules(base: &Project, ours: &Project, theirs: &Project, merged_applied: Option<&AppliedDirectives>) -> BTreeSet<Uuid> {
    if ours.board.applied_directives.rules.is_empty() && theirs.board.applied_directives.rules.is_empty() {
        return BTreeSet::new();
    }
    let survived: BTreeSet<Uuid> = merged_applied.into_iter().flat_map(|applied| applied.rules.iter().map(|item| item.rule)).collect();
    let mut dropped = BTreeSet::new();
    for (side, other) in [(ours, theirs), (theirs, ours)] {
        let side_board = side.board_target().map(|target| target.board);
        for item in &side.board.applied_directives.rules {
            if !survived.contains(&item.rule)
                && find_rule(base, item.rule).is_none()
                && find_rule(other, item.rule).is_none()
                && find_rule(side, item.rule).is_some_and(|rule| side_board.is_some_and(|board| item.matches_rule(rule, board)))
            {
                dropped.insert(item.rule);
            }
        }
    }
    dropped
}

/// Differential pair UUIDs created solely as one side's directive-managed pair whose `directive`
/// ownership row lost a settled merge conflict and that did not exist in the base or opposite
/// copy. Dropping these before trial decoding keeps losing endpoints free and allows overlapping
/// preferred-side settlements without removing base, manual or independently added pairs.
fn losing_directive_pairs(base: &Project, ours: &Project, theirs: &Project, merged_applied: Option<&AppliedDirectives>) -> BTreeSet<Uuid> {
    if ours.board.applied_directives.pairs.is_empty() && theirs.board.applied_directives.pairs.is_empty() {
        return BTreeSet::new();
    }
    let survived: BTreeSet<Uuid> = merged_applied.into_iter().flat_map(|applied| applied.pairs.iter().map(|item| item.pair)).collect();
    let mut dropped = BTreeSet::new();
    for (side, other) in [(ours, theirs), (theirs, ours)] {
        for item in &side.board.applied_directives.pairs {
            if !survived.contains(&item.pair)
                && find_pair(base, item.pair).is_none()
                && find_pair(other, item.pair).is_none()
                && find_pair(side, item.pair).is_some_and(|pair| item.matches_pair_fields(pair))
            {
                dropped.insert(item.pair);
            }
        }
    }
    dropped
}

/// Remove proven losing-side generated directive rules and pairs from the merged JSON documents
/// before trial decoding, updating rule format tags and omitting emptied lists. Returns any
/// registry document paths whose `pairs` list became empty.
fn drop_losing_directive_artifacts(merged: &mut Parsed, dropped_rules: &BTreeSet<Uuid>, dropped_pairs: &BTreeSet<Uuid>) -> Vec<String> {
    let keep = |ids: &BTreeSet<Uuid>, value: &Value| {
        value.get("id").and_then(Value::as_str).and_then(|id| Uuid::parse_str(id).ok()).is_none_or(|id| !ids.contains(&id))
    };
    if !dropped_rules.is_empty()
        && let Some(entry) = merged.get_mut(ENTRY_POINT).and_then(Value::as_object_mut)
        && let Some(record) = entry.get_mut("design_rules").and_then(Value::as_object_mut)
        && let Some(rules) = record.get_mut("rules").and_then(Value::as_array_mut)
    {
        let before = rules.len();
        rules.retain(|rule| keep(dropped_rules, rule));
        if rules.len() < before {
            if rules.is_empty() {
                entry.remove("design_rules");
            } else {
                let net_scoped = rules.iter().any(|rule| rule["scope"].get("nets").is_some());
                record.insert("format".into(), json!(if net_scoped { crate::design_rules::NET_FORMAT } else { crate::design_rules::FORMAT }));
            }
        }
    }
    let mut emptied_pair_paths = Vec::new();
    if !dropped_pairs.is_empty() {
        for (path, document) in merged.iter_mut() {
            let owner = if document.get("schematic_instances").is_some() { &mut document["schematic_instances"] } else { document };
            let Some(registry) = owner.get_mut("net_registry").and_then(Value::as_object_mut) else { continue };
            let Some(pairs) = registry.get_mut("pairs").and_then(Value::as_array_mut) else { continue };
            let before = pairs.len();
            pairs.retain(|pair| keep(dropped_pairs, pair));
            if pairs.len() < before && pairs.is_empty() {
                registry.remove("pairs");
                emptied_pair_paths.push(path.clone());
            }
        }
    }
    emptied_pair_paths
}

fn owns_rule(board: Option<Uuid>, applied: &BTreeMap<Uuid, &AppliedRule>, rule: &Rule) -> bool {
    board.is_some_and(|board| applied.get(&rule.id).is_some_and(|item| item.matches_rule(rule, board)))
}

/// Preserve directive-owned rules that one copy manually took over while the other deleted the
/// directive, and detach directive ownership when a merged applied rule has no matching board
/// rule or either side contributed a new, changed or detached manual rule matching the merged
/// rule.
fn reconcile_directive_rules(base: &Project, ours: &Project, theirs: &Project, merged: &mut Arc<Project>) {
    if base.board.applied_directives.rules.is_empty() && merged.board.applied_directives.rules.is_empty() {
        return;
    }
    let base_board = base.board_target().map(|target| target.board);
    let ours_board = ours.board_target().map(|target| target.board);
    let theirs_board = theirs.board_target().map(|target| target.board);
    let merged_board = merged.board_target().map(|target| target.board);
    let base_applied: BTreeMap<Uuid, &AppliedRule> = base.board.applied_directives.rules.iter().map(|item| (item.rule, item)).collect();
    let ours_applied: BTreeMap<Uuid, &AppliedRule> = ours.board.applied_directives.rules.iter().map(|item| (item.rule, item)).collect();
    let theirs_applied: BTreeMap<Uuid, &AppliedRule> = theirs.board.applied_directives.rules.iter().map(|item| (item.rule, item)).collect();

    let mut restore: Vec<Arc<Rule>> = Vec::new();
    let mut revoke: BTreeSet<Uuid> = BTreeSet::new();
    for item in &base.board.applied_directives.rules {
        let Some(base_rule) = find_rule(base, item.rule) else { continue };
        if !base_board.is_some_and(|board| item.matches_rule(base_rule, board)) || find_rule(merged, item.rule).is_some() {
            continue;
        }
        let ours_rule = find_rule(ours, item.rule);
        let theirs_rule = find_rule(theirs, item.rule);
        let ours_took_over = ours_rule == Some(base_rule) && !owns_rule(ours_board, &ours_applied, base_rule) && theirs_rule.is_none();
        let theirs_took_over = theirs_rule == Some(base_rule) && !owns_rule(theirs_board, &theirs_applied, base_rule) && ours_rule.is_none();
        if ours_took_over || theirs_took_over {
            restore.push(base_rule.clone());
            revoke.insert(item.rule);
        }
    }

    for item in &merged.board.applied_directives.rules {
        let Some(merged_rule) = find_rule(merged, item.rule) else {
            revoke.insert(item.rule);
            continue;
        };
        if !merged_board.is_some_and(|board| item.matches_rule(merged_rule, board)) {
            revoke.insert(item.rule);
            continue;
        }
        let base_manual = find_rule(base, item.rule).is_some_and(|rule| rule == merged_rule && !owns_rule(base_board, &base_applied, rule));
        if base_manual {
            continue;
        }
        let ours_manual = find_rule(ours, item.rule).is_some_and(|rule| rule == merged_rule && !owns_rule(ours_board, &ours_applied, rule));
        let theirs_manual = find_rule(theirs, item.rule).is_some_and(|rule| rule == merged_rule && !owns_rule(theirs_board, &theirs_applied, rule));
        if ours_manual || theirs_manual {
            revoke.insert(item.rule);
        }
    }

    if restore.is_empty() && revoke.is_empty() {
        return;
    }
    let project = Arc::make_mut(merged);
    if !restore.is_empty() {
        let rules = Arc::make_mut(&mut project.design_rules);
        for rule in restore {
            if let Err(pos) = rules.binary_search_by_key(&rule.id, |existing| existing.id) {
                rules.insert(pos, rule);
            }
        }
    }
    if !revoke.is_empty() {
        AppliedDirectives::revoke_rules(&mut project.board, &revoke);
    }
}

fn find_pair(project: &Project, id: Uuid) -> Option<&Arc<Pair>> {
    project.differential_pairs().binary_search_by_key(&id, |pair| pair.id).ok().map(|index| &project.differential_pairs()[index])
}

fn owns_pair(applied: &BTreeMap<Uuid, &AppliedPair>, pair: &Pair) -> bool {
    applied.get(&pair.id).is_some_and(|item| item.matches_pair_fields(pair))
}

/// Preserve directive-owned pairs that one copy manually took over while the other deleted the
/// directive, and detach directive ownership (and its unbacked accepted pair target) when a
/// merged applied pair has no matching registered pair or either side contributed a new, changed
/// or detached manual pair matching the merged pair.
fn reconcile_directive_pairs(base: &Project, ours: &Project, theirs: &Project, merged: &mut Arc<Project>) {
    if base.board.applied_directives.pairs.is_empty() && merged.board.applied_directives.pairs.is_empty() {
        return;
    }
    let base_applied: BTreeMap<Uuid, &AppliedPair> = base.board.applied_directives.pairs.iter().map(|item| (item.pair, item)).collect();
    let ours_applied: BTreeMap<Uuid, &AppliedPair> = ours.board.applied_directives.pairs.iter().map(|item| (item.pair, item)).collect();
    let theirs_applied: BTreeMap<Uuid, &AppliedPair> = theirs.board.applied_directives.pairs.iter().map(|item| (item.pair, item)).collect();

    let mut restore: Vec<Arc<Pair>> = Vec::new();
    let mut revoke: BTreeSet<Uuid> = BTreeSet::new();
    let mut revoke_pair_targets: BTreeSet<Uuid> = BTreeSet::new();
    for item in &base.board.applied_directives.pairs {
        let Some(base_pair) = find_pair(base, item.pair) else { continue };
        if !item.matches_pair_fields(base_pair) || find_pair(merged, item.pair).is_some() {
            continue;
        }
        let ours_pair = find_pair(ours, item.pair);
        let theirs_pair = find_pair(theirs, item.pair);
        let ours_took_over = ours_pair == Some(base_pair) && !owns_pair(&ours_applied, base_pair) && theirs_pair.is_none();
        let theirs_took_over = theirs_pair == Some(base_pair) && !owns_pair(&theirs_applied, base_pair) && ours_pair.is_none();
        if ours_took_over || theirs_took_over {
            restore.push(base_pair.clone());
            revoke.insert(item.pair);
        }
    }

    for item in &merged.board.applied_directives.pairs {
        let Some(merged_pair) = find_pair(merged, item.pair) else {
            revoke.insert(item.pair);
            revoke_pair_targets.insert(item.directive);
            continue;
        };
        if !item.matches_pair_fields(merged_pair) {
            revoke.insert(item.pair);
            revoke_pair_targets.insert(item.directive);
            continue;
        }
        let base_manual = find_pair(base, item.pair).is_some_and(|pair| pair == merged_pair && !owns_pair(&base_applied, pair));
        if base_manual {
            continue;
        }
        let ours_manual = find_pair(ours, item.pair).is_some_and(|pair| pair == merged_pair && !owns_pair(&ours_applied, pair));
        let theirs_manual = find_pair(theirs, item.pair).is_some_and(|pair| pair == merged_pair && !owns_pair(&theirs_applied, pair));
        if ours_manual || theirs_manual {
            revoke.insert(item.pair);
        }
    }

    if restore.is_empty() && revoke.is_empty() && revoke_pair_targets.is_empty() {
        return;
    }
    let project = Arc::make_mut(merged);
    if !restore.is_empty() {
        let pairs = Arc::make_mut(&mut Arc::make_mut(&mut project.net_registry).pairs);
        for pair in restore {
            if let Err(pos) = pairs.binary_search_by_key(&pair.id, |existing| existing.id) {
                pairs.insert(pos, pair);
            }
        }
    }
    if !revoke.is_empty() && project.board.applied_directives.pairs.iter().any(|item| revoke.contains(&item.pair)) {
        Arc::make_mut(&mut Arc::make_mut(&mut project.board).applied_directives).pairs.retain(|item| !revoke.contains(&item.pair));
    }
    if !revoke_pair_targets.is_empty()
        && project
            .board
            .electrical_targets
            .iter()
            .any(|target| revoke_pair_targets.contains(&target.id) && target.entries.iter().any(|entry| matches!(entry, Entry::Pair { .. })))
    {
        let targets = Arc::make_mut(&mut Arc::make_mut(&mut project.board).electrical_targets);
        targets.retain_mut(|target| {
            if revoke_pair_targets.contains(&target.id) {
                target.entries.retain(|entry| !matches!(entry, Entry::Pair { .. }));
            }
            !target.entries.is_empty()
        });
    }
}
