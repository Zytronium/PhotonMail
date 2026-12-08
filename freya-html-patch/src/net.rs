use std::{
    collections::HashSet,
    io::Cursor,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use blitz_traits::{
    navigation::{NavigationOptions, NavigationProvider},
    net::{Bytes, NetHandler, NetProvider, Request},
    shell::{ClipboardError, ShellProvider},
};
use futures_channel::mpsc::UnboundedSender;
use gif::{DecodeOptions, Repeat};
use image::{AnimationDecoder, codecs::gif::GifDecoder};
use url::Url;

use crate::{cache::ResourceCache, http::FetchPermit};

const MAX_ACTIVE_GIF_ANIMATIONS: usize = 4;

/// A resource waiting to be fetched. The concurrency limit is applied by the fetch
/// loop (which queues), so requests are never dropped when many arrive at once.
pub(crate) type FetchRequest = (Url, Box<dyn NetHandler>, Option<Bytes>);

/// Parse and deliver a fetched resource away from the UI executor. Image decoding
/// happens inside `NetHandler::bytes` and can be expensive for large images.
pub(crate) fn process_resource(
    url: String,
    bytes: Bytes,
    handler: Box<dyn NetHandler>,
    permit: FetchPermit,
) {
    if let Err(error) = thread::Builder::new()
        .name("remote-resource-decode".to_string())
        .spawn(move || {
            handler.bytes(url, bytes);
            drop(permit);
        })
    {
        tracing::warn!("Failed to start remote resource worker: {error}");
    }
}

pub(crate) struct HttpNetProvider {
    pub fetch: UnboundedSender<FetchRequest>,
    pub cache: ResourceCache,
    pub gif_animations: Arc<GifAnimationContext>,
}

impl NetProvider for HttpNetProvider {
    fn fetch(&self, _doc_id: usize, request: Request, handler: Box<dyn NetHandler>) {
        if !matches!(request.url.scheme(), "http" | "https") {
            return;
        }

        let cached_bytes = self.cache.read(&request.url);
        let is_local_attachment = request
            .url
            .host_str()
            .is_some_and(|host| host.eq_ignore_ascii_case("localhost"))
            && request.url.path().starts_with("/attachment/");
        if is_local_attachment && cached_bytes.is_none() {
            return;
        }
        let generation = self.gif_animations.generation();
        let handler = Box::new(GifNetHandler {
            inner: handler,
            animations: self.gif_animations.clone(),
            generation,
        });
        let _ = self
            .fetch
            .unbounded_send((request.url, handler, cached_bytes));
    }
}

/// Decodes and schedules remote GIF frames without tying up the renderer or UI executor.
pub(crate) struct GifAnimationContext {
    latest_frame: Mutex<Option<GifFrameUpdate>>,
    frame_pending: AtomicBool,
    generation: AtomicU64,
    active: Mutex<HashSet<(u64, String)>>,
    wake_renderer: Arc<dyn Fn() -> bool + Send + Sync>,
}

pub(crate) struct GifFrameUpdate {
    pub url: String,
    pub generation: u64,
    pub width: u32,
    pub height: u32,
    pub pixels: Arc<Vec<u8>>,
}

impl GifAnimationContext {
    pub fn new(wake_renderer: impl Fn() -> bool + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            latest_frame: Mutex::new(None),
            frame_pending: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            active: Mutex::new(HashSet::new()),
            wake_renderer: Arc::new(wake_renderer),
        })
    }

    pub fn start_document(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        let mut latest_frame = self
            .latest_frame
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        latest_frame.take();
        self.frame_pending.store(false, Ordering::Release);
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    pub fn take_latest_frame(&self) -> Option<GifFrameUpdate> {
        let mut latest_frame = self
            .latest_frame
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let frame = latest_frame.take();
        self.frame_pending.store(false, Ordering::Release);
        frame
    }

    fn publish_frame(&self, update: GifFrameUpdate) {
        if update.generation != self.generation() {
            return;
        }
        let should_wake = {
            let mut latest_frame = self
                .latest_frame
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if update.generation != self.generation() {
                return;
            }
            *latest_frame = Some(update);
            !self.frame_pending.swap(true, Ordering::AcqRel)
        };
        if should_wake && !(self.wake_renderer)() {
            self.frame_pending.store(false, Ordering::Release);
        }
    }

    fn start(self: &Arc<Self>, url: String, bytes: Bytes, generation: u64) {
        if !is_gif(&bytes) || generation != self.generation() {
            return;
        }

        let key = (generation, url.clone());
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if active.len() >= MAX_ACTIVE_GIF_ANIMATIONS || !active.insert(key.clone()) {
            return;
        }
        drop(active);

        let animations = self.clone();
        let thread_key = key.clone();
        if let Err(error) = thread::Builder::new()
            .name("remote-gif-animation".to_string())
            .spawn(move || {
                animations.animate(url, bytes, generation);
                animations
                    .active
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .remove(&thread_key);
            })
        {
            self.active
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .remove(&key);
            tracing::warn!("Failed to start remote GIF animation: {error}");
        }
    }

    fn wait_for_deadline(&self, generation: u64, deadline: Instant) -> bool {
        loop {
            if generation != self.generation() {
                return false;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return true;
            }
            thread::sleep(remaining.min(Duration::from_millis(50)));
        }
    }

    fn animate(&self, url: String, bytes: Bytes, generation: u64) {
        let mut next_frame_at = Instant::now();
        let repeat = gif_repeat(&bytes).unwrap_or(Repeat::Finite(0));
        let Ok(decoder) = GifDecoder::new(Cursor::new(bytes.as_ref())) else {
            return;
        };
        let mut frames = decoder.into_frames();
        let Some(Ok(first)) = frames.next() else {
            return;
        };
        next_frame_at += frame_delay(&first);
        let mut next = frames.next();
        if next.is_none() {
            return;
        }
        let mut completed_cycles = 0u32;

        loop {
            if !self.wait_for_deadline(generation, next_frame_at) {
                return;
            }

            let frame = match next.take() {
                Some(Ok(frame)) => frame,
                Some(Err(error)) => {
                    tracing::warn!("Failed to decode remote GIF frame: {error}");
                    return;
                }
                None => {
                    completed_cycles += 1;
                    if matches!(repeat, Repeat::Finite(repetitions) if completed_cycles > u32::from(repetitions))
                    {
                        return;
                    }
                    let Ok(decoder) = GifDecoder::new(Cursor::new(bytes.as_ref())) else {
                        return;
                    };
                    frames = decoder.into_frames();
                    let Some(Ok(frame)) = frames.next() else {
                        return;
                    };
                    frame
                }
            };

            let frame_delay = frame_delay(&frame);
            let image = frame.into_buffer();
            if generation != self.generation() {
                return;
            }
            let update = GifFrameUpdate {
                url: url.clone(),
                generation,
                width: image.width(),
                height: image.height(),
                pixels: Arc::new(image.into_raw()),
            };
            self.publish_frame(update);

            next_frame_at += frame_delay;
            next = frames.next();
        }
    }
}

