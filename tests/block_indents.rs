// The preview's hanging indents are in pixels: they must follow a font change
// without anyone asking for a new measurement. Alone in its file, since GTK
// allows one init thread per process. Needs a working GTK display; skipped
// when none is available.

use std::time::{Duration, Instant};

use bindle::{blocks, preview};
use gtk4::prelude::*;

#[test]
fn indents_follow_a_font_change() {
    if gtk4::init().is_err() {
        eprintln!("no display available, skipping");
        return;
    }
    let css = gtk4::CssProvider::new();
    css.load_from_string("textview { font-size: 9.5pt; }");
    gtk4::style_context_add_provider_for_display(
        &gtk4::gdk::Display::default().expect("display"),
        &css,
        gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
    );
    let buffer = gtk4::TextBuffer::new(None);
    preview::setup_tags(&buffer);
    preview::render(&buffer, "10. ten\n11. eleven\n", None, false, None, None);
    let view = blocks::PreviewView::new(&buffer);
    let window = gtk4::Window::builder().child(&view).default_width(300).default_height(200).build();
    window.present();

    let indent = || {
        let mut least = 0;
        buffer.tag_table().foreach(|tag| {
            if tag.name().is_some_and(|n| n.starts_with("blk|")) {
                least = least.min(tag.indent());
            }
        });
        least
    };
    let context = gtk4::glib::MainContext::default();
    let run = |ms: u64| {
        let end = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < end {
            context.iteration(false);
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    run(600);
    let small = indent();
    assert!(small < 0, "indents were never measured");

    css.load_from_string("textview { font-size: 28.5pt; }");
    run(600);
    let large = indent();
    assert!(large < small * 2, "indent stayed at {large} (was {small})");
    blocks::layout_block_tags(view.upcast_ref());
    assert_eq!(indent(), large, "measured with the wrong font");
}
