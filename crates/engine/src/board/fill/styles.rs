//! Per-object connection resolution for copper fill, recorded with the fill it shaped.
use super::*;
use crate::board::{class_thermal::ZoneThermal, zones::Options};

struct Style {
    options: Options,
    sources: [StyleSource; 3],
}

impl Style {
    fn new(zone: &Zone, thermal: &ZoneThermal, kind: ObjectKind) -> Self {
        let (connection, gap, width) = zone.options.overrides(kind);
        let class = &thermal.resolution.values;
        let mut options = thermal.options(&zone.options);
        let mut sources = [StyleSource::Zone; 3];
        // Before per-kind intent, vias joined directly even on a class-controlled zone.
        if kind == ObjectKind::Via && !zone.options.has_kind_styles() {
            options.connection = Connection::Solid;
            sources[0] = StyleSource::DirectVia;
        } else if class.connection.is_some() {
            sources[0] = StyleSource::Class;
        } else if let Some(value) = connection {
            options.connection = value;
            sources[0] = StyleSource::ZoneKind;
        }
        if class.thermal_gap_nm.is_some() {
            sources[1] = StyleSource::Class;
        } else if let Some(value) = gap {
            options.thermal_gap_nm = value;
            sources[1] = StyleSource::ZoneKind;
        }
        if class.spoke_width_nm.is_some() {
            sources[2] = StyleSource::Class;
        } else if let Some(value) = width {
            options.spoke_width_nm = value;
            sources[2] = StyleSource::ZoneKind;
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

    /// Resolve one same-net object exactly as fill applies it, with the source of each setting:
    /// a pad or footprint override above the kind's style (class, per-kind or zone values).
    pub(super) fn resolve(&self, object: &Obstacle, kind: ObjectKind) -> ObjectThermal {
        let (connection, thermal_gap_nm, spoke_width_nm) = object.process.resolve(&self.style(kind).options, object.through_hole);
        let mut sources = self.style(kind).sources;
        let process = object.process;
        let inherited = [process.zone_connection.is_some(), process.thermal_gap_nm.is_some(), process.thermal_spoke_width_nm.is_some()];
        for (index, present) in inherited.into_iter().enumerate() {
            if present {
                sources[index] = if object.explicit[index] { StyleSource::Pad } else { StyleSource::Footprint };
            }
        }
        let [connection_source, gap_source, width_source] = sources;
        ObjectThermal {
            object: object.object.name.clone(),
            kind,
            connection,
            thermal_gap_nm,
            spoke_width_nm,
            sources: ObjectThermalSources { connection: connection_source, thermal_gap_nm: gap_source, spoke_width_nm: width_source },
        }
    }
}
