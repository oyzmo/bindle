use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use gtk4::{gdk, gio, glib};

use crate::backup;
use crate::bundle;
use crate::cleanup;
use crate::collections::{self, FileEntry, Node, Place};
use crate::doc::{self, DocKind};
use crate::editor;
use crate::export;
use crate::highlight;
use crate::odf;
use crate::preview;
use crate::settings::{
    ColorScheme, DocState, FontSize, ListBase, RemotePolicy, Settings, Theme, DOC_STATE_MAX,
    RECENT_MAX, RECENT_MENU_MAX,
};
use crate::snippets::{self, Snippet};
use crate::theme;
use crate::viewer;

thread_local! {
    static STATE: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
}

/// Horizontal padding on each side of the line numbers in the gutter.
const GUTTER_PAD: i32 = 8;
/// Width of the preview's viewport bar, and the space either side of it.
const VIEWPORT_BAR: i32 = 4;
const VIEWPORT_BAR_GAP: i32 = 3;

/// Text width "Fit preview to width" fits into the panel, in ems of the
/// chosen preview font — roughly a full reading line (~80 characters).
const FIT_EMS: f64 = 40.0;

/// Above this, keyword highlighting switches itself off. Tagging is
/// incremental, but the scanners still read the whole document on every
/// debounce and nothing here can be done per-line — they take the whole text.
/// `cargo run --release --example hlbench 3000` measures that floor at ~17 ms
/// per megabyte of markdown (the slowest scanner), so this cap is about
/// 35 ms of main-loop work per debounce in the worst case.
const HIGHLIGHT_MAX_BYTES: usize = 2 * 1024 * 1024;

/// Find highlights at most this many matches, centred on the current one
/// (the counter still counts them all). The search entry's own
/// `search-delay` debounces typing.
const FIND_TAG_MAX: usize = 400;

/// Which pass of an open this is — a file on an unmounted gvfs share needs
/// two, one to discover it is missing and one after the share is up.
#[derive(Clone, Copy, PartialEq)]
enum OpenTry {
    First,
    AfterMount,
}

/// Where the current document lives.
#[derive(Clone)]
enum DocSource {
    /// Unsaved new document.
    None,
    /// A plain markdown file.
    Plain(PathBuf),
    /// A .textbundle directory; `text_name` is the markdown file inside it.
    Bundle { dir: PathBuf, text_name: String },
    /// A .textpack zip archive; assets are read from it lazily.
    Pack { path: PathBuf, info: bundle::PackInfo },
    /// An imported .odt. Never written back (see `odf`): Save goes to Save
    /// As. Its pictures are read lazily out of the package, like a pack's.
    Odt { path: PathBuf },
}

impl DocSource {
    /// The path shown in the title and remembered as the last file.
    fn container(&self) -> Option<&Path> {
        match self {
            DocSource::None => None,
            DocSource::Plain(path) => Some(path),
            DocSource::Bundle { dir, .. } => Some(dir),
            DocSource::Pack { path, .. } => Some(path),
            DocSource::Odt { path } => Some(path),
        }
    }

    /// The file whose contents are the document, for noticing when another
    /// program changes it: the markdown inside a bundle (its directory's
    /// mtime says nothing about an in-place rewrite), otherwise the
    /// container itself.
    fn text_file(&self) -> Option<PathBuf> {
        match self {
            DocSource::Bundle { dir, text_name } => Some(dir.join(text_name)),
            other => other.container().map(Path::to_path_buf),
        }
    }

    /// The zip archive local references resolve into, when the document
    /// lives in one.
    fn archive(&self) -> Option<(PathBuf, bundle::PackInfo)> {
        match self {
            DocSource::Pack { path, info } => Some((path.clone(), info.clone())),
            DocSource::Odt { path } => Some((
                path.clone(),
                bundle::PackInfo {
                    prefix: String::new(),
                    text_name: "content.xml".into(),
                    entries: Default::default(),
                },
            )),
            _ => None,
        }
    }

    /// Directory against which relative image paths resolve.
    fn preview_base(&self) -> Option<PathBuf> {
        match self {
            DocSource::Plain(path) => path.parent().map(Path::to_path_buf),
            DocSource::Bundle { dir, .. } => Some(dir.clone()),
            _ => None,
        }
    }
}

/// A preview image's thumbnail, read and decoded off the main loop
/// (`App::asset_reads`). Only the texture is kept: the encoded bytes (up to
/// `ASSET_MAX_BYTES` each) are never needed again.
enum AssetRead {
    Pending,
    Ready(gdk::Texture),
    Failed,
}

/// How long a "View Image" load may take before another click on the same
/// image starts a second one: nothing times out a dead share or connection.
const VIEW_RETRY_AFTER: std::time::Duration = std::time::Duration::from_secs(5);

/// The image "View Image" is loading (see `App::view_loading`), and the loads
/// running for it: more than one once an earlier one seemed to have stalled.
struct ViewLoad {
    dest: String,
    /// The document it was asked for in: another can use the same path.
    doc_gen: u64,
    /// `view_seq` of the first and the newest load. Anything older than the
    /// first was started for an earlier request.
    first: u64,
    newest: u64,
    running: u32,
    /// When the newest load started; None once it has failed.
    started: Option<std::time::Instant>,
}

/// What to do about a "View Image" load that finished.
#[derive(Debug, PartialEq)]
enum ViewDone {
    Show,
    ReportFailure,
    Ignore,
}

impl ViewLoad {
    fn new(dest: &str, doc_gen: u64, seq: u64) -> Self {
        let started = Some(std::time::Instant::now());
        ViewLoad { dest: dest.to_string(), doc_gen, first: seq, newest: seq, running: 1, started }
    }

    fn is_for(&self, dest: &str, doc_gen: u64) -> bool {
        self.dest == dest && self.doc_gen == doc_gen
    }

    /// Another load for the same image, beside those still running.
    fn add(&mut self, seq: u64) {
        self.newest = seq;
        self.running += 1;
        self.started = Some(std::time::Instant::now());
    }

    /// Whether a click should wait for the newest load rather than add one.
    fn is_fresh(&self) -> bool {
        self.started.is_some_and(|started| started.elapsed() < VIEW_RETRY_AFTER)
    }

    /// Settle load `seq` in `current`, which is cleared once the image shows
    /// or nothing is running for it any more. The first load to succeed is
    /// shown, even if it read a local file before an edit: waiting for the
    /// newest could put a slow image off for ever, and a click once it shows
    /// reads the file again. Only the newest reports failure, and an older
    /// one may still succeed after that.
    fn finish(current: &mut Option<ViewLoad>, seq: u64, ok: bool) -> ViewDone {
        let Some(load) = current.as_mut().filter(|load| seq >= load.first) else {
            return ViewDone::Ignore;
        };
        if ok {
            *current = None;
            return ViewDone::Show;
        }
        let newest = load.newest == seq;
        load.running -= 1;
        if newest {
            load.started = None;
        }
        if load.running == 0 {
            *current = None;
        }
        if newest { ViewDone::ReportFailure } else { ViewDone::Ignore }
    }
}

pub struct App {
    window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    /// The last "Saved …" toast, dismissed when the next save shows its own.
    save_toast: RefCell<Option<adw::Toast>>,
    /// The "no longer used · Clean Up…" suggestion, replaced by the next.
    cleanup_toast: RefCell<Option<(adw::Toast, Option<PathBuf>)>>,
    /// Bumped by every save: a suggestion scan from an earlier save that
    /// lands after a newer one is dropped (its target is stale).
    cleanup_seq: Cell<u64>,
    /// File names the document linked to at its last load or save; a save
    /// that drops some suggests Clean Up Assets (`suggest_cleanup`).
    saved_refs: RefCell<HashSet<String>>,
    cleanup_on_save: Cell<CleanupOnSave>,
    title: adw::WindowTitle,
    buffer: gtk4::TextBuffer,
    editor: gtk4::TextView,
    preview: gtk4::TextView,
    editor_scroll: gtk4::ScrolledWindow,
    preview_scroll: gtk4::ScrolledWindow,
    /// Bumped by any user input on the editor/preview scroller (scroll,
    /// key, press): `hold_mark_scroll` steps aside the moment it moves.
    editor_touched: Rc<Cell<u64>>,
    preview_touched: Rc<Cell<u64>>,
    /// The running position restore, per view (`hold_mark_scroll`).
    editor_hold: Rc<ScrollHold>,
    preview_hold: Rc<ScrollHold>,
    /// Recent documents, one click to open: the sidebar's top slot, so its
    /// rows stay put when a non-markdown file hides the panels below.
    files_panel: gtk4::Box,
    files_scroll: gtk4::ScrolledWindow,
    /// The Files divider has been sized to `FILES_ROWS` rows (persisted).
    files_fitted: Cell<bool>,
    /// The Files tree: the user's folders (`collections`) above the recent
    /// documents.
    files_view: gtk4::ListView,
    /// Top-level rows: the root folders, a "Recent" caption while there are
    /// folders, then the recent documents. Folders' rows come from the tree
    /// model's child factory.
    files_root: gio::ListStore,
    files_tree: gtk4::TreeListModel,
    files_sel: gtk4::SingleSelection,
    /// Shown over an empty list (a ListView has no placeholder).
    files_empty: gtk4::Label,
    /// The filter (Ctrl+Shift+F, `files-filter`): an entry under the
    /// panel's header, hidden until asked for. While it holds text the
    /// stack shows `files_hits`, a flat list of matches, and the tree
    /// behind it is left exactly as it was.
    files_filter: gtk4::SearchEntry,
    files_filter_btn: gtk4::ToggleButton,
    files_filtering: Cell<bool>,
    /// A match was just clicked: see `shield_files_tree`.
    files_shielded: Cell<bool>,
    files_stack: gtk4::Stack,
    files_hits: gio::ListStore,
    /// The document behind each row of `files_hits`, as of its last refresh.
    files_hit_paths: RefCell<Vec<PathBuf>>,
    files_hits_sel: gtk4::SingleSelection,
    files_hits_view: gtk4::ListView,
    files_overlay: gtk4::Overlay,
    /// One context menu for every row, refilled per click — unparenting a
    /// fresh one on `closed` can drop the action it fires.
    files_menu: gio::Menu,
    files_popover: gtk4::PopoverMenu,
    /// The row the context menu was opened on (None: empty space); the
    /// `files-*` actions act on it.
    files_menu_target: RefCell<Option<FileItem>>,
    /// The row being dragged within the panel.
    files_drag: RefCell<Option<FileItem>>,
    /// A re-select of the open document's row is queued.
    files_reselect: Cell<bool>,
    /// Folders of documents the user made (`collections.json`): a list
    /// only, nothing on disk moves. Shared with the tree model's child
    /// factory, which GTK calls from inside its own calls.
    collections: Rc<RefCell<collections::Tree>>,
    /// Filed documents found gone: shown dim, with Locate…/Remove, never
    /// dropped on their own — the user put them there.
    missing_files: RefCell<HashSet<PathBuf>>,
    /// File names that occur more than once in the panel; those rows get a
    /// dim folder suffix.
    files_dup_names: RefCell<HashSet<String>>,
    /// The Files panel's own order: `recent_files` as it stood at launch
    /// (newest first), then fixed for the session — a row that jumped to
    /// the top when clicked was a moving target. Files opened later join at
    /// the bottom; removed ones drop out in place. Frozen files stay even
    /// after they fall off the recent list.
    files_order: RefCell<Vec<PathBuf>>,
    /// Files frozen in the Files panel (the pin toggle), persisted.
    frozen_files: RefCell<Vec<PathBuf>>,
    /// Backup copies (`backup.rs`): the folder, the on/off switch and the
    /// flagged documents, all persisted.
    backup_folder: RefCell<Option<PathBuf>>,
    backup_mount: RefCell<Option<PathBuf>>,
    backup_on_save: Cell<bool>,
    backups: RefCell<Vec<backup::Entry>>,
    /// Documents whose copy is being written; a save meanwhile queues one
    /// more run in `backup_again` instead of racing it.
    backup_inflight: RefCell<HashSet<PathBuf>>,
    backup_again: RefCell<HashSet<PathBuf>>,
    /// "Keep It" answered for a copy changed elsewhere: not asked again
    /// this session.
    backup_declined: RefCell<HashSet<PathBuf>>,
    /// The folder was reported unavailable this session (one toast), and a
    /// share mount was already tried (one password prompt).
    backup_warned: Cell<bool>,
    backup_mount_tried: Cell<bool>,
    /// Documents already told this session that some referenced files
    /// clash with other files in the backup folder.
    backup_clash_warned: RefCell<HashSet<PathBuf>>,
    top_panel: gtk4::Box,
    bottom_panel: gtk4::Box,
    bottom_label: gtk4::Label,
    hpaned: gtk4::Paned,
    /// The whole sidebar: Files above `lower` (Insert over Preview). Nested
    /// rather than one three-way split because GtkPaned holds two children;
    /// a hidden child gives its sibling all the room, so any subset works.
    sidebar: gtk4::Paned,
    /// Insert over Preview; its position is persisted as `Settings::vpaned`.
    lower: gtk4::Paned,
    insert_popover: gtk4::Popover,
    search: gtk4::SearchEntry,
    search_bar: gtk4::SearchBar,
    find_entry: gtk4::SearchEntry,
    /// "current/total" match counter in the find bar.
    find_count: gtk4::Label,
    /// Header collapse/expand-all button; icon mirrors the fold state.
    fold_btn: gtk4::Button,
    /// −# / +#: every heading one level up or down (markdown only).
    remote_banner: adw::Banner,
    /// "Changed on disk" — another program wrote the open file.
    disk_banner: adw::Banner,
    source: RefCell<DocSource>,
    /// Files added to a .textpack document, written into the zip on save.
    staged_assets: RefCell<HashMap<String, bundle::AssetSource>>,
    /// Preview image bytes read from disk for this document (pack/ODT
    /// entries, staged files, an unsaved document's absolute paths), by
    /// reference. Reads run on a worker thread; see `read_asset_async`.
    asset_reads: RefCell<HashMap<String, AssetRead>>,
    /// Bumped whenever `asset_reads` is cleared, so a read still in flight
    /// from before can't land in the new document's (or new pack's) cache.
    asset_gen: Cell<u64>,
    /// Counts the loads "View Image" starts, to tell two of one image apart.
    view_seq: Cell<u64>,
    /// The image "View Image" is loading now, if any. A load that finishes
    /// for anything else was overtaken and is dropped.
    view_loading: RefCell<Option<ViewLoad>>,
    /// True while an unsaved-changes dialog is up (blocks external opens).
    guard_active: Cell<bool>,
    modified: Cell<bool>,
    loading: Cell<bool>,
    preview_pending: RefCell<Option<glib::SourceId>>,
    /// Maps preview click positions back to markdown source positions.
    preview_map: RefCell<preview::SourceMap>,
    /// Clickable link ranges of the current preview.
    preview_links: RefCell<Vec<preview::Link>>,
    preview_images: RefCell<Vec<preview::Image>>,
    /// Task list checkboxes of the current preview.
    preview_checkboxes: RefCell<Vec<preview::Checkbox>>,
    /// Collapsible heading sections of the current preview.
    preview_sections: RefCell<Vec<preview::Section>>,
    /// Table lines of the current preview, for whole-row line picks.
    preview_table_rows: RefCell<Vec<preview::TableRow>>,
    /// Source line → preview start of the first table row rendered from it,
    /// built once per render: `preview_line_y` asks per editor scroll event
    /// and used to resolve every row's line through the buffer each time.
    preview_table_lines: RefCell<HashMap<i32, i32>>,
    /// Measured digit-run widths of the two gutters (`digit_width`).
    gutter_digits: RefCell<Option<DigitWidth>>,
    preview_gutter_digits: RefCell<Option<DigitWidth>>,
    /// Width tables were last fitted to (see `preview_table_cols`).
    preview_table_cols: Cell<Option<usize>>,
    /// Source char range selected from the line-number gutter; mirrored in
    /// the preview by the `line-pick` tag until the selection changes.
    line_pick: Cell<Option<(i32, i32)>>,
    /// Preview line shaded by `line-hover` (char range, newline excluded).
    line_hover: Cell<Option<(i32, i32)>>,
    /// Keys of collapsed sections (seeded from `fold_state` on load).
    collapsed: RefCell<HashSet<String>>,
    /// Per-document remembered state (folds, view mode), MRU-ordered,
    /// persisted in settings.
    doc_state: RefCell<Vec<DocState>>,
    /// Source offset the next document-load render scrolls the preview's top
    /// to, from the document's remembered position; taken by any render.
    restore_preview_top: Cell<Option<i32>>,
    /// Recently opened documents, most recent first, persisted in settings.
    recent_files: RefCell<Vec<PathBuf>>,
    /// Generation counter for async opens; a completion whose sequence no
    /// longer matches is stale (a newer open started) and gets dropped.
    open_seq: Cell<u64>,
    /// Bumped whenever the buffer is given a different document
    /// (`load_text`). Unlike `open_seq` it does not move for an open that
    /// fails, so async work for the current document — a paste, a disk
    /// check, an image original — is dropped only when the document really
    /// changed.
    doc_gen: Cell<u64>,
    /// Bumped by every user edit. An open asks about unsaved changes before
    /// it starts, but the read can take minutes on a hung share while the
    /// window stays usable: a completion that finds this moved asks again.
    edit_seq: Cell<u64>,
    /// "Open Recent" submenu, rebuilt from recent_files on every open.
    recent_menu: gio::Menu,
    /// Menu toggle: remember per-document state across sessions.
    remember_folds: Cell<bool>,
    /// Set while a preview click moves the editor cursor, so the
    /// cursor-follow handler doesn't scroll the preview back.
    syncing_cursor: Cell<bool>,
    /// Until this monotonic time (µs) editor scrolling doesn't drag the
    /// preview along: the editor is scrolling to a spot picked in the
    /// preview, which must stay where the user clicked it.
    preview_leads_until: Cell<i64>,
    remote_policy: Cell<RemotePolicy>,
    /// Per-document consent to load remote images (reset on new/open).
    doc_allows_remote: Cell<bool>,
    color_scheme: Cell<ColorScheme>,
    /// Which palette paints the app: Bindle's own, or stock Adwaita.
    theme: Cell<Theme>,
    /// Adwaita named-colour overrides for `theme`; empty for Theme::System.
    theme_provider: gtk4::CssProvider,
    /// View mode: preview is the main pane, editor sits in the sidebar.
    view_mode: Cell<bool>,
    open_in_view: Cell<bool>,
    open_last: Cell<bool>,
    multiple_instances: Cell<bool>,
    /// The list-valued settings as this instance last saved them, for
    /// merging with other instances' saves (`Settings::merge_lists`).
    list_base: RefCell<ListBase>,
    show_attachment_note: Cell<bool>,
    show_paste_note: Cell<bool>,
    follow_cursor: Cell<bool>,
    keyword_highlight: Cell<bool>,
    /// Per-line highlight signatures as of the last `apply_highlight`, so the
    /// next one can re-tag only the lines whose highlighting actually moved.
    /// Empty means "no usable baseline" and forces a full pass. Shared with
    /// the buffer's edit signals (`highlight::track_edits`), which keep it
    /// lined up with the buffer's lines between passes.
    hl_sigs: Rc<RefCell<Vec<u64>>>,
    /// Line-number gutter widget, attached to the editor's left text window
    /// while `line_numbers` is on.
    gutter: gtk4::DrawingArea,
    line_numbers: Cell<bool>,
    /// The preview's gutter: source line numbers beside the rendered lines,
    /// attached to the preview's left text window while
    /// `preview_line_numbers` is on.
    preview_gutter: gtk4::DrawingArea,
    preview_line_numbers: Cell<bool>,
    /// The viewport bar in the preview gutter: marks the preview lines
    /// behind what the editor currently shows (`draw_viewport_bar`).
    preview_viewport: Cell<bool>,
    /// Hover hints in the preview (links, checkboxes, images, line picks).
    preview_tooltips: Cell<bool>,
    /// Editor word wrap; overridden off for kinds that need exact line
    /// widths (`DocKind::wrap_lines`), never written back.
    word_wrap: Cell<bool>,
    editor_font: Cell<FontSize>,
    preview_font: Cell<FontSize>,
    /// "Fit preview to width": the preview font (and images) shrink with the
    /// panel so a reading line keeps its full-size words — see `fit_scale`.
    preview_fit: Cell<bool>,
    image_window: Cell<bool>,
    /// The scale the preview font was last applied at.
    preview_scale: Cell<f64>,
    /// Pending debounced re-fit after a width change, if any.
    fit_pending: Cell<Option<glib::SourceId>>,
    /// Runtime override of the editor/preview font-size CSS from load_css.
    font_provider: gtk4::CssProvider,
    show_files: Cell<bool>,
    show_insert: Cell<bool>,
    show_preview: Cell<bool>,
    /// Horizontal layout: main pane on top, insert + preview below.
    horizontal: Cell<bool>,
    /// Paned positions of the other layout, restored when toggling back.
    saved_panes: Cell<Option<(i32, i32, i32)>>,
    /// The document's file as last read or written by us (`text_file`).
    /// `None` for an unsaved document, or when the stat failed.
    disk_stamp: Cell<Option<doc::DiskStamp>>,
    /// A disk check is on a worker thread; on a hung mount further focus
    /// changes must not pile up more of them.
    disk_checking: Cell<bool>,
}

fn apply_color_scheme(scheme: ColorScheme) {
    adw::StyleManager::default().set_color_scheme(match scheme {
        ColorScheme::System => adw::ColorScheme::Default,
        ColorScheme::Light => adw::ColorScheme::ForceLight,
        ColorScheme::Dark => adw::ColorScheme::ForceDark,
    });
}

/// Switch GTK ≥ 4.16 from its "automatic" font rendering to "manual" (the
/// desktop's own hinting settings, as GTK 4.14 always did). Automatic mode
/// clips the top row off flat-topped glyphs (P, U, T, F…) at some sizes — the
/// preview's Large 11.5pt monospace, 10.125pt sans, and more in a sweep
/// (`dev/clip/`) — and no size rule avoids it, since which sizes break depends
/// on the font. Manual mode rendered every size from 5 to 20pt cleanly.
/// The property doesn't exist on 4.14, hence the lookup.
/// The app's own symbolic icons, compiled into the binary by build.rs and
/// added to the icon theme so `from_icon_name` finds (and recolours) them.
fn register_icons() {
    static BUNDLE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/bindle.gresource"));
    match gio::Resource::from_data(&glib::Bytes::from_static(BUNDLE)) {
        Ok(resource) => gio::resources_register(&resource),
        Err(e) => eprintln!("bindle: icon resources: {e}"),
    }
    if let Some(display) = gtk4::gdk::Display::default() {
        gtk4::IconTheme::for_display(&display).add_resource_path("/no/oyzmo/Bindle/icons");
    }
}

/// How long `hold_mark_scroll` keeps re-aiming at its line. Long enough
/// for the preview's thumbnails to decode and land, which re-lays out
/// everything above the line.
const HOLD_SCROLL_MAX_US: i64 = 2_000_000;

/// One view's `hold_mark_scroll`: `epoch` moves when a newer scroll or a
/// document load takes over (`cancel`), `live` while a hold still runs.
#[derive(Default)]
struct ScrollHold {
    epoch: Cell<u64>,
    live: Cell<bool>,
}

impl ScrollHold {
    fn cancel(&self) {
        self.epoch.set(self.epoch.get().wrapping_add(1));
        self.live.set(false);
    }
}

/// Scroll `view` so `mark` sits at the top, and keep it there while the
/// fresh layout settles. A queued `scroll_to_mark` places the line using
/// GTK's estimated heights for the lines above it; once those are measured
/// the content above grows while the scroll value stays put, so the view
/// slid back towards the start (a document left at section 117 reopened at
/// section 29). Thumbnails landing later re-render the preview and grow it
/// again. So re-aim on every frame in which the layout's height or the
/// line's own position changed, for `HOLD_SCROLL_MAX_US`. Stops early when
/// `hold` is cancelled (another scroll or document took over) and the
/// moment the user scrolls, types or clicks in any of `touched` (from
/// `watch_user_input`), so it never pulls the view back from under them.
/// `on_end` runs once when it stops, for whatever reason.
fn hold_mark_scroll(
    view: &gtk4::TextView,
    mark: &gtk4::TextMark,
    touched: &[&Rc<Cell<u64>>],
    hold: &Rc<ScrollHold>,
    on_end: impl Fn() + 'static,
) {
    hold.cancel();
    let epoch = hold.epoch.get();
    hold.live.set(true);
    view.scroll_to_mark(mark, 0.0, true, 0.0, 0.0);
    let touched: Vec<_> = touched.iter().map(|t| ((*t).clone(), t.get())).collect();
    let until = glib::monotonic_time() + HOLD_SCROLL_MAX_US;
    let (mark, hold, aimed) = (mark.clone(), hold.clone(), Cell::new((-1.0, i32::MIN)));
    view.add_tick_callback(move |view, _| {
        let adj = view.vadjustment();
        if adj.is_none()
            || mark.is_deleted()
            || hold.epoch.get() != epoch
            || touched.iter().any(|(t, seen)| t.get() != *seen)
            || glib::monotonic_time() > until
        {
            if hold.epoch.get() == epoch {
                hold.live.set(false);
            }
            on_end();
            return glib::ControlFlow::Break;
        }
        let y = view.iter_location(&view.buffer().iter_at_mark(&mark)).y();
        let now = (adj.map_or(0.0, |a| a.upper()), y);
        let (upper, last_y) = aimed.get();
        if (now.0 - upper).abs() > 0.5 || now.1 != last_y {
            aimed.set(now);
            view.scroll_to_mark(&mark, 0.0, true, 0.0, 0.0);
        }
        glib::ControlFlow::Continue
    });
}

/// The display line at the top edge of `view` (start, end): the first one
/// whose bottom is below the edge, so a long wrapped paragraph half
/// scrolled off counts from the line actually showing, not its start. By
/// y, not `iter_at_location`: the view's top-left corner is in the left
/// margin, which GTK reports as not over text (None).
fn top_display_line(view: &gtk4::TextView) -> (gtk4::TextIter, gtk4::TextIter) {
    let top = view.visible_rect().y();
    let (mut iter, _) = view.line_at_y(top);
    loop {
        let rect = view.iter_location(&iter);
        if rect.y() + rect.height() > top {
            break;
        }
        let mut next = iter;
        if !view.forward_display_line(&mut next) || next.line() != iter.line() {
            break;
        }
        iter = next;
    }
    let mut end = iter;
    if !end.ends_line() {
        view.forward_display_line_end(&mut end);
    }
    (iter, end)
}

/// A counter bumped by every scroll, key press, button press or touch that
/// reaches `scroller` (capture phase, so the view's own handlers can't hide
/// it; it observes and never claims an event).
fn watch_user_input(scroller: &gtk4::ScrolledWindow) -> Rc<Cell<u64>> {
    let count = Rc::new(Cell::new(0u64));
    let controller = gtk4::EventControllerLegacy::new();
    controller.set_propagation_phase(gtk4::PropagationPhase::Capture);
    let bump = count.clone();
    controller.connect_event(move |_, event| {
        use gtk4::gdk::EventType;
        if matches!(
            event.event_type(),
            EventType::Scroll | EventType::KeyPress | EventType::ButtonPress | EventType::TouchBegin
        ) {
            bump.set(bump.get().wrapping_add(1));
        }
        glib::Propagation::Proceed
    });
    scroller.add_controller(controller);
    count
}

pub fn fix_font_rendering() {
    if let Some(settings) = gtk4::Settings::default() {
        let manual = settings
            .find_property("gtk-font-rendering")
            .and_then(|pspec| glib::EnumClass::with_type(pspec.value_type()))
            .and_then(|class| class.to_value_by_nick("manual"));
        if let Some(manual) = manual {
            settings.set_property_from_value("gtk-font-rendering", &manual);
        }
    }
}

pub fn load_css() {
    register_icons();
    // Fractional pt sizes on purpose: at integer-pixel sizes (12pt = 16px)
    // GTK's hinted glyph rendering clips the top strokes of T/F glyphs.
    // (Only part of the story — see `fix_font_rendering`.)
    // Env override kept for examples/uishot.rs rendering experiments.
    let editor_size = std::env::var("BINDLE_EDITOR_FONT").unwrap_or_else(|_| "12.5pt".into());
    let css = format!("
        textview.editor-view {{ font-size: {editor_size}; }}
        textview.editor-view, textview.editor-view text {{ background: transparent; }}
        textview.preview-view {{ font-size: 9.5pt; }}
        textview.preview-view, textview.preview-view text {{ background: transparent; }}
        textview.preview-view border {{ background: transparent; }}
        .sidebar-panels {{ background-color: var(--sidebar-bg-color, alpha(currentColor, 0.04)); }}
        .files-freeze {{ min-height: 0; min-width: 0; padding: 2px; }}
        .files-freeze:not(:checked) {{ opacity: 0; }}
        row:hover .files-freeze:not(:checked) {{ opacity: 0.55; }}
        .files-freeze:checked {{ background: none; }}
        .files-header-btn {{ min-height: 0; min-width: 0; padding: 2px 4px; }}
        .files-missing {{ opacity: 0.5; }}
        .files-drop-into {{ background-color: alpha(@accent_bg_color, 0.3); }}
        .files-drop-before {{ box-shadow: inset 0 2px @accent_bg_color; }}
        .files-drop-after {{ box-shadow: inset 0 -2px @accent_bg_color; }}
        .preview-card {{ background-color: var(--view-bg-color, #ffffff); border-radius: 8px; }}
    ");
    let provider = gtk4::CssProvider::new();
    provider.load_from_string(&css);
    if let Some(display) = gdk::Display::default() {
        gtk4::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

/// Present the (single) main window, optionally opening `file` in it.
pub fn present(app: &adw::Application, file: Option<PathBuf>) {
    let state = STATE.with(|s| s.borrow().clone());
    let state = match state {
        Some(state) => state,
        None => {
            let state = App::build(app);
            STATE.with(|s| *s.borrow_mut() = Some(state.clone()));
            if let Some(path) = &file {
                state.preset_view_mode(path);
            }
            state
        }
    };
    state.window.present();
    state.focus_main();
    // Files/CLI can open into a window holding unsaved work — ask first.
    // While a guard dialog is already up, don't stack a second one with its
    // own open continuation; the requests would clobber each other.
    if let Some(path) = file {
        if state.guard_active.get() {
            state.toast("Finish the unsaved changes dialog first");
        } else {
            let s = state.clone();
            state.guard_unsaved(Box::new(move || s.open_path(&path)));
        }
    }
}

impl App {
    fn build(app: &adw::Application) -> Rc<App> {
        let settings = Settings::load();

        // --- Editor (right column) ---
        let buffer = gtk4::TextBuffer::new(None);
        buffer.set_enable_undo(true);
        highlight::setup_tags(&buffer);
        let editor = gtk4::TextView::with_buffer(&buffer);
        editor.set_wrap_mode(gtk4::WrapMode::WordChar);
        editor.set_monospace(true);
        editor.add_css_class("editor-view");
        editor.set_left_margin(24);
        editor.set_right_margin(24);
        editor.set_top_margin(18);
        editor.set_bottom_margin(18);
        editor.set_pixels_above_lines(2);

        // Line-number gutter: numbers one paragraph per buffer line, aligned
        // via the editor's own coordinate mapping so wrap and scroll just work.
        let gutter = gtk4::DrawingArea::new();
        {
            let view = editor.clone();
            gutter.set_draw_func(move |area, cr, width, height| {
                let rect = view.visible_rect();
                let (mut iter, _) = view.line_at_y(rect.y());
                let color = area.color();
                // Lines holding the cursor or a selection get the full
                // foreground color, the rest stay dimmed.
                let buffer = view.buffer();
                let (hl_first, hl_last) = match buffer.selection_bounds() {
                    // A selection ending at a line start (a whole-line pick
                    // from the gutter) does not reach into that line.
                    Some((start, end)) if end.starts_line() && end.line() > start.line() => {
                        (start.line(), end.line() - 1)
                    }
                    Some((start, end)) => (start.line(), end.line()),
                    None => {
                        let line = buffer.iter_at_mark(&buffer.get_insert()).line();
                        (line, line)
                    }
                };
                let above = view.pixels_above_lines();
                loop {
                    let (y, _) = view.line_yrange(&iter);
                    let (_, wy) = view.buffer_to_window_coords(gtk4::TextWindowType::Left, 0, y);
                    if wy > height {
                        break;
                    }
                    let line = iter.line();
                    let alpha = if (hl_first..=hl_last).contains(&line) { 1.0 } else { 0.45 };
                    cr.set_source_rgba(
                        color.red() as f64,
                        color.green() as f64,
                        color.blue() as f64,
                        color.alpha() as f64 * alpha,
                    );
                    let layout = view.create_pango_layout(Some(&(line + 1).to_string()));
                    let (lw, _) = layout.pixel_size();
                    cr.move_to((width - GUTTER_PAD - lw) as f64, (wy + above) as f64);
                    pangocairo::functions::show_layout(cr, &layout);
                    // False also when it lands on an empty last line (a file
                    // ending in a newline) — that line still gets a number.
                    if !iter.forward_line() && iter.line() == line {
                        break;
                    }
                }
            });
        }

        let editor_scroll = gtk4::ScrolledWindow::builder()
            .child(&editor)
            .hexpand(true)
            .vexpand(true)
            .build();
        editor_scroll.set_size_request(320, -1);

        // --- Element list (left top) ---
        let elements = snippet_listbox();
        let elements_scroll = gtk4::ScrolledWindow::builder()
            .child(&elements)
            .vexpand(true)
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .build();
        let (top_panel, _) = section("Insert", Some("Ctrl+Space"), &elements_scroll);

        // --- Files (sidebar top) ---
        let collections = Rc::new(RefCell::new(collections::Tree::load()));
        let files_root = gio::ListStore::new::<glib::BoxedAnyObject>();
        let tree = collections.clone();
        let files_tree = gtk4::TreeListModel::new(files_root.clone(), false, false, move |obj| {
            let Some(FileItem::Folder(id)) = file_item(obj) else { return None };
            let store = gio::ListStore::new::<glib::BoxedAnyObject>();
            if let Some(folder) = tree.borrow().folder(id) {
                for node in collections::display(&folder.children) {
                    store.append(&glib::BoxedAnyObject::new(node_item(node)));
                }
            }
            Some(store.upcast())
        });
        let files_sel = gtk4::SingleSelection::new(Some(files_tree.clone()));
        files_sel.set_autoselect(false);
        files_sel.set_can_unselect(true);
        let files_view =
            gtk4::ListView::new(Some(files_sel.clone()), None::<gtk4::ListItemFactory>);
        files_view.add_css_class("navigation-sidebar");
        let files_scroll = gtk4::ScrolledWindow::builder()
            .child(&files_view)
            .vexpand(true)
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .build();
        let files_empty = gtk4::Label::new(Some("No recent documents"));
        files_empty.add_css_class("dim-label");
        files_empty.set_margin_top(12);
        files_empty.set_valign(gtk4::Align::Start);
        files_empty.set_can_target(false);
        let files_overlay = gtk4::Overlay::new();
        let files_hits = gio::ListStore::new::<glib::BoxedAnyObject>();
        let files_hits_sel = gtk4::SingleSelection::new(Some(files_hits.clone()));
        let files_hits_view =
            gtk4::ListView::new(Some(files_hits_sel.clone()), None::<gtk4::ListItemFactory>);
        files_hits_view.add_css_class("navigation-sidebar");
        let hits_scroll = gtk4::ScrolledWindow::builder()
            .child(&files_hits_view)
            .vexpand(true)
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .build();
        let files_stack = gtk4::Stack::new();
        files_stack.add_named(&files_scroll, Some("tree"));
        files_stack.add_named(&hits_scroll, Some("hits"));
        files_overlay.set_child(Some(&files_stack));
        files_overlay.add_overlay(&files_empty);
        files_overlay.set_vexpand(true);
        let (files_panel, _) = section("Files", None, &files_overlay);
        let new_folder_btn = gtk4::Button::builder()
            .icon_name("folder-new-symbolic")
            .tooltip_text("New Folder")
            .action_name("win.files-new-folder-root")
            .css_classes(["flat", "files-header-btn"])
            .valign(gtk4::Align::Center)
            .build();
        let files_filter_btn = gtk4::ToggleButton::builder()
            .icon_name("system-search-symbolic")
            .tooltip_text("Filter Files (Ctrl+Shift+F)")
            .css_classes(["flat", "files-header-btn"])
            .valign(gtk4::Align::Center)
            .build();
        let files_filter = gtk4::SearchEntry::builder()
            .placeholder_text("Filter files…")
            .margin_start(8)
            .margin_end(8)
            .visible(false)
            .build();
        if let Some(header) = files_panel.first_child().and_downcast::<gtk4::Box>() {
            let buttons = gtk4::Box::new(gtk4::Orientation::Horizontal, 2);
            buttons.set_hexpand(true);
            buttons.set_halign(gtk4::Align::End);
            buttons.set_margin_end(8);
            buttons.append(&files_filter_btn);
            buttons.append(&new_folder_btn);
            header.append(&buttons);
            files_panel.insert_child_after(&files_filter, Some(&header));
        }
        let files_menu = gio::Menu::new();
        let files_popover = gtk4::PopoverMenu::from_model(Some(&files_menu));
        // On the overlay, which both the tree and the filtered list sit in.
        files_popover.set_parent(&files_overlay);
        files_popover.set_has_arrow(false);
        files_popover.set_halign(gtk4::Align::Start);

        // --- Preview (left bottom) ---
        let preview_buffer = gtk4::TextBuffer::new(None);
        preview::setup_tags(&preview_buffer);
        // Find-highlight tags for editor and preview alike. GNOME yellow for
        // every hit, orange for the current one — added last so its
        // background wins where both tags overlap.
        for b in [&buffer, &preview_buffer] {
            let table = b.tag_table();
            table.add(&gtk4::TextTag::builder().name("find-match").background("#f6d32d4d").build());
            table.add(&gtk4::TextTag::builder().name("find-current").background("#ff78008c").build());
        }
        // Mirror of a line-number pick in the editor: translucent sage across
        // the full width of each line, so it reads on either palette and
        // search hits stay visible through it.
        preview_buffer.tag_table().add(
            &gtk4::TextTag::builder()
                .name("line-pick")
                .paragraph_background("#7fa07a59")
                .build(),
        );
        // The line a click beside the text would pick, under the pointer:
        // a fainter shade of the same, so the target shows before the click.
        preview_buffer.tag_table().add(
            &gtk4::TextTag::builder()
                .name("line-hover")
                .paragraph_background("#7fa07a2e")
                .build(),
        );
        let preview: gtk4::TextView = crate::blocks::PreviewView::new(&preview_buffer).upcast();
        preview.set_editable(false);
        preview.set_cursor_visible(false);
        preview.set_wrap_mode(gtk4::WrapMode::WordChar);
        preview.add_css_class("preview-view");
        preview.set_left_margin(crate::blocks::VIEW_MARGIN);
        preview.set_right_margin(crate::blocks::VIEW_MARGIN);
        preview.set_top_margin(10);
        preview.set_bottom_margin(10);
        let preview_scroll = gtk4::ScrolledWindow::builder()
            .child(&preview)
            .vexpand(true)
            .build();
        preview_scroll.add_css_class("preview-card");
        preview_scroll.set_margin_start(8);
        preview_scroll.set_margin_end(8);
        preview_scroll.set_margin_bottom(8);
        let (bottom_panel, bottom_label) = section("Preview", None, &preview_scroll);

        // --- Panes ---
        let lower = gtk4::Paned::new(gtk4::Orientation::Vertical);
        lower.set_start_child(Some(&top_panel));
        lower.set_end_child(Some(&bottom_panel));
        lower.set_shrink_start_child(false);
        lower.set_shrink_end_child(false);
        lower.set_position(settings.vpaned);
        top_panel.set_size_request(-1, 120);
        bottom_panel.set_size_request(-1, 120);
        files_panel.set_size_request(-1, 120);

        let sidebar = gtk4::Paned::new(gtk4::Orientation::Vertical);
        sidebar.set_start_child(Some(&files_panel));
        sidebar.set_end_child(Some(&lower));
        sidebar.set_shrink_start_child(false);
        sidebar.set_shrink_end_child(false);
        // A taller window grows the panels below, not the file list.
        sidebar.set_resize_start_child(false);
        sidebar.set_position(settings.files_paned);
        sidebar.add_css_class("sidebar-panels");

        let hpaned = gtk4::Paned::new(gtk4::Orientation::Horizontal);
        hpaned.set_start_child(Some(&sidebar));
        hpaned.set_end_child(Some(&editor_scroll));
        hpaned.set_shrink_start_child(false);
        hpaned.set_shrink_end_child(false);
        hpaned.set_resize_start_child(false);
        hpaned.set_position(settings.hpaned);
        sidebar.set_size_request(200, -1);

        // --- Header bar ---
        let header = adw::HeaderBar::new();
        let title = adw::WindowTitle::new("Untitled", "");
        header.set_title_widget(Some(&title));

        let new_btn = gtk4::Button::from_icon_name("document-new-symbolic");
        new_btn.set_tooltip_text(Some("New document (Ctrl+N)"));
        new_btn.set_action_name(Some("win.new"));
        let open_btn = gtk4::Button::from_icon_name("document-open-symbolic");
        open_btn.set_tooltip_text(Some("Open… (Ctrl+O)"));
        open_btn.set_action_name(Some("win.open"));
        let save_btn = gtk4::Button::from_icon_name("document-save-symbolic");
        save_btn.set_tooltip_text(Some("Save (Ctrl+S)"));
        save_btn.set_action_name(Some("win.save"));
        header.pack_start(&new_btn);
        header.pack_start(&open_btn);
        header.pack_start(&save_btn);

        let view_btn = gtk4::ToggleButton::new();
        view_btn.set_icon_name("object-flip-horizontal-symbolic");
        view_btn.set_tooltip_text(Some("Swap view/edit mode (Ctrl+E)"));
        view_btn.set_action_name(Some("win.view-mode"));

        // Shows what a click does: arrows in (collapse all) while any
        // section is open, arrows out (expand all) once all are collapsed.
        // Our own icons (data/icons): a bare pan chevron read as a dropdown.
        let fold_btn = gtk4::Button::from_icon_name("bindle-collapse-all-symbolic");
        fold_btn.set_tooltip_text(Some("Collapse all sections"));
        fold_btn.set_action_name(Some("win.fold-all"));
        fold_btn.set_sensitive(false);
        // A gap between the file group (new/open/save) and the view group.
        fold_btn.set_margin_start(12);
        header.pack_start(&fold_btn);
        header.pack_start(&view_btn);

        // Primary menu: sectioned per the GNOME HIG — file operations,
        // view options, opening behavior, then About.
        let menu = gio::Menu::new();

        let file_section = gio::Menu::new();
        // Filled by update_recent_menu; items carry the path as action target.
        let recent_menu = gio::Menu::new();
        file_section.append_submenu(Some("Open _Recent"), &recent_menu);
        file_section.append(Some("Open _Bundle…"), Some("win.open-bundle"));
        file_section.append(Some("Save _As…"), Some("win.save-as"));
        let export_menu = gio::Menu::new();
        export_menu.append(Some("As Text_Pack…"), Some("win.export-pack"));
        export_menu.append(Some("As _HTML…"), Some("win.export-html"));
        export_menu.append(Some("As P_DF…"), Some("win.export-pdf"));
        export_menu.append(Some("As _ODT…"), Some("win.export-odt"));
        file_section.append_submenu(Some("_Export"), &export_menu);
        file_section.append(Some("_Print…"), Some("win.print"));
        menu.append_section(None, &file_section);

        // Copies of the documents flagged in the Files panel ("Back Up This
        // File"), written after every save.
        let backup_section = gio::Menu::new();
        backup_section.append(Some("Backup _Folder…"), Some("win.backup-folder"));
        backup_section.append(Some("Back Up on Sa_ve"), Some("win.backup-on-save"));
        menu.append_section(None, &backup_section);

        // Rarely used tools for the current document, so menu items rather
        // than header buttons. Greyed out (not hidden) when they can't apply:
        // the shift is impossible or the file isn't markdown.
        let headings_section = gio::Menu::new();
        headings_section.append(Some("Raise All _Headings (−#)"), Some("win.headings-raise"));
        headings_section.append(Some("Lower All H_eadings (+#)"), Some("win.headings-lower"));
        headings_section.append(Some("Clean Up _Assets…"), Some("win.clean-assets"));
        let on_save = gio::Menu::new();
        on_save.append(Some("Leave Them"), Some("win.cleanup-on-save::off"));
        on_save.append(Some("Suggest Clean Up"), Some("win.cleanup-on-save::suggest"));
        on_save.append(Some("Move to Trash Automatically"), Some("win.cleanup-on-save::auto"));
        headings_section.append_submenu(Some("Unused Assets on _Save"), &on_save);
        menu.append_section(None, &headings_section);

        let view_section = gio::Menu::new();
        let appearance_menu = gio::Menu::new();
        appearance_menu.append(Some("Follow system"), Some("win.color-scheme::system"));
        appearance_menu.append(Some("Light"), Some("win.color-scheme::light"));
        appearance_menu.append(Some("Dark"), Some("win.color-scheme::dark"));
        let palette_section = gio::Menu::new();
        palette_section.append(Some("Bindle colours"), Some("win.theme::bindle"));
        palette_section.append(Some("System colours"), Some("win.theme::system"));
        appearance_menu.append_section(Some("Palette"), &palette_section);
        view_section.append_submenu(Some("A_ppearance"), &appearance_menu);
        let panels_menu = gio::Menu::new();
        panels_menu.append(Some("Show _Files panel"), Some("win.show-files"));
        panels_menu.append(Some("Show _Insert panel"), Some("win.show-insert"));
        panels_menu.append(Some("Show _Preview panel"), Some("win.show-preview"));
        panels_menu.append(Some("_Horizontal layout"), Some("win.horizontal"));
        view_section.append_submenu(Some("Panel_s"), &panels_menu);
        // Editor and Preview each get their own submenu, so an option says
        // which half of the window it affects by where it lives.
        let editor_menu = gio::Menu::new();
        let font_menu = gio::Menu::new();
        font_menu.append(Some("Small"), Some("win.editor-font::small"));
        font_menu.append(Some("Normal"), Some("win.editor-font::normal"));
        font_menu.append(Some("Large"), Some("win.editor-font::large"));
        font_menu.append(Some("Extra large"), Some("win.editor-font::xlarge"));
        editor_menu.append_section(Some("Font size"), &font_menu);
        let editor_options = gio::Menu::new();
        editor_options.append(Some("Line _numbers"), Some("win.line-numbers"));
        editor_options.append(Some("_Word wrap"), Some("win.word-wrap"));
        editor_options.append(Some("Highlight _keywords"), Some("win.keyword-highlight"));
        editor_menu.append_section(None, &editor_options);
        view_section.append_submenu(Some("E_ditor"), &editor_menu);
        let preview_menu = gio::Menu::new();
        let preview_font_menu = gio::Menu::new();
        preview_font_menu.append(Some("Small"), Some("win.preview-font::small"));
        preview_font_menu.append(Some("Normal"), Some("win.preview-font::normal"));
        preview_font_menu.append(Some("Large"), Some("win.preview-font::large"));
        preview_font_menu.append(Some("Extra large"), Some("win.preview-font::xlarge"));
        preview_font_menu.append(Some("Fit to wi_dth"), Some("win.preview-fit"));
        preview_menu.append_section(Some("Font size"), &preview_font_menu);
        let preview_options = gio::Menu::new();
        preview_options.append(Some("Line _numbers"), Some("win.preview-line-numbers"));
        preview_options.append(Some("Show editor _position"), Some("win.preview-viewport"));
        preview_options.append(Some("_Follow editor"), Some("win.follow-cursor"));
        preview_options.append(Some("Open images in a separate _window"), Some("win.image-window"));
        preview_options.append(Some("Show _tooltips"), Some("win.preview-tooltips"));
        let remote_menu = gio::Menu::new();
        remote_menu.append(Some("Ask per document"), Some("win.remote-images::ask"));
        remote_menu.append(Some("Always load"), Some("win.remote-images::always"));
        remote_menu.append(Some("Never load"), Some("win.remote-images::never"));
        preview_options.append_submenu(Some("_Web images"), &remote_menu);
        preview_menu.append_section(None, &preview_options);
        view_section.append_submenu(Some("Prev_iew"), &preview_menu);
        menu.append_section(None, &view_section);

        let behavior_section = gio::Menu::new();
        behavior_section.append(Some("Open files in _view mode"), Some("win.open-in-view"));
        behavior_section.append(Some("Open _last file at launch"), Some("win.open-last"));
        behavior_section.append(Some("_Remember document state"), Some("win.remember-folds"));
        behavior_section.append(Some("Allow _multiple instances"), Some("win.multiple-instances"));
        menu.append_section(None, &behavior_section);

        let about_section = gio::Menu::new();
        about_section.append(Some("Abou_t Bindle"), Some("win.about"));
        menu.append_section(None, &about_section);
        let menu_btn = gtk4::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .menu_model(&menu)
            .tooltip_text("Main menu")
            .build();
        header.pack_end(&menu_btn);

        // Icon only, to leave the title room; the tooltip names it.
        let insert_btn = gtk4::Button::builder()
            .icon_name("list-add-symbolic")
            .tooltip_text("Insert markdown element at cursor (Ctrl+Space)")
            .build();
        insert_btn.set_action_name(Some("win.insert"));
        header.pack_end(&insert_btn);

        // --- Insert popover (anchored at the text cursor) ---
        let insert_popover = gtk4::Popover::new();
        insert_popover.set_parent(&editor);
        insert_popover.set_position(gtk4::PositionType::Bottom);
        let search = gtk4::SearchEntry::new();
        search.set_placeholder_text(Some("Search elements…"));
        let popover_list = snippet_listbox();
        let popover_scroll = gtk4::ScrolledWindow::builder()
            .child(&popover_list)
            .min_content_height(280)
            .min_content_width(230)
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .build();
        let popover_box = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        popover_box.append(&search);
        popover_box.append(&popover_scroll);
        insert_popover.set_child(Some(&popover_box));

        // --- Find bar (Ctrl+F) ---
        let find_entry = gtk4::SearchEntry::new();
        find_entry.set_placeholder_text(Some("Find in document…"));
        find_entry.set_hexpand(true);
        let prev_btn = gtk4::Button::from_icon_name("go-up-symbolic");
        prev_btn.set_tooltip_text(Some("Previous match (Shift+Enter)"));
        let next_btn = gtk4::Button::from_icon_name("go-down-symbolic");
        next_btn.set_tooltip_text(Some("Next match (Enter)"));
        let find_nav = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        find_nav.add_css_class("linked");
        find_nav.append(&prev_btn);
        find_nav.append(&next_btn);
        let find_count = gtk4::Label::new(None);
        find_count.add_css_class("dim-label");
        find_count.add_css_class("numeric");
        let find_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        find_box.append(&find_entry);
        find_box.append(&find_count);
        find_box.append(&find_nav);
        let search_bar = gtk4::SearchBar::new();
        search_bar.set_child(Some(&find_box));
        search_bar.connect_entry(&find_entry);
        search_bar.set_show_close_button(true);

        // --- Window ---
        let remote_banner = adw::Banner::new("This document references images on the web");
        remote_banner.set_button_label(Some("Load"));
        let disk_banner = adw::Banner::new("");
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&hpaned));
        let toolbar_view = adw::ToolbarView::new();
        toolbar_view.add_top_bar(&header);
        toolbar_view.add_top_bar(&search_bar);
        toolbar_view.add_top_bar(&remote_banner);
        toolbar_view.add_top_bar(&disk_banner);
        toolbar_view.set_content(Some(&toasts));

        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("Bindle")
            .default_width(settings.width)
            .default_height(settings.height)
            .build();
        if settings.maximized {
            window.maximize();
        }
        window.set_content(Some(&toolbar_view));

        // Overrides the load_css editor font size; higher priority so the
        // menu choice wins over the baseline stylesheet.
        let font_provider = gtk4::CssProvider::new();
        // Redefines Adwaita's named colours for the Bindle palette. Sits at
        // APPLICATION priority, above the THEME-priority Adwaita stylesheet
        // whose definitions it replaces, and below font_provider so the two
        // never contend.
        let theme_provider = gtk4::CssProvider::new();
        if let Some(display) = gdk::Display::default() {
            gtk4::style_context_add_provider_for_display(
                &display,
                &theme_provider,
                gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
            gtk4::style_context_add_provider_for_display(
                &display,
                &font_provider,
                gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION + 1,
            );
        }

        let editor_touched = watch_user_input(&editor_scroll);
        let preview_touched = watch_user_input(&preview_scroll);
        let state = Rc::new(App {
            window,
            toasts,
            save_toast: RefCell::new(None),
            cleanup_toast: RefCell::new(None),
            cleanup_seq: Cell::new(0),
            saved_refs: RefCell::new(HashSet::new()),
            cleanup_on_save: Cell::new(CleanupOnSave::from_settings(&settings)),
            title,
            buffer,
            editor,
            preview,
            editor_scroll,
            preview_scroll,
            files_panel,
            files_scroll,
            files_fitted: Cell::new(settings.files_fitted),
            files_view,
            files_root,
            files_tree,
            files_sel,
            files_empty,
            files_filter,
            files_filter_btn,
            files_filtering: Cell::new(false),
            files_shielded: Cell::new(false),
            files_stack,
            files_hits,
            files_hit_paths: RefCell::default(),
            files_hits_sel,
            files_hits_view,
            files_overlay,
            files_menu,
            files_popover,
            files_menu_target: RefCell::new(None),
            files_drag: RefCell::new(None),
            files_reselect: Cell::new(false),
            collections,
            missing_files: RefCell::new(HashSet::new()),
            files_dup_names: RefCell::new(HashSet::new()),
            top_panel,
            bottom_panel,
            bottom_label,
            hpaned,
            sidebar,
            lower,
            insert_popover,
            search,
            search_bar,
            find_entry,
            find_count,
            fold_btn,
            remote_banner,
            disk_banner,
            source: RefCell::new(DocSource::None),
            staged_assets: RefCell::new(HashMap::new()),
            asset_reads: RefCell::new(HashMap::new()),
            asset_gen: Cell::new(0),
            view_seq: Cell::new(0),
            view_loading: RefCell::new(None),
            guard_active: Cell::new(false),
            modified: Cell::new(false),
            loading: Cell::new(false),
            preview_pending: RefCell::new(None),
            preview_map: RefCell::new(preview::SourceMap::default()),
            preview_links: RefCell::new(Vec::new()),
            preview_images: RefCell::new(Vec::new()),
            preview_checkboxes: RefCell::new(Vec::new()),
            preview_sections: RefCell::new(Vec::new()),
            preview_table_rows: RefCell::new(Vec::new()),
            preview_table_lines: RefCell::new(HashMap::new()),
            gutter_digits: RefCell::new(None),
            preview_gutter_digits: RefCell::new(None),
            preview_table_cols: Cell::new(None),
            line_pick: Cell::new(None),
            line_hover: Cell::new(None),
            collapsed: RefCell::new(HashSet::new()),
            doc_state: RefCell::new(settings.doc_state.clone()),
            restore_preview_top: Cell::new(None),
            recent_files: RefCell::new(settings.recent_files.clone()),
            files_order: RefCell::new(settings.recent_files.clone()),
            frozen_files: RefCell::new(settings.frozen_files.clone()),
            backup_folder: RefCell::new(settings.backup_folder.clone()),
            backup_mount: RefCell::new(settings.backup_mount.clone()),
            backup_on_save: Cell::new(settings.backup_on_save),
            backups: RefCell::new(settings.backups.clone()),
            backup_inflight: RefCell::new(HashSet::new()),
            backup_again: RefCell::new(HashSet::new()),
            backup_declined: RefCell::new(HashSet::new()),
            backup_warned: Cell::new(false),
            backup_mount_tried: Cell::new(false),
            backup_clash_warned: RefCell::new(HashSet::new()),
            open_seq: Cell::new(0),
            doc_gen: Cell::new(0),
            edit_seq: Cell::new(0),
            recent_menu,
            remember_folds: Cell::new(settings.remember_folds),
            syncing_cursor: Cell::new(false),
            preview_leads_until: Cell::new(0),
            editor_touched,
            preview_touched,
            editor_hold: Rc::default(),
            preview_hold: Rc::default(),
            remote_policy: Cell::new(RemotePolicy::from_str(&settings.remote_images)),
            doc_allows_remote: Cell::new(false),
            color_scheme: Cell::new(ColorScheme::from_str(&settings.color_scheme)),
            theme: Cell::new(Theme::from_str(&settings.theme)),
            theme_provider,
            view_mode: Cell::new(false),
            open_in_view: Cell::new(settings.open_in_view),
            open_last: Cell::new(settings.open_last),
            multiple_instances: Cell::new(settings.multiple_instances),
            list_base: RefCell::new(ListBase::of(&settings)),
            show_attachment_note: Cell::new(settings.show_attachment_note),
            show_paste_note: Cell::new(settings.show_paste_note),
            follow_cursor: Cell::new(settings.follow_cursor),
            keyword_highlight: Cell::new(settings.keyword_highlight),
            hl_sigs: Rc::new(RefCell::new(Vec::new())),
            gutter,
            line_numbers: Cell::new(settings.line_numbers),
            preview_gutter: gtk4::DrawingArea::new(),
            preview_line_numbers: Cell::new(settings.preview_line_numbers),
            preview_viewport: Cell::new(settings.preview_viewport),
            preview_tooltips: Cell::new(settings.preview_tooltips),
            word_wrap: Cell::new(settings.word_wrap),
            editor_font: Cell::new(FontSize::from_str(&settings.editor_font)),
            preview_font: Cell::new(FontSize::from_str(&settings.preview_font)),
            preview_fit: Cell::new(settings.preview_fit),
            image_window: Cell::new(settings.image_window),
            preview_scale: Cell::new(1.0),
            fit_pending: Cell::new(None),
            font_provider,
            show_files: Cell::new(settings.show_files),
            show_insert: Cell::new(settings.show_insert),
            show_preview: Cell::new(settings.show_preview),
            horizontal: Cell::new(false),
            saved_panes: Cell::new(None),
            disk_stamp: Cell::new(None),
            disk_checking: Cell::new(false),
        });
        state.apply_panels();
        state.apply_fonts();
        state.apply_line_numbers(settings.line_numbers);
        state.apply_preview_gutter();
        state.apply_wrap();
        if settings.horizontal {
            state.apply_horizontal(true);
            // The saved positions are horizontal-layout values; reapply them
            // after the orientation switch.
            state.hpaned.set_position(settings.hpaned);
            state.sidebar.set_position(settings.files_paned);
            state.lower.set_position(settings.vpaned);
        }
        state.fit_files_panel();
        apply_color_scheme(state.color_scheme.get());
        state.apply_theme();
        // Each theme has a light and a dark set, so the palette has to be
        // rebuilt whenever the effective scheme flips — including when the
        // *system* flips it under ColorScheme::System, which no action of
        // ours would otherwise notice.
        let s = state.clone();
        adw::StyleManager::default().connect_dark_notify(move |_| s.apply_theme());

        let s = state.clone();
        prev_btn.connect_clicked(move |_| s.find_next(true));
        let s = state.clone();
        next_btn.connect_clicked(move |_| s.find_next(false));

        state.wire_signals(&elements, &popover_list);
        state.register_actions();
        state.update_recent_menu();
        state.check_missing_files();
        state.retry_pending_backups();

        // Restore the last opened file if enabled. No is_file() probe: it
        // could hang on an unreachable mount; open_path fails with a toast
        // off the main thread instead.
        let last = settings.last_file.filter(|_| settings.open_last);
        match last {
            Some(path) => {
                state.preset_view_mode(&path);
                state.open_path(&path);
            }
            None => state.update_title(),
        }

        state
    }

    fn wire_signals(self: &Rc<Self>, elements: &gtk4::ListBox, popover_list: &gtk4::ListBox) {
        highlight::track_edits(&self.buffer, self.hl_sigs.clone());

        // Editor changes: track modified state and refresh the preview.
        // The gutter updates first — also for programmatic loads.
        let state = self.clone();
        self.buffer.connect_changed(move |_| {
            state.update_gutter();
            if state.loading.get() {
                return;
            }
            state.edit_seq.set(state.edit_seq.get().wrapping_add(1));
            if !state.modified.replace(true) {
                state.update_title();
            }
            state.schedule_preview();
        });

        // Cursor / selection moves shift the gutter's highlighted line.
        let state = self.clone();
        self.buffer.connect_mark_set(move |_, _, mark| {
            if state.line_numbers.get()
                && matches!(mark.name().as_deref(), Some("insert" | "selection_bound"))
            {
                state.gutter.queue_draw();
            }
            // Any selection change other than the pick itself drops the
            // preview's mirror of it.
            if let Some((start, end)) = state.line_pick.get() {
                let same = state
                    .buffer
                    .selection_bounds()
                    .is_some_and(|(s, e)| (s.offset(), e.offset()) == (start, end));
                if !same {
                    state.line_pick.set(None);
                    state.apply_line_pick();
                }
            }
        });

        // Scrolling and size changes move the visible lines under the gutter.
        let adj = self.editor_scroll.vadjustment();
        let state = self.clone();
        adj.connect_value_changed(move |_| {
            if state.line_numbers.get() {
                state.gutter.queue_draw();
            }
            if state.preview_viewport.get() {
                state.preview_gutter.queue_draw();
            }
            state.sync_preview_to_editor();
        });
        let state = self.clone();
        adj.connect_changed(move |_| {
            if state.line_numbers.get() {
                state.gutter.queue_draw();
            }
            if state.preview_viewport.get() {
                state.preview_gutter.queue_draw();
            }
        });

        // Double-click a line number selects that line; Shift+click extends
        // the current selection to cover it as well.
        let click = gtk4::GestureClick::new();
        click.set_button(gdk::BUTTON_PRIMARY);
        let state = self.clone();
        click.connect_pressed(move |gesture, n_press, _, y| {
            let shift = gesture.current_event_state().contains(gdk::ModifierType::SHIFT_MASK);
            if shift || n_press == 2 {
                state.select_gutter_line(y, shift);
                gesture.set_state(gtk4::EventSequenceState::Claimed);
            }
        });
        self.gutter.add_controller(click);

        // The preview gutter: drawn from the source map, so it lives here
        // rather than in `build` with the editor's; same picks as the editor
        // gutter, on the source lines a preview line came from.
        let state = self.clone();
        self.preview_gutter
            .set_draw_func(move |area, cr, width, height| state.draw_preview_gutter(area, cr, width, height));
        let click = gtk4::GestureClick::new();
        click.set_button(gdk::BUTTON_PRIMARY);
        let state = self.clone();
        click.connect_pressed(move |gesture, n_press, _, y| {
            let shift = gesture.current_event_state().contains(gdk::ModifierType::SHIFT_MASK);
            if !(shift || n_press == 2) {
                return;
            }
            gesture.set_state(gtk4::EventSequenceState::Claimed);
            let (_, by) = state.preview.window_to_buffer_coords(gtk4::TextWindowType::Left, 0, y as i32);
            let (mut start, _) = state.preview.line_at_y(by);
            start.set_line_offset(0);
            let mut end = start;
            if !end.ends_line() {
                end.forward_to_line_end();
            }
            if let Some(lines) = state.preview_source_lines(start.offset(), end.offset()) {
                state.pick_from_preview(lines, shift);
            }
        });
        self.preview_gutter.add_controller(click);
        // The viewport bar shows only while the editor is on screen, which
        // view mode and the panel toggles change without scrolling anything.
        for signal in ["map", "unmap"] {
            let gutter = self.preview_gutter.clone();
            self.editor.connect_local(signal, false, move |_| {
                gutter.queue_draw();
                None
            });
        }
        // Resizing the window, the panes or the gutter changes the text
        // area's width, which tables are wrapped to.
        if let Some(adj) = self.preview.hadjustment() {
            let state = self.clone();
            adj.connect_notify_local(Some("page-size"), move |_, _| {
                state.schedule_fit();
                state.refit_tables();
            });
        }
        if let Some(adj) = self.preview.vadjustment() {
            for signal in ["value-changed", "changed"] {
                let gutter = self.preview_gutter.clone();
                adj.connect_local(signal, false, move |_| {
                    gutter.queue_draw();
                    None
                });
            }
        }

        // Sidebar element list inserts on click.
        let state = self.clone();
        elements.connect_row_activated(move |_, row| {
            let snippet = &snippets::all()[row.index() as usize];
            state.insert_snippet(snippet);
        });

        // Popover list inserts and closes the popover.
        let state = self.clone();
        popover_list.connect_row_activated(move |_, row| {
            state.insert_popover.popdown();
            let snippet = &snippets::all()[row.index() as usize];
            state.insert_snippet(snippet);
        });

        // Popover search: filter the list, Enter picks the first match.
        let query: Rc<RefCell<String>> = Rc::new(RefCell::new(String::new()));
        let q = query.clone();
        popover_list.set_filter_func(move |row| {
            snippets::matches(&snippets::all()[row.index() as usize], &q.borrow())
        });
        let list = popover_list.clone();
        let q = query.clone();
        self.search.connect_search_changed(move |entry| {
            *q.borrow_mut() = entry.text().to_string();
            list.invalidate_filter();
        });
        let state = self.clone();
        self.search.connect_activate(move |entry| {
            let text = entry.text();
            if let Some(snippet) = snippets::all().iter().find(|s| snippets::matches(s, &text)) {
                state.insert_popover.popdown();
                state.insert_snippet(snippet);
            }
        });
        let popover = self.insert_popover.clone();
        self.search.connect_stop_search(move |_| popover.popdown());
        let search = self.search.clone();
        self.insert_popover.connect_show(move |_| {
            search.set_text("");
            search.grab_focus();
        });

        // Find bar: search as you type, Enter/Shift+Enter step through
        // matches, Escape closes and returns focus to the main window.
        let state = self.clone();
        self.find_entry.connect_search_changed(move |_| state.find_incremental());
        let state = self.clone();
        self.find_entry.connect_activate(move |_| state.find_next(false));
        let state = self.clone();
        self.find_entry.connect_next_match(move |_| state.find_next(false));
        let state = self.clone();
        self.find_entry.connect_previous_match(move |_| state.find_next(true));
        let state = self.clone();
        self.find_entry.connect_stop_search(move |_| {
            state.search_bar.set_search_mode(false);
        });
        let find_key = gtk4::EventControllerKey::new();
        let state = self.clone();
        find_key.connect_key_pressed(move |_, keyval, _, modifiers| {
            let enter = matches!(keyval, gdk::Key::Return | gdk::Key::KP_Enter);
            if enter && modifiers.contains(gdk::ModifierType::SHIFT_MASK) {
                state.find_next(true);
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        self.find_entry.add_controller(find_key);
        // Covers Escape and the bar's own close button alike.
        let state = self.clone();
        self.search_bar.connect_search_mode_enabled_notify(move |bar| {
            if !bar.is_search_mode() {
                let (buffer, view) = state.find_target();
                // Hand the current match over as a plain selection, ready to
                // type over; the highlight tags go away with the bar.
                if !state.find_entry.text().is_empty() {
                    if let (Some(s), Some(e)) = (buffer.mark("find-start"), buffer.mark("find-end"))
                    {
                        let (start, end) = (buffer.iter_at_mark(&s), buffer.iter_at_mark(&e));
                        if start != end {
                            buffer.select_range(&start, &end);
                        }
                    }
                }
                state.find_clear_highlight();
                view.grab_focus();
            }
        });

        // Smart Enter/Backspace: continue or stop lists and table rows.
        let key = gtk4::EventControllerKey::new();
        key.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let state = self.clone();
        key.connect_key_pressed(move |_, keyval, _, modifiers| {
            if modifiers.intersects(
                gdk::ModifierType::CONTROL_MASK
                    | gdk::ModifierType::ALT_MASK
                    | gdk::ModifierType::SHIFT_MASK,
            ) {
                return glib::Propagation::Proceed;
            }
            if !state.doc_kind().smart_edit() {
                return glib::Propagation::Proceed;
            }
            match keyval {
                gdk::Key::Return | gdk::Key::KP_Enter => state.handle_enter(),
                gdk::Key::BackSpace => state.handle_backspace(),
                _ => glib::Propagation::Proceed,
            }
        });
        self.editor.add_controller(key);

        // Pasting an image (a screenshot) or image files copied in Files
        // stores them with the document, as inserting them would. A
        // clipboard that also offers text keeps the ordinary text paste.
        let state = self.clone();
        self.editor.connect_paste_clipboard(move |view| {
            if !state.doc_kind().is_markdown() {
                return;
            }
            let clipboard = view.clipboard();
            let formats = clipboard.formats();
            if formats.contains_type(gdk::FileList::static_type()) {
                view.stop_signal_emission_by_name("paste-clipboard");
                state.paste_files(clipboard);
            } else if formats.contains_type(gdk::Texture::static_type())
                && !formats.contains_type(String::static_type())
            {
                view.stop_signal_emission_by_name("paste-clipboard");
                state.paste_image(clipboard);
            }
        });

        // Editor cursor movement (clicks, arrow keys, selecting) keeps the
        // preview centered on the same spot, not just typing.
        let state = self.clone();
        self.buffer.connect_cursor_position_notify(move |_| {
            if state.loading.get() || state.syncing_cursor.get() {
                return;
            }
            state.center_preview_on_cursor();
        });

        // Click / word-select in the preview moves the editor cursor there.
        // Deferred to an idle so the preview TextView has already handled the
        // press (double-click word selection in particular). Beside a line
        // instead of on it, a double-click picks that line as the gutter
        // does, and Shift+click extends the pick; a triple-click — GTK's own
        // line selection — picks it from anywhere on the line.
        let click = gtk4::GestureClick::new();
        click.set_button(gdk::BUTTON_PRIMARY);
        // An image opens on *release* of a still click, so a press on it can
        // still start a drag-selection (e.g. to select it for Ctrl+C).
        let image_press: Rc<Cell<Option<(f64, f64)>>> = Rc::new(Cell::new(None));
        let state = self.clone();
        let pending = image_press.clone();
        click.connect_released(move |_, n_press, x, y| {
            let Some((px, py)) = pending.take() else { return };
            if n_press != 1 || (x - px).hypot(y - py) > 4.0 {
                return;
            }
            if let Some((_, dest)) = state.preview_image_hit(x, y) {
                state.view_image(&dest);
            }
        });
        let pending = image_press.clone();
        click.connect_stopped(move |_| pending.set(None));
        let state = self.clone();
        click.connect_pressed(move |gesture, n_press, x, y| {
            image_press.set(None);
            let shift = gesture.current_event_state().contains(gdk::ModifierType::SHIFT_MASK);
            let beside = state.preview_line_beside(x, y);
            let lines = match n_press {
                3 => state.preview_line_at(x, y, false).and_then(|(a, b)| state.preview_source_lines(a, b)),
                2 => beside,
                _ => beside.filter(|_| shift),
            };
            if let Some(lines) = lines {
                let state = state.clone();
                glib::idle_add_local_once(move || state.pick_from_preview(lines, shift));
                return;
            }
            let image = state.preview_image_hit(x, y);
            // Ctrl+click on a link opens it with the system default app — also
            // anywhere on a linked image, not just where GTK counts it as text.
            if gesture.current_event_state().contains(gdk::ModifierType::CONTROL_MASK) && beside.is_none() {
                let offset = image.as_ref().map(|(o, _)| *o).or_else(|| state.preview_offset_at(x, y));
                if let Some(dest) = offset.and_then(|o| state.preview_link_at(o)) {
                    state.open_link(&dest);
                    return;
                }
            }
            // Glyphs act only when hit, not as the nearest character.
            if let Some(offset) = state.preview_offset_at(x, y).filter(|_| beside.is_none()) {
                // A click on a task list checkbox ticks it in the source.
                if let Some(checkbox) = state.preview_checkbox_at(offset) {
                    state.toggle_task(&checkbox);
                    return;
                }
                // A click on a heading's disclosure marker folds its section.
                if let Some(key) = state.preview_fold_at(offset) {
                    state.toggle_fold(key);
                    return;
                }
            }
            // A click on an image opens the full-size original (on release).
            if image.is_some() && n_press == 1 && !shift {
                image_press.set(Some((x, y)));
                return;
            }
            let state = state.clone();
            glib::idle_add_local_once(move || state.sync_editor_to_preview(x, y));
        });
        self.preview.add_controller(click);

        // Right-click on an image: "Copy Image" (one popover, refilled per
        // click, as in the Files panel). On a link: save a copy of the
        // referenced file. An image inside a link gets the menu.
        let image_menu = gio::Menu::new();
        let image_popover = gtk4::PopoverMenu::from_model(Some(&image_menu));
        image_popover.set_parent(&self.preview);
        image_popover.set_has_arrow(false);
        image_popover.set_halign(gtk4::Align::Start);
        let rclick = gtk4::GestureClick::new();
        rclick.set_button(gdk::BUTTON_SECONDARY);
        let state = self.clone();
        rclick.connect_pressed(move |_, _, x, y| {
            if let Some((_, dest)) = state.preview_image_hit(x, y) {
                image_menu.remove_all();
                let item = gio::MenuItem::new(Some("_View Image"), None);
                item.set_action_and_target_value(Some("win.view-image"), Some(&dest.to_variant()));
                image_menu.append_item(&item);
                let item = gio::MenuItem::new(Some("_Copy Image"), None);
                item.set_action_and_target_value(Some("win.copy-image"), Some(&dest.to_variant()));
                image_menu.append_item(&item);
                image_popover.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
                image_popover.popup();
            } else if let Some(dest) = state.preview_offset_at(x, y).and_then(|o| state.preview_link_at(o)) {
                state.save_attachment_dialog(&dest);
            }
        });
        self.preview.add_controller(rclick);

        // Ctrl+C on a preview selection that is just an image copies the
        // image itself; anything else copies text as before.
        let state = self.clone();
        self.preview.connect_copy_clipboard(move |view| {
            if let Some(dest) = state.selected_preview_image() {
                view.stop_signal_emission_by_name("copy-clipboard");
                state.copy_image(&dest);
            }
        });

        // Hand cursor and tooltip while hovering a link or checkbox in the preview.
        let motion = gtk4::EventControllerMotion::new();
        let state = self.clone();
        motion.connect_motion(move |_, x, y| {
            // Each hit is computed once per motion event.
            let image = state.preview_image_hit(x, y);
            let offset = state.preview_offset_at(x, y);
            let beside = if image.is_none() && offset.is_none() {
                let (_, by) = state
                    .preview
                    .window_to_buffer_coords(gtk4::TextWindowType::Widget, x as i32, y as i32);
                state.preview_line_span(by)
            } else {
                None
            };
            if let Some((start, end)) = beside {
                if state.preview_source_lines(start, end).is_some() {
                    // Shaded only where the preview is the main view: in the
                    // side panel the shade just flickers along under the
                    // pointer on its way to the editor.
                    state.set_line_hover(state.view_mode.get().then_some((start, end)));
                    state.preview.set_cursor_from_name(Some("default"));
                    state.set_preview_tip(Some("Triple-click the line to pick it, Shift+click to extend"));
                    return;
                }
            }
            state.set_line_hover(None);
            if let Some(checkbox) = offset.and_then(|o| state.preview_checkbox_at(o)) {
                state.preview.set_cursor_from_name(Some("pointer"));
                state.set_preview_tip(Some(if checkbox.checked {
                    "Click to uncheck"
                } else {
                    "Click to check"
                }));
                return;
            }
            if let Some((image_offset, _)) = image {
                state.preview.set_cursor_from_name(Some("zoom-in"));
                let tip = match state.preview_link_at(image_offset) {
                    Some(dest) => format!("Click to enlarge, Ctrl+click to open {dest}"),
                    None => "Click to enlarge".to_string(),
                };
                state.set_preview_tip(Some(&tip));
                return;
            }
            let link = offset.and_then(|o| state.preview_link_at(o));
            state
                .preview
                .set_cursor_from_name(Some(if link.is_some() { "pointer" } else { "text" }));
            let tip = link.map(|dest| {
                if external_link(&dest) || dest.starts_with('#') {
                    format!("Ctrl+click to open {dest}")
                } else {
                    format!("Ctrl+click to open, right-click to save a copy — {dest}")
                }
            });
            state.set_preview_tip(tip.as_deref());
        });
        let state = self.clone();
        motion.connect_leave(move |_| state.set_line_hover(None));
        self.preview.add_controller(motion);

        // Banner "Load": allow remote images for this document only.
        let state = self.clone();
        self.remote_banner.connect_button_clicked(move |banner| {
            state.doc_allows_remote.set(true);
            banner.set_revealed(false);
            state.render_preview(true);
        });

        // Edits made since the banner appeared still get the usual question.
        let state = self.clone();
        self.disk_banner.connect_button_clicked(move |_| {
            let Some(path) = state.source.borrow().container().map(Path::to_path_buf) else {
                return;
            };
            let s = state.clone();
            state.guard_unsaved(Box::new(move || s.open_path(&path)));
        });
        // Coming back to the window is when a change made elsewhere matters.
        let state = self.clone();
        self.window.connect_is_active_notify(move |window| {
            if window.is_active() {
                state.check_disk_changes();
            }
        });

        // Rows are built per bind (cheap, and every closure then holds the
        // item it was built for); see `bind_files_row`.
        let factory = gtk4::SignalListItemFactory::new();
        let state = self.clone();
        factory.connect_bind(move |_, obj| {
            let Some(li) = obj.downcast_ref::<gtk4::ListItem>() else { return };
            if let Some(row) = li.item().and_downcast::<gtk4::TreeListRow>() {
                state.bind_files_row(li, &row);
            }
        });
        self.files_view.set_factory(Some(&factory));
        // Enter (and double click): open the document. Folders fold by click
        // or by the expander's own keys (+, −).
        let state = self.clone();
        self.files_view.connect_activate(move |_, pos| {
            let item = state.files_tree.item(pos).and_then(|o| file_item(&o));
            if let Some(item @ (FileItem::File(_) | FileItem::Recent(_))) = item {
                state.files_open(&item);
            }
        });
        // Folding a folder can drop the selected row (or reveal the open
        // document inside it): put the highlight back where it belongs.
        let state = self.clone();
        self.files_tree.connect_items_changed(move |_, _, _, _| {
            if state.files_reselect.replace(true) {
                return;
            }
            let s = state.clone();
            glib::idle_add_local_once(move || {
                s.files_reselect.set(false);
                s.select_current_file();
            });
        });
        // Right-click on empty space: "New Folder…" (rows claim their own).
        let click = gtk4::GestureClick::new();
        click.set_button(gdk::BUTTON_SECONDARY);
        let state = self.clone();
        click.connect_pressed(move |_, _, x, y| {
            let (x, y) = state.files_menu_point(&state.files_view, x, y);
            state.files_context_menu(None, x, y);
        });
        self.files_view.add_controller(click);
        self.connect_files_filter();

        // Close: persist layout, confirm if there are unsaved changes.
        let state = self.clone();
        self.window.connect_close_request(move |_| {
            state.remember_position();
            if !state.modified.get() {
                state.backup_before_quit();
            }
            state.persist_settings();
            state.save_collections();
            if state.modified.get() {
                let destroy = state.clone();
                state.guard_unsaved(Box::new(move || {
                    // Settings were written before the dialog; a Save As in
                    // between added a file to the recent list. A save just
                    // started its backup copy, which must finish first.
                    destroy.backup_before_quit();
                    destroy.persist_settings();
                    destroy.window.destroy()
                }));
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
    }

    fn register_actions(self: &Rc<Self>) {
        let actions: [(&str, Box<dyn Fn(&Rc<App>)>); 19] = [
            ("new", Box::new(|s| s.new_file())),
            ("headings-raise", Box::new(|s| s.shift_headings(-1))),
            ("headings-lower", Box::new(|s| s.shift_headings(1))),
            ("find", Box::new(|s| s.show_find())),
            ("files-filter", Box::new(|s| {
                // Pressed again while typing in it: close, as a toggle would.
                let typing = s.files_filter.focus_child().is_some();
                if s.files_filtering.get() && typing {
                    s.close_files_filter(true);
                } else {
                    s.open_files_filter();
                }
            })),
            ("fold-all", Box::new(|s| s.toggle_fold_all())),
            ("open", Box::new(|s| s.open_dialog())),
            ("open-bundle", Box::new(|s| s.open_bundle_dialog())),
            ("save", Box::new(|s| s.save(None))),
            ("save-as", Box::new(|s| s.save_as(None))),
            ("export-pack", Box::new(|s| s.export_pack_dialog())),
            ("export-html", Box::new(|s| s.export_html_dialog())),
            ("export-pdf", Box::new(|s| s.export_pdf_dialog())),
            ("print", Box::new(|s| s.print_dialog())),
            ("export-odt", Box::new(|s| s.export_odt_dialog())),
            ("clean-assets", Box::new(|s| s.clean_assets())),
            ("insert", Box::new(|s| if !s.typing_elsewhere() { s.show_insert_popover() })),
            ("bold", Box::new(|s| if !s.typing_elsewhere() { s.insert_named("Bold") })),
            ("italic", Box::new(|s| if !s.typing_elsewhere() { s.insert_named("Italic") })),
        ];
        for (name, handler) in actions {
            let action = gio::SimpleAction::new(name, None);
            let state = self.clone();
            action.connect_activate(move |_, _| handler(&state));
            self.window.add_action(&action);
        }

        let action = gio::SimpleAction::new("open-recent", Some(glib::VariantTy::BYTE_STRING));
        let state = self.clone();
        action.connect_activate(move |_, param| {
            let Some(path) = param.and_then(variant_path) else {
                return;
            };
            let s = state.clone();
            state.guard_unsaved(Box::new(move || s.open_path(&path)));
        });
        self.window.add_action(&action);

        let action = gio::SimpleAction::new("copy-image", Some(glib::VariantTy::STRING));
        let state = self.clone();
        action.connect_activate(move |_, param| {
            if let Some(dest) = param.and_then(|v| v.str()) {
                state.copy_image(dest);
            }
        });
        self.window.add_action(&action);

        let action = gio::SimpleAction::new("view-image", Some(glib::VariantTy::STRING));
        let state = self.clone();
        action.connect_activate(move |_, param| {
            if let Some(dest) = param.and_then(|v| v.str()) {
                state.view_image(dest);
            }
        });
        self.window.add_action(&action);

        // Show the file selected in the file manager (OpenURI portal, so it
        // works under Flatpak). An unmounted share or a vanished folder fails
        // here, asynchronously, rather than via a stat on the main loop.
        let action = gio::SimpleAction::new("open-location", Some(glib::VariantTy::BYTE_STRING));
        let state = self.clone();
        action.connect_activate(move |_, param| {
            let Some(path) = param.and_then(variant_path) else {
                return;
            };
            let s = state.clone();
            gtk4::FileLauncher::new(Some(&gio::File::for_path(&path))).open_containing_folder(
                Some(&state.window),
                gio::Cancellable::NONE,
                move |res| {
                    if let Err(e) = res {
                        if !e.matches(gtk4::DialogError::Dismissed) {
                            s.toast(&format!("Could not open the folder: {}", e.message()));
                        }
                    }
                },
            );
        });
        self.window.add_action(&action);

        let action = gio::SimpleAction::new("forget-recent", Some(glib::VariantTy::BYTE_STRING));
        let state = self.clone();
        action.connect_activate(move |_, param| {
            let Some(path) = param.and_then(variant_path) else {
                return;
            };
            state.recent_files.borrow_mut().retain(|p| *p != path);
            state.frozen_files.borrow_mut().retain(|p| *p != path);
            state.backups.borrow_mut().retain(|e| e.path != path);
            state.update_recent_menu();
            state.persist_settings();
        });
        self.window.add_action(&action);

        self.register_files_actions();
        self.register_backup_actions();

        let action = gio::SimpleAction::new_stateful("view-mode", None, &false.to_variant());
        let state = self.clone();
        action.connect_activate(move |_, _| {
            // Via set_view_mode, which owns the action state and refuses the
            // switch for kinds with no rendered preview.
            state.set_view_mode(!state.view_mode.get());
            // Capture the new mode in the document's remembered state.
            state.persist_settings();
        });
        self.window.add_action(&action);

        let action = gio::SimpleAction::new_stateful(
            "open-in-view",
            None,
            &self.open_in_view.get().to_variant(),
        );
        let state = self.clone();
        action.connect_activate(move |action, _| {
            let enabled = !state.open_in_view.get();
            action.set_state(&enabled.to_variant());
            state.open_in_view.set(enabled);
            state.persist_settings();
        });
        self.window.add_action(&action);

        let action = gio::SimpleAction::new_stateful(
            "open-last",
            None,
            &self.open_last.get().to_variant(),
        );
        let state = self.clone();
        action.connect_activate(move |action, _| {
            let enabled = !state.open_last.get();
            action.set_state(&enabled.to_variant());
            state.open_last.set(enabled);
            state.persist_settings();
        });
        self.window.add_action(&action);

        let action = gio::SimpleAction::new_stateful(
            "remember-folds",
            None,
            &self.remember_folds.get().to_variant(),
        );
        let state = self.clone();
        action.connect_activate(move |action, _| {
            let enabled = !state.remember_folds.get();
            action.set_state(&enabled.to_variant());
            state.remember_folds.set(enabled);
            // Turning it off forgets everything, not just future state.
            if !enabled {
                state.doc_state.borrow_mut().clear();
            }
            state.persist_settings();
        });
        self.window.add_action(&action);

        let action = gio::SimpleAction::new_stateful(
            "multiple-instances",
            None,
            &self.multiple_instances.get().to_variant(),
        );
        let state = self.clone();
        action.connect_activate(move |action, _| {
            let enabled = !state.multiple_instances.get();
            action.set_state(&enabled.to_variant());
            state.multiple_instances.set(enabled);
            state.persist_settings();
            if enabled {
                state.toast("New launches will open their own window");
            }
        });
        self.window.add_action(&action);

        let action = gio::SimpleAction::new_stateful(
            "follow-cursor",
            None,
            &self.follow_cursor.get().to_variant(),
        );
        let state = self.clone();
        action.connect_activate(move |action, _| {
            let enabled = !state.follow_cursor.get();
            action.set_state(&enabled.to_variant());
            state.follow_cursor.set(enabled);
            state.persist_settings();
        });
        self.window.add_action(&action);

        let action = gio::SimpleAction::new_stateful(
            "keyword-highlight",
            None,
            &self.keyword_highlight.get().to_variant(),
        );
        let state = self.clone();
        action.connect_activate(move |action, _| {
            let enabled = !state.keyword_highlight.get();
            action.set_state(&enabled.to_variant());
            state.keyword_highlight.set(enabled);
            state.persist_settings();
            state.apply_highlight();
        });
        self.window.add_action(&action);

        let action = gio::SimpleAction::new_stateful(
            "line-numbers",
            None,
            &self.line_numbers.get().to_variant(),
        );
        let state = self.clone();
        action.connect_activate(move |action, _| {
            let enabled = !state.line_numbers.get();
            action.set_state(&enabled.to_variant());
            state.line_numbers.set(enabled);
            state.apply_line_numbers(enabled);
            state.persist_settings();
        });
        self.window.add_action(&action);

        let action = gio::SimpleAction::new_stateful(
            "preview-line-numbers",
            None,
            &self.preview_line_numbers.get().to_variant(),
        );
        let state = self.clone();
        action.connect_activate(move |action, _| {
            let enabled = !state.preview_line_numbers.get();
            action.set_state(&enabled.to_variant());
            state.preview_line_numbers.set(enabled);
            state.apply_preview_gutter();
            state.persist_settings();
        });
        self.window.add_action(&action);

        let action = gio::SimpleAction::new_stateful(
            "preview-viewport",
            None,
            &self.preview_viewport.get().to_variant(),
        );
        let state = self.clone();
        action.connect_activate(move |action, _| {
            let enabled = !state.preview_viewport.get();
            action.set_state(&enabled.to_variant());
            state.preview_viewport.set(enabled);
            state.apply_preview_gutter();
            state.persist_settings();
        });
        self.window.add_action(&action);

        let action = gio::SimpleAction::new_stateful(
            "cleanup-on-save",
            Some(glib::VariantTy::STRING),
            &self.cleanup_on_save.get().as_str().to_variant(),
        );
        let state = self.clone();
        action.connect_activate(move |action, parameter| {
            let Some(mode) = parameter.and_then(|p| p.str()).and_then(CleanupOnSave::from_str) else {
                return;
            };
            action.set_state(&mode.as_str().to_variant());
            state.cleanup_on_save.set(mode);
            if mode == CleanupOnSave::Off {
                if let Some((old, _)) = state.cleanup_toast.take() {
                    old.dismiss();
                }
            }
            state.persist_settings();
        });
        self.window.add_action(&action);

        let action = gio::SimpleAction::new_stateful(
            "preview-tooltips",
            None,
            &self.preview_tooltips.get().to_variant(),
        );
        let state = self.clone();
        action.connect_activate(move |action, _| {
            let enabled = !state.preview_tooltips.get();
            action.set_state(&enabled.to_variant());
            state.preview_tooltips.set(enabled);
            if !enabled {
                state.preview.set_tooltip_text(None);
            }
            state.persist_settings();
        });
        self.window.add_action(&action);

        let action = gio::SimpleAction::new_stateful(
            "word-wrap",
            None,
            &self.word_wrap.get().to_variant(),
        );
        let state = self.clone();
        action.connect_activate(move |action, _| {
            let enabled = !state.word_wrap.get();
            action.set_state(&enabled.to_variant());
            state.word_wrap.set(enabled);
            state.apply_wrap();
            state.refit_tables();
            state.persist_settings();
        });
        self.window.add_action(&action);

        let action = gio::SimpleAction::new_stateful(
            "editor-font",
            Some(glib::VariantTy::STRING),
            &self.editor_font.get().as_str().to_variant(),
        );
        let state = self.clone();
        action.connect_activate(move |action, parameter| {
            let Some(choice) = parameter.and_then(|p| p.str().map(str::to_string)) else {
                return;
            };
            action.set_state(&choice.to_variant());
            state.editor_font.set(FontSize::from_str(&choice));
            state.apply_fonts();
            state.persist_settings();
        });
        self.window.add_action(&action);

        let action = gio::SimpleAction::new_stateful(
            "preview-font",
            Some(glib::VariantTy::STRING),
            &self.preview_font.get().as_str().to_variant(),
        );
        let state = self.clone();
        action.connect_activate(move |action, parameter| {
            let Some(choice) = parameter.and_then(|p| p.str().map(str::to_string)) else {
                return;
            };
            action.set_state(&choice.to_variant());
            state.preview_font.set(FontSize::from_str(&choice));
            state.apply_fonts();
            state.persist_settings();
        });
        self.window.add_action(&action);

        let action = gio::SimpleAction::new_stateful(
            "image-window",
            None,
            &self.image_window.get().to_variant(),
        );
        let state = self.clone();
        action.connect_activate(move |action, _| {
            let enabled = !state.image_window.get();
            action.set_state(&enabled.to_variant());
            state.image_window.set(enabled);
            state.persist_settings();
        });
        self.window.add_action(&action);

        let action = gio::SimpleAction::new_stateful(
            "preview-fit",
            None,
            &self.preview_fit.get().to_variant(),
        );
        let state = self.clone();
        action.connect_activate(move |action, _| {
            let enabled = !state.preview_fit.get();
            action.set_state(&enabled.to_variant());
            state.preview_fit.set(enabled);
            state.apply_fonts();
            state.persist_settings();
        });
        self.window.add_action(&action);

        let action = gio::SimpleAction::new_stateful(
            "show-files",
            None,
            &self.show_files.get().to_variant(),
        );
        let state = self.clone();
        action.connect_activate(move |action, _| {
            let shown = !state.show_files.get();
            action.set_state(&shown.to_variant());
            state.show_files.set(shown);
            state.close_files_filter(false);
            state.apply_panels();
            if shown {
                state.fit_files_panel();
                state.scroll_to_current_file();
            }
            state.persist_settings();
        });
        self.window.add_action(&action);

        let action = gio::SimpleAction::new_stateful(
            "show-insert",
            None,
            &self.show_insert.get().to_variant(),
        );
        let state = self.clone();
        action.connect_activate(move |action, _| {
            let shown = !state.show_insert.get();
            action.set_state(&shown.to_variant());
            state.show_insert.set(shown);
            state.apply_panels();
            state.persist_settings();
        });
        self.window.add_action(&action);

        let action = gio::SimpleAction::new_stateful(
            "show-preview",
            None,
            &self.show_preview.get().to_variant(),
        );
        let state = self.clone();
        action.connect_activate(move |action, _| {
            let shown = !state.show_preview.get();
            action.set_state(&shown.to_variant());
            state.show_preview.set(shown);
            state.apply_panels();
            state.persist_settings();
        });
        self.window.add_action(&action);

        let action = gio::SimpleAction::new_stateful(
            "horizontal",
            None,
            &self.horizontal.get().to_variant(),
        );
        let state = self.clone();
        action.connect_activate(move |action, _| {
            let horizontal = !state.horizontal.get();
            action.set_state(&horizontal.to_variant());
            // Remember this layout's divider positions and start the other
            // one with its remembered positions, or sensible defaults.
            let previous =
                (state.hpaned.position(), state.lower.position(), state.sidebar.position());
            state.apply_horizontal(horizontal);
            let (h, insert, files) = state.saved_panes.replace(Some(previous)).unwrap_or(
                if horizontal {
                    // max() guards against an unallocated window (size 0).
                    (
                        (state.window.height() * 3 / 5).max(300),
                        (state.window.width() / 4).max(200),
                        (state.window.width() / 4).max(200),
                    )
                } else {
                    (300, 320, 200)
                },
            );
            state.hpaned.set_position(h);
            state.lower.set_position(insert);
            state.sidebar.set_position(files);
            state.persist_settings();
        });
        self.window.add_action(&action);

        let action = gio::SimpleAction::new_stateful(
            "remote-images",
            Some(glib::VariantTy::STRING),
            &self.remote_policy.get().as_str().to_variant(),
        );
        let state = self.clone();
        action.connect_activate(move |action, parameter| {
            let Some(choice) = parameter.and_then(|p| p.str().map(str::to_string)) else {
                return;
            };
            action.set_state(&choice.to_variant());
            state.remote_policy.set(RemotePolicy::from_str(&choice));
            state.persist_settings();
            state.render_preview(true);
        });
        self.window.add_action(&action);

        let action = gio::SimpleAction::new_stateful(
            "color-scheme",
            Some(glib::VariantTy::STRING),
            &self.color_scheme.get().as_str().to_variant(),
        );
        let state = self.clone();
        action.connect_activate(move |action, parameter| {
            let Some(choice) = parameter.and_then(|p| p.str().map(str::to_string)) else {
                return;
            };
            action.set_state(&choice.to_variant());
            let scheme = ColorScheme::from_str(&choice);
            state.color_scheme.set(scheme);
            apply_color_scheme(scheme);
            // ColorScheme::System may leave `is_dark` exactly where it was, in
            // which case connect_dark_notify never fires — repaint directly
            // rather than relying on it.
            state.apply_theme();
            state.persist_settings();
        });
        self.window.add_action(&action);

        let action = gio::SimpleAction::new_stateful(
            "theme",
            Some(glib::VariantTy::STRING),
            &self.theme.get().as_str().to_variant(),
        );
        let state = self.clone();
        action.connect_activate(move |action, parameter| {
            let Some(choice) = parameter.and_then(|p| p.str().map(str::to_string)) else {
                return;
            };
            action.set_state(&choice.to_variant());
            state.theme.set(Theme::from_str(&choice));
            state.apply_theme();
            state.persist_settings();
        });
        self.window.add_action(&action);

        let action = gio::SimpleAction::new("about", None);
        let window = self.window.clone();
        action.connect_activate(move |_, _| {
            let about = adw::AboutDialog::builder()
                .application_name("Bindle")
                .application_icon("no.oyzmo.Bindle")
                .version(env!("CARGO_PKG_VERSION"))
                // The "What's New" row: every release since the changelog
                // started, from the metainfo that bump.sh writes.
                .release_notes_version(env!("CARGO_PKG_VERSION"))
                .release_notes(crate::changelog::about_markup())
                .comments(
                    "A simple, fast Markdown editor for GNOME. The live \
                     preview is drawn with native GTK widgets instead of a \
                     web view, clicking either side moves the cursor in the \
                     other, and lists and tables keep themselves tidy while \
                     you type.\n\n\
                     Documents can be plain .md files or TextBundle/TextPack \
                     packages carrying their own images and attachments, and \
                     export to HTML or PDF. Bindle also opens plain text, NFO \
                     art, JSON, YAML, TOML, shell scripts and XML with keyword \
                     highlighting.",
                )
                .developer_name("oyzmo")
                .copyright("Made by oyzmo 2026 together with AI")
                .website("https://oyzmo.no/apps")
                .license_type(gtk4::License::Gpl30)
                // The GPL text is what License::Gpl30 renders; the crates
                // compiled in keep their own licences, and both files ship
                // with the app (share/licenses/no.oyzmo.Bindle/).
                .build();
            about.present(Some(&window));
        });
        self.window.add_action(&action);
    }

    /// A text field other than the editor has the keyboard: the find bar, a
    /// dialog's entry. The editing shortcuts are window-wide accelerators, so
    /// without this Ctrl+B typed there inserted **bold text** into the
    /// document hidden behind it. Entries focus an inner `GtkText`.
    fn typing_elsewhere(&self) -> bool {
        gtk4::prelude::GtkWindowExt::focus(&self.window).is_some_and(|w| w.is::<gtk4::Text>())
    }

    // --- Smart editing ---

    /// Text of the cursor's line before and after the cursor, or None when
    /// a selection is active (smart editing then stays out of the way).
    fn line_around_cursor(&self) -> Option<(String, String)> {
        if self.buffer.has_selection() {
            return None;
        }
        let cursor = self.buffer.iter_at_mark(&self.buffer.get_insert());
        let mut line_start = cursor;
        line_start.set_line_offset(0);
        let mut line_end = cursor;
        if !line_end.ends_line() {
            line_end.forward_to_line_end();
        }
        Some((
            self.buffer.text(&line_start, &cursor, false).to_string(),
            self.buffer.text(&cursor, &line_end, false).to_string(),
        ))
    }

    /// Delete everything on the cursor's line before the cursor — or, with
    /// `whole`, the line's entire text (its newline stays).
    fn clear_line(&self, whole: bool) {
        self.buffer.begin_user_action();
        let mut cursor = self.buffer.iter_at_mark(&self.buffer.get_insert());
        let mut line_start = cursor;
        line_start.set_line_offset(0);
        if whole && !cursor.ends_line() {
            cursor.forward_to_line_end();
        }
        self.buffer.delete(&mut line_start, &mut cursor);
        self.buffer.end_user_action();
    }

    fn handle_enter(&self) -> glib::Propagation {
        let Some((before, after)) = self.line_around_cursor() else {
            return glib::Propagation::Proceed;
        };
        match editor::on_enter(&before, &after) {
            editor::EnterAction::None => return glib::Propagation::Proceed,
            editor::EnterAction::Continue(text) => {
                self.buffer.begin_user_action();
                self.buffer.insert_at_cursor(&text);
                self.buffer.end_user_action();
            }
            editor::EnterAction::ContinueTable { text, cursor_back } => {
                self.buffer.begin_user_action();
                self.buffer.insert_at_cursor(&text);
                let mut iter = self.buffer.iter_at_mark(&self.buffer.get_insert());
                iter.backward_chars(cursor_back);
                self.buffer.place_cursor(&iter);
                self.buffer.end_user_action();
            }
            editor::EnterAction::StopEmpty => self.clear_line(false),
            editor::EnterAction::ClearLine => self.clear_line(true),
        }
        self.editor.scroll_mark_onscreen(&self.buffer.get_insert());
        glib::Propagation::Stop
    }

    fn handle_backspace(&self) -> glib::Propagation {
        let Some((before, after)) = self.line_around_cursor() else {
            return glib::Propagation::Proceed;
        };
        match editor::on_backspace(&before, &after) {
            editor::BackspaceAction::None => return glib::Propagation::Proceed,
            editor::BackspaceAction::ClearBefore => self.clear_line(false),
            editor::BackspaceAction::ClearLine => self.clear_line(true),
        }
        glib::Propagation::Stop
    }

    // --- Inserting ---

    fn insert_snippet(self: &Rc<Self>, snippet: &Snippet) {
        match snippet.kind {
            snippets::Kind::ImagePicker => return self.insert_image_dialog(),
            snippets::Kind::WebImage => return self.insert_web_image_dialog(),
            snippets::Kind::LinkFile => return self.link_file_dialog(),
            snippets::Kind::AttachFile => return self.attach_file_dialog(),
            _ => {}
        }
        snippets::apply(&self.buffer, snippet);
        self.editor.grab_focus();
        self.editor.scroll_mark_onscreen(&self.buffer.get_insert());
    }

    fn insert_named(self: &Rc<Self>, label: &str) {
        if let Some(snippet) = snippets::all().iter().find(|s| s.label == label) {
            self.insert_snippet(snippet);
        }
    }

    fn insert_image_dialog(self: &Rc<Self>) {
        let filters = gio::ListStore::new::<gtk4::FileFilter>();
        let images = gtk4::FileFilter::new();
        images.set_name(Some("Images"));
        images.add_pixbuf_formats();
        filters.append(&images);
        let dialog = gtk4::FileDialog::builder()
            .title("Insert Image")
            .filters(&filters)
            .build();
        let state = self.clone();
        dialog.open(Some(&self.window), gio::Cancellable::NONE, move |result| {
            if let Some(path) = state.picked_path(result) {
                state.insert_image_markdown(&path);
            }
        });
    }

    /// Insert `![alt](path)` for the picked file, with the alt text
    /// preselected for editing. Plain documents get a document-relative path;
    /// bundles get the image copied into `assets/`; packs stage the bytes in
    /// memory until the next save.
    fn insert_image_markdown(&self, path: &Path) {
        if let Some((markdown, alt)) = self.image_markdown(path) {
            self.insert_image_reference(&markdown, &alt);
        }
    }

    /// The `![alt](dest)` reference for `path` and its alt text, after
    /// copying or staging the image as the document kind requires; None
    /// (with a toast) when that failed.
    fn image_markdown(&self, path: &Path) -> Option<(String, String)> {
        let alt = markdown_label(
            &path
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "image".to_string()),
        );
        let source = self.source.borrow().clone();
        let dest = match &source {
            DocSource::Bundle { dir, .. } => {
                match bundle::copy_into_assets(path, &dir.join("assets")) {
                    Ok(name) => format!("assets/{name}"),
                    Err(err) => {
                        self.toast(&format!("Could not copy image into bundle: {err}"));
                        return None;
                    }
                }
            }
            DocSource::Pack { info, .. } => self.stage_pack_asset(info, path),
            _ => {
                let target = match source.preview_base() {
                    Some(dir) => relative_to(&dir, path),
                    None => path.to_path_buf(),
                };
                target.display().to_string()
            }
        };
        Some((format!("![{alt}]({})", markdown_dest(&dest)), alt))
    }

    /// Ask for an image URL and insert `![alt](url)`.
    fn insert_web_image_dialog(self: &Rc<Self>) {
        let dialog = adw::AlertDialog::new(
            Some("Insert Web Image"),
            Some("Paste or type the image URL"),
        );
        let entry = gtk4::Entry::new();
        entry.set_placeholder_text(Some("https://example.com/picture.jpg"));
        entry.set_activates_default(true);
        dialog.set_extra_child(Some(&entry));
        dialog.add_responses(&[("cancel", "_Cancel"), ("insert", "_Insert")]);
        dialog.set_response_appearance("insert", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("insert"));
        dialog.set_close_response("cancel");
        let state = self.clone();
        let url_entry = entry.clone();
        dialog.choose(Some(&self.window), gio::Cancellable::NONE, move |response| {
            if response.as_str() == "insert" {
                if let Some((md, alt)) = snippets::web_image_markdown(&url_entry.text()) {
                    state.insert_image_reference(&md, &alt);
                }
            }
        });
        entry.grab_focus();
    }

    /// Insert an image markdown snippet with the alt text preselected.
    fn insert_image_reference(&self, markdown: &str, alt: &str) {
        self.insert_reference(markdown, 2, alt.chars().count() as i32);
    }

    /// Insert markdown at the cursor with the label at [sel_start,
    /// sel_start+sel_len) preselected so typing replaces it.
    fn insert_reference(&self, markdown: &str, sel_start: i32, sel_len: i32) {
        self.buffer.begin_user_action();
        let mut iter = self.buffer.iter_at_mark(&self.buffer.get_insert());
        let offset = iter.offset();
        self.buffer.insert(&mut iter, markdown);
        let start = self.buffer.iter_at_offset(offset + sel_start);
        let end = self.buffer.iter_at_offset(offset + sel_start + sel_len);
        self.buffer.select_range(&start, &end);
        self.buffer.end_user_action();
        self.editor.grab_focus();
        self.editor.scroll_mark_onscreen(&self.buffer.get_insert());
    }

    /// Pick a file and insert `[name](relative path)` — a plain link to the
    /// file where it lives; exports only bundle it if it stays reachable.
    fn link_file_dialog(self: &Rc<Self>) {
        let dialog = gtk4::FileDialog::builder().title("Link File").build();
        let state = self.clone();
        dialog.open(Some(&self.window), gio::Cancellable::NONE, move |result| {
            if let Some(path) = state.picked_path(result) {
                let name = markdown_label(&file_label(&path));
                let target = match state.source.borrow().preview_base() {
                    Some(dir) => relative_to(&dir, &path),
                    None => path.clone(),
                };
                let dest = markdown_dest(&target.display().to_string());
                state.insert_reference(
                    &format!("[{name}]({dest})"),
                    1,
                    name.chars().count() as i32,
                );
            }
        });
    }

    /// Pick a file and make it part of the document: copied into the
    /// bundle's / the document's `assets/` directory (staged in memory for
    /// packs) and inserted as `[name](assets/…)`.
    fn attach_file_dialog(self: &Rc<Self>) {
        let dialog = gtk4::FileDialog::builder().title("Attach File").build();
        let state = self.clone();
        dialog.open(Some(&self.window), gio::Cancellable::NONE, move |result| {
            if let Some(path) = state.picked_path(result) {
                state.attach_file(&path);
            }
        });
    }

    fn attach_file(self: &Rc<Self>, path: &Path) {
        let name = markdown_label(&file_label(&path.to_path_buf()));
        let source = self.source.borrow().clone();
        let assets_dir = match &source {
            DocSource::Bundle { dir, .. } => dir.join("assets"),
            DocSource::Plain(doc) => match doc.parent() {
                Some(dir) => dir.join("assets"),
                None => return self.toast("The document has no folder to attach files in"),
            },
            DocSource::Pack { info, .. } => {
                let dest = self.stage_pack_asset(info, path);
                return self.insert_attachment_link(&name, dest);
            }
            DocSource::None | DocSource::Odt { .. } => {
                return self.toast("Save the document first, then attach files to it");
            }
        };
        // On a worker thread: an attachment can be gigabytes, or sit on a
        // slow share, and the window must not freeze for the copy.
        let state = self.clone();
        let doc = self.doc_gen.get();
        let src = path.to_path_buf();
        glib::spawn_future_local(async move {
            let copied = gio::spawn_blocking(move || bundle::copy_into_assets(&src, &assets_dir)).await;
            if state.doc_gen.get() != doc {
                return state.toast("Attach cancelled — another document was opened");
            }
            match copied {
                Ok(Ok(stored)) => state.insert_attachment_link(&name, format!("assets/{stored}")),
                Ok(Err(err)) => state.toast(&format!("Could not copy the file: {err}")),
                Err(_) => state.toast("Could not copy the file"),
            }
        });
    }

    /// `[name](dest)` with the label preselected. The label stays the file's
    /// own name even when the stored copy had to be renumbered. `name` is
    /// already escaped (`markdown_label`).
    fn insert_attachment_link(&self, name: &str, dest: String) {
        let dest = markdown_dest(&dest);
        self.insert_reference(&format!("[{name}]({dest})"), 1, name.chars().count() as i32);
    }

    /// Stage `file` for the pack's `assets/` and return its `assets/…`
    /// reference. Names already used — by an entry of the pack or by another
    /// staged file — are left alone, since saving would otherwise replace
    /// what other references point at; the same file staged twice keeps its
    /// first name.
    fn stage_pack_asset(&self, info: &bundle::PackInfo, file: &Path) -> String {
        let base = file_label(&file.to_path_buf());
        let asset = bundle::AssetSource::File(file.to_path_buf());
        self.stage_asset(&base, asset, |key| info.entries.contains(&format!("{}{key}", info.prefix)))
    }

    /// Stage `asset` as `assets/<base>` until the next save and return that
    /// reference, renumbered past names another staged asset or `exists`
    /// (the container's own entries) already use.
    fn stage_asset(&self, base: &str, asset: bundle::AssetSource, exists: impl Fn(&str) -> bool) -> String {
        let mut staged = self.staged_assets.borrow_mut();
        let name = bundle::unique_name(base, |candidate| {
            let key = format!("assets/{candidate}");
            match (staged.get(&key), &asset) {
                (Some(bundle::AssetSource::File(p)), bundle::AssetSource::File(file)) => {
                    !bundle::same_file(p, file)
                }
                (Some(_), _) => true,
                (None, _) => exists(&key),
            }
        });
        let key = format!("assets/{name}");
        staged.insert(key.clone(), asset);
        // A reference typed before the asset existed left a failed read.
        self.asset_reads.borrow_mut().remove(&key);
        key
    }

    /// Paste the clipboard's image, read asynchronously (the clipboard may
    /// belong to another process), as a PNG stored with the document.
    fn paste_image(self: &Rc<Self>, clipboard: gdk::Clipboard) {
        let state = self.clone();
        let seq = self.doc_gen.get();
        glib::spawn_future_local(async move {
            let read = clipboard.read_texture_future().await;
            // PNG-encoding a large screenshot takes long enough to notice.
            let png = match read {
                Ok(Some(texture)) => gio::spawn_blocking(move || texture.save_to_png_bytes()).await.ok(),
                Ok(None) => return,
                Err(err) => return state.toast(&format!("Could not paste the image: {err}")),
            };
            if !state.still_open(seq) {
                return;
            }
            match png {
                Some(png) => state.store_pasted_image(&png),
                None => state.toast("Could not paste the image"),
            }
        });
    }

    /// Files copied in a file manager: image files are inserted as images
    /// (as Insert Image would). Anything else pastes the clipboard's text,
    /// which is what the editor would have done.
    fn paste_files(self: &Rc<Self>, clipboard: gdk::Clipboard) {
        let state = self.clone();
        let seq = self.doc_gen.get();
        glib::spawn_future_local(async move {
            let files = clipboard
                .read_value_future(gdk::FileList::static_type(), glib::Priority::DEFAULT)
                .await
                .ok()
                .and_then(|value| value.get::<gdk::FileList>().ok())
                .map(|list| list.files())
                .unwrap_or_default();
            if !state.still_open(seq) {
                return;
            }
            let images: Vec<PathBuf> =
                files.iter().filter_map(|f| f.path()).filter(|p| is_image_file(p)).collect();
            if !images.is_empty() && images.len() < files.len() {
                let skipped = files.len() - images.len();
                state.toast(&format!("Pasted the images; skipped {skipped} file(s) that aren't"));
            }
            if images.is_empty() {
                if let Ok(Some(text)) = clipboard.read_text_future().await {
                    if !state.still_open(seq) {
                        return;
                    }
                    // One undo step, as an ordinary paste is.
                    let editable = state.editor.is_editable();
                    state.buffer.begin_user_action();
                    state.buffer.delete_selection(true, editable);
                    state.buffer.insert_interactive_at_cursor(&text, editable);
                    state.buffer.end_user_action();
                }
                return;
            }
            let refs: Vec<(String, String)> =
                images.iter().filter_map(|path| state.image_markdown(path)).collect();
            if let [(markdown, alt)] = refs.as_slice() {
                return state.paste_reference(markdown, 2, alt.chars().count() as i32);
            }
            let markdown = refs.iter().map(|(md, _)| md.as_str()).collect::<Vec<_>>().join("\n");
            state.paste_reference(&markdown, markdown.chars().count() as i32, 0);
        });
    }

    /// Whether the document a paste started in (`doc_gen` then) is still
    /// the open one. A clipboard read is asynchronous — another process owns
    /// the data — and must not land in a document opened meanwhile.
    fn still_open(&self, seq: u64) -> bool {
        let same = self.doc_gen.get() == seq;
        if !same {
            self.toast("Paste cancelled — another document was opened");
        }
        same
    }

    /// Store pasted PNG bytes where an inserted image of this document goes:
    /// a plain file's or bundle's `assets/` directly; a pack, an imported
    /// .odt or an unsaved document stage them in memory until it is saved
    /// (Save As then writes them out, see `write_to`).
    fn store_pasted_image(self: &Rc<Self>, png: &[u8]) {
        let stamp = glib::DateTime::now_local()
            .and_then(|now| now.format("%Y%m%d-%H%M%S"))
            .map(|s| s.to_string())
            .unwrap_or_else(|_| "image".to_string());
        let source = self.source.borrow().clone();
        // Only a plain file's `assets/` is shared with other documents; a
        // bundle's or pack's belongs to it alone.
        let doc = match &source {
            DocSource::Plain(doc) => Some(doc.as_path()),
            _ => None,
        };
        let name = bundle::pasted_image_name(doc, &stamp);
        let assets_dir = match &source {
            DocSource::Bundle { dir, .. } => dir.join("assets"),
            DocSource::Plain(doc) => match doc.parent() {
                Some(dir) => dir.join("assets"),
                None => return self.toast("The document has no folder to store the image in"),
            },
            DocSource::Pack { info, .. } => {
                let asset = bundle::AssetSource::Bytes(png.to_vec());
                let dest = self.stage_asset(&name, asset, |key| {
                    info.entries.contains(&format!("{}{key}", info.prefix))
                });
                return self.paste_image_reference(&dest);
            }
            DocSource::None | DocSource::Odt { .. } => {
                let dest = self.stage_asset(&name, bundle::AssetSource::Bytes(png.to_vec()), |_| false);
                return self.paste_image_reference(&dest);
            }
        };
        match bundle::write_into_assets(&name, png, &assets_dir) {
            Ok(stored) => {
                self.paste_image_reference(&format!("assets/{stored}"));
                if matches!(source, DocSource::Plain(_)) {
                    self.explain_pasted_image(&[stored]);
                }
            }
            Err(err) => self.toast(&format!("Could not store the image: {err}")),
        }
    }

    /// One-time note after the first image pasted into a plain markdown
    /// file: it went into a file beside the document, which a copy of the
    /// .md alone leaves behind.
    /// Also shown when the first save of a document writes images that were
    /// pasted while it had no file yet (`write_to`).
    fn explain_pasted_image(self: &Rc<Self>, stored: &[String]) {
        self.refresh_notes();
        if !self.show_paste_note.get() || stored.is_empty() {
            return;
        }
        let title = match stored {
            [_] => "Image Saved in the Assets Folder",
            _ => "Images Saved in the Assets Folder",
        };
        let dialog = adw::AlertDialog::new(
            Some(title),
            Some("Keep the assets folder with the document when you move it, or save as TextPack to keep everything in one file."),
        );
        dialog.add_responses(&[("ok", "_OK")]);
        dialog.set_default_response(Some("ok"));
        dialog.set_close_response("ok");
        // Shown once: the setting is cleared as it appears, not on a reply.
        self.show_paste_note.set(false);
        self.persist_settings();
        dialog.present(Some(&self.window));
    }

    // --- Clean Up Assets ---

    /// Find files in the document's `assets/` that nothing refers to (see
    /// `cleanup`) and offer to move the ones the user ticks to the Trash.
    /// The scan runs on a worker thread: the folder may sit on a share.
    fn clean_assets(self: &Rc<Self>) {
        // Unsaved edits would make the buffer and the file disagree about
        // what is used: trashing by the buffer breaks the saved file if the
        // edits are dropped, and a pack is rewritten with its saved text.
        if self.modified.get() {
            return self.toast("Save the document first");
        }
        match self.saved_target() {
            Ok(target) => self.clean_assets_for(target, HashSet::new()),
            Err(why) => self.toast(why),
        }
    }

    /// The document in the window as it stands on disk; call only while it
    /// is saved (not modified).
    fn saved_target(&self) -> Result<CleanupTarget, &'static str> {
        let source = self.source.borrow().clone();
        match source {
            DocSource::None => Err("Save the document first"),
            DocSource::Odt { .. } => Err("An imported document has no assets folder"),
            source => Ok(CleanupTarget {
                source,
                text: self.text().to_string(),
                stamp: self.disk_stamp.get(),
                doc_gen: self.doc_gen.get(),
            }),
        }
    }

    /// File names the document links to, for the save-time suggestion; empty
    /// for non-markdown and past `HIGHLIGHT_MAX_BYTES`, where the parse on
    /// every save would cost more than the suggestion is worth.
    fn asset_refs(&self, text: &str) -> HashSet<String> {
        if self.doc_kind().is_markdown() && text.len() <= HIGHLIGHT_MAX_BYTES {
            cleanup::referenced_names(text)
        } else {
            HashSet::new()
        }
    }

    /// Whether the window currently shows the target's document.
    fn shows_target(&self, target: &CleanupTarget) -> bool {
        self.source.borrow().container() == target.source.container()
    }

    /// Whether `target` is still the document as it was saved, so its scan
    /// result may be acted on: its file on disk is untouched (stat'ed on a
    /// worker thread, it may sit on a share) — and the window doesn't hold
    /// the same loaded document under another path (a Save As since, whose
    /// new file the scan never saw). In the window (also when it was
    /// reopened during that stat): not edited or re-saved since.
    async fn target_unchanged(&self, target: &CleanupTarget) -> Result<(), &'static str> {
        if !self.shows_target(target) && self.doc_gen.get() == target.doc_gen {
            return Err("Clean Up stopped — the document was saved elsewhere");
        }
        // The disk, even for the open document: another program may have
        // rewritten it (linking a file again) without Bindle noticing yet,
        // and the window's own stamp is from before that.
        let Some(file) = target.source.text_file() else { return Err("Clean Up stopped") };
        let now = gio::spawn_blocking(move || doc::disk_stamp(&file)).await.ok().flatten();
        if now.is_none() || now != target.stamp {
            return Err("Clean Up stopped — the document changed on disk");
        }
        if !self.shows_target(target) {
            return Ok(());
        }
        if self.modified.get() {
            return Err("Clean Up stopped — save the document first");
        }
        if self.disk_stamp.get() != target.stamp {
            return Err("Clean Up stopped — the document changed");
        }
        Ok(())
    }

    /// Clean Up Assets for `target`, with the files named in `preselect`
    /// (file names) ticked instead of the usual defaults — what the
    /// save-time suggestion found.
    fn clean_assets_for(self: &Rc<Self>, target: CleanupTarget, preselect: HashSet<String>) {
        let plain = matches!(target.source, DocSource::Plain(_));
        let scan = cleanup_scan(&target, true);
        let state = self.clone();
        glib::spawn_future_local(async move {
            let found = gio::spawn_blocking(scan).await;
            if let Err(why) = state.target_unchanged(&target).await {
                return state.toast(why);
            }
            match found {
                Ok(Ok(found)) if found.is_empty() => state.toast(if plain {
                    "No unused pasted images in the assets folder"
                } else {
                    "No unused files in the assets folder"
                }),
                Ok(Ok(found)) => state.clean_assets_dialog(found, target, &preselect),
                Ok(Err(cleanup::ScanError::TooMany)) => {
                    state.toast("Too many files in the document's folder to check safely")
                }
                Err(_) => state.toast("Could not check the assets folder"),
            }
        });
    }

    /// After a save that dropped links to `dropped` (file names): if the
    /// scan agrees some of them are now unused, offer Clean Up Assets with
    /// those ticked. Only a toast — the dialog is what trashes anything.
    /// The target is captured here, so the offer still works after the
    /// window has moved on to another document (save, then open).
    fn suggest_cleanup(self: &Rc<Self>, target: CleanupTarget, dropped: HashSet<String>) {
        let scan = cleanup_scan(&target, false);
        let seq = self.cleanup_seq.get();
        let state = self.clone();
        glib::spawn_future_local(async move {
            let Ok(Ok(found)) = gio::spawn_blocking(scan).await else { return };
            // Switched off, or a newer save made this target stale.
            let mode = state.cleanup_on_save.get();
            if mode == CleanupOnSave::Off || state.cleanup_seq.get() != seq {
                return;
            }
            let unused: HashSet<String> = found
                .iter()
                .map(|(c, _)| c.rel.rsplit('/').next().unwrap_or(&c.rel).to_string())
                .filter(|name| dropped.contains(name))
                .collect();
            if unused.is_empty() {
                return;
            }
            // Automatic: trash exactly what the suggestion would tick —
            // files this save dropped that the scan confirms nothing uses —
            // after the same re-checks as the dialog's Move to Trash. If the
            // document moved on meanwhile (edited, rewritten), fall back to
            // offering it, since the next save won't see these drops again.
            if mode == CleanupOnSave::Auto {
                let rels: Vec<String> = found
                    .iter()
                    .map(|(c, _)| c.rel.clone())
                    .filter(|rel| unused.contains(rel.rsplit('/').next().unwrap_or(rel)))
                    .collect();
                if state.target_unchanged(&target).await.is_ok() {
                    return state.trash_assets(&target, rels);
                }
            }
            let what = match (unused.len(), unused.iter().all(|n| cleanup::is_image_name(n))) {
                (1, true) => "1 image".to_string(),
                (1, false) => "1 file".to_string(),
                (n, true) => format!("{n} images"),
                (n, false) => format!("{n} files"),
            };
            let name = target
                .source
                .container()
                .and_then(Path::file_name)
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if let Some((old, _)) = state.cleanup_toast.take() {
                old.dismiss();
            }
            let toast = adw::Toast::new(&format!("{what} no longer used in {name}"));
            let container = target.source.container().map(Path::to_path_buf);
            toast.set_use_markup(false);
            toast.set_button_label(Some("Clean Up…"));
            let weak = Rc::downgrade(&state);
            toast.connect_button_clicked(move |_| {
                if let Some(state) = weak.upgrade() {
                    state.clean_assets_for(target.clone(), unused.clone());
                }
            });
            state.toasts.add_toast(toast.clone());
            state.cleanup_toast.replace(Some((toast, container)));
        });
    }

    fn clean_assets_dialog(
        self: &Rc<Self>,
        found: Vec<(cleanup::Candidate, Option<preview::Thumb>)>,
        target: CleanupTarget,
        preselect: &HashSet<String>,
    ) {
        let plain = matches!(target.source, DocSource::Plain(_));
        let pack = matches!(target.source, DocSource::Pack { .. });
        let (title, body) = if plain {
            (
                "Remove Unused Images?",
                "These pasted images are not used by this document or by any other document in \
                 its folder.\n\nTicked images go to the Trash, so you can get them back.",
            )
        } else if pack {
            (
                "Remove Unused Files?",
                "The document no longer uses these files, but the pack still carries them.\n\n\
                 Ticked files are taken out and put in the Trash, so you can get them back.",
            )
        } else {
            (
                "Remove Unused Files?",
                "The document no longer uses these files in its assets folder.\n\n\
                 Ticked files go to the Trash, so you can get them back.",
            )
        };
        let dialog = adw::AlertDialog::new(Some(title), Some(body));
        let list = gtk4::ListBox::new();
        list.add_css_class("boxed-list");
        list.set_selection_mode(gtk4::SelectionMode::None);
        let mut checks = Vec::new();
        for (candidate, thumb) in &found {
            let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
            row.set_margin_top(6);
            row.set_margin_bottom(6);
            row.set_margin_start(8);
            row.set_margin_end(8);
            // A shared folder's files may belong to something Bindle can't
            // see, so there nothing is ticked until the user says so. From
            // the save-time suggestion, exactly the files that save dropped.
            let check = gtk4::CheckButton::new();
            let file_name = candidate.rel.rsplit('/').next().unwrap_or(&candidate.rel);
            check.set_active(if preselect.is_empty() { !plain } else { preselect.contains(file_name) });
            row.append(&check);
            let icon = match thumb {
                Some(thumb) => gtk4::Image::from_paintable(Some(&thumb.texture())),
                None => gtk4::Image::from_icon_name("text-x-generic-symbolic"),
            };
            icon.set_pixel_size(40);
            row.append(&icon);
            let name = candidate.rel.strip_prefix("assets/").unwrap_or(&candidate.rel);
            let text = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
            text.set_valign(gtk4::Align::Center);
            text.set_hexpand(true);
            let label = gtk4::Label::new(Some(name));
            label.set_xalign(0.0);
            label.set_wrap(true);
            label.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
            label.set_tooltip_text(Some(&candidate.rel));
            text.append(&label);
            if let Some(size) = candidate.size {
                let size = gtk4::Label::new(Some(&glib::format_size(size)));
                size.set_xalign(0.0);
                size.add_css_class("dim-label");
                size.add_css_class("caption");
                text.append(&size);
            }
            row.append(&text);
            list.append(&row);
            checks.push(check);
        }
        let scroller = gtk4::ScrolledWindow::new();
        scroller.set_hscrollbar_policy(gtk4::PolicyType::Never);
        scroller.set_propagate_natural_height(true);
        scroller.set_max_content_height(320);
        scroller.set_child(Some(&list));
        let extra = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        let select_all = gtk4::CheckButton::with_label("Select All");
        select_all.set_margin_start(8);
        if checks.len() > 1 {
            extra.append(&select_all);
        }
        extra.append(&scroller);
        dialog.set_extra_child(Some(&extra));
        dialog.add_responses(&[("cancel", "_Cancel"), ("trash", "Move to _Trash")]);
        dialog.set_response_appearance("trash", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        let any = |checks: &[gtk4::CheckButton]| checks.iter().any(|c| c.is_active());
        // Select All mirrors the rows: ticked when all are, mixed when some.
        let sync_all = |all: &gtk4::CheckButton, checks: &[gtk4::CheckButton]| {
            let on = checks.iter().filter(|c| c.is_active()).count();
            all.set_inconsistent(on > 0 && on < checks.len());
            all.set_active(on == checks.len());
        };
        dialog.set_response_enabled("trash", any(&checks));
        sync_all(&select_all, &checks);
        let checks = Rc::new(checks);
        // Set while Select All writes the rows, so their handlers don't
        // write it back halfway through.
        let bulk = Rc::new(Cell::new(false));
        for check in checks.iter() {
            let d = dialog.clone();
            let all = checks.clone();
            let select_all = select_all.clone();
            let bulk = bulk.clone();
            check.connect_toggled(move |_| {
                d.set_response_enabled("trash", any(&all));
                if !bulk.get() {
                    bulk.set(true);
                    sync_all(&select_all, &all);
                    bulk.set(false);
                }
            });
        }
        {
            let checks = checks.clone();
            select_all.connect_toggled(move |all| {
                if bulk.get() {
                    return;
                }
                bulk.set(true);
                let on = all.is_active();
                all.set_inconsistent(false);
                for check in checks.iter() {
                    check.set_active(on);
                }
                bulk.set(false);
            });
        }
        // Another document's dialog: say whose files these are.
        if !self.shows_target(&target) {
            if let Some(name) = target.source.container().and_then(Path::file_name) {
                dialog.set_body(&format!("{}\n\n{body}", name.to_string_lossy()));
            }
        }
        let state = self.clone();
        dialog.choose(Some(&self.window), gio::Cancellable::NONE, move |response| {
            if response.as_str() != "trash" {
                return;
            }
            let picked: Vec<String> = found
                .iter()
                .zip(checks.iter())
                .filter(|(_, c)| c.is_active())
                .map(|((candidate, _), _)| candidate.rel.clone())
                .collect();
            glib::spawn_future_local(async move {
                if let Err(why) = state.target_unchanged(&target).await {
                    return state.toast(why);
                }
                let picked = match target.source.clone() {
                    // A plain file's assets/ is shared with its folder:
                    // check it again now, since another document there (a
                    // Save As copy, say) may have started using one since
                    // the scan. Bundles and packs own their files.
                    DocSource::Plain(doc) => {
                        let text = target.text.clone();
                        let rescan = gio::spawn_blocking(move || cleanup::plain_unused(&doc, &text)).await;
                        let Ok(Ok(unused)) = rescan else {
                            return state.toast("Clean Up stopped — could not check the folder again");
                        };
                        let (keep, gone): (Vec<String>, Vec<String>) =
                            picked.into_iter().partition(|rel| unused.iter().any(|c| &c.rel == rel));
                        match gone.len() {
                            0 => {}
                            1 => state.toast("Kept 1 image — another document uses it now"),
                            n => state.toast(&format!("Kept {n} images — other documents use them now")),
                        }
                        keep
                    }
                    _ => picked,
                };
                if !picked.is_empty() {
                    state.trash_assets(&target, picked);
                }
            });
        });
    }

    /// Move `rels` (relative to the document's container) to the Trash. A
    /// pack's entries are written out under the cache folder first and
    /// trashed from there, then the pack is rewritten without them, so they
    /// can be restored like any other file.
    fn trash_assets(self: &Rc<Self>, target: &CleanupTarget, rels: Vec<String>) {
        // Window-side follow-up (undo, preview, pack entries) only when the
        // window still shows that document.
        let current = self.shows_target(target);
        match target.source.clone() {
            DocSource::Plain(doc) => {
                let folder = doc.parent().map(Path::to_path_buf).unwrap_or_default();
                self.trash_files(rels.iter().map(|r| folder.join(r)).collect(), current);
            }
            DocSource::Bundle { dir, .. } => {
                self.trash_files(rels.iter().map(|r| dir.join(r)).collect(), current)
            }
            DocSource::Pack { path, info } => {
                let stamp = glib::DateTime::now_local()
                    .and_then(|now| now.format("%Y%m%d-%H%M%S"))
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                let out = glib::user_cache_dir().join("bindle").join("removed-assets").join(stamp);
                let mut moved = Vec::new();
                for rel in &rels {
                    let result = (|| -> std::io::Result<()> {
                        let bytes = bundle::read_asset(&path, &info, rel, u64::MAX)
                            .ok_or_else(|| std::io::Error::other("could not read it from the pack"))?;
                        let name = rel.rsplit('/').next().unwrap_or(rel);
                        fs::create_dir_all(&out)?;
                        let file = out.join(bundle::unique_name(name, |c| out.join(c).exists()));
                        fs::write(&file, bytes)?;
                        gio::File::for_path(&file).trash(gio::Cancellable::NONE).map_err(std::io::Error::other)
                    })();
                    match result {
                        Ok(()) => moved.push(rel.clone()),
                        Err(err) => self.toast(&format!("Could not move {rel} to the Trash: {err}")),
                    }
                }
                let _ = fs::remove_dir(&out);
                if moved.is_empty() {
                    return;
                }
                // Our own rewrite must not raise the changed-on-disk banner,
                // but one that was already due (another program wrote the
                // pack) must stay due.
                let ours = target.stamp == doc::disk_stamp(&path);
                match bundle::remove_from_pack(&path, &info, &moved) {
                    Ok(entries) => {
                        if current {
                            if let DocSource::Pack { info, .. } = &mut *self.source.borrow_mut() {
                                info.entries = std::sync::Arc::new(entries);
                            }
                            if ours {
                                self.restamp();
                            }
                            self.forget_asset_reads();
                            self.render_preview(true);
                            self.forget_undo();
                        }
                        self.toast(&moved_message(moved.len()));
                    }
                    Err(err) => self.toast(&format!("Could not rewrite the pack: {err}")),
                }
            }
            DocSource::None | DocSource::Odt { .. } => {}
        }
    }

    fn trash_files(self: &Rc<Self>, files: Vec<PathBuf>, current: bool) {
        let state = self.clone();
        let seq = current.then(|| self.doc_gen.get());
        glib::spawn_future_local(async move {
            let mut moved = 0;
            for path in files {
                match gio::File::for_path(&path).trash_future(glib::Priority::DEFAULT).await {
                    Ok(()) => moved += 1,
                    Err(err) => {
                        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        state.toast(&format!("Could not move {name} to the Trash: {err}"));
                    }
                }
            }
            if moved > 0 {
                // Another document's load has cleared the history already.
                if seq == Some(state.doc_gen.get()) {
                    state.forget_undo();
                }
                state.toast(&moved_message(moved));
            }
        });
    }

    /// Drop the editor's undo history after Clean Up trashed files: undoing
    /// past it could bring back a reference to a file that is now in the
    /// Trash (or gone from the pack). Toggling undo clears GTK's history and
    /// changes no text, so the modified state is untouched.
    fn forget_undo(&self) {
        self.buffer.set_enable_undo(false);
        self.buffer.set_enable_undo(true);
    }

    fn paste_image_reference(&self, dest: &str) {
        let alt = "image";
        let markdown = format!("![{alt}]({})", markdown_dest(dest));
        self.paste_reference(&markdown, 2, alt.len() as i32);
    }

    /// `insert_reference` replacing the selection, as a paste does — one
    /// undo step for both.
    fn paste_reference(&self, markdown: &str, sel_start: i32, sel_len: i32) {
        self.buffer.begin_user_action();
        self.buffer.delete_selection(true, self.editor.is_editable());
        self.insert_reference(markdown, sel_start, sel_len);
        self.buffer.end_user_action();
    }

    fn show_insert_popover(&self) {
        let iter = self.buffer.iter_at_mark(&self.buffer.get_insert());
        let loc = self.editor.iter_location(&iter);
        let (x, y) = self
            .editor
            .buffer_to_window_coords(gtk4::TextWindowType::Widget, loc.x(), loc.y());
        self.insert_popover.set_pointing_to(Some(&gdk::Rectangle::new(
            x,
            y,
            loc.width().max(2),
            loc.height().max(2),
        )));
        self.insert_popover.popup();
    }

    // --- Find ---

    fn show_find(&self) {
        self.search_bar.set_search_mode(true);
        // Reopening keeps the previous query selected so typing replaces it.
        self.find_entry.grab_focus();
    }

    /// Find operates on whatever occupies the main window: the preview in
    /// view mode, the editor otherwise.
    fn find_target(&self) -> (gtk4::TextBuffer, gtk4::TextView) {
        if self.view_mode.get() {
            (self.preview.buffer(), self.preview.clone())
        } else {
            (self.buffer.clone(), self.editor.clone())
        }
    }

    /// Select the first match at or after the current selection start, so
    /// typing more of a word keeps the same match. Wraps around.
    fn find_incremental(&self) {
        let query = self.find_entry.text();
        if query.is_empty() {
            self.find_entry.remove_css_class("error");
            self.find_clear_highlight();
            return;
        }
        let (buffer, _) = self.find_target();
        // find_select parks the cursor at the current match start, so typing
        // more of a word keeps the same match while it still fits.
        let from = buffer.iter_at_mark(&buffer.get_insert());
        self.find_select(&query, from, false);
    }

    /// Step to the match after (or before) the current one. Wraps around.
    fn find_next(&self, backward: bool) {
        let query = self.find_entry.text();
        if query.is_empty() {
            return;
        }
        let (buffer, _) = self.find_target();
        let insert = buffer.iter_at_mark(&buffer.get_insert());
        // Step relative to the current match while the cursor still sits on
        // it (find_select parks it at the match start); a cursor the user
        // moved elsewhere wins.
        let from = match (buffer.mark("find-start"), buffer.mark("find-end")) {
            (Some(s), Some(e)) if buffer.iter_at_mark(&s) == insert => {
                if backward {
                    insert
                } else {
                    buffer.iter_at_mark(&e)
                }
            }
            _ => insert,
        };
        self.find_select(&query, from, backward);
    }

    /// Case-insensitive search: highlights every match, marks the current
    /// one (first at/after `from`, or before it when backward; wraps around)
    /// in a stronger color, reveals it, parks the cursor at its start and
    /// updates the "current/total" counter. No match: error style on the
    /// entry.
    fn find_select(&self, query: &str, from: gtk4::TextIter, backward: bool) {
        let (buffer, view) = self.find_target();
        self.find_clear_highlight();
        // VISIBLE_ONLY skips text hidden by collapsed preview sections.
        let flags = gtk4::TextSearchFlags::CASE_INSENSITIVE
            | gtk4::TextSearchFlags::TEXT_ONLY
            | gtk4::TextSearchFlags::VISIBLE_ONLY;
        let mut matches: Vec<(i32, i32)> = Vec::new();
        let mut it = buffer.start_iter();
        while let Some((s, e)) = it.forward_search(query, flags, None) {
            matches.push((s.offset(), e.offset()));
            it = e;
        }
        if matches.is_empty() {
            self.find_entry.add_css_class("error");
            self.find_count.set_text("0/0");
            return;
        }
        self.find_entry.remove_css_class("error");
        let from_off = from.offset();
        let current = if backward {
            matches.iter().rposition(|&(s, _)| s < from_off).unwrap_or(matches.len() - 1)
        } else {
            matches.iter().position(|&(s, _)| s >= from_off).unwrap_or(0)
        };
        // Every tag invalidates its line's layout, so a one-letter query in
        // a long document tagged tens of thousands of lines per keystroke.
        // Only the matches around the current one are highlighted; all are
        // counted, and stepping moves the highlighted window along.
        let lo = current.saturating_sub(FIND_TAG_MAX / 2);
        let hi = (lo + FIND_TAG_MAX).min(matches.len());
        for (i, &(s, e)) in matches.iter().enumerate().take(hi).skip(lo) {
            let name = if i == current { "find-current" } else { "find-match" };
            buffer.apply_tag_by_name(name, &buffer.iter_at_offset(s), &buffer.iter_at_offset(e));
        }
        let start = buffer.iter_at_offset(matches[current].0);
        let end = buffer.iter_at_offset(matches[current].1);
        match buffer.mark("find-start") {
            Some(m) => buffer.move_mark(&m, &start),
            None => {
                buffer.create_mark(Some("find-start"), &start, true);
            }
        }
        match buffer.mark("find-end") {
            Some(m) => buffer.move_mark(&m, &end),
            None => {
                buffer.create_mark(Some("find-end"), &end, false);
            }
        }
        buffer.place_cursor(&start);
        if let Some(m) = buffer.mark("find-start") {
            view.scroll_to_mark(&m, 0.0, true, 0.0, 0.5);
        }
        self.find_count.set_text(&format!("{}/{}", current + 1, matches.len()));
    }

    /// Remove find highlights from both buffers and blank the counter.
    fn find_clear_highlight(&self) {
        for buffer in [self.buffer.clone(), self.preview.buffer()] {
            let (start, end) = (buffer.start_iter(), buffer.end_iter());
            buffer.remove_tag_by_name("find-match", &start, &end);
            buffer.remove_tag_by_name("find-current", &start, &end);
        }
        self.find_count.set_text("");
    }

    // --- Preview ---

    fn schedule_preview(self: &Rc<Self>) {
        if let Some(id) = self.preview_pending.borrow_mut().take() {
            id.remove();
        }
        let state = self.clone();
        let id = glib::timeout_add_local_once(Duration::from_millis(150), move || {
            state.preview_pending.borrow_mut().take();
            state.refresh_now();
        });
        *self.preview_pending.borrow_mut() = Some(id);
    }

    /// Run the debounced refresh right away, cancelling the pending one —
    /// for edits made by clicking the preview, which should show at once.
    fn flush_preview(self: &Rc<Self>) {
        if let Some(id) = self.preview_pending.borrow_mut().take() {
            id.remove();
        }
        self.refresh_now();
    }

    /// The refresh behind `schedule_preview`: preview render + incremental highlight.
    fn refresh_now(self: &Rc<Self>) {
        // A panic escaping a GLib callback aborts the whole process, and
        // this runs the heaviest logic on every pause in typing. A bug
        // in it must cost one refresh, not the user's unsaved text. The
        // panic hook in main.rs has already logged it by the time we see it.
        let refreshed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // Nothing to see while the preview panel is hidden;
            // `apply_panels` renders once when it comes back.
            // One copy of the document for both halves.
            let text = self.text();
            if self.preview_visible() {
                self.render_preview_text(true, &text);
            }
            self.apply_highlight_text(&text);
            self.update_heading_actions(&text);
        }));
        if refreshed.is_err() {
            // The baseline may describe tags that were never applied.
            self.reset_highlight();
            thread_local!(static WARNED: Cell<bool> = const { Cell::new(false) });
            if !WARNED.with(|w| w.replace(true)) {
                self.toast("Preview refresh failed — details in Bindle's crash.log");
            }
        }
    }

    /// How many monospace characters fit across the preview's text area —
    /// the width tables are wrapped to. None before the view has a size,
    /// and while "Word wrap" is off: then tables keep their natural width
    /// and the preview scrolls sideways.
    fn preview_table_cols(&self) -> Option<usize> {
        if !self.word_wrap.get() {
            return None;
        }
        let width = self.preview.visible_rect().width()
            - self.preview.left_margin()
            - self.preview.right_margin();
        if width <= 0 {
            return None;
        }
        // Measure a run of the table font itself (bold, like the header)
        // rather than trusting the font metrics' approximate width.
        const RUN: i32 = 40;
        let layout = self.preview.create_pango_layout(Some(&"0".repeat(RUN as usize)));
        let mut font = layout.context().font_description()?;
        font.set_family("monospace");
        font.set_weight(gtk4::pango::Weight::Bold);
        layout.set_font_description(Some(&font));
        let run = layout.pixel_size().0;
        if run <= 0 {
            return None;
        }
        Some((width * RUN / run).max(1) as usize - 1)
    }

    /// Re-fit tables after the preview's width or font changed. Skipped
    /// when nothing on screen is a table; the next render fits anyway.
    fn refit_tables(self: &Rc<Self>) {
        if self.preview_visible()
            && !self.preview_table_rows.borrow().is_empty()
            && self.preview_table_cols() != self.preview_table_cols.get()
        {
            self.schedule_preview();
        }
    }

    /// Run `read` on a worker thread, decode its bytes to a thumbnail there
    /// and keep that for the preview loader under `rel`, re-rendering once they are in. A failed read is
    /// remembered too, so a missing image isn't retried (and the preview
    /// re-rendered) on every keystroke.
    fn read_asset_async(
        self: &Rc<Self>,
        rel: &str,
        read: Box<dyn FnOnce() -> Option<Vec<u8>> + Send>,
    ) {
        self.asset_reads.borrow_mut().insert(rel.to_string(), AssetRead::Pending);
        let generation = self.asset_gen.get();
        let weak = Rc::downgrade(self);
        let rel = rel.to_string();
        glib::spawn_future_local(async move {
            // Decoded in the same worker job as the read: a large PNG cannot
            // scale while loading, and a full decode on the main loop froze
            // the window for each image.
            let thumb = gio::spawn_blocking(move || read().and_then(|b| preview::thumbnail_from_bytes(&b)))
                .await
                .ok()
                .flatten();
            let Some(state) = weak.upgrade() else {
                return;
            };
            if state.asset_gen.get() != generation {
                return;
            }
            let found = thumb.is_some();
            let entry = thumb.map_or(AssetRead::Failed, |t| AssetRead::Ready(t.texture()));
            state.asset_reads.borrow_mut().insert(rel, entry);
            if found {
                state.render_preview(true);
            }
        });
    }

    /// Drop the preview's asset bytes (the document changed, or the pack
    /// was rewritten) and orphan any read still in flight.
    fn forget_asset_reads(&self) {
        let reads = std::mem::take(&mut *self.asset_reads.borrow_mut());
        preview::forget_textures(reads.values().filter_map(|read| match read {
            AssetRead::Ready(texture) => Some(texture),
            _ => None,
        }));
        self.asset_gen.set(self.asset_gen.get().wrapping_add(1));
    }

    /// Re-render the preview. `keep_position` restores the scroll position
    /// afterwards; pass false on document load to show the top. The restore
    /// is synchronous (same main-loop iteration, before the next draw) — a
    /// deferred mark scroll visibly scans from the top on long documents
    /// while the fresh layout validates.
    fn render_preview(self: &Rc<Self>, keep_position: bool) {
        self.render_preview_text(keep_position, &self.text());
    }

    /// `render_preview` with the buffer's text already in hand.
    fn render_preview_text(self: &Rc<Self>, keep_position: bool, text: &str) {
        let restore_top = self.restore_preview_top.take().filter(|_| !keep_position);
        let adj = self.preview.vadjustment();
        let restore = match (&adj, keep_position) {
            (Some(adj), true) => adj.value(),
            _ => 0.0,
        };
        let (base, pack_ctx, is_none) = {
            let source = self.source.borrow();
            (source.preview_base(), source.archive(), matches!(*source, DocSource::None))
        };
        // Pack and ODT assets are read lazily out of the zip (staged ones
        // from memory), never extracted to disk. An unsaved document needs
        // the loader too once it holds pasted images, which live only in
        // memory until the first save.
        let pasted = is_none && !self.staged_assets.borrow().is_empty();
        let archive = pack_ctx.as_ref();
        //
        // The loader only ever answers from memory. Anything on disk is read
        // on a worker thread (the pack may sit on a share that hangs) and
        // shows the placeholder until that read re-renders the preview.
        let loader = (archive.is_some() || pasted).then(|| {
            move |rel: &str| {
                match self.asset_reads.borrow().get(rel) {
                    Some(AssetRead::Ready(texture)) => return Some(texture.clone()),
                    Some(AssetRead::Pending | AssetRead::Failed) => return None,
                    None => {}
                }
                let staged = self.staged_assets.borrow().get(rel).cloned();
                let max = bundle::ASSET_MAX_BYTES;
                let read: Box<dyn FnOnce() -> Option<Vec<u8>> + Send> = match (staged, archive) {
                    (Some(bundle::AssetSource::Bytes(bytes)), _) => Box::new(move || Some(bytes)),
                    (Some(bundle::AssetSource::File(file)), _) => {
                        Box::new(move || bundle::read_file_capped(&file, max))
                    }
                    (None, Some((path, info))) => {
                        let (path, info, rel) = (path.clone(), info.clone(), rel.to_string());
                        Box::new(move || bundle::read_asset(&path, &info, &rel, max))
                    }
                    // Nothing else of an unsaved document is relative.
                    (None, None) if Path::new(rel).is_absolute() => {
                        let path = PathBuf::from(rel);
                        Box::new(move || bundle::read_file_capped(&path, max))
                    }
                    (None, None) => return None,
                };
                self.read_asset_async(rel, read);
                None
            }
        });
        let loader_ref: Option<preview::Loader> = loader.as_ref().map(|f| f as preview::Loader);
        let weak = Rc::downgrade(self);
        let refresh: Rc<dyn Fn()> = Rc::new(move || {
            if let Some(state) = weak.upgrade() {
                state.render_preview(true);
            }
        });
        let policy = self.remote_policy.get();
        let allow = self.remote_allowed();
        // Render into a scratch buffer (sharing the tag table) and splice
        // only the differing region into the live one: untouched lines keep
        // their layout, so re-rendering can't make the view blink.
        let live = self.preview.buffer();
        let scratch = gtk4::TextBuffer::new(Some(&live.tag_table()));
        let kind = self.doc_kind();
        let table_cols = self.preview_table_cols();
        self.preview_table_cols.set(table_cols);
        let rendered = if kind.is_markdown() {
            preview::render_fitted(
                &scratch,
                text,
                base.as_deref(),
                allow,
                Some(refresh),
                loader_ref,
                table_cols,
            )
        } else {
            preview::render_plain(&scratch, text, kind.wrap_lines())
        };
        // Collapsed sections: swap the heading's marker glyph to ▸ before
        // the splice (same char count, so section offsets stay valid) and
        // hide the section body on the live buffer afterwards. Hiding by
        // tag keeps the text in place, so source-map and link offsets hold.
        self.collapsed
            .borrow_mut()
            .retain(|key| rendered.sections.iter().any(|s| &s.key == key));
        {
            let collapsed = self.collapsed.borrow();
            for section in &rendered.sections {
                if collapsed.contains(&section.key) {
                    // Keep every tag the ▾ had, not just `dim`: a heading
                    // inside a blockquote also carries `quote`, and the diff
                    // in `splice` compares tags too.
                    let tags = scratch.iter_at_offset(section.marker_start).tags();
                    let tags: Vec<&gtk4::TextTag> = tags.iter().collect();
                    let mut a = scratch.iter_at_offset(section.marker_start);
                    let mut b = scratch.iter_at_offset(section.marker_start + 1);
                    scratch.delete(&mut a, &mut b);
                    let mut a = scratch.iter_at_offset(section.marker_start);
                    scratch.insert_with_tags(&mut a, "▸", &tags);
                }
            }
        }
        // Before the splice, so new block lines are laid out once.
        crate::blocks::layout_block_tags(&self.preview);
        preview::splice(&live, &scratch);
        {
            let (start, end) = live.bounds();
            live.remove_tag_by_name("hidden", &start, &end);
            let collapsed = self.collapsed.borrow();
            let total = live.char_count();
            for (i, section) in rendered.sections.iter().enumerate() {
                if collapsed.contains(&section.key) {
                    // Outline semantics: hide only the section's direct body,
                    // up to the next heading of any level (sections are in
                    // document order) — subheadings stay visible.
                    let body_end = rendered
                        .sections
                        .get(i + 1)
                        .map(|next| next.marker_start)
                        .unwrap_or(section.end)
                        .min(section.end)
                        .min(total);
                    if body_end > section.content_start {
                        live.apply_tag_by_name(
                            "hidden",
                            &live.iter_at_offset(section.content_start),
                            &live.iter_at_offset(body_end),
                        );
                    }
                }
            }
        }
        *self.preview_map.borrow_mut() = rendered.source_map;
        *self.preview_links.borrow_mut() = rendered.links;
        *self.preview_images.borrow_mut() = rendered.images;
        *self.preview_checkboxes.borrow_mut() = rendered.checkboxes;
        *self.preview_sections.borrow_mut() = rendered.sections;
        {
            let mut lines = self.preview_table_lines.borrow_mut();
            lines.clear();
            for row in &rendered.table_rows {
                if let Some(s) = row.source {
                    let line = self.buffer.iter_at_offset(s).line() + row.separator as i32;
                    lines.entry(line).or_insert(row.start);
                }
            }
        }
        *self.preview_table_rows.borrow_mut() = rendered.table_rows;
        // The text under a hover may have moved; the next motion redraws it.
        self.set_line_hover(None);
        // The splice dropped the pick's tag wherever it replaced text.
        if self.line_pick.get().is_some() {
            self.apply_line_pick();
        }
        self.preview_gutter.queue_draw();
        self.update_fold_btn();
        self.remote_banner.set_revealed(
            rendered.saw_remote && policy == RemotePolicy::Ask && !self.doc_allows_remote.get(),
        );
        // The main view leads: in edit mode with "Follow editor" on, the
        // preview takes its place from the restored editor, and a restore
        // of its own would fight that. In view mode it is the other way
        // round, so the editor's restore must not drag the preview along.
        let restore_top = restore_top.filter(|_| self.view_mode.get() || !self.follow_cursor.get());
        // A table row by its recorded row (padded columns defeat the char
        // map), anything else through the map.
        let restore_iter = restore_top
            .and_then(|top| {
                let row = self.preview_table_rows.borrow().iter()
                    .find(|r| r.source == Some(top) && !r.separator)
                    .map(|r| r.start);
                row.or_else(|| self.preview_map.borrow().preview_offset(top))
            })
            .filter(|&offset| offset > 0)
            .map(|offset| live.iter_at_offset(offset));
        if let Some(iter) = restore_iter {
            // A remembered spot in a freshly loaded document: the layout is
            // not validated yet, so this has to be a queued mark scroll.
            if let Some(adj) = &adj {
                adj.set_value(adj.lower());
            }
            let mark = self.preview_scroll_mark(&iter);
            // The preview leads while it settles, and only that long: the
            // first touch in either view ends both.
            let leads = glib::monotonic_time() + HOLD_SCROLL_MAX_US;
            self.preview_leads_until.set(leads);
            let app = Rc::downgrade(self);
            hold_mark_scroll(
                &self.preview,
                &mark,
                &[&self.preview_touched, &self.editor_touched],
                &self.preview_hold,
                move || {
                    if let Some(app) = app.upgrade() {
                        if app.preview_leads_until.get() == leads {
                            app.preview_leads_until.set(0);
                        }
                    }
                },
            );
        } else if self.preview_hold.live.get() {
            // A re-render (a thumbnail landing) while the restore holds:
            // it is already keeping the spot, a value hold would fight it.
        } else if let Some(adj) = adj {
            adj.set_value(restore);
            // Hold the position through the relayout: height revalidation can
            // clamp or shift the value between now and the next few paints,
            // which shows as a one-frame blink. Tick callbacks run right
            // before each paint, so the drawn frames always have the value.
            let frames = Cell::new(0);
            self.preview.add_tick_callback(move |_, _| {
                adj.set_value(restore);
                frames.set(frames.get() + 1);
                if frames.get() < 3 { glib::ControlFlow::Continue } else { glib::ControlFlow::Break }
            });
        }
    }

    /// Icon and sensitivity of the collapse/expand-all header button:
    /// expand-all when every section is collapsed, collapse-all otherwise;
    /// insensitive when the document has no sections.
    fn update_fold_btn(&self) {
        let sections = self.preview_sections.borrow();
        let collapsed = self.collapsed.borrow();
        let all = !sections.is_empty() && sections.iter().all(|s| collapsed.contains(&s.key));
        let (icon, tip) = if all {
            ("bindle-expand-all-symbolic", "Expand all sections")
        } else {
            ("bindle-collapse-all-symbolic", "Collapse all sections")
        };
        self.fold_btn.set_icon_name(icon);
        self.fold_btn.set_tooltip_text(Some(tip));
        self.fold_btn.set_sensitive(!sections.is_empty());
    }

    /// The (single) mark used for programmatic preview scrolling.
    fn preview_scroll_mark(&self, iter: &gtk4::TextIter) -> gtk4::TextMark {
        self.preview_hold.cancel();
        let buffer = self.preview.buffer();
        match buffer.mark("scroll-target") {
            Some(mark) => {
                buffer.move_mark(&mark, iter);
                mark
            }
            None => buffer.create_mark(Some("scroll-target"), iter, false),
        }
    }

    /// Scroll the preview so the spot being edited is vertically centered.
    fn center_preview_on_cursor(&self) {
        if !self.follow_cursor.get() {
            return;
        }
        let cursor = self.buffer.iter_at_mark(&self.buffer.get_insert()).offset();
        let Some(offset) = self.preview_map.borrow().preview_offset(cursor) else {
            return;
        };
        let preview_buffer = self.preview.buffer();
        let mut iter = preview_buffer.iter_at_offset(offset.min(preview_buffer.char_count()));
        // Anchor at the line start: centers vertically on the right line
        // without scrolling horizontally (matters for wide tables).
        iter.set_line_offset(0);
        // For the top of the document, jump the adjustment directly: an
        // aligned scroll_to_mark queued before the fresh buffer is laid out
        // (i.e. right after a document load) ends up at the bottom.
        if iter.offset() == 0 {
            if let Some(adj) = self.preview.vadjustment() {
                adj.set_value(adj.lower());
            }
            return;
        }
        // Already comfortably visible? Leave the view alone: re-centering on
        // every keystroke makes the preview jump around while typing.
        let loc = self.preview.iter_location(&iter);
        let visible = self.preview.visible_rect();
        let margin = visible.height() / 6;
        if loc.y() >= visible.y() + margin
            && loc.y() + loc.height() <= visible.y() + visible.height() - margin
        {
            return;
        }
        // scroll_to_mark (not scroll_to_iter): it stays queued until the
        // freshly rendered buffer has been laid out.
        let mark = self.preview_scroll_mark(&iter);
        self.preview.scroll_to_mark(&mark, 0.0, true, 0.0, 0.5);
    }

    /// The preview char offset under a preview widget position, if it is over
    /// text. Callers hit-test links, checkboxes and fold markers against it.
    fn preview_offset_at(&self, x: f64, y: f64) -> Option<i32> {
        let (bx, by) = self
            .preview
            .window_to_buffer_coords(gtk4::TextWindowType::Widget, x as i32, y as i32);
        Some(self.preview.iter_at_location(bx, by)?.offset())
    }

    /// The link at a preview char offset, if any.
    fn preview_link_at(&self, offset: i32) -> Option<String> {
        self.preview_links
            .borrow()
            .iter()
            .find(|link| offset >= link.start && offset < link.end)
            .map(|link| link.dest.clone())
    }

    /// The image drawn under a preview widget point, as (char offset, dest).
    /// Hit by geometry, not `iter_at_location`: GTK counts only part of an
    /// embedded paintable (its top-left corner) as "over text", so the zoom
    /// cursor and the click used to work there alone. Tested against each
    /// image's own rectangle — a buffer line can wrap onto several rows, and
    /// its y range includes the paragraph spacing.
    fn preview_image_hit(&self, x: f64, y: f64) -> Option<(i32, String)> {
        let (bx, by) = self
            .preview
            .window_to_buffer_coords(gtk4::TextWindowType::Widget, x as i32, y as i32);
        let (line, top) = self.preview.line_at_y(by);
        let (_, height) = self.preview.line_yrange(&line);
        if by < top || by >= top + height {
            return None;
        }
        let start = line.offset() - line.line_offset();
        let mut end = line;
        if !end.ends_line() {
            end.forward_to_line_end();
        }
        let buffer = self.preview.buffer();
        // Rendered in document order, so sorted by `offset`.
        let images = self.preview_images.borrow();
        let first = images.partition_point(|image| image.offset < start);
        images[first..].iter().take_while(|image| image.offset < end.offset()).find_map(|image| {
            let iter = buffer.iter_at_offset(image.offset);
            let loc = self.preview.iter_location(&iter);
            let (w, h) = iter.paintable().map_or((0, 0), |p| (p.intrinsic_width(), p.intrinsic_height()));
            let (width, height) = (w.max(loc.width()), h.max(loc.height()));
            let inside = bx >= loc.x() && bx < loc.x() + width && by >= loc.y() && by < loc.y() + height;
            inside.then(|| (image.offset, image.dest.clone()))
        })
    }

    /// The image the preview selection consists of: exactly one thumbnail,
    /// give or take surrounding whitespace.
    fn selected_preview_image(&self) -> Option<String> {
        let buffer = self.preview.buffer();
        let (start, end) = buffer.selection_bounds()?;
        let images = self.preview_images.borrow();
        let mut inside = images.iter().filter(|i| i.offset >= start.offset() && i.offset < end.offset());
        let image = inside.next()?;
        if inside.next().is_some() {
            return None;
        }
        let text = buffer.slice(&start, &end, true);
        text.chars().all(|c| c == '\u{FFFC}' || c.is_whitespace()).then(|| image.dest.clone())
    }

    /// Put the full-size original of an image reference on the clipboard —
    /// not the preview's thumbnail. Web images are only held as thumbnails,
    /// so they are refused rather than copied small.
    ///
    /// The file is read on a worker thread: the document may live on a
    /// share that hangs, and the original can be up to `ASSET_MAX_BYTES`.
    fn copy_image(self: &Rc<Self>, dest: &str) {
        if external_link(dest) {
            return self.toast("Web images can't be copied; open the link instead");
        }
        let state = self.clone();
        self.load_original(dest, move |original| match original {
            Some((texture, _)) => {
                state.preview.clipboard().set_texture(&texture);
                state.toast("Image copied");
            }
            None => state.toast("Could not read the image"),
        });
    }

    /// Whether this document may fetch web images: the persisted policy,
    /// with per-document consent in Ask mode.
    fn remote_allowed(&self) -> bool {
        match self.remote_policy.get() {
            RemotePolicy::Always => true,
            RemotePolicy::Ask => self.doc_allows_remote.get(),
            RemotePolicy::Never => false,
        }
    }

    /// Decode the full-size original of an image reference — local, staged,
    /// in a pack, or (with consent) on the web — and hand it to `then`,
    /// with a hash of the file's bytes.
    ///
    /// The read and decode run off the main loop: the document may live on
    /// a share that hangs, and the original can be up to `ASSET_MAX_BYTES`.
    /// The decode is at full size (this is the original, not a thumbnail),
    /// so the header is checked first, or a small file declaring a huge
    /// image would decode to gigabytes.
    fn load_original(self: &Rc<Self>, dest: &str, then: impl FnOnce(Option<(gdk::Texture, u64)>) + 'static) {
        fn decode(bytes: Vec<u8>) -> Option<(gdk::Texture, u64)> {
            use std::hash::{DefaultHasher, Hash, Hasher};
            if !preview::image_size_ok(&bytes) {
                return None;
            }
            let mut hash = DefaultHasher::new();
            bytes.hash(&mut hash);
            let texture = gdk::Texture::from_bytes(&glib::Bytes::from_owned(bytes)).ok()?;
            Some((texture, hash.finish()))
        }
        let remote = external_link(dest).then(|| dest.to_string()).filter(|_| self.remote_allowed());
        let loc = if remote.is_some() { None } else { self.asset_loc(dest) };
        let state = self.clone();
        let doc_gen = self.doc_gen.get();
        glib::spawn_future_local(async move {
            let bytes = match (remote, loc) {
                (Some(url), _) => preview::fetch_capped(&url).await,
                (None, Some(loc)) => {
                    gio::spawn_blocking(move || loc.read(bundle::ASSET_MAX_BYTES)).await.ok().flatten()
                }
                (None, None) => None,
            };
            let original = match bytes {
                Some(bytes) => gio::spawn_blocking(move || decode(bytes)).await.ok().flatten(),
                None => None,
            };
            // Another document was opened while this one's image loaded: it
            // must not pop up over that one, or land on the clipboard.
            if state.doc_gen.get() != doc_gen {
                return;
            }
            then(original);
        });
    }

    /// Show an image's full-size original in the viewer.
    ///
    /// A web image is known by its URL, so one already showing is raised
    /// without fetching it again. A local one is known by its contents too:
    /// another document's file can have the same relative path, and the file
    /// may have been edited since.
    fn view_image(self: &Rc<Self>, dest: &str) {
        let doc_gen = self.doc_gen.get();
        // Clicked again while it loads: wait for that load rather than start
        // over, unless it may have stalled. Then another runs beside it.
        let again = self.view_loading.borrow().as_ref().is_some_and(|load| load.is_for(dest, doc_gen));
        if again && self.view_loading.borrow().as_ref().is_some_and(ViewLoad::is_fresh) {
            return;
        }
        let separate = self.image_window.get();
        let remote = external_link(dest);
        if separate && remote && viewer::raise(dest) {
            self.view_loading.replace(None);
            return;
        }
        let seq = self.view_seq.get().wrapping_add(1);
        self.view_seq.set(seq);
        match &mut *self.view_loading.borrow_mut() {
            Some(load) if again => load.add(seq),
            loading => *loading = Some(ViewLoad::new(dest, doc_gen, seq)),
        }
        let state = self.clone();
        let shown = dest.to_string();
        let title = dest.rsplit('/').next().unwrap_or(dest).to_string();
        let title = bundle::decode_dest(&title);
        self.load_original(dest, move |original| {
            let done = ViewLoad::finish(&mut state.view_loading.borrow_mut(), seq, original.is_some());
            let (texture, hash) = match (done, original) {
                (ViewDone::Show, Some(original)) => original,
                (ViewDone::ReportFailure, _) => return state.toast("Could not read the image"),
                _ => return,
            };
            let key = if remote { shown } else { format!("{shown}#{hash:x}") };
            viewer::show(&texture, &title, &key, &state.window, separate);
        });
    }

    /// The task list checkbox glyph at a preview char offset, if any.
    fn preview_checkbox_at(&self, offset: i32) -> Option<preview::Checkbox> {
        // Rendered in document order, so sorted by `start`.
        let boxes = self.preview_checkboxes.borrow();
        let i = boxes.partition_point(|c| c.start < offset);
        boxes.get(i).filter(|c| c.start == offset).copied()
    }

    /// Tick or untick a task by editing the markdown source, as an undoable
    /// user edit, then refresh at once rather than after the debounce. The
    /// source offset comes from the last render: while a refresh is still
    /// pending the text has changed since, and a deleted line can shift
    /// another task's `[ ]` under the stale offset — so that click does
    /// nothing. The bracket and its state are checked too, which covers a
    /// render that failed.
    fn toggle_task(self: &Rc<Self>, checkbox: &preview::Checkbox) {
        if self.preview_pending.borrow().is_some() {
            return;
        }
        let mut mark = self.buffer.iter_at_offset(checkbox.source);
        let mut end = mark;
        end.forward_chars(3);
        let replacement = match (self.buffer.text(&mark, &end, false).as_str(), checkbox.checked) {
            ("[ ]", false) => "x",
            ("[x]" | "[X]", true) => " ",
            _ => return,
        };
        mark.forward_char();
        let mut mark_end = mark;
        mark_end.forward_char();
        // Editing next to the cursor can move it; don't let that scroll the preview.
        self.syncing_cursor.set(true);
        self.buffer.begin_user_action();
        self.buffer.delete(&mut mark, &mut mark_end);
        self.buffer.insert(&mut mark, replacement);
        self.buffer.end_user_action();
        self.syncing_cursor.set(false);
        self.flush_preview();
    }

    /// The collapsible section whose disclosure marker sits at a preview
    /// widget position, if any.
    fn preview_fold_at(&self, offset: i32) -> Option<String> {
        self.preview_sections
            .borrow()
            .iter()
            .find(|s| offset >= s.marker_start && offset < s.marker_end)
            .map(|s| s.key.clone())
    }

    /// Collapse every section, or expand them all once everything is
    /// already collapsed.
    fn toggle_fold_all(self: &Rc<Self>) {
        {
            let sections = self.preview_sections.borrow();
            if sections.is_empty() {
                return;
            }
            let mut collapsed = self.collapsed.borrow_mut();
            if sections.iter().all(|s| collapsed.contains(&s.key)) {
                collapsed.clear();
            } else {
                collapsed.extend(sections.iter().map(|s| s.key.clone()));
            }
        }
        self.render_preview(true);
        self.persist_settings();
    }

    /// Move every heading one level: one `#` fewer (`delta` −1) or more
    /// (+1), as a single undo step. Refused when any heading would leave
    /// 1..=6, so the hierarchy is never flattened.
    fn shift_headings(self: &Rc<Self>, delta: i8) {
        if !self.doc_kind().is_markdown() {
            return;
        }
        let text = self.text();
        let Some(offsets) = editor::shift_offsets(&editor::headings(&text), delta) else {
            // Only reachable past the scan limit, where the buttons stay live.
            self.toast(if delta < 0 {
                "A heading is already at level 1"
            } else {
                "A heading is already at level 6"
            });
            return;
        };
        // Collapsed sections keep their state under the new levels.
        {
            let mut collapsed = self.collapsed.borrow_mut();
            *collapsed = collapsed
                .iter()
                .filter_map(|key| editor::shift_section_key(key, delta))
                .collect();
        }
        self.syncing_cursor.set(true);
        self.buffer.begin_user_action();
        // Last to first, so the earlier offsets still hold.
        for &at in offsets.iter().rev() {
            let mut iter = self.buffer.iter_at_offset(at as i32);
            if delta > 0 {
                self.buffer.insert(&mut iter, "#");
            } else {
                let mut end = iter;
                end.forward_char();
                self.buffer.delete(&mut iter, &mut end);
            }
        }
        self.buffer.end_user_action();
        self.syncing_cursor.set(false);
        self.flush_preview();
        self.persist_settings();
    }

    /// The −#/+# menu items are live only when the shift is possible. Past the
    /// highlighter's size limit the per-keystroke parse is skipped and both
    /// stay live; `shift_headings` checks on click instead.
    fn update_heading_actions(&self, text: &str) {
        let markdown = self.doc_kind().is_markdown();
        let (raise, lower) = if !markdown {
            (false, false)
        } else if text.len() > HIGHLIGHT_MAX_BYTES {
            (true, true)
        } else {
            let headings = editor::headings(text);
            (editor::can_shift(&headings, -1), editor::can_shift(&headings, 1))
        };
        for (name, enabled) in [("headings-raise", raise), ("headings-lower", lower)] {
            if let Some(action) = self.window.lookup_action(name) {
                if let Ok(action) = action.downcast::<gio::SimpleAction>() {
                    action.set_enabled(enabled);
                }
            }
        }
    }

    fn toggle_fold(self: &Rc<Self>, key: String) {
        {
            let mut collapsed = self.collapsed.borrow_mut();
            if !collapsed.remove(&key) {
                collapsed.insert(key);
            }
        }
        self.render_preview(true);
        self.persist_settings();
    }

    /// Move `path` to the front of the recent-files list.
    fn remember_recent(&self, path: &Path) {
        let path = path.to_path_buf();
        let mut recent = self.recent_files.borrow_mut();
        recent.retain(|p| *p != path);
        recent.insert(0, path);
        let tree = self.collections.borrow();
        collections::cap_recent(&mut recent, RECENT_MAX, |p| tree.contains_path(p));
    }

    /// Rebuild the "Open Recent" submenu from the recent-files list. No
    /// existence checks here: a stat on an unreachable FUSE/network mount
    /// can hang, and this runs on the main loop. Opening a gone entry
    /// fails with a toast instead.
    fn update_recent_menu(&self) {
        self.recent_menu.remove_all();
        for path in self.recent_files.borrow().iter().take(RECENT_MENU_MAX) {
            let item = gio::MenuItem::new(Some(&file_label(path)), None);
            item.set_action_and_target_value(
                Some("win.open-recent"),
                Some(&path_variant(&path)),
            );
            self.recent_menu.append_item(&item);
        }
        if self.recent_menu.n_items() == 0 {
            // Actionless item renders as an insensitive placeholder.
            self.recent_menu.append_item(&gio::MenuItem::new(Some("No recent documents"), None));
        }
        self.update_files_panel();
    }

    /// Rebuild the Files panel: the folders, then the recent list under the
    /// same rule as the menu — no stat on the main loop, so a gone entry only
    /// says so when clicked. The recent rows keep `files_order`, reconciled
    /// with the recent list, pinned files on top, minus anything filed in a
    /// folder (that row lives in its folder instead).
    fn update_files_panel(&self) {
        self.sync_expanded();
        {
            let recent = self.recent_files.borrow();
            let frozen = self.frozen_files.borrow();
            let mut order = self.files_order.borrow_mut();
            order.retain(|p| recent.contains(p) || frozen.contains(p));
            // A newly opened file goes on top (under the pinned ones, which
            // `pinned_first` puts first); rows already shown keep their place.
            // `recent` is newest first, so walking it oldest first and
            // inserting at the front leaves the newest on top.
            for path in recent.iter().rev() {
                if !order.contains(path) {
                    order.insert(0, path.clone());
                }
            }
            for path in frozen.iter() {
                if !order.contains(path) {
                    order.push(path.clone());
                }
            }
            *order = pinned_first(std::mem::take(&mut *order), &frozen);
        }
        let tree = self.collections.borrow();
        let filed: HashSet<PathBuf> = tree.paths().into_iter().collect();
        let recent: Vec<PathBuf> =
            self.files_order.borrow().iter().filter(|p| !filed.contains(*p)).cloned().collect();
        let mut counts: HashMap<String, usize> = HashMap::new();
        for path in filed.iter().chain(&recent) {
            *counts.entry(file_label(path)).or_default() += 1;
        }
        *self.files_dup_names.borrow_mut() =
            counts.into_iter().filter(|(_, n)| *n > 1).map(|(name, _)| name).collect();
        let mut items: Vec<glib::BoxedAnyObject> = collections::display(&tree.folders)
            .into_iter()
            .map(|n| glib::BoxedAnyObject::new(node_item(n)))
            .collect();
        if !tree.is_empty() {
            items.push(glib::BoxedAnyObject::new(FileItem::Header));
        }
        items.extend(recent.into_iter().map(|p| glib::BoxedAnyObject::new(FileItem::Recent(p))));
        drop(tree);
        let adj = self.files_scroll.vadjustment();
        let scroll = adj.value();
        let was_selected = self.files_sel.selected_item().and_then(|o| file_item(&o));
        self.files_root.splice(0, self.files_root.n_items(), &items);
        // Reopen the folders that were open. Expanding a row inserts its
        // children right after it, so one forward pass reaches nested ones.
        let mut i = 0;
        while i < self.files_tree.n_items() {
            if let Some(row) = self.files_tree.row(i) {
                if let Some(FileItem::Folder(id)) = file_item(row.upcast_ref()) {
                    let open = self.collections.borrow().is_expanded(id);
                    if open {
                        row.set_expanded(true);
                    }
                }
            }
            i += 1;
        }
        self.update_files_hits(false);
        self.select_current_file();
        // Rebuilding must not move the list. Only when the selection moved
        // to another row (a newly opened document) is it scrolled into view —
        // a rebuild from a row's context menu (backup flag, pin, rename…)
        // must leave the list where the user was working.
        let now_selected = self.files_sel.selected_item().and_then(|o| file_item(&o));
        let reveal = now_selected.is_some() && now_selected != was_selected;
        let view = self.files_view.clone();
        let sel = self.files_sel.clone();
        glib::idle_add_local_once(move || {
            adj.set_value(scroll);
            let pos = sel.selected();
            if reveal && pos != gtk4::INVALID_LIST_POSITION {
                view.scroll_to(pos, gtk4::ListScrollFlags::NONE, None);
            }
        });
    }

    /// Fill one Files row. Built fresh on every bind, so each closure holds
    /// the item it was made for.
    fn bind_files_row(self: &Rc<Self>, li: &gtk4::ListItem, row: &gtk4::TreeListRow) {
        let Some(item) = file_item(row.upcast_ref()) else { return };
        let header = item == FileItem::Header;
        li.set_selectable(!header);
        li.set_activatable(!header);
        let content = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        match &item {
            FileItem::Header => {
                let label = gtk4::Label::new(Some("Recent"));
                label.add_css_class("caption-heading");
                label.add_css_class("dim-label");
                label.set_xalign(0.0);
                label.set_margin_top(6);
                content.append(&label);
            }
            FileItem::Folder(id) => {
                let tree = self.collections.borrow();
                let Some(folder) = tree.folder(*id) else { return };
                let icon = gtk4::Image::from_icon_name("folder-symbolic");
                icon.add_css_class("dim-label");
                content.append(&icon);
                let name = gtk4::Label::new(Some(&folder.name));
                name.set_hexpand(true);
                name.set_xalign(0.0);
                name.set_ellipsize(gtk4::pango::EllipsizeMode::End);
                content.append(&name);
                let n = tree.count_files(*id);
                if n > 0 {
                    let count = gtk4::Label::new(Some(&n.to_string()));
                    count.add_css_class("caption");
                    count.add_css_class("dim-label");
                    count.set_margin_end(4);
                    content.append(&count);
                }
            }
            FileItem::File(id) => {
                let Some(entry) = self.collections.borrow().file(*id).cloned() else { return };
                self.file_row_content(&content, &entry.path, entry.pinned, Some(*id), None);
            }
            FileItem::Recent(path) => {
                let pinned = self.frozen_files.borrow().contains(path);
                self.file_row_content(&content, path, pinned, None, None);
            }
        }
        let widget: gtk4::Widget = if header {
            content.upcast()
        } else {
            let expander = gtk4::TreeExpander::new();
            expander.set_list_row(Some(row));
            // Recent rows line up with the folder names beside them; with no
            // folders there is nothing to line up with.
            expander.set_indent_for_icon(!self.collections.borrow().is_empty());
            expander.set_child(Some(&content));
            expander.upcast()
        };
        self.files_row_controllers(&widget, &item, row);
        li.set_child(Some(&widget));
    }

    /// Name (path in the tooltip), a dim folder suffix where two entries
    /// share a name, and the pin. `place` goes before that suffix (a
    /// filtered row names the user's folder the file is in).
    fn file_row_content(
        &self,
        content: &gtk4::Box,
        path: &Path,
        pinned: bool,
        filed: Option<u64>,
        place: Option<&str>,
    ) {
        let name = file_label(&path.to_path_buf());
        let missing = filed.is_some() && self.missing_files.borrow().contains(path);
        let label = gtk4::Label::new(Some(&name));
        label.set_hexpand(true);
        label.set_xalign(0.0);
        label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        if missing {
            label.add_css_class("files-missing");
        }
        content.append(&label);
        {
            let twin = self.files_dup_names.borrow().contains(&name);
            let parent = path.parent().and_then(Path::file_name).filter(|_| twin);
            let parent = parent.map(|p| p.to_string_lossy().into_owned());
            let folder = match (place, parent) {
                (Some(place), Some(parent)) => Some(format!("{place} · {parent}")),
                (place, parent) => place.map(str::to_string).or(parent),
            };
            if let Some(folder) = folder {
                let suffix = gtk4::Label::new(Some(&format!("· {folder}")));
                suffix.add_css_class("caption");
                suffix.add_css_class("dim-label");
                suffix.set_ellipsize(gtk4::pango::EllipsizeMode::End);
                content.append(&suffix);
                label.set_hexpand(false);
                suffix.set_hexpand(true);
                suffix.set_xalign(0.0);
            }
        }
        if self.is_backed_up(path) {
            let icon = gtk4::Image::from_icon_name("bindle-backup-symbolic");
            icon.add_css_class("dim-label");
            icon.set_pixel_size(12);
            icon.set_tooltip_text(Some(&self.backup_tip(path)));
            content.append(&icon);
        }
        content.append(&self.freeze_button(path, pinned, filed));
        content.set_tooltip_text(Some(&if missing {
            format!("Not found: {}", path.display())
        } else {
            path.display().to_string()
        }));
    }

    /// The row's pin: a pinned row leads its list — the recent list, where
    /// it also never falls off, or its folder. Shown dim on hover until set.
    fn freeze_button(&self, path: &Path, pinned: bool, filed: Option<u64>) -> gtk4::ToggleButton {
        let tip = |on: bool| if on { "Unpin" } else { "Pin to Top" };
        let button = gtk4::ToggleButton::builder()
            .icon_name("view-pin-symbolic")
            .active(pinned)
            .valign(gtk4::Align::Center)
            .tooltip_text(tip(pinned))
            .css_classes(["flat", "files-freeze"])
            .build();
        let path = path.to_path_buf();
        button.connect_toggled(move |button| {
            let Some(state) = STATE.with(|s| s.borrow().clone()) else { return };
            let on = button.is_active();
            button.set_tooltip_text(Some(tip(on)));
            match filed {
                Some(id) => {
                    state.collections.borrow_mut().set_pinned(id, on);
                    state.save_collections();
                }
                None => {
                    let mut frozen = state.frozen_files.borrow_mut();
                    frozen.retain(|p| *p != path);
                    if on {
                        frozen.push(path.clone());
                    }
                }
            }
            state.persist_settings();
            // The row moves. Rebuild after this handler, not under the
            // button emitting it.
            glib::idle_add_local_once(move || state.update_files_panel());
        });
        button
    }

    /// Click, right-click and drag-and-drop on one row. The handlers ask
    /// their controller for the row: it owns them, so a clone of it in one
    /// would keep every replaced row alive.
    fn files_row_controllers(self: &Rc<Self>, widget: &gtk4::Widget, item: &FileItem, row: &gtk4::TreeListRow) {
        let header = *item == FileItem::Header;
        if !header {
            // A plain click opens a document or folds a folder (the list's
            // own activation needs a double click).
            let click = gtk4::GestureClick::new();
            click.set_button(gdk::BUTTON_PRIMARY);
            let state = self.clone();
            let it = item.clone();
            let row = row.clone();
            click.connect_released(move |_, n, _, _| {
                if n != 1 {
                    return;
                }
                match &it {
                    FileItem::Folder(_) => row.set_expanded(!row.is_expanded()),
                    _ => state.files_open(&it),
                }
            });
            widget.add_controller(click);
        }

        let menu_click = gtk4::GestureClick::new();
        menu_click.set_button(gdk::BUTTON_SECONDARY);
        let state = self.clone();
        let it = item.clone();
        menu_click.connect_pressed(move |g, _, x, y| {
            g.set_state(gtk4::EventSequenceState::Claimed);
            let Some(w) = g.widget() else { return };
            let at = state.files_menu_point(&w, x, y);
            state.files_context_menu(Some(it.clone()), at.0, at.1);
        });
        widget.add_controller(menu_click);

        if !header {
            let drag = gtk4::DragSource::new();
            drag.set_actions(gdk::DragAction::MOVE);
            let state = self.clone();
            let it = item.clone();
            drag.connect_prepare(move |_, _, _| {
                *state.files_drag.borrow_mut() = Some(it.clone());
                Some(gdk::ContentProvider::for_value(&"bindle-files-row".to_value()))
            });
            drag.connect_drag_begin(move |source, _| {
                source.set_icon(Some(&gtk4::WidgetPaintable::new(source.widget().as_ref())), 0, 0);
            });
            let state = self.clone();
            drag.connect_drag_end(move |_, _, _| {
                state.files_drag.replace(None);
            });
            widget.add_controller(drag);
        }

        // The drop marker goes on the list row (full width), not our child.
        let marked = |w: &gtk4::Widget| w.parent().unwrap_or_else(|| w.clone());
        let clear = |w: &gtk4::Widget| {
            for class in ["files-drop-into", "files-drop-before", "files-drop-after"] {
                w.remove_css_class(class);
            }
        };
        let target = gtk4::DropTarget::new(glib::Type::STRING, gdk::DragAction::MOVE);
        let state = self.clone();
        target.connect_accept(move |_, _| state.files_drag.borrow().is_some());
        let state = self.clone();
        let it = item.clone();
        target.connect_motion(move |t, _, y| {
            let Some(w) = t.widget() else { return gdk::DragAction::empty() };
            let row = marked(&w);
            clear(&row);
            let frac = y / f64::from(w.height().max(1));
            match state.files_drop_place(&it, frac) {
                Some(drop) => {
                    row.add_css_class(match drop {
                        FilesDrop::Place(Place::Before(_)) => "files-drop-before",
                        FilesDrop::Place(Place::After(_)) => "files-drop-after",
                        _ => "files-drop-into",
                    });
                    gdk::DragAction::MOVE
                }
                None => gdk::DragAction::empty(),
            }
        });
        target.connect_leave(move |t| {
            if let Some(w) = t.widget() {
                clear(&marked(&w));
            }
        });
        let state = self.clone();
        let it = item.clone();
        target.connect_drop(move |t, _, _, y| {
            let Some(w) = t.widget() else { return false };
            clear(&marked(&w));
            let frac = y / f64::from(w.height().max(1));
            let Some(drop) = state.files_drop_place(&it, frac) else { return false };
            // Taken now: drag-end clears it before the idle below runs.
            let Some(dragged) = state.files_drag.borrow_mut().take() else { return false };
            let s = state.clone();
            // After the drag finishes: the rebuild destroys this row.
            glib::idle_add_local_once(move || s.files_drop(dragged, drop));
            true
        });
        widget.add_controller(target);
    }

    /// Where the dragged row would land on `target`, `frac` of the way down
    /// it. A folder dropped near a folder's top or bottom edge goes beside
    /// it, anywhere else into it; anything onto the recent list leaves its
    /// folder.
    fn files_drop_place(&self, target: &FileItem, frac: f64) -> Option<FilesDrop> {
        let dragged = self.files_drag.borrow().clone()?;
        let moving = match &dragged {
            FileItem::Folder(id) | FileItem::File(id) => Some(*id),
            FileItem::Recent(_) => None,
            FileItem::Header => return None,
        };
        let place = match target {
            FileItem::Header | FileItem::Recent(_) => {
                return matches!(dragged, FileItem::File(_)).then_some(FilesDrop::ToRecent);
            }
            FileItem::Folder(t) if matches!(dragged, FileItem::Folder(_)) => {
                if frac < 0.25 {
                    Place::Before(*t)
                } else if frac > 0.75 {
                    Place::After(*t)
                } else {
                    Place::Into(*t)
                }
            }
            FileItem::Folder(t) => Place::Into(*t),
            // Folders always show above files, so a folder dropped beside a
            // file would jump away from where the line showed: it goes into
            // that file's folder instead (the row shows a fill, not a line).
            FileItem::File(t) if matches!(dragged, FileItem::Folder(_)) => {
                Place::Into(self.collections.borrow().parent(*t)?)
            }
            FileItem::File(t) => {
                if frac < 0.5 { Place::Before(*t) } else { Place::After(*t) }
            }
        };
        self.collections.borrow().can_place(moving, place).then_some(FilesDrop::Place(place))
    }

    fn files_drop(&self, dragged: FileItem, drop: FilesDrop) {
        match (drop, dragged) {
            (FilesDrop::ToRecent, FileItem::File(id)) => self.unfile(id),
            (FilesDrop::Place(place), FileItem::Recent(path)) => self.file_into(&path, place),
            (FilesDrop::Place(place), FileItem::Folder(id) | FileItem::File(id)) => {
                if self.collections.borrow_mut().move_node(id, place) {
                    self.collections_changed();
                }
            }
            _ => {}
        }
    }

    /// File a recent document at `place`; its pin goes with it.
    fn file_into(&self, path: &Path, place: Place) {
        let pinned = self.frozen_files.borrow().iter().any(|p| p == path);
        if !self.collections.borrow_mut().place_file(path, pinned, place) {
            return;
        }
        self.frozen_files.borrow_mut().retain(|p| p != path);
        self.collections_changed();
        self.persist_settings();
    }

    /// Take a filed document out of its folder, back to the recent list.
    fn unfile(&self, id: u64) {
        let taken = self.collections.borrow_mut().take(id);
        if let Some(Node::File(entry)) = taken {
            self.return_to_recent(vec![entry]);
        }
        self.collections_changed();
    }

    /// Documents leaving the folders rejoin the recent list (a pinned one
    /// stays pinned there). Gone ones just go.
    fn return_to_recent(&self, entries: Vec<FileEntry>) {
        {
            let mut recent = self.recent_files.borrow_mut();
            let mut frozen = self.frozen_files.borrow_mut();
            let mut missing = self.missing_files.borrow_mut();
            for entry in entries {
                if missing.remove(&entry.path) {
                    continue;
                }
                if !recent.contains(&entry.path) {
                    recent.insert(0, entry.path.clone());
                }
                if entry.pinned && !frozen.contains(&entry.path) {
                    frozen.push(entry.path);
                }
            }
            let tree = self.collections.borrow();
            collections::cap_recent(&mut recent, RECENT_MAX, |p| tree.contains_path(p));
        }
        self.persist_settings();
    }

    /// After any change to the folders: save them, rebuild the panel.
    fn collections_changed(&self) {
        self.save_collections();
        self.update_recent_menu();
    }

    fn save_collections(&self) {
        self.sync_expanded();
        self.collections.borrow().save();
    }

    /// Read back which folders are open. Only shown rows can say; a folder
    /// inside a closed one keeps what it had.
    fn sync_expanded(&self) {
        let mut tree = self.collections.borrow_mut();
        for i in 0..self.files_tree.n_items() {
            let Some(row) = self.files_tree.row(i) else { continue };
            if let Some(FileItem::Folder(id)) = file_item(row.upcast_ref()) {
                tree.set_expanded(id, row.is_expanded());
            }
        }
    }

    /// Mark filed documents that are gone (missing, with the folder they
    /// were in still there — a missing folder may be an unmounted share).
    /// On a worker thread: any stat may hang on an unreachable mount.
    fn check_missing_files(self: &Rc<Self>) {
        let paths = self.collections.borrow().paths();
        if paths.is_empty() {
            return;
        }
        let state = self.clone();
        glib::spawn_future_local(async move {
            let gone = gio::spawn_blocking(move || {
                paths
                    .into_iter()
                    .filter(|p| {
                        p.try_exists().is_ok_and(|e| !e) && p.parent().is_some_and(Path::is_dir)
                    })
                    .collect::<Vec<_>>()
            })
            .await
            .unwrap_or_default();
            if !gone.is_empty() {
                state.missing_files.borrow_mut().extend(gone);
                state.update_files_panel();
            }
        });
    }

    /// A point in one of the Files lists, for the context menu's parent.
    fn files_menu_point(&self, from: &impl IsA<gtk4::Widget>, x: f64, y: f64) -> (f64, f64) {
        from.compute_point(&self.files_overlay, &gtk4::graphene::Point::new(x as f32, y as f32))
            .map_or((x, y), |p| (p.x() as f64, p.y() as f64))
    }

    /// The filter's entry, button and flat list of matches.
    fn connect_files_filter(self: &Rc<Self>) {
        let state = self.clone();
        self.files_filter_btn.connect_clicked(move |_| {
            if state.files_filtering.get() {
                state.close_files_filter(true);
            } else {
                state.open_files_filter();
            }
        });
        // `changed`, not the delayed `search-changed`: Enter straight after
        // typing must open what the text says.
        let state = self.clone();
        self.files_filter.connect_changed(move |_| state.update_files_hits(true));
        let state = self.clone();
        self.files_filter.connect_stop_search(move |_| state.close_files_filter(true));
        let state = self.clone();
        self.files_filter.connect_activate(move |_| state.files_hit_open(state.files_hits_sel.selected()));
        let keys = gtk4::EventControllerKey::new();
        keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let state = self.clone();
        keys.connect_key_pressed(move |_, key, _, _| {
            let n = state.files_hits.n_items();
            if !matches!(key, gdk::Key::Down | gdk::Key::KP_Down) || n == 0 {
                return glib::Propagation::Proceed;
            }
            // The top match is already marked, so Down goes to the next.
            let pos = (state.files_hits_sel.selected() + 1).min(n - 1);
            let flags = gtk4::ListScrollFlags::FOCUS | gtk4::ListScrollFlags::SELECT;
            state.files_hits_view.scroll_to(pos, flags, None);
            glib::Propagation::Stop
        });
        self.files_filter.add_controller(keys);

        let factory = gtk4::SignalListItemFactory::new();
        let state = self.clone();
        factory.connect_bind(move |_, obj| {
            let Some(li) = obj.downcast_ref::<gtk4::ListItem>() else { return };
            if let Some(item) = li.item().and_then(|o| file_item(&o)) {
                state.bind_files_hit(li, item);
            }
        });
        self.files_hits_view.set_factory(Some(&factory));
        let state = self.clone();
        self.files_hits_view.connect_activate(move |_, pos| state.files_hit_open(pos));
        let keys = gtk4::EventControllerKey::new();
        keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let state = self.clone();
        keys.connect_key_pressed(move |_, key, _, _| {
            match key {
                gdk::Key::Escape => state.close_files_filter(true),
                gdk::Key::Up | gdk::Key::KP_Up if state.files_hits_sel.selected() == 0 => {
                    state.files_filter.grab_focus();
                }
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        self.files_hits_view.add_controller(keys);

        // Typing with either list focused goes into the filter, as in Files.
        // Bubble phase: the tree's own keys (+ and − fold a folder) go first.
        for view in [&self.files_view, &self.files_hits_view] {
            let keys = gtk4::EventControllerKey::new();
            let state = self.clone();
            keys.connect_key_pressed(move |_, key, _, mods| {
                let held = gdk::ModifierType::CONTROL_MASK
                    | gdk::ModifierType::ALT_MASK
                    | gdk::ModifierType::SUPER_MASK;
                let Some(c) = key.to_unicode().filter(|c| !c.is_control() && !c.is_whitespace()) else {
                    return glib::Propagation::Proceed;
                };
                if mods.intersects(held) {
                    return glib::Propagation::Proceed;
                }
                let text = format!("{}{c}", state.files_filter.text());
                state.open_files_filter();
                state.files_filter.set_text(&text);
                state.files_filter.set_position(-1);
                glib::Propagation::Stop
            });
            view.add_controller(keys);
        }
    }

    fn open_files_filter(self: &Rc<Self>) {
        if !self.files_filtering.replace(true) {
            self.files_filter.set_visible(true);
            self.files_filter_btn.set_active(true);
            if !self.show_files.get() {
                self.apply_panels();
            }
        }
        self.files_filter.grab_focus();
    }

    /// Back to the tree. `focus`: hand the keyboard to the document.
    fn close_files_filter(self: &Rc<Self>, focus: bool) {
        if !self.files_filtering.replace(false) {
            return;
        }
        // Before the entry goes, or GTK passes the focus on to a neighbour.
        if focus {
            self.find_target().1.grab_focus();
        }
        self.files_filter.set_text("");
        self.files_filter.set_visible(false);
        self.files_filter_btn.set_active(false);
        if !self.show_files.get() {
            self.apply_panels();
        }
        self.scroll_to_current_file();
    }

    /// Show the matches for the filter's text, or the tree when it is empty.
    /// `typed`: the text changed, so start from the best match again;
    /// otherwise the documents did, and the list stays where it was.
    fn update_files_hits(&self, typed: bool) {
        let query = self.files_filter.text();
        let on = !query.trim().is_empty();
        let (items, paths): (Vec<glib::BoxedAnyObject>, Vec<PathBuf>) = if on {
            let tree = self.collections.borrow();
            let loose: Vec<PathBuf> =
                self.files_order.borrow().iter().filter(|p| !tree.contains_path(p)).cloned().collect();
            tree.filter(&query, &loose, &self.recent_files.borrow())
                .into_iter()
                .map(|hit| {
                    let item = match hit.id {
                        Some(id) => FileItem::File(id),
                        None => FileItem::Recent(hit.path.clone()),
                    };
                    (glib::BoxedAnyObject::new(item), hit.path)
                })
                .unzip()
        } else {
            Default::default()
        };
        let shown = if on { items.len() as u32 } else { self.files_tree.n_items() };
        let adj = self.files_hits_view.vadjustment();
        let scroll = adj.as_ref().map_or(0.0, |a| a.value());
        let old = self.files_hits_sel.selected() as usize;
        let marked = self.files_hits_sel.selected_item().and_then(|o| file_item(&o));
        let old_paths = self.files_hit_paths.replace(paths);
        let pos = marked.map_or(0, |marked| {
            let now: Vec<FileItem> = items.iter().filter_map(|o| file_item(o.upcast_ref())).collect();
            let path = old_paths.get(old).map(PathBuf::as_path);
            marked_hit(old, &marked, path, &now, &self.files_hit_paths.borrow())
        });
        self.files_hits.splice(0, self.files_hits.n_items(), &items);
        if !items.is_empty() {
            if typed {
                self.files_hits_view.scroll_to(0, gtk4::ListScrollFlags::SELECT, None);
            } else {
                self.files_hits_sel.set_selected(pos as u32);
                glib::idle_add_local_once(move || {
                    if let Some(adj) = adj {
                        adj.set_value(scroll);
                    }
                });
            }
        }
        self.files_stack.set_visible_child_name(if on { "hits" } else { "tree" });
        self.files_empty.set_label(if on { "No matching files" } else { "No recent documents" });
        self.files_empty.set_visible(shown == 0);
    }

    /// One row of the filtered list: no expander and no drag-and-drop, since
    /// a place in this list means nothing in the real one.
    fn bind_files_hit(self: &Rc<Self>, li: &gtk4::ListItem, item: FileItem) {
        let content = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        match &item {
            FileItem::File(id) => {
                let tree = self.collections.borrow();
                let Some(entry) = tree.file(*id) else { return };
                let parent = tree.parent(*id);
                let place = tree.folder_list().into_iter().find(|(f, _)| Some(*f) == parent);
                let place = place.as_ref().map(|(_, label)| label.as_str());
                self.file_row_content(&content, &entry.path, entry.pinned, Some(*id), place);
            }
            FileItem::Recent(path) => {
                let pinned = self.frozen_files.borrow().contains(path);
                self.file_row_content(&content, path, pinned, None, None);
            }
            _ => return,
        }
        let click = gtk4::GestureClick::new();
        click.set_button(gdk::BUTTON_PRIMARY);
        let state = self.clone();
        let it = item.clone();
        click.connect_released(move |_, n, _, _| {
            if n == 1 {
                // The row goes away with the filter: not under its own click.
                let (s, it) = (state.clone(), it.clone());
                glib::idle_add_local_once(move || {
                    s.shield_files_tree();
                    s.open_files_hit(&it);
                });
            }
        });
        content.add_controller(click);
        let click = gtk4::GestureClick::new();
        click.set_button(gdk::BUTTON_SECONDARY);
        let state = self.clone();
        click.connect_pressed(move |g, _, x, y| {
            g.set_state(gtk4::EventSequenceState::Claimed);
            // From the gesture: a clone of the row in here would keep the row
            // alive for good, as the row owns this handler.
            let Some(w) = g.widget() else { return };
            let (x, y) = state.files_menu_point(&w, x, y);
            state.files_context_menu(Some(item.clone()), x, y);
        });
        content.add_controller(click);
        li.set_child(Some(&content));
    }

    fn files_hit_open(self: &Rc<Self>, pos: u32) {
        if let Some(item) = self.files_hits.item(pos).and_then(|o| file_item(&o)) {
            self.open_files_hit(&item);
        }
    }

    /// Keep the pointer off the tree for a double-click's length: it takes
    /// the matches' place under the pointer, and the second click of a double
    /// click on a match would open or fold whatever row came up there.
    /// A panel shown only for the filter stays as long, or what is under it
    /// (a snippet, a checkbox in the preview) would get that click instead.
    fn shield_files_tree(self: &Rc<Self>) {
        let Some(tree) = self.files_stack.child_by_name("tree") else { return };
        let ms = u64::try_from(tree.settings().gtk_double_click_time()).unwrap_or(400);
        tree.set_can_target(false);
        self.files_shielded.set(true);
        let s = self.clone();
        // Below the priority of input: a click that waited while the document
        // loaded must still find the tree shielded.
        let end = move || {
            tree.set_can_target(true);
            s.files_shielded.set(false);
            if !s.show_files.get() {
                s.apply_panels_then_render(false);
            }
            glib::ControlFlow::Break
        };
        let wait = Duration::from_millis(ms);
        glib::timeout_add_local_full(wait, glib::Priority::DEFAULT_IDLE, end);
    }

    /// Open a match: the filter has done its job, so it closes.
    fn open_files_hit(self: &Rc<Self>, item: &FileItem) {
        self.close_files_filter(true);
        self.files_open(item);
    }

    fn files_open(self: &Rc<Self>, item: &FileItem) {
        let path = match item {
            FileItem::Recent(p) => p.clone(),
            FileItem::File(id) => match self.collections.borrow().file(*id) {
                Some(f) => f.path.clone(),
                None => return,
            },
            _ => return,
        };
        // The click already moved the selection; put it back on the open
        // document until the open (if it gets past guard_unsaved) lands.
        self.select_current_file();
        if self.source.borrow().container() == Some(path.as_path()) {
            return;
        }
        let s = self.clone();
        self.guard_unsaved(Box::new(move || s.open_path(&path)));
    }

    /// Select the open document's row — or, while it sits in a closed
    /// folder, the nearest shown folder around it — or none.
    fn select_current_file(&self) {
        let current = self.source.borrow().container().map(Path::to_path_buf);
        let wanted: Vec<FileItem> = match current {
            None => Vec::new(),
            Some(path) => {
                let tree = self.collections.borrow();
                match tree.file_id(&path) {
                    Some(id) => tree
                        .ancestors(id)
                        .into_iter()
                        .map(FileItem::Folder)
                        .chain([FileItem::File(id)])
                        .collect(),
                    None => vec![FileItem::Recent(path)],
                }
            }
        };
        // Folders come before what is in them, so the last hit is the
        // deepest one shown.
        let mut pos = gtk4::INVALID_LIST_POSITION;
        if !wanted.is_empty() {
            for i in 0..self.files_tree.n_items() {
                let item = self.files_tree.row(i).and_then(|r| file_item(r.upcast_ref()));
                if item.is_some_and(|it| wanted.contains(&it)) {
                    pos = i;
                }
            }
        }
        if self.files_sel.selected() != pos {
            self.files_sel.set_selected(pos);
        }
    }

    /// Select the open document's row and show it.
    fn mark_current_file(&self) {
        self.select_current_file();
        self.scroll_to_current_file();
    }

    /// Scroll the Files panel just far enough to show the selected row —
    /// never when it is already in view, so clicking a row moves nothing.
    fn scroll_to_current_file(&self) {
        let pos = self.files_sel.selected();
        if pos != gtk4::INVALID_LIST_POSITION {
            self.files_view.scroll_to(pos, gtk4::ListScrollFlags::NONE, None);
        }
    }

    /// The right-click menu for a row (None: empty space).
    fn files_context_menu(&self, item: Option<FileItem>, x: f64, y: f64) {
        let menu = &self.files_menu;
        menu.remove_all();
        let tree = self.collections.borrow();
        let move_menu = |exclude: Option<u64>| {
            let sub = gio::Menu::new();
            let folders = gio::Menu::new();
            for (id, label) in tree.folder_list() {
                if Some(id) != exclude {
                    let mi = gio::MenuItem::new(Some(&menu_label(&label)), None);
                    mi.set_action_and_target_value(Some("win.files-move-to"), Some(&id.to_variant()));
                    folders.append_item(&mi);
                }
            }
            sub.append_section(None, &folders);
            sub.append(Some("_New Folder…"), Some("win.files-new-folder"));
            sub
        };
        let location = |path: &Path| {
            let mi = gio::MenuItem::new(Some("Open _Location"), None);
            mi.set_action_and_target_value(Some("win.open-location"), Some(&path_variant(&path)));
            mi
        };
        match &item {
            None => {
                menu.append(Some("New _Folder…"), Some("win.files-new-folder"));
                if !tree.is_empty() {
                    menu.append(Some("Sort _Alphabetically"), Some("win.files-sort"));
                }
            }
            Some(FileItem::Header) => menu.append(Some("New _Folder…"), Some("win.files-new-folder")),
            Some(FileItem::Folder(_)) => {
                menu.append(Some("New _Subfolder…"), Some("win.files-new-folder"));
                menu.append(Some("_Rename…"), Some("win.files-rename-folder"));
                menu.append(Some("Sort _Alphabetically"), Some("win.files-sort"));
                menu.append(Some("_Delete Folder"), Some("win.files-delete-folder"));
            }
            Some(FileItem::Recent(path)) => {
                menu.append_item(&location(path));
                menu.append_submenu(Some("_Move to Folder"), &move_menu(None));
                menu.append(Some("_Back Up This File"), Some("win.files-backup"));
                let mi = gio::MenuItem::new(Some("_Remove from List"), None);
                mi.set_action_and_target_value(Some("win.forget-recent"), Some(&path_variant(&path)));
                menu.append_item(&mi);
            }
            Some(FileItem::File(id)) => {
                let Some(entry) = tree.file(*id) else { return };
                let missing = self.missing_files.borrow().contains(&entry.path);
                if missing {
                    menu.append(Some("_Locate…"), Some("win.files-locate"));
                } else {
                    menu.append_item(&location(&entry.path));
                }
                menu.append_submenu(Some("_Move to Folder"), &move_menu(tree.parent(*id)));
                menu.append(Some("_Back Up This File"), Some("win.files-backup"));
                let remove = if missing { "_Remove" } else { "_Remove from Folder" };
                menu.append(Some(remove), Some("win.files-remove"));
            }
        }
        drop(tree);
        let backup_path = match &item {
            Some(FileItem::Recent(path)) => Some(path.clone()),
            Some(FileItem::File(id)) => self.collections.borrow().file(*id).map(|f| f.path.clone()),
            _ => None,
        };
        if let Some(path) = backup_path
            && let Some(action) = self.window.lookup_action("files-backup").and_downcast::<gio::SimpleAction>()
        {
            action.set_state(&self.is_backed_up(&path).to_variant());
            action.set_enabled(self.backup_folder.borrow().is_some());
        }
        *self.files_menu_target.borrow_mut() = item;
        self.files_popover.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        self.files_popover.popup();
    }

    /// The `files-*` actions behind the Files context menu and the panel's
    /// New Folder button. They act on `files_menu_target`.
    fn register_files_actions(self: &Rc<Self>) {
        let target = |s: &App| s.files_menu_target.borrow().clone();
        let simple: [(&str, Box<dyn Fn(&Rc<App>)>); 7] = [
            ("files-new-folder-root", Box::new(|s| {
                s.files_menu_target.replace(None);
                s.new_folder_dialog();
            })),
            ("files-new-folder", Box::new(|s| s.new_folder_dialog())),
            ("files-rename-folder", Box::new(move |s| {
                let Some(FileItem::Folder(id)) = target(s) else { return };
                let Some(name) = s.collections.borrow().folder(id).map(|f| f.name.clone()) else { return };
                s.folder_name_dialog("Rename Folder", &name, "_Rename", move |s, name| {
                    s.collections.borrow_mut().rename(id, &name);
                    s.collections_changed();
                });
            })),
            ("files-sort", Box::new(move |s| {
                let folder = match target(s) {
                    Some(FileItem::Folder(id)) => Some(id),
                    _ => None,
                };
                let before = s.collections.borrow_mut().sort(folder);
                let sorted = s.collections.borrow().folders.clone();
                s.collections_changed();
                let toast = adw::Toast::new("Sorted alphabetically");
                toast.set_button_label(Some("Undo"));
                let weak = Rc::downgrade(s);
                toast.connect_button_clicked(move |_| {
                    let Some(s) = weak.upgrade() else { return };
                    s.sync_expanded();
                    let done = s.collections.borrow_mut().undo_sort(before.clone(), &sorted);
                    if done {
                        s.collections_changed();
                    } else {
                        s.toast("The folders changed since sorting, so it wasn't undone");
                    }
                });
                s.toasts.add_toast(toast);
            })),
            ("files-delete-folder", Box::new(move |s| {
                let Some(FileItem::Folder(id)) = target(s) else { return };
                s.delete_folder(id);
            })),
            ("files-remove", Box::new(move |s| {
                let Some(FileItem::File(id)) = target(s) else { return };
                s.unfile(id);
            })),
            ("files-locate", Box::new(move |s| {
                let Some(FileItem::File(id)) = target(s) else { return };
                s.locate_dialog(id);
            })),
        ];
        for (name, handler) in simple {
            let action = gio::SimpleAction::new(name, None);
            let state = self.clone();
            action.connect_activate(move |_, _| handler(&state));
            self.window.add_action(&action);
        }

        let action = gio::SimpleAction::new("files-move-to", Some(glib::VariantTy::UINT64));
        let state = self.clone();
        action.connect_activate(move |_, param| {
            let Some(folder) = param.and_then(|v| v.get::<u64>()) else { return };
            match target(&state) {
                Some(FileItem::Recent(path)) => state.file_into(&path, Place::Into(folder)),
                Some(FileItem::File(id)) => {
                    if state.collections.borrow_mut().move_node(id, Place::Into(folder)) {
                        state.collections_changed();
                    }
                }
                _ => {}
            }
        });
        self.window.add_action(&action);
    }

    /// "Back Up This File" (Files context menu), "Backup Folder…" and
    /// "Back Up on Save" (main menu).
    fn register_backup_actions(self: &Rc<Self>) {
        let action = gio::SimpleAction::new_stateful("files-backup", None, &false.to_variant());
        let state = self.clone();
        action.connect_activate(move |_, _| {
            let path = match state.files_menu_target.borrow().clone() {
                Some(FileItem::Recent(path)) => Some(path),
                Some(FileItem::File(id)) => state.collections.borrow().file(id).map(|f| f.path.clone()),
                _ => None,
            };
            if let Some(path) = path {
                let on = !state.is_backed_up(&path);
                state.set_backup(&path, on);
            }
        });
        self.window.add_action(&action);

        let action = gio::SimpleAction::new("backup-folder", None);
        let state = self.clone();
        action.connect_activate(move |_, _| state.backup_folder_dialog());
        self.window.add_action(&action);

        let action = gio::SimpleAction::new_stateful("backup-on-save", None, &self.backup_on_save.get().to_variant());
        action.set_enabled(self.backup_folder.borrow().is_some());
        let state = self.clone();
        action.connect_activate(move |action, _| {
            let on = !state.backup_on_save.get();
            action.set_state(&on.to_variant());
            state.backup_on_save.set(on);
            state.persist_settings();
            if on {
                state.retry_pending_backups();
            }
            state.update_files_panel();
        });
        self.window.add_action(&action);
    }

    fn is_backed_up(&self, path: &Path) -> bool {
        self.backups.borrow().iter().any(|e| e.path == path)
    }

    /// The row icon's tooltip: where the copy goes, or why it doesn't.
    fn backup_tip(&self, path: &Path) -> String {
        let folder = self.backup_folder.borrow();
        let name = self.backups.borrow().iter().find(|e| e.path == path).map(|e| e.name.clone());
        match (folder.as_ref(), name) {
            (None, _) => "Backed up — choose a backup folder in the main menu".into(),
            (Some(_), _) if !self.backup_on_save.get() => "Backup is switched off".into(),
            (Some(folder), Some(name)) => format!("Backed up on save to {}", folder.join(name).display()),
            (Some(folder), None) => format!("Backed up on save to {}", folder.display()),
        }
    }

    /// Flag or unflag a document. A newly flagged one gets its name in the
    /// backup folder now (`backup::name_for`) and is copied at once.
    fn set_backup(self: &Rc<Self>, path: &Path, on: bool) {
        if on {
            if self.is_backed_up(path) {
                return;
            }
            let name = {
                let backups = self.backups.borrow();
                let taken: Vec<&Path> = backups.iter().map(|e| e.name.as_path()).collect();
                backup::name_for(path, &taken)
            };
            self.backups.borrow_mut().push(backup::Entry {
                path: path.to_path_buf(),
                name,
                stamp: None,
                pending: true,
                assets: Vec::new(),
                interrupted: false,
            });
            self.backup_declined.borrow_mut().remove(path);
            self.run_backup(path.to_path_buf(), false, true);
        } else {
            self.backups.borrow_mut().retain(|e| e.path != path);
        }
        self.persist_settings();
        let state = STATE.with(|s| s.borrow().clone());
        glib::idle_add_local_once(move || {
            if let Some(state) = state {
                state.update_files_panel();
            }
        });
    }

    fn backup_folder_dialog(self: &Rc<Self>) {
        let dialog = gtk4::FileDialog::builder().title("Backup Folder").modal(true).build();
        if let Some(folder) = self.backup_folder.borrow().as_ref() {
            dialog.set_initial_folder(Some(&gio::File::for_path(folder)));
        }
        let state = self.clone();
        dialog.select_folder(Some(&self.window), gio::Cancellable::NONE, move |res| {
            let Some(folder) = state.picked_path(res) else { return };
            let moved = state.backup_folder.borrow().as_ref() != Some(&folder);
            *state.backup_folder.borrow_mut() = Some(folder.clone());
            if let Some(action) = state.window.lookup_action("backup-on-save").and_downcast::<gio::SimpleAction>() {
                action.set_enabled(true);
            }
            if moved {
                // A new folder holds none of our copies: write them all there.
                for entry in state.backups.borrow_mut().iter_mut() {
                    entry.stamp = None;
                    entry.pending = true;
                }
                state.backup_declined.borrow_mut().clear();
                state.backup_warned.set(false);
                state.backup_mount_tried.set(false);
            }
            // Which mount point it is on, for telling a drive that is not
            // mounted from the empty directory beneath it later. Off the main
            // loop (the folder may be on a share); a copy that lands first
            // records the same thing from where it found the folder (now
            // mounted, since it was just picked). Picking the same folder
            // again re-records it, which is the way out after a drive moved.
            *state.backup_mount.borrow_mut() = None;
            state.persist_settings();
            state.update_files_panel();
            state.toast(&format!("Backups go to {}", folder.display()));
            let state = state.clone();
            glib::spawn_future_local(async move {
                let at = folder.clone();
                let mount = gio::spawn_blocking(move || backup::mount_point(&at)).await.ok().flatten();
                if state.backup_folder.borrow().as_ref() != Some(&folder) {
                    return;
                }
                *state.backup_mount.borrow_mut() = mount;
                state.persist_settings();
                state.retry_pending_backups();
            });
        });
    }

    /// After a save: copy the document if it is flagged, and retry earlier
    /// copies that failed.
    fn backup_after_save(self: &Rc<Self>) {
        if let Some(path) = self.source.borrow().container().map(Path::to_path_buf)
            && self.is_backed_up(&path)
        {
            self.run_backup(path, false, true);
        }
        self.retry_pending_backups();
    }

    /// Copies that failed last time (share offline). Never mounts: at launch
    /// a password prompt out of nowhere would be confusing.
    fn retry_pending_backups(self: &Rc<Self>) {
        let pending: Vec<PathBuf> =
            self.backups.borrow().iter().filter(|e| e.pending).map(|e| e.path.clone()).collect();
        for path in pending {
            self.run_backup(path, false, false);
        }
    }

    /// Copy one flagged document on a worker thread. `mount`: a folder on
    /// an unmounted gvfs share (smb://…) may be mounted first, once per
    /// session.
    fn run_backup(self: &Rc<Self>, path: PathBuf, force: bool, mount: bool) {
        if !self.backup_on_save.get() {
            return;
        }
        let Some(folder) = self.backup_folder.borrow().clone() else { return };
        let job = {
            let mut backups = self.backups.borrow_mut();
            let Some(entry) = backups.iter_mut().find(|e| e.path == path) else { return };
            // Until it lands: a quit meanwhile retries it.
            entry.pending = true;
            let entry = entry.clone();
            backup::Job::for_entry(&entry, &folder, self.backup_mount.borrow().as_deref(), &backups, force)
        };
        if !self.backup_inflight.borrow_mut().insert(path.clone()) {
            self.backup_again.borrow_mut().insert(path);
            return;
        }
        let state = self.clone();
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || backup::copy(&job))
                .await
                .unwrap_or_else(|_| Err(std::io::Error::other("the copy failed")));
            state.backup_inflight.borrow_mut().remove(&path);
            state.backup_done(&path, &folder, result, mount);
            if state.backup_again.borrow_mut().remove(&path) {
                state.run_backup(path, false, mount);
            }
        });
    }

    fn backup_done(self: &Rc<Self>, path: &Path, folder: &Path, result: std::io::Result<backup::Outcome>, mount: bool) {
        // The folder changed or the flag went while the copy ran.
        if self.backup_folder.borrow().as_deref() != Some(folder) || !self.is_backed_up(path) {
            return;
        }
        let name = file_label(&path.to_path_buf());
        match result {
            Ok(backup::Outcome::Copied(copied)) => {
                if let Some(first) = copied.clashes.first()
                    && self.backup_clash_warned.borrow_mut().insert(path.to_path_buf())
                {
                    let more = match copied.clashes.len() - 1 {
                        0 => String::new(),
                        1 => " and 1 more file".into(),
                        n => format!(" and {n} more files"),
                    };
                    self.toast(&format!(
                        "Backup of {name}: {}{more} not copied — the backup folder already has a different file there",
                        first.display()
                    ));
                }
                self.record_backup(path, copied);
                self.backup_warned.set(false);
                self.persist_settings();
            }
            Ok(backup::Outcome::Interrupted(err)) => {
                self.mark_interrupted(path);
                self.persist_settings();
                if !self.backup_warned.replace(true) {
                    self.toast(&format!("Backup of {name} was cut off, will retry: {err}"));
                }
            }
            Ok(backup::Outcome::SourceMissing) => {
                // Nothing to retry until the document is back (and saved).
                if let Some(e) = self.backups.borrow_mut().iter_mut().find(|e| e.path == path) {
                    e.pending = false;
                }
                self.persist_settings();
            }
            Ok(backup::Outcome::Changed) => {
                if let Some(e) = self.backups.borrow_mut().iter_mut().find(|e| e.path == path) {
                    e.pending = false;
                }
                self.persist_settings();
                if self.backup_declined.borrow().contains(path) {
                    return;
                }
                self.ask_replace_backup(path.to_path_buf(), &name);
            }
            Err(err) => {
                if err.kind() == std::io::ErrorKind::NotFound
                    && mount
                    && !self.backup_mount_tried.replace(true)
                    && let Some(uri) = doc::gvfs_share_uri(folder)
                {
                    return self.mount_backup_share(&uri);
                }
                if !self.backup_warned.replace(true) {
                    self.toast(&format!("Backup of {name} failed, will retry: {err}"));
                }
            }
        }
    }

    /// The copy in the backup folder is not the one Bindle wrote last.
    fn ask_replace_backup(self: &Rc<Self>, path: PathBuf, name: &str) {
        let dialog = adw::AlertDialog::new(
            Some("Replace Backup Copy?"),
            Some(&format!(
                "The copy of “{name}” in the backup folder was changed outside Bindle, \
                 or is another file with the same name. Replacing it loses that version."
            )),
        );
        dialog.add_responses(&[("keep", "_Keep It"), ("replace", "_Replace")]);
        dialog.set_response_appearance("replace", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("keep"));
        dialog.set_close_response("keep");
        let state = self.clone();
        dialog.choose(Some(&self.window), gio::Cancellable::NONE, move |response| {
            if response == "replace" {
                state.run_backup(path, true, true);
            } else {
                state.backup_declined.borrow_mut().insert(path);
            }
        });
    }

    /// Mount the share the backup folder lives on (a remembered smb://
    /// folder is just missing until something mounts it), then copy again.
    fn mount_backup_share(self: &Rc<Self>, uri: &str) {
        let op = gtk4::MountOperation::new(Some(&self.window));
        let state = self.clone();
        let name = uri.to_string();
        gio::File::for_uri(uri).mount_enclosing_volume(
            gio::MountMountFlags::NONE,
            Some(&op),
            gio::Cancellable::NONE,
            move |result| match result {
                Err(err)
                    if !err.matches(gio::IOErrorEnum::AlreadyMounted)
                        && !err.matches(gio::IOErrorEnum::Cancelled)
                        && !err.matches(gio::IOErrorEnum::FailedHandled) =>
                {
                    state.toast(&format!("Could not connect to the backup folder {name}: {}", err.message()));
                }
                Err(err) if !err.matches(gio::IOErrorEnum::AlreadyMounted) => {}
                _ => {
                    // gvfsd-fuse publishes the directory a moment later.
                    let folder = state.backup_folder.borrow().clone();
                    let state = state.clone();
                    glib::spawn_future_local(async move {
                        if let Some(folder) = folder {
                            let _ = gio::spawn_blocking(move || doc::wait_for_path(&folder)).await;
                        }
                        // The copy that found the share missing is still
                        // pending, so this reruns it too.
                        state.retry_pending_backups();
                    });
                }
            },
        );
    }

    /// At quit: copies still pending (a save just now, or failed earlier)
    /// get one last try, waited for — the process ends right after. Bounded,
    /// since the folder may be on a share that hangs; never mounts or asks.
    fn backup_before_quit(&self) {
        if !self.backup_on_save.get() {
            return;
        }
        let Some(folder) = self.backup_folder.borrow().clone() else { return };
        // A copy a save started may still be running on the worker pool;
        // `backup::copy` takes a lock, so this one waits for it, then finds
        // the copy already holds the same bytes and records its stamp — the
        // worker's own result would never be handled, the main loop is done.
        let jobs: Vec<backup::Job> = {
            let backups = self.backups.borrow();
            let mount = self.backup_mount.borrow();
            backups
                .iter()
                .filter(|e| e.pending)
                .map(|e| backup::Job::for_entry(e, &folder, mount.as_deref(), &backups, false))
                .collect()
        };
        if jobs.is_empty() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for job in jobs {
                let result = backup::copy(&job);
                if tx.send((job.src, result)).is_err() {
                    return;
                }
            }
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) {
            let Ok((path, result)) = rx.recv_timeout(left) else { break };
            match result {
                Ok(backup::Outcome::Copied(copied)) => self.record_backup(&path, copied),
                Ok(backup::Outcome::Interrupted(_)) => self.mark_interrupted(&path),
                _ => {}
            }
        }
    }

    /// A copy landed: its stamp and the files written beside it.
    fn record_backup(&self, path: &Path, copied: backup::Copied) {
        if let Some(e) = self.backups.borrow_mut().iter_mut().find(|e| e.path == path) {
            e.stamp = Some(copied.stamp);
            e.assets = copied.assets;
            e.pending = false;
            e.interrupted = false;
        }
        // Settings from before the mount point was recorded: take it from
        // the first copy that lands.
        let mut mount = self.backup_mount.borrow_mut();
        if mount.is_none() {
            *mount = copied.mount;
        }
    }

    /// The copy failed halfway: what is at the target is ours, half written.
    fn mark_interrupted(&self, path: &Path) {
        if let Some(e) = self.backups.borrow_mut().iter_mut().find(|e| e.path == path) {
            e.interrupted = true;
            e.pending = true;
        }
    }

    /// "New Folder…" for the menu's row: a subfolder of a folder, a folder
    /// to hold a document (beside where it is now), or a top-level one.
    fn new_folder_dialog(self: &Rc<Self>) {
        let target = self.files_menu_target.borrow().clone();
        let parent = match &target {
            Some(FileItem::Folder(id)) => Some(*id),
            Some(FileItem::File(id)) => self.collections.borrow().parent(*id),
            _ => None,
        };
        let heading = if parent.is_some() && matches!(target, Some(FileItem::Folder(_))) {
            "New Subfolder"
        } else {
            "New Folder"
        };
        self.folder_name_dialog(heading, "", "_Create", move |s, name| {
            let Some(new) = s.collections.borrow_mut().add_folder(parent, &name) else { return };
            match target {
                Some(FileItem::Recent(path)) => return s.file_into(&path, Place::Into(new)),
                Some(FileItem::File(id)) => {
                    s.collections.borrow_mut().move_node(id, Place::Into(new));
                }
                _ => {}
            }
            s.collections_changed();
        });
    }

    fn folder_name_dialog(
        self: &Rc<Self>,
        heading: &str,
        initial: &str,
        ok: &str,
        then: impl FnOnce(&Rc<App>, String) + 'static,
    ) {
        let dialog = adw::AlertDialog::new(Some(heading), None);
        dialog.add_responses(&[("cancel", "_Cancel"), ("ok", ok)]);
        dialog.set_response_appearance("ok", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("ok"));
        dialog.set_close_response("cancel");
        let entry = gtk4::Entry::builder()
            .text(initial)
            .placeholder_text("Folder name")
            .activates_default(true)
            .build();
        dialog.set_extra_child(Some(&entry));
        dialog.set_response_enabled("ok", !initial.trim().is_empty());
        let d = dialog.clone();
        entry.connect_changed(move |e| d.set_response_enabled("ok", !e.text().trim().is_empty()));
        dialog.set_focus(Some(&entry));
        let state = self.clone();
        let field = entry.clone();
        dialog.choose(Some(&self.window), gio::Cancellable::NONE, move |response| {
            let name = field.text().trim().to_string();
            if response == "ok" && !name.is_empty() {
                then(&state, name);
            }
        });
    }

    /// Delete a folder — only the list entry; its documents go back to the
    /// recent list. Asks first when it holds anything.
    fn delete_folder(self: &Rc<Self>, id: u64) {
        let (name, files, empty) = {
            let tree = self.collections.borrow();
            let Some(f) = tree.folder(id) else { return };
            (f.name.clone(), tree.count_files(id), f.children.is_empty())
        };
        let delete = move |s: &Rc<App>| {
            let freed = s.collections.borrow_mut().delete_folder(id);
            s.return_to_recent(freed);
            s.collections_changed();
        };
        if empty {
            return delete(self);
        }
        let body = match files {
            0 => "Its subfolders are deleted too. Files on disk are not touched.".to_string(),
            1 => "The document in it returns to Recent. Files on disk are not touched.".to_string(),
            n => format!("The {n} documents in it return to Recent. Files on disk are not touched."),
        };
        let dialog = adw::AlertDialog::new(Some(&format!("Delete Folder “{name}”?")), Some(&body));
        dialog.add_responses(&[("cancel", "_Cancel"), ("delete", "_Delete")]);
        dialog.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        let state = self.clone();
        dialog.choose(Some(&self.window), gio::Cancellable::NONE, move |response| {
            if response == "delete" {
                delete(&state);
            }
        });
    }

    /// "Locate…" for a filed document that went missing: point the entry at
    /// the file where it is now. It keeps its folder, place and pin.
    fn locate_dialog(self: &Rc<Self>, id: u64) {
        let Some(old) = self.collections.borrow().file(id).map(|f| f.path.clone()) else { return };
        let dialog = gtk4::FileDialog::builder()
            .title(format!("Locate {}", file_label(&old)))
            .modal(true)
            .build();
        let state = self.clone();
        dialog.open(Some(&self.window), gio::Cancellable::NONE, move |res| {
            let Some(path) = state.picked_path(res) else { return };
            state.missing_files.borrow_mut().remove(&old);
            if let Some(entry) = state.backups.borrow_mut().iter_mut().find(|e| e.path == old) {
                entry.path = path.clone();
            }
            state.collections.borrow_mut().relocate(id, path);
            state.collections_changed();
            state.persist_settings();
        });
    }

    /// Size the Files panel to `FILES_ROWS` rows, once per install (and once
    /// for settings from before the history grew past 10). Measured from real
    /// rows, so it follows the font; capped at half the sidebar so Insert
    /// and Preview keep room. Vertical layout only — in the horizontal one
    /// the divider is a width. With no rows yet it waits for a later launch.
    fn fit_files_panel(self: &Rc<Self>) {
        if self.files_fitted.get() || !self.show_files.get() || self.horizontal.get() {
            return;
        }
        let state = self.clone();
        let tries = Cell::new(0);
        self.sidebar.add_tick_callback(move |_, _| {
            tries.set(tries.get() + 1);
            let first = state.files_view.first_child();
            let ready = first.as_ref().is_some_and(|r| r.height() > 0)
                && state.files_scroll.height() > 0;
            let Some(first) = first.filter(|_| ready) else {
                return if tries.get() < 60 { glib::ControlFlow::Continue } else { glib::ControlFlow::Break };
            };
            // Row pitch includes any spacing between rows, which the row's
            // own height does not.
            let pitch = first
                .next_sibling()
                .and_then(|second| second.compute_bounds(&first))
                .map_or(first.height(), |b| b.y() as i32);
            let padding = 6;
            let header = state.files_panel.height() - state.files_scroll.height();
            let want = header + padding + FILES_ROWS * pitch;
            let cap = state.sidebar.height() / 2;
            state.sidebar.set_position(want.min(cap).max(120));
            state.files_fitted.set(true);
            state.persist_settings();
            glib::ControlFlow::Break
        });
    }

    /// Re-stamp after writing the document ourselves.
    fn restamp(&self) {
        self.disk_stamp.set(self.source.borrow().text_file().and_then(|f| doc::disk_stamp(&f)));
        self.disk_banner.set_revealed(false);
    }

    /// Compare the open file with what we last read or wrote, and raise the
    /// banner when another program changed it. The stat runs on a worker
    /// thread (an unreachable share hangs it) and its answer is dropped if
    /// the document was replaced or re-saved meanwhile.
    fn check_disk_changes(self: &Rc<Self>) {
        let Some(file) = self.source.borrow().text_file() else { return };
        let Some(known) = self.disk_stamp.get() else { return };
        if self.disk_checking.replace(true) {
            return;
        }
        let seq = self.doc_gen.get();
        let state = self.clone();
        glib::spawn_future_local(async move {
            let now = gio::spawn_blocking(move || doc::disk_stamp(&file)).await.ok().flatten();
            state.disk_checking.set(false);
            if state.doc_gen.get() != seq || state.disk_stamp.get() != Some(known) {
                return;
            }
            match now {
                Some(now) if now == known => {}
                Some(_) => {
                    state.disk_banner.set_title("This file was changed by another program");
                    state.disk_banner.set_button_label(Some("Reload"));
                    state.disk_banner.set_revealed(true);
                }
                // Gone or moved; saving writes it back, so nothing to offer.
                None => {
                    state.disk_banner.set_title("This file was deleted or moved — saving recreates it");
                    state.disk_banner.set_button_label(None);
                    state.disk_banner.set_revealed(true);
                }
            }
        });
    }

    /// Sync the store's entry for the current document with the live
    /// collapsed set and view mode: MRU order, capped. No-op while the
    /// remember-folds toggle is off.
    fn sync_doc_state(&self) {
        if !self.remember_folds.get() {
            return;
        }
        let Some(path) = self.source.borrow().container().map(Path::to_path_buf) else {
            return;
        };
        let mut collapsed: Vec<String> = self.collapsed.borrow().iter().cloned().collect();
        collapsed.sort();
        let mut store = self.doc_state.borrow_mut();
        // The position is only taken when the document is left
        // (`remember_position`): right after a load the views have not been
        // laid out yet and would report the top.
        let old = store.iter().position(|d| d.path == path).map(|i| store.remove(i));
        let (cursor, editor_top, preview_top) =
            old.map_or((0, 0, 0), |d| (d.cursor, d.editor_top, d.preview_top));
        store.insert(
            0,
            DocState { path, collapsed, view: self.view_mode.get(), cursor, editor_top, preview_top },
        );
        store.truncate(DOC_STATE_MAX);
    }

    /// Record where the current document was left — cursor, and the first
    /// visible line of the editor and the preview — so reopening it (from the
    /// Files panel, or next session) comes back to the same spot. A view
    /// that is not on screen keeps what was recorded before.
    fn remember_position(&self) {
        if !self.remember_folds.get() {
            return;
        }
        self.sync_doc_state();
        let Some(path) = self.source.borrow().container().map(Path::to_path_buf) else {
            return;
        };
        let mut store = self.doc_state.borrow_mut();
        let Some(doc) = store.iter_mut().find(|d| d.path == path) else {
            return;
        };
        doc.cursor = self.buffer.iter_at_mark(&self.buffer.get_insert()).offset();
        if self.editor.is_mapped() {
            doc.editor_top = top_display_line(&self.editor).0.offset();
        }
        if self.preview.is_mapped() {
            if let Some(top) = self.preview_top_source() {
                doc.preview_top = top;
            }
        }
    }

    /// The source char offset behind the preview's top display line, or the
    /// first mapped one below it (a blank line has none). By `source_span`,
    /// not `source_offset`, which at a heading's `▾ ` or a bullet borrows
    /// the block above and came back one block too high; table rows by
    /// their recorded row.
    fn preview_top_source(&self) -> Option<i32> {
        let (mut start, mut end) = top_display_line(&self.preview);
        for _ in 0..50 {
            let (a, b) = (start.offset(), end.offset());
            let row = self.preview_table_rows.borrow().iter()
                .find(|r| r.start <= a && a <= r.end)
                .map(|r| r.source);
            let found = match row {
                Some(source) => source,
                None if a < b => self.preview_map.borrow().source_span(a, b).map(|(s, _)| s),
                None => None,
            };
            if found.is_some() {
                return found;
            }
            if !self.preview.forward_display_line(&mut start) {
                return None;
            }
            end = start;
            if !end.ends_line() {
                self.preview.forward_display_line_end(&mut end);
            }
        }
        None
    }

    /// Open a link destination with the system default application.
    fn open_link(self: &Rc<Self>, dest: &str) {
        if external_link(dest) {
            gtk4::UriLauncher::new(dest).launch(
                Some(&self.window),
                gio::Cancellable::NONE,
                |_| {},
            );
            return;
        }
        if dest.starts_with('#') {
            return;
        }
        let clean = bundle::decode_dest(dest);
        let source = self.source.borrow().clone();
        if matches!(source, DocSource::Pack { .. }) {
            return self.open_pack_attachment(&clean);
        }
        let raw = Path::new(&clean);
        let path = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            match source.preview_base() {
                Some(base) => base.join(raw),
                None => return self.toast("Save the document first to resolve relative links"),
            }
        };
        // No exists() check first: a stat on a dead share would hang the
        // window. The launch fails asynchronously instead, and says so.
        let state = self.clone();
        gtk4::FileLauncher::new(Some(&gio::File::for_path(&path))).launch(
            Some(&self.window),
            gio::Cancellable::NONE,
            move |result| {
                if let Err(err) = result {
                    if err.matches(gio::IOErrorEnum::NotFound) {
                        state.toast(&format!("Not found: {}", path.display()));
                    } else if !err.matches(gtk4::DialogError::Dismissed) {
                        state.toast(&format!("Could not open {}: {}", path.display(), err.message()));
                    }
                }
            },
        );
    }

    /// Open an attachment of a .textpack: extracted to a read-only temp copy
    /// (after a one-time explanation) and handed to the default application.
    /// Attachments staged from disk open their live original instead.
    fn open_pack_attachment(self: &Rc<Self>, rel: &str) {
        let Some(asset) = self.asset_source(rel) else {
            return self.toast(&format!("Not found in the pack: {rel}"));
        };
        if let bundle::AssetSource::File(path) = &asset {
            gtk4::FileLauncher::new(Some(&gio::File::for_path(path))).launch(
                Some(&self.window),
                gio::Cancellable::NONE,
                |_| {},
            );
            return;
        }
        let bundle::AssetSource::Bytes(bytes) = asset else {
            return;
        };
        // Scope by a hash of the full pack path: two same-named packs must
        // not overwrite each other's extracted copies.
        let scope = self
            .source
            .borrow()
            .container()
            .map(|p| {
                use std::hash::{Hash, Hasher};
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                p.hash(&mut hasher);
                format!("{:016x}", hasher.finish())
            })
            .unwrap_or_else(|| "pack".to_string());
        let rel = rel.to_string();
        let state = self.clone();
        self.explain_attachments_then(Box::new(move || {
            match bundle::extract_readonly_temp(&scope, &rel, &bytes) {
                Ok(path) => {
                    gtk4::FileLauncher::new(Some(&gio::File::for_path(&path))).launch(
                        Some(&state.window),
                        gio::Cancellable::NONE,
                        |_| {},
                    );
                }
                Err(err) => state.toast(&format!("Could not open the attachment: {err}")),
            }
        }));
    }

    /// One-time note about the read-only attachment model, then `then`.
    fn explain_attachments_then(self: &Rc<Self>, then: Box<dyn FnOnce()>) {
        self.refresh_notes();
        if !self.show_attachment_note.get() {
            return then();
        }
        let dialog = adw::AlertDialog::new(
            Some("Attachments Open as Read-Only Copies"),
            Some(
                "Files inside a .textpack open as read-only copies. \
                 To edit one: right-click its link, save it somewhere, \
                 edit that copy, then attach it again.",
            ),
        );
        dialog.add_responses(&[("never", "Don't Show _Again"), ("ok", "_OK")]);
        dialog.set_default_response(Some("ok"));
        dialog.set_close_response("ok");
        let state = self.clone();
        dialog.choose(Some(&self.window), gio::Cancellable::NONE, move |response| {
            if response.as_str() == "never" {
                state.show_attachment_note.set(false);
                state.persist_settings();
            }
            then();
        });
    }

    /// Right-click on a preview link: save a copy of the referenced file.
    fn save_attachment_dialog(self: &Rc<Self>, dest: &str) {
        if external_link(dest) || dest.starts_with('#') {
            return;
        }
        let clean = bundle::decode_dest(dest);
        let Some(asset) = self.asset_source(&clean) else {
            return self.toast(&format!("Not found: {clean}"));
        };
        let name = Path::new(&clean)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "attachment".to_string());
        let dialog = gtk4::FileDialog::builder()
            .title("Save Attachment")
            .initial_name(name)
            .build();
        let state = self.clone();
        dialog.save(Some(&self.window), gio::Cancellable::NONE, move |result| {
            if let Some(path) = state.picked_path(result) {
                // A worker does the copy, which may be large or cross a share.
                let state = state.clone();
                let asset = asset.clone();
                glib::spawn_future_local(async move {
                    let name =
                        path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                    let written = gio::spawn_blocking(move || match &asset {
                        bundle::AssetSource::Bytes(bytes) => doc::write_atomic(&path, bytes),
                        bundle::AssetSource::File(src) => copy_atomic(src, &path),
                    })
                    .await;
                    match written {
                        Ok(Ok(())) => state.toast_saved(&name),
                        Ok(Err(err)) => state.toast(&format!("Could not save: {err}")),
                        Err(_) => state.toast("Could not save"),
                    }
                });
            }
        });
    }

    /// Click in the preview: move the editor cursor to the matching source
    /// position; a selection (e.g. a double-clicked word) selects the
    /// matching source range. Runs from an idle so the preview's own click
    /// handling (word selection) has already happened.
    fn sync_editor_to_preview(&self, x: f64, y: f64) {
        let map = self.preview_map.borrow();
        let max = self.buffer.char_count();
        if let Some((start, end)) = self.preview.buffer().selection_bounds() {
            let bounds = (
                map.source_offset(start.offset()),
                map.source_offset(end.offset()),
            );
            if let (Some(a), Some(b)) = bounds {
                if a < b && b <= max {
                    let end = self.buffer.iter_at_offset(b);
                    let start = self.buffer.iter_at_offset(a);
                    self.syncing_cursor.set(true);
                    self.buffer.select_range(&start, &end);
                    self.syncing_cursor.set(false);
                    // Mirror the selection but keep focus on the preview, so
                    // Ctrl+C copies the word just selected there.
                    self.preview_leads();
                    self.editor
                        .scroll_to_mark(&self.buffer.get_insert(), 0.0, true, 0.0, 0.5);
                    return;
                }
            }
        }
        let (bx, by) = self
            .preview
            .window_to_buffer_coords(gtk4::TextWindowType::Widget, x as i32, y as i32);
        // Beside the text (margin, past a line's end) GTK has no character
        // under the point; its own click handling has already put the
        // preview's cursor on the nearest one, so go by that.
        let preview = self.preview.buffer();
        let iter = self
            .preview
            .iter_at_location(bx, by)
            .unwrap_or_else(|| preview.iter_at_mark(&preview.get_insert()));
        let Some(source) = map.source_offset(iter.offset()) else {
            return;
        };
        let iter = self.buffer.iter_at_offset(source.min(max));
        self.syncing_cursor.set(true);
        self.buffer.place_cursor(&iter);
        self.syncing_cursor.set(false);
        self.center_editor_on_cursor();
    }

    /// Center the editor vertically on its cursor and focus it.
    fn center_editor_on_cursor(&self) {
        self.preview_leads();
        self.editor
            .scroll_to_mark(&self.buffer.get_insert(), 0.0, true, 0.0, 0.5);
        self.editor.grab_focus();
    }

    // --- View mode ---

    /// Apply the two panel toggles: the Insert list, the preview, and the
    /// sidebar itself, which goes away once both are hidden so the main view
    /// gets the whole window. In view mode the bottom slot holds the editor,
    /// which the preview toggle has no business hiding.
    fn apply_panels(self: &Rc<Self>) {
        self.apply_panels_then_render(true);
    }

    /// `render` is false only on document load, where the caller renders once
    /// itself straight afterwards — and from the top rather than holding the
    /// previous document's scroll position.
    fn apply_panels_then_render(self: &Rc<Self>, render: bool) {
        // Non-markdown documents override both toggles off without changing
        // them, so the next markdown file gets the layout back.
        let usable = self.doc_kind().uses_panels();
        let insert = self.show_insert.get() && usable;
        let bottom = self.show_preview.get() && usable;
        // Files is navigation, not a view of the document, so it stays for
        // every kind.
        // The filter shows a hidden panel for as long as it is open, and a
        // double-click's length more when a click on a match closes it.
        let files = self.show_files.get() || self.files_filtering.get() || self.files_shielded.get();
        self.files_panel.set_visible(files);
        self.top_panel.set_visible(insert);
        self.bottom_panel.set_visible(bottom);
        self.lower.set_visible(insert || bottom);
        self.sidebar.set_visible(files || insert || bottom);
        // Editing skips the render while the preview is hidden, so what is
        // in its buffer is stale by the time it comes back.
        if render && self.preview_visible() {
            self.render_preview(true);
        }
    }

    /// Whether the preview is on screen at all: it sits in the sidebar's
    /// bottom slot unless toggled off, and in view mode it is the main view —
    /// which is the one place a hidden panel still shows the preview.
    fn preview_visible(&self) -> bool {
        (self.show_preview.get() && self.doc_kind().uses_panels()) || self.view_mode.get()
    }

    /// Set view mode programmatically, keeping the win.view-mode action state
    /// (and the bound header toggle) in sync.
    /// The view mode opening `path` settles on: the remembered one, else the
    /// open-in-view setting; view mode is never dropped on open.
    fn view_mode_for(&self, path: &Path) -> bool {
        let remembered = self
            .remember_folds
            .get()
            .then(|| self.doc_state.borrow().iter().find(|d| d.path == path).map(|d| d.view))
            .flatten();
        remembered.unwrap_or_else(|| self.view_mode.get() || self.open_in_view.get())
    }

    /// Settle the layout for the document a fresh window is about to open,
    /// before it is shown. Entering view mode moves the editor, and moving
    /// it in the first moments after it takes focus crashes GTK 4.22's
    /// Wayland input method: until the compositor's text-input object is
    /// bound, focus-out leaves `global->current` pointing at the editor's IM
    /// context, which the move frees, and the next text-input event
    /// dereferences it. The open completion then finds nothing to change.
    fn preset_view_mode(self: &Rc<Self>, path: &Path) {
        self.set_view_mode(self.view_mode_for(path) && DocKind::of(path).uses_panels());
    }

    /// Focus whatever fills the main slot (the editor whenever it is shown).
    fn focus_main(&self) {
        if self.view_mode.get() && !self.show_preview.get() {
            self.preview.grab_focus();
        } else {
            self.editor.grab_focus();
        }
    }

    fn set_view_mode(self: &Rc<Self>, view: bool) {
        // There is nothing to switch *to* without a rendered preview. Caught
        // here rather than at the call sites because three of them ask for
        // view mode from remembered or global state, not from a click.
        let view = view && self.doc_kind().uses_panels();
        if self.view_mode.get() == view {
            return;
        }
        if let Some(action) = self.window.lookup_action("view-mode") {
            if let Some(action) = action.downcast_ref::<gio::SimpleAction>() {
                action.set_state(&view.to_variant());
            }
        }
        self.set_line_hover(None);
        self.apply_view_mode(view);
    }

    /// Put `main` into the pane holding the document's main widget: hpaned's
    /// end child in the default layout, its start child in horizontal layout.
    fn set_main_widget(&self, main: Option<&gtk4::ScrolledWindow>) {
        if self.horizontal.get() {
            self.hpaned.set_start_child(main);
        } else {
            self.hpaned.set_end_child(main);
        }
    }

    /// Swap the preview and the editor between the main pane and the
    /// sidebar's bottom slot. The paned positions are untouched.
    fn apply_view_mode(self: &Rc<Self>, view: bool) {
        if self.view_mode.replace(view) == view {
            return;
        }
        self.set_main_widget(None);
        if view {
            self.bottom_panel.remove(&self.preview_scroll);
            self.editor_scroll.set_size_request(-1, -1);
            self.bottom_panel.append(&self.editor_scroll);
            self.preview_scroll.set_size_request(320, -1);
            self.set_main_widget(Some(&self.preview_scroll));
            self.bottom_label.set_text("Editor");
        } else {
            self.bottom_panel.remove(&self.editor_scroll);
            self.preview_scroll.set_size_request(-1, -1);
            self.bottom_panel.append(&self.preview_scroll);
            self.editor_scroll.set_size_request(320, -1);
            self.set_main_widget(Some(&self.editor_scroll));
            self.bottom_label.set_text("Preview");
        }
        // No side panel: the toggle just swaps what fills the window, and the
        // other view is hidden along with the slot it moved into. The preview
        // stopped rendering while it was out of sight, so it comes back to
        // the main slot stale.
        if view && !self.show_preview.get() {
            self.render_preview(false);
        }
        self.focus_main();
    }

    /// Rearrange the paneds: the default layout is the sidebar (files over
    /// insert over preview) left, main pane right; horizontal layout is main
    /// pane on top with the sidebar's panels side by side below.
    fn apply_horizontal(&self, horizontal: bool) {
        if self.horizontal.get() == horizontal {
            return;
        }
        let main = if self.view_mode.get() {
            self.preview_scroll.clone()
        } else {
            self.editor_scroll.clone()
        };
        self.hpaned.set_start_child(gtk4::Widget::NONE);
        self.hpaned.set_end_child(gtk4::Widget::NONE);
        self.horizontal.set(horizontal);
        if horizontal {
            self.hpaned.set_orientation(gtk4::Orientation::Vertical);
            self.sidebar.set_orientation(gtk4::Orientation::Horizontal);
            self.lower.set_orientation(gtk4::Orientation::Horizontal);
            self.hpaned.set_start_child(Some(&main));
            self.hpaned.set_end_child(Some(&self.sidebar));
            self.hpaned.set_resize_start_child(true);
            self.hpaned.set_resize_end_child(false);
            self.sidebar.set_size_request(-1, 150);
        } else {
            self.hpaned.set_orientation(gtk4::Orientation::Horizontal);
            self.sidebar.set_orientation(gtk4::Orientation::Vertical);
            self.lower.set_orientation(gtk4::Orientation::Vertical);
            self.hpaned.set_start_child(Some(&self.sidebar));
            self.hpaned.set_end_child(Some(&main));
            self.hpaned.set_resize_start_child(false);
            self.hpaned.set_resize_end_child(true);
            self.sidebar.set_size_request(200, -1);
        }
    }

    // --- Document state ---

    fn load_text(self: &Rc<Self>, text: &str, source: DocSource) {
        // Still the outgoing document's source and views.
        self.remember_position();
        self.doc_gen.set(self.doc_gen.get().wrapping_add(1));
        self.editor_hold.cancel();
        self.preview_hold.cancel();
        self.loading.set(true);
        // Toggling undo off clears the history of the previous document.
        self.buffer.set_enable_undo(false);
        self.buffer.set_text(text);
        self.buffer.set_enable_undo(true);
        // set_text leaves the right-gravity insert mark at the buffer end;
        // start new documents at the top.
        self.buffer.place_cursor(&self.buffer.start_iter());
        self.loading.set(false);
        *self.source.borrow_mut() = source;
        self.staged_assets.borrow_mut().clear();
        *self.saved_refs.borrow_mut() = self.asset_refs(text);
        self.forget_asset_reads();
        self.restore_position();
        {
            // Restore this document's remembered folds; unknown keys are
            // pruned by the next render.
            let mut collapsed = self.collapsed.borrow_mut();
            collapsed.clear();
            if let Some(path) = self.source.borrow().container().filter(|_| self.remember_folds.get())
            {
                if let Some(doc) = self.doc_state.borrow().iter().find(|d| d.path == path) {
                    collapsed.extend(doc.collapsed.iter().cloned());
                }
            }
        }
        self.doc_allows_remote.set(false);
        // The caller stamps a document read from disk; anything else has no
        // file to watch.
        self.disk_stamp.set(None);
        self.disk_banner.set_revealed(false);
        self.modified.set(false);
        self.update_title();
        self.apply_kind_layout(false);
        // Same reason `schedule_preview` skips: rendering a preview nobody
        // can see is pure cost, and whatever reveals it renders first.
        if self.preview_visible() {
            self.render_preview(false);
        } else {
            self.forget_preview_sections();
        }
        // The buffer holds a different document now; nothing about the old
        // one's highlighting carries over.
        self.reset_highlight();
        self.apply_highlight();
        // Not the editor unconditionally: in view mode with the Preview panel
        // off it is hidden, and focus would land nowhere.
        self.focus_main();
    }

    /// Put the cursor and the editor back where `remember_position` left this
    /// document, and queue the preview's spot for the render that follows.
    /// The cursor moves under `loading`, so it doesn't count as an edit or
    /// make the preview follow it.
    fn restore_position(&self) {
        self.restore_preview_top.set(None);
        let Some(path) = self.source.borrow().container().filter(|_| self.remember_folds.get())
            .map(Path::to_path_buf)
        else {
            return;
        };
        let Some((cursor, editor_top, preview_top)) = self
            .doc_state
            .borrow()
            .iter()
            .find(|d| d.path == path)
            .map(|d| (d.cursor, d.editor_top, d.preview_top))
        else {
            return;
        };
        let total = self.buffer.char_count();
        self.loading.set(true);
        self.buffer.place_cursor(&self.buffer.iter_at_offset(cursor.clamp(0, total)));
        self.loading.set(false);
        if editor_top > 0 && editor_top < total {
            // A display line start, so a wrapped paragraph resumes mid-way.
            let iter = self.buffer.iter_at_offset(editor_top);
            let mark = match self.buffer.mark("restore-top") {
                Some(mark) => {
                    self.buffer.move_mark(&mark, &iter);
                    mark
                }
                None => self.buffer.create_mark(Some("restore-top"), &iter, true),
            };
            hold_mark_scroll(&self.editor, &mark, &[&self.editor_touched], &self.editor_hold, || {});
        }
        self.restore_preview_top.set((preview_top > 0).then_some(preview_top));
    }

    /// The document kind decides the layout: markdown gets the panels and
    /// wrapped lines, plain kinds get the editor alone, and NFO/DIZ art
    /// additionally needs its exact line widths (the preview used to be the
    /// only unwrapped view of it; now the editor is). `render` as in
    /// `apply_panels_then_render`.
    fn apply_kind_layout(self: &Rc<Self>, render: bool) {
        let kind = self.doc_kind();
        self.apply_wrap();
        self.set_view_mode(self.view_mode.get() && kind.uses_panels());
        self.update_kind_actions();
        self.apply_panels_then_render(render);
    }

    /// Only a render refreshes the section list; without one the previous
    /// document's sections would keep the fold button live over a preview
    /// that is not on screen.
    fn forget_preview_sections(&self) {
        self.preview_sections.borrow_mut().clear();
        self.update_fold_btn();
    }

    /// Save As gave the same text a different kind (Untitled → notes.yaml,
    /// notes.txt → notes.md): re-apply everything `load_text` derives from
    /// the kind, instead of keeping the old layout until the file is reopened.
    fn kind_changed(self: &Rc<Self>) {
        self.apply_kind_layout(true);
        if !self.preview_visible() {
            self.forget_preview_sections();
        }
        self.reset_highlight();
        self.apply_highlight();
    }

    fn new_file(self: &Rc<Self>) {
        let state = self.clone();
        self.guard_unsaved(Box::new(move || {
            // Invalidate any in-flight async open so a slow read from a
            // hung mount can't replace the fresh document later.
            state.open_seq.set(state.open_seq.get().wrapping_add(1));
            state.load_text("", DocSource::None);
            state.set_view_mode(false);
        }));
    }

    fn open_path(self: &Rc<Self>, path: &Path) {
        self.open_path_inner(path, OpenTry::First, self.edit_seq.get());
    }

    /// Only the first try mounts the gvfs share a missing path lives on; the
    /// retry after mounting doesn't, so a share that comes up without the
    /// file reports the error instead of looping.
    ///
    /// `edits` is `edit_seq` as of the unsaved-changes check that let this
    /// open go ahead; edits made after it are asked about again.
    fn open_path_inner(self: &Rc<Self>, path: &Path, attempt: OpenTry, edits: u64) {
        // Classify and read on a worker thread: any stat or read can block
        // for minutes on an unreachable FUSE/network mount, which would
        // freeze the main loop. A stale completion (a newer open started
        // meanwhile) is dropped via open_seq.
        let path = path.to_path_buf();
        let seq = self.open_seq.get().wrapping_add(1);
        self.open_seq.set(seq);
        let state = self.clone();
        glib::spawn_future_local(async move {
            let p = path.clone();
            let loaded = gio::spawn_blocking(move || {
                if attempt == OpenTry::AfterMount {
                    doc::wait_for_path(&p);
                }
                let read = if bundle::is_bundle(&p) {
                    bundle::open_bundle(&p).map(|(text, text_name, legacy)| {
                        (text, DocSource::Bundle { dir: p.clone(), text_name }, legacy)
                    })
                } else if bundle::is_pack(&p) {
                    bundle::open_pack(&p)
                        .map(|(text, info, legacy)| (text, DocSource::Pack { path: p.clone(), info }, legacy))
                } else if odf::is_odt(&p) {
                    odf::import(&p).map(|text| (text, DocSource::Odt { path: p.clone() }, None))
                } else if bundle::looks_like_zip(&p)
                    && let Ok((text, info, legacy)) = bundle::open_unnamed_pack(&p)
                {
                    // A pack without the extension (a portal save can't add
                    // it); any other zip — even one holding a text.txt —
                    // falls through to the text error.
                    Ok((text, DocSource::Pack { path: p.clone(), info }, legacy))
                } else {
                    doc::read_text(&p)
                        .map(|(text, legacy)| (text, DocSource::Plain(p.clone()), legacy))
                }
                .map(|(text, source, legacy)| {
                    let stamp = source.text_file().and_then(|f| doc::disk_stamp(&f));
                    (text, source, legacy, stamp)
                });
                // Not found in a folder that is still there: deleted or
                // moved for good. A missing folder is more likely a share or
                // drive that is not attached right now, so that is no proof.
                let gone = matches!(&read, Err(e) if e.kind() == std::io::ErrorKind::NotFound)
                    && p.parent().is_some_and(Path::is_dir);
                (read, gone)
            })
            .await;
            if state.open_seq.get() != seq {
                return;
            }
            match loaded {
                Ok((Ok(opened), _)) => {
                    // A filed document that was missing is back.
                    state.missing_files.borrow_mut().remove(&path);
                    if state.edit_seq.get() == edits {
                        return state.finish_open(&path, opened);
                    }
                    // Typed into the current document while the read ran:
                    // replacing it now would throw that away unasked. A
                    // guard already up (closing, say) drops this open.
                    let s = state.clone();
                    state.guard_unsaved(Box::new(move || {
                        if s.open_seq.get() == seq {
                            s.finish_open(&path, opened);
                        }
                    }));
                }
                // Filed in a folder: the user put it there, so it stays —
                // dimmed, with Locate…/Remove on right-click.
                Ok((Err(_), true)) if state.collections.borrow().contains_path(&path) => {
                    state.missing_files.borrow_mut().insert(path.clone());
                    state.recent_files.borrow_mut().retain(|p| *p != path);
                    state.update_recent_menu();
                    state.persist_settings();
                    state.toast(&format!(
                        "{} was not found — right-click it in Files to locate it",
                        file_label(&path)
                    ));
                }
                Ok((Err(_), true))
                    if state.recent_files.borrow().contains(&path)
                        || state.frozen_files.borrow().contains(&path) =>
                {
                    state.recent_files.borrow_mut().retain(|p| *p != path);
                    state.frozen_files.borrow_mut().retain(|p| *p != path);
                    state.backups.borrow_mut().retain(|e| e.path != path);
                    state.update_recent_menu();
                    state.persist_settings();
                    state.toast(&format!(
                        "{} no longer exists — removed from the list",
                        file_label(&path)
                    ));
                }
                Ok((Err(err), _)) => {
                    // A remembered file on a share that is simply not mounted
                    // right now: bring the share up and open it after all.
                    if attempt == OpenTry::First
                        && err.kind() == std::io::ErrorKind::NotFound
                        && state.mount_share(&path, seq, edits)
                    {
                        return;
                    }
                    state.toast(&format!("Could not open {}: {err}", path.display()));
                }
                Err(_) => state.toast(&format!("Could not open {}", path.display())),
            }
        });
    }

    /// Load what `open_path_inner` read into the window.
    fn finish_open(
        self: &Rc<Self>,
        path: &Path,
        (text, source, notice, stamp): (String, DocSource, Option<String>, Option<doc::DiskStamp>),
    ) {
        let imported = matches!(source, DocSource::Odt { .. });
        self.load_text(&text, source);
        self.disk_stamp.set(stamp);
        if imported {
            self.toast("Imported as Markdown — saving creates a new file");
        }
        if let Some(notice) = notice {
            self.toast(&notice);
        }
        // Remembered view mode wins; without a memory the open-in-view
        // setting applies, and view mode is never dropped on open.
        self.set_view_mode(self.view_mode_for(path));
        self.remember_recent(path);
        self.update_recent_menu();
        self.persist_settings();
    }

    /// Mount the gvfs share a missing path lives on, then open it again.
    /// GTK's `MountOperation` supplies the password prompt, so this is the
    /// same thing that happens when the share's bookmark is clicked in
    /// Files — usually silent, since gvfs keeps the password in the keyring.
    /// Returns false when the path is not on a gvfs share, leaving the
    /// caller to report its error as before.
    ///
    /// `seq` is the open this mount belongs to: a mount can take as long as
    /// a password prompt, and if another document was opened meanwhile the
    /// share's file must not replace it.
    fn mount_share(self: &Rc<Self>, path: &Path, seq: u64, edits: u64) -> bool {
        let Some(uri) = doc::gvfs_share_uri(path) else {
            return false;
        };
        let op = gtk4::MountOperation::new(Some(&self.window));
        let state = self.clone();
        let path = path.to_path_buf();
        let name = uri.clone();
        self.toast(&format!("Connecting to {name}…"));
        gio::File::for_uri(&uri).mount_enclosing_volume(
            gio::MountMountFlags::NONE,
            Some(&op),
            gio::Cancellable::NONE,
            move |result| match result {
                _ if state.open_seq.get() != seq => {}
                Ok(()) => state.open_path_inner(&path, OpenTry::AfterMount, edits),
                Err(err) if err.matches(gio::IOErrorEnum::AlreadyMounted) => {
                    state.open_path_inner(&path, OpenTry::AfterMount, edits)
                }
                // Dismissing the password dialog is an answer, not an error;
                // FailedHandled means GTK has already shown one.
                Err(err)
                    if err.matches(gio::IOErrorEnum::Cancelled)
                        || err.matches(gio::IOErrorEnum::FailedHandled) => {}
                Err(err) => state.toast(&format!("Could not connect to {name}: {}", err.message())),
            },
        );
        true
    }

    /// The local path of a file picked in a dialog. Closing the dialog is
    /// silent; anything else says why nothing happened. A picked file has no
    /// path when it lives on a location GIO only knows by URI — a gvfs share
    /// (smb://, sftp://, dav://…) whose FUSE mount the process can't see,
    /// which inside Flatpak needs `--filesystem=xdg-run/gvfs`. Bindle is
    /// path-based throughout, so those can't be opened or written.
    fn picked_path(&self, result: Result<gio::File, glib::Error>) -> Option<PathBuf> {
        let file = match result {
            Ok(file) => file,
            Err(err) => {
                if !err.matches(gtk4::DialogError::Dismissed)
                    && !err.matches(gtk4::DialogError::Cancelled)
                {
                    self.toast(&format!("File dialog failed: {}", err.message()));
                }
                return None;
            }
        };
        match file.path() {
            Some(path) => Some(path),
            None => {
                self.toast(&format!("Cannot use {} — mount the share locally first", file.uri()));
                None
            }
        }
    }

    fn open_dialog(self: &Rc<Self>) {
        let state = self.clone();
        self.guard_unsaved(Box::new(move || {
            let dialog = gtk4::FileDialog::builder()
                .title("Open Markdown File")
                .filters(&md_filters())
                .build();
            let s = state.clone();
            dialog.open(Some(&state.window), gio::Cancellable::NONE, move |result| {
                if let Some(path) = s.picked_path(result) {
                    s.open_path(&path);
                }
            });
        }));
    }

    /// A .textbundle is a directory, which the file-mode Open dialog can
    /// only navigate into — this uses a folder picker instead.
    fn open_bundle_dialog(self: &Rc<Self>) {
        let state = self.clone();
        self.guard_unsaved(Box::new(move || {
            let dialog = gtk4::FileDialog::builder().title("Open TextBundle").build();
            let s = state.clone();
            dialog.select_folder(Some(&state.window), gio::Cancellable::NONE, move |result| {
                if let Some(path) = s.picked_path(result) {
                    if bundle::is_bundle(&path) {
                        s.open_path(&path);
                    } else {
                        s.toast("That folder is not a .textbundle");
                    }
                }
            });
        }));
    }

    /// Save, first asking before replacing changes another program made
    /// since we read the file. The stat is synchronous like the write that
    /// follows it; a deleted file just gets written back.
    fn save(self: &Rc<Self>, then: Option<Box<dyn FnOnce()>>) {
        let changed = {
            let source = self.source.borrow();
            let writes_back =
                matches!(*source, DocSource::Plain(_) | DocSource::Bundle { .. } | DocSource::Pack { .. });
            match (writes_back, self.disk_stamp.get(), source.text_file()) {
                (true, Some(known), Some(file)) => doc::disk_stamp(&file).is_some_and(|now| now != known),
                _ => false,
            }
        };
        if !changed {
            return self.save_now(then);
        }
        let dialog = adw::AlertDialog::new(
            Some("File Changed on Disk"),
            Some("Another program changed this file after Bindle opened it. Saving replaces those changes with yours."),
        );
        dialog.add_responses(&[("cancel", "_Cancel"), ("overwrite", "_Overwrite")]);
        dialog.set_response_appearance("overwrite", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        let state = self.clone();
        dialog.choose(Some(&self.window), gio::Cancellable::NONE, move |response| {
            if response == "overwrite" {
                state.save_now(then);
            }
        });
    }

    fn save_now(self: &Rc<Self>, then: Option<Box<dyn FnOnce()>>) {
        let source = self.source.borrow().clone();
        match source {
            // Markdown written over the .odt would destroy everything the
            // import dropped, so an imported document always saves anew.
            DocSource::None | DocSource::Odt { .. } => self.save_as(then),
            DocSource::Plain(path) => self.write_to(&path, then),
            DocSource::Bundle { dir, text_name } => {
                match doc::write_atomic(&dir.join(&text_name), self.text().as_bytes()) {
                    Ok(()) => self.finish_save(&dir, then),
                    Err(err) => self.toast(&format!("Could not save: {err}")),
                }
            }
            DocSource::Pack { path, info } => {
                let text = self.text();
                let missing = self.prune_staged(&text);
                let saved = bundle::save_pack(&path, &info, text.as_str(), &self.staged_assets.borrow());
                if !missing.is_empty() {
                    self.toast(&format!("Attachment no longer found, not saved: {}", missing.join(", ")));
                }
                match saved {
                    Ok(entries) => {
                        // What later staging must not collide with.
                        if let DocSource::Pack { info, .. } = &mut *self.source.borrow_mut() {
                            info.entries = std::sync::Arc::new(entries);
                        }
                        // The zip content changed; cached entry bytes are stale.
                        self.staged_assets.borrow_mut().clear();
                        self.forget_asset_reads();
                        self.finish_save(&path, then);
                    }
                    Err(err) => self.toast(&format!("Could not save: {err}")),
                }
            }
        }
    }

    /// Before a pack save: drop staged assets the text no longer references
    /// (a paste since undone would otherwise be written as an orphan) and
    /// staged files that can no longer be read — one attachment on a stick
    /// since unplugged must not fail every save of the text. Returns the
    /// names dropped for the second reason.
    fn prune_staged(&self, text: &str) -> Vec<String> {
        let referenced: HashSet<String> =
            bundle::local_asset_dests(text).iter().map(|d| bundle::decode_dest(d)).collect();
        let mut missing = Vec::new();
        self.staged_assets.borrow_mut().retain(|key, source| {
            if !referenced.contains(key) {
                return false;
            }
            if let bundle::AssetSource::File(file) = source
                && !file.is_file()
            {
                missing.push(key.strip_prefix("assets/").unwrap_or(key).to_string());
                return false;
            }
            true
        });
        missing
    }

    fn text(&self) -> glib::GString {
        self.buffer
            .text(&self.buffer.start_iter(), &self.buffer.end_iter(), false)
    }

    fn finish_save(self: &Rc<Self>, shown: &Path, then: Option<Box<dyn FnOnce()>>) {
        self.restamp();
        self.backup_after_save();
        self.modified.set(false);
        self.update_title();
        let name = shown.file_name().map(|n| n.to_string_lossy().to_string());
        self.toast_saved(&name.unwrap_or_default());
        // A newer save of the same document makes its pending offer stale;
        // another document's offer stays.
        self.cleanup_seq.set(self.cleanup_seq.get().wrapping_add(1));
        let saved = self.source.borrow().container().map(Path::to_path_buf);
        let stale = matches!(&*self.cleanup_toast.borrow(), Some((_, c)) if *c == saved);
        if stale {
            if let Some((old, _)) = self.cleanup_toast.take() {
                old.dismiss();
            }
        }
        let text = self.text();
        let now = self.asset_refs(&text);
        let dropped = cleanup::dropped(&self.saved_refs.borrow(), &now, &text);
        *self.saved_refs.borrow_mut() = now;
        // Captured before `then`, which may open another document: the
        // suggestion keeps pointing at this one.
        if !dropped.is_empty() && self.cleanup_on_save.get() != CleanupOnSave::Off && self.doc_kind().is_markdown() {
            if let Ok(target) = self.saved_target() {
                self.suggest_cleanup(target, dropped);
            }
        }
        if let Some(then) = then {
            then();
        }
    }

    fn save_as(self: &Rc<Self>, then: Option<Box<dyn FnOnce()>>) {
        // A plain .md cannot contain referenced images/attachments — offer
        // TextPack when the document has any.
        if !self.has_local_refs() {
            return self.save_as_markdown(then);
        }
        // An unsaved document's only local assets are pasted images, and
        // Markdown Only does keep those (see `write_pasted_images`).
        let body = if matches!(*self.source.borrow(), DocSource::None)
            && bundle::local_asset_dests(&self.text())
                .iter()
                .all(|d| self.staged_assets.borrow().contains_key(&bundle::decode_dest(d)))
        {
            "Pasted images are saved into an assets folder next to a markdown file; \
             a TextPack keeps everything in one file."
        } else {
            "This document references local images or attachments. \
             A plain markdown file will not contain them; \
             a TextPack keeps everything in one file."
        };
        let dialog = adw::AlertDialog::new(Some("Keep Attached Files?"), Some(body));
        dialog.add_responses(&[
            ("cancel", "_Cancel"),
            ("md", "_Markdown Only"),
            ("pack", "Save as Text_Pack"),
        ]);
        dialog.set_response_appearance("pack", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("pack"));
        dialog.set_close_response("cancel");
        let state = self.clone();
        dialog.choose(Some(&self.window), gio::Cancellable::NONE, move |response| {
            match response.as_str() {
                "pack" => state.pack_save_dialog(true, then),
                "md" => state.save_as_markdown(then),
                _ => {}
            }
        });
    }

    /// Anything the document references that a plain .md file would lose.
    /// Non-markdown documents have no markdown asset references, even when
    /// their text happens to contain link-shaped strings.
    fn has_local_refs(&self) -> bool {
        if !self.doc_kind().is_markdown() {
            return false;
        }
        !self.staged_assets.borrow().is_empty()
            || !bundle::local_asset_dests(&self.text()).is_empty()
    }

    fn save_as_markdown(self: &Rc<Self>, then: Option<Box<dyn FnOnce()>>) {
        // An imported .odt suggests its own name; other kinds keep the plain
        // default rather than turning notes.yaml into notes.md.
        let initial = match &*self.source.borrow() {
            DocSource::Odt { .. } => self.export_doc_name("md"),
            _ => "Untitled.md".to_string(),
        };
        let dialog = gtk4::FileDialog::builder()
            .title("Save Markdown File")
            .initial_name(initial)
            .filters(&md_filters())
            .build();
        let state = self.clone();
        dialog.save(Some(&self.window), gio::Cancellable::NONE, move |result| {
            if let Some(path) = state.picked_path(result) {
                state.write_to(&path, then);
            }
        });
    }

    /// Write the buffer to a plain markdown file (Save As always saves plain).
    fn write_to(self: &Rc<Self>, path: &Path, then: Option<Box<dyn FnOnce()>>) {
        let (text, written) = match self.write_pasted_images(path) {
            Ok(done) => done,
            Err(err) => return self.toast(&format!("Could not save the pasted images: {err}")),
        };
        match doc::write_atomic(path, text.as_bytes()) {
            Ok(()) => {
                if text != self.text().as_str() {
                    self.replace_text(&text);
                }
                let old_kind = self.doc_kind();
                let moved = self.source.borrow().container() != Some(path);
                *self.source.borrow_mut() = DocSource::Plain(path.to_path_buf());
                if moved {
                    // Into the Files panel, like a file opened by hand.
                    self.remember_recent(path);
                    self.update_recent_menu();
                }
                // No longer a pack: staged entries must not leak into a
                // later export via asset_source's staged-first lookup.
                self.staged_assets.borrow_mut().clear();
                self.forget_asset_reads();
                if self.doc_kind() != old_kind {
                    self.kind_changed();
                }
                // Not before a follow-up such as closing the window: the
                // note would show over a window about to go away.
                let note = then.is_none();
                self.finish_save(path, then);
                if note {
                    let names: Vec<String> = written
                        .iter()
                        .filter_map(|f| f.file_name().map(|n| n.to_string_lossy().into_owned()))
                        .collect();
                    self.explain_pasted_image(&names);
                }
            }
            Err(err) => {
                // Nothing was saved: take back the images written for it, or
                // every retry would leave another numbered copy behind.
                for file in written {
                    let _ = fs::remove_file(file);
                }
                self.toast(&format!("Could not save: {err}"));
            }
        }
    }

    /// Replace the whole buffer with `text` as one undoable edit, keeping
    /// the cursor's offset.
    fn replace_text(&self, text: &str) {
        let offset = self.buffer.iter_at_mark(&self.buffer.get_insert()).offset();
        self.buffer.begin_user_action();
        let (mut start, mut end) = self.buffer.bounds();
        self.buffer.delete(&mut start, &mut end);
        self.buffer.insert(&mut self.buffer.start_iter(), text);
        self.buffer.end_user_action();
        self.buffer.place_cursor(&self.buffer.iter_at_offset(offset));
    }

    /// Before saving as plain markdown at `path`: write images that exist
    /// only in memory (pasted into an unsaved document or a pack) into the
    /// `assets/` folder beside it, where their `assets/…` references point.
    /// Returns the text to save — with references renumbered where a name
    /// was already taken there — and the files written. The buffer is left
    /// alone: `write_to` adopts the text only once the save succeeded.
    fn write_pasted_images(&self, path: &Path) -> std::io::Result<(String, Vec<PathBuf>)> {
        let pasted: Vec<(String, Vec<u8>)> = self
            .staged_assets
            .borrow()
            .iter()
            .filter_map(|(key, source)| match source {
                bundle::AssetSource::Bytes(bytes) => Some((key.clone(), bytes.clone())),
                bundle::AssetSource::File(_) => None,
            })
            .collect();
        let text = self.text().to_string();
        if pasted.is_empty() {
            return Ok((text, Vec::new()));
        }
        let referenced: HashSet<String> =
            bundle::local_asset_dests(&text).iter().map(|d| bundle::decode_dest(d)).collect();
        let assets = path.parent().unwrap_or(Path::new(".")).join("assets");
        let mut renames = Vec::new();
        let mut written = Vec::new();
        for (key, bytes) in pasted {
            // A paste since deleted (or undone) leaves nothing behind.
            if !referenced.contains(&key) {
                continue;
            }
            let name = key.strip_prefix("assets/").unwrap_or(&key);
            // Pasted before the document had a name: it gets one now, since
            // this `assets/` is shared with the other files in the folder.
            let named = match name.strip_prefix("pasted-").and_then(|r| r.strip_suffix(".png")) {
                Some(stamp) => bundle::pasted_image_name(Some(path), stamp),
                None => name.to_string(),
            };
            let name = named.as_str();
            let stored = match bundle::write_into_assets(name, &bytes, &assets) {
                Ok(stored) => stored,
                Err(err) => {
                    for file in written {
                        let _ = fs::remove_file(file);
                    }
                    return Err(err);
                }
            };
            written.push(assets.join(&stored));
            if stored != key.strip_prefix("assets/").unwrap_or(&key) {
                renames.push((key.clone(), stored));
            }
        }
        Ok((bundle::rewrite_asset_dests(&text, &renames), written))
    }

    // --- TextPack export ---

    fn export_pack_dialog(self: &Rc<Self>) {
        // A TextPack is a markdown container; wrapping YAML/JSON/… in one
        // only produces a file that reopens as mangled markdown.
        if !self.doc_kind().is_markdown() {
            return self.toast("Only markdown documents can be exported as a TextPack");
        }
        self.pack_save_dialog(false, None);
    }

    /// Ask for a .textpack destination and write the document there.
    /// `rebind` gives Save As semantics: the window switches to editing the
    /// new pack; false is a plain export that leaves the document alone.
    ///
    /// Files referenced from outside the document's folder are listed for
    /// confirmation first: a document written by someone else can point at
    /// any file this user can read (`~/.ssh` included), and the pack would
    /// carry a copy of it to whoever it is sent to.
    fn pack_save_dialog(self: &Rc<Self>, rebind: bool, then: Option<Box<dyn FnOnce()>>) {
        let outside = self.outside_refs();
        if outside.is_empty() {
            return self.pick_pack_dest(rebind, then);
        }
        let mut list: Vec<String> = outside.iter().take(8).map(|p| format!("• {p}")).collect();
        if outside.len() > 8 {
            list.push(format!("…and {} more", outside.len() - 8));
        }
        let dialog = adw::AlertDialog::new(
            Some("Include Files From Elsewhere?"),
            Some(&format!(
                "The TextPack will contain copies of these files from outside the document's folder:\n\n{}",
                list.join("\n")
            )),
        );
        dialog.add_responses(&[("cancel", "_Cancel"), ("include", "_Include Them")]);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        let state = self.clone();
        dialog.choose(Some(&self.window), gio::Cancellable::NONE, move |response| {
            if response == "include" {
                state.pick_pack_dest(rebind, then);
            }
        });
    }

    /// Local files the document references from outside its own folder —
    /// absolute paths, or relative ones climbing out with `..` — that a
    /// TextPack export would copy in. Archive entries can't leave their
    /// archive, and staged files were picked by the user, so neither counts.
    fn outside_refs(&self) -> Vec<String> {
        if self.source.borrow().archive().is_some() {
            return Vec::new();
        }
        bundle::local_asset_dests(&self.text())
            .iter()
            .map(|dest| bundle::decode_dest(dest))
            .filter(|clean| !self.staged_assets.borrow().contains_key(clean))
            .filter(|clean| self.escapes_doc_folder(clean))
            .filter(|clean| self.asset_source(clean).is_some())
            .collect()
    }

    /// Whether a local reference leaves the document's folder — by its
    /// spelling (`..`, absolute) or through a symlink inside the folder
    /// (`assets/appendix.pdf` → `~/.ssh/id_ed25519`, or `assets` itself a
    /// link). The lexical test alone let a received folder carry any
    /// readable file into an exported pack without the prompt. The stat is
    /// fine here: export is a one-off action that reads the file anyway.
    fn escapes_doc_folder(&self, clean: &str) -> bool {
        if escapes_folder(Path::new(clean)) {
            return true;
        }
        let Some(base) = self.source.borrow().preview_base() else { return false };
        match (fs::canonicalize(&base), fs::canonicalize(base.join(clean))) {
            (Ok(base), Ok(target)) => !target.starts_with(base),
            _ => false,
        }
    }

    fn pick_pack_dest(self: &Rc<Self>, rebind: bool, then: Option<Box<dyn FnOnce()>>) {
        let name = self
            .source
            .borrow()
            .container()
            .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().to_string()))
            .unwrap_or_else(|| "Untitled".to_string());
        // A TextPack filter, matching the MIME type data/*.mime.xml installs:
        // without one the dialog may take the file for a zip and add ".zip".
        let filter = gtk4::FileFilter::new();
        filter.set_name(Some("TextPack"));
        filter.add_pattern("*.textpack");
        filter.add_mime_type("application/x-textpack");
        let filters = gio::ListStore::new::<gtk4::FileFilter>();
        filters.append(&filter);
        let dialog = gtk4::FileDialog::builder()
            .title(if rebind { "Save as TextPack" } else { "Export as TextPack" })
            .initial_name(format!("{name}.textpack"))
            .filters(&filters)
            .default_filter(&filter)
            .build();
        let state = self.clone();
        dialog.save(Some(&self.window), gio::Cancellable::NONE, move |result| {
            // The stat may hang on a dead share, but the dialog just listed
            // that folder, so it is reachable.
            if let Some(path) = state.picked_path(result).map(|p| bundle::pack_dest(&p, bundle::is_portal_path(&p), |p| p.exists()))
                && let Some((text, info)) = state.export_pack_to(&path)
                && rebind
            {
                // Rebound right here rather than by reading the pack back:
                // the window stayed editable during that read with the old
                // source, so keys typed meanwhile went into the old file.
                state.open_seq.set(state.open_seq.get() + 1);
                state.load_text(&text, DocSource::Pack { path: path.clone(), info });
                state.restamp();
                state.remember_recent(&path);
                state.update_recent_menu();
                state.persist_settings();
                if let Some(then) = then {
                    then();
                }
            }
        });
    }

    /// Bundle the document and every referenced local image and linked file
    /// into `dest`, rewriting their references to `assets/<name>`.
    /// Returns the text as written into the pack and the pack's layout, or
    /// `None` when it was not written.
    fn export_pack_to(self: &Rc<Self>, dest: &Path) -> Option<(String, bundle::PackInfo)> {
        let text = self.text().to_string();
        let mut assets: Vec<(String, bundle::AssetSource)> = Vec::new();
        let mut renames: Vec<(String, String)> = Vec::new();
        let mut skipped = 0;
        for dest_ref in bundle::local_asset_dests(&text) {
            let clean = bundle::decode_dest(&dest_ref);
            let Some(source) = self.asset_source(&clean) else {
                skipped += 1;
                continue;
            };
            let base_name = Path::new(&clean)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "image".to_string());
            let name = bundle::unique_name(&base_name, |candidate| {
                assets.iter().any(|(existing, _)| existing == candidate)
            });
            assets.push((name.clone(), source));
            renames.push((dest_ref, name));
        }
        let rewritten = bundle::rewrite_asset_dests(&text, &renames);
        match bundle::export_pack(dest, &rewritten, &assets) {
            Ok(info) => {
                let name = dest
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                if skipped == 0 {
                    self.toast(&format!("Exported {name}"));
                } else {
                    self.toast(&format!(
                        "Exported {name} — {skipped} referenced file(s) not found"
                    ));
                }
                Some((rewritten, info))
            }
            Err(err) => {
                self.toast(&format!("Could not export: {err}"));
                None
            }
        }
    }

    /// Content of a local image/file reference of the current document, or
    /// None when it doesn't resolve to a readable file. No size cap: these
    /// bytes are copied, not decoded.
    fn asset_source(&self, rel: &str) -> Option<bundle::AssetSource> {
        if let Some(source) = self.staged_assets.borrow().get(rel) {
            return Some(source.clone());
        }
        let source = self.source.borrow().clone();
        if let Some((path, info)) = source.archive() {
            return bundle::read_asset(&path, &info, rel, bundle::COPY_MAX_BYTES)
                .map(bundle::AssetSource::Bytes);
        }
        let raw = Path::new(rel);
        let path = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            source.preview_base()?.join(raw)
        };
        path.is_file().then(|| bundle::AssetSource::File(path))
    }

    /// Format of the current document: markdown unless a plain file's
    /// extension says otherwise (bundles and packs are always markdown).
    fn doc_kind(&self) -> DocKind {
        match &*self.source.borrow() {
            DocSource::Plain(path) => DocKind::of(path),
            _ => DocKind::Markdown,
        }
    }

    /// Attach or detach the line-number gutter on the editor's left window.
    fn apply_line_numbers(&self, on: bool) {
        if on {
            self.editor.set_gutter(gtk4::TextWindowType::Left, Some(&self.gutter));
            self.update_gutter();
        } else {
            self.editor.set_gutter(gtk4::TextWindowType::Left, None::<&gtk4::Widget>);
        }
    }

    /// Select the whole line under gutter y-coordinate `y`, trailing newline
    /// included so cut/delete removes the line. With `extend`, the existing
    /// selection — or, with none, the cursor's line — grows to cover it
    /// instead (a text buffer holds one contiguous selection, so picking
    /// lines 3 and 7 selects 3–7).
    fn select_gutter_line(&self, y: f64, extend: bool) {
        let (_, by) = self.editor.window_to_buffer_coords(gtk4::TextWindowType::Left, 0, y as i32);
        let (start, _) = self.editor.line_at_y(by);
        self.pick_source_lines(start.line(), start.line(), extend);
        self.editor.grab_focus();
    }

    /// Select source lines `first..=last` whole and mirror them in the
    /// preview — the shared half of a gutter pick and a pick made beside a
    /// line in the preview. `extend` behaves as in `select_gutter_line`.
    fn pick_source_lines(&self, first: i32, last: i32, extend: bool) {
        let Some(mut start) = self.buffer.iter_at_line(first) else {
            return;
        };
        let mut end = self.buffer.iter_at_line(last).unwrap_or_else(|| self.buffer.end_iter());
        if !end.forward_line() {
            end.forward_to_end();
        }
        if extend {
            let (mut s, mut e) = self.buffer.selection_bounds().unwrap_or_else(|| {
                // A bare cursor anchors its whole line, even at a line start.
                let cursor = self.buffer.iter_at_mark(&self.buffer.get_insert());
                let mut e = cursor;
                e.set_line_offset(0);
                if !e.forward_line() {
                    e.forward_to_end();
                }
                (cursor, e)
            });
            s.set_line_offset(0);
            if !e.starts_line() && !e.forward_line() {
                e.forward_to_end();
            }
            if s.offset() < start.offset() {
                start = s;
            }
            if e.offset() > end.offset() {
                end = e;
            }
        }
        self.buffer.select_range(&end, &start);
        self.line_pick.set(Some((start.offset(), end.offset())));
        self.apply_line_pick();
    }

    /// The source lines behind the preview line at widget point (`x`, `y`),
    /// when the point lies beside that line's text — in the left margin or
    /// past its end — rather than on it. A preview line is a whole paragraph,
    /// list item or table row, so it may stand for several source lines.
    fn preview_line_beside(&self, x: f64, y: f64) -> Option<(i32, i32)> {
        let (start, end) = self.preview_line_at(x, y, true)?;
        self.preview_source_lines(start, end)
    }

    /// The char range (newline excluded) of the preview line at widget point
    /// (`x`, `y`); with `beside_only`, only when the point is beside its text.
    fn preview_line_at(&self, x: f64, y: f64, beside_only: bool) -> Option<(i32, i32)> {
        let (bx, by) = self
            .preview
            .window_to_buffer_coords(gtk4::TextWindowType::Widget, x as i32, y as i32);
        // GTK reports a point in the margin or past a line's end as "not
        // over text" — exactly the case wanted here — so the line comes from
        // the y coordinate instead, and must actually span it (below the
        // last line `line_at_y` still answers with that line).
        if beside_only
            && (self.preview.iter_at_location(bx, by).is_some() || self.preview_image_hit(x, y).is_some())
        {
            return None;
        }
        self.preview_line_span(by)
    }

    /// The char range (newline excluded) of the preview line spanning buffer
    /// y coordinate `by`, if any.
    fn preview_line_span(&self, by: i32) -> Option<(i32, i32)> {
        let (iter, top) = self.preview.line_at_y(by);
        let (_, height) = self.preview.line_yrange(&iter);
        if by < top || by >= top + height {
            return None;
        }
        let mut line_start = iter;
        line_start.set_line_offset(0);
        let mut line_end = iter;
        if !line_end.ends_line() {
            line_end.forward_to_line_end();
        }
        Some((line_start.offset(), line_end.offset()))
    }

    /// Show a hover hint on the preview, unless tooltips are switched off.
    fn set_preview_tip(&self, tip: Option<&str>) {
        self.preview.set_tooltip_text(tip.filter(|_| self.preview_tooltips.get()));
    }

    /// Shade the preview line a click beside the text would pick (None
    /// clears it). Only one line at a time, so only it is re-laid out.
    fn set_line_hover(&self, range: Option<(i32, i32)>) {
        if self.line_hover.get() == range {
            return;
        }
        self.line_hover.set(range);
        let live = self.preview.buffer();
        let Some(tag) = live.tag_table().lookup("line-hover") else { return };
        // Removed where it actually lies: a render since may have moved it.
        let mut start = live.start_iter();
        if start.has_tag(&tag) || start.forward_to_tag_toggle(Some(&tag)) {
            let mut end = start;
            end.forward_to_tag_toggle(Some(&tag));
            live.remove_tag(&tag, &start, &end);
        }
        if let Some((a, b)) = range {
            live.apply_tag(&tag, &live.iter_at_offset(a), &live.iter_at_offset(b + 1));
        }
    }

    /// The source lines (first, last) behind the preview line spanning
    /// chars `start..end`, newline excluded; None for a blank or unmapped
    /// line. Table rows go by their recorded row: padded columns defeat the
    /// char map.
    fn preview_source_lines(&self, start: i32, end: i32) -> Option<(i32, i32)> {
        if start == end {
            return None;
        }
        if let Some(row) = self.preview_table_rows.borrow().iter().find(|r| r.start <= start && start <= r.end) {
            let line = self.buffer.iter_at_offset(row.source?).line() + row.separator as i32;
            return Some((line, line));
        }
        let (a, b) = self.preview_map.borrow().source_span(start, end)?;
        Some((self.buffer.iter_at_offset(a).line(), self.buffer.iter_at_offset(b).line()))
    }

    /// Pick source lines from a click beside a preview line: the preview's
    /// own word or line selection gives way to the line-pick highlight.
    fn pick_from_preview(&self, (first, last): (i32, i32), extend: bool) {
        let preview = self.preview.buffer();
        if let Some((start, _)) = preview.selection_bounds() {
            preview.place_cursor(&start);
        }
        self.syncing_cursor.set(true);
        self.pick_source_lines(first, last, extend);
        self.syncing_cursor.set(false);
        self.center_editor_on_cursor();
    }

    /// Highlight the preview lines showing the gutter-picked source lines.
    /// Text maps through the source map, widened to whole preview lines;
    /// table rows, whose padded columns the source map can't place, go by
    /// their recorded row instead — any row whose source line is picked
    /// lights in full, and one that isn't never does.
    fn apply_line_pick(&self) {
        self.preview_gutter.queue_draw();
        let live = self.preview.buffer();
        let (all_start, all_end) = live.bounds();
        live.remove_tag_by_name("line-pick", &all_start, &all_end);
        let Some((start, end)) = self.line_pick.get() else {
            return;
        };
        if !self.preview_visible() {
            return;
        }
        let first = self.buffer.iter_at_offset(start).line();
        let end_iter = self.buffer.iter_at_offset(end);
        let last = if end_iter.starts_line() && end_iter.line() > first {
            end_iter.line() - 1
        } else {
            end_iter.line()
        };
        let picked = |line: i32| (first..=last).contains(&line);
        // Blank lines have nothing in the preview to point at.
        if self.buffer.text(&self.buffer.iter_at_offset(start), &end_iter, false).trim().is_empty() {
            return;
        }
        let total = live.char_count();
        let tag_lines = |a: i32, b: i32| {
            let mut a = live.iter_at_offset(a.clamp(0, total));
            let mut b = live.iter_at_offset(b.clamp(0, total));
            a.set_line_offset(0);
            if !b.ends_line() {
                b.forward_to_line_end();
            }
            live.apply_tag_by_name("line-pick", &a, &b);
        };
        let map = self.preview_map.borrow();
        // Map the last picked character, not the next line's start.
        let mut text_end = end_iter;
        if text_end.starts_line() && last < text_end.line() {
            text_end.backward_char();
        }
        if let (Some(a), Some(b)) = (map.preview_offset(start), map.preview_offset(text_end.offset())) {
            if b >= a {
                tag_lines(a, b);
            }
        }
        for row in self.preview_table_rows.borrow().iter() {
            let line = row.source.map(|s| self.buffer.iter_at_offset(s).line() + row.separator as i32);
            if line.is_some_and(&picked) {
                tag_lines(row.start, row.end);
            } else {
                live.remove_tag_by_name(
                    "line-pick",
                    &live.iter_at_offset(row.start),
                    &live.iter_at_offset(row.end),
                );
            }
        }
    }

    /// Size the gutter to the widest line number and redraw it.
    fn update_gutter(&self) {
        self.update_preview_gutter();
        if !self.line_numbers.get() {
            return;
        }
        let digits = self.buffer.line_count().to_string().len().max(2);
        let w = digit_width(self.editor.upcast_ref(), digits, &self.gutter_digits);
        self.gutter.set_content_width(w + 2 * GUTTER_PAD);
        self.gutter.queue_draw();
    }

    /// Attach the preview gutter on the preview's left window while it has
    /// anything to show — source line numbers, the viewport bar or both —
    /// and detach it otherwise.
    fn apply_preview_gutter(&self) {
        if self.preview_line_numbers.get() || self.preview_viewport.get() {
            self.preview.set_gutter(gtk4::TextWindowType::Left, Some(&self.preview_gutter));
            self.update_preview_gutter();
        } else {
            self.preview.set_gutter(gtk4::TextWindowType::Left, None::<&gtk4::Widget>);
        }
    }

    /// Size the preview gutter — the widest source line number, plus room
    /// for the viewport bar at its left edge — and redraw.
    fn update_preview_gutter(&self) {
        let bar = if self.preview_viewport.get() { VIEWPORT_BAR + 2 * VIEWPORT_BAR_GAP } else { 0 };
        let numbers = if self.preview_line_numbers.get() {
            let digits = self.buffer.line_count().to_string().len().max(2);
            digit_width(self.preview.upcast_ref(), digits, &self.preview_gutter_digits) + 2 * GUTTER_PAD
                - if bar > 0 { GUTTER_PAD } else { 0 }
        } else {
            0
        };
        if bar + numbers == 0 {
            return;
        }
        self.preview_gutter.set_content_width(bar + numbers);
        self.preview_gutter.queue_draw();
    }

    /// The preview's buffer-y range (top, bottom) behind what the editor
    /// shows; None while the editor is out of sight. Each end is placed
    /// within its source line by how far down that line the editor's edge
    /// cuts, so the bar glides as the editor scrolls instead of jumping a
    /// paragraph at a time.
    fn viewport_yrange(&self) -> Option<(f64, f64)> {
        if !self.editor.is_mapped() {
            return None;
        }
        let rect = self.editor.visible_rect();
        let top = self.preview_y_for_editor_y(rect.y())?;
        let bottom = self.preview_y_for_editor_y(rect.y() + rect.height())?;
        Some((top, bottom.max(top)))
    }

    /// Where the editor's buffer-y `y` falls in the preview: between the
    /// preview spots of the source line under it and the next one.
    fn preview_y_for_editor_y(&self, y: i32) -> Option<f64> {
        let (line, line_top) = self.editor.line_at_y(y);
        let (_, height) = self.editor.line_yrange(&line);
        let frac = if height > 0 { ((y - line_top) as f64 / height as f64).clamp(0.0, 1.0) } else { 0.0 };
        let a = self.preview_line_y(line.line())?;
        let b = self.preview_line_y(line.line() + 1).unwrap_or(a).max(a);
        Some(a as f64 + frac * (b - a) as f64)
    }

    /// The preview buffer-y where source line `line` starts showing: through
    /// the source map, or by recorded row for table lines, whose padded
    /// columns the map can't place. Past the last line, the preview's end.
    /// A folded section's body has no height, so its lines all land on the
    /// heading's fold.
    fn preview_line_y(&self, line: i32) -> Option<i32> {
        let live = self.preview.buffer();
        if line >= self.buffer.line_count() {
            let (y, h) = self.preview.line_yrange(&live.end_iter());
            return Some(y + h);
        }
        let source = self.buffer.iter_at_line(line)?;
        let row = self.preview_table_lines.borrow().get(&line).copied();
        let offset = match row {
            Some(start) => start,
            None => self.preview_map.borrow().preview_offset(source.offset())?,
        };
        let iter = live.iter_at_offset(offset.clamp(0, live.char_count()));
        Some(self.preview.iter_location(&iter).y())
    }

    /// Scroll the preview along with the editor ("Preview follows editor"),
    /// keeping the viewport bar in sight: the bar sits as far down the
    /// preview as the editor is scrolled down the document, so both reach
    /// top and bottom together. A bar taller than the preview slides the
    /// same way, from its top edge showing to its bottom edge showing.
    fn sync_preview_to_editor(&self) {
        if !self.follow_cursor.get()
            || self.loading.get()
            || !self.preview_visible()
            || glib::monotonic_time() < self.preview_leads_until.get()
        {
            return;
        }
        let Some((top, bottom)) = self.viewport_yrange() else {
            return;
        };
        let Some(adj) = self.preview.vadjustment() else {
            return;
        };
        let editor = self.editor_scroll.vadjustment();
        let span = editor.upper() - editor.lower() - editor.page_size();
        let f = if span > 0.0 { ((editor.value() - editor.lower()) / span).clamp(0.0, 1.0) } else { 0.0 };
        let target = top - f * (adj.page_size() - (bottom - top));
        // Buffer y and adjustment value differ by the view's margins, so
        // move by the difference rather than assigning the target.
        let delta = target - self.preview.visible_rect().y() as f64;
        let value = (adj.value() + delta).clamp(adj.lower(), adj.upper() - adj.page_size());
        if (value - adj.value()).abs() >= 1.0 {
            adj.set_value(value);
        }
    }

    /// Hold off `sync_preview_to_editor` while the editor scrolls to a spot
    /// picked in the preview.
    fn preview_leads(&self) {
        self.preview_leads_until.set(glib::monotonic_time() + 400_000);
    }

    /// Paint the viewport bar at the gutter's left edge, rounded, in the
    /// palette's link colour. A sliver still shows where a fold collapses
    /// the range to nothing.
    fn draw_viewport_bar(&self, cr: &gtk4::cairo::Context, height: i32) {
        let Some((top, bottom)) = self.viewport_yrange() else {
            return;
        };
        let (_, top) = self.preview.buffer_to_window_coords(gtk4::TextWindowType::Left, 0, top.round() as i32);
        let (_, bottom) = self.preview.buffer_to_window_coords(gtk4::TextWindowType::Left, 0, bottom.round() as i32);
        let bottom = bottom.max(top + VIEWPORT_BAR);
        if bottom < 0 || top > height {
            return;
        }
        let colors = theme::tags(self.theme.get(), adw::StyleManager::default().is_dark());
        let Ok(color) = gdk::RGBA::parse(colors.viewport) else {
            return;
        };
        cr.set_source_rgb(color.red() as f64, color.green() as f64, color.blue() as f64);
        let (x, w) = (VIEWPORT_BAR_GAP as f64, VIEWPORT_BAR as f64);
        let (y0, y1) = (top.max(-w as i32) as f64, bottom.min(height + w as i32) as f64);
        let r = w / 2.0;
        cr.new_sub_path();
        cr.arc(x + r, y0 + r, r, std::f64::consts::PI, 0.0);
        cr.arc(x + r, y1 - r, r, 0.0, std::f64::consts::PI);
        cr.close_path();
        let _ = cr.fill();
    }

    /// Paint the preview gutter: each visible preview line gets the number
    /// of the first source line it was rendered from, in the preview's base
    /// font — dimmed unless the line is part of the current line pick. The
    /// number sits on the bottom of the line's first row, which lines it up
    /// with headings drawn larger; on a row much taller than the number (an
    /// image) it sits at the top instead.
    fn draw_preview_gutter(&self, area: &gtk4::DrawingArea, cr: &gtk4::cairo::Context, width: i32, height: i32) {
        if self.preview_viewport.get() {
            self.draw_viewport_bar(cr, height);
        }
        if !self.preview_line_numbers.get() {
            return;
        }
        let view = &self.preview;
        let live = view.buffer();
        let picked = live.tag_table().lookup("line-pick");
        let color = area.color();
        let (mut iter, _) = view.line_at_y(view.visible_rect().y());
        iter.set_line_offset(0);
        loop {
            let (y, line_height) = view.line_yrange(&iter);
            let (_, wy) = view.buffer_to_window_coords(gtk4::TextWindowType::Left, 0, y);
            if wy > height {
                break;
            }
            let mut end = iter;
            if !end.ends_line() {
                end.forward_to_line_end();
            }
            // Folded section bodies take no height and get no number.
            let lines = (line_height > 0)
                .then(|| self.preview_source_lines(iter.offset(), end.offset()))
                .flatten();
            if let Some((first, _)) = lines {
                let lit = picked.as_ref().is_some_and(|tag| iter.has_tag(tag));
                cr.set_source_rgba(
                    color.red() as f64,
                    color.green() as f64,
                    color.blue() as f64,
                    color.alpha() as f64 * if lit { 1.0 } else { 0.45 },
                );
                let layout = view.create_pango_layout(Some(&(first + 1).to_string()));
                let (lw, lh) = layout.pixel_size();
                let row = view.iter_location(&iter);
                let (_, row_y) = view.buffer_to_window_coords(gtk4::TextWindowType::Left, 0, row.y());
                let top = if row.height() > 3 * lh { row_y } else { row_y + row.height() - lh };
                cr.move_to((width - GUTTER_PAD - lw) as f64, top as f64);
                pangocairo::functions::show_layout(cr, &layout);
            }
            // As in the editor gutter: an empty last line still counts.
            let line = iter.line();
            if !iter.forward_line() && iter.line() == line {
                break;
            }
        }
    }

    /// Repaint everything the palette touches: the widget chrome (via the
    /// stylesheet) and the text tags inside the two buffers, which GTK styles
    /// from `TextTag` properties and so the stylesheet cannot reach.
    ///
    /// Resolved against `StyleManager::is_dark` rather than the `color_scheme`
    /// setting, because under `ColorScheme::System` only the style manager
    /// knows which way the desktop has gone.
    fn apply_theme(self: &Rc<Self>) {
        let dark = adw::StyleManager::default().is_dark();
        let theme = self.theme.get();
        self.theme_provider.load_from_string(&theme::stylesheet(theme, dark));
        let colors = theme::tags(theme, dark);
        highlight::retint(&self.buffer, colors);
        preview::retint(&self.preview.buffer(), colors);
        if let Some(view) = self.preview.downcast_ref::<crate::blocks::PreviewView>() {
            view.set_colors(colors);
        }
    }

    /// How far "Fit preview to width" shrinks the preview: the panel's width
    /// against `FIT_EMS` of the chosen preview font, so a narrow panel shows
    /// the same words per line as a full-width one, only smaller. Never
    /// enlarges — a wide preview (view mode) keeps the chosen size.
    fn fit_scale(&self) -> f64 {
        if !self.preview_fit.get() {
            return 1.0;
        }
        let width = self.preview.width() - self.preview.left_margin() - self.preview.right_margin();
        if width <= 0 {
            return self.preview_scale.get();
        }
        let em_px = self.preview_font.get().preview_pt() / 0.75;
        (width as f64 / (em_px * FIT_EMS)).min(1.0)
    }

    /// Re-fit the preview font after a width change. Debounced, since every
    /// font change re-lays out the whole preview and dragging a divider
    /// changes the width every frame — except the first fit after launch,
    /// which runs at once so the preview doesn't open at full size.
    fn schedule_fit(self: &Rc<Self>) {
        if !self.preview_fit.get() {
            return;
        }
        if let Some(id) = self.fit_pending.take() {
            id.remove();
        }
        let delay = if self.preview_scale.get() == 1.0 { 0 } else { 120 };
        let state = self.clone();
        let id = glib::timeout_add_local_once(Duration::from_millis(delay), move || {
            state.fit_pending.take();
            let font = state.preview_font.get();
            if font.fitted_preview_pt(state.fit_scale())
                != font.fitted_preview_pt(state.preview_scale.get())
            {
                state.apply_fonts();
            }
        });
        self.fit_pending.set(Some(id));
    }

    fn apply_fonts(self: &Rc<Self>) {
        let scale = self.fit_scale();
        self.preview_scale.set(scale);
        let font = self.preview_font.get();
        let pt = font.fitted_preview_pt(scale);
        // Images follow the size actually applied, floor and rounding included.
        let images_changed = preview::set_image_scale(pt / font.preview_pt());
        let mut css = format!("textview.preview-view {{ font-size: {pt}pt; }}");
        // BINDLE_EDITOR_FONT (uishot experiments) keeps the last word.
        if std::env::var("BINDLE_EDITOR_FONT").is_err() {
            css.push_str(&format!(
                "textview.editor-view {{ font-size: {}; }}",
                self.editor_font.get().pt()
            ));
        }
        self.font_provider.load_from_string(&css);
        // The new style lands on a later frame; size the gutter after it so
        // its numbers measure with the font they will be drawn in.
        let state = self.clone();
        glib::idle_add_local_once(move || {
            state.update_gutter();
            if images_changed && state.preview_visible() {
                state.schedule_preview();
            } else {
                state.refit_tables();
            }
        });
    }

    /// Forget the highlight baseline, so the next `apply_highlight` re-tags
    /// the whole buffer. Needed whenever the text under the tags changed
    /// without this pass seeing it — a new document, or a new document kind.
    fn reset_highlight(&self) {
        self.hl_sigs.borrow_mut().clear();
    }

    /// Re-apply keyword highlighting to the editor buffer, or strip it when
    /// disabled. Tag changes touch neither the undo stack nor the modified
    /// state.
    ///
    /// Only the lines whose highlighting differs from the last pass are
    /// touched. Scanning is cheap; *tagging* is not — every `remove_tag` and
    /// `apply_tag` invalidates the layout of the lines it covers, and GTK
    /// re-validates them before the next frame, so re-tagging a whole
    /// document on each debounced keystroke is what made large files crawl.
    /// A one-line edit now costs one line of tag work however long the
    /// document is; see `highlight::line_sigs`.
    fn apply_highlight(&self) {
        self.apply_highlight_text(&self.text());
    }

    /// `apply_highlight` with the buffer's text already in hand.
    fn apply_highlight_text(&self, text: &str) {
        let clear_all = |buffer: &gtk4::TextBuffer| {
            let (start, end) = (buffer.start_iter(), buffer.end_iter());
            for tag in highlight::TAGS {
                buffer.remove_tag_by_name(tag, &start, &end);
            }
        };
        if !self.keyword_highlight.get() {
            clear_all(&self.buffer);
            self.reset_highlight();
            return;
        }
        // Past this size the O(document) *scan* starts to show on every
        // debounce, incremental tagging or not. Nothing here can be done
        // per-line — the scanners take the whole text — so a file this big
        // simply goes unhighlighted rather than making it unusable to type in.
        if text.len() > HIGHLIGHT_MAX_BYTES {
            if !self.hl_sigs.borrow().is_empty() {
                clear_all(&self.buffer);
                self.reset_highlight();
            }
            return;
        }
        let spans = highlight::spans(text, self.doc_kind());
        let (starts, sigs) = highlight::line_sigs(text, &spans);
        let dirty = {
            let baseline = self.hl_sigs.borrow();
            // Empty, or somehow out of step with the buffer: tag everything.
            if baseline.len() != sigs.len() {
                Some((0, sigs.len() - 1))
            } else {
                highlight::dirty_lines(&baseline, &sigs)
            }
        };
        *self.hl_sigs.borrow_mut() = sigs;
        let Some((lo, hi)) = dirty else {
            return;
        };
        // Char offsets of the dirty line range: from its first line's start
        // to the end of its last line (or the buffer end).
        let Some(&from) = starts.get(lo) else {
            return;
        };
        let to = starts.get(hi + 1).copied().unwrap_or_else(|| self.buffer.end_iter().offset());
        let (a, b) = (self.buffer.iter_at_offset(from), self.buffer.iter_at_offset(to));
        for tag in highlight::TAGS {
            self.buffer.remove_tag_by_name(tag, &a, &b);
        }
        // Spans are ordered by line, so the dirty ones are a contiguous run.
        for span in spans.iter().skip_while(|s| s.start < from).take_while(|s| s.start < to) {
            self.buffer.apply_tag_by_name(
                span.tag,
                &self.buffer.iter_at_offset(span.start),
                &self.buffer.iter_at_offset(span.end),
            );
        }
    }

    // --- HTML / PDF export ---

    /// Suggested export file name: the document's stem with `ext`.
    fn export_doc_name(&self, ext: &str) -> String {
        let stem = self
            .source
            .borrow()
            .container()
            .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().to_string()))
            .unwrap_or_else(|| "Untitled".to_string());
        format!("{stem}.{ext}")
    }

    /// Bytes of a local image reference, for embedding in exports.
    fn resolve_asset_bytes(&self, dest: &str) -> Option<Vec<u8>> {
        self.asset_loc(dest)?.read(bundle::ASSET_MAX_BYTES)
    }

    /// Where a local reference's bytes live, worked out without touching
    /// the disk, so the read itself can run on a worker thread.
    fn asset_loc(&self, dest: &str) -> Option<AssetLoc> {
        if external_link(dest) || dest.starts_with('#') || dest.starts_with("data:") {
            return None;
        }
        let clean = bundle::decode_dest(dest);
        if let Some(staged) = self.staged_assets.borrow().get(&clean) {
            return Some(match staged {
                bundle::AssetSource::Bytes(bytes) => AssetLoc::Bytes(bytes.clone()),
                bundle::AssetSource::File(path) => AssetLoc::File(path.clone()),
            });
        }
        let source = self.source.borrow().clone();
        if let Some((path, info)) = source.archive() {
            return Some(AssetLoc::Archive(path, info, clean));
        }
        let raw = Path::new(&clean);
        Some(AssetLoc::File(if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            source.preview_base()?.join(raw)
        }))
    }

    fn export_html_dialog(self: &Rc<Self>) {
        let dialog = gtk4::FileDialog::builder()
            .title("Export as HTML")
            .initial_name(self.export_doc_name("html"))
            .build();
        let state = self.clone();
        dialog.save(Some(&self.window), gio::Cancellable::NONE, move |result| {
            if let Some(path) = state.picked_path(result) {
                let resolve = |dest: &str| state.resolve_asset_bytes(dest);
                let content = if state.doc_kind().is_markdown() {
                    export::Content::Markdown { resolve: &resolve }
                } else {
                    export::Content::Plain
                };
                let html = export::html_document(&file_stem_label(&path), &state.text(), content);
                match doc::write_atomic(&path, html.as_bytes()) {
                    Ok(()) => state.toast(&format!("Exported {}", file_label(&path))),
                    Err(err) => state.toast(&format!("Could not export: {err}")),
                }
            }
        });
    }

    /// What the document is called in the printer queue.
    fn print_job_name(&self) -> String {
        self.source
            .borrow()
            .container()
            .map(|p| file_stem_label(&p))
            .unwrap_or_else(|| "Untitled".to_string())
    }

    /// The document as PDF bytes laid out for `page` — what both printing
    /// and (via `write_pdf`) exporting put on paper.
    fn document_pdf(&self, page: export::Page) -> Result<Vec<u8>, String> {
        let resolve = |dest: &str| self.resolve_asset_bytes(dest);
        let content = if self.doc_kind().is_markdown() {
            export::Content::Markdown { resolve: &resolve }
        } else {
            export::Content::Plain
        };
        export::pdf_bytes(&self.print_job_name(), &self.text(), content, page)
    }

    /// Print: ask for printer and paper first (`setup`), render the PDF for
    /// exactly that sheet, then spool it to the stream `print` hands back.
    /// Nothing touches the filesystem — the dialog wants PDF bytes, so the
    /// document never becomes a temp file that could be left behind.
    fn print_dialog(self: &Rc<Self>) {
        let dialog = gtk4::PrintDialog::new();
        dialog.set_title(&self.print_job_name());
        dialog.set_modal(true);
        let state = self.clone();
        let picker = dialog.clone();
        dialog.setup(Some(&self.window), gio::Cancellable::NONE, move |result| {
            let setup = match result {
                Ok(setup) => setup,
                Err(err) => return state.print_failed(&err),
            };
            let bytes = match state.document_pdf(page_geometry(&setup.page_setup(), state.preview_font.get().print_scale())) {
                Ok(bytes) => bytes,
                Err(err) => return state.toast(&format!("Could not prepare the document: {err}")),
            };
            let window = state.window.clone();
            let state = state.clone();
            picker.print(Some(&window), Some(&setup), gio::Cancellable::NONE, move |result| {
                let stream = match result {
                    Ok(stream) => stream,
                    Err(err) => return state.print_failed(&err),
                };
                // Async: the stream is a pipe to the print backend, and a
                // full pipe buffer would otherwise stall the window.
                let sink = stream.clone();
                stream.write_all_async(
                    bytes,
                    glib::Priority::DEFAULT,
                    gio::Cancellable::NONE,
                    move |result| {
                        // A short write reports its error in the third slot.
                        let spooled = match result {
                            Ok((_, _, Some(err))) | Err((_, err)) => Err(err),
                            Ok(_) => sink.close(gio::Cancellable::NONE),
                        };
                        match spooled {
                            // Not "sent to the printer": the print portal
                            // decides what the document becomes — a spooled
                            // job, a file, or a preview if that button was
                            // used — and tells the app none of it.
                            Ok(()) => state.toast("Sent to the print system"),
                            Err(err) => {
                                state.toast(&format!("Could not print: {}", err.message()))
                            }
                        }
                    },
                );
            });
        });
    }

    /// Dismissing the print dialog is not a failure; anything else is.
    fn print_failed(&self, err: &glib::Error) {
        if !err.matches(gtk4::DialogError::Dismissed) && !err.matches(gtk4::DialogError::Cancelled) {
            self.toast(&format!("Could not print: {}", err.message()));
        }
    }

    fn export_pdf_dialog(self: &Rc<Self>) {
        let dialog = gtk4::FileDialog::builder()
            .title("Export as PDF")
            .initial_name(self.export_doc_name("pdf"))
            .build();
        let state = self.clone();
        dialog.save(Some(&self.window), gio::Cancellable::NONE, move |result| {
            if let Some(path) = state.picked_path(result) {
                let resolve = |dest: &str| state.resolve_asset_bytes(dest);
                let content = if state.doc_kind().is_markdown() {
                    export::Content::Markdown { resolve: &resolve }
                } else {
                    export::Content::Plain
                };
                let written =
                    export::write_pdf(&path, &file_stem_label(&path), &state.text(), content);
                match written {
                    Ok(()) => state.toast(&format!("Exported {}", file_label(&path))),
                    Err(err) => state.toast(&format!("Could not export: {err}")),
                }
            }
        });
    }

    fn export_odt_dialog(self: &Rc<Self>) {
        let dialog = gtk4::FileDialog::builder()
            .title("Export as ODT")
            .initial_name(self.export_doc_name("odt"))
            .build();
        let state = self.clone();
        dialog.save(Some(&self.window), gio::Cancellable::NONE, move |result| {
            if let Some(path) = state.picked_path(result) {
                // Exporting over the imported original is exactly the lossy
                // write-back that importing refuses to do.
                // Compared as files, not spellings: a symlink or `a/../`
                // path to the original must not get past this.
                if matches!(&*state.source.borrow(),
                    DocSource::Odt { path: origin } if *origin == path || bundle::same_file(origin, &path))
                {
                    return state.toast("That is the imported original — choose another name");
                }
                let resolve = |dest: &str| state.resolve_asset_bytes(dest);
                let content = if state.doc_kind().is_markdown() {
                    export::Content::Markdown { resolve: &resolve }
                } else {
                    export::Content::Plain
                };
                let written = odf::write_odt(&path, &file_stem_label(&path), &state.text(), content);
                match written {
                    Ok(()) => state.toast(&format!("Exported {}", file_label(&path))),
                    Err(err) => state.toast(&format!("Could not export: {err}")),
                }
            }
        });
    }

    /// Run `then` immediately if the document is clean, otherwise ask first.
    fn guard_unsaved(self: &Rc<Self>, then: Box<dyn FnOnce()>) {
        if !self.modified.get() {
            then();
            return;
        }
        // One question at a time: a second close request (Alt+F4 again) or
        // open while the dialog is up would stack another one over it.
        if self.guard_active.get() {
            return;
        }
        let dialog = adw::AlertDialog::new(
            Some("Save Changes?"),
            Some("The document has unsaved changes."),
        );
        dialog.add_responses(&[("cancel", "_Cancel"), ("discard", "_Discard"), ("save", "_Save")]);
        dialog.set_response_appearance("discard", adw::ResponseAppearance::Destructive);
        dialog.set_response_appearance("save", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("save"));
        dialog.set_close_response("cancel");
        self.guard_active.set(true);
        let state = self.clone();
        dialog.choose(Some(&self.window), gio::Cancellable::NONE, move |response| {
            state.guard_active.set(false);
            match response.as_str() {
                "save" => state.save(Some(then)),
                "discard" => then(),
                _ => {}
            }
        });
    }

    /// Grey out the actions that do nothing for the current kind: both panel
    /// toggles and view mode outside markdown, and word wrap for NFO/DIZ art.
    /// `apply_panels`/`apply_wrap` already override the effect — this is so
    /// the menu says why, instead of offering a toggle that visibly does
    /// nothing.
    fn update_kind_actions(&self) {
        let kind = self.doc_kind();
        let enabled = kind.uses_panels();
        for (name, enabled) in [
            ("show-insert", enabled),
            ("show-preview", enabled),
            ("view-mode", enabled),
            ("preview-line-numbers", enabled),
            ("preview-viewport", enabled),
            ("preview-fit", enabled),
            // Markdown syntax, like the hidden Insert panel's snippets:
            // Ctrl+B in a JSON file must not turn a key into `**key**`.
            ("insert", enabled),
            ("bold", enabled),
            ("italic", enabled),
            ("word-wrap", kind.wrap_lines()),
            ("clean-assets", kind.is_markdown()),
            ("cleanup-on-save", kind.is_markdown()),
        ] {
            if let Some(action) = self.window.lookup_action(name) {
                if let Ok(action) = action.downcast::<gio::SimpleAction>() {
                    action.set_enabled(enabled);
                }
            }
        }
        self.update_heading_actions(&self.text());
    }

    /// Editor wrap follows the "Word wrap" toggle, except that NFO/DIZ art
    /// never wraps — the override is applied here and never persisted.
    fn apply_wrap(&self) {
        let wrap = self.word_wrap.get() && self.doc_kind().wrap_lines();
        self.editor.set_wrap_mode(if wrap {
            gtk4::WrapMode::WordChar
        } else {
            gtk4::WrapMode::None
        });
        // Line heights just changed; a document that fits without scrolling
        // emits no adjustment signal, so the gutter would keep old positions.
        self.gutter.queue_draw();
    }

    // --- Misc ---

    fn update_title(&self) {
        let source = self.source.borrow();
        let file = source.container();
        let name = file
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "Untitled".to_string());
        let marker = if self.modified.get() { "• " } else { "" };
        self.title.set_title(&format!("{marker}{name}"));
        let subtitle = file.and_then(|p| p.parent()).map(display_dir).unwrap_or_default();
        // Saving an imported .odt writes a new file; say so where it shows.
        let subtitle = if matches!(*source, DocSource::Odt { .. }) {
            format!("{subtitle} · imported")
        } else {
            subtitle
        };
        self.title.set_subtitle(&subtitle);
        drop(source);
        self.mark_current_file();
    }

    fn persist_settings(&self) {
        self.sync_doc_state();
        let mut settings = Settings {
            width: self.window.default_width(),
            height: self.window.default_height(),
            maximized: self.window.is_maximized(),
            hpaned: self.hpaned.position(),
            vpaned: self.lower.position(),
            files_paned: self.sidebar.position(),
            files_fitted: self.files_fitted.get(),
            last_file: self.source.borrow().container().map(Path::to_path_buf),
            remote_images: self.remote_policy.get().as_str().to_string(),
            color_scheme: self.color_scheme.get().as_str().to_string(),
            theme: self.theme.get().as_str().to_string(),
            open_in_view: self.open_in_view.get(),
            open_last: self.open_last.get(),
            multiple_instances: self.multiple_instances.get(),
            show_attachment_note: self.show_attachment_note.get(),
            show_paste_note: self.show_paste_note.get(),
            follow_cursor: self.follow_cursor.get(),
            keyword_highlight: self.keyword_highlight.get(),
            line_numbers: self.line_numbers.get(),
            preview_line_numbers: self.preview_line_numbers.get(),
            preview_viewport: self.preview_viewport.get(),
            preview_tooltips: self.preview_tooltips.get(),
            suggest_cleanup: self.cleanup_on_save.get() != CleanupOnSave::Off,
            auto_cleanup: self.cleanup_on_save.get() == CleanupOnSave::Auto,
            word_wrap: self.word_wrap.get(),
            editor_font: self.editor_font.get().as_str().to_string(),
            preview_font: self.preview_font.get().as_str().to_string(),
            preview_fit: self.preview_fit.get(),
            image_window: self.image_window.get(),
            show_files: self.show_files.get(),
            show_insert: self.show_insert.get(),
            show_preview: self.show_preview.get(),
            horizontal: self.horizontal.get(),
            remember_folds: self.remember_folds.get(),
            doc_state: self.doc_state.borrow().clone(),
            recent_files: self.recent_files.borrow().clone(),
            frozen_files: self.frozen_files.borrow().clone(),
            backup_folder: self.backup_folder.borrow().clone(),
            backup_mount: self.backup_mount.borrow().clone(),
            backup_on_save: self.backup_on_save.get(),
            backups: self.backups.borrow().clone(),
        };
        let base = self.list_base.replace(ListBase::of(&settings));
        // Another instance may have saved since: keep what it recorded. On
        // when this process runs non-unique or the setting says others may.
        if self.shares_settings() {
            let disk = Settings::load();
            settings.merge_notes(&disk);
            self.show_attachment_note.set(settings.show_attachment_note);
            self.show_paste_note.set(settings.show_paste_note);
            let tree = self.collections.borrow();
            settings.merge_lists(disk, &base, |p| tree.contains_path(p));
        }
        settings.save();
    }

    /// Whether other instances may write settings.json too: this process
    /// runs non-unique, or the setting says others may.
    fn shares_settings(&self) -> bool {
        self.multiple_instances.get()
            || self
                .window
                .application()
                .is_some_and(|app| app.flags().contains(gio::ApplicationFlags::NON_UNIQUE))
    }

    /// Before showing a one-time note: another instance may have shown it
    /// since this one started, so take its dismissal from disk.
    fn refresh_notes(&self) {
        if self.shares_settings() {
            let disk = Settings::load();
            self.show_attachment_note.set(self.show_attachment_note.get() && disk.show_attachment_note);
            self.show_paste_note.set(self.show_paste_note.get() && disk.show_paste_note);
        }
    }

    fn toast(&self, message: &str) {
        self.toasts.add_toast(adw::Toast::new(message));
    }

    /// A brief "Saved …" confirmation. It replaces the previous one rather
    /// than queueing behind it, so repeated saves don't stack up toasts.
    fn toast_saved(&self, name: &str) {
        if let Some(old) = self.save_toast.take() {
            old.dismiss();
        }
        let toast = adw::Toast::new(&format!("Saved {name}"));
        toast.set_timeout(2);
        self.toasts.add_toast(toast.clone());
        self.save_toast.replace(Some(toast));
    }
}

/// The saved document a Clean Up acts on, captured when it starts (or at
/// the save that suggested it), so it stays valid after the window opens
/// another document. `stamp` is its text file's stamp as of that moment.
#[derive(Clone)]
struct CleanupTarget {
    source: DocSource,
    text: String,
    stamp: Option<doc::DiskStamp>,
    /// `doc_gen` at capture: unchanged while the window has loaded nothing
    /// since, which is how a Save As (rebinding, not loading) is told apart.
    doc_gen: u64,
}

/// The scan for `target`, to run on a worker thread; thumbnails only when
/// `thumbs` (the dialog shows them, the save-time check doesn't need them).
fn cleanup_scan(target: &CleanupTarget, thumbs: bool) -> CleanupScan {
    let text = target.text.clone();
    let thumbs = move |found: Vec<cleanup::Candidate>, read: &dyn Fn(&str) -> Option<Vec<u8>>| {
        if thumbs { with_thumbs(found, read) } else { found.into_iter().map(|c| (c, None)).collect() }
    };
    match target.source.clone() {
        DocSource::None | DocSource::Odt { .. } => Box::new(|| Ok(Vec::new())),
        DocSource::Plain(doc) => Box::new(move || {
            let folder = doc.parent().map(Path::to_path_buf).unwrap_or_default();
            let found = cleanup::plain_unused(&doc, &text)?;
            Ok(thumbs(found, &|rel| bundle::read_file_capped(&folder.join(rel), bundle::ASSET_MAX_BYTES)))
        }),
        DocSource::Bundle { dir, .. } => Box::new(move || {
            let found = cleanup::bundle_unused(&dir, &text);
            Ok(thumbs(found, &|rel| bundle::read_file_capped(&dir.join(rel), bundle::ASSET_MAX_BYTES)))
        }),
        DocSource::Pack { path, info } => Box::new(move || {
            let found = cleanup::pack_unused(&info.entries, &info.prefix, &text);
            Ok(thumbs(found, &|rel| bundle::read_asset(&path, &info, rel, bundle::ASSET_MAX_BYTES)))
        }),
    }
}

/// A Clean Up Assets scan, ready for `gio::spawn_blocking`.
type CleanupScan =
    Box<dyn FnOnce() -> Result<Vec<(cleanup::Candidate, Option<preview::Thumb>)>, cleanup::ScanError> + Send>;

/// Pair each candidate with a thumbnail when its bytes decode as an image.
fn with_thumbs(
    found: Vec<cleanup::Candidate>,
    read: &dyn Fn(&str) -> Option<Vec<u8>>,
) -> Vec<(cleanup::Candidate, Option<preview::Thumb>)> {
    found
        .into_iter()
        .map(|candidate| {
            let thumb = cleanup::is_image_name(&candidate.rel)
                .then(|| read(&candidate.rel))
                .flatten()
                .and_then(|bytes| preview::thumbnail_from_bytes(&bytes));
            (candidate, thumb)
        })
        .collect()
}

/// What a save that drops links to asset files does about them (menu
/// "Unused Assets on Save").
#[derive(Clone, Copy, PartialEq, Eq)]
enum CleanupOnSave {
    Off,
    Suggest,
    Auto,
}

impl CleanupOnSave {
    fn from_str(s: &str) -> Option<Self> {
        match s {
            "off" => Some(Self::Off),
            "suggest" => Some(Self::Suggest),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Suggest => "suggest",
            Self::Auto => "auto",
        }
    }

    fn from_settings(settings: &Settings) -> Self {
        match (settings.suggest_cleanup, settings.auto_cleanup) {
            (false, _) => Self::Off,
            (true, false) => Self::Suggest,
            (true, true) => Self::Auto,
        }
    }
}

fn moved_message(n: usize) -> String {
    if n == 1 { "Moved 1 file to the Trash".to_string() } else { format!("Moved {n} files to the Trash") }
}

/// A gutter's measured width of `digits` eights in a given font.
struct DigitWidth {
    digits: usize,
    font: String,
    width: i32,
}

/// The pixel width of `digits` eights in `widget`'s font, measured with a
/// Pango layout only when the digit count or the font changed — the gutters
/// are resized on every buffer change, and the count rarely moves.
fn digit_width(widget: &gtk4::Widget, digits: usize, cache: &RefCell<Option<DigitWidth>>) -> i32 {
    let font = widget.pango_context().font_description().map(|f| f.to_string()).unwrap_or_default();
    if let Some(known) = &*cache.borrow()
        && known.digits == digits
        && known.font == font
    {
        return known.width;
    }
    let width = widget.create_pango_layout(Some(&"8".repeat(digits))).pixel_size().0;
    *cache.borrow_mut() = Some(DigitWidth { digits, font, width });
    width
}

/// A folder as the title bar shows it, home abbreviated to `~`.
/// Component-wise, so /home/oyzmo2 is not "inside" /home/oy.
fn display_dir(dir: &Path) -> String {
    match dir.strip_prefix(glib::home_dir()) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => dir.display().to_string(),
    }
}

/// A path as an action target: its raw bytes, since a Linux file name need
/// not be UTF-8 and a lossy string would name a different file.
fn path_variant(path: &Path) -> glib::Variant {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes().to_variant()
}

/// The path carried by a `path_variant` target.
fn variant_path(variant: &glib::Variant) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    variant.get::<Vec<u8>>().map(|bytes| PathBuf::from(std::ffi::OsString::from_vec(bytes)))
}

/// File name of `path` for use as a link label / asset name.
fn file_label(path: &PathBuf) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string())
}

/// The printer's sheet as export geometry. GTK reports paper size already
/// oriented, so landscape needs no transform here. Its margins are the
/// printer's *unprintable* edges, which would put text at the very rim — so
/// they act as a floor and the A4 typographic margin wins whenever it is
/// larger, keeping print and PDF export visually identical on A4.
/// `font_scale` comes from the preview font size, so print follows it.
fn page_geometry(setup: &gtk4::PageSetup, font_scale: f64) -> export::Page {
    let unit = gtk4::Unit::Points;
    let hardware = [
        setup.top_margin(unit),
        setup.bottom_margin(unit),
        setup.left_margin(unit),
        setup.right_margin(unit),
    ]
    .into_iter()
    .fold(0.0f64, f64::max);
    export::Page {
        width: setup.paper_width(unit),
        height: setup.paper_height(unit),
        margin: hardware.max(export::Page::A4.margin),
        font_scale,
    }
    .sane()
}

/// File stem of `path` for use as an exported document's title.
fn file_stem_label(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "Document".to_string())
}

/// One row of the Files panel.
#[derive(Clone, Debug, PartialEq)]
enum FileItem {
    Folder(u64),
    /// A document filed in a folder.
    File(u64),
    /// A document from the recent list.
    Recent(PathBuf),
    /// The "Recent" caption between the folders and the recent list.
    Header,
}

/// Where the filtered list's mark goes after a refresh: it follows its
/// document. The item comes first, as Locate keeps it while the old path may
/// return as a recent row; filing or unfiling replaces the item, so then the
/// path. A document that is gone leaves the mark in its place, on a neighbour.
fn marked_hit(old: usize, item: &FileItem, path: Option<&Path>, items: &[FileItem], paths: &[PathBuf]) -> usize {
    items
        .iter()
        .position(|i| i == item)
        .or_else(|| paths.iter().position(|p| Some(p.as_path()) == path))
        .unwrap_or_else(|| old.min(items.len().saturating_sub(1)))
}

/// Where a drop in the Files panel lands.
#[derive(Clone, Copy, Debug, PartialEq)]
enum FilesDrop {
    Place(Place),
    /// Out of its folder, back to the recent list.
    ToRecent,
}

/// The item behind a Files model object (or a tree row holding one).
fn file_item(obj: &glib::Object) -> Option<FileItem> {
    let obj = match obj.downcast_ref::<gtk4::TreeListRow>() {
        Some(row) => row.item()?,
        None => obj.clone(),
    };
    obj.downcast_ref::<glib::BoxedAnyObject>().map(|b| b.borrow::<FileItem>().clone())
}

fn node_item(node: &Node) -> FileItem {
    match node {
        Node::Folder(f) => FileItem::Folder(f.id),
        Node::File(f) => FileItem::File(f.id),
    }
}

/// A user's folder name as a menu label: GTK reads `_` as a mnemonic.
fn menu_label(name: &str) -> String {
    name.replace('_', "__")
}

/// The Files panel's order with pinned files first, in the order they were
/// pinned (so a new pin joins the bottom of the group and the others stay
/// put); everything else keeps its place below them.
fn pinned_first(order: Vec<PathBuf>, frozen: &[PathBuf]) -> Vec<PathBuf> {
    let (mut pinned, rest): (Vec<PathBuf>, Vec<PathBuf>) =
        order.into_iter().partition(|p| frozen.contains(p));
    pinned.sort_by_key(|p| frozen.iter().position(|f| f == p));
    pinned.extend(rest);
    pinned
}

/// Copy `src` over `dest` without leaving `dest` half-written, like
/// `doc::write_atomic` (including its write-in-place fallback).
fn copy_atomic(src: &Path, dest: &Path) -> std::io::Result<()> {
    let copy = |file: &mut fs::File| std::io::copy(&mut fs::File::open(src)?, file).map(|_| ());
    match doc::replace_via_temp(dest, copy) {
        Ok(()) => Ok(()),
        Err(doc::Replace::Unsupported(_)) => fs::copy(src, dest).map(|_| ()),
        Err(doc::Replace::Failed(err)) => Err(err),
    }
}

/// See `App::asset_loc`.
enum AssetLoc {
    Bytes(Vec<u8>),
    Archive(PathBuf, bundle::PackInfo, String),
    File(PathBuf),
}

impl AssetLoc {
    /// The bytes, capped at `max`; None when missing or larger. Blocks.
    fn read(self, max: u64) -> Option<Vec<u8>> {
        match self {
            AssetLoc::Bytes(bytes) => (bytes.len() as u64 <= max).then_some(bytes),
            AssetLoc::Archive(path, info, rel) => bundle::read_asset(&path, &info, &rel, max),
            AssetLoc::File(path) => bundle::read_file_capped(&path, max),
        }
    }
}

/// Whether a relative reference climbs out of the folder it is resolved
/// against (or is not relative at all).
fn escapes_folder(rel: &Path) -> bool {
    use std::path::Component;
    let mut depth = 0i32;
    for part in rel.components() {
        match part {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return true;
                }
            }
            Component::RootDir | Component::Prefix(_) => return true,
        }
    }
    false
}

/// True for link destinations handled by URI schemes rather than files.
fn external_link(dest: &str) -> bool {
    dest.contains("://") || dest.starts_with("mailto:") || dest.starts_with("tel:")
}

/// A file name as markdown link text: brackets and backslashes escaped,
/// so `a]b.png` can't end the label early.
fn markdown_label(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '\\' | '[' | ']') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// A path as a markdown link destination. Plain when it is safe bare;
/// otherwise `<…>` (with `<`, `>` and `\` escaped), which is the form that
/// allows spaces and unbalanced parentheses (`a)b.png`).
fn markdown_dest(dest: &str) -> String {
    if !dest.chars().any(|c| matches!(c, ' ' | '(' | ')' | '<' | '>' | '\\')) {
        return dest.to_string();
    }
    let mut out = String::from("<");
    for c in dest.chars() {
        if matches!(c, '<' | '>' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('>');
    out
}

/// Whether gdk-pixbuf can load `path`, by extension alone — a clipboard
/// path may sit on a hung mount, so no stat or read on the main loop.
fn is_image_file(path: &Path) -> bool {
    let Some(ext) = path.extension().map(|e| e.to_string_lossy().to_lowercase()) else {
        return false;
    };
    gtk4::gdk_pixbuf::Pixbuf::formats()
        .iter()
        .any(|format| format.extensions().iter().any(|e| e.as_str() == ext))
}

/// Express `target` relative to directory `base` (both absolute); falls back
/// to `target` unchanged when they share no common root.
fn relative_to(base: &Path, target: &Path) -> PathBuf {
    let base_parts: Vec<_> = base.components().collect();
    let target_parts: Vec<_> = target.components().collect();
    let common = base_parts
        .iter()
        .zip(&target_parts)
        .take_while(|(a, b)| *a == *b)
        .count();
    if common == 0 {
        return target.to_path_buf();
    }
    let mut out = PathBuf::new();
    for _ in common..base_parts.len() {
        out.push("..");
    }
    for part in &target_parts[common..] {
        out.push(part.as_os_str());
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

/// A small dim heading above each sidebar panel, optionally followed by a
/// lighter hint (e.g. the panel's keyboard shortcut).
/// Rows the Files panel shows before the user resizes it; the rest scroll.
const FILES_ROWS: i32 = 10;

fn section(
    title: &str,
    hint: Option<&str>,
    child: &impl IsA<gtk4::Widget>,
) -> (gtk4::Box, gtk4::Label) {
    let vbox = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
    let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    row.set_margin_top(10);
    row.set_margin_start(14);
    let label = gtk4::Label::new(Some(title));
    label.add_css_class("heading");
    label.add_css_class("dim-label");
    label.set_xalign(0.0);
    row.append(&label);
    if let Some(hint) = hint {
        let hint = gtk4::Label::new(Some(hint));
        hint.add_css_class("caption");
        hint.add_css_class("dim-label");
        hint.set_valign(gtk4::Align::Baseline);
        row.append(&hint);
    }
    vbox.append(&row);
    vbox.append(child.as_ref());
    (vbox, label)
}

fn snippet_listbox() -> gtk4::ListBox {
    let list = gtk4::ListBox::new();
    list.set_selection_mode(gtk4::SelectionMode::None);
    list.add_css_class("navigation-sidebar");
    for snippet in snippets::all() {
        let row_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
        let icon = gtk4::Image::from_icon_name(snippet.icon);
        icon.add_css_class("dim-label");
        let label = gtk4::Label::new(Some(snippet.label));
        row_box.append(&icon);
        row_box.append(&label);
        let row = gtk4::ListBoxRow::new();
        row.set_child(Some(&row_box));
        list.append(&row);
    }
    list
}

fn md_filters() -> gio::ListStore {
    let store = gio::ListStore::new::<gtk4::FileFilter>();
    let markdown = gtk4::FileFilter::new();
    markdown.set_name(Some("Supported files"));
    // Keep in step with `DocKind::of`; anything not listed still opens as
    // markdown through the "All files" filter.
    for pattern in [
        "*.md", "*.markdown", "*.mdown", "*.textpack", "*.odt", "*.txt", "*.text", "*.log", "*.csv",
        "*.tsv", "*.nfo", "*.diz", "*.json", "*.yaml", "*.yml", "*.toml", "*.ini", "*.cfg",
        "*.conf", "*.sh", "*.bash", "*.zsh", "*.ksh", "*.xml", "*.xsd", "*.xsl", "*.xslt",
    ] {
        markdown.add_pattern(pattern);
    }
    let all = gtk4::FileFilter::new();
    all.set_name(Some("All files"));
    all.add_pattern("*");
    store.append(&markdown);
    store.append(&all);
    store
}

#[cfg(test)]
mod tests {
    use super::{markdown_dest, markdown_label, path_variant, pinned_first, variant_path};
    use std::path::PathBuf;

    #[test]
    fn the_filters_mark_follows_its_document() {
        use super::{FileItem::{File, Recent}, marked_hit};
        let p = PathBuf::from;
        let (a, b, old, new) = (p("/a.md"), p("/b.md"), p("/old.md"), p("/new.md"));
        // Locate: the old path is back as a recent row, above the document.
        let items = [Recent(old.clone()), File(7)];
        assert_eq!(marked_hit(0, &File(7), Some(&old), &items, &[old.clone(), new]), 1);
        // Filed, then unfiled.
        let paths = [a.clone(), b.clone()];
        let filed = [Recent(a.clone()), File(8)];
        assert_eq!(marked_hit(0, &Recent(b.clone()), Some(&b), &filed, &paths), 1);
        let loose = [Recent(a.clone()), Recent(b.clone())];
        assert_eq!(marked_hit(0, &File(8), Some(&b), &loose, &paths), 1);
        // Gone: the same place, or the last row.
        assert_eq!(marked_hit(1, &File(9), Some(&old), &loose, &paths), 1);
        assert_eq!(marked_hit(5, &File(9), Some(&old), &loose, &paths), 1);
        assert_eq!(marked_hit(5, &File(9), Some(&old), &[], &[]), 0);
    }

    #[test]
    fn overlapping_image_loads_settle_on_the_right_one() {
        use super::{ViewDone::*, ViewLoad};
        let two = || {
            let mut load = ViewLoad::new("a.png", 1, 5);
            load.add(6);
            Some(load)
        };
        // The first to succeed is shown, the other ignored.
        let mut cur = two();
        assert_eq!(ViewLoad::finish(&mut cur, 5, true), Show);
        assert_eq!(ViewLoad::finish(&mut cur, 6, true), Ignore);
        // The newest fails: said at once, a click may retry, and the older
        // load can still deliver.
        let mut cur = two();
        assert_eq!(ViewLoad::finish(&mut cur, 6, false), ReportFailure);
        assert!(!cur.as_ref().unwrap().is_fresh());
        assert_eq!(ViewLoad::finish(&mut cur, 5, true), Show);
        // Both fail: one message, and nothing left pending.
        let mut cur = two();
        assert_eq!(ViewLoad::finish(&mut cur, 5, false), Ignore);
        assert!(cur.as_ref().unwrap().is_fresh());
        assert_eq!(ViewLoad::finish(&mut cur, 6, false), ReportFailure);
        assert!(cur.is_none());
        // Loads from before the current request don't touch it.
        let mut cur = Some(ViewLoad::new("a.png", 1, 9));
        assert_eq!(ViewLoad::finish(&mut cur, 6, false), Ignore);
        assert_eq!(ViewLoad::finish(&mut cur, 6, true), Ignore);
        assert_eq!(cur.unwrap().running, 1);
    }

    #[test]
    fn non_utf8_paths_survive_an_action_target() {
        use std::os::unix::ffi::OsStringExt;
        let path = PathBuf::from(std::ffi::OsString::from_vec(b"/tmp/caf\xe9.md".to_vec()));
        assert_eq!(variant_path(&path_variant(&path)), Some(path));
    }

    #[test]
    fn pinned_files_lead_in_pin_order_and_the_rest_keep_theirs() {
        let p = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
        let order = p(&["a", "b", "c", "d", "e"]);
        // d pinned first, then b.
        assert_eq!(pinned_first(order, &p(&["d", "b"])), p(&["d", "b", "a", "c", "e"]));
        // Unpinning d: it heads the unpinned files rather than jumping down.
        assert_eq!(pinned_first(p(&["d", "b", "a", "c"]), &p(&["b"])), p(&["b", "d", "a", "c"]));
    }
    use pulldown_cmark::{Event, Parser, Tag};

    /// (link text, destination) of the first image `markdown` parses to.
    fn parsed(markdown: &str) -> Option<(String, String)> {
        let mut events = Parser::new(markdown);
        let dest = events.find_map(|e| match e {
            Event::Start(Tag::Image { dest_url, .. }) => Some(dest_url.to_string()),
            _ => None,
        })?;
        let text = events
            .take_while(|e| !matches!(e, Event::End(_)))
            .filter_map(|e| match e {
                Event::Text(t) => Some(t.to_string()),
                _ => None,
            })
            .collect();
        Some((text, dest))
    }

    #[test]
    fn awkward_file_names_survive_as_image_references() {
        for (name, path) in [
            ("plain", "assets/plain.png"),
            ("a]b", "a)b.png"),
            ("x [1", "dir/x [1.png"),
            ("back\\slash", "odd<name>.png"),
        ] {
            let markdown = format!("![{}]({})", markdown_label(name), markdown_dest(path));
            assert_eq!(parsed(&markdown), Some((name.to_string(), path.to_string())), "{markdown}");
        }
        assert_eq!(markdown_dest("assets/plain.png"), "assets/plain.png");
    }
}
