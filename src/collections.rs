//! The Files panel's collections: folders of remembered documents that the
//! user makes, names and nests. Purely a list — nothing on disk moves — and
//! a document in a folder no longer counts toward the recent history's cap,
//! so a folder keeps it for good.
//!
//! GTK-free so the tree operations can be unit-tested. Nodes carry a
//! session-only `id` (never persisted, assigned on load and on creation),
//! which is what the UI and drag-and-drop refer to: an index path would go
//! stale the moment a move shifts its siblings.
//!
//! Invariants: the root holds folders only (loose files *are* the recent
//! list) and a path appears at most once in the whole tree.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use gtk4::glib;
use serde::{Deserialize, Serialize};

use crate::settings::path_json;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Node {
    Folder(Folder),
    File(FileEntry),
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Folder {
    #[serde(skip)]
    pub id: u64,
    pub name: String,
    #[serde(default)]
    pub expanded: bool,
    #[serde(default)]
    pub children: Vec<Node>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct FileEntry {
    #[serde(skip)]
    pub id: u64,
    #[serde(with = "path_json")]
    pub path: PathBuf,
    /// Leads its folder, in pin order (the order among pinned siblings).
    #[serde(default)]
    pub pinned: bool,
}

impl Node {
    pub fn id(&self) -> u64 {
        match self {
            Node::Folder(f) => f.id,
            Node::File(f) => f.id,
        }
    }
}

/// A document found by `Tree::filter`.
#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    /// Its node, or None for one from the recent list.
    pub id: Option<u64>,
    pub path: PathBuf,
    /// The folders around it ("Work / Drafts"); empty for a recent one.
    pub folder: String,
}

/// Where a dragged item lands, relative to a target node.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Place {
    Into(u64),
    Before(u64),
    After(u64),
}

#[derive(Serialize, Deserialize, Default, Debug)]
pub struct Tree {
    #[serde(default)]
    pub folders: Vec<Node>,
    #[serde(skip)]
    next_id: u64,
}

pub fn path() -> PathBuf {
    gtk4::glib::user_config_dir().join("bindle").join("collections.json")
}

impl Tree {
    /// Read `collections.json`; a missing file is an empty tree. One that
    /// does not parse is set aside as `.bad` rather than overwritten blank.
    pub fn load() -> Tree {
        let path = path();
        match fs::read(&path) {
            Ok(bytes) => Tree::from_json(&bytes).unwrap_or_else(|| {
                let _ = fs::copy(&path, path.with_extension("json.bad"));
                Tree::default()
            }),
            Err(_) => Tree::default(),
        }
    }

    pub fn from_json(bytes: &[u8]) -> Option<Tree> {
        let mut tree: Tree = serde_json::from_slice(bytes).ok()?;
        tree.sanitize();
        Some(tree)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_default()
    }

    pub fn save(&self) {
        let path = path();
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let _ = crate::doc::write_atomic(&path, self.to_json().as_bytes());
    }

    /// Enforce the invariants on a hand-edited or old file, and number it.
    fn sanitize(&mut self) {
        self.folders.retain(|n| matches!(n, Node::Folder(_)));
        let mut seen = HashSet::new();
        dedup(&mut self.folders, &mut seen);
        let mut next = 0;
        number(&mut self.folders, &mut next);
        self.next_id = next;
    }

    fn fresh_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    pub fn is_empty(&self) -> bool {
        self.folders.is_empty()
    }

    pub fn node(&self, id: u64) -> Option<&Node> {
        find(&self.folders, id)
    }

    fn node_mut(&mut self, id: u64) -> Option<&mut Node> {
        find_mut(&mut self.folders, id)
    }

    pub fn folder(&self, id: u64) -> Option<&Folder> {
        match self.node(id) {
            Some(Node::Folder(f)) => Some(f),
            _ => None,
        }
    }

    pub fn file(&self, id: u64) -> Option<&FileEntry> {
        match self.node(id) {
            Some(Node::File(f)) => Some(f),
            _ => None,
        }
    }

