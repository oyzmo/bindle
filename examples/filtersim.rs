// Dev tool: drives the Files panel's filter in the real window. Run via
// dev/filter/run.sh, which seeds scratch settings (Work/{budget,Drafts/plan},
// recent notes.md and work.md). Exits non-zero on any failure.

use std::time::Duration;

use adw::prelude::*;
use bindle::ui;
use gtk4::{gio, glib};

fn main() -> glib::ExitCode {
    let app = adw::Application::builder()
        .application_id("no.oyzmo.Bindle.Filtersim")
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
            eprintln!("\n{failures} failure(s)");
            std::process::exit(i32::from(failures > 0));
        });
    });
    app.run()
}

fn walk(w: &gtk4::Widget, out: &mut Vec<gtk4::Widget>) {
    let mut child = w.first_child();
    while let Some(c) = child {
        out.push(c.clone());
        walk(&c, out);
        child = c.next_sibling();
    }
}

fn all<T: IsA<gtk4::Widget>>(app: &adw::Application) -> Vec<T> {
    let mut out = Vec::new();
    walk(app.active_window().unwrap().upcast_ref(), &mut out);
    out.into_iter().filter_map(|w| w.downcast::<T>().ok()).collect()
}

fn entry(app: &adw::Application) -> gtk4::SearchEntry {
    all::<gtk4::SearchEntry>(app)
        .into_iter()
        .find(|e| e.placeholder_text().is_some_and(|t| t == "Filter files…"))
        .unwrap()
}

/// Label texts of the Files list on screen, in order.
fn rows(app: &adw::Application) -> Vec<String> {
    let view = all::<gtk4::ListView>(app).into_iter().find(|v| v.is_mapped());
    let Some(view) = view else { return Vec::new() };
    let mut inner = Vec::new();
    walk(view.upcast_ref(), &mut inner);
    inner
        .into_iter()
        .filter(|w| w.is_mapped())
        .filter_map(|w| w.downcast::<gtk4::Label>().ok())
        .map(|l| l.text().to_string())
        .collect()
}

fn title(app: &adw::Application) -> String {
    all::<adw::WindowTitle>(app)[0].title().to_string()
}

fn act(app: &adw::Application, name: &str) {
    WidgetExt::activate_action(&app.active_window().unwrap(), name, None).unwrap();
}

/// As `ui::path_variant`, which is private.
fn path_variant(path: &std::path::Path) -> glib::Variant {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes().to_variant()
}

/// The filtered list's marked row and its file name.
fn marked_row(app: &adw::Application) -> (u32, String) {
    let view = all::<gtk4::ListView>(app).into_iter().find(|v| v.is_mapped()).unwrap();
    let sel = view.model().and_downcast::<gtk4::SingleSelection>().unwrap().selected();
    let names: Vec<String> = rows(app).into_iter().filter(|l| l.ends_with(".md")).collect();
    (sel, names.get(sel as usize).cloned().unwrap_or_default())
}

/// Right-click the row showing `name`, which opens its context menu.
fn right_click(app: &adw::Application, name: &str) {
    row_click(app, name, gtk4::gdk::BUTTON_SECONDARY).emit_by_name::<()>("pressed", &[&1i32, &1f64, &1f64]);
}

/// The gesture for `button` on the row showing `name`.
fn row_click(app: &adw::Application, name: &str, button: u32) -> gtk4::GestureClick {
    let label = all::<gtk4::Label>(app).into_iter().find(|l| l.is_mapped() && l.text() == name).unwrap();
    let row = label.parent().unwrap();
    row.observe_controllers()
        .iter::<glib::Object>()
        .filter_map(|c| c.ok().and_downcast::<gtk4::GestureClick>())
        .find(|g| g.button() == button)
        .unwrap()
}

/// Would a click in the middle of the tree's first row reach the tree?
fn tree_takes_clicks(app: &adw::Application) -> bool {
    let win = app.active_window().unwrap();
    let view = all::<gtk4::ListView>(app).into_iter().find(|v| v.is_mapped()).unwrap();
    let row = view.first_child().unwrap();
    let at = gtk4::graphene::Point::new(row.width() as f32 / 2.0, row.height() as f32 / 2.0);
    let at = row.compute_point(&win, &at).unwrap();
    let hit = win.pick(at.x().into(), at.y().into(), gtk4::PickFlags::DEFAULT);
    hit.is_some_and(|w| w == view || w.is_ancestor(&view))
}

