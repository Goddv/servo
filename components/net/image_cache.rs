/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, OnceCell};
use std::cmp::min;
use std::collections::hash_map::Entry::{Occupied, Vacant};
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{BuildHasher, RandomState};
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Weak};
use std::{mem, thread_local};

use embedder_traits::resources::ResourceBytes;
use imsz::imsz_from_reader;
use log::{debug, error, warn};
use malloc_size_of::{MallocConditionalSizeOf, MallocSizeOf as MallocSizeOfTrait, MallocSizeOfOps};
use malloc_size_of_derive::MallocSizeOf;
use mime::Mime;
use net_traits::image_cache::{
    FontResolver, Image, ImageCache, ImageCacheFactory, ImageCacheResponseCallback,
    ImageCacheResponseMessage, ImageCacheResult, ImageLoadListener, ImageOrMetadataAvailable,
    ImageResponse, PendingImageId, PolygonMask, RasterizationCompleteResponse, RasterizationResult,
    TextMask, VectorImage, VectorImageNaturalSizes,
};
use net_traits::request::CorsSettings;
use net_traits::{FetchResponseMsg, Metadata, NetworkError};
use paint_api::{CrossProcessPaintApi, ImageUpdate, SerializableImageData};
use parking_lot::Mutex;
use pixels::{
    CorsStatus, DecodedRasterImage, ImageCodec, ImageFrame, ImageMetadata, PixelFormat,
    RasterImage, load_from_memory,
};
use profile_traits::mem::{Report, ReportKind};
use profile_traits::path;
use quick_cache::unsync::Cache;
use resvg::tiny_skia;
use resvg::usvg::{self, roxmltree};
use rustc_hash::{FxHashMap, FxHashSet};
use servo_base::cross_process_instant::CrossProcessInstant;
use servo_base::generic_channel::GenericSharedMemory;
use servo_base::id::{PipelineId, WebViewId};
use servo_base::threadpool::ThreadPool;
use servo_url::{ImmutableOrigin, ServoUrl};
use uuid::Uuid;
use webrender_api::units::DeviceIntSize;
use webrender_api::{
    ImageDescriptor, ImageDescriptorFlags, ImageFormat as WebRenderImageFormat,
    ImageKey as WebRenderImageKey,
};

use crate::image_cache::KeyCacheState::PipelineClosed;

const MAX_SVG_DEPTH: u32 = 500;

/// How many `clip-path: polygon()` masks to keep in WebRender. An animated polygon
/// makes a new mask every frame, so the least recently used ones are deleted.
const MAX_POLYGON_MASKS: usize = 128;

/// How many bytes of `background-clip: text` masks to keep in WebRender beyond those in use.
const MAX_TEXT_MASK_BYTES: usize = 32 * 1024 * 1024;

thread_local! {
    pub static SUPPRESS_ABORT_IN_PANIC_HOOK: Cell<bool> = const { Cell::new(false) };
}

/// Returns `true` if embedder's custom panic hook handler should *not* treat the panic
/// as a fatal error that requires termination of the engine.
///
/// This is needed to catch and silence panics in `resvg` crate. `servoshell
/// registers a custom panic hook that aborts the process in `hard_fail` mode
/// even when using `catch_unwind`.
pub fn should_panic_hook_suppress_termination() -> bool {
    SUPPRESS_ABORT_IN_PANIC_HOOK.get()
}

// We bake in rippy.png as a fallback, in case the embedder does not provide a broken
// image icon resource. This version is 229 bytes, so don't exchange it against
// something of higher resolution.
const FALLBACK_RIPPY: &[u8] = include_bytes!("resources/rippy.png");

/// The bytes that every gzip file, and so every SVGZ image, starts with.
const GZIP_MAGIC_NUMBER: [u8; 2] = [0x1f, 0x8b];

/// The current SVG stack relies on `resvg` to provide the natural dimensions of
/// the SVG, which it automatically infers from the width/height/viewBox properties
/// of the SVG. Since these can be arbitrarily large, this can cause us to allocate
/// a pixmap with very large dimensions leading to the process being killed due to
/// memory exhaustion. For example, the `/css/css-transforms/perspective-svg-001.html`
/// test uses very large values for viewBox. Hence, we just clamp the maximum
/// width/height of the pixmap allocated for rasterization.
const MAX_SVG_PIXMAP_DIMENSION: u32 = 5000;

//
// TODO(gw): Remaining work on image cache:
//     * Make use of the prefetch support in various parts of the code.
//     * Profile time in GetImageIfAvailable - might be worth caching these
//       results per paint / layout.
//
// MAYBE(Yoric):
//     * For faster lookups, it might be useful to store the LoadKey in the
//       DOM once we have performed a first load.

// ======================================================================
// Helper functions.
// ======================================================================

fn parse_svg_document_in_memory(
    bytes: &[u8],
    usvg_options: Arc<usvg::Options>,
    font_resolver: Arc<dyn FontResolver>,
) -> Result<(usvg::Tree, VectorImageNaturalSizes, Option<SvgViewBox>), &'static str> {
    let image_string_href_resolver =
        Box::new(move |_: &str, _: &usvg::Options, _: &usvg::Resolvers| {
            // Do not try to load `href` in <image> as local file path.
            None
        });
    let resolvers = usvg::Resolvers {
        image_href: usvg::ImageHrefResolver {
            resolve_data: usvg::ImageHrefResolver::default_data_resolver(),
            resolve_string: image_string_href_resolver,
        },
        font: font_resolver.as_ref(),
    };

    // This is `usvg::Tree::from_data()`, but it keeps the XML document around, because the
    // tree does not tell which dimensions the root element has.
    let parse = || {
        let decompressed_bytes;
        let bytes: &[u8] = if bytes.starts_with(&GZIP_MAGIC_NUMBER) {
            decompressed_bytes = usvg::decompress_svgz(bytes)?;
            &decompressed_bytes
        } else {
            bytes
        };
        let text = std::str::from_utf8(bytes).map_err(|_| usvg::Error::NotAnUtf8Str)?;
        let xml_options = roxmltree::ParsingOptions {
            allow_dtd: true,
            ..Default::default()
        };
        let document = roxmltree::Document::parse_with_options(text, xml_options)
            .map_err(usvg::Error::ParsingFailed)?;
        let tree = usvg::Tree::from_xmltree(&document, &usvg_options, &resolvers)?;
        let root = document.root_element();
        let view_box = SvgViewBox::from_root_element(root);
        let natural_sizes = svg_natural_sizes(root, view_box, tree.size());
        Ok((tree, natural_sizes, view_box))
    };

    parse()
        .inspect_err(|error: &usvg::Error| {
            warn!("Error when parsing SVG data: {error}");
        })
        .map_err(|_| "Not a valid SVG document")
}

/// The natural dimensions of an SVG document with the given root element, which `usvg` has
/// laid out at `size`.
///
/// `usvg` gives every document a size: it takes a `width` or `height` that is missing or a
/// percentage from the `viewBox`. For CSS the document does not have that dimension, only
/// an aspect ratio.
///
/// <https://svgwg.org/svg2-draft/coords.html#SizingSVGInCSS>
fn svg_natural_sizes(
    root: roxmltree::Node,
    view_box: Option<SvgViewBox>,
    size: usvg::Size,
) -> VectorImageNaturalSizes {
    let Some(view_box) = view_box else {
        // Without a `viewBox`, what `usvg` has laid out can only be stretched to another size,
        // so keep the one it has.
        return VectorImageNaturalSizes {
            width: Some(size.width()),
            height: Some(size.height()),
            ratio: size.width() / size.height(),
        };
    };

    let has_length = |name| {
        let value = root.attribute(name);
        value.is_some_and(is_non_percentage_svg_length)
    };
    let width = has_length("width").then_some(size.width());
    let height = has_length("height").then_some(size.height());
    VectorImageNaturalSizes {
        width,
        height,
        ratio: match (width, height) {
            (Some(width), Some(height)) => width / height,
            _ => view_box.width / view_box.height,
        },
    }
}

/// How the contents of an SVG document with a `viewBox` fit the area it is drawn in, which
/// `preserveAspectRatio` controls.
#[derive(Clone, Copy, MallocSizeOf)]
struct SvgViewBox {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    /// How much of the free space is on the left and at the top, from 0 to 1. This is `None`
    /// if the contents are stretched instead.
    alignment: Option<(f32, f32)>,
    /// Whether the contents cover the whole area rather than all being visible.
    slice: bool,
    /// Whether the root element itself sets `background-color`.
    has_background_color: bool,
}

impl SvgViewBox {
    /// This is `None` if the root element has no valid `viewBox`.
    fn from_root_element(root: roxmltree::Node) -> Option<Self> {
        let mut numbers = root
            .attribute("viewBox")?
            .split(|character: char| character == ',' || character.is_ascii_whitespace())
            .filter(|number| !number.is_empty())
            .map(|number| number.parse::<f32>().ok());
        let mut next_number = || numbers.next().flatten();
        let (x, y) = (next_number()?, next_number()?);
        let (width, height) = (next_number()?, next_number()?);
        if !(width > 0.0 && height > 0.0 && numbers.next().is_none()) {
            return None;
        }

        let (alignment, slice) = root
            .attribute("preserveAspectRatio")
            .and_then(parse_preserve_aspect_ratio)
            .unwrap_or((Some((0.5, 0.5)), false));
        let style = root.attribute("style").unwrap_or_default();
        let has_background_color = root.has_attribute("background-color") ||
            style.split(';').any(|declaration| {
                declaration
                    .split_once(':')
                    .is_some_and(|(name, _)| name.trim() == "background-color")
            });
        Some(Self {
            x,
            y,
            width,
            height,
            alignment,
            slice,
            has_background_color,
        })
    }

