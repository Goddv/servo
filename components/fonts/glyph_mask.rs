/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Draws text into alpha masks, for `background-clip: text`.
//!
//! This uses WebRender's own glyph rasterizer, so that a background clipped to text has the
//! same edges as text of a plain color: the same hinting and smoothing, synthetic bold and
//! oblique, and the silhouettes of emoji.

use std::sync::Arc;

use fonts_traits::FontIdentifier;
use net_traits::image_cache::{TextMask, TextMaskRect, TextMaskRun};
use rustc_hash::FxHashMap;
use servo_config::pref;
use webrender_api::units::DevicePoint;
use webrender_api::{FontInstanceFlags, FontKey, FontRenderMode, IdNamespace};
use wr_glyph_rasterizer::platform::font::FontContext as PlatformFontContext;
use wr_glyph_rasterizer::{
    BaseFontInstance, FONT_SIZE_LIMIT, FontInstance, FontTransform, GlyphKey, RasterizedGlyph,
    SubpixelDirection,
};

use crate::{Font, FontRef};

/// The glyph rasterizer of a [`crate::FontContext`], with the fonts it has drawn with.
#[derive(Default)]
pub(crate) struct GlyphMaskRasterizer {
    context: Option<PlatformFontContext>,
    font_keys: FxHashMap<FontIdentifier, FontKey>,
}

impl GlyphMaskRasterizer {
    /// Draw `mask`, as one byte of alpha per pixel. `fonts` has the font of each of its runs,
    /// with the flags for the orientation of the text.
    pub(crate) fn rasterize(
        &mut self,
        mask: &TextMask,
        fonts: &[(FontRef, FontInstanceFlags)],
    ) -> Vec<u8> {
        let mut canvas = Canvas {
            width: mask.width as i32,
            height: mask.height as i32,
            pixels: vec![0; mask.width as usize * mask.height as usize],
        };
        for (run, (font, flags)) in mask.runs.iter().zip(fonts) {
            self.draw_run(&mut canvas, run, font, *flags);
        }
        for line in &mask.lines {
            canvas.draw(*line, |_, _| 255);
        }
        canvas.pixels
    }

    fn draw_run(
        &mut self,
        canvas: &mut Canvas,
        run: &TextMaskRun,
        font: &Font,
        flags: FontInstanceFlags,
    ) {
        let context = self.context.get_or_insert_with(PlatformFontContext::new);
        let Some(font_key) = font_key(context, &mut self.font_keys, font) else {
            return;
        };

        let font_size = font.descriptor.pt_size.to_f32_px();
        let mut instance = FontInstance::from_base(Arc::new(BaseFontInstance::new(
            run.font,
            font_key,
            font_size,
            Some(font.webrender_font_instance_options(flags)),
            Some(font.webrender_font_instance_platform_options()),
            font.webrender_variations(),
        )));

        // Text on an opaque background gets its smoothing from the subpixel mode, also where
        // the system only has grayscale. A mask has a single channel, so it is the latter here.
        let render_mode = if !pref!(gfx_text_antialiasing_enabled) {
            FontRenderMode::Mono
        } else if pref!(gfx_subpixel_text_antialiasing_enabled) {
            FontRenderMode::Subpixel
        } else {
            FontRenderMode::Alpha
        };
        instance.render_mode = render_mode.limit_by(instance.render_mode);
        PlatformFontContext::prepare_font(&mut instance);
        instance.disable_subpixel_aa();

        let [scale_x, skew_x, skew_y, scale_y] = run
            .transform
            .map(|value| value as f32 / TextMask::PRECISION);
        let only_scales = skew_x == 0. && skew_y == 0. && scale_x == scale_y && scale_x > 0.;
        let scale = if only_scales {
            scale_x
        } else {
            (scale_x * scale_y - skew_x * skew_y).abs().sqrt()
        };
        if scale == 0. {
            return;
        }
        if !only_scales {
            instance.transform = FontTransform::new(
                scale_x / scale,
                skew_x / scale,
                skew_y / scale,
                scale_y / scale,
            );
            instance.flags |= FontInstanceFlags::TRANSFORM_GLYPHS;
        }

        // As WebRender does, draw very large glyphs at the size limit and enlarge them.
        let enlargement = (font_size * scale / FONT_SIZE_LIMIT).max(1.);
        instance.size = (font_size * scale / enlargement).into();
        if enlargement > 1. {
            instance.disable_subpixel_position();
        }

        // WebRender places glyphs at whole pixels, or at quarters of one along the line.
        let direction = instance.get_subpx_dir();
        let (bias_x, bias_y) = match direction {
            SubpixelDirection::None => (0.5, 0.5),
            SubpixelDirection::Horizontal => (0.125, 0.5),
            SubpixelDirection::Vertical => (0.5, 0.125),
        };

        let mut glyphs: FxHashMap<GlyphKey, Option<RasterizedGlyph>> = FxHashMap::default();
        PlatformFontContext::begin_rasterize(&instance);
        for &(index, x, y) in &run.glyphs {
            // The upper bits of a glyph key are taken.
            if index >= 1 << 26 {
                continue;
            }
            let position = DevicePoint::new(x as f32, y as f32) / TextMask::PRECISION / enlargement;
            let key = GlyphKey::new(index, position, direction);
            let glyph = glyphs.entry(key).or_insert_with(|| {
                let mut glyph = context.rasterize_glyph(&instance, &key).ok()?;
                glyph.downscale_bitmap_if_required(&instance);
                Some(glyph)
            });
            if let Some(glyph) = glyph {
                let scale = glyph.scale * enlargement;
                canvas.draw_glyph(
                    glyph,
                    (position.x + bias_x).floor() * enlargement + glyph.left * scale,
                    (position.y + bias_y).floor() * enlargement - glyph.top * scale,
                    scale,
                    run.clip,
                );
            }
        }
        PlatformFontContext::end_rasterize(&instance);
    }
}