    /// The entry for `path`, wherever it is.
    pub fn file_id(&self, path: &Path) -> Option<u64> {
        let mut found = None;
        walk(&self.folders, &mut |n| {
            if let Node::File(f) = n {
                if f.path == path {
                    found = Some(f.id);
                }
            }
        });
        found
    }

    pub fn contains_path(&self, path: &Path) -> bool {
        self.file_id(path).is_some()
    }

    /// Every document in the tree.
    pub fn paths(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        walk(&self.folders, &mut |n| {
            if let Node::File(f) = n {
                out.push(f.path.clone());
            }
        });
        out
    }

    /// The folders enclosing `id`, outermost first (empty for a root folder
    /// or an unknown id).
    pub fn ancestors(&self, id: u64) -> Vec<u64> {
        fn go(nodes: &[Node], id: u64, chain: &mut Vec<u64>) -> bool {
            for n in nodes {
                if n.id() == id {
                    return true;
                }
                if let Node::Folder(f) = n {
                    chain.push(f.id);
                    if go(&f.children, id, chain) {
                        return true;
                    }
                    chain.pop();
                }
            }
            false
        }
        let mut chain = Vec::new();
        if go(&self.folders, id, &mut chain) { chain } else { Vec::new() }
    }

    /// The folder directly holding `id` (None at the root).
    pub fn parent(&self, id: u64) -> Option<u64> {
        self.ancestors(id).last().copied()
    }

    /// Documents in a folder, subfolders included.
    pub fn count_files(&self, id: u64) -> usize {
        let mut n = 0;
        if let Some(f) = self.folder(id) {
            walk(&f.children, &mut |c| n += matches!(c, Node::File(_)) as usize);
        }
        n
    }

    /// Every folder, depth first in display order, with its path label
    /// ("Work / Drafts") — the "Move to" menu.
    pub fn folder_list(&self) -> Vec<(u64, String)> {
        fn go(nodes: &[Node], prefix: &str, out: &mut Vec<(u64, String)>) {
            for n in display(nodes) {
                if let Node::Folder(f) = n {
                    let label = if prefix.is_empty() {
                        f.name.clone()
                    } else {
                        format!("{prefix} / {}", f.name)
                    };
                    out.push((f.id, label.clone()));
                    go(&f.children, &label, out);
                }
            }
        }
        let mut out = Vec::new();
        go(&self.folders, "", &mut out);
        out
    }

    /// Documents matching the Files panel's filter, best first. `loose` are
    /// the panel's recent rows, `history` the recent files, newest first.
    /// Every word must appear in the file name or in the names of the
    /// folders around it — never in the path on disk, where a word like
    /// "home" would match everything. File-name matches come before
    /// folder-only ones, names starting with the query before the rest, and
    /// within a group the most recently opened.
    pub fn filter(&self, query: &str, loose: &[PathBuf], history: &[PathBuf]) -> Vec<Hit> {
        fn go(nodes: &[Node], folder: &str, out: &mut Vec<Hit>) {
            for n in display(nodes) {
                match n {
                    Node::Folder(f) if folder.is_empty() => go(&f.children, &f.name, out),
                    Node::Folder(f) => go(&f.children, &format!("{folder} / {}", f.name), out),
                    Node::File(f) => out.push(Hit {
                        id: Some(f.id),
                        path: f.path.clone(),
                        folder: folder.to_string(),
                    }),
                }
            }
        }
        let query = fold(query.trim());
        let words: Vec<&str> = query.split_whitespace().collect();
        if words.is_empty() {
            return Vec::new();
        }
        let mut all = Vec::new();
        go(&self.folders, "", &mut all);
        all.extend(loose.iter().map(|p| Hit { id: None, path: p.clone(), folder: String::new() }));
        let mut hits: Vec<((u8, usize), Hit)> = all
            .into_iter()
            .filter_map(|hit| {
                let name = fold(&hit.path.file_name()?.to_string_lossy());
                let folder = fold(&hit.folder);
                let rank = if name.starts_with(&query) {
                    0
                } else if words.iter().all(|w| name.contains(w)) {
                    1
                } else if words.iter().all(|w| name.contains(w) || folder.contains(w)) {
                    2
                } else {
                    return None;
                };
                let age = history.iter().position(|p| *p == hit.path).unwrap_or(usize::MAX);
                Some(((rank, age), hit))
            })
            .collect();
        hits.sort_by_key(|(key, _)| *key);
        hits.into_iter().map(|(_, hit)| hit).collect()
    }