/// Target of the first folder in the open context menu's Move to Folder.
fn first_folder(app: &adw::Application) -> glib::Variant {
    for menu in all::<gtk4::PopoverMenu>(app).into_iter().filter_map(|p| p.menu_model()) {
        for i in 0..menu.n_items() {
            let folders = menu.item_link(i, "submenu").and_then(|sub| sub.item_link(0, "section"));
            let Some(folders) = folders.filter(|f| f.n_items() > 0) else { continue };
            let action = folders.item_attribute_value(0, "action", None);
            if action.is_some_and(|a| a.str() == Some("win.files-move-to")) {
                return folders.item_attribute_value(0, "target", None).unwrap();
            }
        }
    }
    panic!("no Move to Folder menu");
}

async fn sleep(ms: u64) {
    glib::timeout_future(Duration::from_millis(ms)).await;
}

async fn run(app: &adw::Application) -> u32 {
    let mut fails = 0;
    let mut check = |label: &str, ok: bool, got: String| {
        eprintln!("{} {label}: {got}", if ok { "PASS" } else { "FAIL" });
        fails += u32::from(!ok);
    };
    sleep(1200).await;
    let entry = entry(app);
    let tree = rows(app);
    check("hidden at start", !entry.is_visible() && tree.contains(&"Recent".into()), format!("{tree:?}"));

    act(app, "win.files-filter");
    sleep(300).await;
    check("opens focused, tree still shown", entry.focus_child().is_some() && rows(app) == tree, String::new());

    entry.set_text("plan");
    sleep(300).await;
    let got = rows(app);
    check("finds a file in a closed folder", got == ["plan.md", "· Work / Drafts"], format!("{got:?}"));

    entry.set_text("work");
    sleep(300).await;
    let got = rows(app);
    check("file name before folder name", got.len() == 5 && got[0] == "work.md", format!("{got:?}"));
    if let Ok(out) = std::env::var("FILTERSIM_SHOT") {
        let win = app.active_window().unwrap();
        let paintable = gtk4::WidgetPaintable::new(Some(&win));
        let snap = gtk4::Snapshot::new();
        paintable.snapshot(&snap, win.width().into(), win.height().into());
        let texture = win.renderer().unwrap().render_texture(snap.to_node().unwrap(), None);
        texture.save_to_png(out).unwrap();
    }

    entry.set_text("twin");
    sleep(300).await;
    let got = rows(app);
    let twins = got.len() == 4 && got.contains(&"· Pair · a".into()) && got.contains(&"· Pair · b".into());
    check("same-named files in one folder differ", twins, format!("{got:?}"));

    // Mark the first match, then open the other, which moves it to the top.
    let marked = got[1].clone();
    let other = if marked.ends_with('a') { "b" } else { "a" };
    let path = format!("/tmp/bindle-filtersim/docs/{other}/twin.md");
    let target = path_variant(std::path::Path::new(&path));
    WidgetExt::activate_action(&app.active_window().unwrap(), "win.open-recent", Some(&target)).unwrap();
    sleep(1200).await;
    let view = all::<gtk4::ListView>(app).into_iter().find(|v| v.is_mapped()).unwrap();
    let sel = view.model().and_downcast::<gtk4::SingleSelection>().unwrap().selected() as usize;
    let got = rows(app);
    let moved = got.get(1).is_some_and(|l| *l != marked);
    check("a refresh keeps the marked match", moved && got.get(sel * 2 + 1) == Some(&marked), format!("row {sel} of {got:?}"));

    // Rows replaced by the next keystrokes must be freed.
    let labels = all::<gtk4::Label>(app).into_iter().filter(|l| l.is_ancestor(&view));
    let old: Vec<_> = labels.map(|l| l.downgrade()).collect();
    drop(view);
    for text in ["work", "plan"] {
        entry.set_text(text);
        sleep(300).await;
    }
    let alive = old.iter().filter(|w| w.upgrade().is_some()).count();
    check("replaced rows are freed", !old.is_empty() && alive == 0, format!("{alive} of {} alive", old.len()));

    entry.set_text("zzz");
    sleep(300).await;
    let none = all::<gtk4::Label>(app).iter().any(|l| l.is_mapped() && l.text() == "No matching files");
    check("says when nothing matches", none && rows(app).is_empty(), String::new());

    entry.emit_by_name::<()>("stop-search", &[]);
    sleep(300).await;
    check("Escape brings the same tree back", !entry.is_visible() && rows(app) == tree, format!("{:?}", rows(app)));

    act(app, "win.files-filter");
    // No wait in between: Enter must act on the text as typed.
    entry.set_text("plan");
    entry.emit_by_name::<()>("activate", &[]);
    sleep(1200).await;
    check("Enter opens the top match and closes", title(app).contains("plan.md") && !entry.is_visible(), title(app));
    let got = rows(app);
    check("folders stay closed", got == tree, format!("{got:?}"));
    let focus = gtk4::prelude::GtkWindowExt::focus(&app.active_window().unwrap());
    check("the document has the keyboard", focus.as_ref().is_some_and(|f| f.is::<gtk4::TextView>()), format!("{focus:?}"));

    // Opening a document rebuilds the tree.
    let view = all::<gtk4::ListView>(app).into_iter().find(|v| v.is_mapped()).unwrap();
    let labels = all::<gtk4::Label>(app).into_iter().filter(|l| l.is_ancestor(&view));
    let old: Vec<_> = labels.map(|l| l.downgrade()).collect();
    drop(view);
    let target = path_variant(std::path::Path::new("/tmp/bindle-filtersim/docs/notes.md"));
    WidgetExt::activate_action(&app.active_window().unwrap(), "win.open-recent", Some(&target)).unwrap();
    sleep(1200).await;
    let alive = old.iter().filter(|w| w.upgrade().is_some()).count();
    check("replaced tree rows are freed", !old.is_empty() && alive == 0, format!("{alive} of {} alive", old.len()));

    // The mark follows a document into and out of a folder, and stays in
    // place when its document leaves the list.
    act(app, "win.files-filter");
    entry.set_text(".md");
    sleep(300).await;
    let all_rows = rows(app);
    let names: Vec<&String> = all_rows.iter().filter(|l| l.ends_with(".md")).collect();
    let at = names.iter().position(|l| *l == "work.md").unwrap() as u32;
    let view = all::<gtk4::ListView>(app).into_iter().find(|v| v.is_mapped()).unwrap();
    view.scroll_to(at, gtk4::ListScrollFlags::SELECT, None);
    drop(view);
    right_click(app, "work.md");
    let folder = first_folder(app);
    WidgetExt::activate_action(&app.active_window().unwrap(), "win.files-move-to", Some(&folder)).unwrap();
    sleep(300).await;
    let got = marked_row(app);
    let filed = rows(app).windows(2).any(|w| w[0] == "work.md" && w[1].starts_with('·'));
    check("the mark follows a match into a folder", at > 0 && filed && got.1 == "work.md", format!("{got:?}, filed {filed}"));
    right_click(app, "work.md");
    act(app, "win.files-remove");
    sleep(300).await;
    let got = marked_row(app);
    let loose = !rows(app).windows(2).any(|w| w[0] == "work.md" && w[1].starts_with('·'));
    check("and out of it", loose && got.1 == "work.md", format!("{got:?}, loose {loose}"));
    let at = got.0;
    let target = path_variant(std::path::Path::new("/tmp/bindle-filtersim/docs/work.md"));
    WidgetExt::activate_action(&app.active_window().unwrap(), "win.forget-recent", Some(&target)).unwrap();
    sleep(300).await;
    let got = marked_row(app);
    let gone = !rows(app).contains(&"work.md".into());
    check("removing the marked match marks a neighbour", at > 0 && gone && got.0 == at, format!("row {at} -> {got:?}"));
    entry.emit_by_name::<()>("stop-search", &[]);
    sleep(300).await;

    // The second click of a double click on a match must not reach the tree
    // that has just taken the matches' place.
    act(app, "win.files-filter");
    entry.set_text("budget");
    sleep(300).await;
    row_click(app, "budget.md", gtk4::gdk::BUTTON_PRIMARY).emit_by_name::<()>("released", &[&1i32, &1f64, &1f64]);
    sleep(100).await;
    let (closed, during) = (!entry.is_visible(), tree_takes_clicks(app));
    sleep(1200).await;
    let after = tree_takes_clicks(app);
    let ok = closed && !during && after && title(app).contains("budget.md");
    check("a double click on a match stops there", ok, format!("closed {closed}, tree clickable {during} then {after}, {}", title(app)));

    act(app, "win.show-files");
    sleep(300).await;
    act(app, "win.files-filter");
    sleep(300).await;
    let shown = entry.is_mapped();
    act(app, "win.files-filter");
    sleep(300).await;
    let hidden = !all::<gtk4::ListView>(app).iter().any(|v| v.is_mapped());
    check("shows a hidden panel only while open", shown && hidden, format!("shown {shown}, hidden again {hidden}"));

    // With the panel hidden, what is under it must not come up in time for
    // the second click either.
    act(app, "win.files-filter");
    entry.set_text("plan");
    sleep(300).await;
    row_click(app, "plan.md", gtk4::gdk::BUTTON_PRIMARY).emit_by_name::<()>("released", &[&1i32, &1f64, &1f64]);
    sleep(100).await;
    let list = all::<gtk4::ListView>(app).into_iter().any(|v| v.is_mapped());
    let held = !entry.is_visible() && list && !tree_takes_clicks(app);
    sleep(1200).await;
    let hidden = !all::<gtk4::ListView>(app).iter().any(|v| v.is_mapped());
    let ok = held && hidden && title(app).contains("plan.md");
    check("a hidden panel outlasts a double click", ok, format!("held {held}, then hidden {hidden}, {}", title(app)));
    fails
}
