//! Indents and decoration of the preview's block elements: lists, quotes,
//! code blocks and rules.
//!
//! A text buffer knows characters and tags, not boxes. `preview.rs` gives
//! every line inside such an element a *block tag* ([`block_tag`]) whose name
//! spells out the containers around it. [`layout_block_tags`] turns the names
//! into pixel indents for the current font, and [`PreviewView`] paints what
//! text properties can't: code panels, quote bars and full-width rules.

use std::collections::HashMap;

use gtk4::prelude::*;
use gtk4::subclass::prelude::*;
use gtk4::{glib, pango};

use crate::theme::Tags;

/// Name prefix of the block tags.
const PREFIX: &str = "blk|";

/// The preview's left and right margin. A tag's margin replaces the view's
/// rather than adding to it, so block tags have to include it.
pub const VIEW_MARGIN: i32 = 12;
/// Between a code panel's edge and its text.
const CODE_PAD: i32 = 8;
/// How far a code panel reaches into the blank lines around it.
const CODE_BLEED: i32 = 4;
const BAR_WIDTH: i32 = 3;

/// Spaces a nested list is indented by in the preview's text.
pub const LIST_STEP: &str = "    ";

/// Tabular figures keep a list's numbers in one column.
pub const MARKER_FEATURES: &str = "tnum=1";

/// Fonts for ☐ and ☑: both glyphs from one font, or they differ in size.
pub const CHECKBOX_FONTS: &str = "Adwaita Mono, Noto Sans Symbols 2, monospace";

/// Those fonts draw them small beside the text.
pub const CHECKBOX_SCALE: f64 = 1.3;

/// Path entry of a plain block quote; alerts append their kind's letter.
pub const QUOTE: &str = "q";

/// Every digit as `0`: they are equally wide, so items can share tags.
pub fn same_digits(text: &str) -> String {
    text.chars().map(|c| if c.is_ascii_digit() { '0' } else { c }).collect()
}

/// The tag for one line inside block elements, created on first use.
///
/// `path` lists the containers around it, outermost first: [`QUOTE`] (plus an
/// alert letter) for a quote, the widest marker for a list. `lead` is the text
/// the line starts with before its content: nested indent and marker. The name
/// holds all of it, because indents are in pixels and have to follow the font:
/// [`layout_block_tags`] works them out from the name alone.
pub fn block_tag(table: &gtk4::TextTagTable, code: bool, path: &[String], lead: &str) -> gtk4::TextTag {
    let name = format!("{PREFIX}{}|{}|{}", if code { "c" } else { "" }, path.join("/"), same_digits(lead));
    table.lookup(&name).unwrap_or_else(|| {
        let tag = gtk4::TextTag::new(Some(&name));
        table.add(&tag);
        tag
    })
}

/// Something painted behind the lines carrying a block tag.
#[derive(Clone, Copy, PartialEq)]
enum Mark {
    Code { x: i32 },
    /// The alert letter, or `q` for a plain quote.
    Bar { x: i32, kind: char },
}

/// Where a block tag's lines sit.
#[derive(Clone, Default)]
pub struct Geometry {
    marks: Vec<Mark>,
    /// Left edge of the content.
    x: i32,
}