    /// New folder at the end of `parent` (or of the root). None if the
    /// parent is not a folder.
    pub fn add_folder(&mut self, parent: Option<u64>, name: &str) -> Option<u64> {
        let id = self.fresh_id();
        let folder = Node::Folder(Folder {
            id,
            name: name.trim().to_string(),
            expanded: true,
            children: Vec::new(),
        });
        match parent {
            None => self.folders.push(folder),
            Some(p) => match self.node_mut(p) {
                Some(Node::Folder(f)) => f.children.push(folder),
                _ => return None,
            },
        }
        Some(id)
    }

    /// Sort alphabetically — the folder `id` and everything under it, or
    /// with None the whole tree. Pinned files keep their pin order.
    /// Returns the order from before, for `undo_sort`.
    pub fn sort(&mut self, id: Option<u64>) -> Vec<Node> {
        let before = self.folders.clone();
        match id {
            None => sort_nodes(&mut self.folders),
            Some(id) => {
                if let Some(Node::Folder(f)) = self.node_mut(id) {
                    sort_nodes(&mut f.children);
                }
            }
        }
        before
    }

    /// Put back the order `sort` returned, if nothing has moved since it
    /// left the tree as `sorted` (folders opened or closed meanwhile stay
    /// that way). False when something changed, so nothing is undone.
    pub fn undo_sort(&mut self, mut before: Vec<Node>, sorted: &[Node]) -> bool {
        if !same_order(&self.folders, sorted) {
            return false;
        }
        carry_expanded(&self.folders, &mut before);
        self.folders = before;
        true
    }

    pub fn rename(&mut self, id: u64, name: &str) {
        if let Some(Node::Folder(f)) = self.node_mut(id) {
            f.name = name.trim().to_string();
        }
    }

    pub fn is_expanded(&self, id: u64) -> bool {
        self.folder(id).is_some_and(|f| f.expanded)
    }

    pub fn set_expanded(&mut self, id: u64, expanded: bool) {
        if let Some(Node::Folder(f)) = self.node_mut(id) {
            f.expanded = expanded;
        }
    }

    /// Remove a node from wherever it is.
    pub fn take(&mut self, id: u64) -> Option<Node> {
        fn go(nodes: &mut Vec<Node>, id: u64) -> Option<Node> {
            if let Some(i) = nodes.iter().position(|n| n.id() == id) {
                return Some(nodes.remove(i));
            }
            nodes.iter_mut().find_map(|n| match n {
                Node::Folder(f) => go(&mut f.children, id),
                Node::File(_) => None,
            })
        }
        go(&mut self.folders, id)
    }

    /// Delete a folder; the documents in it (and in its subfolders) are
    /// returned, so the caller can hand them back to the recent list.
    pub fn delete_folder(&mut self, id: u64) -> Vec<FileEntry> {
        let mut freed = Vec::new();
        if let Some(Node::Folder(f)) = self.node(id) {
            walk(&f.children, &mut |n| {
                if let Node::File(e) = n {
                    freed.push(e.clone());
                }
            });
        } else {
            return freed;
        }
        self.take(id);
        freed
    }

    /// Point an entry at a new path (Locate…). An entry already holding
    /// that path elsewhere gives way, so the path stays unique.
    pub fn relocate(&mut self, id: u64, path: PathBuf) {
        if let Some(other) = self.file_id(&path).filter(|&o| o != id) {
            self.take(other);
        }
        if let Some(Node::File(f)) = self.node_mut(id) {
            f.path = path;
        }
    }