    /// The transform from the `viewBox`, without its origin, to an area of the given size.
    ///
    /// <https://svgwg.org/svg2-draft/coords.html#ComputingAViewportsTransform>
    fn transform_to(&self, width: f32, height: f32) -> tiny_skia::Transform {
        let (scale_x, scale_y) = (width / self.width, height / self.height);
        let Some((align_x, align_y)) = self.alignment else {
            return tiny_skia::Transform::from_scale(scale_x, scale_y);
        };
        let scale = if self.slice {
            scale_x.max(scale_y)
        } else {
            scale_x.min(scale_y)
        };
        tiny_skia::Transform::from_row(
            scale,
            0.0,
            0.0,
            scale,
            (width - self.width * scale) * align_x,
            (height - self.height * scale) * align_y,
        )
    }

    /// Whether an area of the given size has the aspect ratio of the `viewBox`, except that its
    /// width or height was rounded to whole pixels.
    fn has_ratio_of(&self, width: f32, height: f32) -> bool {
        let ratio = self.width / self.height;
        (width - ratio * height).abs() < ratio.max(1.0)
    }
}

/// The transform that draws an SVG document, which `usvg` has laid out at `size`, into an area
/// of the given size.
fn svg_transform(
    view_box: Option<SvgViewBox>,
    size: usvg::Size,
    width: f32,
    height: f32,
) -> tiny_skia::Transform {
    let stretched = tiny_skia::Transform::from_scale(width / size.width(), height / size.height());
    let Some(view_box) = view_box else {
        return stretched;
    };

    // Fill the area to its edges if only rounding keeps the contents from doing so.
    let from_view_box = if view_box.has_ratio_of(width, height) {
        tiny_skia::Transform::from_scale(width / view_box.width, height / view_box.height)
    } else {
        view_box.transform_to(width, height)
    };
    // `usvg` has already applied the `viewBox` for `size`, so revert that first.
    view_box
        .transform_to(size.width(), size.height())
        .invert()
        .map_or(stretched, |to_view_box| {
            from_view_box.pre_concat(to_view_box)
        })
}

/// Paint the `background-color` of the root element on all of `pixmap`, before the document
/// itself is rendered with `transform`. `usvg` makes the background a path at the start of the
/// document, but one that only covers the `viewBox`.
///
/// `usvg` adds no such path for a color that it does not support, like `none` or `light-dark()`.
/// The first path is a part of the contents then, so this leaves paths of another shape alone.
fn paint_svg_background(
    tree: &usvg::Tree,
    view_box: SvgViewBox,
    transform: tiny_skia::Transform,
    pixmap: &mut tiny_skia::Pixmap,
) {
    let Some(usvg::Node::Group(root)) = tree.root().children().first() else {
        return;
    };
    let Some(usvg::Node::Path(path)) = root.children().first() else {
        return;
    };
    let is_background =
        tiny_skia::Rect::from_xywh(view_box.x, view_box.y, view_box.width, view_box.height)
            .is_some_and(|area| *path.data() == tiny_skia::PathBuilder::from_rect(area));
    if !is_background {
        return;
    }
    let Some((fill, usvg::Paint::Color(color))) = path.fill().map(|fill| (fill, fill.paint()))
    else {
        return;
    };

    let color =
        tiny_skia::Color::from_rgba8(color.red, color.green, color.blue, fill.opacity().to_u8());
    pixmap.fill(color);
    if !color.is_opaque() {
        // The path is still going to be painted, and would show through twice.
        let paint = tiny_skia::Paint {
            blend_mode: tiny_skia::BlendMode::Clear,
            anti_alias: false,
            ..Default::default()
        };
        pixmap.fill_path(
            path.data(),
            &paint,
            tiny_skia::FillRule::Winding,
            transform.pre_concat(root.transform()),
            None,
        );
    }
}

/// Parse the value of `preserveAspectRatio` into the alignment and whether it is `slice`, as
/// described for [`SvgViewBox`]. This accepts what `usvg` does, which ignores `defer` and
/// anything after the second keyword, because [`svg_transform`] reverts what `usvg` applied.
fn parse_preserve_aspect_ratio(value: &str) -> Option<(Option<(f32, f32)>, bool)> {
    let mut keywords = value
        .split_ascii_whitespace()
        .skip_while(|keyword| *keyword == "defer");
    let alignment = match keywords.next()? {
        "none" => None,
        "xMinYMin" => Some((0.0, 0.0)),
        "xMidYMin" => Some((0.5, 0.0)),
        "xMaxYMin" => Some((1.0, 0.0)),
        "xMinYMid" => Some((0.0, 0.5)),
        "xMidYMid" => Some((0.5, 0.5)),
        "xMaxYMid" => Some((1.0, 0.5)),
        "xMinYMax" => Some((0.0, 1.0)),
        "xMidYMax" => Some((0.5, 1.0)),
        "xMaxYMax" => Some((1.0, 1.0)),
        _ => return None,
    };
    let slice = match keywords.next() {
        None | Some("meet") => false,
        Some("slice") => true,
        Some(_) => return None,
    };
    Some((alignment, slice))
}

/// Whether `value` is a length that `usvg` accepts, other than a percentage. `usvg` treats an
/// invalid value, such as `auto`, as a missing one.
fn is_non_percentage_svg_length(value: &str) -> bool {
    let value = value.trim_ascii();
    let number = value.trim_end_matches(|character: char| character.is_ascii_alphabetic());
    let unit = &value[number.len()..];
    matches!(
        unit,
        "" | "em" | "ex" | "px" | "in" | "cm" | "mm" | "pt" | "pc"
    ) && number.parse::<f32>().is_ok()
}

fn decode_bytes_sync(
    image_decoder: &dyn ImageCodec,
    key: LoadKey,
    bytes: &[u8],
    cors: CorsStatus,
    content_type: Option<Mime>,
    usvg_options: Arc<usvg::Options>,
    font_resolver: Arc<dyn FontResolver>,
) -> DecoderMsg {
    let is_svg_document = content_type.is_some_and(|content_type| {
        (
            content_type.type_(),
            content_type.subtype(),
            content_type.suffix(),
        ) == (mime::IMAGE, mime::SVG, Some(mime::XML))
    });

    let image = if is_svg_document {
        parse_svg_document_in_memory(bytes, usvg_options, font_resolver)
            .ok()
            .map(|(svg_tree, natural_sizes, view_box)| {
                RasterOrVectorImage::Vector(VectorImageData {
                    svg_tree: Arc::new(svg_tree),
                    natural_sizes,
                    view_box,
                    cors_status: cors,
                })
            })
    } else {
        load_from_memory(image_decoder, bytes, cors).map(RasterOrVectorImage::Raster)
    };

    DecoderMsg { key, image }
}

fn set_webrender_image_key(
    paint_api: &CrossProcessPaintApi,
    image: &mut RasterImage,
    image_key: WebRenderImageKey,
) {
    if image.id.is_some() {
        return;
    }

    let (descriptor, ipc_shared_memory, should_be_cached) =
        image.webrender_image_descriptor_and_data_for_frame(0);
    let data = SerializableImageData::Raw(ipc_shared_memory);

    paint_api.add_image(image_key, descriptor, data, should_be_cached);
    image.id = Some(image_key);
}

// ======================================================================
// Aux structs and enums.
// ======================================================================

/// <https://html.spec.whatwg.org/multipage/#list-of-available-images>
type ImageKey = (ServoUrl, ImmutableOrigin, Option<CorsSettings>);

// Represents all the currently pending loads/decodings. For
// performance reasons, loads are indexed by a dedicated load key.
#[derive(Default, MallocSizeOf)]
struct AllPendingLoads {
    // The loads, indexed by a load key. Used during most operations,
    // for performance reasons.
    loads: FxHashMap<LoadKey, PendingLoad>,

    // Get a load key from its url and requesting origin. Used ony when starting and
    // finishing a load or when adding a new listener.
    url_to_load_key: HashMap<ImageKey, LoadKey>,

    // A counter used to generate instances of LoadKey
    keygen: LoadKeyGenerator,
}

impl AllPendingLoads {
    fn new() -> AllPendingLoads {
        AllPendingLoads {
            loads: FxHashMap::default(),
            url_to_load_key: HashMap::default(),
            keygen: LoadKeyGenerator::new(),
        }
    }

    // get a PendingLoad from its LoadKey.
    fn get_by_key_mut(&mut self, key: &LoadKey) -> Option<&mut PendingLoad> {
        self.loads.get_mut(key)
    }

    fn remove(&mut self, key: &LoadKey) -> Option<PendingLoad> {
        self.loads.remove(key).inspect(|pending_load| {
            self.url_to_load_key
                .remove(&(
                    pending_load.url.clone(),
                    pending_load.load_origin.clone(),
                    pending_load.cors_setting,
                ))
                .unwrap();
        })
    }

