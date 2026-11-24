//! Declared roles of non-copper drawing layers, shared by board layers and footprint artwork.
//!
//! A role says what a drawing layer is for (assembly drawing, courtyard, 3D body outline and so
//! on), independent of the layer's name and of its physical purpose. The list is fixed and
//! versioned with the native formats; a role this build does not know is kept exactly as written
//! and reported, never dropped or renamed.

use serde::{Deserialize, Serialize};

/// Longest accepted role token, in bytes.
pub const MAX_ROLE_LEN: usize = 40;

/// What a non-copper drawing layer is for.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LayerRole {
    /// Assembly drawing: part outlines and reference designators for assembly.
    Assembly,
    /// Courtyard: the keep-clear area around a part used by placement checks.
    Courtyard,
    /// Outline of the part's 3D body, as seen from above.
    Body3d,
    /// Notes and drawings for the board fabricator.
    FabricationNotes,
    /// Dimension lines and measurements.
    Dimensions,
    /// Mechanical keep-out area drawn for documentation.
    KeepOut,
    /// Glue or adhesive dots placed before soldering.
    Glue,
    /// Board or panel assembly notes that are not part outlines.
    AssemblyNotes,
    /// A role this build does not know. The token is kept as written and reported.
    Unknown(String),
}

/// Every role this build knows, with its saved token, in list order.
const KNOWN: [(LayerRole, &str); 8] = [
    (LayerRole::Assembly, "assembly"),
    (LayerRole::Courtyard, "courtyard"),
    (LayerRole::Body3d, "body_3d"),
    (LayerRole::FabricationNotes, "fabrication_notes"),
    (LayerRole::Dimensions, "dimensions"),
    (LayerRole::KeepOut, "keep_out"),
    (LayerRole::Glue, "glue"),
    (LayerRole::AssemblyNotes, "assembly_notes"),
];

impl LayerRole {
    /// The saved token: one of the known names, or an unknown role exactly as it was read.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Unknown(token) => token,
            known => KNOWN.iter().find(|(role, _)| role == known).map_or("", |(_, token)| token),
        }
    }

    /// Whether this build knows the role.
    pub fn is_known(&self) -> bool {
        !matches!(self, Self::Unknown(_))
    }

    /// Whether the role documents the board as a whole (fabrication notes, dimensions and
    /// assembly notes) rather than describing a part. Board roles never follow a part to the
    /// other side and are never paired. A role this build does not know is treated as a part role.
    pub fn is_board_role(&self) -> bool {
        matches!(self, Self::FabricationNotes | Self::Dimensions | Self::AssemblyNotes)
    }

    /// The saved tokens of every role this build knows, in list order.
    pub fn known_tokens() -> impl Iterator<Item = &'static str> {
        KNOWN.iter().map(|(_, token)| *token)
    }

    /// Read a saved token. A known name gives its role; any other well-formed token is kept as
    /// [`LayerRole::Unknown`]. A token that is empty, longer than [`MAX_ROLE_LEN`], does not
    /// start with a lowercase letter, or holds anything but lowercase letters, digits and `_`
    /// is refused.
    pub fn parse(token: &str) -> Result<Self, String> {
        if let Some((role, _)) = KNOWN.iter().find(|(_, known)| *known == token) {
            return Ok(role.clone());
        }
        let well_formed = (1..=MAX_ROLE_LEN).contains(&token.len())
            && token.starts_with(|c: char| c.is_ascii_lowercase())
            && token.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_');
        if well_formed {
            Ok(Self::Unknown(token.to_owned()))
        } else {
            Err(format!("layer role must be 1 to {MAX_ROLE_LEN} lowercase letters, digits or underscores, starting with a letter: {token:?}"))
        }
    }

    /// The JSON Schema of a saved or command-supplied role token.
    pub(crate) fn schema() -> serde_json::Value {
        serde_json::json!({"type":"string", "minLength":1, "maxLength":MAX_ROLE_LEN, "pattern":"^[a-z][a-z0-9_]*$"})
    }
}

impl std::fmt::Display for LayerRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for LayerRole {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for LayerRole {
    /// Accept only a string token; see [`LayerRole::parse`].
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::parse(&String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

/// The distinct unknown roles among `roles`, sorted, for reporting after a load.
pub(crate) fn unknown<'a>(roles: impl IntoIterator<Item = Option<&'a LayerRole>>) -> Vec<String> {
    let mut found: Vec<String> = roles.into_iter().flatten().filter(|role| !role.is_known()).map(|role| role.as_str().to_owned()).collect();
    found.sort_unstable();
    found.dedup();
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_roles_round_trip_and_unknown_roles_are_kept() {
        for token in LayerRole::known_tokens() {
            let role = LayerRole::parse(token).unwrap();
            assert!(role.is_known());
            assert_eq!(role.as_str(), token);
            assert_eq!(serde_json::to_value(&role).unwrap(), token);
        }
        let role: LayerRole = serde_json::from_str("\"silk_keepout_2\"").unwrap();
        assert_eq!(role, LayerRole::Unknown("silk_keepout_2".into()));
        assert_eq!(serde_json::to_string(&role).unwrap(), "\"silk_keepout_2\"");
        for bad in ["", "Assembly", "2d", "_x", "a-b", "a b", "a".repeat(MAX_ROLE_LEN + 1).as_str()] {
            assert!(LayerRole::parse(bad).is_err(), "{bad:?}");
        }
        assert!(serde_json::from_str::<LayerRole>("{\"assembly\":null}").is_err());
        assert_eq!(unknown([Some(&role), None, Some(&LayerRole::Assembly), Some(&role)]), vec!["silk_keepout_2".to_owned()]);
    }
}
