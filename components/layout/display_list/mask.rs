/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! CSS masks: <https://drafts.fxtf.org/css-masking/#mask-layers>.
//!
//! The first `mask-image` layer that names an image is painted as a WebRender image mask
//! clip on the element's stacking context. WebRender reads one channel of a mask image,
//! so the image's alpha channel is uploaded on its own (`mask-mode: alpha`, which is
//! what `match-source` means for an image). A mask image covers one tile: a mask that
//! repeats into a larger area is clipped to its first tile.

use app_units::Au;
use euclid::{Size2D, Vector2D};
use net_traits::image_cache::Image as CachedImage;
use style::computed_values::background_clip::single_value::T as Clip;
use style::computed_values::background_origin::single_value::T as Origin;
use style::values::computed::Image;
use webrender_api::units::LayoutRect;
use webrender_api::{self as wr, ClipChainId, SpatialId};

use super::background::{get_cyclic, tile_size};
use super::{BuilderForBoxFragment, DisplayListBuilder};
use crate::context::ResolvedImage;
use crate::fragment_tree::BoxFragmentWithStyle;
use crate::geom::PhysicalPoint;
use crate::replaced::NaturalSizes;

/// Define a WebRender clip chain that masks the element by its first mask image, on top
/// of `parent_clip_chain_id`. Returns `None` when there is nothing to mask with yet, such
/// as an image still loading or a gradient, which is not supported.
pub(super) fn define_mask_clip_chain(
    builder: &mut DisplayListBuilder,
    fragment: &BoxFragmentWithStyle<'_>,
    containing_block_origin: PhysicalPoint<Au>,
    spatial_id: SpatialId,
    parent_clip_chain_id: Option<ClipChainId>,
) -> Option<ClipChainId> {
    let style = fragment.style();
    let svg = style.get_svg();
    let (layer_index, image) = svg
        .mask_image
        .0
        .iter()
        .enumerate()
        .find(|(_, image)| !matches!(image, Image::None))?;

    let node = fragment.base.tag.map(|tag| tag.node);
    let ResolvedImage::Image { image, size, .. } =
        builder.image_resolver.resolve_image(node, image).ok()?
    else {
        return None;
    };

    let fragment_builder = BuilderForBoxFragment::new(fragment, containing_block_origin);
    let positioning_area = match get_cyclic(&svg.mask_origin.0, layer_index) {
        Origin::ContentBox => *fragment_builder.content_rect(),
        Origin::PaddingBox => *fragment_builder.padding_rect(),
        Origin::BorderBox => fragment_builder.border_rect,
    };
    let painting_area = match get_cyclic(&svg.mask_clip.0, layer_index) {
        Clip::ContentBox => *fragment_builder.content_rect(),
        Clip::PaddingBox => *fragment_builder.padding_rect(),
        Clip::BorderBox | Clip::BorderArea | Clip::Text | Clip::BorderAreaText => {
            fragment_builder.border_rect
        },
    };

    let natural_sizes = NaturalSizes::from_width_and_height(size.width, size.height);
    let tile = tile_size(
        get_cyclic(&svg.mask_size.0, layer_index),
        positioning_area,
        &natural_sizes,
    );
    if tile.width <= 0.0 || tile.height <= 0.0 {
        return None;
    }
    let position = |position: &style::values::computed::LengthPercentage, free: f32| {
        position.to_used_value(Au::from_f32_px(free)).to_f32_px()
    };
    let offset = Vector2D::new(
        position(
            get_cyclic(&svg.mask_position_x.0, layer_index),
            positioning_area.width() - tile.width,
        ),
        position(
            get_cyclic(&svg.mask_position_y.0, layer_index),
            positioning_area.height() - tile.height,
        ),
    );
    let mask_rect = LayoutRect::from_origin_and_size(positioning_area.min + offset, tile);

    let scale = builder.device_pixel_ratio.get();
    let raster_image = match image {
        CachedImage::Raster(raster_image) => raster_image,
        CachedImage::Vector(vector_image) => {
            let device_size = Size2D::new(tile.width * scale, tile.height * scale)
                .ceil()
                .to_i32();
            std::sync::Arc::new(builder.image_resolver.rasterize_vector_image(
                vector_image.id,
                device_size,
                node?,
                vector_image.svg_id,
            )?)
        },
    };
    let mask_key = builder.image_resolver.alpha_mask_key(&raster_image)?;

    let mask_clip = builder.wr().define_clip_image_mask(
        spatial_id,
        wr::ImageMask {
            image: mask_key,
            rect: mask_rect,
        },
        &[],
        wr::FillRule::Nonzero,
    );
    let painting_clip = builder.wr().define_clip_rect(spatial_id, painting_area);
    Some(
        builder
            .wr()
            .define_clip_chain(parent_clip_chain_id, [mask_clip, painting_clip]),
    )
}