struct GifNetHandler {
    inner: Box<dyn NetHandler>,
    animations: Arc<GifAnimationContext>,
    generation: u64,
}

impl NetHandler for GifNetHandler {
    fn bytes(self: Box<Self>, resolved_url: String, bytes: Bytes) {
        self.inner.bytes(resolved_url.clone(), bytes.clone());
        self.animations.start(resolved_url, bytes, self.generation);
    }
}

fn is_gif(bytes: &[u8]) -> bool {
    bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")
}

fn gif_repeat(bytes: &[u8]) -> Option<Repeat> {
    let mut options = DecodeOptions::new();
    options.skip_frame_decoding(true);
    options
        .read_info(Cursor::new(bytes))
        .ok()
        .map(|decoder| decoder.repeat())
}

fn frame_delay(frame: &image::Frame) -> Duration {
    let (numerator, denominator) = frame.delay().numer_denom_ms();
    if denominator == 0 {
        Duration::from_millis(100)
    } else {
        Duration::from_secs_f64(numerator as f64 / denominator as f64 / 1000.0)
            .max(Duration::from_millis(10))
    }
}

/// Signals Freya to re-render when the document requests a redraw.
pub(crate) struct FreyaShellProvider {
    pub redraw: Arc<AtomicBool>,
    pub wake: UnboundedSender<()>,
    pub clipboard: UnboundedSender<String>,
}

impl ShellProvider for FreyaShellProvider {
    fn request_redraw(&self) {
        if !self.redraw.swap(true, Ordering::AcqRel) {
            let _ = self.wake.unbounded_send(());
        }
    }

    fn set_clipboard_text(&self, text: String) -> Result<(), ClipboardError> {
        self.clipboard
            .unbounded_send(text)
            .map_err(|_| ClipboardError)
    }
}