    fn get_cached(
        &mut self,
        url: ServoUrl,
        origin: &ImmutableOrigin,
        cors_status: Option<CorsSettings>,
    ) -> CacheResult<'_> {
        match self
            .url_to_load_key
            .entry((url.clone(), origin.clone(), cors_status))
        {
            Occupied(url_entry) => {
                let load_key = url_entry.get();
                CacheResult::Hit(*load_key, self.loads.get_mut(load_key).unwrap())
            },
            Vacant(url_entry) => {
                let load_key = self.keygen.next();
                url_entry.insert(load_key);

                let pending_load = PendingLoad::new(url, origin.clone(), cors_status);
                match self.loads.entry(load_key) {
                    Occupied(_) => unreachable!(),
                    Vacant(load_entry) => {
                        let mut_load = load_entry.insert(pending_load);
                        CacheResult::Miss(Some((load_key, mut_load)))
                    },
                }
            },
        }
    }
}

/// Result of accessing a cache.
enum CacheResult<'a> {
    /// The value was in the cache.
    Hit(LoadKey, &'a mut PendingLoad),
    /// The value was not in the cache and needed to be regenerated.
    Miss(Option<(LoadKey, &'a mut PendingLoad)>),
}

/// Represents an image that has completed loading.
/// Images that fail to load (due to network or decode
/// failure) are still stored here, so that they aren't
/// fetched again.
#[derive(MallocSizeOf)]
struct CompletedLoad {
    image_response: ImageResponse,
    id: PendingImageId,
}

impl CompletedLoad {
    fn new(image_response: ImageResponse, id: PendingImageId) -> CompletedLoad {
        CompletedLoad { image_response, id }
    }
}

#[derive(Clone, MallocSizeOf)]
struct VectorImageData {
    #[conditional_malloc_size_of]
    svg_tree: Arc<usvg::Tree>,
    natural_sizes: VectorImageNaturalSizes,
    view_box: Option<SvgViewBox>,
    cors_status: CorsStatus,
}

impl std::fmt::Debug for VectorImageData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VectorImageData").finish()
    }
}

enum RasterOrVectorImage {
    Raster(RasterImage),
    Vector(VectorImageData),
}

/// Message that the decoder worker threads send to the image cache.
struct DecoderMsg {
    key: LoadKey,
    image: Option<RasterOrVectorImage>,
}

#[derive(MallocSizeOf)]
enum ImageBytes {
    InProgress(Vec<u8>),
    Complete(#[conditional_malloc_size_of] Arc<Vec<u8>>),
}

impl ImageBytes {
    fn extend_from_slice(&mut self, data: &[u8]) {
        match *self {
            ImageBytes::InProgress(ref mut bytes) => bytes.extend_from_slice(data),
            ImageBytes::Complete(_) => panic!("attempted modification of complete image bytes"),
        }
    }

    fn mark_complete(&mut self) -> Arc<Vec<u8>> {
        let mut bytes = {
            let own_bytes = match *self {
                ImageBytes::InProgress(ref mut bytes) => bytes,
                ImageBytes::Complete(_) => panic!("attempted modification of complete image bytes"),
            };
            mem::take(own_bytes)
        };
        bytes.shrink_to_fit();
        let bytes = Arc::new(bytes);
        *self = ImageBytes::Complete(bytes.clone());
        bytes
    }

    fn as_slice(&self) -> &[u8] {
        match *self {
            ImageBytes::InProgress(ref bytes) => bytes,
            ImageBytes::Complete(ref bytes) => bytes,
        }
    }

    fn set_capacity(&mut self, size: usize) {
        match self {
            ImageBytes::InProgress(items) => items.reserve(size.saturating_sub(items.len())),
            ImageBytes::Complete(_) => error!("Want to set capacity on already completed image."),
        }
    }
}

// A key used to communicate during loading.
type LoadKey = PendingImageId;

#[derive(Default, MallocSizeOf)]
struct LoadKeyGenerator {
    counter: u64,
}

impl LoadKeyGenerator {
    fn new() -> LoadKeyGenerator {
        LoadKeyGenerator { counter: 0 }
    }
    fn next(&mut self) -> PendingImageId {
        self.counter += 1;
        PendingImageId(self.counter)
    }
}

#[derive(Debug)]
enum LoadResult {
    LoadedRasterImage(RasterImage),
    LoadedVectorImage(VectorImageData),
    FailedToLoadOrDecode,
}

/// Represents an image that is either being loaded
/// by the resource thread, or decoded by a worker thread.
#[derive(MallocSizeOf)]
struct PendingLoad {
    /// The bytes loaded so far. Reset to an empty vector once loading
    /// is complete and the buffer has been transmitted to the decoder.
    bytes: ImageBytes,

    /// Image metadata, if available.
    metadata: Option<ImageMetadata>,

    /// Once loading is complete, the result of the operation.
    result: Option<Result<(), NetworkError>>,

    /// The time when the response finished loading.
    response_end: Option<CrossProcessInstant>,

    /// The listeners that are waiting for this response to complete.
    listeners: Vec<ImageLoadListener>,

    /// The url being loaded. Do not forget that this may be several Mb
    /// if we are loading a data: url.
    url: ServoUrl,

    /// The origin that requested this load.
    load_origin: ImmutableOrigin,

    /// The CORS attribute setting for the requesting
    cors_setting: Option<CorsSettings>,

    /// The CORS status of this image response.
    cors_status: CorsStatus,

    /// The URL of the final response that contains a body.
    final_url: Option<ServoUrl>,

    /// The MIME type from the `Content-type` header of the HTTP response, if any.
    content_type: Option<Mime>,
}

impl PendingLoad {
    fn new(
        url: ServoUrl,
        load_origin: ImmutableOrigin,
        cors_setting: Option<CorsSettings>,
    ) -> PendingLoad {
        PendingLoad {
            bytes: ImageBytes::InProgress(vec![]),
            metadata: None,
            result: None,
            response_end: None,
            listeners: vec![],
            url,
            load_origin,
            final_url: None,
            cors_setting,
            cors_status: CorsStatus::Unsafe,
            content_type: None,
        }
    }

    fn add_listener(&mut self, listener: ImageLoadListener) {
        self.listeners.push(listener);
    }
}

#[derive(Default, MallocSizeOf)]
struct RasterizationTask {
    #[ignore_malloc_size_of = "Fn is difficult to measure"]
    listeners: Vec<(PipelineId, ImageCacheResponseCallback)>,
    result: Option<RasterImage>,
}

/// Used for storing images that do not have a `WebRenderImageKey` yet.
#[derive(Debug, MallocSizeOf)]
enum PendingKey {
    RasterImage((LoadKey, RasterImage)),
    Svg((LoadKey, RasterImage, DeviceIntSize)),
}

/// The state of the `WebRenderImageKey`` cache
#[derive(Debug, Default, MallocSizeOf)]
enum KeyCacheState {
    /// We already requested a batch of keys.
    PendingBatch,
    /// We have some keys in the cache.
    Ready(Vec<WebRenderImageKey>),
    /// Currently filling images from the KeyCache. No new keys will be requested.
    Processing,
    /// We will not process any images anymore because the pipeline is shut down.
    #[default]
    PipelineClosed,
}

impl KeyCacheState {
    fn size(&self) -> usize {
        match self {
            KeyCacheState::PendingBatch
            | KeyCacheState::Processing
            | KeyCacheState::PipelineClosed => 0,
            KeyCacheState::Ready(items) => items.len(),
        }
    }
}

/// As getting new keys takes a round trip over the constellation, we keep a small cache of them.
/// Additionally, this cache will store image resources that do not have a key yet because those
/// are needed to complete the load.
#[derive(Default, MallocSizeOf)]
struct KeyCache {
    /// A cache of `WebRenderImageKey`.
    cache: KeyCacheState,
    /// These images are loaded but have no key assigned to yet.
    images_pending_keys: VecDeque<PendingKey>,
    /// A set of `LoadKey` and image size pairs which have been evicted
    /// but are either being rasterized or are in images_pending_key
    evicted_images: HashSet<(LoadKey, DeviceIntSize)>,
}

impl KeyCache {
    fn new() -> Self {
        KeyCache {
            cache: KeyCacheState::Ready(Vec::new()),
            images_pending_keys: VecDeque::new(),
            evicted_images: HashSet::new(),
        }
    }
}

#[derive(Debug, Default, MallocSizeOf)]
/// A structure that stores if a current SVG element with a PendingImageId and a DeviceIntSize is already being rasterized.
struct SvgRasterizationTaskStore(FxHashSet<(PendingImageId, DeviceIntSize)>);

impl SvgRasterizationTaskStore {
    /// Returns true if it is already being rasterized, otherwise false and sets it.
    fn is_or_set_being_rasterized(
        &mut self,
        pending_image_id: PendingImageId,
        size: DeviceIntSize,
    ) -> bool {
        !self.0.insert((pending_image_id, size))
    }

    /// Removes the task
    fn remove_being_rasterized(&mut self, pending_image_id: PendingImageId, size: DeviceIntSize) {
        self.0.remove(&(pending_image_id, size));
    }
}

/// ## Image cache implementation.
#[derive(MallocSizeOf)]
struct ImageCacheStore {
    /// Images that are loading over network, or decoding.
    pending_loads: AllPendingLoads,

    /// Images that have finished loading (successful or not)
    completed_loads: HashMap<ImageKey, CompletedLoad>,

    /// Vector (e.g. SVG) images that have been sucessfully loaded and parsed
    /// but are yet to be rasterized. Since the same SVG data can be used for
    /// rasterizing at different sizes, we use this hasmap to share the data.
    vector_images: FxHashMap<PendingImageId, VectorImageData>,

