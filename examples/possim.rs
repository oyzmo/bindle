// Dev tool: checks that switching documents comes back to where each was
// left. Opens A, scrolls the main view (preview in view mode, editor in edit
// mode), opens B, reopens A and compares the first visible line. Run via
// dev/possim/run.sh (scratch XDG dirs). Exits non-zero on any failure.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use adw::prelude::*;
use gtk4::{gio, glib};
use bindle::ui;

fn main() -> glib::ExitCode {
    let app = adw::Application::builder()
        .application_id("no.oyzmo.Bindle.Possim")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.connect_startup(|_| {
        ui::fix_font_rendering();
        ui::load_css();
    });
    app.connect_activate(|app| {
        ui::present(app, None);
        let app = app.clone();
        glib::spawn_future_local(async move {
            let failures = run(&app).await;
            eprintln!("\n{} failure(s)", failures);
            std::process::exit(if failures == 0 { 0 } else { 1 });
        });
    });
    app.run()
}

fn widgets(app: &adw::Application) -> Vec<gtk4::Widget> {
    fn walk(w: &gtk4::Widget, out: &mut Vec<gtk4::Widget>) {
        let mut child = w.first_child();
        while let Some(c) = child {
            out.push(c.clone());
            walk(&c, out);
            child = c.next_sibling();
        }
    }
    let mut out = Vec::new();
    if let Some(win) = app.active_window() {
        walk(win.upcast_ref(), &mut out);
    }
    out
}

fn view(app: &adw::Application, editable: bool) -> gtk4::TextView {
    widgets(app)
        .into_iter()
        .filter_map(|w| w.downcast::<gtk4::TextView>().ok())
        .filter(|t| t.is_editable() == editable)
        .max_by_key(|t| t.buffer().char_count())
        .expect("no text view")
}

/// The text of the first visible display line of `tv` (the first one
/// whose bottom is below the top edge, skipping blank lines), so a long
/// wrapped paragraph is checked to the line, not by its start.
fn top_line(tv: &gtk4::TextView) -> String {
    let top = tv.visible_rect().y();
    let (mut start, _) = tv.line_at_y(top);
    loop {
        let rect = tv.iter_location(&start);
        let mut end = start;
        if !end.ends_line() {
            tv.forward_display_line_end(&mut end);
        }
        let line = start.buffer().text(&start, &end, false).trim().to_string();
        let showing = rect.y() + rect.height() > top;
        if (showing && !line.is_empty()) || !tv.forward_display_line(&mut start) {
            return line;
        }
    }
}

fn act(app: &adw::Application, name: &str, param: Option<glib::Variant>) {
    let win = app.active_window().unwrap();
    WidgetExt::activate_action(&win, name, param.as_ref()).unwrap();
}

fn open(app: &adw::Application, path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    act(app, "win.open-recent", Some(path.as_os_str().as_bytes().to_variant()));
}

async fn sleep(ms: u64) {
    glib::timeout_future(Duration::from_millis(ms)).await;
}

fn doc(dir: &Path, name: &str) -> PathBuf {
    let mut s = String::new();
    for i in 1..=200 {
        s.push_str(&format!("## {name} section {i}\n\nParagraph {i} of {name}, some body text.\n\n"));
    }
    let p = dir.join(format!("{name}.md"));
    fs::write(&p, s).unwrap();
    p
}

/// Paragraphs of numbered words, long enough to wrap over many lines.
fn long_doc(dir: &Path, name: &str) -> PathBuf {
    let mut s = String::new();
    for i in 1..=40 {
        s.push_str(&format!("## {name} {i}\n\n"));
        let words: Vec<String> = (1..=400).map(|w| format!("p{i}w{w}")).collect();
        s.push_str(&words.join(" "));
        s.push_str("\n\n");
    }
    let p = dir.join(format!("{name}.md"));
    fs::write(&p, s).unwrap();
    p
}

fn scroll_to(tv: &gtk4::TextView, frac: f64) {
    let adj = tv.vadjustment().unwrap();
    adj.set_value(adj.lower() + frac * (adj.upper() - adj.page_size() - adj.lower()));
}

/// `aim`: put the line holding this text at the top instead of scrolling
/// to 60 %.
async fn case(
    app: &adw::Application,
    label: &str,
    a: &Path,
    b: &Path,
    view_mode: bool,
    editor_at: f64,
    aim: Option<&str>,
) -> u32 {
    open(app, a);
    sleep(1200).await;
    if editor_at > 0.0 {
        scroll_to(&view(app, true), editor_at);
        sleep(600).await;
    }
    let win = app.active_window().unwrap().downcast::<gtk4::ApplicationWindow>().unwrap();
    let in_view = win.action_state("view-mode").and_then(|v| v.get::<bool>()).unwrap_or(false);
    if in_view != view_mode {
        act(app, "win.view-mode", None);
        sleep(600).await;
    }
    let main = view(app, !view_mode);
    match aim {
        Some(text) => {
            let buffer = main.buffer();
            let (found, _) = buffer.start_iter().forward_search(text, gtk4::TextSearchFlags::empty(), None)
                .expect("aim text not in view");
            let mut iter = found;
            iter.set_line_offset(0);
            main.scroll_to_iter(&mut iter, 0.0, true, 0.0, 0.0);
        }
        None => scroll_to(&main, 0.6),
    }
    sleep(600).await;
    let before = top_line(&main);
    open(app, b);
    sleep(1200).await;
    open(app, a);
    if std::env::var("POSSIM_TRACE").is_ok() {
        for i in 0..15 {
            sleep(100).await;
            let main = view(app, !view_mode);
            let adj = main.vadjustment().unwrap();
            eprintln!("  t={}ms top={:?} value={:.0} upper={:.0}", (i + 1) * 100, top_line(&main), adj.value(), adj.upper());
        }
    } else {
        sleep(1500).await;
    }
    let main = view(app, !view_mode);
    let after = top_line(&main);
    let ok = before == after;
    eprintln!("{} {label}: left at {before:?}, back at {after:?}", if ok { "PASS" } else { "FAIL" });
    u32::from(!ok)
}

async fn run(app: &adw::Application) -> u32 {
    sleep(800).await;
    let dir = PathBuf::from(std::env::var("POSSIM_ROOT").expect("POSSIM_ROOT"));
    let a = doc(&dir, "Alpha");
    let b = doc(&dir, "Beta");
    let c = doc(&dir, "Gamma");
    let d = doc(&dir, "Delta");
    let mut fails = 0;
    let e = doc(&dir, "Epsilon");
    let f = long_doc(&dir, "Zeta");
    fails += case(app, "preview main (view mode)", &a, &b, true, 0.0, None).await;
    fails += case(app, "editor main (edit mode)", &c, &b, false, 0.0, None).await;
    fails += case(app, "preview main, sidebar editor elsewhere", &d, &b, true, 0.2, None).await;
    fails += case(app, "preview main, heading at the top", &e, &b, true, 0.0, Some("Epsilon section 120")).await;
    fails += case(app, "editor main, inside a wrapped paragraph", &f, &b, false, 0.0, None).await;
    fails
}
