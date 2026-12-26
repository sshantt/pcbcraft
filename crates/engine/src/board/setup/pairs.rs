//! Front/back pairs of drawing layers: which back layer mirrors which front layer for one role.
//!
//! A pair names two layers of the board's catalog by ID, the front one (`top`) and the back one
//! (`bottom`), and the role they share: assembly, 3D body, courtyard, fabrication, silkscreen,
//! mask, paste, adhesive or a user mechanical pair. Pairs are saved with the board setup and
//! never change a layer's own purpose, side or role. A layer belongs to at most one pair.

use super::{BoardSetup, Layer, LayerPurpose, SetupRecords, Side};
use crate::{CommandError, Session, board::layer_role::LayerRole};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeSet, sync::Arc};
use uuid::Uuid;

/// List the board's front/back layer pairs without changing anything.
pub const INSPECT_LAYER_PAIRS: &str = "pcb.inspect_layer_pairs";
/// Pair a front layer with a back layer for one role, as one undo step.
pub const ADD_LAYER_PAIR: &str = "pcb.add_layer_pair";
/// Remove the pair that holds a layer, as one undo step.
pub const REMOVE_LAYER_PAIR: &str = "pcb.remove_layer_pair";
/// Most pairs one board keeps.
pub const MAX_PAIRS: usize = 64;

/// What the two layers of a pair are for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PairRole {
    Assembly,
    Body3d,
    Courtyard,
    Fabrication,
    Silkscreen,
    Mask,
    Paste,
    Adhesive,
    /// A pair of user mechanical layers.
    Mechanical,
}

/// Every pair role with its saved token, in list order.
const ROLES: [(PairRole, &str); 9] = [
    (PairRole::Assembly, "assembly"),
    (PairRole::Body3d, "body_3d"),
    (PairRole::Courtyard, "courtyard"),
    (PairRole::Fabrication, "fabrication"),
    (PairRole::Silkscreen, "silkscreen"),
    (PairRole::Mask, "mask"),
    (PairRole::Paste, "paste"),
    (PairRole::Adhesive, "adhesive"),
    (PairRole::Mechanical, "mechanical"),
];

/// The saved tokens of [`ROLES`], in the same order.
const TOKENS: [&str; 9] = ["assembly", "body_3d", "courtyard", "fabrication", "silkscreen", "mask", "paste", "adhesive", "mechanical"];

impl PairRole {
    /// Every pair role, in list order.
    pub fn all() -> impl Iterator<Item = Self> {
        ROLES.iter().map(|(role, _)| *role)
    }

    /// The saved token.
    pub fn as_str(self) -> &'static str {
        ROLES.iter().find(|(role, _)| *role == self).map_or("", |(_, token)| token)
    }

    /// Read a saved token; anything else is `None`.
    pub fn parse(token: &str) -> Option<Self> {
        ROLES.iter().find(|(_, known)| *known == token).map(|(role, _)| *role)
    }

    /// The saved tokens, in list order.
    pub fn tokens() -> impl Iterator<Item = &'static str> {
        TOKENS.into_iter()
    }

    /// The command and file schema of a pair role.
    pub(crate) fn schema() -> Value {
        json!({"type":"string","enum":Self::tokens().collect::<Vec<_>>()})
    }

    /// Whether a layer can stand in a pair of this role. A layer of the matching purpose always
    /// can; a mechanical or user layer can when its declared role is the matching one (assembly,
    /// 3D body, courtyard, fabrication notes or glue), and any mechanical or user layer can stand
    /// in a mechanical pair.
    pub fn accepts(self, layer: &Layer) -> bool {
        let drawing = matches!(layer.purpose, LayerPurpose::Mechanical | LayerPurpose::User);
        let declared = |role: LayerRole| drawing && layer.role.as_ref() == Some(&role);
        match self {
            Self::Assembly => layer.purpose == LayerPurpose::Assembly || declared(LayerRole::Assembly),
            Self::Body3d => layer.purpose == LayerPurpose::Body3d || declared(LayerRole::Body3d),
            Self::Courtyard => layer.purpose == LayerPurpose::Courtyard || declared(LayerRole::Courtyard),
            Self::Fabrication => layer.purpose == LayerPurpose::Fabrication || declared(LayerRole::FabricationNotes),
            Self::Silkscreen => layer.purpose == LayerPurpose::Silkscreen,
            Self::Mask => layer.purpose == LayerPurpose::Mask,
            Self::Paste => layer.purpose == LayerPurpose::Paste,
            Self::Adhesive => layer.purpose == LayerPurpose::Adhesive || declared(LayerRole::Glue),
            Self::Mechanical => drawing,
        }
    }

    /// Preserve a saved pair when an unknown purpose hides the technical layer it described.
    /// Only assembly, 3D body and courtyard constrain the drawing role in `BoardSetup::try_from`;
    /// for example, a fabrication layer can independently carry the dimensions role.
    fn accepts_saved(self, layer: &Layer) -> bool {
        if layer.unknown_purpose.is_none() {
            return self.accepts(layer);
        }
        let known_role = layer.role.as_ref().is_some_and(LayerRole::is_known);
        match self {
            Self::Assembly | Self::Body3d | Self::Courtyard => !known_role || self.accepts(layer),
            Self::Fabrication | Self::Silkscreen | Self::Mask | Self::Paste | Self::Adhesive | Self::Mechanical => true,
        }
    }
}