#[cfg(test)]
mod redraw_tests {
    use std::sync::{Arc, atomic::AtomicBool};

    use futures_channel::mpsc::unbounded;

    use super::FreyaShellProvider;
    use blitz_traits::shell::ShellProvider;

    #[test]
    fn redraw_requests_are_coalesced_until_the_ui_consumes_redraw() {
        let (wake, mut wakes) = unbounded();
        let (clipboard, _) = unbounded();
        let redraw = Arc::new(AtomicBool::new(false));
        let provider = FreyaShellProvider {
            redraw: redraw.clone(),
            wake,
            clipboard,
        };

        provider.request_redraw();
        provider.request_redraw();

        assert!(redraw.load(std::sync::atomic::Ordering::Acquire));
        assert!(wakes.try_recv().is_ok());
        assert!(wakes.try_recv().is_err());

        redraw.store(false, std::sync::atomic::Ordering::Release);
        provider.request_redraw();
        assert!(wakes.try_recv().is_ok());
    }

    #[test]
    fn selected_text_is_queued_for_the_ui_clipboard() {
        let (wake, _) = unbounded();
        let (clipboard, mut clipboard_text) = unbounded();
        let provider = FreyaShellProvider {
            redraw: Arc::new(AtomicBool::new(false)),
            wake,
            clipboard,
        };

        assert!(
            provider
                .set_clipboard_text("selected email text".to_string())
                .is_ok()
        );

        assert_eq!(clipboard_text.try_recv().unwrap(), "selected email text");
    }
}

/// Forwards link clicks and form submissions.
pub(crate) struct FreyaNavigationProvider {
    pub navigate: UnboundedSender<String>,
}

impl NavigationProvider for FreyaNavigationProvider {
    fn navigate_to(&self, options: NavigationOptions) {
        let _ = self.navigate.unbounded_send(options.url.to_string());
    }
}

#[cfg(test)]
mod tests {
    use std::{
        borrow::Cow,
        sync::{Arc, mpsc},
        thread,
        time::{Duration, Instant},
    };

    use blitz_traits::net::{Bytes, NetHandler, NetProvider, Request};
    use futures_channel::mpsc::unbounded;
    use gif::{Encoder, Frame, Repeat};
    use tokio::sync::Semaphore;
    use url::Url;

    use crate::cache::ResourceCache;

    use super::{GifAnimationContext, HttpNetProvider, process_resource};

    fn make_animation_context() -> Arc<GifAnimationContext> {
        GifAnimationContext::new(|| true)
    }

