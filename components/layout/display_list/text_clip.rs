/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! `background-clip: text`: <https://drafts.csswg.org/css-backgrounds-4/#background-clip>.
//!
//! WebRender has no clip in the shape of text, so the text of the element is drawn into an
//! alpha image that masks its background. The image has the resolution of the device and lines
//! up with its pixels, which makes the edges those of text painted as usual.

use std::sync::Arc;

use app_units::Au;
use euclid::{Box2D, Point2D, Transform2D};
use fonts::{FontRef, ShapedTextSlice};
use net_traits::image_cache::{TextMask, TextMaskRect, TextMaskRun};
use servo_base::id::ScrollTreeNodeId;
use style::Zero;
use style::computed_values::text_decoration_style::T as ComputedTextDecorationStyle;
use style::properties::longhands::visibility::computed_value::T as Visibility;
use style::values::specified::text::TextDecorationLine;
use webrender_api::units::{DevicePixel, LayoutPixel, LayoutRect};
use webrender_api::{
    self as wr, BorderRadius, ClipChainId, ClipMode, ComplexClipRegion, FontInstanceFlags,
    FontInstanceKey, GlyphInstance,
};

use super::conversions::ToWebRender;
use super::{ClipId, DisplayListBuilder, FragmentTextDecorations, TraversalState, collect_glyphs};
use crate::flow::inline::TypesetOrientation;
use crate::fragment_tree::{
    BoxFragment, BoxFragmentWithStyle, CumulativeContentRectCalculation, Fragment, FragmentFlags,
    PositioningFragment, TextFragment,
};
use crate::geom::PhysicalPoint;
use crate::style_ext::ComputedValuesExt;

type LayoutToDevice = Transform2D<f32, LayoutPixel, DevicePixel>;
type DeviceRect = Box2D<f32, DevicePixel>;

/// The most pixels in a mask. The mask of a larger text gets a lower resolution.
const MAX_PIXELS: f32 = 32. * 1024. * 1024.;

/// The largest scale of an element that its mask follows.
const MAX_ELEMENT_SCALE: f32 = 4.;

/// Define a WebRender clip chain that clips to the text of `fragment` within its border box,
/// `border_rect`. Without any text, the chain clips everything.
pub(super) fn define_text_clip_chain(
    builder: &mut DisplayListBuilder,
    fragment: &BoxFragmentWithStyle<'_>,
    state: &TraversalState,
    border_rect: LayoutRect,
    border_radius: BorderRadius,
) -> ClipChainId {
    let content_state = state.push_box_fragment(fragment);
    let mask = define_text_mask(builder, fragment, state, &content_state, border_rect);

    let content_spatial_id = builder.spatial_id(content_state.spatial_id);
    let mask_clip = match mask {
        Some((image, rect)) => builder.wr().define_clip_image_mask(
            content_spatial_id,
            wr::ImageMask { image, rect },
            &[],
            wr::FillRule::Nonzero,
        ),
        None => builder
            .wr()
            .define_clip_rect(content_spatial_id, LayoutRect::zero()),
    };
    let spatial_id = builder.spatial_id(state.spatial_id);
    let border_clip = if border_radius.is_zero() {
        builder.wr().define_clip_rect(spatial_id, border_rect)
    } else {
        builder.wr().define_clip_rounded_rect(
            spatial_id,
            ComplexClipRegion {
                rect: border_rect,
                radii: border_radius,
                mode: ClipMode::Clip,
            },
        )
    };
    let parent = match builder.clip_chain_id(content_state.clip_id) {
        ClipChainId::INVALID => None,
        parent => Some(parent),
    };
    builder
        .wr()
        .define_clip_chain(parent, [mask_clip, border_clip])
}