impl std::fmt::Display for PairRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for PairRole {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for PairRole {
    /// Accept only the published string tokens, not externally tagged maps.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let token = String::deserialize(deserializer)?;
        Self::parse(&token).ok_or_else(|| serde::de::Error::unknown_variant(&token, &TOKENS))
    }
}

/// Two layers of the catalog that mirror each other front to back for one role.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LayerPair {
    pub role: PairRole,
    /// The front layer.
    pub top: Uuid,
    /// The back layer.
    pub bottom: Uuid,
}

impl LayerPair {
    /// The other layer of this pair, or `None` when `layer` is not in it.
    pub fn partner(&self, layer: Uuid) -> Option<Uuid> {
        if layer == self.top {
            Some(self.bottom)
        } else if layer == self.bottom {
            Some(self.top)
        } else {
            None
        }
    }
}

/// One pair with both layers resolved to their current catalog records.
#[derive(Debug, Serialize)]
pub struct ResolvedPair {
    pub role: PairRole,
    pub top: Layer,
    pub bottom: Layer,
}

/// The schema of the saved pair list.
pub(super) fn schema() -> Value {
    let id = json!({"type":"string", "format":"uuid"});
    json!({"type":"array", "maxItems":MAX_PAIRS, "description":"Front/back layer pairs. Omit to keep the current pairs whose layers remain; [] removes them all.",
    "items":{"type":"object", "additionalProperties":false, "required":["role","top","bottom"], "properties":{
        "role":PairRole::schema(), "top":id, "bottom":id
    }}})
}

/// Check pairs against the layer catalog and sort them by role, then front layer. Both layers
/// must exist and differ, suit the role, and sit front (top) and back (bottom); a layer without
/// a side may stand on either side. A layer can be in at most one pair.
pub(super) fn validate(pairs: &mut [LayerPair], layers: &[Layer]) -> Result<(), String> {
    if pairs.len() > MAX_PAIRS {
        return Err(format!("a board keeps at most {MAX_PAIRS} layer pairs"));
    }
    let find = |id: Uuid, role: PairRole| {
        layers.iter().find(|layer| layer.id == id).ok_or_else(|| format!("{role} pair: layer {id} is not in the layer catalog"))
    };
    let mut used = BTreeSet::new();
    for pair in pairs.iter() {
        let (top, bottom) = (find(pair.top, pair.role)?, find(pair.bottom, pair.role)?);
        if top.id == bottom.id {
            return Err(format!("{} pair: a layer cannot be paired with itself", pair.role));
        }
        for layer in [top, bottom] {
            if !pair.role.accepts_saved(layer) {
                return Err(format!("{} pair: layer {} cannot stand in a {} pair", pair.role, layer.name, pair.role));
            }
            if !used.insert(layer.id) {
                return Err(format!("layer {} is already in a layer pair; a layer can be in at most one pair", layer.name));
            }
        }
        if top.side == Some(Side::Back) || bottom.side == Some(Side::Front) {
            return Err(format!("{} pair: the top layer must be a front layer and the bottom layer a back layer", pair.role));
        }
    }
    pairs.sort_unstable_by_key(|pair| (pair.role, pair.top));
    Ok(())
}

impl BoardSetup {
    /// The saved front/back layer pairs, by role and then front layer ID.
    pub fn layer_pairs(&self) -> &[LayerPair] {
        &self.layer_pairs
    }

    /// The pair that holds `layer`, if any.
    pub fn pair_of(&self, layer: Uuid) -> Option<&LayerPair> {
        self.layer_pairs.iter().find(|pair| pair.partner(layer).is_some())
    }

    /// The pairs with both layers resolved, in saved order.
    pub fn resolved_pairs(&self) -> Vec<ResolvedPair> {
        let layer = |id: Uuid| self.layers.iter().find(|layer| layer.id == id).cloned();
        self.layer_pairs
            .iter()
            .filter_map(|pair| Some(ResolvedPair { role: pair.role, top: layer(pair.top)?, bottom: layer(pair.bottom)? }))
            .collect()
    }

