/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, unbounded};
use embedder_traits::resources::ResourceBytes;
use malloc_size_of_derive::MallocSizeOf;
use net::image_cache::ImageCacheFactoryImpl;
use net_traits::image_cache::{
    FontResolver, ImageCache, ImageCacheFactory, ImageCacheResponseMessage, ImageCacheResult,
    ImageLoadListener, ImageOrMetadataAvailable, ImageResponse, PendingImageId,
    PendingImageResponse, RasterizationResult, TextMask, VectorImageNaturalSizes,
};
use net_traits::request::RequestId;
use net_traits::{
    FetchMetadata, FetchResponseMsg, FilteredMetadata, Metadata, NetworkError, ResourceFetchTiming,
    ResourceTimingType,
};
use paint_api::{CrossProcessPaintApi, ImageUpdate, PaintMessage};
use pixels::DefaultImageCodec;
// For dummy Font Resolver
use resvg::usvg::Font;
use servo_base::id::{PipelineId, TEST_PIPELINE_ID, TEST_WEBVIEW_ID};
use servo_url::ServoUrl;
use uuid::Uuid;
use webrender_api::ImageKey;

use crate::mock_origin;

#[derive(MallocSizeOf)]
struct DummyFontResolver(
    #[ignore_malloc_size_of = "Only for tests"] Arc<resvg::usvg::FontdbResolver>,
);

impl DummyFontResolver {
    fn new() -> Self {
        DummyFontResolver(Arc::new(resvg::usvg::FontdbResolver::system()))
    }
}

impl FontResolver for DummyFontResolver {}
impl resvg::usvg::FontResolver for DummyFontResolver {
    fn select_font(&self, font: &Font) -> Option<resvg::usvg::FontKey> {
        self.0.select_font(font)
    }

    fn select_fallback(
        &self,
        c: char,
        font: &Font,
        used: &[resvg::usvg::FontKey],
    ) -> Option<resvg::usvg::FontKey> {
        self.0.select_fallback(c, font, used)
    }

    fn load(&self, key: resvg::usvg::FontKey) -> Option<resvg::usvg::FontData> {
        self.0.load(key)
    }
}

fn test_image_cache_factory() -> ImageCacheFactoryImpl {
    ImageCacheFactoryImpl::new(
        Arc::new(DefaultImageCodec::default()),
        ResourceBytes::from_vec(vec![]),
    )
}

fn create_test_image_cache() -> (Arc<dyn ImageCache>, Receiver<PipelineId>) {
    create_cache_from(&test_image_cache_factory())
}

fn create_cache_from(factory: &ImageCacheFactoryImpl) -> (Arc<dyn ImageCache>, Receiver<PipelineId>) {
    let (sender, receiver) = unbounded();
    let paint_api = CrossProcessPaintApi::dummy_with_callback(Some(Box::new(move |msg| {
        if let PaintMessage::GenerateImageKeysForPipeline(_, pipeline_id) = msg {
            let _ = sender.send(pipeline_id);
        }
    })));
    let dummy_resolver = Arc::new(DummyFontResolver::new());
    let cache = factory.create(
        TEST_WEBVIEW_ID,
        TEST_PIPELINE_ID,
        &paint_api,
        dummy_resolver.clone(),
    );
    (cache, receiver)
}

fn handle_pending_key_requests(cache: &Arc<dyn ImageCache>, receiver: &Receiver<PipelineId>) {
    while let Ok(_pipeline_id) = receiver.try_recv() {
        let keys: Vec<_> = (0..10)
            .map(|i| ImageKey::new(webrender_api::IdNamespace(42), i as u32))
            .collect();
        cache.dispatch_fill_key_cache_with_batch_of_keys(keys);
    }
}

fn create_test_listener(id: PendingImageId, sender: Sender<ImageResponse>) -> ImageLoadListener {
    let callback = Box::new(move |msg: ImageCacheResponseMessage| {
        if let ImageCacheResponseMessage::NotifyPendingImageLoadStatus(PendingImageResponse {
            response,
            ..
        }) = msg
        {
            let _ = sender.send(response);
        }
    });
    ImageLoadListener::new(callback, TEST_PIPELINE_ID, id)
}

fn jpeg_image_bytes() -> Vec<u8> {
    include_bytes!("test.jpeg").to_vec()
}

fn svg_image_bytes() -> Vec<u8> {
    br#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100">
    <circle cx="50" cy="50" r="40" fill="red"/>
</svg>"#
        .to_vec()
}

fn create_test_metadata(mime_type: Option<mime::Mime>) -> FetchMetadata {
    let url = ServoUrl::parse("http://example.com").unwrap();
    let mut metadata = Metadata::default(url);
    metadata.set_content_type(mime_type.as_ref());
    FetchMetadata::Filtered {
        filtered: FilteredMetadata::Opaque,
        unsafe_: metadata,
    }
}

fn create_request_id() -> RequestId {
    RequestId(Uuid::nil())
}

fn create_timing() -> ResourceFetchTiming {
    ResourceFetchTiming::new(ResourceTimingType::Resource)
}