/// Size the block tags for the font `view` draws with: wrapped lines hang
/// under their item's text, a nested list starts where that text does, and
/// numbers line up on their last digit. Call after a render; a font change is
/// noticed by `PreviewView` itself. Tags already right are left alone, since
/// setting one re-lays out every line it covers.
pub fn layout_block_tags(view: &gtk4::TextView) {
    let mut widths: HashMap<(String, bool), i32> = HashMap::new();
    let mut measure = |text: &str, marker: bool| -> i32 {
        *widths.entry((text.to_string(), marker)).or_insert_with(|| {
            let layout = view.create_pango_layout(Some(text));
            if marker {
                let attrs = pango::AttrList::new();
                if text.starts_with(['☐', '☑']) {
                    attrs.insert(pango::AttrString::new_family(CHECKBOX_FONTS));
                    attrs.insert(pango::AttrFloat::new_scale(CHECKBOX_SCALE));
                } else {
                    attrs.insert(pango::AttrInt::new_weight(pango::Weight::Bold));
                    attrs.insert(pango::AttrFontFeatures::new(MARKER_FEATURES));
                }
                layout.set_attributes(Some(&attrs));
            }
            layout.pixel_size().0
        })
    };
    let space = measure(" ", false);
    let step = measure(LIST_STEP, false);

    let table = view.buffer().tag_table();
    let mut tags = Vec::new();
    table.foreach(|tag| {
        if let Some(name) = tag.name().filter(|n| n.starts_with(PREFIX)) {
            tags.push((tag.clone(), name.to_string()));
        }
    });
    let mut geometry = HashMap::new();
    for (tag, name) in tags {
        let mut parts = name[PREFIX.len()..].splitn(3, '|');
        let (Some(code), Some(path), Some(lead)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let mut geo = Geometry { marks: Vec::new(), x: VIEW_MARGIN };
        // Where the enclosing list starts: a bullet is narrower than the
        // spaces nested text begins with, which need room too.
        let mut list: Option<i32> = None;
        for entry in path.split('/').filter(|e| !e.is_empty()) {
            if let Some(alert) = entry.strip_prefix(QUOTE) {
                let kind = alert.chars().next().unwrap_or('q');
                geo.marks.push(Mark::Bar { x: geo.x, kind });
                geo.x += step.max(BAR_WIDTH + 6);
            } else {
                let start = list.map_or(geo.x, |outer| geo.x.max(outer + step));
                list = Some(start);
                geo.x = start + measure(entry, true) + space;
            }
        }
        if !code.is_empty() {
            geo.marks.push(Mark::Code { x: geo.x });
            geo.x += CODE_PAD;
        }
        let marker = lead.trim();
        let mut lead_width = measure(&lead[..lead.len() - lead.trim_start().len()], false);
        if !marker.is_empty() {
            lead_width += measure(marker, true) + space;
        }
        let margin = (geo.x - lead_width).max(0);
        let above = if marker.is_empty() { 0 } else { space };
        if tag.left_margin() != margin || !tag.is_left_margin_set() {
            tag.set_left_margin(margin);
        }
        if tag.indent() != -lead_width || !tag.is_indent_set() {
            tag.set_indent(-lead_width);
        }
        if tag.pixels_above_lines() != above {
            tag.set_pixels_above_lines(above);
        }
        if !code.is_empty() && !tag.is_right_margin_set() {
            tag.set_right_margin(VIEW_MARGIN + CODE_PAD);
        }
        geometry.insert(tag.as_ptr() as usize, geo);
    }

    // Raised and lowered text moves by a part of the line height.
    let line = view.create_pango_layout(Some("0")).pixel_size().1 * pango::SCALE;
    for (name, rise) in [("sup", line * 28 / 100), ("footnote", line * 28 / 100), ("sub", -line / 9)] {
        if let Some(tag) = table.lookup(name).filter(|t| t.rise() != rise) {
            tag.set_rise(rise);
        }
    }
    if let Some(view) = view.downcast_ref::<PreviewView>() {
        view.imp().geometry.replace(geometry);
        view.imp().font_serial.set(view.pango_context().serial());
    }
}

mod imp {
    use std::cell::{Cell, RefCell};

    use gtk4::{gdk, graphene, gsk};

    use super::*;

    #[derive(Default)]
    pub struct PreviewView {
        /// Per block tag, by address: tags live as long as their table.
        pub geometry: RefCell<HashMap<usize, Geometry>>,
        pub colors: Cell<Option<&'static Tags>>,
        /// Serial of the pango context the block tags were measured with.
        pub font_serial: Cell<u32>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for PreviewView {
        const NAME: &'static str = "BindlePreviewView";
        type Type = super::PreviewView;
        type ParentType = gtk4::TextView;
    }

    impl ObjectImpl for PreviewView {}
    impl WidgetImpl for PreviewView {}

    impl TextViewImpl for PreviewView {
        // In buffer coordinates, like everything `line_yrange` reports.
        fn snapshot_layer(&self, layer: gtk4::TextViewLayer, snapshot: gtk4::Snapshot) {
            if layer == gtk4::TextViewLayer::BelowText {
                self.check_font();
                self.draw_blocks(&snapshot);
            }
            self.parent_snapshot_layer(layer, snapshot);
        }
    }

    impl PreviewView {
        /// Measure the indents again once a new font is in effect. New CSS
        /// (or a new desktop text size) reaches the pango context on some
        /// later frame, so whoever changed it can't tell when to measure;
        /// the frame drawn with it can. On an idle, as tags must not change
        /// while drawing.
        fn check_font(&self) {
            let serial = self.obj().pango_context().serial();
            if self.font_serial.replace(serial) != serial {
                let view = self.obj().downgrade();
                glib::idle_add_local_once(move || {
                    if let Some(view) = view.upgrade() {
                        layout_block_tags(view.upcast_ref());
                    }
                });
            }
        }

        fn line_geometry(&self, iter: &gtk4::TextIter) -> Option<Geometry> {
            let geometry = self.geometry.borrow();
            iter.tags().iter().find_map(|t| geometry.get(&(t.as_ptr() as usize)).cloned())
        }

        /// Only the visible lines are looked at, so a long document costs no
        /// more to scroll than a short one.
        fn draw_blocks(&self, snapshot: &gtk4::Snapshot) {
            let Some(colors) = self.colors.get() else { return };
            let view = self.obj();
            let rect = view.visible_rect();
            let bottom = rect.y() + rect.height();
            let right = rect.x() + rect.width() - VIEW_MARGIN;
            let rule_tag = view.buffer().tag_table().lookup("rule");
            let paint = |color: &str, alpha: f32, x: i32, y: i32, w: i32, h: i32, radius: f32| {
                let Ok(rgba) = color.parse::<gdk::RGBA>() else { return };
                let rect = graphene::Rect::new(x as f32, y as f32, w.max(0) as f32, h as f32);
                snapshot.push_rounded_clip(&gsk::RoundedRect::from_rect(rect, radius));
                snapshot.append_color(&rgba.with_alpha(alpha), &rect);
                snapshot.pop();
            };

            // One shape per unbroken run of lines: (mark, top, bottom).
            let mut runs: Vec<(Mark, i32, i32)> = Vec::new();
            let (mut iter, _) = view.line_at_y(rect.y());
            iter.set_line_offset(0);
            // A panel already begun above the view has its corners up there.
            let mut before = iter;
            let above = if before.backward_line() { self.line_geometry(&before) } else { None };
            let mut first = true;
            loop {
                let (y, height) = view.line_yrange(&iter);
                if y > bottom {
                    break;
                }
                // Folded lines take no height and carry no decoration.
                if height > 0 {
                    let geo = self.line_geometry(&iter);
                    if rule_tag.as_ref().is_some_and(|tag| iter.has_tag(tag)) {
                        let x = geo.as_ref().map_or(VIEW_MARGIN, |g| g.x);
                        paint(colors.dim, 0.5, x, y + height / 2, right - x, 1, 0.0);
                    }
                    for mark in geo.iter().flat_map(|g| &g.marks) {
                        if let Some(run) = runs.iter_mut().find(|r| r.0 == *mark && r.2 == y) {
                            run.2 = y + height;
                            continue;
                        }
                        let begun = first && above.as_ref().is_some_and(|g| g.marks.contains(mark));
                        runs.push((*mark, if begun { y - 20 } else { y }, y + height));
                    }
                    first = false;
                }
                if !iter.forward_line() {
                    break;
                }
            }
            for (mark, top, end) in runs {
                match mark {
                    Mark::Code { x } => {
                        // Runs on below the view: keep the corners out of it.
                        let end = if end >= bottom { end + 20 } else { end };
                        let (color, alpha) = colors.code_bg;
                        let (y, h) = (top - CODE_BLEED, end - top + 2 * CODE_BLEED);
                        paint(color, alpha, x, y, right - x, h, 6.0);
                    }
                    Mark::Bar { x, kind } => {
                        let color = alert_color(colors, kind);
                        paint(color, 1.0, x, top, BAR_WIDTH, end - top, 1.5);
                    }
                }
            }
        }
    }
}

/// Bar and title colour of an alert, by its path letter.
pub fn alert_color(colors: &Tags, kind: char) -> &'static str {
    match kind {
        'n' => colors.link,
        't' => colors.code,
        'i' => colors.boolean,
        'w' => colors.marker,
        'c' => colors.caution,
        _ => colors.viewport,
    }
}

glib::wrapper! {
    /// The preview's text view, painting code panels, quote bars and rules.
    pub struct PreviewView(ObjectSubclass<imp::PreviewView>) @extends gtk4::TextView, gtk4::Widget,
        @implements gtk4::Accessible, gtk4::AccessibleText, gtk4::Buildable, gtk4::ConstraintTarget, gtk4::Scrollable;
}

impl PreviewView {
    pub fn new(buffer: &gtk4::TextBuffer) -> Self {
        glib::Object::builder().property("buffer", buffer).build()
    }

    pub fn set_colors(&self, colors: &'static Tags) {
        self.imp().colors.set(Some(colors));
        self.queue_draw();
    }
}