/// Make the mask image of the text in `fragment`. Returns its key and the area it covers, in
/// the coordinates of the contents of `fragment`.
fn define_text_mask(
    builder: &DisplayListBuilder,
    fragment: &BoxFragmentWithStyle<'_>,
    state: &TraversalState,
    content_state: &TraversalState,
    border_rect: LayoutRect,
) -> Option<(wr::ImageKey, LayoutRect)> {
    let node = content_state.spatial_id;
    let scroll_tree = &builder.paint_info.scroll_tree;
    let node_to_root = scroll_tree
        .cumulative_node_to_root_transform(node)
        .to_transform()
        .to_2d()
        .pre_translate(scroll_tree.reference_frame_offset(node).to_vector());

    // Follow the scale that the element is painted at, in steps, so that the text stays sharp
    // without a new mask for every frame of an animation.
    let element_scale = f32::max(
        node_to_root.m11.hypot(node_to_root.m12),
        node_to_root.m21.hypot(node_to_root.m22),
    );
    let element_scale = ((element_scale * 2.).ceil() / 2.).clamp(1., MAX_ELEMENT_SCALE);
    let scale = builder.device_pixel_ratio.get() * element_scale;

    // Where the element is only moved, line the mask up with the pixels of the device. Quarters
    // of a pixel keep the number of masks small while the element moves.
    let is_translation = node_to_root.m11 == 1. &&
        node_to_root.m22 == 1. &&
        node_to_root.m12 == 0. &&
        node_to_root.m21 == 0.;
    let phase = |offset: f32| {
        if is_translation {
            ((offset * scale).rem_euclid(1.) * 4.).round() / 4.
        } else {
            0.
        }
    };
    let phase = (phase(node_to_root.m31), phase(node_to_root.m32));

    // Contents that scroll within the element have to be in the mask beyond its border box.
    let visible_rect = (content_state.spatial_id == state.spatial_id).then_some(border_rect);

    let collect = |scale: f32| {
        let to_device = LayoutToDevice::scale(scale, scale).then_translate(phase.into());
        let clip = visible_rect.map_or(
            DeviceRect::new(Point2D::splat(f32::MIN), Point2D::splat(f32::MAX)),
            |rect| to_device.outer_transformed_box(&rect),
        );
        let mut collector = TextCollector {
            builder,
            node,
            to_device,
            runs: Vec::new(),
            fonts: Vec::new(),
            lines: Vec::new(),
            bounds: DeviceRect::zero(),
            glyph_buffer: Vec::new(),
        };
        let mask_state = MaskState {
            origin: content_state.origin,
            spatial_id: node,
            clip_id: content_state.clip_id,
            to_device,
            clip,
            text_decorations: content_state.text_decorations.clone(),
        };
        for child in &fragment.children {
            collector.collect(&mask_state, child);
        }
        collector
    };
    let mut collector = collect(scale);
    let pixels = collector.bounds.width() * collector.bounds.height();
    if pixels > MAX_PIXELS {
        collector = collect(scale * (MAX_PIXELS / pixels).sqrt());
    }

    let bounds = collector.bounds.round_out();
    if bounds.is_empty() {
        return None;
    }
    let rect = collector
        .to_device
        .inverse()?
        .outer_transformed_box(&bounds);
    let (mask, fonts) = collector.into_mask(bounds);
    let key = builder
        .image_resolver
        .image_cache
        .text_mask_key(&mask, &|| {
            builder.font_context.rasterize_text_mask(&mask, &fonts)
        })?;
    Some((key, rect))
}

/// The part of a [`TraversalState`] that the text in a mask depends on.
#[derive(Clone)]
struct MaskState {
    origin: PhysicalPoint<Au>,
    spatial_id: ScrollTreeNodeId,
    clip_id: ClipId,
    /// The transform from the coordinates of `spatial_id`.
    to_device: LayoutToDevice,
    /// The bounds of the clips on the contents of the element with the mask.
    clip: DeviceRect,
    text_decorations: FragmentTextDecorations,
}

/// Collects the text of an element and its in-flow and floated descendants, in pixels of the
/// device.
struct TextCollector<'a, 'b> {
    builder: &'a DisplayListBuilder<'b>,
    /// The spatial node of the mask, and the transform from its coordinates.
    node: ScrollTreeNodeId,
    to_device: LayoutToDevice,
    runs: Vec<TextMaskRun>,
    fonts: Vec<(FontRef, FontInstanceFlags)>,
    lines: Vec<TextMaskRect>,
    /// The area with all of the text.
    bounds: DeviceRect,
    glyph_buffer: Vec<GlyphInstance>,
}

impl TextCollector<'_, '_> {
    fn collect(&mut self, state: &MaskState, fragment: &Fragment) {
        match fragment {
            Fragment::LayoutRoot(layout_root) => self.collect(state, &layout_root.inner()),
            Fragment::Box(box_fragment) => self.collect_box(state, box_fragment),
            Fragment::Float(box_fragment) => {
                let state = MaskState {
                    text_decorations: Default::default(),
                    ..state.clone()
                };
                self.collect_box(&state, box_fragment);
            },
            Fragment::Positioning(positioning_fragment) => {
                self.collect_positioning(state, positioning_fragment);
            },
            Fragment::Text(text_fragment) => self.collect_text(state, text_fragment),
            Fragment::AbsoluteOrFixedPositionedPlaceholder(..) |
            Fragment::Image(..) |
            Fragment::IFrame(..) => {},
        }
    }