#[test]
fn test_get_cached_image_status_before_request() {
    let (cache, _key_receiver) = create_test_image_cache();
    let url = ServoUrl::parse("http://example.com/image.png").unwrap();
    let origin = mock_origin();

    let result = cache.get_cached_image_status(url, &origin, None);

    match result {
        ImageCacheResult::ReadyForRequest(id) => {
            assert!(id.0 > 0);
        },
        _ => panic!("Expected ReadyForRequest"),
    }
}

#[test]
fn test_get_cached_image_status_no_response_data() {
    let (cache, _key_receiver) = create_test_image_cache();
    let url = ServoUrl::parse("http://example.com/image.png").unwrap();
    let origin = mock_origin();

    let id = match cache.get_cached_image_status(url.clone(), &origin, None) {
        ImageCacheResult::ReadyForRequest(id) => id,
        _ => panic!("Expected ReadyForRequest"),
    };

    let result = cache.get_cached_image_status(url, &origin, None);

    match result {
        ImageCacheResult::Pending(pending_id) => {
            assert_eq!(id, pending_id);
        },
        _ => panic!("Expected Pending after initial request"),
    }
}

#[test]
fn test_notify_pending_response_with_headers() {
    let (cache, _key_receiver) = create_test_image_cache();
    let url = ServoUrl::parse("http://example.com/image.png").unwrap();
    let origin = mock_origin();

    let id = match cache.get_cached_image_status(url.clone(), &origin, None) {
        ImageCacheResult::ReadyForRequest(id) => id,
        _ => panic!("Expected ReadyForRequest"),
    };

    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponse(create_request_id(), Ok(create_test_metadata(None))),
    );

    let result = cache.get_cached_image_status(url, &origin, None);

    match result {
        ImageCacheResult::Pending(pending_id) => {
            assert_eq!(id, pending_id);
        },
        _ => panic!("Expected Pending after headers received"),
    }
}

#[test]
fn test_notify_pending_response_with_partial_chunk() {
    let (cache, _key_receiver) = create_test_image_cache();
    let url = ServoUrl::parse("http://example.com/image.png").unwrap();
    let origin = mock_origin();

    let id = match cache.get_cached_image_status(url.clone(), &origin, None) {
        ImageCacheResult::ReadyForRequest(id) => id,
        _ => panic!("Expected ReadyForRequest"),
    };

    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponse(create_request_id(), Ok(create_test_metadata(None))),
    );

    let small_chunk = vec![0u8; 10];
    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponseChunk(create_request_id(), small_chunk.into()),
    );

    let result = cache.get_cached_image_status(url, &origin, None);

    match result {
        ImageCacheResult::Pending(pending_id) => {
            assert_eq!(id, pending_id);
        },
        _ => panic!("Expected Pending with insufficient data"),
    }
}

#[test]
fn test_notify_pending_response_with_metadata_chunk() {
    let (cache, _key_receiver) = create_test_image_cache();
    let url = ServoUrl::parse("http://example.com/test.jpeg").unwrap();
    let origin = mock_origin();

    let id = match cache.get_cached_image_status(url.clone(), &origin, None) {
        ImageCacheResult::ReadyForRequest(id) => id,
        _ => panic!("Expected ReadyForRequest"),
    };

    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponse(create_request_id(), Ok(create_test_metadata(None))),
    );

    let jpeg_bytes = jpeg_image_bytes();
    let metadata_chunk = jpeg_bytes[..200.min(jpeg_bytes.len())].to_vec();
    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponseChunk(create_request_id(), metadata_chunk.into()),
    );

    let result = cache.get_cached_image_status(url, &origin, None);

    match result {
        ImageCacheResult::Available(ImageOrMetadataAvailable::MetadataAvailable(metadata, _)) => {
            assert!(metadata.width > 0);
            assert!(metadata.height > 0);
        },
        ImageCacheResult::Pending(_) => {},
        _ => panic!("Expected MetadataAvailable or Pending"),
    }
}

#[test]
fn test_notify_pending_response_complete() {
    let (cache, key_receiver) = create_test_image_cache();
    let url = ServoUrl::parse("http://example.com/test.jpeg").unwrap();
    let origin = mock_origin();

    let id = match cache.get_cached_image_status(url.clone(), &origin, None) {
        ImageCacheResult::ReadyForRequest(id) => id,
        _ => panic!("Expected ReadyForRequest"),
    };

    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponse(create_request_id(), Ok(create_test_metadata(None))),
    );

    let jpeg_bytes = jpeg_image_bytes();
    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponseChunk(create_request_id(), jpeg_bytes.into()),
    );

    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponseEOF(create_request_id(), Ok(()), create_timing()),
    );

    loop {
        handle_pending_key_requests(&cache, &key_receiver);
        std::thread::sleep(std::time::Duration::from_millis(10));
        let result = cache.get_cached_image_status(url.clone(), &origin, None);
        if matches!(
            result,
            ImageCacheResult::Available(ImageOrMetadataAvailable::ImageAvailable { .. })
        ) {
            break;
        }
    }

    let image = cache.get_image(url, origin, None);
    assert!(image.is_some());
    assert!(image.unwrap().as_raster_image().is_some());
}