    /// A validated candidate with the given pair list in place of the current one.
    pub fn with_layer_pairs(&self, layer_pairs: Vec<LayerPair>) -> Result<Self, CommandError> {
        let next = Self::try_from(SetupRecords {
            materials: self.materials.clone(),
            layers: self.layers.clone(),
            stackup: self.stackup.clone(),
            layer_pairs,
        })
        .map_err(CommandError::InvalidParams)?;
        refuse_new_opaque_pairs(&next.layer_pairs, &next.layers, Some(self))?;
        Ok(next)
    }
}

/// Command input may keep an existing pair whose endpoint has an opaque unknown purpose, but
/// cannot create a new pair that relies on an unknown purpose instead of [`PairRole::accepts`].
pub(super) fn refuse_new_opaque_pairs(pairs: &[LayerPair], layers: &[Layer], current: Option<&BoardSetup>) -> Result<(), CommandError> {
    for pair in pairs {
        if current.is_some_and(|before| before.layer_pairs.contains(pair)) {
            continue;
        }
        for id in [pair.top, pair.bottom] {
            if let Some(layer) = layers.iter().find(|layer| layer.id == id)
                && !pair.role.accepts(layer)
            {
                return Err(CommandError::InvalidParams(format!("{} pair: layer {} cannot stand in a {} pair", pair.role, layer.name, pair.role)));
            }
        }
    }
    Ok(())
}

/// Read a non-nil layer UUID parameter.
fn layer_param(params: &Value, name: &str) -> Result<Uuid, CommandError> {
    params[name]
        .as_str()
        .and_then(|text| Uuid::parse_str(text).ok())
        .filter(|id| !id.is_nil())
        .ok_or_else(|| CommandError::InvalidParams(format!("{name} must be a non-nil layer UUID")))
}

impl Session {
    /// The current setup of the addressed board, or the reason there is none.
    fn paired_setup(&self, params: &Value) -> Result<&BoardSetup, CommandError> {
        let project = self.open_project()?;
        project.resolve_board(params.get("board").and_then(Value::as_str))?;
        project.board_setup().ok_or_else(|| CommandError::Unavailable("initialize board setup first".into()))
    }

    /// The board's pairs with their layers resolved, at the current revision.
    pub(crate) fn inspect_layer_pairs(&self, params: &Value) -> Result<Value, CommandError> {
        let setup = self.paired_setup(params)?;
        Ok(json!({"revision":self.revision,"layer_pairs":setup.resolved_pairs()}))
    }

    /// Publish a setup that differs from the current one only in its pairs, as one undo step.
    fn change_layer_pairs(&mut self, setup: BoardSetup) -> Result<(), CommandError> {
        let mut project = self.open_project()?.clone();
        Arc::make_mut(&mut project.board).setup = Some(setup);
        self.change(project)
    }

    /// Pair a front layer with a back layer for one role. A layer already in a pair, a layer that
    /// does not suit the role, or layers on the wrong sides are refused and nothing changes.
    pub(crate) fn add_layer_pair(&mut self, params: &Value) -> Result<(), CommandError> {
        self.check_revision(params)?;
        let setup = self.paired_setup(params)?;
        let role = params["role"]
            .as_str()
            .and_then(PairRole::parse)
            .ok_or_else(|| CommandError::InvalidParams(format!("role must be one of {}", PairRole::tokens().collect::<Vec<_>>().join(", "))))?;
        let (top, bottom) = (layer_param(params, "top")?, layer_param(params, "bottom")?);
        for id in [top, bottom] {
            if !setup.layers.iter().any(|layer| layer.id == id) {
                return Err(CommandError::NotFound(format!("layer {id} is not in the board's layer catalog")));
            }
        }
        let mut pairs = setup.layer_pairs.clone();
        pairs.push(LayerPair { role, top, bottom });
        let next = setup.with_layer_pairs(pairs)?;
        self.change_layer_pairs(next)
    }

    /// Remove the pair that holds the given layer, front or back. Both layers stay in the catalog
    /// with their drawings. A layer in no pair is not found.
    pub(crate) fn remove_layer_pair(&mut self, params: &Value) -> Result<(), CommandError> {
        self.check_revision(params)?;
        let setup = self.paired_setup(params)?;
        let layer = layer_param(params, "layer")?;
        if setup.pair_of(layer).is_none() {
            return Err(CommandError::NotFound(format!("layer {layer} is not in a layer pair")));
        }
        let pairs = setup.layer_pairs.iter().filter(|pair| pair.partner(layer).is_none()).cloned().collect();
        let next = setup.with_layer_pairs(pairs)?;
        self.change_layer_pairs(next)
    }
}