    /// Vector images for which rasterization at a particular size has started
    /// or completed. If completed, the `result` member of `RasterizationTask`
    /// contains the rasterized image.
    rasterized_vector_images: FxHashMap<(PendingImageId, DeviceIntSize), RasterizationTask>,

    /// Maps a pending image id to a set of sizes for which that image was requested
    svg_rasterization_task_store: SvgRasterizationTaskStore,

    /// The [`RasterImage`] used for the broken image icon, initialized lazily, only when necessary.
    #[conditional_malloc_size_of]
    broken_image_icon_image: OnceCell<Option<Arc<RasterImage>>>,

    /// Cross-process `Paint` API instance.
    paint_api: CrossProcessPaintApi,

    /// The [`WebView`] of the `Webview` associated with this [`ImageCache`].
    webview_id: WebViewId,

    /// The [`PipelineId`] of the `Pipeline` associated with this [`ImageCache`].
    pipeline_id: PipelineId,

    /// Main struct to handle the cache of `WebRenderImageKey` and
    /// images that do not have a key yet.
    key_cache: KeyCache,

    /// Alpha-only copies of images, used as CSS masks, by the key of the image they
    /// were made from.
    alpha_masks: FxHashMap<WebRenderImageKey, WebRenderImageKey>,

    /// Rasterized `clip-path: polygon()` masks, by their polygon.
    polygon_masks: FxHashMap<PolygonMask, WebRenderImageKey>,

    /// The polygons in `polygon_masks`, least recently used first.
    polygon_mask_order: VecDeque<PolygonMask>,

    /// Rasterized `background-clip: text` masks, by their text, with the display list that
    /// last used each.
    text_masks: FxHashMap<TextMask, (WebRenderImageKey, u64)>,

    /// The number of display lists built with this cache.
    display_list_count: u64,
}

impl ImageCacheStore {
    /// Delete the alpha mask made from the image with the given key, if there is one.
    fn forget_alpha_mask(&mut self, image_key: WebRenderImageKey) {
        if let Some(mask_key) = self.alpha_masks.remove(&image_key) {
            self.paint_api.update_images(
                self.webview_id.into(),
                vec![ImageUpdate::DeleteImage(mask_key)].into(),
            );
        }
    }

    /// Look up the mask of a polygon, marking it as the most recently used.
    fn polygon_mask(&mut self, mask: &PolygonMask) -> Option<WebRenderImageKey> {
        let key = *self.polygon_masks.get(mask)?;
        if let Some(index) = self.polygon_mask_order.iter().position(|used| used == mask) &&
            let Some(used) = self.polygon_mask_order.remove(index)
        {
            self.polygon_mask_order.push_back(used);
        }
        Some(key)
    }

    /// Keep a new polygon mask, deleting the least recently used ones over the limit.
    fn remember_polygon_mask(&mut self, mask: PolygonMask, key: WebRenderImageKey) {
        self.polygon_masks.insert(mask.clone(), key);
        self.polygon_mask_order.push_back(mask);
        let mut deletions = Vec::new();
        while self.polygon_mask_order.len() > MAX_POLYGON_MASKS {
            let Some(oldest) = self.polygon_mask_order.pop_front() else {
                break;
            };
            if let Some(old_key) = self.polygon_masks.remove(&oldest) {
                deletions.push(ImageUpdate::DeleteImage(old_key));
            }
        }
        if !deletions.is_empty() {
            self.paint_api
                .update_images(self.webview_id.into(), deletions.into());
        }
    }

    /// Look up the mask of a text, marking it as used by the current display list.
    fn text_mask(&mut self, mask: &TextMask) -> Option<WebRenderImageKey> {
        let (key, last_used) = self.text_masks.get_mut(mask)?;
        *last_used = self.display_list_count;
        Some(*key)
    }

    /// Delete the least recently used text masks over the limit. The previous display list is
    /// on screen until the current one replaces it, so this keeps the masks of both.
    fn finish_text_masks(&mut self) {
        // Every mask costs something besides its pixels.
        let bytes_of = |mask: &TextMask| mask.width as usize * mask.height as usize + 1024;
        let current = self.display_list_count;
        self.display_list_count += 1;
        let mut bytes: usize = self.text_masks.keys().map(bytes_of).sum();
        if bytes <= MAX_TEXT_MASK_BYTES {
            return;
        }
        let mut unused: Vec<_> = self
            .text_masks
            .iter()
            .filter(|(_, (_, last_used))| last_used + 1 < current)
            .map(|(mask, (_, last_used))| (*last_used, mask.clone()))
            .collect();
        unused.sort_unstable_by_key(|(last_used, _)| *last_used);
        let mut deletions = Vec::new();
        for (_, mask) in unused {
            if bytes <= MAX_TEXT_MASK_BYTES {
                break;
            }
            if let Some((key, _)) = self.text_masks.remove(&mask) {
                bytes -= bytes_of(&mask);
                deletions.push(ImageUpdate::DeleteImage(key));
            }
        }
        if !deletions.is_empty() {
            self.paint_api
                .update_images(self.webview_id.into(), deletions.into());
        }
    }

    #[cfg(feature = "test-util")]
    fn number_of_rasterize_tasks(&self) -> usize {
        self.svg_rasterization_task_store.0.len()
    }

    /// Finishes loading the image by setting the WebRenderImageKey and calling `compete_load` or `complete_load_svg`.
    fn set_key_and_finish_load(&mut self, pending_image: PendingKey, image_key: WebRenderImageKey) {
        match pending_image {
            PendingKey::RasterImage((pending_id, mut raster_image)) => {
                // We can have concurrent sync and async loads for the same image, so if it's
                // not pending anymore we early return since the async result will be ignored in that case.
                if self.pending_loads.get_by_key_mut(&pending_id).is_none() {
                    return;
                }
                set_webrender_image_key(&self.paint_api, &mut raster_image, image_key);
                self.complete_load(pending_id, LoadResult::LoadedRasterImage(raster_image));
            },
            PendingKey::Svg((pending_id, mut raster_image, requested_size)) => {
                // We can have concurrent sync and async loads for the same image, so if it's
                // not pending anymore we early return since the async result will be ignored in that case.
                if !self
                    .rasterized_vector_images
                    .contains_key(&(pending_id, requested_size))
                {
                    return;
                }
                set_webrender_image_key(&self.paint_api, &mut raster_image, image_key);
                self.svg_rasterization_task_store
                    .remove_being_rasterized(pending_id, requested_size);
                self.complete_load_svg(raster_image, pending_id, requested_size);
            },
        }
    }

    /// If a key is available the image will be immediately loaded, otherwise it will load then the next batch of
    /// keys is received. Only call this if the image does not have a `LoadKey` yet.
    fn load_image_with_keycache(&mut self, pending_image: PendingKey) {
        if let PendingKey::Svg((pending_id, ref _raster_image, requested_size)) = pending_image
            && self
                .key_cache
                .evicted_images
                .remove(&(pending_id, requested_size))
        {
            self.svg_rasterization_task_store
                .remove_being_rasterized(pending_id, requested_size);
            return;
        }
        match self.key_cache.cache {
            KeyCacheState::PendingBatch | KeyCacheState::Processing => {
                self.key_cache.images_pending_keys.push_back(pending_image);
            },
            KeyCacheState::Ready(ref mut cache) => match cache.pop() {
                Some(image_key) => {
                    self.set_key_and_finish_load(pending_image, image_key);
                },
                None => {
                    self.key_cache.images_pending_keys.push_back(pending_image);
                    self.fetch_more_image_keys();
                },
            },
            KeyCacheState::PipelineClosed => {},
        }
    }

    fn evict_image_from_keycache(
        &mut self,
        image_id: &PendingImageId,
        requested_size: &DeviceIntSize,
    ) {
        self.key_cache
            .evicted_images
            .insert((*image_id, *requested_size));
    }

    fn fetch_more_image_keys(&mut self) {
        self.key_cache.cache = KeyCacheState::PendingBatch;
        self.paint_api
            .generate_image_key_async(self.webview_id, self.pipeline_id);
    }

    /// Insert received keys into the cache and complete the loading of images.
    fn insert_keys_and_load_images(&mut self, image_keys: Vec<WebRenderImageKey>) {
        match &mut self.key_cache.cache {
            KeyCacheState::Processing => {
                // We can set this now to ready as we have the exclusive write access.
                self.key_cache.cache = KeyCacheState::Ready(image_keys);
                let len = min(
                    self.key_cache.cache.size(),
                    self.key_cache.images_pending_keys.len(),
                );
                let images = self
                    .key_cache
                    .images_pending_keys
                    .drain(0..len)
                    .collect::<Vec<PendingKey>>();
                for key in images {
                    self.load_image_with_keycache(key);
                }
                // It is important to fetch new image keys as we might have missed previous returns.
                if !self.key_cache.images_pending_keys.is_empty() {
                    self.paint_api
                        .generate_image_key_async(self.webview_id, self.pipeline_id);
                    self.key_cache.cache = KeyCacheState::PendingBatch
                }
            },
            KeyCacheState::PendingBatch | KeyCacheState::Ready(_) => {
                unreachable!("A batch was received while we didn't request one")
            },
            PipelineClosed => {},
        }
    }