#[test]
fn test_notify_pending_response_network_error() {
    let (cache, _key_receiver) = create_test_image_cache();
    let url = ServoUrl::parse("http://example.com/image.png").unwrap();
    let origin = mock_origin();

    let id = match cache.get_cached_image_status(url.clone(), &origin, None) {
        ImageCacheResult::ReadyForRequest(id) => id,
        _ => panic!("Expected ReadyForRequest"),
    };

    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponse(create_request_id(), Err(NetworkError::InvalidMethod)),
    );

    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponseEOF(
            create_request_id(),
            Err(NetworkError::InvalidMethod),
            create_timing(),
        ),
    );

    let result = cache.get_cached_image_status(url, &origin, None);
    assert!(matches!(result, ImageCacheResult::FailedToLoadOrDecode));
}

#[test]
fn test_image_listener_on_complete_response() {
    let (cache, key_receiver) = create_test_image_cache();
    let url = ServoUrl::parse("http://example.com/test.jpeg").unwrap();
    let origin = mock_origin();

    let id = match cache.get_cached_image_status(url.clone(), &origin, None) {
        ImageCacheResult::ReadyForRequest(id) => id,
        _ => panic!("Expected ReadyForRequest"),
    };

    let (sender, receiver) = unbounded();
    let listener = create_test_listener(id, sender);

    cache.add_listener(listener);

    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponse(create_request_id(), Ok(create_test_metadata(None))),
    );

    let jpeg_bytes = jpeg_image_bytes();
    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponseChunk(create_request_id(), jpeg_bytes.into()),
    );

    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponseEOF(create_request_id(), Ok(()), create_timing()),
    );

    loop {
        handle_pending_key_requests(&cache, &key_receiver);
        match receiver.recv_timeout(Duration::from_millis(10)) {
            Ok(response) => match response {
                ImageResponse::Loaded(..) | ImageResponse::MetadataLoaded(..) => break,
                _ => {},
            },
            Err(_) => {},
        }
    }
}

#[test]
fn test_image_listener_on_network_error() {
    let (cache, _key_receiver) = create_test_image_cache();
    let url = ServoUrl::parse("http://example.com/image.png").unwrap();
    let origin = mock_origin();

    let id = match cache.get_cached_image_status(url.clone(), &origin, None) {
        ImageCacheResult::ReadyForRequest(id) => id,
        _ => panic!("Expected ReadyForRequest"),
    };

    let (sender, receiver) = unbounded();
    let listener = create_test_listener(id, sender);

    cache.add_listener(listener);

    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponse(create_request_id(), Err(NetworkError::InvalidMethod)),
    );

    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponseEOF(
            create_request_id(),
            Err(NetworkError::InvalidMethod),
            create_timing(),
        ),
    );

    match receiver.recv_timeout(std::time::Duration::from_millis(100)) {
        Ok(ImageResponse::FailedToLoadOrDecode) => {},
        Ok(_) => panic!("Expected FailedToLoadOrDecode response"),
        Err(_) => panic!("Expected to receive error response"),
    }
}

#[test]
fn test_image_listener_on_metadata_available() {
    let (cache, _key_receiver) = create_test_image_cache();
    let url = ServoUrl::parse("http://example.com/test.jpeg").unwrap();
    let origin = mock_origin();

    let id = match cache.get_cached_image_status(url.clone(), &origin, None) {
        ImageCacheResult::ReadyForRequest(id) => id,
        _ => panic!("Expected ReadyForRequest"),
    };

    let (sender, receiver) = unbounded();
    let listener = create_test_listener(id, sender);

    cache.add_listener(listener);

    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponse(create_request_id(), Ok(create_test_metadata(None))),
    );

    let jpeg_bytes = jpeg_image_bytes();
    let metadata_chunk = jpeg_bytes[..200.min(jpeg_bytes.len())].to_vec();
    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponseChunk(create_request_id(), metadata_chunk.into()),
    );

    match receiver.recv_timeout(std::time::Duration::from_millis(100)) {
        Ok(ImageResponse::MetadataLoaded(metadata)) => {
            assert!(metadata.width > 0);
            assert!(metadata.height > 0);
        },
        Ok(_) => {},
        Err(_) => {},
    }
}

#[test]
fn test_get_image_returns_none_when_not_loaded() {
    let (cache, _key_receiver) = create_test_image_cache();
    let url = ServoUrl::parse("http://example.com/image.png").unwrap();
    let origin = mock_origin();

    let image = cache.get_image(url, origin, None);
    assert!(image.is_none());
}

