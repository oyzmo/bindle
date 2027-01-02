//! Checks "View Image" in the real window: the same relative path in two
//! documents, an image edited on disk, and a slow web image overtaken by a
//! local one. Images are told apart by width. Run via dev/viewimg/run.sh.
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use adw::prelude::*;
use bindle::{ui, viewer};
use gtk4::{gdk, gio, glib};

fn main() -> glib::ExitCode {
    let app = adw::Application::builder()
        .application_id("no.oyzmo.Bindle.Viewsim")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.connect_startup(|_| ui::load_css());
    app.connect_activate(|app| {
        ui::present(app, None);
        let win = app.active_window().unwrap();
        glib::spawn_future_local(async move {
            let failures = run(&win).await;
            eprintln!("{failures} failure(s)");
            std::process::exit((failures > 0) as i32);
        });
    });
    app.run()
}

fn png(path: &Path, width: i32) {
    let bytes = glib::Bytes::from_owned(vec![200u8; (width * 40 * 4) as usize]);
    let texture = gdk::MemoryTexture::new(width, 40, gdk::MemoryFormat::R8g8b8a8, &bytes, width as usize * 4);
    texture.save_to_png(path).unwrap();
}

/// Widths of all images shown, in viewer windows and dialogs alike.
fn shown() -> Vec<i32> {
    fn walk(w: &gtk4::Widget, out: &mut Vec<i32>) {
        if let Some(p) = w.downcast_ref::<viewer::ZoomPicture>() {
            out.push(p.size().0 as i32);
        }
        let mut child = w.first_child();
        while let Some(c) = child {
            walk(&c, out);
            child = c.next_sibling();
        }
    }
    let mut out = Vec::new();
    for w in gtk4::Window::list_toplevels() {
        walk(&w, &mut out);
    }
    out
}

async fn sleep(ms: u64) {
    glib::timeout_future(Duration::from_millis(ms)).await;
}

async fn run(win: &gtk4::Window) -> u32 {
    use std::os::unix::ffi::OsStrExt;
    let root = PathBuf::from(std::env::var("VIEWSIM_ROOT").unwrap());
    let slow = std::env::var("VIEWSIM_URL").unwrap();
    let act = |name: &str, v: Option<glib::Variant>| {
        WidgetExt::activate_action(win, name, v.as_ref()).unwrap();
    };
    let view = |dest: &str| act("win.view-image", Some(dest.to_variant()));
    let open = |p: &Path| act("win.open-recent", Some(p.as_os_str().as_bytes().to_variant()));
    let mut failures = 0;
    let mut check = |label: &str, want: &[i32]| {
        let got = shown();
        let ok = got == want;
        failures += !ok as u32;
        eprintln!("{} {label}: {got:?}, expected {want:?}", if ok { "ok  " } else { "FAIL" });
    };
    for (name, width) in [("a", 100), ("b", 200)] {
        fs::create_dir_all(root.join(name).join("assets")).unwrap();
        png(&root.join(name).join("assets/image.png"), width);
        fs::write(root.join(name).join("doc.md"), "![x](assets/image.png)\n").unwrap();
    }
    act("win.remote-images", Some("always".to_variant()));

    open(&root.join("a/doc.md"));
    sleep(800).await;
    view("assets/image.png");
    sleep(600).await;
    check("first document", &[100]);
    open(&root.join("b/doc.md"));
    sleep(800).await;
    view("assets/image.png");
    sleep(600).await;
    check("same path, other document", &[200]);
    png(&root.join("b/assets/image.png"), 300);
    view("assets/image.png");
    sleep(600).await;
    check("edited on disk", &[300]);

    view(&slow);
    sleep(300).await;
    view("assets/image.png");
    sleep(3000).await;
    check("slow web image overtaken", &[300]);
    view(&slow);
    sleep(3000).await;
    check("slow web image on its own", &[500]);

    view("assets/image.png");
    sleep(600).await;
    check("back to the local image", &[300]);
    let stall = slow.replace("slow.png", "stall.png");
    view(&stall);
    sleep(5500).await;
    view(&stall);
    sleep(1000).await;
    check("stalled web image clicked again", &[500]);

    for w in gtk4::Window::list_toplevels() {
        let w = w.downcast::<gtk4::Window>().unwrap();
        if w != *win {
            w.close();
        }
    }
    act("win.image-window", None);
    // The server answers after 1.5 s: the second click must neither restart
    // the wait nor open a second dialog.
    view(&slow);
    sleep(1000).await;
    view(&slow);
    sleep(1000).await;
    check("slow image clicked twice, first load shown", &[500]);
    sleep(1500).await;
    check("slow image clicked twice, one dialog", &[500]);
    failures
}