    /// Complete the loading the of the rasterized svg image. This needs the `RasterImage` to
    /// already have a `WebRenderImageKey`.
    fn complete_load_svg(
        &mut self,
        rasterized_image: RasterImage,
        pending_image_id: PendingImageId,
        requested_size: DeviceIntSize,
    ) {
        let listeners = {
            self.rasterized_vector_images
                .get_mut(&(pending_image_id, requested_size))
                .map(|task| {
                    task.result = Some(rasterized_image);
                    std::mem::take(&mut task.listeners)
                })
                .unwrap_or_default()
        };

        for (pipeline_id, callback) in listeners {
            callback(ImageCacheResponseMessage::VectorImageRasterizationComplete(
                RasterizationCompleteResponse {
                    pipeline_id,
                    image_id: pending_image_id,
                    requested_size,
                },
            ));
        }
    }

    /// The rest of complete load. This requires that images have a valid `WebRenderImageKey`.
    fn complete_load(&mut self, key: LoadKey, load_result: LoadResult) {
        debug!("Completed decoding for {:?}", load_result);
        let pending_load = match self.pending_loads.remove(&key) {
            Some(load) => load,
            None => return,
        };
        let url = pending_load.final_url;
        let image_response = match load_result {
            LoadResult::LoadedRasterImage(mut raster_image) => {
                assert!(raster_image.id.is_some());
                raster_image.load_time = pending_load.response_end;
                ImageResponse::Loaded(Image::Raster(Arc::new(raster_image)), url.unwrap())
            },
            LoadResult::LoadedVectorImage(vector_image) => {
                self.vector_images.insert(key, vector_image.clone());
                let natural_dimensions = vector_image.svg_tree.size().to_int_size();
                let metadata = ImageMetadata {
                    width: natural_dimensions.width(),
                    height: natural_dimensions.height(),
                };

                let vector_image = VectorImage {
                    id: key,
                    svg_id: None,
                    metadata,
                    natural_sizes: vector_image.natural_sizes,
                    cors_status: vector_image.cors_status,
                    load_time: pending_load.response_end,
                };
                ImageResponse::Loaded(Image::Vector(vector_image), url.unwrap())
            },
            LoadResult::FailedToLoadOrDecode => ImageResponse::FailedToLoadOrDecode,
        };

        let completed_load = CompletedLoad::new(image_response.clone(), key);
        self.completed_loads.insert(
            (
                pending_load.url,
                pending_load.load_origin,
                pending_load.cors_setting,
            ),
            completed_load,
        );

        for listener in pending_load.listeners {
            listener.respond(image_response.clone());
        }
    }

    fn remove_loaded_image(
        &mut self,
        url: &ServoUrl,
        origin: &ImmutableOrigin,
        cors_setting: &Option<CorsSettings>,
    ) {
        if let Some(loaded_image) =
            self.completed_loads
                .remove(&(url.clone(), origin.clone(), *cors_setting))
            && let ImageResponse::Loaded(Image::Raster(image), _) = loaded_image.image_response
            && let Some(id) = image.id
        {
            self.forget_alpha_mask(id);
            self.paint_api.update_images(
                self.webview_id.into(),
                vec![ImageUpdate::DeleteImage(id)].into(),
            );
        }
    }

    /// Remove a vector image and everything rasterized from it.
    fn remove_vector_image(&mut self, image_id: &PendingImageId) {
        self.vector_images.remove(image_id);
        let sizes = self
            .rasterized_vector_images
            .keys()
            .filter(|(id, _size)| id == image_id)
            .map(|(_id, size)| *size)
            .collect::<Vec<_>>();
        for size in sizes {
            self.remove_rasterized_vector_image(image_id, &size);
        }
    }

    fn remove_rasterized_vector_image(
        &mut self,
        image_id: &PendingImageId,
        device_size: &DeviceIntSize,
    ) {
        if let Some(entry) = self
            .rasterized_vector_images
            .remove(&(*image_id, *device_size))
        {
            if let Some(result) = entry.result {
                if let Some(image_id) = result.id {
                    self.forget_alpha_mask(image_id);
                    self.paint_api.update_images(
                        self.webview_id.into(),
                        vec![ImageUpdate::DeleteImage(image_id)].into(),
                    );
                }
            } else {
                // If there is no corresponding rasterized_vector_image result,
                // then the vector image is either being rasterized or is in
                // self.store.key_cache.pending_image_keys. Either way, we need to notify the
                // KeyCache that it was evicted.
                self.evict_image_from_keycache(image_id, device_size);
            }
        } else {
            // If there is no corresponding rasterized_vector_image result,
            // then the vector image is either being rasterized or is in
            // self.store.key_cache.pending_image_keys. Either way, we need to notify the
            // KeyCache that it was evicted.
            self.evict_image_from_keycache(image_id, device_size);
        }
    }

    /// Return a completed image if it exists, or None if there is no complete load
    /// or the complete load is not fully decoded or is unavailable.
    fn get_completed_image_if_available(
        &self,
        url: ServoUrl,
        origin: ImmutableOrigin,
        cors_setting: Option<CorsSettings>,
    ) -> Option<Result<(Image, ServoUrl), ()>> {
        self.completed_loads
            .get(&(url, origin, cors_setting))
            .map(|completed_load| match &completed_load.image_response {
                ImageResponse::Loaded(image, url) => Ok((image.clone(), url.clone())),
                ImageResponse::FailedToLoadOrDecode | ImageResponse::MetadataLoaded(_) => Err(()),
            })
    }

    /// Handle a message from one of the decoder worker threads or from a sync
    /// decoding operation.
    fn handle_decoder(&mut self, msg: DecoderMsg) {
        let image = match msg.image {
            None => LoadResult::FailedToLoadOrDecode,
            Some(RasterOrVectorImage::Raster(raster_image)) => {
                self.load_image_with_keycache(PendingKey::RasterImage((msg.key, raster_image)));
                return;
            },
            Some(RasterOrVectorImage::Vector(vector_image_data)) => {
                LoadResult::LoadedVectorImage(vector_image_data)
            },
        };
        self.complete_load(msg.key, image);
    }
}

/// Deduplicate large, readable raster buffers between documents without sharing a
/// fetch, decoder, WebRender key, animation state or access decision. A weak entry
/// cannot keep the pixels alive after the last document and renderer let go.
struct RasterPixelPool {
    urls: RandomState,
    buffers: Mutex<Cache<(ImmutableOrigin, u64), Weak<Vec<u8>>>>,
}

impl RasterPixelPool {
    fn new() -> Self {
        Self {
            urls: RandomState::new(),
            buffers: Mutex::new(Cache::new(1024)),
        }
    }

    fn share(&self, (url, origin, cors): ImageKey, image: &mut RasterImage) {
        if image.cors_status != CorsStatus::Safe || image.bytes.len() < 64 * 1024 {
            return;
        }
        // Do not retain URLs (in particular, multi-megabyte data URLs). The
        // fingerprint only selects a candidate within the requesting origin.
        let key = (origin, self.urls.hash_one((url, cors)));
        let candidate = {
            let mut buffers = self.buffers.lock();
            let Some(candidate) = buffers.get(&key).and_then(Weak::upgrade) else {
                buffers.insert(key, Arc::downgrade(&image.bytes));
                return;
            };
            candidate
        };
        // A URL may serve different content. Compare every byte on the decoder
        // thread, outside both the document cache and the shared index locks.
        if candidate == image.bytes {
            image.bytes = candidate;
        } else {
            self.buffers.lock().insert(key, Arc::downgrade(&image.bytes));
        }
    }
}

pub struct ImageCacheFactoryImpl {
    raster_pixels: Arc<RasterPixelPool>,
    /// The data to use for the broken image icon used when images cannot load.
    broken_image_icon_data: Arc<ResourceBytes>,
    /// Thread pool for image decoding
    thread_pool: Arc<ThreadPool>,
    /// The image codec to use for image caches created with this factory.
    image_decoder: Arc<dyn ImageCodec>,
}

impl ImageCacheFactoryImpl {
    pub fn new(image_decoder: Arc<dyn ImageCodec>, broken_image_icon_data: ResourceBytes) -> Self {
        debug!("Creating new ImageCacheFactoryImpl");

        Self {
            raster_pixels: Arc::new(RasterPixelPool::new()),
            broken_image_icon_data: Arc::new(broken_image_icon_data),
            thread_pool: ThreadPool::global(),
            image_decoder,
        }
    }

