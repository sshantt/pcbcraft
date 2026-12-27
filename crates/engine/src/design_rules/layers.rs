//! Layer selectors refer to current board identities; never persist derived membership.
use super::{CommandError, Deserialize, Project, Scope, Serialize, Uuid};
use crate::board::setup::BoardSetup;
use std::collections::BTreeSet;

/// A derived stack group or the stable UUID of a user-defined copper group.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LayerGroup {
    Outer,
    Inner,
    Plane,
    Signal,
    #[serde(untagged)]
    User(Uuid),
}

impl<'de> Deserialize<'de> for LayerGroup {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match String::deserialize(deserializer)?.as_str() {
            "outer" => Ok(Self::Outer),
            "inner" => Ok(Self::Inner),
            "plane" => Ok(Self::Plane),
            "signal" => Ok(Self::Signal),
            text => {
                let id = Uuid::parse_str(text).map_err(serde::de::Error::custom)?;
                if id.is_nil() || id.to_string() != text {
                    return Err(serde::de::Error::custom("Expected a canonical non-nil layer group UUID."));
                }
                Ok(Self::User(id))
            }
        }
    }
}

impl Scope {
    pub(crate) fn validate_layer(&self, project: &Project) -> Result<(), String> {
        if let Some(id) = self.layer
            && !project.board_setup().is_some_and(|setup| setup.layers().iter().any(|layer| layer.id == id))
        {
            return Err(format!("Rule scope names an unknown layer {id}."));
        }
        if let Some(LayerGroup::User(id)) = self.layer_group
            && !project.board_setup().is_some_and(|setup| setup.stackup().layer_groups.iter().any(|group| group.id == id))
        {
            return Err(format!("Rule scope names an unknown layer group {id}."));
        }
        Ok(())
    }

    /// Lexicographic order within a net/class/board/project level, before priority.
    pub(super) fn layer_rank(&self) -> (bool, bool) {
        (self.layer.is_some(), self.layer_group.is_some())
    }
}

/// Resolve stack membership once per query, not once per candidate rule.
pub(super) struct LayerContext {
    layer: Option<Uuid>,
    groups: BTreeSet<LayerGroup>,
}

impl LayerContext {
    pub(super) fn new(setup: Option<&BoardSetup>, layer: Option<Uuid>) -> Result<Self, CommandError> {
        let mut groups = BTreeSet::new();
        if let Some(id) = layer {
            let setup =
                setup.filter(|s| s.layers().iter().any(|l| l.id == id)).ok_or_else(|| CommandError::NotFound(format!("Unknown layer {id}.")))?;
            let stack = setup.layer_groups();
            for (group, members) in [
                (LayerGroup::Outer, stack.outer),
                (LayerGroup::Inner, stack.inner),
                (LayerGroup::Plane, stack.plane),
                (LayerGroup::Signal, stack.signal),
            ] {
                if members.iter().any(|l| l.id == id) {
                    groups.insert(group);
                }
            }
            for group in stack.user {
                if group.layers.iter().any(|l| l.id == id) {
                    groups.insert(LayerGroup::User(group.id));
                }
            }
        }
        Ok(Self { layer, groups })
    }

    pub(super) fn layer(&self) -> Option<Uuid> {
        self.layer
    }

    pub(super) fn groups(&self) -> &BTreeSet<LayerGroup> {
        &self.groups
    }

    pub(super) fn layer_matches(&self, scope: &Scope) -> bool {
        scope.layer.is_none_or(|id| self.layer == Some(id))
    }

    pub(super) fn layer_group_matches(&self, scope: &Scope) -> bool {
        scope.layer_group.is_none_or(|group| self.groups.contains(&group))
    }

    pub(super) fn matches(&self, scope: &Scope) -> bool {
        self.layer_matches(scope) && self.layer_group_matches(scope)
    }
}
