/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The first available font of a math box, read through its OpenType MATH table.
//! <https://w3c.github.io/mathml-core/#font-size-scriptlevel-example>

use app_units::Au;
use mjw::dictionary::Axis;
use mjw::font::{
    FallbackMetrics, Glyph, GlyphPart, GlyphVariant, InkBounds, MathConstant, MathFont,
};
use servo_base::id::PainterId;
use skrifa::GlyphId;
use skrifa::raw::TableProvider;
use skrifa::raw::tables::math::{
    MathConstant as FontMathConstant, PartFlags as FontPartFlags, StretchAxis as FontStretchAxis,
};
use style::Zero;
use style::properties::ComputedValues;
use webrender_api::FontInstanceKey;

use crate::FontContext;
use crate::font::FontRef;

/// The first available font of a math box, read through its OpenType MATH table. Constants are
/// converted from design units at the box's font size.
pub struct MathFontRef {
    font: Option<FontRef>,
    /// The key the paint side needs for the same font.
    font_key: Option<FontInstanceKey>,
    font_size: Au,
}

impl MathFontRef {
    pub fn new(font_context: &FontContext, painter_id: PainterId, style: &ComputedValues) -> Self {
        let font = font_context
            .font_group(style.clone_font())
            .first(font_context);
        let font_key = font.as_ref().map(|font| font.key(painter_id, font_context));
        Self {
            font,
            font_key,
            font_size: Au::from_f32_px(style.get_font().font_size.computed_size().px()),
        }
    }

    fn skrifa_font(&self) -> Option<&skrifa::Font> {
        let font = self.font.as_ref()?.skrifa_font();
        Some(font)
    }

    /// How the font stretches a glyph along `axis`.
    fn glyph_construction(
        &self,
        glyph: Glyph,
        axis: Axis,
    ) -> Option<skrifa::raw::tables::math::MathGlyphConstruction<'_>> {
        let axis = match axis {
            Axis::Block => FontStretchAxis::Vertical,
            Axis::Inline => FontStretchAxis::Horizontal,
        };
        self.skrifa_font()?
            .tables()
            .math()
            .ok()?
            .math_variants()
            .ok()?
            .glyph_construction(glyph_id(glyph), axis)
    }

    /// Convert a value in font design units to app units at this font's size.
    fn to_app_units(&self, value: f32) -> Au {
        let units_per_em = self.skrifa_font().map_or(0, |font| font.units_per_em()) as f32;
        if units_per_em == 0.0 {
            return Au::zero();
        }
        Au::from_f32_px(self.font_size.to_f32_px() * value / units_per_em)
    }

    fn x_height(&self) -> Au {
        let x_height = self
            .font
            .as_ref()
            .map_or(Au::zero(), |font| font.horizontal_metrics().x_height);
        // TODO: half an em stands in for a missing x-height. Measure it when the metrics say so.
        if x_height.is_zero() {
            self.font_size / 2
        } else {
            x_height
        }
    }

    /// The closest thing the font has to a rule thickness, its underline thickness.
    fn default_rule_thickness(&self) -> Au {
        let thickness = self
            .font
            .as_ref()
            .map_or(Au::zero(), |font| font.horizontal_metrics().underline_size);
        // TODO: a font with no underline uses a ratio. Its rule thickness would be better where the font reports one.
        if thickness.is_zero() {
            self.font_size / 14
        } else {
            thickness
        }
    }
}

impl MathFontRef {
    pub fn font(&self) -> Option<&FontRef> {
        self.font.as_ref()
    }

    pub fn font_key(&self) -> Option<FontInstanceKey> {
        self.font_key
    }
}

impl MathFont for MathFontRef {
    /// The constants the MATH table leaves out, from the spec fallback table.
    /// <https://w3c.github.io/mathml-core/#layout-constants-mathconstants>
    fn fallbacks(&self) -> FallbackMetrics {
        FallbackMetrics {
            font_size: self.font_size,
            default_rule_thickness: self.default_rule_thickness(),
            x_height: self.x_height(),
            // TODO: the shifts the MATH table leaves out start at the baseline. The spec's fallback
            // table has real values.
            subscript_offset: Au::zero(),
            superscript_offset: Au::zero(),
        }
    }