    pub fn codec(&self) -> Arc<dyn ImageCodec> {
        self.image_decoder.clone()
    }
}

impl ImageCacheFactory for ImageCacheFactoryImpl {
    fn create(
        &self,
        webview_id: WebViewId,
        pipeline_id: PipelineId,
        paint_api: &CrossProcessPaintApi,
        font_resolver: Arc<dyn FontResolver>,
    ) -> Arc<dyn ImageCache> {
        let opt = usvg::Options {
            max_depth: MAX_SVG_DEPTH,
            ..usvg::Options::default()
        };

        Arc::new(ImageCacheImpl {
            store: Arc::new(Mutex::new(ImageCacheStore {
                pending_loads: AllPendingLoads::new(),
                completed_loads: HashMap::new(),
                vector_images: FxHashMap::default(),
                rasterized_vector_images: FxHashMap::default(),
                broken_image_icon_image: OnceCell::new(),
                paint_api: paint_api.clone(),
                pipeline_id,
                webview_id,
                key_cache: KeyCache::new(),
                alpha_masks: Default::default(),
                polygon_masks: Default::default(),
                polygon_mask_order: Default::default(),
                text_masks: Default::default(),
                display_list_count: 0,
                svg_rasterization_task_store: SvgRasterizationTaskStore::default(),
            })),
            svg_generations: Arc::new(Mutex::new(FxHashMap::default())),
            broken_image_icon_data: self.broken_image_icon_data.clone(),
            thread_pool: self.thread_pool.clone(),
            usvg_options: Arc::new(opt),
            usvg_font_resolver: font_resolver,
            raster_pixels: self.raster_pixels.clone(),
            image_codec: self.image_decoder.clone(),
        })
    }
}

pub struct ImageCacheImpl {
    raster_pixels: Arc<RasterPixelPool>,
    /// Per-[`ImageCache`] data.
    store: Arc<Mutex<ImageCacheStore>>,
    /// Maps an SVGElement uuid to the images in the store that were made from it, one for
    /// each time it changed, oldest first. The last one that was rasterized is painted
    /// until the newest is, and the one before that may still be on screen.
    svg_generations: Arc<Mutex<FxHashMap<Uuid, Vec<PendingImageId>>>>,
    /// The data to use for the broken image icon used when images cannot load.
    broken_image_icon_data: Arc<ResourceBytes>,
    /// Thread pool for image decoding. This is shared with other [`ImageCache`]s in the
    /// same process.
    thread_pool: Arc<ThreadPool>,
    /// The options for usvg. Contains a fontdb::Database and fontresolver.
    usvg_options: Arc<usvg::Options>,
    /// A font resolve used for resolving fonts when rasterizing SVGs.
    ///
    /// This is only used inside `usvg::Options` but is here so we can measure it.
    usvg_font_resolver: Arc<dyn FontResolver>,
    /// The [`ImageCodec`] instance we will use to decode and encode images.
    image_codec: Arc<dyn ImageCodec>,
}

impl ImageCache for ImageCacheImpl {
    fn memory_reports(&self, prefix: &str, ops: &mut MallocSizeOfOps) -> Vec<Report> {
        let store_size = self.store.lock().size_of(ops);
        let fontdb_size = self.usvg_options.conditional_size_of(ops);
        let broken_image_size = self.broken_image_icon_data.conditional_size_of(ops);
        let svg_id_map = self.svg_generations.conditional_size_of(ops);
        let svg_font_resolver = self.usvg_font_resolver.size_of(ops);
        vec![
            Report {
                path: path![prefix, "image-cache", "cache"],
                kind: ReportKind::ExplicitSystemHeapSize,
                size: store_size,
            },
            Report {
                path: path![prefix, "image-cache", "svg_id_map"],
                kind: ReportKind::ExplicitSystemHeapSize,
                size: svg_id_map,
            },
            Report {
                path: path![prefix, "image-cache", "broken_image_icon"],
                kind: ReportKind::ExplicitSystemHeapSize,
                size: broken_image_size,
            },
            Report {
                path: path![prefix, "image-cache", "svg_font_resolver"],
                kind: ReportKind::ExplicitSystemHeapSize,
                size: svg_font_resolver,
            },
            Report {
                path: path![prefix, "image-cache", "usvg_options"],
                kind: ReportKind::ExplicitSystemHeapSize,
                size: fontdb_size,
            },
        ]
    }

    #[cfg(feature = "test-util")]
    fn number_of_rasterize_tasks(&self) -> usize {
        self.store.lock().number_of_rasterize_tasks()
    }

    fn get_image_key(&self) -> Option<WebRenderImageKey> {
        let mut store = self.store.lock();
        if let KeyCacheState::Ready(ref mut cache) = store.key_cache.cache {
            if let Some(image_key) = cache.pop() {
                return Some(image_key);
            }

            store.fetch_more_image_keys();
        }

        store
            .paint_api
            .generate_image_key_blocking(store.webview_id)
    }

    fn get_image(
        &self,
        url: ServoUrl,
        origin: ImmutableOrigin,
        cors_setting: Option<CorsSettings>,
    ) -> Option<Image> {
        let store = self.store.lock();
        let result = store.get_completed_image_if_available(url, origin, cors_setting);
        match result {
            Some(Ok((img, _))) => Some(img),
            _ => None,
        }
    }

    fn get_cached_image_status(
        &self,
        url: ServoUrl,
        origin: &ImmutableOrigin,
        cors_setting: Option<CorsSettings>,
    ) -> ImageCacheResult {
        let mut store = self.store.lock();
        if let Some(result) =
            store.get_completed_image_if_available(url.clone(), origin.clone(), cors_setting)
        {
            match result {
                Ok((image, image_url)) => {
                    debug!("{} is available", url);
                    return ImageCacheResult::Available(ImageOrMetadataAvailable::ImageAvailable {
                        image,
                        url: image_url,
                    });
                },
                Err(()) => {
                    debug!("{} is not available", url);
                    return ImageCacheResult::FailedToLoadOrDecode;
                },
            }
        }

        let result = store
            .pending_loads
            .get_cached(url.clone(), origin, cors_setting);
        match result {
            CacheResult::Hit(key, pl) => match (&pl.result, &pl.metadata) {
                (&Some(Ok(_)), _) => ImageCacheResult::Pending(key),
                (&None, Some(meta)) => {
                    debug!("Metadata available for {} ({:?})", url, key);
                    ImageCacheResult::Available(ImageOrMetadataAvailable::MetadataAvailable(
                        *meta, key,
                    ))
                },
                (&Some(Err(_)), _) | (&None, &None) => {
                    debug!("{} ({:?}) is still pending", url, key);
                    ImageCacheResult::Pending(key)
                },
            },
            CacheResult::Miss(Some((key, _pl))) => {
                debug!("Should be requesting {} ({:?})", url, key);
                ImageCacheResult::ReadyForRequest(key)
            },
            CacheResult::Miss(None) => {
                debug!("Couldn't find an entry for {}", url);
                ImageCacheResult::FailedToLoadOrDecode
            },
        }
    }

    fn add_rasterization_complete_listener(
        &self,
        pipeline_id: PipelineId,
        image_id: PendingImageId,
        requested_size: DeviceIntSize,
        callback: ImageCacheResponseCallback,
    ) {
        {
            let mut store = self.store.lock();
            let key = (image_id, requested_size);
            if !store.vector_images.contains_key(&image_id) {
                warn!("Unknown image requested for rasterization for key {key:?}");
                return;
            };

            let Some(task) = store.rasterized_vector_images.get_mut(&key) else {
                warn!("Image rasterization task not found in the cache for key {key:?}");
                return;
            };

            // If `result` is `None`, the task is still pending.
            if task.result.is_none() {
                task.listeners.push((pipeline_id, callback));
                return;
            }
        }

        callback(ImageCacheResponseMessage::VectorImageRasterizationComplete(
            RasterizationCompleteResponse {
                pipeline_id,
                image_id,
                requested_size,
            },
        ));
    }