    /// Pin or unpin. A new pin joins the bottom of its folder's pinned
    /// group, so the existing pins keep their order.
    pub fn set_pinned(&mut self, id: u64, pinned: bool) {
        let Some(parent) = self.parent(id) else { return };
        let Some(Node::Folder(folder)) = self.node_mut(parent) else { return };
        let kids = &mut folder.children;
        let Some(i) = kids.iter().position(|n| n.id() == id) else { return };
        let Node::File(mut entry) = kids.remove(i) else { unreachable!() };
        entry.pinned = pinned;
        let at = if pinned {
            kids.iter().rposition(is_pinned).map_or(0, |p| p + 1)
        } else {
            i
        };
        kids.insert(at.min(kids.len()), Node::File(entry));
    }

    /// Whether moving node `moving` (None: a document from the recent list)
    /// to `place` is allowed: a file never lands at the root, and a folder
    /// never inside itself.
    pub fn can_place(&self, moving: Option<u64>, place: Place) -> bool {
        let (target, into) = match place {
            Place::Into(t) => (t, true),
            Place::Before(t) | Place::After(t) => (t, false),
        };
        let Some(target_node) = self.node(target) else { return false };
        if into && !matches!(target_node, Node::Folder(_)) {
            return false;
        }
        let moving_folder = match moving {
            Some(m) => match self.node(m) {
                Some(Node::Folder(_)) => true,
                Some(Node::File(_)) => false,
                None => return false,
            },
            None => false,
        };
        if let Some(m) = moving {
            if m == target || self.ancestors(target).contains(&m) {
                return false;
            }
        }
        // Beside a root node means at the root: folders only.
        if !into && self.parent(target).is_none() && !moving_folder {
            return false;
        }
        true
    }

    /// Move an existing node. False (and nothing changed) if not allowed.
    pub fn move_node(&mut self, id: u64, place: Place) -> bool {
        if !self.can_place(Some(id), place) {
            return false;
        }
        let Some(node) = self.take(id) else { return false };
        self.insert(node, place)
    }

    /// File `path` at `place`, taking it from wherever it was in the tree.
    pub fn place_file(&mut self, path: &Path, pinned: bool, place: Place) -> bool {
        if let Some(id) = self.file_id(path) {
            return self.move_node(id, place);
        }
        if !self.can_place(None, place) {
            return false;
        }
        let id = self.fresh_id();
        let entry = Node::File(FileEntry { id, path: path.to_path_buf(), pinned });
        self.insert(entry, place)
    }

    fn insert(&mut self, node: Node, place: Place) -> bool {
        match place {
            Place::Into(t) => match self.node_mut(t) {
                Some(Node::Folder(f)) => {
                    f.children.push(node);
                    true
                }
                _ => false,
            },
            Place::Before(t) | Place::After(t) => {
                let after = matches!(place, Place::After(_));
                let siblings = match self.parent(t) {
                    None => &mut self.folders,
                    Some(p) => match self.node_mut(p) {
                        Some(Node::Folder(f)) => &mut f.children,
                        _ => return false,
                    },
                };
                let Some(i) = siblings.iter().position(|n| n.id() == t) else { return false };
                siblings.insert(i + after as usize, node);
                true
            }
        }
    }
}

/// A folder's children in display order: subfolders, then pinned files
/// (pin order), then the other files — each group in stored order.
pub fn display(children: &[Node]) -> Vec<&Node> {
    let folders = children.iter().filter(|n| matches!(n, Node::Folder(_)));
    let pinned = children.iter().filter(|n| is_pinned(n));
    let files = children.iter().filter(|n| matches!(n, Node::File(f) if !f.pinned));
    folders.chain(pinned).chain(files).collect()
}

/// One run of a name for sorting: digits compare by value (length first,
/// leading zeros dropped), so `note2` comes before `note10`; text compares
/// case-insensitively. Number runs sort before text runs, as in Files.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Chunk {
    Num(usize, String),
    Text(String),
}

