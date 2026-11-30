use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

use blitz_traits::{
    navigation::{NavigationOptions, NavigationProvider},
    net::{Bytes, NetHandler, NetProvider, Request},
    shell::ShellProvider,
};
use futures_channel::mpsc::UnboundedSender;
use url::Url;

use crate::{cache::ResourceCache, http::FetchPermit};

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
}

impl NetProvider for HttpNetProvider {
    fn fetch(&self, _doc_id: usize, request: Request, handler: Box<dyn NetHandler>) {
        if !matches!(request.url.scheme(), "http" | "https") {
            return;
        }

        let cached_bytes = self.cache.read(&request.url);
        let _ = self
            .fetch
            .unbounded_send((request.url, handler, cached_bytes));
    }
}

/// Signals Freya to re-render when the document requests a redraw.
pub(crate) struct FreyaShellProvider {
    pub redraw: Arc<AtomicBool>,
    pub wake: UnboundedSender<()>,
}

impl ShellProvider for FreyaShellProvider {
    fn request_redraw(&self) {
        self.redraw.store(true, Ordering::Relaxed);
        let _ = self.wake.unbounded_send(());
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
        sync::{Arc, mpsc},
        thread,
        time::Duration,
    };

    use blitz_traits::net::{Bytes, NetHandler, NetProvider, Request};
    use futures_channel::mpsc::unbounded;
    use tokio::sync::Semaphore;
    use url::Url;

    use crate::cache::ResourceCache;

    use super::{HttpNetProvider, process_resource};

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
        let provider = HttpNetProvider {
            fetch,
            cache: cache.clone(),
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
}