    fn rasterize_vector_image(
        &self,
        image_id: PendingImageId,
        requested_size: DeviceIntSize,
        svg_id: Option<Uuid>,
    ) -> RasterizationResult {
        let mut store = self.store.lock();
        let Some(vector_image) = store.vector_images.get(&image_id).cloned() else {
            warn!("Unknown image id {image_id:?} requested for rasterization");
            return RasterizationResult::InvalidSvgParameters;
        };

        if let Some(svg_id) = svg_id {
            let mut svg_generations = self.svg_generations.lock();
            let generations = svg_generations.entry(svg_id).or_default();
            if generations.last() != Some(&image_id) {
                generations.retain(|id| *id != image_id);
                generations.push(image_id);
            }
        }

        // This early return relies on the fact that the result of image rasterization cannot
        // ever be `None`. If that were the case we would need to check whether the entry
        // in the `HashMap` was `Occupied` or not.
        let entry = store
            .rasterized_vector_images
            .entry((image_id, requested_size))
            .or_default();
        if let Some(result) = entry.result.as_ref() {
            let result = result.clone();
            // This image is about to replace the one from before the SVG changed. The
            // display list on screen can still use that one, so delete it only when the
            // SVG changes again.
            if let Some(svg_id) = svg_id
                && let Some(generations) = self.svg_generations.lock().get_mut(&svg_id)
            {
                let retired = generations.len().saturating_sub(2);
                for retired_image_id in generations.drain(..retired) {
                    store.remove_vector_image(&retired_image_id);
                }
            }
            return RasterizationResult::Image(result);
        }

        let natural_size = vector_image.svg_tree.size();
        let natural_tinyskia_size = {
            let natural_size = natural_size.to_int_size();
            let width = natural_size.width().min(MAX_SVG_PIXMAP_DIMENSION);
            let height = natural_size.height().min(MAX_SVG_PIXMAP_DIMENSION);
            tiny_skia::IntSize::from_wh(width, height)
        };
        let tinyskia_requested_size = {
            let width = requested_size
                .width
                .try_into()
                .unwrap_or(0)
                .min(MAX_SVG_PIXMAP_DIMENSION);
            let height = requested_size
                .height
                .try_into()
                .unwrap_or(0)
                .min(MAX_SVG_PIXMAP_DIMENSION);
            tiny_skia::IntSize::from_wh(width, height).or(natural_tinyskia_size)
        };
        let Some(tinyskia_requested_size) = tinyskia_requested_size else {
            debug!(
                "Asked for requested size {:?} which has zero size, and natural size {:?} has zero dimension. Not returning image",
                requested_size, natural_size
            );
            return RasterizationResult::InvalidSvgParameters;
        };

        if natural_tinyskia_size.is_none() {
            debug!("SVG natural size has zero dimension. Not returning image");
            return RasterizationResult::InvalidSvgParameters;
        }

        if store
            .svg_rasterization_task_store
            .is_or_set_being_rasterized(image_id, requested_size)
        {
            return RasterizationResult::PendingRasterization;
        }

        let store = self.store.clone();
        self.thread_pool.spawn(move || {
            // The pixmap can be smaller than the area that the SVG is drawn into, which decides
            // how its contents fit.
            let pixmap_width = tinyskia_requested_size.width() as f32;
            let pixmap_height = tinyskia_requested_size.height() as f32;
            let (width, height) = if requested_size.is_empty() {
                (pixmap_width, pixmap_height)
            } else {
                (requested_size.width as f32, requested_size.height as f32)
            };
            let transform = svg_transform(vector_image.view_box, natural_size, width, height)
                .post_scale(pixmap_width / width, pixmap_height / height);
            let mut pixmap = tiny_skia::Pixmap::new(
                tinyskia_requested_size.width(),
                tinyskia_requested_size.height(),
            )
            .unwrap();

            // Some SVG documents, primarily ones created by fuzzers, can cause resvg to fail
            // assertions and panic. We catch any panics in `resvg::render` here so that we don't
            // crash the whole engine for such cases. In case of a panic, the completion listeners
            // added for this request will never get called.
            //
            // We also need to set `SUPPRESS_ABORT_IN_PANIC_HOOK` for the duration of the call
            // because servoshell registers a custom hook that intercepts the panic and crashes
            // the process when run in hard_fail mode.
            //
            // `AssertUnwindSafe` should be safe here since we will remove the `vector_image`
            // from `store.vector_images` and won't use it again. This assumes `resvg::render`
            // doesn't use internal global state that could become invalid after the panic.
            SUPPRESS_ABORT_IN_PANIC_HOOK.set(true);
            let resvg_result = std::panic::catch_unwind(AssertUnwindSafe(|| {
                if let Some(view_box) = vector_image
                    .view_box
                    .filter(|view_box| view_box.has_background_color)
                {
                    paint_svg_background(&vector_image.svg_tree, view_box, transform, &mut pixmap);
                }
                resvg::render(&vector_image.svg_tree, transform, &mut pixmap.as_mut());

                let bytes = pixmap.take();
                let frame = ImageFrame {
                    delay: None,
                    byte_range: 0..bytes.len(),
                    width: tinyskia_requested_size.width(),
                    height: tinyskia_requested_size.height(),
                };

                RasterImage {
                    metadata: ImageMetadata {
                        width: tinyskia_requested_size.width(),
                        height: tinyskia_requested_size.height(),
                    },
                    format: PixelFormat::RGBA8,
                    frames: vec![frame],
                    bytes: Arc::new(bytes),
                    id: None,
                    cors_status: vector_image.cors_status,
                    load_time: None,
                    is_opaque: false,
                    loop_count: None,
                }
            }));
            SUPPRESS_ABORT_IN_PANIC_HOOK.set(false);

            match resvg_result {
                Ok(rasterized_image) => {
                    let mut store = store.lock();
                    store.load_image_with_keycache(PendingKey::Svg((
                        image_id,
                        rasterized_image,
                        requested_size,
                    )));
                },
                Err(_) => {
                    warn!("resvg panicked while rasterizing SVG image {image_id:?} at {requested_size:?}");
                    let mut store = store.lock();
                    // Clean up data for this rasterization request.
                    store
                        .svg_rasterization_task_store
                        .remove_being_rasterized(image_id, requested_size);
                    store
                        .rasterized_vector_images
                        .remove(&(image_id, requested_size));

                    // Remove the `image_id` from `vector_images` so the check at the top of this
                    // method will fail for subsequent calls and won't trigger rasterization
                    // again. Note, however, this means subsequent rasterization requests for
                    // a different `requested_size` will also fail, but the panics in resvg so far
                    // seem indepenent of the size, so this should be good enough.
                    store.vector_images.remove(&image_id);
                },
            }
        });
        RasterizationResult::PendingRasterization
    }

    /// Add a new listener for the given pending image id. If the image is already present,
    /// the responder will still receive the expected response.
    fn add_listener(&self, listener: ImageLoadListener) {
        let mut store = self.store.lock();
        self.add_listener_with_store(&mut store, listener);
    }

    fn evict_completed_image(
        &self,
        url: &ServoUrl,
        origin: &ImmutableOrigin,
        cors_setting: &Option<CorsSettings>,
    ) {
        let mut store = self.store.lock();
        store.remove_loaded_image(url, origin, cors_setting);
    }

    fn awaits_first_rasterization(&self, image_id: PendingImageId) -> bool {
        let store = self.store.lock();
        store.vector_images.contains_key(&image_id)
            && !store
                .rasterized_vector_images
                .iter()
                .any(|((id, _size), task)| *id == image_id && task.result.is_some())
    }

    fn last_rasterized_svg(&self, svg_id: &Uuid) -> Option<(RasterImage, ImageMetadata)> {
        let store = self.store.lock();
        let svg_generations = self.svg_generations.lock();
        svg_generations.get(svg_id)?.iter().rev().find_map(|image_id| {
            let natural_size = store
                .vector_images
                .get(image_id)?
                .svg_tree
                .size()
                .to_int_size();
            let image = store
                .rasterized_vector_images
                .iter()
                .filter(|((id, _size), _task)| id == image_id)
                .filter_map(|(_key, task)| task.result.as_ref())
                .max_by_key(|image| image.metadata.width)?;
            Some((
                image.clone(),
                ImageMetadata {
                    width: natural_size.width(),
                    height: natural_size.height(),
                },
            ))
        })
    }

    fn evict_rasterized_image(&self, svg_id: &Uuid) {
        let mut store = self.store.lock();
        let generations = self.svg_generations.lock().remove(svg_id);
        for image_id in generations.into_iter().flatten() {
            store.pending_loads.remove(&image_id);
            store.remove_vector_image(&image_id);
        }
    }

    /// Inform the image cache about a response for a pending request.
    fn notify_pending_response(&self, id: PendingImageId, action: FetchResponseMsg) {
        match (action, id) {
            (FetchResponseMsg::ProcessRequestBody(..), _)
            | (FetchResponseMsg::ProcessCspViolations(..), _) => (),
            (FetchResponseMsg::ProcessResponse(_, response), _) => {
                debug!("Received {:?} for {:?}", response.as_ref().map(|_| ()), id);
                let mut store = self.store.lock();
                if let Some(pending_load) = store.pending_loads.get_by_key_mut(&id) {
                    let (cors_status, metadata): (_, Option<Metadata>) = match response {
                        Ok(fetch_metadata) => {
                            (fetch_metadata.cors_status(), Some(fetch_metadata.into()))
                        },
                        Err(_) => (CorsStatus::Unsafe, None),
                    };
                    let (final_url, content_type) = metadata.map_or((None, None), |metadata| {
                        (
                            Some(metadata.final_url),
                            metadata
                                .content_type
                                .map(|content_type| content_type.into_inner().into()),
                        )
                    });
                    pending_load.final_url = final_url;
                    pending_load.content_type = content_type;
                    pending_load.cors_status = cors_status;
                } else {
                    debug!("Pending load for id {:?} already evicted from cache", id);
                }
            },
            (FetchResponseMsg::ProcessResponseChunk(_, data), _) => {
                debug!("Got some data for {:?}", id);
                let mut store = self.store.lock();
                if let Some(pending_load) = store.pending_loads.get_by_key_mut(&id) {
                    pending_load.bytes.extend_from_slice(&data);

                    // jmr0 TODO: possibly move to another task?
                    if pending_load.metadata.is_none() {
                        let mut reader = std::io::Cursor::new(pending_load.bytes.as_slice());
                        if let Ok(info) = imsz_from_reader(&mut reader) {
                            let img_metadata = ImageMetadata {
                                width: info.width as u32,
                                height: info.height as u32,
                            };
                            for listener in &pending_load.listeners {
                                listener.respond(ImageResponse::MetadataLoaded(img_metadata));
                            }
                            pending_load.metadata = Some(img_metadata);
                        }
                    }
                } else {
                    debug!("Pending load for id {:?} already evicted from cache", id);
                }
            },
            (FetchResponseMsg::ProcessResponseEOF(_, result, timing), key) => {
                debug!("Received EOF for {:?}", key);
                match result {
                    Ok(_) => {
                        let (bytes, cors_status, content_type, image_key) = {
                            let mut store = self.store.lock();
                            if let Some(pending_load) = store.pending_loads.get_by_key_mut(&id) {
                                pending_load.result = Some(Ok(()));
                                pending_load.response_end = Some(
                                    timing.response_end.unwrap_or_else(CrossProcessInstant::now),
                                );
                                debug!("Async decoding {} ({:?})", pending_load.url, key);
                                (
                                    pending_load.bytes.mark_complete(),
                                    pending_load.cors_status,
                                    pending_load.content_type.clone(),
                                    (
                                        pending_load.url.clone(),
                                        pending_load.load_origin.clone(),
                                        pending_load.cors_setting,
                                    ),
                                )
                            } else {
                                debug!("Pending load for id {:?} already evicted from cache", id);
                                return;
                            }
                        };

                        let local_store = self.store.clone();
                        let usvg_options = self.usvg_options.clone();
                        let image_decoder = self.image_codec.clone();
                        let font_resolver = self.usvg_font_resolver.clone();
                        let raster_pixels = self.raster_pixels.clone();
                        self.thread_pool.spawn(move || {
                            let mut msg = decode_bytes_sync(
                                image_decoder.as_ref(),
                                key,
                                &bytes,
                                cors_status,
                                content_type,
                                usvg_options,
                                font_resolver,
                            );
                            if let Some(RasterOrVectorImage::Raster(image)) = &mut msg.image {
                                raster_pixels.share(image_key, image);
                            }
                            local_store.lock().handle_decoder(msg);
                        });
                    },
                    Err(error) => {
                        debug!("Processing error for {key:?}: {error:?}");
                        let mut store = self.store.lock();
                        store.complete_load(id, LoadResult::FailedToLoadOrDecode)
                    },
                }
            },
            (FetchResponseMsg::ProcessContentLength(_response_id, size), _key) => {
                let mut store = self.store.lock();
                if let Some(pending_load) = store.pending_loads.get_by_key_mut(&id) {
                    pending_load.bytes.set_capacity(size);
                }
            },
        }
    }

