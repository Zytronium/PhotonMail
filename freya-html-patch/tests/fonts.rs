use std::{
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use blitz_dom::DocumentConfig;
use blitz_html::HtmlDocument;
use freya_html::{HtmlHandle, HtmlSource, HtmlViewer};
use freya_testing::prelude::*;
use parley::fontique::{Blob, FontInfoOverride};
use skia_safe::graphics;

static FONT_CACHE_LOCK: Mutex<()> = Mutex::new(());
const HTML: &str = r#"<body style="margin:0;font-family:system-ui">Hello notification
    <b>Bold</b><i>Italic</i><span style="font-variation-settings:'wght' 650">Variable</span></body>"#;

fn runner() -> (TestingRunner, (HtmlHandle, State<bool>)) {
    TestingRunner::new(
        || {
            let handle = use_consume::<HtmlHandle>();
            let visible = use_consume::<State<bool>>();
            rect()
                .expanded()
                .maybe_child((*visible.read()).then(|| HtmlViewer::new(handle)))
        },
        (300., 100.).into(),
        |runner| {
            let handle = runner.provide_root_context(|| HtmlHandle::create(HtmlSource::html(HTML)));
            let visible = runner.provide_root_context(|| State::create(true));
            (handle, visible)
        },
        1.,
    )
}

fn assert_font_reuse(
    mut update: impl FnMut(&mut TestingRunner, HtmlHandle, State<bool>, usize),
    wait_for_change: bool,
    check_cache_reuse: bool,
) {
    let _guard = FONT_CACHE_LOCK.lock().unwrap();
    graphics::purge_all_caches();
    let (mut runner, (handle, visible)) = runner();
    let contexts = GlobalContexts::get();
    runner.sync_and_update();
    let mut expected = render_until_ready(&mut runner, None);
    let initial_cache_entries = graphics::font_cache_count_used();
    let mut cache_entries_after_warmup = initial_cache_entries;
    assert!(initial_cache_entries > 0);

    for iteration in 0..32 {
        update(&mut runner, handle, visible, iteration);
        if wait_for_change {
            expected = render_until_different(&mut runner, &expected);
        } else {
            assert_eq!(render_until_ready(&mut runner, Some(&expected)), expected);
        }

        if !check_cache_reuse {
            continue;
        }

        if iteration == 0 {
            cache_entries_after_warmup = graphics::font_cache_count_used();
            assert!(cache_entries_after_warmup >= initial_cache_entries);
        } else {
            assert_eq!(
                graphics::font_cache_count_used(),
                cache_entries_after_warmup
            );
        }
    }

    contexts.unregister();
}

fn render_until_ready(runner: &mut TestingRunner, expected: Option<&[u8]>) -> Vec<u8> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        runner.sync_and_update();
        let rendered = runner.render().as_bytes().to_vec();
        let ready = expected.map_or_else(
            || graphics::font_cache_count_used() > 0,
            |expected| rendered == expected,
        );
        if ready {
            return rendered;
        }
        assert!(
            Instant::now() < deadline,
            "HTML document did not render in time"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn render_until_different(runner: &mut TestingRunner, previous: &[u8]) -> Vec<u8> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        runner.sync_and_update();
        let rendered = runner.render().as_bytes().to_vec();
        if rendered != previous {
            return rendered;
        }
        assert!(
            Instant::now() < deadline,
            "HTML document did not change in time"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn reloaded_documents_reuse_system_fonts() {
    const ALTERNATE_HTML: &str = r#"<body style="margin:0;font-family:system-ui">Hello notification!
    <b>Bold</b><i>Italic</i><span style="font-variation-settings:'wght' 650">Variable</span></body>"#;
    assert_font_reuse(
        |_, mut handle, _, iteration| {
            handle.replace_html(if iteration % 2 == 0 {
                ALTERNATE_HTML
            } else {
                HTML
            });
        },
        true,
        true,
    );
}

#[test]
fn recreated_viewers_render_system_fonts() {
    assert_font_reuse(
        |runner, _, mut visible, _| {
            visible.set(false);
            runner.sync_and_update();
            visible.set(true);
        },
        false,
        false,
    );
}

#[test]
fn document_font_registrations_do_not_modify_other_documents() {
    let _guard = FONT_CACHE_LOCK.lock().unwrap();
    let (mut runner, _) = runner();
    let contexts = GlobalContexts::get();
    runner.sync_and_update();
    let mut first = contexts.get_context::<blitz_dom::FontContext>();
    let mut second = contexts.get_context::<blitz_dom::FontContext>();
    let family_name = "FreyaDocumentOnlyFont";
    let registered = first.collection.register_fonts(
        Blob::new(Arc::new(blitz_dom::BULLET_FONT)),
        Some(FontInfoOverride {
            family_name: Some(family_name),
            ..Default::default()
        }),
    );
    assert!(!registered.is_empty());
    assert!(first.collection.family_id(family_name).is_some());
    assert!(second.collection.family_id(family_name).is_none());

    let mut document = HtmlDocument::from_html(
        HTML,
        DocumentConfig {
            font_ctx: Some(first),
            ..Default::default()
        },
    );
    document.resolve(0.);
    let mut system = contexts.get_context::<blitz_dom::FontContext>();
    assert!(system.collection.family_id(family_name).is_none());
    assert!(second.collection.family_id(family_name).is_none());

    contexts.unregister();
}
