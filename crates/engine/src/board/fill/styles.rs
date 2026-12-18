//! Shared per-object resolution for copper fill and authored zone inspection.
use super::*;
use crate::board::{class_thermal::ZoneThermal, zones::Options};
use serde_json::{Value, json};

struct Style {
    options: Options,
    sources: [&'static str; 3],
}

impl Style {
    fn new(zone: &Zone, thermal: &ZoneThermal, kind: ObjectKind) -> Self {
        let (connection, gap, width) = zone.options.overrides(kind);
        let class = &thermal.resolution.values;
        let mut options = thermal.options(&zone.options);
        let mut sources = ["zone"; 3];
        // Before per-kind intent, vias joined directly even on a class-controlled zone.
        if kind == ObjectKind::Via && !zone.options.has_kind_styles() {
            options.connection = Connection::Solid;
            sources[0] = "direct_via";
        } else if class.connection.is_some() {
            sources[0] = "class";
        } else if let Some(value) = connection {
            options.connection = value;
            sources[0] = "zone_kind";
        }
        if class.thermal_gap_nm.is_some() {
            sources[1] = "class";
        } else if let Some(value) = gap {
            options.thermal_gap_nm = value;
            sources[1] = "zone_kind";
        }
        if class.spoke_width_nm.is_some() {
            sources[2] = "class";
        } else if let Some(value) = width {
            options.spoke_width_nm = value;
            sources[2] = "zone_kind";
        }
        Self { options, sources }
    }
}

pub(super) struct Styles {
    via: Style,
    smd: Style,
    through_hole: Style,
}

impl Styles {
    pub(super) fn new(zone: &Zone, thermal: &ZoneThermal) -> Self {
        Self {
            via: Style::new(zone, thermal, ObjectKind::Via),
            smd: Style::new(zone, thermal, ObjectKind::SmdPad),
            through_hole: Style::new(zone, thermal, ObjectKind::ThroughHolePad),
        }
    }

    fn style(&self, kind: ObjectKind) -> &Style {
        match kind {
            ObjectKind::Via => &self.via,
            ObjectKind::SmdPad => &self.smd,
            ObjectKind::ThroughHolePad => &self.through_hole,
        }
    }

    pub(super) fn resolve(&self, object: &Obstacle, kind: ObjectKind) -> (Connection, i64, i64) {
        object.process.resolve(&self.style(kind).options, object.through_hole)
    }
}

/// Index the same physical objects and persistent net identities as fill, once per inspection.
pub(in crate::board) struct Objects(Vec<Obstacle>);

impl Objects {
    pub(in crate::board) fn new(view: BoardView<'_>) -> Result<Self, String> {
        obstacles(view, &BoardGeometry::new(view)).map(Self)
    }

    pub(in crate::board) fn inspect(&self, zone: &Zone, thermal: &ZoneThermal) -> Vec<Value> {
        let styles = Styles::new(zone, thermal);
        self.0
            .iter()
            .filter(|o| o.net == Some(zone.net) && o.object.layers.iter().any(|layer| zone.layers.contains(layer)))
            .filter_map(|o| {
                let kind = o.kind?;
                let (connection, gap, width) = styles.resolve(o, kind);
                let mut sources = styles.style(kind).sources;
                let process = o.process;
                let inherited = [process.zone_connection.is_some(), process.thermal_gap_nm.is_some(), process.thermal_spoke_width_nm.is_some()];
                for (i, present) in inherited.into_iter().enumerate() {
                    if present {
                        sources[i] = if o.explicit[i] { "pad" } else { "footprint" };
                    }
                }
                Some(json!({"object":o.object.name,"kind":kind,"connection":connection,"thermal_gap_nm":gap,"spoke_width_nm":width,
                "sources":{"connection":sources[0],"thermal_gap_nm":sources[1],"spoke_width_nm":sources[2]}}))
            })
            .collect()
    }
}