    fn wait_for_frame(
        animations: &GifAnimationContext,
        timeout: Duration,
    ) -> super::GifFrameUpdate {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(frame) = animations.take_latest_frame() {
                return frame;
            }
            assert!(Instant::now() < deadline, "GIF did not produce a frame");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn two_frame_gif() -> Bytes {
        let mut bytes = Vec::new();
        {
            let mut encoder = Encoder::new(&mut bytes, 1, 1, &[0, 0, 0, 255, 0, 0]).unwrap();
            encoder.set_repeat(Repeat::Infinite).unwrap();
            for color in [0, 1] {
                let mut frame = Frame::default();
                frame.width = 1;
                frame.height = 1;
                frame.delay = 1;
                frame.buffer = Cow::Owned(vec![color]);
                encoder.write_frame(&frame).unwrap();
            }
        }
        Bytes::from(bytes)
    }

    struct ThreadIdHandler(mpsc::Sender<thread::ThreadId>);

    impl NetHandler for ThreadIdHandler {
        fn bytes(self: Box<Self>, _resolved_url: String, _bytes: Bytes) {
            let _ = self.0.send(thread::current().id());
        }
    }

    struct CaptureHandler(mpsc::Sender<(String, Bytes)>);

    impl NetHandler for CaptureHandler {
        fn bytes(self: Box<Self>, resolved_url: String, bytes: Bytes) {
            let _ = self.0.send((resolved_url, bytes));
        }
    }

    #[test]
    fn resource_processing_runs_off_the_calling_thread() {
        let caller = thread::current().id();
        let (sender, receiver) = mpsc::channel();
        let semaphore = Arc::new(Semaphore::new(1));
        let permit = futures_lite::future::block_on(semaphore.acquire_owned()).unwrap();

        process_resource(
            "https://example.test/image.png".to_string(),
            Bytes::new(),
            Box::new(ThreadIdHandler(sender)),
            permit,
        );

        let worker = receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("resource worker should process the callback");
        assert_ne!(worker, caller);
    }

    #[test]
    fn cached_resources_are_queued_instead_of_delivered_inline() {
        let cache = ResourceCache::default();
        let (fetch, mut requests) = unbounded();
        let gif_animations = make_animation_context();
        let provider = HttpNetProvider {
            fetch,
            cache: cache.clone(),
            gif_animations,
        };
        let url = Url::parse("https://example.test/image.png").unwrap();
        let bytes = Bytes::from_static(b"image bytes");
        cache.set(url.clone(), bytes.clone());
        let (sender, receiver) = mpsc::channel();

        provider.fetch(
            0,
            Request::get(url.clone()),
            Box::new(CaptureHandler(sender)),
        );

        assert!(receiver.try_recv().is_err());
        let (queued_url, _handler, queued_bytes) = requests.try_recv().unwrap();
        assert_eq!(queued_url, url);
        assert_eq!(queued_bytes, Some(bytes));
    }

    #[test]
    fn missing_local_attachment_resources_are_never_fetched_over_network() {
        let (fetch, mut requests) = unbounded();
        let provider = HttpNetProvider {
            fetch,
            cache: ResourceCache::default(),
            gif_animations: make_animation_context(),
        };

        provider.fetch(
            0,
            Request::get(Url::parse("http://localhost/attachment/1/2").unwrap()),
            Box::new(CaptureHandler(mpsc::channel().0)),
        );

        assert!(requests.try_recv().is_err());
    }

    #[test]
    fn remote_gif_frames_are_decoded_and_repeated_on_a_worker() {
        let animations = make_animation_context();
        animations.start_document();
        let generation = animations.generation();
        animations.start(
            "https://example.test/animated.gif".to_string(),
            two_frame_gif(),
            generation,
        );

        let first = wait_for_frame(&animations, Duration::from_secs(2));
        let second = wait_for_frame(&animations, Duration::from_secs(2));
        assert_eq!(first.url, "https://example.test/animated.gif");
        assert_eq!(first.generation, generation);
        assert_eq!((first.width, first.height), (1, 1));
        assert_ne!(first.pixels.as_slice(), second.pixels.as_slice());
    }

    #[test]
    fn pending_gif_frame_is_replaced_by_the_latest_frame() {
        let animations = make_animation_context();
        animations.start_document();
        let generation = animations.generation();
        for value in [1, 2] {
            animations.publish_frame(super::GifFrameUpdate {
                url: "https://example.test/animated.gif".to_string(),
                generation,
                width: 1,
                height: 1,
                pixels: Arc::new(vec![value]),
            });
        }

        assert_eq!(
            animations.take_latest_frame().unwrap().pixels.as_slice(),
            &[2]
        );
        assert!(animations.take_latest_frame().is_none());
    }

    #[test]
    fn pending_gif_frames_coalesce_renderer_wakeups_until_consumed() {
        let wake_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let worker_wake_count = wake_count.clone();
        let animations = GifAnimationContext::new(move || {
            worker_wake_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            true
        });
        animations.start_document();
        let generation = animations.generation();

        for value in [1, 2] {
            animations.publish_frame(super::GifFrameUpdate {
                url: "https://example.test/animated.gif".to_string(),
                generation,
                width: 1,
                height: 1,
                pixels: Arc::new(vec![value]),
            });
        }

        assert_eq!(wake_count.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(
            animations.take_latest_frame().unwrap().pixels.as_slice(),
            &[2]
        );

        animations.publish_frame(super::GifFrameUpdate {
            url: "https://example.test/animated.gif".to_string(),
            generation,
            width: 1,
            height: 1,
            pixels: Arc::new(vec![3]),
        });
        assert_eq!(wake_count.load(std::sync::atomic::Ordering::Relaxed), 2);
    }

    #[test]
    fn gif_frame_deadline_includes_decode_time() {
        let animations = make_animation_context();
        animations.start_document();
        let generation = animations.generation();
        let frame_delay = Duration::from_millis(120);
        let started = Instant::now();
        let deadline = started + frame_delay;

        thread::sleep(Duration::from_millis(80));
        assert!(animations.wait_for_deadline(generation, deadline));

        assert!(
            started.elapsed() < Duration::from_millis(170),
            "decode time was added to the frame delay: {:?}",
            started.elapsed()
        );
    }
}