    fn collect_box(&mut self, state: &MaskState, box_fragment: &Arc<BoxFragment>) {
        let fragment = &box_fragment.with_style();
        if fragment.base.flags.contains(FragmentFlags::IS_COLLAPSED) ||
            fragment
                .style()
                .get_box()
                .position
                .is_absolutely_positioned()
        {
            return;
        }

        let mut inner_state = state.clone();
        inner_state.text_decorations = state.text_decorations.for_child(fragment);
        if fragment.stacking_context_type().is_some() {
            // The box may have its own reference frame. It has no node if it is not displayed.
            let Some(node) = fragment.spatial_tree_node() else {
                return;
            };
            let frame_origin = self
                .builder
                .paint_info
                .scroll_tree
                .reference_frame_offset(node)
                .map(Au::from_f32_px);
            inner_state.origin = fragment
                .cumulative_content_box_rect(
                    CumulativeContentRectCalculation::AlreadyDoneWithStackingContextTree,
                )
                .origin -
                frame_origin.to_vector().cast_unit();
            inner_state.spatial_id = node;
        } else {
            inner_state.origin += fragment.content_rect().origin.to_vector();
        }
        if let Some(node) = fragment.generated_scroll_tree_node_id() {
            inner_state.spatial_id = node;
        }
        if inner_state.spatial_id != state.spatial_id {
            let Some(to_device) = self.transform_from(inner_state.spatial_id) else {
                return;
            };
            inner_state.to_device = to_device;
        }
        if let Some(clip_id) = fragment.generated_clip_id() {
            self.apply_clip(&mut inner_state, clip_id);
        }
        for child in &fragment.children {
            self.collect(&inner_state, child);
        }
    }

    fn collect_positioning(&mut self, state: &MaskState, fragment: &PositioningFragment) {
        let mut state = state.clone();
        state.origin += fragment.base.rect().origin.to_vector();
        if let Some(ellipsis) = &fragment.line_ellipsis {
            if fragment.style.borrow().get_inherited_box().visibility == Visibility::Visible {
                self.collect_glyphs(
                    &state,
                    &ellipsis.glyphs,
                    state.origin + ellipsis.baseline.to_vector(),
                    TypesetOrientation::Horizontal,
                    Au::zero(),
                    &ellipsis.font,
                    ellipsis.font_key,
                );
            }
            self.apply_clip(&mut state, fragment.line_ellipsis_clip());
        }
        for child in &fragment.children {
            self.collect(&state, child);
        }
    }