#[test]
fn test_multiple_listeners_same_image() {
    let (cache, key_receiver) = create_test_image_cache();
    let url = ServoUrl::parse("http://example.com/test.jpeg").unwrap();
    let origin = mock_origin();

    let id = match cache.get_cached_image_status(url.clone(), &origin, None) {
        ImageCacheResult::ReadyForRequest(id) => id,
        _ => panic!("Expected ReadyForRequest"),
    };

    let (sender1, receiver1) = unbounded();
    let listener1 = create_test_listener(id, sender1);

    let (sender2, receiver2) = unbounded();
    let listener2 = create_test_listener(id, sender2);

    cache.add_listener(listener1);
    cache.add_listener(listener2);

    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponse(create_request_id(), Ok(create_test_metadata(None))),
    );

    let jpeg_bytes = jpeg_image_bytes();
    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponseChunk(create_request_id(), jpeg_bytes.into()),
    );

    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponseEOF(create_request_id(), Ok(()), create_timing()),
    );

    loop {
        handle_pending_key_requests(&cache, &key_receiver);
        match receiver1.recv_timeout(Duration::from_millis(10)) {
            Ok(ImageResponse::Loaded(..) | ImageResponse::MetadataLoaded(..)) => break,
            Ok(_) => {},
            Err(_) => {},
        }
    }

    loop {
        handle_pending_key_requests(&cache, &key_receiver);
        match receiver2.recv_timeout(Duration::from_millis(10)) {
            Ok(ImageResponse::Loaded(..) | ImageResponse::MetadataLoaded(..)) => break,
            Ok(_) => {},
            Err(_) => {},
        }
    }
}

#[test]
fn raster_buffers_are_shared_only_while_live_and_identical() {
    fn load(
        factory: &ImageCacheFactoryImpl,
        origin: servo_url::ImmutableOrigin,
        opaque: bool,
        picture: &resvg::tiny_skia::Pixmap,
        key: u32,
    ) -> Arc<pixels::RasterImage> {
        let (cache, keys) = create_cache_from(factory);
        let url = ServoUrl::parse("https://example.com/image.png").unwrap();
        let ImageCacheResult::ReadyForRequest(id) =
            cache.get_cached_image_status(url.clone(), &origin, None)
        else {
            panic!("Each document must fetch its own image");
        };
        let (sender, receiver) = unbounded();
        cache.add_listener(create_test_listener(id, sender));
        let metadata = if opaque {
            create_test_metadata(Some(mime::IMAGE_PNG))
        } else {
            FetchMetadata::Unfiltered(Metadata::default(url))
        };
        cache.notify_pending_response(
            id,
            FetchResponseMsg::ProcessResponse(create_request_id(), Ok(metadata)),
        );
        cache.notify_pending_response(
            id,
            FetchResponseMsg::ProcessResponseChunk(
                create_request_id(),
                picture.encode_png().unwrap().into(),
            ),
        );
        cache.notify_pending_response(
            id,
            FetchResponseMsg::ProcessResponseEOF(create_request_id(), Ok(()), create_timing()),
        );
        let timeout = Duration::from_secs(5);
        keys.recv_timeout(timeout).unwrap();
        cache.dispatch_fill_key_cache_with_batch_of_keys(vec![ImageKey::new(
            webrender_api::IdNamespace(42),
            key,
        )]);
        loop {
            match receiver.recv_timeout(timeout).unwrap() {
                ImageResponse::Loaded(image, _) => {
                    cache.clear();
                    return image.as_raster_image().unwrap();
                },
                ImageResponse::MetadataLoaded(_) => {},
                ImageResponse::FailedToLoadOrDecode => panic!("PNG decode failed"),
            }
        }
    }

    let factory = test_image_cache_factory();
    let mut picture = resvg::tiny_skia::Pixmap::new(192, 192).unwrap();
    picture.fill(resvg::tiny_skia::Color::WHITE);
    let first = load(&factory, mock_origin(), false, &picture, 1);
    let second = load(&factory, mock_origin(), false, &picture, 2);
    assert_ne!(first.id, second.id);
    assert!(Arc::ptr_eq(&first.bytes, &second.bytes));

    let other = ServoUrl::parse("https://other.example").unwrap().origin();
    let cross_origin = load(&factory, other, false, &picture, 3);
    let opaque = load(&factory, mock_origin(), true, &picture, 4);
    let isolated = load(&test_image_cache_factory(), mock_origin(), false, &picture, 5);
    for independent in [cross_origin, opaque, isolated] {
        assert!(!Arc::ptr_eq(&first.bytes, &independent.bytes));
    }

    picture.data_mut()[0] = 0;
    let changed = load(&factory, mock_origin(), false, &picture, 6);
    assert_ne!(first.bytes, changed.bytes);
    let weak = Arc::downgrade(&changed.bytes);
    drop(changed);
    assert!(weak.upgrade().is_none());
}

#[test]
fn test_cached_image_reuse() {
    let (cache, key_receiver) = create_test_image_cache();
    let url = ServoUrl::parse("http://example.com/test.jpeg").unwrap();
    let origin = mock_origin();

    let id = match cache.get_cached_image_status(url.clone(), &origin, None) {
        ImageCacheResult::ReadyForRequest(id) => id,
        _ => panic!("Expected ReadyForRequest"),
    };

    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponse(create_request_id(), Ok(create_test_metadata(None))),
    );

    let jpeg_bytes = jpeg_image_bytes();
    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponseChunk(create_request_id(), jpeg_bytes.into()),
    );

    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponseEOF(create_request_id(), Ok(()), create_timing()),
    );

    loop {
        handle_pending_key_requests(&cache, &key_receiver);
        std::thread::sleep(std::time::Duration::from_millis(10));
        let result = cache.get_cached_image_status(url.clone(), &origin, None);
        if matches!(result, ImageCacheResult::Available(_)) {
            break;
        }
    }
}