fn natural_key(name: &str) -> (Vec<Chunk>, String) {
    let mut chunks = Vec::new();
    let mut run = String::new();
    let mut digits = false;
    let flush = |run: &mut String, digits: bool, chunks: &mut Vec<Chunk>| {
        if run.is_empty() {
            return;
        }
        if digits {
            let n = run.trim_start_matches('0').to_string();
            chunks.push(Chunk::Num(n.len(), n));
        } else {
            chunks.push(Chunk::Text(run.to_lowercase()));
        }
        run.clear();
    };
    for c in name.chars() {
        let d = c.is_ascii_digit();
        if d != digits {
            flush(&mut run, digits, &mut chunks);
            digits = d;
        }
        run.push(c);
    }
    flush(&mut run, digits, &mut chunks);
    (chunks, name.to_string())
}

/// A folder's name, a file's file name.
fn sort_name(n: &Node) -> String {
    match n {
        Node::Folder(f) => f.name.clone(),
        Node::File(f) => f.path.file_name().map_or_else(
            || f.path.display().to_string(),
            |s| s.to_string_lossy().into_owned(),
        ),
    }
}

/// Sorts `nodes` and every folder under it: folders by name, then the
/// pinned files in their pin order, then the other files by name.
fn sort_nodes(nodes: &mut Vec<Node>) {
    let all = std::mem::take(nodes);
    let (mut folders, files): (Vec<Node>, Vec<Node>) =
        all.into_iter().partition(|n| matches!(n, Node::Folder(_)));
    let (pinned, mut rest): (Vec<Node>, Vec<Node>) = files.into_iter().partition(is_pinned);
    folders.sort_by_cached_key(|n| natural_key(&sort_name(n)));
    rest.sort_by_cached_key(|n| natural_key(&sort_name(n)));
    for n in &mut folders {
        if let Node::Folder(f) = n {
            sort_nodes(&mut f.children);
        }
    }
    nodes.extend(folders.into_iter().chain(pinned).chain(rest));
}

/// `a` and `b` hold the same nodes in the same order. Which folders are
/// open doesn't count.
fn same_order(a: &[Node], b: &[Node]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| match (x, y) {
            (Node::Folder(x), Node::Folder(y)) => {
                x.id == y.id && x.name == y.name && same_order(&x.children, &y.children)
            }
            (Node::File(x), Node::File(y)) => x == y,
            _ => false,
        })
}

/// Copy the open/closed state of every folder in `from` onto the folder
/// with the same id in `to`.
fn carry_expanded(from: &[Node], to: &mut [Node]) {
    let mut open = std::collections::HashMap::new();
    walk(from, &mut |n| {
        if let Node::Folder(f) = n {
            open.insert(f.id, f.expanded);
        }
    });
    fn go(nodes: &mut [Node], open: &std::collections::HashMap<u64, bool>) {
        for n in nodes {
            if let Node::Folder(f) = n {
                if let Some(e) = open.get(&f.id) {
                    f.expanded = *e;
                }
                go(&mut f.children, open);
            }
        }
    }
    go(to, &open);
}

/// Cap the recent history at `max` documents, not counting the ones `kept`
/// (filed in a folder): those stay wherever they are in the list, except
/// past the cut, where they go with the rest.
pub fn cap_recent(list: &mut Vec<PathBuf>, max: usize, kept: impl Fn(&Path) -> bool) {
    let mut counted = 0;
    let cut = list.iter().position(|p| {
        if kept(p) {
            return false;
        }
        counted += 1;
        counted > max
    });
    if let Some(cut) = cut {
        list.truncate(cut);
    }
}

fn is_pinned(n: &Node) -> bool {
    matches!(n, Node::File(f) if f.pinned)
}

fn find(nodes: &[Node], id: u64) -> Option<&Node> {
    for n in nodes {
        if n.id() == id {
            return Some(n);
        }
        if let Node::Folder(f) = n {
            if let Some(hit) = find(&f.children, id) {
                return Some(hit);
            }
        }
    }
    None
}