    fn collect_text(&mut self, state: &MaskState, fragment: &TextFragment) {
        let style = fragment.style();
        if style.get_inherited_box().visibility != Visibility::Visible {
            return;
        }
        let Some(shaped_text_slice) = &fragment.shaped_text_slice else {
            return;
        };
        let (glyph_origin, baseline) = fragment.baselines(state.origin);
        if !shaped_text_slice.all_white_space() {
            self.collect_glyphs(
                state,
                shaped_text_slice,
                glyph_origin,
                fragment.orientation,
                fragment.justification_adjustment,
                &fragment.font,
                fragment.font_key,
            );
        }

        // shortcut: dotted, dashed and wavy lines are solid here, and text that is at an angle
        // to the element has none. Both need more than rectangles in the mask.
        let to_device = state.to_device;
        let is_upright = to_device.m12 == 0. && to_device.m21 == 0.;
        if state.text_decorations.0.is_empty() || !is_upright {
            return;
        }
        let metrics = fragment.font.metrics(style.typographic_mode());
        let device_pixel_ratio = self.builder.device_pixel_ratio.get();
        for line in [
            TextDecorationLine::UNDERLINE,
            TextDecorationLine::OVERLINE,
            TextDecorationLine::LINE_THROUGH,
        ] {
            for decoration in fragment.resolve_text_decorations(
                &state.text_decorations,
                line,
                metrics,
                device_pixel_ratio,
            ) {
                let second_range = (decoration.style == ComputedTextDecorationStyle::Double)
                    .then(|| decoration.second_block_range(line, device_pixel_ratio));
                for range in [Some(decoration.block_range()), second_range]
                    .into_iter()
                    .flatten()
                {
                    let rect = fragment
                        .rect_relative_to_baseline(&baseline, range)
                        .to_webrender();
                    let rect = to_device.outer_transformed_box(&rect).round();
                    let rect = rect.intersection_unchecked(&state.clip);
                    if !rect.is_empty() {
                        self.bounds = self.bounds.union(&rect);
                        self.lines.push(to_mask_rect(rect));
                    }
                }
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn collect_glyphs(
        &mut self,
        state: &MaskState,
        shaped_text_slice: &ShapedTextSlice,
        origin: PhysicalPoint<Au>,
        orientation: TypesetOrientation,
        justification_adjustment: Au,
        font: &FontRef,
        font_key: FontInstanceKey,
    ) {
        let largest_advance = collect_glyphs(
            &mut self.glyph_buffer,
            shaped_text_slice,
            origin,
            orientation,
            justification_adjustment,
        );
        // The glyphs may be larger than their advances and the metrics of the font say.
        let margin = largest_advance.max(font.descriptor.pt_size) * 2;
        let bounds = LayoutRect::from_points(self.glyph_buffer.iter().map(|glyph| glyph.point));
        let bounds = state
            .to_device
            .outer_transformed_box(&bounds.inflate(margin.to_f32_px(), margin.to_f32_px()))
            .intersection_unchecked(&state.clip);
        if self.glyph_buffer.is_empty() || bounds.is_empty() {
            return;
        }
        self.bounds = self.bounds.union(&bounds);

        let quantize = |value: f32| (value * TextMask::PRECISION).round() as i32;
        let to_device = &state.to_device;
        let transform = [to_device.m11, to_device.m21, to_device.m12, to_device.m22].map(quantize);
        let clip = to_mask_rect(state.clip);
        let glyphs = self.glyph_buffer.iter().map(|glyph| {
            let point = to_device.transform_point(glyph.point);
            (glyph.index, quantize(point.x), quantize(point.y))
        });
        match self.runs.last_mut() {
            Some(run) if run.font == font_key && run.transform == transform && run.clip == clip => {
                run.glyphs.extend(glyphs);
            },
            _ => {
                self.runs.push(TextMaskRun {
                    font: font_key,
                    transform,
                    glyphs: glyphs.collect(),
                    clip,
                });
                self.fonts
                    .push((font.clone(), orientation.webrender_font_instance_flags()));
            },
        }
    }

    /// Clip to the bounds of the given clip and of its ancestors up to the clip of `state`.
    ///
    /// shortcut: this ignores rounded corners and the shapes of `clip-path`, which only matters
    /// for text that such a descendant cuts off.
    fn apply_clip(&self, state: &mut MaskState, clip_id: ClipId) {
        let mut current_id = clip_id;
        while current_id != state.clip_id && current_id != ClipId::INVALID {
            let clip = self.builder.clip_store.get(current_id);
            if let Some(to_device) = self.transform_from(clip.parent_scroll_node_id) {
                state.clip = state
                    .clip
                    .intersection_unchecked(&to_device.outer_transformed_box(&clip.rect));
            }
            current_id = clip.parent_clip_id;
        }
        state.clip_id = clip_id;
    }

    /// The transform from the coordinates of `node`, or `None` if there is no such transform.
    ///
    /// shortcut: this ignores perspective between the element and its descendant.
    fn transform_from(&self, node: ScrollTreeNodeId) -> Option<LayoutToDevice> {
        if node == self.node {
            return Some(self.to_device);
        }
        let scroll_tree = &self.builder.paint_info.scroll_tree;
        let node_to_root = scroll_tree
            .cumulative_node_to_root_transform(node)
            .to_transform()
            .pre_translate(scroll_tree.reference_frame_offset(node).to_vector().to_3d());
        let root_to_mask = scroll_tree.cumulative_root_to_node_transform(self.node)?;
        Some(
            node_to_root
                .then(&root_to_mask.to_transform())
                .to_2d()
                .then(&self.to_device),
        )
    }

    /// The mask of the text within `bounds`, with the font of each of its runs.
    fn into_mask(self, bounds: DeviceRect) -> (TextMask, Vec<(FontRef, FontInstanceFlags)>) {
        let bounds = to_mask_rect(bounds);
        let within_bounds = |rect: TextMaskRect| TextMaskRect {
            left: rect.left.max(bounds.left) - bounds.left,
            top: rect.top.max(bounds.top) - bounds.top,
            right: rect.right.min(bounds.right) - bounds.left,
            bottom: rect.bottom.min(bounds.bottom) - bounds.top,
        };
        let origin = (
            bounds.left * TextMask::PRECISION as i32,
            bounds.top * TextMask::PRECISION as i32,
        );
        let mut runs = self.runs;
        for run in &mut runs {
            run.clip = within_bounds(run.clip);
            for (_, x, y) in &mut run.glyphs {
                *x -= origin.0;
                *y -= origin.1;
            }
        }
        let mask = TextMask {
            width: (bounds.right - bounds.left) as u32,
            height: (bounds.bottom - bounds.top) as u32,
            runs,
            lines: self.lines.into_iter().map(within_bounds).collect(),
        };
        (mask, self.fonts)
    }
}

fn to_mask_rect(rect: DeviceRect) -> TextMaskRect {
    TextMaskRect {
        left: rect.min.x.round() as i32,
        top: rect.min.y.round() as i32,
        right: rect.max.x.round() as i32,
        bottom: rect.max.y.round() as i32,
    }
}