#[test]
fn test_svg_rasterization() {
    let (cache, key_receiver) = create_test_image_cache();
    let url = ServoUrl::parse("http://example.com/image.svg").unwrap();
    let origin = mock_origin();

    let id = match cache.get_cached_image_status(url.clone(), &origin, None) {
        ImageCacheResult::ReadyForRequest(id) => id,
        _ => panic!("Expected ReadyForRequest"),
    };

    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponse(
            create_request_id(),
            Ok(create_test_metadata(Some(mime::IMAGE_SVG))),
        ),
    );

    let svg_bytes = svg_image_bytes();
    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponseChunk(create_request_id(), svg_bytes.into()),
    );

    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponseEOF(create_request_id(), Ok(()), create_timing()),
    );

    let vec_img = loop {
        handle_pending_key_requests(&cache, &key_receiver);
        std::thread::sleep(std::time::Duration::from_millis(10));
        let result = cache.get_cached_image_status(url.clone(), &origin, None);
        let ImageCacheResult::Available(ImageOrMetadataAvailable::ImageAvailable { image, .. }) =
            result
        else {
            continue;
        };

        let net_traits::image_cache::Image::Vector(vec_img) = image else {
            panic!("Expected vector image");
        };
        break vec_img;
    };

    let size = webrender_api::units::DeviceIntSize::new(100, 100);
    cache.rasterize_vector_image(vec_img.id, size, None);
}

fn svg_natural_sizes(root_attributes: &str) -> VectorImageNaturalSizes {
    let (cache, key_receiver) = create_test_image_cache();
    let url = ServoUrl::parse("http://example.com/image.svg").unwrap();
    let origin = mock_origin();

    let id = match cache.get_cached_image_status(url.clone(), &origin, None) {
        ImageCacheResult::ReadyForRequest(id) => id,
        _ => panic!("Expected ReadyForRequest"),
    };
    let (sender, receiver) = unbounded();
    cache.add_listener(create_test_listener(id, sender));

    let svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" {root_attributes}><path d="M0 0H30V20z"/></svg>"#
    );
    for message in [
        FetchResponseMsg::ProcessResponse(
            create_request_id(),
            Ok(create_test_metadata(Some(mime::IMAGE_SVG))),
        ),
        FetchResponseMsg::ProcessResponseChunk(create_request_id(), svg.into_bytes().into()),
        FetchResponseMsg::ProcessResponseEOF(create_request_id(), Ok(()), create_timing()),
    ] {
        cache.notify_pending_response(id, message);
    }

    loop {
        handle_pending_key_requests(&cache, &key_receiver);
        match receiver.recv_timeout(Duration::from_millis(10)) {
            Ok(ImageResponse::Loaded(net_traits::image_cache::Image::Vector(image), _)) => {
                return image.natural_sizes;
            },
            Ok(ImageResponse::FailedToLoadOrDecode) => panic!("Invalid SVG: {root_attributes}"),
            Err(RecvTimeoutError::Disconnected) => panic!("No response: {root_attributes}"),
            _ => {},
        }
    }
}

