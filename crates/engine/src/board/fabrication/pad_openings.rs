//! Resolve pad-derived fabrication openings separately from the copper outline.

use crate::board::{
    Footprint,
    definition::{PadShape, RectPad},
    pad_stack::{Edge, OpeningMode, PadStack},
    setup::Side,
    view::{PadView, rectangle_points},
};

/// The same geometry as copper, an explicit signed expansion, or a closed opening.
/// Either authored suppression or a collapsed expansion can close the opening.
pub(crate) enum ResolvedOpening<'a> {
    Default(&'a PadView),
    Expanded(Box<PadView>),
    Closed,
}

/// Resolve pad-derived mask or paste on a physical side before separate technical artwork.
/// The signed margin changes the local edges before the ordinary placement transform. A zero
/// override keeps the exact copper geometry; unsupported modes are never silently plotted.
pub(crate) fn resolve<'a>(
    pad: &'a PadView,
    placement: &Footprint,
    stack: Option<(&RectPad, &PadStack)>,
    side: Side,
    mask: bool,
) -> Result<ResolvedOpening<'a>, String> {
    if pad.through_hole {
        return Ok(if mask { ResolvedOpening::Default(pad) } else { ResolvedOpening::Closed });
    }
    if placement.bottom != (side == Side::Back) {
        return Ok(ResolvedOpening::Closed);
    }
    let Some((authored, stack)) = stack else { return Ok(ResolvedOpening::Default(pad)) };
    let opening = if mask { &stack.mask.component_side } else { &stack.paste.component_side };
    let margin = match (opening.mode, opening.from, opening.expansion_nm) {
        (OpeningMode::Rule, _, _) => return Ok(ResolvedOpening::Default(pad)),
        (OpeningMode::None, None, None) if opening.shapes.is_empty() => return Ok(ResolvedOpening::Closed),
        (OpeningMode::Expansion, None | Some(Edge::Pad), Some(margin)) => margin,
        _ => return Err(format!("Pad {} has an unsupported fabrication opening.", pad.number)),
    };
    if margin == 0 {
        return Ok(ResolvedOpening::Default(pad));
    }
    // Opening validation bounds both the signed margin and dimensions to 100 mm;
    // their sum is safe in signed nanometers, including a fully closed opening.
    let (width, height) = (authored.width_nm + 2 * margin, authored.height_nm + 2 * margin);
    if width <= 0 || height <= 0 {
        return Ok(ResolvedOpening::Closed);
    }
    let mut aperture = pad.clone();
    aperture.size_nm = (width, height);
    aperture.copper = Some(rectangle_points(placement, authored.center, width, height, authored.rotation));
    if aperture.shape == PadShape::RoundedRectangle {
        aperture.corner_radius_nm = (authored.corner_radius_nm + margin).clamp(0, width.min(height) / 2);
        if aperture.corner_radius_nm == 0 {
            aperture.shape = PadShape::Rectangle;
        }
    }
    Ok(ResolvedOpening::Expanded(Box::new(aperture)))
}
