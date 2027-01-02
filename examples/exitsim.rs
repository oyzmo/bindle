//! Opens the image viewer over a window and quits. A viewer closed before
//! quitting used to stay alive until the thread-locals were torn down, where
//! its destroy handler aborted the process.
//! `EXITSIM=close|destroy|quit|closeviewer|none`; driven by dev/exitcrash/run.sh.
use adw::prelude::*;
use gtk4::{gdk, glib};
use std::time::Duration;

fn main() -> glib::ExitCode {
    let mode = std::env::var("EXITSIM").unwrap_or_default();
    let app = adw::Application::builder()
        .application_id("no.oyzmo.BindleExitSim")
        .flags(gtk4::gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.connect_activate(move |app| {
        bindle::ui::present(app, None);
        let Some(window) = app.active_window().or_else(|| app.windows().first().cloned()) else { return };
        let (app, mode) = (app.clone(), mode.clone());
        glib::timeout_add_local_once(Duration::from_millis(700), move || {
            if mode != "none" {
                let bytes = glib::Bytes::from_owned(vec![128u8; 64 * 64 * 4]);
                let texture = gdk::MemoryTexture::new(64, 64, gdk::MemoryFormat::R8g8b8a8, &bytes, 64 * 4);
                bindle::viewer::show(texture.upcast_ref(), "t", "t", &window, true);
            }
            glib::timeout_add_local_once(Duration::from_millis(700), move || match mode.as_str() {
                "destroy" => window.destroy(),
                "quit" => app.quit(),
                "closeviewer" => {
                    for w in gtk4::Window::list_toplevels() {
                        let w = w.downcast::<gtk4::Window>().unwrap();
                        if w != window { w.close(); }
                    }
                    // A closed viewer must not be raised, and must be gone.
                    assert!(!bindle::viewer::raise("t"), "closed viewer raised");
                    glib::timeout_add_local_once(Duration::from_millis(500), move || {
                        assert_eq!(gtk4::Window::list_toplevels().len(), 1);
                        let bytes = glib::Bytes::from_owned(vec![128u8; 64 * 64 * 4]);
                        let texture = gdk::MemoryTexture::new(64, 64, gdk::MemoryFormat::R8g8b8a8, &bytes, 64 * 4);
                        bindle::viewer::show(texture.upcast_ref(), "t", "u", &window, true);
                        assert!(bindle::viewer::raise("u"), "open viewer not raised");
                        // Another image reuses the one window.
                        bindle::viewer::show(texture.upcast_ref(), "t", "v", &window, true);
                        assert_eq!(gtk4::Window::list_toplevels().len(), 2);
                        for w in gtk4::Window::list_toplevels() {
                            let w = w.downcast::<gtk4::Window>().unwrap();
                            if w != window { w.close(); }
                        }
                        window.close();
                    });
                }
                _ => window.close(),
            });
        });
    });
    app.run_with_args::<&str>(&[])
}