#[test]
fn test_svg_natural_sizes() {
    let sizes = |width, height, ratio| VectorImageNaturalSizes {
        width,
        height,
        ratio,
    };

    for (root_attributes, expected) in [
        // A dimension that is missing, a percentage or invalid is not a natural dimension.
        (r#"viewBox="0 0 30 20""#, sizes(None, None, 1.5)),
        (r#"viewBox="0,0,1.5,1""#, sizes(None, None, 1.5)),
        (
            r#"width="100%" height="100%" viewBox="0 0 30 20""#,
            sizes(None, None, 1.5),
        ),
        (
            r#"width="auto" viewBox="0 0 30 20""#,
            sizes(None, None, 1.5),
        ),
        (
            r#"width="60" viewBox="0 0 30 20""#,
            sizes(Some(60.), None, 1.5),
        ),
        (
            r#"height="60px" viewBox="0 0 30 20""#,
            sizes(None, Some(60.), 1.5),
        ),
        // An invalid `viewBox` is ignored.
        (r#"viewBox="0 0 30 20 1""#, sizes(Some(30.), Some(20.), 1.5)),
        // The width and the height decide the ratio over the `viewBox`.
        (
            r#"width="60" height="30" viewBox="0 0 30 20""#,
            sizes(Some(60.), Some(30.), 2.),
        ),
        (
            r#"width="60" height="100%" viewBox="0 0 30 20""#,
            sizes(Some(60.), None, 1.5),
        ),
        (
            r#"width="400%" height="10%" viewBox="0 0 30 20""#,
            sizes(None, None, 1.5),
        ),
        // Without a `viewBox`, the image cache cannot resize an image without distorting it.
        (r#""#, sizes(Some(30.), Some(20.), 1.5)),
    ] {
        assert_eq!(
            svg_natural_sizes(root_attributes),
            expected,
            "{root_attributes}"
        );
    }
}

#[test]
fn test_rasterization_listener() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let (cache, key_receiver) = create_test_image_cache();
    let url = ServoUrl::parse("http://example.com/image.svg").unwrap();
    let origin = mock_origin();

    let id = match cache.get_cached_image_status(url.clone(), &origin, None) {
        ImageCacheResult::ReadyForRequest(id) => id,
        _ => panic!("Expected ReadyForRequest"),
    };

    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponse(
            create_request_id(),
            Ok(create_test_metadata(Some(mime::IMAGE_SVG))),
        ),
    );

    let svg_bytes = svg_image_bytes();
    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponseChunk(create_request_id(), svg_bytes.into()),
    );

    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponseEOF(create_request_id(), Ok(()), create_timing()),
    );

    let vec_img = loop {
        handle_pending_key_requests(&cache, &key_receiver);
        std::thread::sleep(std::time::Duration::from_millis(10));
        let result = cache.get_cached_image_status(url.clone(), &origin, None);
        let ImageCacheResult::Available(ImageOrMetadataAvailable::ImageAvailable { image, .. }) =
            result
        else {
            continue;
        };

        let net_traits::image_cache::Image::Vector(vec_img) = image else {
            panic!("Expected vector image");
        };
        break vec_img;
    };

    let size = webrender_api::units::DeviceIntSize::new(100, 100);
    let notified = Arc::new(AtomicBool::new(false));
    let notified_clone = notified.clone();

    let callback = Box::new(move |msg: ImageCacheResponseMessage| {
        if let ImageCacheResponseMessage::VectorImageRasterizationComplete(_) = msg {
            notified_clone.store(true, Ordering::SeqCst);
        }
    });

    cache.rasterize_vector_image(vec_img.id, size, None);

    cache.add_rasterization_complete_listener(TEST_PIPELINE_ID, vec_img.id, size, callback);

    loop {
        handle_pending_key_requests(&cache, &key_receiver);
        if notified.load(Ordering::SeqCst) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[test]
/// Test if multiple rasterization requests rasterize the svg only once.
fn test_svg_rasterization_do_not_double_rasterize() {
    let (cache, _key_receiver) = create_test_image_cache();
    let url = ServoUrl::parse("http://example.com/image.svg").unwrap();
    let origin = mock_origin();

    let id = match cache.get_cached_image_status(url.clone(), &origin, None) {
        ImageCacheResult::ReadyForRequest(id) => id,
        _ => panic!("Expected ReadyForRequest"),
    };

    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponse(
            create_request_id(),
            Ok(create_test_metadata(Some(mime::IMAGE_SVG))),
        ),
    );

    let svg_bytes = svg_image_bytes();
    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponseChunk(create_request_id(), svg_bytes.into()),
    );

    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponseEOF(create_request_id(), Ok(()), create_timing()),
    );

    let vec_img = loop {
        std::thread::sleep(std::time::Duration::from_millis(10));
        let result = cache.get_cached_image_status(url.clone(), &origin, None);
        let ImageCacheResult::Available(ImageOrMetadataAvailable::ImageAvailable { image, .. }) =
            result
        else {
            continue;
        };

        let net_traits::image_cache::Image::Vector(vec_img) = image else {
            panic!("Expected vector image");
        };
        break vec_img;
    };

    let size = webrender_api::units::DeviceIntSize::new(100, 100);
    // Because we do not set image keys yet, the rasterization task will never finish, so we know the added tasks will stay in the queue.
    assert!(matches!(
        cache.rasterize_vector_image(vec_img.id, size, None),
        RasterizationResult::PendingRasterization
    ));
    assert!(matches!(
        cache.rasterize_vector_image(vec_img.id, size, None),
        RasterizationResult::PendingRasterization
    ));
    assert_eq!(cache.number_of_rasterize_tasks(), 1);
}

#[test]
fn test_svg_rasterize_zero_size_fallback() {
    let (cache, key_receiver) = create_test_image_cache();
    let url = ServoUrl::parse("http://example.com/image.svg").unwrap();
    let origin = mock_origin();

    let id = match cache.get_cached_image_status(url.clone(), &origin, None) {
        ImageCacheResult::ReadyForRequest(id) => id,
        _ => panic!("Expected ReadyForRequest"),
    };

    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponse(
            create_request_id(),
            Ok(create_test_metadata(Some(mime::IMAGE_SVG))),
        ),
    );

    let svg_bytes = svg_image_bytes();
    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponseChunk(create_request_id(), svg_bytes.into()),
    );

    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponseEOF(create_request_id(), Ok(()), create_timing()),
    );

    let vec_img = loop {
        handle_pending_key_requests(&cache, &key_receiver);
        std::thread::sleep(std::time::Duration::from_millis(10));
        let result = cache.get_cached_image_status(url.clone(), &origin, None);
        let ImageCacheResult::Available(ImageOrMetadataAvailable::ImageAvailable { image, .. }) =
            result
        else {
            continue;
        };

        let net_traits::image_cache::Image::Vector(vec_img) = image else {
            panic!("Expected vector image");
        };
        break vec_img;
    };

    let size = webrender_api::units::DeviceIntSize::new(0, 100);
    assert!(matches!(
        cache.rasterize_vector_image(vec_img.id, size, None),
        RasterizationResult::PendingRasterization
    ));
    let size = webrender_api::units::DeviceIntSize::new(100, 0);
    assert!(matches!(
        cache.rasterize_vector_image(vec_img.id, size, None),
        RasterizationResult::PendingRasterization
    ));
    let size = webrender_api::units::DeviceIntSize::new(0, 0);
    assert!(matches!(
        cache.rasterize_vector_image(vec_img.id, size, None),
        RasterizationResult::PendingRasterization
    ));

    assert!(matches!(
        cache.rasterize_vector_image(net_traits::image_cache::PendingImageId(99999), size, None),
        RasterizationResult::InvalidSvgParameters
    ));
}