/// The key of a font in `context`, which gets the font if it does not have it yet.
fn font_key(
    context: &mut PlatformFontContext,
    font_keys: &mut FxHashMap<FontIdentifier, FontKey>,
    font: &Font,
) -> Option<FontKey> {
    let identifier = font.identifier();
    if let Some(font_key) = font_keys.get(&*identifier) {
        return Some(*font_key);
    }
    let font_key = FontKey(IdNamespace(0), font_keys.len() as u32);
    match &*identifier {
        FontIdentifier::Local(identifier) => {
            context.add_native_font(&font_key, identifier.native_font_handle());
        },
        FontIdentifier::Web(_) | FontIdentifier::ArrayBuffer(_) => {
            let font_data = font.font_data_and_index().ok()?;
            let bytes = Arc::new(font_data.data.as_ref().to_vec());
            context.add_raw_font(&font_key, bytes, font_data.index);
        },
    }
    font_keys.insert(identifier.clone(), font_key);
    Some(font_key)
}

struct Canvas {
    width: i32,
    height: i32,
    pixels: Vec<u8>,
}

impl Canvas {
    /// Draw over the pixels in `rect`, with the coverage of the pixel at each position.
    fn draw(&mut self, rect: TextMaskRect, coverage: impl Fn(i32, i32) -> u8) {
        for y in rect.top.max(0)..rect.bottom.min(self.height) {
            for x in rect.left.max(0)..rect.right.min(self.width) {
                let pixel = &mut self.pixels[(y * self.width + x) as usize];
                let uncovered = (255 - *pixel as u16) * (255 - coverage(x, y) as u16);
                *pixel = 255 - ((uncovered + 127) / 255) as u8;
            }
        }
    }

    fn draw_glyph(
        &mut self,
        glyph: &RasterizedGlyph,
        left: f32,
        top: f32,
        scale: f32,
        clip: TextMaskRect,
    ) {
        // The alpha of a pixel is the last of its four bytes.
        let alpha = |x: i32, y: i32| {
            if x < 0 || y < 0 || x >= glyph.width || y >= glyph.height {
                return 0;
            }
            glyph.bytes[(y * glyph.width + x) as usize * 4 + 3]
        };
        let rect = TextMaskRect {
            left: clip.left.max(left.floor() as i32),
            top: clip.top.max(top.floor() as i32),
            right: clip
                .right
                .min((left + glyph.width as f32 * scale).ceil() as i32),
            bottom: clip
                .bottom
                .min((top + glyph.height as f32 * scale).ceil() as i32),
        };
        if scale == 1. && left.fract() == 0. && top.fract() == 0. {
            let (left, top) = (left as i32, top as i32);
            self.draw(rect, |x, y| alpha(x - left, y - top));
            return;
        }
        self.draw(rect, |x, y| {
            let x = (x as f32 + 0.5 - left) / scale - 0.5;
            let y = (y as f32 + 0.5 - top) / scale - 0.5;
            let (column, row) = (x.floor() as i32, y.floor() as i32);
            let (x, y) = (x - x.floor(), y - y.floor());
            let mix = |start: f32, end: f32, amount: f32| start + (end - start) * amount;
            let in_row = |row| mix(alpha(column, row) as f32, alpha(column + 1, row) as f32, x);
            mix(in_row(row), in_row(row + 1), y).round() as u8
        });
    }
}