    fn constant(&self, constant: MathConstant) -> Option<Au> {
        let math = self.skrifa_font()?.tables().math().ok()?;
        let constants = math.math_constants().ok()?;
        // Both lists hold the constants in the order of the OpenType MATH table.
        let value = constants.constant(FontMathConstant::new(constant as u8)?);
        Some(match constant {
            // These are percentages, so they are not in design units.
            MathConstant::ScriptPercentScaleDown |
            MathConstant::ScriptScriptPercentScaleDown |
            MathConstant::RadicalDegreeBottomRaisePercent => Au::from_f32_px(value as f32),
            _ => self.to_app_units(value as f32),
        })
    }

    fn glyph(&self, character: char) -> Option<Glyph> {
        let glyph = self.skrifa_font()?.charmap().map_unicode(character)?;
        Some(Glyph::new(glyph.to_u32()))
    }

    fn advance(&self, glyph: Glyph) -> Au {
        let Some(font) = self.skrifa_font() else {
            return Au::zero();
        };
        self.to_app_units(font.glyph_metrics().h_advance(glyph_id(glyph)))
    }

    fn ink_bounds(&self, glyph: Glyph) -> InkBounds {
        let ink = InkBounds {
            ascent: Au::zero(),
            descent: Au::zero(),
        };
        let Some(font) = self.skrifa_font() else {
            return ink;
        };
        let Some(extents) = font.glyph_metrics().extents(glyph_id(glyph)) else {
            return ink;
        };
        InkBounds {
            ascent: self.to_app_units(extents.y_bearing.max(0.0)),
            descent: self.to_app_units((extents.height - extents.y_bearing).max(0.0)),
        }
    }

    fn italic_correction(&self, glyph: Glyph) -> Au {
        let Some(font) = self.skrifa_font() else {
            return Au::zero();
        };
        let correction = font
            .tables()
            .math()
            .ok()
            .and_then(|math| math.math_glyph_info().ok())
            .and_then(|info| info.math_italics_correction_info())
            .and_then(|info| info.ok())
            .and_then(|info| info.correction(glyph_id(glyph)));
        self.to_app_units(correction.unwrap_or(0) as f32)
    }

    /// The growing variants the MATH table names for a glyph, smallest first.
    fn variants(&self, glyph: Glyph, axis: Axis) -> Vec<GlyphVariant> {
        let Some(construction) = self.glyph_construction(glyph, axis) else {
            return Vec::new();
        };
        construction
            .math_glyph_variant_records()
            .iter()
            .map(|record| GlyphVariant {
                glyph: Glyph::new(record.variant_glyph().to_u32()),
                size: self.to_app_units(record.advance_measurement().to_u16() as f32),
            })
            .collect()
    }

    fn min_connector_overlap(&self) -> Au {
        let Some(variants) = self
            .skrifa_font()
            .and_then(|font| font.tables().math().ok()?.math_variants().ok())
        else {
            return Au::zero();
        };
        self.to_app_units(variants.min_connector_overlap().to_u16() as f32)
    }

    /// How the MATH table assembles the glyph from parts, which is what a target no variant covers
    /// needs.
    fn assembly(&self, glyph: Glyph, axis: Axis) -> Option<Vec<GlyphPart>> {
        let assembly = self
            .glyph_construction(glyph, axis)?
            .glyph_assembly()?
            .ok()?;
        Some(
            assembly
                .part_records()
                .iter()
                .map(|part| GlyphPart {
                    glyph: Glyph::new(part.glyph_id().to_u32()),
                    full_advance: self.to_app_units(part.full_advance().to_u16() as f32),
                    start_connector: self
                        .to_app_units(part.start_connector_length().to_u16() as f32),
                    end_connector: self.to_app_units(part.end_connector_length().to_u16() as f32),
                    extends: part.part_flags().contains(FontPartFlags::EXTENDER_FLAG),
                })
                .collect(),
        )
    }
}

fn glyph_id(glyph: Glyph) -> GlyphId {
    GlyphId::new(glyph.index())
}

// <https://w3c.github.io/mathml-core/#layout-constants-mathconstants>
impl MathFontRef {}