/// Load an SVG image from `url` and wait until it is parsed.
fn load_svg(
    cache: &Arc<dyn ImageCache>,
    key_receiver: &Receiver<PipelineId>,
    url: &str,
    source: Vec<u8>,
) -> PendingImageId {
    let url = ServoUrl::parse(url).unwrap();
    let origin = mock_origin();
    let ImageCacheResult::ReadyForRequest(id) =
        cache.get_cached_image_status(url.clone(), &origin, None)
    else {
        panic!("Expected ReadyForRequest");
    };
    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponse(
            create_request_id(),
            Ok(create_test_metadata(Some(mime::IMAGE_SVG))),
        ),
    );
    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponseChunk(create_request_id(), source.into()),
    );
    cache.notify_pending_response(
        id,
        FetchResponseMsg::ProcessResponseEOF(create_request_id(), Ok(()), create_timing()),
    );
    loop {
        handle_pending_key_requests(cache, key_receiver);
        if let ImageCacheResult::Available(ImageOrMetadataAvailable::ImageAvailable { .. }) =
            cache.get_cached_image_status(url.clone(), &origin, None)
        {
            return id;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
/// The contents of an SVG fit the size that it is rasterized at as `preserveAspectRatio` says.
fn test_svg_preserve_aspect_ratio() {
    let (cache, key_receiver) = create_test_image_cache();
    // The left, top, right and bottom edges of the pixels that are fully painted when an SVG
    // that paints all of its `viewBox` is rasterized.
    let painted_edges = |root_attributes: &str, width: i32, height: i32| {
        let source = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" {root_attributes}>
                <rect x="5" y="5" width="30" height="20"/>
            </svg>"#
        );
        let url = format!("http://example.com/{}.svg", Uuid::new_v4());
        let id = load_svg(&cache, &key_receiver, &url, source.into_bytes());
        let size = webrender_api::units::DeviceIntSize::new(width, height);
        let image = loop {
            if let RasterizationResult::Image(image) = cache.rasterize_vector_image(id, size, None)
            {
                break image;
            }
            handle_pending_key_requests(&cache, &key_receiver);
            std::thread::sleep(Duration::from_millis(10));
        };
        let painted: Vec<_> = image
            .bytes
            .as_chunks::<4>()
            .0
            .iter()
            .enumerate()
            .filter(|(_, pixel)| pixel[3] == 255)
            .map(|(index, _)| (index as i32 % width, index as i32 / width))
            .collect();
        (
            painted.iter().map(|(x, _)| *x).min().unwrap(),
            painted.iter().map(|(_, y)| *y).min().unwrap(),
            painted.iter().map(|(x, _)| *x).max().unwrap() + 1,
            painted.iter().map(|(_, y)| *y).max().unwrap() + 1,
        )
    };

    let view_box = r#"viewBox="5 5 30 20""#;
    // One where the contents only paint a part of the `viewBox`.
    let larger_view_box = r#"viewBox="5 5 60 20""#;
    let aligned = |value| format!(r#"{view_box} preserveAspectRatio="{value}""#);
    for (root_attributes, size, expected) in [
        (view_box.to_owned(), (60, 60), (0, 10, 60, 50)),
        (view_box.to_owned(), (120, 40), (30, 0, 90, 40)),
        (aligned("xMinYMin"), (60, 60), (0, 0, 60, 40)),
        (aligned("xMaxYMax meet"), (60, 60), (0, 20, 60, 60)),
        (aligned("xMidYMid slice"), (60, 60), (0, 0, 60, 60)),
        (aligned("none"), (60, 60), (0, 0, 60, 60)),
        // An invalid value has no effect.
        (aligned("none none"), (60, 60), (0, 10, 60, 50)),
        // The background of the root element is not a part of its contents.
        (
            format!(r#"{view_box} style="fill: red; background-color: green""#),
            (60, 60),
            (0, 0, 60, 60),
        ),
        // Without a color that `usvg` supports, the contents are not taken for a background.
        (
            format!(r#"{larger_view_box} style="background-color: none""#),
            (60, 60),
            (0, 20, 30, 40),
        ),
        (
            format!(r#"{larger_view_box} style="background-color: light-dark(#fff, #121212)""#),
            (60, 60),
            (0, 20, 30, 40),
        ),
        (
            format!(r#"{larger_view_box} style="background-color: transparent""#),
            (60, 60),
            (0, 20, 30, 40),
        ),
        // The size that the document has itself does not matter.
        (
            format!(r#"width="60" height="60" {view_box}"#),
            (120, 40),
            (30, 0, 90, 40),
        ),
        (
            format!(r#"width="60" height="60" {}"#, aligned("xMidYMid slice")),
            (60, 40),
            (0, 0, 60, 40),
        ),
        // 31.4 by 20.93 rounded down and 31.9 by 21.27 rounded up leave no gap.
        (view_box.to_owned(), (31, 20), (0, 0, 31, 20)),
        (view_box.to_owned(), (32, 22), (0, 0, 32, 22)),
    ] {
        assert_eq!(
            painted_edges(&root_attributes, size.0, size.1),
            expected,
            "{root_attributes} at {size:?}"
        );
    }
}

#[test]
/// An inline SVG that changed can still be painted as it was until its new image is ready.
fn test_changed_svg_keeps_last_rasterization() {
    let (cache, key_receiver) = create_test_image_cache();
    let svg_id = Uuid::new_v4();
    // A different size for each version tells their images apart.
    let size = |width| webrender_api::units::DeviceIntSize::new(width, 100);
    let last_width = || {
        cache
            .last_rasterized_svg(&svg_id)
            .map(|(image, _)| image.metadata.width)
    };
    let finish_rasterization = |id, width| {
        while !matches!(
            cache.rasterize_vector_image(id, size(width), Some(svg_id)),
            RasterizationResult::Image(_)
        ) {
            handle_pending_key_requests(&cache, &key_receiver);
            std::thread::sleep(Duration::from_millis(10));
        }
    };

    let first = load_svg(
        &cache,
        &key_receiver,
        "http://example.com/1.svg",
        svg_image_bytes(),
    );
    assert!(cache.awaits_first_rasterization(first));
    assert_eq!(last_width(), None);
    finish_rasterization(first, 10);
    assert!(!cache.awaits_first_rasterization(first));
    assert_eq!(last_width(), Some(10));

    // The new version is loaded, but it is not rasterized yet.
    let second = load_svg(
        &cache,
        &key_receiver,
        "http://example.com/2.svg",
        svg_image_bytes(),
    );
    assert!(cache.awaits_first_rasterization(second));
    assert_eq!(last_width(), Some(10));
    finish_rasterization(second, 20);
    assert_eq!(last_width(), Some(20));

    // The first version can still be on screen, so it goes only after the next change.
    assert!(matches!(
        cache.rasterize_vector_image(first, size(10), None),
        RasterizationResult::Image(_)
    ));
    let third = load_svg(
        &cache,
        &key_receiver,
        "http://example.com/3.svg",
        svg_image_bytes(),
    );
    finish_rasterization(third, 30);
    assert!(matches!(
        cache.rasterize_vector_image(first, size(10), None),
        RasterizationResult::InvalidSvgParameters
    ));

    cache.evict_rasterized_image(&svg_id);
    assert_eq!(last_width(), None);
}

#[test]
/// Text masks are reused, and only those that are no longer on screen are deleted.
fn test_text_masks() {
    let (sender, deleted) = unbounded();
    let next_key = AtomicU32::new(0);
    let paint_api =
        CrossProcessPaintApi::dummy_with_callback(Some(Box::new(move |msg| match msg {
            PaintMessage::GenerateImageKey(_, reply) => {
                let key = next_key.fetch_add(1, Ordering::Relaxed);
                let _ = reply.send(ImageKey::new(webrender_api::IdNamespace(42), key));
            },
            PaintMessage::UpdateImages(_, updates) => {
                for update in updates {
                    if let ImageUpdate::DeleteImage(key) = update {
                        let _ = sender.send(key);
                    }
                }
            },
            _ => {},
        })));
    let cache = ImageCacheFactoryImpl::new(
        Arc::new(DefaultImageCodec::default()),
        ResourceBytes::from_vec(vec![]),
    )
    .create(
        TEST_WEBVIEW_ID,
        TEST_PIPELINE_ID,
        &paint_api,
        Arc::new(DummyFontResolver::new()),
    );

    // Two of these masks exceed what the cache keeps for later.
    let rasterized = Cell::new(0);
    let key_of = |width| {
        let mask = TextMask {
            width,
            height: 5000,
            runs: vec![],
            lines: vec![],
        };
        cache
            .text_mask_key(&mask, &|| {
                rasterized.set(rasterized.get() + 1);
                vec![0; width as usize * 5000]
            })
            .unwrap()
    };

    let first = key_of(4000);
    assert_eq!(key_of(4000), first);
    assert_eq!(rasterized.get(), 1);
    let second = key_of(4001);
    assert_ne!(second, first);
    cache.finish_masks();

    // The first mask is on screen until this display list replaces the previous one.
    assert_eq!(key_of(4001), second);
    cache.finish_masks();
    assert!(deleted.recv_timeout(Duration::from_millis(200)).is_err());

    assert_eq!(key_of(4001), second);
    cache.finish_masks();
    assert_eq!(deleted.recv_timeout(Duration::from_secs(5)), Ok(first));

    assert_ne!(key_of(4000), first);
    assert_eq!(rasterized.get(), 3);
}