fn find_mut(nodes: &mut [Node], id: u64) -> Option<&mut Node> {
    for n in nodes {
        if n.id() == id {
            return Some(n);
        }
        if let Node::Folder(f) = n {
            if let Some(hit) = find_mut(&mut f.children, id) {
                return Some(hit);
            }
        }
    }
    None
}

fn walk<'a>(nodes: &'a [Node], f: &mut impl FnMut(&'a Node)) {
    for n in nodes {
        f(n);
        if let Node::Folder(folder) = n {
            walk(&folder.children, f);
        }
    }
}

fn number(nodes: &mut [Node], next: &mut u64) {
    for n in nodes {
        *next += 1;
        match n {
            Node::Folder(f) => {
                f.id = *next;
                number(&mut f.children, next);
            }
            Node::File(f) => f.id = *next,
        }
    }
}

fn dedup(nodes: &mut Vec<Node>, seen: &mut HashSet<PathBuf>) {
    nodes.retain(|n| match n {
        Node::File(f) => seen.insert(f.path.clone()),
        Node::Folder(_) => true,
    });
    for n in nodes {
        if let Node::Folder(f) = n {
            dedup(&mut f.children, seen);
        }
    }
}

/// For comparing names as they look: lower case, and accented letters in one
/// form, since a file from a Mac often stores "å" as "a" and a ring.
fn fold(text: &str) -> String {
    glib::normalize(text.to_lowercase(), glib::NormalizeMode::DefaultCompose).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    #[test]
    fn filter_ranks_names_over_folders_and_ignores_disk_paths() {
        let mut t = Tree::default();
        let work = t.add_folder(None, "Work").unwrap();
        let drafts = t.add_folder(Some(work), "Ærlige Drafts").unwrap();
        t.place_file(&p("/home/x/budget.md"), false, Place::Into(work));
        t.place_file(&p("/home/x/old-notes.md"), false, Place::Into(drafts));
        let loose = [p("/home/x/Notes.md"), p("/home/x/my notes.md"), p("/home/x/work.md")];
        let history = [p("/home/x/old-notes.md"), p("/home/x/my notes.md")];
        let names = |q: &str| -> Vec<String> {
            t.filter(q, &loose, &history)
                .iter()
                .map(|h| h.path.file_name().unwrap().to_string_lossy().into_owned())
                .collect()
        };
        // Prefix first, then the most recently opened.
        assert_eq!(names("NOTES"), ["Notes.md", "old-notes.md", "my notes.md"]);
        // A folder's name lists what is in it, nested folders included.
        assert_eq!(names("work"), ["work.md", "old-notes.md", "budget.md"]);
        // Words may hit the name and the folder, in any order.
        assert_eq!(names("old ærlige"), ["old-notes.md"]);
        assert_eq!(t.filter("old", &loose, &history)[0].folder, "Work / Ærlige Drafts");
        assert!(names("home").is_empty());
        assert!(names("  ").is_empty());
    }

    #[test]
    fn filter_matches_accents_however_they_are_stored() {
        let mut t = Tree::default();
        let folder = t.add_folder(None, "Bla\u{30a}").unwrap();
        assert!(t.place_file(&p("/møte pa\u{30a} jobb.md"), false, Place::Into(folder)));
        for q in ["p\u{e5}", "pa\u{30a}", "P\u{c5}", "bl\u{e5}"] {
            assert_eq!(t.filter(q, &[], &[]).len(), 1, "{q}");
        }
        assert_eq!(t.filter("bla\u{30a}", &[p("/bl\u{e5}.md")], &[]).len(), 2);
    }

    /// Work { a, Drafts { b } }, Home {}
    fn sample() -> (Tree, u64, u64, u64) {
        let mut t = Tree::default();
        let work = t.add_folder(None, "Work").unwrap();
        let drafts = t.add_folder(Some(work), "Drafts").unwrap();
        let home = t.add_folder(None, "Home").unwrap();
        assert!(t.place_file(&p("/a.md"), false, Place::Into(work)));
        assert!(t.place_file(&p("/b.md"), false, Place::Into(drafts)));
        (t, work, drafts, home)
    }

    fn names(t: &Tree, nodes: &[Node]) -> Vec<String> {
        let _ = t;
        display(nodes)
            .into_iter()
            .map(|n| match n {
                Node::Folder(f) => f.name.clone(),
                Node::File(f) => f.path.display().to_string(),
            })
            .collect()
    }

    #[test]
    fn a_path_lives_in_one_place() {
        let (mut t, work, _, home) = sample();
        assert!(t.place_file(&p("/b.md"), false, Place::Into(home)));
        assert_eq!(t.paths().iter().filter(|x| **x == p("/b.md")).count(), 1);
        assert_eq!(t.parent(t.file_id(&p("/b.md")).unwrap()), Some(home));
        assert_eq!(t.count_files(work), 1);
    }

    #[test]
    fn files_never_land_at_the_root() {
        let (mut t, work, _, home) = sample();
        assert!(!t.place_file(&p("/c.md"), false, Place::Before(work)));
        let a = t.file_id(&p("/a.md")).unwrap();
        assert!(!t.move_node(a, Place::After(home)));
        assert!(t.contains_path(&p("/a.md")));
        assert!(!t.contains_path(&p("/c.md")));
        // Beside a file inside a folder is fine.
        assert!(t.place_file(&p("/c.md"), false, Place::Before(a)));
        assert_eq!(t.parent(t.file_id(&p("/c.md")).unwrap()), Some(work));
    }

    #[test]
    fn a_folder_cannot_move_into_itself() {
        let (mut t, work, drafts, home) = sample();
        assert!(!t.move_node(work, Place::Into(work)));
        assert!(!t.move_node(work, Place::Into(drafts)));
        let b = t.file_id(&p("/b.md")).unwrap();
        assert!(!t.move_node(work, Place::Before(b)));
        assert!(t.move_node(home, Place::Into(drafts)));
        assert_eq!(t.ancestors(home), vec![work, drafts]);
        // Reorder at the root.
        assert!(t.move_node(drafts, Place::After(work)));
        let order: Vec<u64> = t.folders.iter().map(Node::id).collect();
        assert_eq!(order, vec![work, drafts]);
    }

    #[test]
    fn display_puts_folders_then_pins_then_files() {
        let (mut t, work, _, _) = sample();
        t.place_file(&p("/c.md"), false, Place::Into(work));
        t.place_file(&p("/d.md"), false, Place::Into(work));
        t.set_pinned(t.file_id(&p("/d.md")).unwrap(), true);
        t.set_pinned(t.file_id(&p("/c.md")).unwrap(), true);
        let kids = &t.folder(work).unwrap().children;
        assert_eq!(names(&t, kids), ["Drafts", "/d.md", "/c.md", "/a.md"]);
        t.set_pinned(t.file_id(&p("/d.md")).unwrap(), false);
        let kids = &t.folder(work).unwrap().children;
        assert_eq!(names(&t, kids), ["Drafts", "/c.md", "/d.md", "/a.md"]);
    }

    #[test]
    fn sort_orders_one_folder_or_the_whole_tree() {
        let (mut t, work, drafts, _) = sample();
        t.add_folder(None, "alpha");
        t.add_folder(Some(work), "Zed");
        t.add_folder(Some(drafts), "Q");
        t.add_folder(Some(drafts), "b");
        t.place_file(&p("/x/C.md"), false, Place::Into(work));
        t.place_file(&p("/y/B.md"), false, Place::Into(work));
        // One folder: its subtree only, the root stays as it was.
        t.sort(Some(work));
        assert_eq!(names(&t, &t.folders), ["Work", "Home", "alpha"]);
        let kids = &t.folder(work).unwrap().children;
        assert_eq!(names(&t, kids), ["Drafts", "Zed", "/a.md", "/y/B.md", "/x/C.md"]);
        assert_eq!(names(&t, &t.folder(drafts).unwrap().children), ["b", "Q", "/b.md"]);
        t.sort(None);
        assert_eq!(names(&t, &t.folders), ["alpha", "Home", "Work"]);
    }

    #[test]
    fn sort_keeps_pin_order_and_counts_numbers_by_value() {
        let (mut t, work, _, _) = sample();
        for f in ["/n10.md", "/n2.md", "/z.md", "/m.md"] {
            t.place_file(&p(f), false, Place::Into(work));
        }
        t.set_pinned(t.file_id(&p("/z.md")).unwrap(), true);
        t.set_pinned(t.file_id(&p("/m.md")).unwrap(), true);
        t.sort(Some(work));
        let kids = &t.folder(work).unwrap().children;
        assert_eq!(names(&t, kids), ["Drafts", "/z.md", "/m.md", "/a.md", "/n2.md", "/n10.md"]);
    }

    #[test]
    fn undo_sort_restores_unless_something_moved() {
        let (mut t, work, drafts, home) = sample();
        let before = t.sort(None);
        let sorted = t.folders.clone();
        t.set_expanded(drafts, false);
        assert!(t.undo_sort(before, &sorted));
        assert_eq!(names(&t, &t.folders), ["Work", "Home"]);
        assert!(!t.is_expanded(drafts), "the fold made after sorting stays");
        // A move after the sort: the undo is refused and changes nothing.
        let before = t.sort(None);
        let sorted = t.folders.clone();
        assert!(t.move_node(home, Place::Into(work)));
        assert!(!t.undo_sort(before, &sorted));
        assert_eq!(t.parent(home), Some(work));
    }

    #[test]
    fn deleting_a_folder_frees_everything_under_it() {
        let (mut t, work, _, home) = sample();
        let freed: Vec<PathBuf> = t.delete_folder(work).into_iter().map(|e| e.path).collect();
        assert_eq!(freed, [p("/b.md"), p("/a.md")]);
        assert!(t.paths().is_empty());
        assert_eq!(t.folders.len(), 1);
        assert_eq!(t.folders[0].id(), home);
    }

    #[test]
    fn relocate_keeps_paths_unique() {
        let (mut t, _, _, _) = sample();
        let a = t.file_id(&p("/a.md")).unwrap();
        t.relocate(a, p("/b.md"));
        assert_eq!(t.paths(), [p("/b.md")]);
        assert_eq!(t.file_id(&p("/b.md")), Some(a));
    }

    #[test]
    fn json_round_trips_and_is_sanitized() {
        let (t, _, _, _) = sample();
        let back = Tree::from_json(t.to_json().as_bytes()).unwrap();
        assert_eq!(back.folders.len(), 2);
        assert_eq!(back.paths(), t.paths());
        assert_eq!(back.folder_list().iter().map(|f| f.1.clone()).collect::<Vec<_>>(),
            ["Work", "Work / Drafts", "Home"]);
        // A loose file at the root and a duplicate are dropped.
        let raw = r#"{"folders":[{"file":{"path":"/x.md"}},
            {"folder":{"name":"A","children":[{"file":{"path":"/y.md"}},{"file":{"path":"/y.md","pinned":true}}]}}]}"#;
        let t = Tree::from_json(raw.as_bytes()).unwrap();
        assert_eq!(t.paths(), [p("/y.md")]);
        // Fresh ids don't collide with loaded ones.
        let mut t = t;
        let new = t.add_folder(None, "B").unwrap();
        let mut ids = Vec::new();
        walk(&t.folders, &mut |n| ids.push(n.id()));
        assert!(ids.iter().filter(|&&i| i == new).count() == 1);
    }

    #[test]
    fn filed_documents_do_not_count_toward_the_cap() {
        let mut list: Vec<PathBuf> = (0..6).map(|i| p(&format!("/{i}"))).collect();
        let kept = |x: &Path| x == Path::new("/1") || x == Path::new("/2");
        cap_recent(&mut list, 3, kept);
        assert_eq!(list, [p("/0"), p("/1"), p("/2"), p("/3"), p("/4")]);
        let mut list: Vec<PathBuf> = (0..3).map(|i| p(&format!("/{i}"))).collect();
        cap_recent(&mut list, 3, |_| false);
        assert_eq!(list.len(), 3);
    }
}