    /// This method does not block
    fn dispatch_fill_key_cache_with_batch_of_keys(&self, image_keys: Vec<WebRenderImageKey>) {
        // This is safe to do because of the following reason.
        // The only way this can be in a unwelcome state is the following chain of events
        // dispatch_fill_key -> get_image_key -> fetch_image_keys -> insert_keys_and_load_images.
        // However, we ignore all calls for this when the state is set to processing. Returning
        // the state to anything else enforces that we have the exclusive write access to the KeyCache.
        self.store.lock().key_cache.cache = KeyCacheState::Processing;

        let store = self.store.clone();
        self.thread_pool.spawn(move || {
            store.lock().insert_keys_and_load_images(image_keys);
        });
    }

    fn clear(&self) {
        self.store.lock().clear();
        *self.svg_generations.lock() = Default::default();
    }

    fn alpha_mask_key(&self, image: &RasterImage) -> Option<WebRenderImageKey> {
        let image_key = image.id?;
        let mut store = self.store.lock();
        if let Some(mask_key) = store.alpha_masks.get(&image_key) {
            return Some(*mask_key);
        }
        let mask_key = store
            .paint_api
            .generate_image_key_blocking(store.webview_id)?;
        let frame = image.first_frame();
        let descriptor = ImageDescriptor::new(
            frame.width as i32,
            frame.height as i32,
            WebRenderImageFormat::R8,
            ImageDescriptorFlags::empty(),
        );
        let data =
            SerializableImageData::Raw(GenericSharedMemory::from_vec(image.first_frame_alpha()));
        store.paint_api.add_image(mask_key, descriptor, data, false);
        store.alpha_masks.insert(image_key, mask_key);
        Some(mask_key)
    }

    fn polygon_mask_key(&self, mask: &PolygonMask) -> Option<WebRenderImageKey> {
        if let Some(key) = self.store.lock().polygon_mask(mask) {
            return Some(key);
        }
        let alpha = rasterize_polygon_mask(mask)?;
        let mut store = self.store.lock();
        if let Some(key) = store.polygon_mask(mask) {
            return Some(key);
        }
        let key = store
            .paint_api
            .generate_image_key_blocking(store.webview_id)?;
        let descriptor = ImageDescriptor::new(
            mask.width as i32,
            mask.height as i32,
            WebRenderImageFormat::R8,
            ImageDescriptorFlags::empty(),
        );
        let data = SerializableImageData::Raw(GenericSharedMemory::from_vec(alpha));
        store.paint_api.add_image(key, descriptor, data, false);
        store.remember_polygon_mask(mask.clone(), key);
        Some(key)
    }

    fn text_mask_key(
        &self,
        mask: &TextMask,
        rasterize: &dyn Fn() -> Vec<u8>,
    ) -> Option<WebRenderImageKey> {
        if let Some(key) = self.store.lock().text_mask(mask) {
            return Some(key);
        }
        let alpha = rasterize();
        let mut store = self.store.lock();
        let key = store
            .paint_api
            .generate_image_key_blocking(store.webview_id)?;
        let descriptor = ImageDescriptor::new(
            mask.width as i32,
            mask.height as i32,
            WebRenderImageFormat::R8,
            ImageDescriptorFlags::empty(),
        );
        let data = SerializableImageData::Raw(GenericSharedMemory::from_vec(alpha));
        store.paint_api.add_image(key, descriptor, data, false);
        let last_used = store.display_list_count;
        store.text_masks.insert(mask.clone(), (key, last_used));
        Some(key)
    }

    fn finish_masks(&self) {
        self.store.lock().finish_text_masks();
    }

    fn get_broken_image_icon(&self) -> Option<Arc<RasterImage>> {
        let store = self.store.lock();
        store
            .broken_image_icon_image
            .get_or_init(|| {
                let mut image = load_from_memory(
                    self.image_codec.as_ref(),
                    self.broken_image_icon_data.as_ref().as_ref(),
                    CorsStatus::Unsafe,
                )
                .or_else(|| {
                    load_from_memory(
                        self.image_codec.as_ref(),
                        FALLBACK_RIPPY,
                        CorsStatus::Unsafe,
                    )
                })?;
                let image_key = store
                    .paint_api
                    .generate_image_key_blocking(store.webview_id)
                    .expect("Could not generate image key for broken image icon");
                set_webrender_image_key(&store.paint_api, &mut image, image_key);
                Some(Arc::new(image))
            })
            .clone()
    }

    fn decode_image(&self, buffer: &[u8]) -> Option<DecodedRasterImage> {
        if buffer.is_empty() {
            return None;
        }
        self.image_codec.decode_image(buffer)
    }

    fn codec(&self) -> Arc<dyn ImageCodec> {
        self.image_codec.clone()
    }
}

impl ImageCacheStore {
    /// Clear the image cache.
    // Webrender currently does not care about keys that are loaded but do not have an image attached to it.
    fn clear(&mut self) {
        let deletions: smallvec::SmallVec<_> = self
            .completed_loads
            .values()
            .filter_map(|load| match &load.image_response {
                ImageResponse::Loaded(Image::Raster(image), _) => {
                    image.id.map(ImageUpdate::DeleteImage)
                },
                _ => None,
            })
            .chain(
                self.rasterized_vector_images
                    .values()
                    .filter_map(|task| task.result.as_ref()?.id.map(ImageUpdate::DeleteImage)),
            )
            .chain(
                self.alpha_masks
                    .values()
                    .chain(self.polygon_masks.values())
                    .chain(self.text_masks.values().map(|(mask_key, _)| mask_key))
                    .map(|mask_key| ImageUpdate::DeleteImage(*mask_key)),
            )
            .chain(
                self.broken_image_icon_image
                    .get()
                    .and_then(|icon| icon.as_ref())
                    .and_then(|icon| icon.id)
                    .map(ImageUpdate::DeleteImage),
            )
            .collect();
        if !deletions.is_empty() {
            self.paint_api
                .update_images(self.webview_id.into(), deletions);
        }
        // Clear these fields, since `clear()` will be called multiple times,
        // explicitly on pipeline close, and again on Drop (as a safeguard,
        // since we could forget to explicitly clear).
        self.completed_loads = Default::default();
        self.vector_images = Default::default();
        self.rasterized_vector_images = Default::default();
        self.svg_rasterization_task_store = Default::default();
        self.pending_loads = Default::default();
        self.key_cache = Default::default();
        self.alpha_masks = Default::default();
        self.polygon_masks = Default::default();
        self.polygon_mask_order = Default::default();
        self.text_masks = Default::default();

        let _ = self.broken_image_icon_image.take();
    }
}

/// Rasterize the polygon of `mask` into one alpha byte per pixel, opaque inside it.
fn rasterize_polygon_mask(mask: &PolygonMask) -> Option<Vec<u8>> {
    let mut pixmap = tiny_skia::Pixmap::new(mask.width, mask.height)?;
    let mut points = mask.points.iter().map(|&(x, y)| {
        (
            x as f32 / PolygonMask::SUBPIXELS,
            y as f32 / PolygonMask::SUBPIXELS,
        )
    });
    let (x, y) = points.next()?;
    let mut path = tiny_skia::PathBuilder::new();
    path.move_to(x, y);
    for (x, y) in points {
        path.line_to(x, y);
    }
    path.close();
    // A polygon that encloses no area yields no path, and its mask stays transparent.
    if let Some(path) = path.finish() {
        let mut paint = tiny_skia::Paint::default();
        paint.set_color_rgba8(0, 0, 0, 255);
        let fill_rule = if mask.even_odd {
            tiny_skia::FillRule::EvenOdd
        } else {
            tiny_skia::FillRule::Winding
        };
        pixmap.fill_path(
            &path,
            &paint,
            fill_rule,
            tiny_skia::Transform::identity(),
            None,
        );
    }
    Some(
        pixmap
            .data()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|pixel| pixel[3])
            .collect(),
    )
}

impl Drop for ImageCacheStore {
    fn drop(&mut self) {
        self.clear();
    }
}

impl ImageCacheImpl {
    /// Require self.store.lock() before calling.
    fn add_listener_with_store(&self, store: &mut ImageCacheStore, listener: ImageLoadListener) {
        let id = listener.id;
        if let Some(load) = store.pending_loads.get_by_key_mut(&id) {
            if let Some(ref metadata) = load.metadata {
                listener.respond(ImageResponse::MetadataLoaded(*metadata));
            }
            load.add_listener(listener);
            return;
        }
        if let Some(load) = store.completed_loads.values().find(|l| l.id == id) {
            listener.respond(load.image_response.clone());
            return;
        }
        warn!("Couldn't find cached entry for listener {:?}", id);
    }
}
