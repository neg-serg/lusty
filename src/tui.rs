//! Interactive file picker: raw-mode terminal UI with dual RU/EN layout,
//! dircolors coloring and the Lusty key bindings.
//!
//! Selection prints one line per opened path to stdout:
//! ACTION<TAB>ABSOLUTE_PATH (action is edit/tabedit/split/vsplit), then exits 0.
//! Every marked entry is printed, in mark order. Cancel exits 1 with no output.
//! Directory selection and C-w re-root the picker in place.
//!
//! The interaction layer — action registry, directory history, locked mode,
//! help overlay, status flags, path insertion — is ported from
//! `fzf-navigator` (see CREDITS.md); `lusty-core::{keys, history, paths,
//! icon_theme}` holds the parts that need no terminal.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crossterm::cursor;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{self};

use crate::contrast;
use lusty_core::cache;
use lusty_core::colors::{self, Colors};
use lusty_core::history::DirHistory;
use lusty_core::icon_theme::IconTheme;
use lusty_core::keys::{Action, Key, Keymap, NamedKey, BUILTIN_HELP};
use lusty_core::listing::{Entry, FileKind, Options};
use lusty_core::paths;
// The RU→EN table lives in the shared crate now (mirrored by the Lua front-end
// through `lusty --ru-map`); re-exported so call sites keep their names.
use lusty_core::rank;
use lusty_core::text::sanitize_display;
pub use lusty_fuzzy::layout::{normalize_query_char, ru_to_en};

/// Kitty graphics protocol support: `LUSTY_KITTY` overrides (`0` disables),
/// otherwise auto-detected from the environment (kitty sets `KITTY_WINDOW_ID`
/// and a `*kitty*` TERM). Without it the pane keeps the ANSI-art fallback.
fn kitty_enabled() -> bool {
    match std::env::var("LUSTY_KITTY") {
        Ok(v) => v == "1" || v.eq_ignore_ascii_case("true"),
        Err(_) => {
            std::env::var_os("KITTY_WINDOW_ID").is_some()
                || std::env::var("TERM")
                    .map(|t| t.contains("kitty"))
                    .unwrap_or(false)
        }
    }
}

/// Emit the selection: one `ACTION<TAB>PATH` line per path, in the order the
/// caller collected them (mark order). Paths go out as raw bytes so a non-UTF8
/// name reaches the consumer verbatim instead of through a lossy `display()`.
fn write_selection<W: Write>(out: &mut W, action: &str, paths: &[PathBuf]) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    for path in paths {
        out.write_all(action.as_bytes())?;
        out.write_all(b"\t")?;
        out.write_all(path.as_os_str().as_bytes())?;
        out.write_all(b"\n")?;
    }
    out.flush()
}

/// Same framing as [`write_selection`] for values that are already text: the
/// `insert` action emits paths relative to the launch directory, which are
/// strings by construction (see [`paths::insert_paths`]).
fn write_lines<W: Write>(out: &mut W, action: &str, items: &[String]) -> io::Result<()> {
    for item in items {
        out.write_all(action.as_bytes())?;
        out.write_all(b"\t")?;
        out.write_all(item.as_bytes())?;
        out.write_all(b"\n")?;
    }
    out.flush()
}

/// Base64 for the OSC 52 clipboard payload (RFC 4648 alphabet, padded). Small
/// enough to keep in-tree instead of pulling a dependency for one escape.
fn base64(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// OSC 52 clipboard write. The selection is not echoed to the terminal and the
/// sequence is a no-op on terminals that do not implement it, which is why the
/// picker also reports the copy in its status line.
fn osc52(text: &str) -> String {
    format!("\u{1b}]52;c;{}\u{1b}\\", base64(text.as_bytes()))
}

/// Map a crossterm event onto the registry's key type. Shift is folded into the
/// character (`Shift-p` arrives as `Char('P')`), and a NUL byte — how terminals
/// report `ctrl-space` — becomes the named space key.
fn key_from_event(code: KeyCode, modifiers: KeyModifiers) -> Option<Key> {
    let ctrl = modifiers.contains(KeyModifiers::CONTROL);
    let alt = modifiers.contains(KeyModifiers::ALT);
    let named = match code {
        KeyCode::Esc => Some(NamedKey::Esc),
        KeyCode::Enter => Some(NamedKey::Enter),
        KeyCode::Tab => Some(NamedKey::Tab),
        KeyCode::Backspace => Some(NamedKey::Backspace),
        KeyCode::Delete => Some(NamedKey::Delete),
        KeyCode::Up => Some(NamedKey::Up),
        KeyCode::Down => Some(NamedKey::Down),
        KeyCode::Left => Some(NamedKey::Left),
        KeyCode::Right => Some(NamedKey::Right),
        KeyCode::Home => Some(NamedKey::Home),
        KeyCode::End => Some(NamedKey::End),
        KeyCode::PageUp => Some(NamedKey::PageUp),
        KeyCode::PageDown => Some(NamedKey::PageDown),
        _ => None,
    };
    if let Some(named) = named {
        return Some(Key::named(named).with_ctrl(ctrl).with_alt(alt));
    }
    match code {
        KeyCode::Char('\0') => Some(Key::named(NamedKey::Space).with_ctrl(true)),
        KeyCode::Char(c) => Some(Key::ch(c).with_ctrl(ctrl).with_alt(alt)),
        _ => None,
    }
}

/// A printable key is one that must reach the prompt when the prompt is not
/// empty: the ported browse-mode keys (`/`, `[`, `\`, `?`) are shadows of real
/// characters, and eating them would make them untypeable.
fn is_printable(key: Key) -> bool {
    matches!(key.char(), Some(c) if (c.is_ascii_graphic() || c == ' ') && !key.ctrl && !key.alt)
}

/// Where one press goes: an action, or the prompt as text.
///
/// The registry owns modified keys (ctrl/alt/named) unconditionally. A key that
/// *prints* a character owns the press only while the prompt is empty — that is
/// the browse mode the shell version lives in. Once there is text to extend,
/// the character is typed, so `,`, `.`, `/`, `?`, `[` and `\` all stay reachable
/// (`/` is the exception: it is the descend key and decides for itself whether
/// it descends or types a slash).
fn route_key(keymap: &Keymap, key: Key, query: &str) -> Option<Action> {
    let action = keymap.action_of(key)?;
    if query.is_empty() || action == Action::Descend || !is_printable(key) {
        return Some(action);
    }
    None
}

/// Append one typed character to the query, going through the RU→EN layout
/// table. This is the **only** place a character enters the prompt, so a
/// comma stays a comma, a dot stays a dot and a slash stays a slash: the table
/// maps Cyrillic letters back to their EN keys and passes every printable
/// ASCII character through untouched. Returns whether the query changed.
fn type_into(query: &mut String, ch: char) -> bool {
    match normalize_query_char(ch) {
        Some(c) => {
            query.push(c);
            true
        }
        None => false,
    }
}

/// Entry layout of the standalone panel: a plain single column, an adaptive
/// multi-column grid, or the eza -l style rows with mode/size/date.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ViewMode {
    List,
    Grid,
    Long,
}

impl ViewMode {
    /// Parse the CLI/env spelling (`list`, `grid`, `long`).
    pub fn parse(s: &str) -> Option<ViewMode> {
        match s.trim() {
            "list" => Some(ViewMode::List),
            "grid" => Some(ViewMode::Grid),
            "long" => Some(ViewMode::Long),
            _ => None,
        }
    }

    /// Next mode for the `alt-v` cycle: list -> grid -> long -> list.
    pub fn next(self) -> ViewMode {
        match self {
            ViewMode::List => ViewMode::Grid,
            ViewMode::Grid => ViewMode::Long,
            ViewMode::Long => ViewMode::List,
        }
    }
}

pub struct App {
    root: PathBuf,
    opts: Options,
    hidden: Option<Vec<Entry>>,
    dots: Option<Vec<Entry>>,
    query: String,
    ranked: Vec<usize>,
    needs_rank: bool,
    selected: usize,
    /// Marked entries in mark order. Absolute paths, so marks survive a new
    /// query, a sort change and a re-root; toggling removes duplicates.
    marked: Vec<PathBuf>,
    offset: usize,
    size: (usize, usize),
    cursor_row: Option<usize>,
    box_w: usize,   // panel width in columns (the whole panel, no frame)
    box_h: usize,   // panel height in rows (the whole panel, no frame)
    pop_top: usize, // 0-based screen row of the panel's first row
    /// Row under the launch command line: the panel hangs from here and a
    /// resize only moves it up when it no longer fits below that row.
    anchor: usize,
    /// Band the last frame occupied: (top row, height). `draw` erases it
    /// first, so a moved, resized or shrunken panel leaves no stale rows.
    drawn: Option<(usize, usize)>,
    ui_rows: Option<usize>,  // user panel height in rows
    ui_width: Option<usize>, // user panel width in columns
    view: ViewMode,          // list (one column), grid (adaptive) or long (meta rows)
    icons: bool,             // nerd-font icons per entry + dir icon before the prompt
    reverse: bool,           // eza --reverse per depth
    dirs_first: bool,        // eza --group-dirs-first
    sort_mode: u8,           // 0 name, 1 ext, 2 size, 3 time
    cols_mask: u8,           // long view fields: 1 perm, 2 user, 4 size, 8 time
    maxw: usize,             // widest label (chars) in the current listing
    total: usize,            // entries in the listing the current query filters
    palette: Colors,
    preview_on: bool,         // right preview pane (alt-p toggles)
    preview_w: usize,         // pane width in columns
    pane_kind: u8,            // 0 off, 1 dim text (git/man/info), 2 chafa art
    pane: Vec<String>,        // pre-clipped pane rows (preview_w wide)
    pane_key: Option<String>, // cache key: path + size + geometry
    pane_rx: Option<std::sync::mpsc::Receiver<(String, lusty_core::preview::Pane, Option<String>)>>, // in-flight render
    pane_kitty: Option<String>, // kitty graphics sequence for an image pane
    kitty: bool,                // terminal speaks the kitty graphics protocol
    kitty_drawn: bool,          // an image is currently placed
    kitty_key: Option<String>,  // pane key the placed image belongs to
    // --- ported from fzf-navigator (see CREDITS.md) ---
    keymap: Keymap,              // action registry: key dispatch and `?` help share it
    history: DirHistory,         // back/forward/session-start over browsed directories
    locked: bool,                // `L`: keep the launch dir as the anchor for paths
    dots_on: bool,               // `H`: hidden files shown regardless of the query
    skipped_on: bool,            // `I`: prune the --skip directories
    skip_spec: Vec<String>,      // the --skip list `I` toggles
    help_on: bool,               // `?`: keymap overlay instead of the entry grid
    help_offset: usize,          // first help row on screen
    notice: Option<String>,      // one-shot status line (copied N paths, reloaded…)
    hidden_shown: usize,         // entries hidden by the dot rule, for the `-N` flag
    hidden_count: Option<usize>, // memoised readdir count behind `-N`
    icon_theme: Option<IconTheme>, // per-extension icon colours from theme.yml
}

impl App {
    pub fn new(root: PathBuf, opts: Options) -> App {
        let palette = colors::load();
        let skip_spec = opts.skip_dirs.clone();
        let history = DirHistory::new(root.clone());
        App {
            root,
            opts,
            hidden: None,
            dots: None,
            query: String::new(),
            ranked: Vec::new(),
            needs_rank: true,
            selected: 0,
            marked: Vec::new(),
            offset: 0,
            size: (80, 24),
            cursor_row: None,
            box_w: 78,
            box_h: OUTER_ROWS,
            pop_top: 0,
            anchor: 0,
            drawn: None,
            ui_rows: None,
            ui_width: None,
            view: ViewMode::List,
            icons: std::env::var("LUSTY_ICONS")
                .map(|v| v == "1")
                .unwrap_or(false),
            reverse: false,
            dirs_first: false,
            sort_mode: 0,
            cols_mask: 15,
            maxw: 0,
            total: 0,
            palette,
            preview_on: false,
            preview_w: 40,
            pane_kind: 0,
            pane: Vec::new(),
            pane_key: None,
            pane_rx: None,
            pane_kitty: None,
            kitty: kitty_enabled(),
            kitty_drawn: false,
            kitty_key: None,
            keymap: Keymap::defaults(),
            history,
            locked: std::env::var("LUSTY_LOCK_CWD")
                .map(|v| v == "1")
                .unwrap_or(false),
            dots_on: std::env::var("LUSTY_SHOW_HIDDEN")
                .map(|v| v == "1")
                .unwrap_or(false),
            skipped_on: true,
            skip_spec,
            help_on: false,
            help_offset: 0,
            notice: None,
            hidden_shown: 0,
            hidden_count: None,
            icon_theme: Some(IconTheme::load()),
        }
    }

    /// Apply a `LUSTY_KEYS` / `--keys` override spec; warnings are returned so
    /// the caller can print them before the terminal goes raw (a typo costs one
    /// binding, never the picker).
    pub fn set_keys(&mut self, spec: &str) -> Vec<lusty_core::keys::SpecWarning> {
        self.keymap.apply(spec)
    }

    /// Start in locked mode: the launch directory stays the anchor and `exit`
    /// prints the `cd` target (CLI `--locked`, env `LUSTY_LOCK_CWD=1`).
    pub fn set_locked(&mut self, on: bool) {
        self.locked = on;
    }

    /// Start with dot entries listed (CLI `--show-hidden`, env
    /// `LUSTY_SHOW_HIDDEN=1`); `H` toggles it at runtime.
    pub fn set_hidden(&mut self, on: bool) {
        self.dots_on = on;
    }

    /// Apply eza-style order tweaks to in-memory listings.
    pub fn set_sort(&mut self, reverse: bool, dirs_first: bool) {
        self.reverse = reverse;
        self.dirs_first = dirs_first;
    }

    pub fn set_sort_mode(&mut self, mode: u8) {
        self.sort_mode = mode;
    }

    /// Set the long-view columns from a comma list (perm,user,size,time).
    pub fn set_columns(&mut self, spec: &str) {
        let mut mask = 0u8;
        for tok in spec.split(',').map(|t| t.trim()).filter(|t| !t.is_empty()) {
            match tok {
                "perm" => mask |= 1,
                "user" => mask |= 2,
                "size" => mask |= 4,
                "time" => mask |= 8,
                _ => {}
            }
        }
        if mask != 0 {
            self.cols_mask = mask;
        }
    }

    /// Set the entry layout (CLI `--view`/`--long`, `LUSTY_VIEW`).
    pub fn set_view(&mut self, view: ViewMode) {
        self.view = view;
    }

    /// Enable nerd-font icons (CLI flag; `LUSTY_ICONS=1` also enables them).
    pub fn set_icons(&mut self, on: bool) {
        self.icons = on;
    }

    /// Start with a query typed in the prompt (CLI `--query`).
    pub fn set_query(&mut self, query: &str) {
        self.query = query.to_string();
        self.needs_rank = true;
        self.selected = 0;
        self.offset = 0;
    }

    /// Override the panel size. CLI flags win over LUSTY_ROWS/LUSTY_WIDTH
    /// env vars; None keeps the default (16 rows like fzf `--height=16`, full
    /// terminal columns: the prompt, the info line, thirteen entry rows and
    /// the key hints).
    pub fn set_ui(&mut self, rows: Option<usize>, width: Option<usize>) {
        let env_usize = |name: &str| {
            std::env::var(name)
                .ok()
                .and_then(|v| v.trim().parse::<usize>().ok())
        };
        self.ui_rows = rows.or_else(|| env_usize("LUSTY_ROWS"));
        self.ui_width = width.or_else(|| env_usize("LUSTY_WIDTH"));
    }

    /// Dot entries are shown when the query starts with `.` (the original
    /// LustyExplorer rule) or when `H` turned them on for the whole session.
    fn show_dots(&self) -> bool {
        self.dots_on || self.query.starts_with('.')
    }

    /// The listing backing the current view (hidden or dot-shown), listed on
    /// demand and cached per root.
    fn listing(&mut self) -> &Vec<Entry> {
        let dots = self.show_dots();
        let is_empty = if dots {
            self.dots.is_none()
        } else {
            self.hidden.is_none()
        };
        if is_empty {
            let opts = Options {
                depth: self.opts.depth,
                skip_dirs: self.opts.skip_dirs.clone(),
                follow_mounts: self.opts.follow_mounts,
                show_dots: dots,
            };
            let mut listed = cache::cached_list(&self.root, &opts);
            match self.sort_mode {
                1 => lusty_core::listing::sort_by_ext(&mut listed),
                2 => lusty_core::listing::sort_by_meta(&self.root, &mut listed, false),
                3 => lusty_core::listing::sort_by_meta(&self.root, &mut listed, true),
                _ => lusty_core::listing::reorder(&mut listed, self.dirs_first, self.reverse),
            }
            // Cache the widest label once per listing: max_cols/col_width ask
            // for it on every redraw, and a full scan per keystroke on a
            // 150k-entry tree is pure waste.
            self.maxw = listed
                .iter()
                .map(|e| str_width(&e.label))
                .max()
                .unwrap_or(0);
            if dots {
                self.dots = Some(listed);
            } else {
                self.hidden = Some(listed);
            }
            self.needs_rank = true;
        }
        if dots {
            self.dots.as_ref().unwrap()
        } else {
            self.hidden.as_ref().unwrap()
        }
    }

    fn ranked_len(&mut self) -> usize {
        self.ensure_ranked();
        self.ranked.len()
    }

    fn ensure_ranked(&mut self) {
        if !self.needs_rank {
            return;
        }
        let query = self.query.clone();
        let entries = self.listing();
        let total = entries.len();
        self.ranked = rank::rank_indices(entries, &query);
        self.total = total;
        self.needs_rank = false;
        if self.selected >= self.ranked.len() && !self.ranked.is_empty() {
            self.selected = self.ranked.len() - 1;
        }
    }

    fn entry_at(&mut self, list_i: usize) -> Entry {
        self.ensure_ranked();
        let i = self.ranked[list_i];
        let entries = self.listing();
        entries[i].clone()
    }

    /// Show `dir` without touching the history (start-up, forward/back replay).
    fn re_root(&mut self, dir: PathBuf) {
        self.root = dir;
        self.hidden = None;
        self.dots = None;
        self.query.clear();
        self.ranked = Vec::new();
        self.needs_rank = true;
        self.selected = 0;
        self.offset = 0;
        self.hidden_count = None;
    }

    /// Show `dir` as a *new* stop: the history drops its forward tail and the
    /// prompt, the listing and the preview all start over (the ported
    /// `fzf-navigator` navigation, where every move rewrites the history tail).
    fn navigate(&mut self, dir: PathBuf) {
        self.history.visit(dir.clone());
        self.re_root(dir);
    }

    /// Drop the listing caches so the next draw re-walks the root: used by the
    /// toggles and by `reload`, which must not keep a stale listing.
    fn invalidate(&mut self) {
        self.hidden = None;
        self.dots = None;
        self.needs_rank = true;
        self.selected = 0;
        self.offset = 0;
        self.hidden_count = None;
    }

    /// How many entries the dot rule hides in the current directory: the `-N`
    /// flag of the status line, ported from the shell version's
    /// `ls -1A | wc -l` minus its listing count. One readdir, memoised per
    /// root, so a deep listing never pays for it.
    fn hidden_entries(&mut self) -> usize {
        if let Some(n) = self.hidden_count {
            return n;
        }
        let n = std::fs::read_dir(&self.root)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .filter(|e| e.file_name().to_string_lossy().starts_with('.'))
                    .count()
            })
            .unwrap_or(0);
        self.hidden_count = Some(n);
        n
    }

    /// Help overlay rows: the action registry first (so a rebound key is
    /// reflected immediately), then the fixed built-in keys.
    fn help_lines(&self) -> Vec<String> {
        let mut lines = self.keymap.help_rows();
        lines.push(String::new());
        for (keys, text) in BUILTIN_HELP {
            lines.push(format!("{keys:<18}{text}"));
        }
        lines
    }

    fn help_len(&self) -> usize {
        // help_rows() is rebuilt on demand; the length is stable per keymap.
        self.keymap.entries().len() + 1 + BUILTIN_HELP.len()
    }

    /// Keep the help overlay's first visible row inside the scrollable range.
    fn clamp_help(&mut self) {
        if !self.help_on {
            self.help_offset = 0;
            return;
        }
        let rows = self.list_rows().max(1);
        let max = self.help_len().saturating_sub(rows);
        self.help_offset = self.help_offset.min(max);
    }

    fn move_sel(&mut self, delta: isize) {
        let n = self.ranked_len();
        if n == 0 {
            self.selected = 0;
            return;
        }
        self.selected = ((self.selected as isize + delta).rem_euclid(n as isize)) as usize;
    }

    /// Mark or unmark the entry under the cursor (C-x). Marking steps to the
    /// next entry, so a run of files can be collected without extra keys;
    /// unmarking stays put so a mistake is one keystroke to undo.
    fn toggle_mark(&mut self) {
        if self.ranked.is_empty() {
            return;
        }
        let path = self.entry_at(self.selected).path(&self.root);
        match self.marked.iter().position(|p| *p == path) {
            Some(i) => {
                self.marked.remove(i);
            }
            None => {
                self.marked.push(path);
                self.move_sel(1);
            }
        }
    }

    fn is_marked(&self, path: &Path) -> bool {
        self.marked.iter().any(|p| p == path)
    }

    /// What Enter emits: every marked entry in mark order, or just the entry
    /// under the cursor when nothing is marked.
    fn selection_paths(&self, cursor: &Entry) -> Vec<PathBuf> {
        if self.marked.is_empty() {
            vec![cursor.path(&self.root)]
        } else {
            self.marked.clone()
        }
    }

    /// Move `delta` whole columns in the column-major grid (see `grid_index`):
    /// a column holds `row_count` entries, right wraps to the first column and
    /// left to the last one. A target column shorter than the current row (the
    /// listing does not fill the last column) clamps to the last entry.
    fn column_nav(&mut self, delta: isize, row_count: usize) {
        self.selected = column_target(self.selected, delta, self.ranked_len(), row_count);
    }

    /// '/' descends into a directory when the typed prefix uniquely names one
    /// (exact name or unique prefix among the immediate children), shell
    /// style; a lone '/' moves to the filesystem root, Lusty style. When the
    /// prefix is not unique, '/' is typed as an ordinary character.
    fn slash_enter(&mut self) {
        let q = self.query.clone();
        if q.is_empty() {
            let root = std::path::PathBuf::from("/");
            if self.root != root {
                self.navigate(root);
            }
            return;
        }
        let ql = q.to_lowercase();
        // Take a local copy of the root instead of cloning the whole listing:
        // on a 150k-entry tree that clone was a visible stall per '/', and the
        // path from `Entry::path` keeps non-UTF8 directory names intact.
        let root = self.root.clone();
        let mut cand: Option<PathBuf> = None;
        let mut dup = false;
        for e in self.listing().iter() {
            if e.kind != FileKind::Dir || e.depth != 1 {
                continue;
            }
            let nl = e.basename().to_lowercase();
            if nl == ql || nl.starts_with(&ql) {
                if cand.is_some() {
                    dup = true;
                } else {
                    cand = Some(e.path(&root));
                }
            }
        }
        if let (Some(path), false) = (cand, dup) {
            self.navigate(path);
            return;
        }
        // not a unique directory: let '/' be typed as an ordinary character
        self.query.push('/');
        self.needs_rank = true;
        self.selected = 0;
        self.offset = 0;
    }

    /// Open the entry under the cursor: directories navigate the picker, files
    /// end it. With marks present every marked path is emitted, in the order
    /// they were marked, one `ACTION<TAB>PATH` line each.
    fn open(&mut self, action: &str) -> io::Result<()> {
        if self.ranked.is_empty() {
            return Ok(());
        }
        let entry = self.entry_at(self.selected);
        if entry.kind == FileKind::Dir {
            self.navigate(entry.path(&self.root));
            return Ok(());
        }
        let paths = self.selection_paths(&entry);
        // No alternate screen here: the picker usually runs inside a nvim
        // terminal buffer (possibly itself inside a web xterm), whose
        // alt-screen emulation is unreliable. The shim deletes the buffer on
        // exit anyway, so clear the frame and print the selection.
        let mut so = self.leave()?;
        write_selection(&mut so, action, &paths)?;
        std::process::exit(0);
    }

    /// Print the selection the way `insert_selection` does in the shell
    /// version: relative to the directory the picker was launched from (not to
    /// the browsed one), with `./` in front of a bare executable name, so the
    /// line can be pasted after `cd <launch dir>` unchanged.
    fn emit_insert(&mut self) -> io::Result<()> {
        if self.ranked.is_empty() {
            return Ok(());
        }
        let entry = self.entry_at(self.selected);
        let paths = self.selection_paths(&entry);
        let items = paths::insert_paths(&paths, self.history.session_start());
        let mut so = self.leave()?;
        write_lines(&mut so, "insert", &items)?;
        std::process::exit(0);
    }

    /// Emit the locked-mode `cd` target: on `exit` with `L` on, the browsed
    /// directory is printed as `cd<TAB>PATH` so a wrapper can change the shell
    /// directory, which is what the shell version does on its `exit` action.
    /// Without `L` nothing is printed: the picker leaves the cwd alone.
    fn emit_cd(&mut self) -> io::Result<()> {
        if !self.locked || *self.history.session_start() == self.root {
            return Ok(());
        }
        let target = self.root.clone();
        let mut so = self.leave()?;
        write_selection(&mut so, "cd", &[target])?;
        Ok(())
    }

    /// Absolute paths of the selection, shell-quoted, space-joined and put on
    /// the clipboard through OSC 52 (works over ssh and inside a nvim terminal
    /// buffer, where `wl-copy` would have no display to talk to).
    fn copy_selection(&mut self) {
        if self.ranked.is_empty() {
            return;
        }
        let entry = self.entry_at(self.selected);
        let paths = self.selection_paths(&entry);
        let words: Vec<String> = paths
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        let text = paths::quote_all(&words);
        let mut out = io::stdout();
        let _ = out.write_all(osc52(&text).as_bytes());
        let _ = out.flush();
        self.notice = Some(format!("copied {} path(s)", words.len()));
    }

    /// Leave the alternate-free screen: erase the panel, park the cursor on the
    /// row under the command line, hand the terminal back and return a locked
    /// stdout for the selection lines.
    fn leave(&mut self) -> io::Result<io::Stdout> {
        self.clear_panel(&mut io::stdout())?;
        let esc = char::from_u32(0x1b).unwrap();
        write!(io::stdout(), "{esc}[{};1H", self.panel_top() + 1)?;
        terminal::disable_raw_mode()?;
        execute!(io::stdout(), cursor::Show)?;
        Ok(io::stdout())
    }

    /// Run one registry action. `Some(code)` ends the event loop with that exit
    /// code; `None` keeps the picker running (and redraws).
    fn on_action(&mut self, action: Action) -> io::Result<Option<i32>> {
        match action {
            Action::Open => self.open("edit")?,
            Action::OpenTab => self.open("tabedit")?,
            Action::OpenSplit => self.open("split")?,
            Action::OpenVSplit => self.open("vsplit")?,
            Action::InsertSelection => self.emit_insert()?,
            Action::CopySelection => self.copy_selection(),
            Action::Exit => {
                self.emit_cd()?;
                return Ok(Some(0));
            }
            Action::Cancel => {
                // Ported `cancel`: the first Esc walks back to the session
                // start, only an Esc taken there leaves the picker.
                if self.root == *self.history.session_start() {
                    return Ok(Some(1));
                }
                let start = self.history.session_start().to_path_buf();
                self.history.to_session_start();
                self.re_root(start);
            }
            Action::GoToParent => {
                if let Some(parent) = self.root.parent() {
                    if parent != self.root {
                        self.navigate(parent.to_path_buf());
                    }
                }
            }
            Action::GoBack => {
                if let Some(dir) = self.history.back().map(Path::to_path_buf) {
                    self.re_root(dir);
                }
            }
            Action::GoForward => {
                if let Some(dir) = self.history.forward().map(Path::to_path_buf) {
                    self.re_root(dir);
                }
            }
            Action::GoToSessionStart => {
                let start = self.history.session_start().to_path_buf();
                self.navigate(start);
            }
            Action::GoHome => {
                if let Some(home) = std::env::var_os("HOME") {
                    self.navigate(PathBuf::from(home));
                }
            }
            Action::Descend => self.slash_enter(),
            Action::ToggleHidden => {
                self.dots_on = !self.dots_on;
                // Both listings stay cached; only the index has to be rebuilt.
                self.needs_rank = true;
                self.selected = 0;
                self.offset = 0;
                self.hidden_count = None;
                self.notice = Some(if self.dots_on {
                    "hidden files: on".to_string()
                } else {
                    "hidden files: off".to_string()
                });
            }
            Action::ToggleSkipped => {
                self.skipped_on = !self.skipped_on;
                self.opts.skip_dirs = if self.skipped_on {
                    self.skip_spec.clone()
                } else {
                    Vec::new()
                };
                self.invalidate();
                self.notice = Some(if self.skipped_on {
                    "skip dirs: on".to_string()
                } else {
                    "skip dirs: off".to_string()
                });
            }
            Action::ToggleLocked => {
                self.locked = !self.locked;
                self.notice = Some(if self.locked {
                    "locked: paths anchored at the launch dir".to_string()
                } else {
                    "unlocked".to_string()
                });
            }
            Action::ToggleRecentFirst => {
                self.sort_mode = if self.sort_mode == 3 { 0 } else { 3 };
                self.invalidate();
            }
            Action::TogglePreview => {
                self.preview_on = !self.preview_on;
                self.clear_pane();
            }
            Action::CycleView => self.view = self.view.next(),
            Action::CycleSort => {
                self.sort_mode = (self.sort_mode + 1) % 4;
                self.invalidate();
            }
            Action::CycleDepth => {
                self.opts.depth = self.opts.depth % 6 + 1;
                self.invalidate();
            }
            Action::Mark => self.toggle_mark(),
            Action::Reload => {
                self.invalidate();
                self.notice = Some("reloaded".to_string());
            }
            Action::Redraw => {
                // `C-l` repaints, the terminal-canonical meaning. Erase the
                // panel (and any placed image) so the next `draw` writes the
                // frame onto a clean area: leftovers after a resize or a stray
                // print disappear, nothing else changes.
                let _ = self.clear_panel(&mut io::stdout());
                self.kitty_drawn = false;
                self.kitty_key = None;
                self.notice = Some("redrawn".to_string());
            }
            Action::ToggleHelp => {
                self.help_on = !self.help_on;
                self.help_offset = 0;
                // The overlay changes the panel height; the anchor decides
                // where it hangs once the box fits again.
                self.resize_to(self.size.0, self.size.1);
            }
        }
        Ok(None)
    }

    pub fn run(&mut self) -> io::Result<i32> {
        terminal::enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, cursor::Hide)?;
        // Ask for the prompt row and the real grid size in one DSR round trip:
        // the cursor sits on the empty line right below the command line the
        // picker was launched from, and the ioctl size can be stale when
        // running inside a nvim terminal buffer.
        let (cursor_row, probed) = probe_terminal();
        self.cursor_row = cursor_row;
        if let Some((cols, rows)) = probed {
            self.size = (cols, rows);
        } else {
            let (c, r) = terminal::size().unwrap_or((80, 24));
            self.size = ((c as usize).max(40), (r as usize).max(10));
        }
        let h = self.size.1;
        self.compute_box();
        // Place the box directly under the command line; when it would
        // run past the bottom of the screen, scroll the content up first
        // (fzf --height behaviour). probe_terminal parked the cursor on the
        // bottom row, so plain newlines scroll.
        let esc = char::from_u32(0x1b).unwrap();
        let r0 = self
            .cursor_row
            .map(|r| r.min(h.saturating_sub(1)))
            .unwrap_or(h.saturating_sub(self.box_h));
        let scroll_by = (r0 + self.box_h).saturating_sub(h);
        if scroll_by > 0 && probed.is_some() {
            let mut s = String::with_capacity(scroll_by + 1);
            for _ in 0..scroll_by {
                s.push('\n');
            }
            write!(stdout, "{s}")?;
            stdout.flush()?;
            self.pop_top = r0 - scroll_by;
        } else if scroll_by > 0 {
            self.pop_top = h.saturating_sub(self.box_h);
        } else {
            self.pop_top = r0;
        }
        // The anchor is the row the panel hangs from; a resize keeps it there
        // and only pulls the panel up when it stops fitting below.
        self.anchor = self.pop_top;
        let result = self.loop_events(&mut stdout);
        // Clear first, then park the cursor at the top of the panel area
        // so the shell continues directly under the command line.
        self.clear_panel(&mut stdout)?;
        write!(stdout, "{esc}[{};1H", self.panel_top() + 1)?;
        terminal::disable_raw_mode()?;
        execute!(stdout, cursor::Show)?;
        result
    }
}

/// Ask the terminal where the cursor is and how big the grid is. Both DSR
/// queries are written up front and their replies read in one pass, so a
/// terminal that does not answer costs a single timeout instead of two.
/// Returns (0-based cursor row, (cols, rows)).
fn probe_terminal() -> (Option<usize>, Option<(usize, usize)>) {
    use std::time::{Duration, Instant};

    let esc = char::from_u32(0x1b).unwrap();
    let mut out = io::stdout();
    // First reply: the real cursor position (the panel anchor). Moving to
    // 9999;9999 clamps the second reply to the bottom-right corner = size.
    if write!(out, "{esc}[6n{esc}[9999;9999H{esc}[6n").is_err() || out.flush().is_err() {
        return (None, None);
    }

    let deadline = Instant::now() + Duration::from_millis(250);
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while buf.len() < 48 && Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let ms = remaining.as_millis().min(60) as i32;
        let mut fds = [libc::pollfd {
            fd: 0,
            events: libc::POLLIN,
            revents: 0,
        }];
        // SAFETY: fds is a valid array of pollfds for the stdin fd.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 1, ms) };
        if rc <= 0 {
            continue; // timeout or poll error
        }
        // Read raw from fd 0 (not io::stdin, whose BufReader would swallow the
        // rest of a reply and strand it outside the kernel queue).
        // SAFETY: byte is a valid 1-byte buffer for the stdin fd.
        let n = unsafe { libc::read(0, byte.as_mut_ptr().cast(), 1) };
        if n <= 0 {
            break;
        }
        buf.push(byte[0]);
        if String::from_utf8_lossy(&buf).matches('R').count() >= 2 {
            break;
        }
    }

    let s = String::from_utf8_lossy(&buf);
    let replies: Vec<(usize, usize)> = s.split('R').filter_map(parse_dsr).collect();
    let cursor_row = replies.first().map(|(row, _)| row.saturating_sub(1));
    let size = replies.get(1).map(|(row, col)| (*col, *row));
    (cursor_row, size)
}

/// Parse the `<row>;<col>` tail of an `ESC[<row>;<col>R` reply.
fn parse_dsr(part: &str) -> Option<(usize, usize)> {
    let inner = part.rsplit('[').next()?;
    let mut parts = inner.split(';');
    let row: usize = parts.next()?.trim().parse().ok()?;
    let col: usize = parts.next()?.trim().parse().ok()?;
    Some((row, col))
}

/// Column-major grid cell order shared by `draw`, `column_nav` and
/// `clamp_offset`: the grid is `rows` entries tall, entries fill a column
/// top-to-bottom and continue in the next column to the right; `offset` is the
/// index of the cell at the top-left corner.
fn grid_index(offset: usize, rows: usize, r: usize, c: usize) -> usize {
    offset + c * rows + r
}

/// Target index for a left/right move of `delta` whole columns in the grid;
/// wraps around the total column count and clamps when the target column is
/// shorter than the current row (the listing does not fill the last column).
fn column_target(selected: usize, delta: isize, n: usize, rows: usize) -> usize {
    if n == 0 || rows == 0 {
        return 0;
    }
    let total_cols = n.div_ceil(rows);
    let cur_col = selected / rows;
    let cur_row = selected % rows;
    let new_col = (cur_col as isize + delta).rem_euclid(total_cols as isize) as usize;
    (new_col * rows + cur_row).min(n - 1)
}

/// First index of the grid window that keeps `selected` visible. The window
/// shows `cols` whole columns of `rows` entries and starts on a column
/// boundary, so navigating never shifts cells by a single entry; it follows the
/// selection only once the latter leaves the window.
fn grid_offset(selected: usize, offset: usize, n: usize, rows: usize, cols: usize) -> usize {
    if n == 0 || rows == 0 || cols == 0 {
        return 0;
    }
    let total_cols = n.div_ceil(rows);
    let max_offset = total_cols.saturating_sub(cols) * rows;
    let mut off = (offset / rows) * rows;
    if selected < off {
        off = (selected / rows) * rows;
    } else if selected >= off + rows * cols {
        off = (selected / rows + 1 - cols) * rows;
    }
    off.min(max_offset)
}

impl App {
    /// Recompute the panel size from the current screen size and the user
    /// overrides (--rows/--width or LUSTY_ROWS/LUSTY_WIDTH). Both dimensions
    /// are clamped so the panel never exceeds the terminal; defaults are
    /// OUTER_ROWS rows and the full terminal width.
    fn compute_box(&mut self) {
        let (w, h) = self.size;
        let outer_h = match self.ui_rows {
            Some(r) => r.clamp(2, 200).min(h),
            None => OUTER_ROWS.min(h),
        };
        // The help overlay needs one row per action plus the built-in block:
        // grow the box for it (never past the terminal), and shrink back when
        // the overlay closes, so `?` is a real help screen and not a teaser
        // clipped to five rows.
        let outer_h = if self.help_on {
            // Prompt, info line and the footer row also fit.
            outer_h.max((self.help_len() + 3).min(h))
        } else {
            outer_h
        };
        self.box_h = outer_h.max(1);
        let outer_w = match self.ui_width {
            Some(uw) => uw.clamp(10, 400).min(w),
            None => w, // default: span the whole terminal width
        };
        self.box_w = outer_w;
        let envw = std::env::var("LUSTY_PREVIEW_WIDTH")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok());
        let pw = envw.unwrap_or((self.box_w / 3).clamp(24, 80));
        self.preview_w = pw.clamp(20, self.box_w.saturating_sub(21).max(20));
    }

    /// Apply a terminal resize. The panel keeps hanging from its anchor row
    /// (the row under the launch command line) and only moves up when it no
    /// longer fits; everything else is a recompute of the box.
    fn resize_to(&mut self, cols: usize, rows: usize) {
        self.size = (cols, rows);
        self.compute_box();
        self.pop_top = self.anchor.min(rows.saturating_sub(self.box_h));
    }

    /// Rows of the entry area: the prompt, the info line and the footer row
    /// excluded. The panel is frameless, so every row is content.
    ///
    /// The layout follows fzf (`--layout=reverse`, `--info=default`): the
    /// prompt sits on the first row, the info line right under it, the
    /// entries follow and the key hints close the panel. Tight windows drop
    /// the info line first and then the hints, so a `--rows 3` strip still
    /// shows two entries.
    fn content_rows(&self) -> usize {
        self.box_h
            .saturating_sub(1) // prompt
            .saturating_sub(self.info_row())
            .saturating_sub(self.footer_rows())
            .max(1)
    }

    /// One row for the `matched/total` line under the prompt; dropped when
    /// prompt + info + one entry no longer fit.
    fn info_row(&self) -> usize {
        usize::from(self.box_h >= 4)
    }

    /// One row for the key hints at the bottom of the panel. Dropped when it
    /// would leave no entry row at all.
    fn footer_rows(&self) -> usize {
        usize::from(self.box_h >= 5)
    }

    /// The long view only earns its meta columns when at least two entry rows
    /// stay visible; a one-row window is a strip instead (see `view_cols`).
    fn long_meta(&self) -> bool {
        self.view == ViewMode::Long && self.cols_mask != 0
    }

    /// The header costs a row, so it only appears when two rows stay for the
    /// entries themselves — otherwise a one-row window would show the header
    /// and no results at all.
    fn shows_long_header(&self) -> bool {
        self.long_meta() && self.content_rows() >= 3
    }

    /// Meta fields are printed per entry while at least two rows fit; the
    /// single-row strip shows names only, or a `meta_line` would eat the cell.
    fn shows_meta(&self) -> bool {
        self.long_meta() && self.list_rows() >= 2
    }

    fn list_rows(&self) -> usize {
        let content = self.content_rows();
        if self.shows_long_header() {
            content - 1
        } else {
            content
        }
    }

    /// Width of the entry-grid area: the whole box, or the left part when
    /// the right preview pane is shown (list + divider + pane = box_w).
    fn content_w(&self) -> usize {
        if self.preview_on {
            self.box_w.saturating_sub(self.preview_w + 1)
        } else {
            self.box_w
        }
    }

    /// 0-based screen row of the panel's first row, fixed at startup to sit
    /// directly under the command line the picker was launched from.
    fn panel_top(&self) -> usize {
        self.pop_top
    }

    /// Adaptive columns: as many as the content needs (ceil(total/rows)),
    /// no more than fit the panel width given the widest name (capped at 20).
    fn max_cols(&mut self) -> usize {
        let w = self.content_w();
        let rows = self.list_rows();
        let total = self.ranked.len().max(1);
        let needed = total.div_ceil(rows).max(1);
        let name_w = self.max_name_w().clamp(1, 20);
        let byw = ((w + 2) / (name_w + 4)).max(1);
        needed.min(byw).clamp(1, 8)
    }

    /// Entry columns for the current view: the grid adapts to the panel, the
    /// list and long views are a single column.
    fn view_cols(&mut self) -> usize {
        match self.view {
            ViewMode::Grid => self.max_cols(),
            // A single entry row cannot stack anything: pack a horizontal
            // strip, otherwise the window shows the cursor entry and hides
            // every other result behind it.
            _ if self.list_rows() == 1 => self.max_cols(),
            ViewMode::List | ViewMode::Long => 1,
        }
    }

    fn col_width(&mut self) -> usize {
        let cols = self.max_cols();
        let w = self.content_w();
        // pitch = col_w + 2 separator; ensure cols*col_w + 2*(cols-1) <= w
        let text_w = w.saturating_sub(2 * (cols - 1));
        (text_w / cols).max(6)
    }

    /// Start a preview render for the current selection when the key (path,
    /// size, geometry) changed. `preview::render` may spawn chafa/git/man, so
    /// it runs on a worker thread; `poll_pane` picks the result up from the
    /// event loop, which keeps the UI responsive while a big image or repo
    /// diff is being rendered.
    fn refresh_pane(&mut self) {
        if !self.preview_on || self.ranked.is_empty() || self.selected >= self.ranked.len() {
            self.clear_pane();
            return;
        }
        let i = self.ranked[self.selected];
        let e = self.listing()[i].clone();
        let path = e.path(&self.root);
        // Size plus mtime: an edit that keeps the size (and even a same-second
        // save) must invalidate the cached pane.
        let stamp = std::fs::metadata(&path)
            .map(|m| {
                use std::os::unix::fs::MetadataExt;
                format!("{}.{}.{}", m.size(), m.mtime(), m.mtime_nsec())
            })
            .unwrap_or_else(|_| "?".to_string());
        let rows = self.list_rows();
        let pw = self.preview_w;
        let key = format!(
            "{}|{}|{}|{}|{}",
            path.display(),
            pw,
            rows,
            e.kind == FileKind::Dir,
            stamp
        );
        if self.pane_key.as_deref() == Some(key.as_str()) {
            return; // already rendered, or the same render is in flight
        }
        let is_dir = e.kind == FileKind::Dir;
        let use_kitty = self.kitty;
        let (tx, rx) = std::sync::mpsc::channel();
        let worker_key = key.clone();
        std::thread::spawn(move || {
            let pane = lusty_core::preview::render(&path, is_dir, pw, rows);
            let kitty = if use_kitty && lusty_core::preview::is_image(&path) {
                lusty_core::preview::kitty_image(&path, pw, rows)
            } else {
                None
            };
            let _ = tx.send((worker_key, pane, kitty));
        });
        self.pane_rx = Some(rx);
        self.pane_key = Some(key);
    }

    fn clear_pane(&mut self) {
        self.pane.clear();
        self.pane_kind = 0;
        self.pane_key = None;
        self.pane_rx = None;
        self.pane_kitty = None;
    }

    /// Install a finished preview when it still matches the current key;
    /// returns true when the pane changed and the caller should redraw.
    fn poll_pane(&mut self) -> bool {
        let Some(rx) = self.pane_rx.take() else {
            return false;
        };
        match rx.try_recv() {
            Ok((key, pane, kitty)) => {
                if !self.preview_on || self.pane_key.as_deref() != Some(key.as_str()) {
                    return false; // stale: the selection moved on or preview closed
                }
                self.install_pane(&pane, kitty);
                true
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                self.pane_rx = Some(rx); // still rendering
                false
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => false,
        }
    }

    /// Format and clip a rendered pane into the row buffer. With a kitty
    /// graphics sequence the pane is blanked instead: the image (drawn above
    /// the cell background, below text) shows through.
    fn install_pane(&mut self, pane: &lusty_core::preview::Pane, kitty: Option<String>) {
        let rows = self.list_rows();
        let pw = self.preview_w;
        self.pane_kitty = kitty;
        if self.pane_kitty.is_some() {
            // Force a (re)placement: the key may already equal pane_key from a
            // request that was in flight while the old image was still drawn.
            self.kitty_key = None;
            self.pane = vec![" ".repeat(pw); rows];
            self.pane_kind = 2;
            return;
        }
        let dim_code = format!("{}[38;2;140;150;165m", char::from_u32(0x1b).unwrap());
        let mut out: Vec<String> = Vec::with_capacity(rows);
        for src in pane.lines.iter().take(rows) {
            let mut s = String::new();
            if pane.dim {
                s.push_str(&dim_code);
            }
            s.push_str(src);
            ansi_pad(&mut s, pw);
            out.push(s);
        }
        while out.len() < rows {
            out.push(" ".repeat(pw));
        }
        self.pane = out;
        self.pane_kind = if pane.dim { 1 } else { 2 };
    }

    /// Widest label (in chars) over the full listing of the current root,
    /// cached when the listing is built (see `listing`).
    fn max_name_w(&self) -> usize {
        self.maxw
    }

    /// Keep the selected entry inside the visible column-major window (see
    /// `grid_offset`); the window start stays on a column boundary. The list
    /// and long views render a single column, so their window is `rows` wide.
    fn clamp_offset(&mut self, rows: usize) {
        let cols = self.view_cols();
        self.offset = grid_offset(self.selected, self.offset, self.ranked.len(), rows, cols);
    }

    fn loop_events(&mut self, out: &mut io::Stdout) -> io::Result<i32> {
        loop {
            self.draw(out)?;
            // Wait for a key or a finished preview render; the short poll lets
            // an async pane result land without a keypress.
            loop {
                if self.poll_pane() {
                    break;
                }
                if !event::poll(std::time::Duration::from_millis(50))? {
                    continue;
                }
                let ev = event::read()?;
                match ev {
                    Event::Key(KeyEvent {
                        code, modifiers, ..
                    }) => {
                        let ctrl = modifiers.contains(KeyModifiers::CONTROL);
                        let Some(key) = key_from_event(code, modifiers) else {
                            self.clamp_offset(self.list_rows());
                            break;
                        };
                        // The help overlay is modal for movement only: it
                        // scrolls with the navigation keys and any other press
                        // closes it first (Esc and `?` only close it).
                        if self.help_on {
                            let page = self.list_rows().max(1) as isize;
                            let scroll = match key {
                                k if k == Key::named(NamedKey::Down)
                                    || k == Key::ch('n').with_ctrl(true) =>
                                {
                                    Some(1isize)
                                }
                                k if k == Key::named(NamedKey::Up)
                                    || k == Key::ch('p').with_ctrl(true) =>
                                {
                                    Some(-1isize)
                                }
                                k if k == Key::named(NamedKey::PageDown) => Some(page),
                                k if k == Key::named(NamedKey::PageUp) => Some(-page),
                                k if k == Key::named(NamedKey::Home) => Some(isize::MIN / 2),
                                k if k == Key::named(NamedKey::End) => Some(isize::MAX / 2),
                                _ => None,
                            };
                            if let Some(delta) = scroll {
                                let last = self.help_len().saturating_sub(1) as isize;
                                self.help_offset =
                                    (self.help_offset as isize + delta).clamp(0, last) as usize;
                                self.clamp_help();
                                self.clamp_offset(self.list_rows());
                                break;
                            }
                            let closes_only = matches!(
                                self.keymap.action_of(key),
                                Some(Action::Cancel) | Some(Action::ToggleHelp)
                            );
                            self.help_on = false;
                            self.help_offset = 0;
                            self.compute_box();
                            let h = self.size.1;
                            if self.pop_top + self.box_h > h {
                                self.pop_top = h.saturating_sub(self.box_h);
                            }
                            if closes_only {
                                self.clamp_offset(self.list_rows());
                                break;
                            }
                        }
                        // Registry first: a bound key owns its press. Printable
                        // browse-mode keys (`/`, `[`, `\`, `?`) hand it back to
                        // the prompt once it has text — see `route_key`.
                        let action = route_key(&self.keymap, key, &self.query);
                        if let Some(action) = action {
                            if let Some(code) = self.on_action(action)? {
                                return Ok(code);
                            }
                            self.clamp_offset(self.list_rows());
                            self.clamp_help();
                            break;
                        }
                        match (code, ctrl) {
                            (KeyCode::Char('n'), true)
                            | (KeyCode::Char('j'), true)
                            | (KeyCode::Down, _) => {
                                self.move_sel(1);
                            }
                            (KeyCode::Char('p'), true)
                            | (KeyCode::Char('k'), true)
                            | (KeyCode::Up, _) => {
                                self.move_sel(-1);
                            }
                            (KeyCode::Char('f'), true) | (KeyCode::Right, _) => {
                                let rows = self.list_rows();
                                self.column_nav(1, rows);
                            }
                            (KeyCode::Char('b'), true) | (KeyCode::Left, _) => {
                                let rows = self.list_rows();
                                self.column_nav(-1, rows);
                            }
                            (KeyCode::Char('w'), true) => {
                                // First C-w clears the typed query (shell/vim
                                // word-delete feel); only a second C-w with an
                                // empty query moves up a directory.
                                if !self.query.is_empty() {
                                    self.query.clear();
                                    self.needs_rank = true;
                                    self.selected = 0;
                                    self.offset = 0;
                                } else if let Some(parent) = self.root.parent() {
                                    if parent != self.root {
                                        self.navigate(parent.to_path_buf());
                                    }
                                }
                            }
                            (KeyCode::Char('u'), true) => {
                                if !self.query.is_empty() {
                                    self.query.clear();
                                    self.needs_rank = true;
                                    self.selected = 0;
                                }
                            }
                            // readline-ish: C-h = backspace, Home/End = first/last,
                            // PgUp/PgDn = one page of the grid
                            (KeyCode::Char('h'), true) => {
                                if self.query.pop().is_some() {
                                    self.needs_rank = true;
                                    self.selected = 0;
                                }
                            }
                            (KeyCode::Home, _) | (KeyCode::Char('a'), true) => {
                                if self.ranked_len() > 0 {
                                    self.selected = 0;
                                }
                            }
                            (KeyCode::End, _) | (KeyCode::Char('e'), true) => {
                                let n = self.ranked_len();
                                if n > 0 {
                                    self.selected = n - 1;
                                }
                            }
                            (KeyCode::PageUp, _) => {
                                let n = self.ranked_len();
                                let page = self.list_rows();
                                if n > 0 {
                                    self.selected = self.selected.saturating_sub(page);
                                }
                            }
                            (KeyCode::PageDown, _) => {
                                let n = self.ranked_len();
                                let page = self.list_rows();
                                if n > 0 {
                                    self.selected = (self.selected + page).min(n - 1);
                                }
                            }
                            (KeyCode::Backspace, _) => {
                                if self.query.pop().is_some() {
                                    self.needs_rank = true;
                                    self.selected = 0;
                                }
                            }
                            (KeyCode::Char(c), false) => {
                                let changed = type_into(&mut self.query, c);
                                if changed {
                                    self.needs_rank = true;
                                    self.selected = 0;
                                }
                            }
                            _ => {}
                        }
                    }
                    Event::Resize(c, r) => {
                        // Recompute the box from the fresh size; the panel
                        // keeps its anchor row unless it stops fitting.
                        self.resize_to(c as usize, r as usize);
                    }

                    _ => {}
                }
                self.clamp_offset(self.list_rows());
                break;
            }
        }
    }

    /// Close one content row: pad the list part to the list width and, with
    /// the preview pane open, append the divider plus that row's pane cell.
    fn close_row(&mut self, line: &mut String, r: usize, esc: char, lw: usize, w: usize) {
        if self.preview_on {
            // Left: the entry grid clipped to the list area.
            ansi_pad(line, lw);
            // Divider between list and preview pane: the dim separator tone,
            // so the pane reads as a second column rather than a frame.
            let th = theme();
            line.push_str(&format!("{esc}[{}m", th.fg_sgr(th.separator)));
            line.push('\u{2502}'); // \u2502
            line.push_str(&format!("{esc}[{}m", th.bg_sgr(th.bg)));
            // Right: one pre-rendered pane row.
            if let Some(prow) = self.pane.get(r) {
                line.push_str(prow);
            }
        }
        ansi_pad(line, w);
    }

    /// Render one frame. Generic over the writer so tests can render into a
    /// buffer and assert the layout without a terminal.
    fn draw<W: Write>(&mut self, out: &mut W) -> io::Result<()> {
        self.ensure_ranked();
        if self.preview_on {
            self.refresh_pane();
        }
        // `-N`: one readdir per root, memoised, so the flag costs nothing on a
        // deep tree (the counting listing itself would cost a full walk).
        self.hidden_shown = if self.show_dots() {
            0
        } else {
            self.hidden_entries()
        };
        // The overlay replaces the entries, so it also replaces the long-view
        // header that belongs to them.
        let help: Option<Vec<String>> = if self.help_on {
            Some(self.help_lines())
        } else {
            None
        };
        let root_path = self.root.clone();
        let esc = char::from_u32(0x1b).unwrap();
        let w = self.box_w;
        let lw = self.content_w();
        let top = self.pop_top;
        let bh = self.box_h;
        let rows = self.list_rows();
        // The grid adapts to the panel; the list and long views use one
        // full-width column.
        let cols = self.view_cols();
        // Multi-column layouts size every column; a single column spans the
        // whole list area.
        let col_w = if cols > 1 { self.col_width() } else { lw };
        let th = theme();
        let bg = th.bg_sgr(th.bg);
        let revert = format!("{esc}[22;23;24;39;{bg}m"); // default fg on panel bg
        let mut frame = String::with_capacity((w + 64) * (bh + 2));
        frame.push_str(&format!("{esc}[?25l"));
        // The panel is frameless: nothing hides a stale row, so erase the band
        // the previous frame occupied first. A resize, the taller help overlay
        // or a moved anchor then leaves no half-drawn rows behind.
        let (old_top, old_h) = self.drawn.unwrap_or((top, bh));
        for r in old_top.min(top)..(old_top + old_h).max(top + bh) {
            if r < self.size.1 {
                frame.push_str(&format!("{esc}[{};1H{esc}[K", r + 1));
            }
        }
        // Frameless layout: the prompt is the first row, the info line sits
        // right under it, the entries follow and the key hints close the
        // panel. The browsed directory rides at the tail of the info line,
        // where fzf keeps the context that does not belong in the query. The
        // long view spends the first entry row on a column header, so its
        // entries start one row lower.
        let info_rows = self.info_row();
        let footer_rows = self.footer_rows();
        let entries_top = 1 + info_rows;
        let entries_area = self.content_rows();
        let footer_start = entries_top + entries_area;
        let long_header = if self.shows_long_header() && help.is_none() {
            lusty_core::listing::meta_header(self.cols_mask)
        } else {
            None
        };
        for r in 0..bh {
            frame.push_str(&format!("{esc}[{};1H", top + 1 + r));
            frame.push_str(&format!("{esc}[{bg}m"));
            let mut line = String::new();
            if r == 0 {
                // Prompt row: the `❯  ` glyph and the query; the terminal
                // cursor is parked at the end of the query after the frame.
                line = self.prompt_line();
            } else if info_rows == 1 && r == 1 {
                line = self.info_line(w);
            } else if r >= entries_top && r < footer_start {
                let er = r - entries_top;
                // Entry index inside the list (the long-view header is not
                // an entry), None on the header row itself.
                let entry_row = match long_header {
                    Some(_) => er.checked_sub(1),
                    None => Some(er),
                };
                if let Some(help_rows) = &help {
                    // One help line per screen row, scrolled by `help_offset`.
                    if let Some(text) = help_rows.get(self.help_offset + er) {
                        line.push_str(&format!("{esc}[{}m", th.fg_sgr(th.info)));
                        line.push_str(&sanitize_display(text));
                        line.push_str(&revert);
                    }
                    self.close_row(&mut line, er, esc, lw, w);
                } else if long_header.is_some() && er == 0 {
                    let h = long_header.as_deref().unwrap_or_default();
                    // Two cells for the pointer/marker columns, so NAME lines
                    // up with the names below.
                    line.push_str(&format!("{esc}[{}m  {h} NAME", th.fg_sgr(th.info)));
                    line.push_str(&revert);
                    self.close_row(&mut line, er, esc, lw, w);
                } else if let Some(er) = entry_row {
                    for c in 0..cols {
                        // Column-major, the same mapping `grid_index` and the
                        // column navigation use: the grid is `rows` cells tall
                        // and grows to the right.
                        let pos = grid_index(self.offset, rows, er, c);
                        let mut cell = String::new();
                        if pos < self.ranked.len() {
                            let i = self.ranked[pos];
                            let e = self.listing()[i].clone();
                            let marked = self.is_marked(&e.path(&root_path));
                            let selected = pos == self.selected;
                            // fzf line prefix: the pointer `▶` on the current
                            // row and a blank cell on every other one, then the
                            // marker column with `✓` on marked rows. No
                            // background tint: the current line is only fg+.
                            if selected {
                                cell.push_str(&format!(
                                    "{esc}[{}m{}",
                                    th.fg_sgr(th.pointer_fg),
                                    th.pointer
                                ));
                            } else {
                                cell.push(' ');
                            }
                            if marked {
                                cell.push_str(&format!(
                                    "{esc}[{}m{}",
                                    th.fg_sgr(th.marker_fg),
                                    th.marker
                                ));
                            } else {
                                cell.push(' ');
                            }
                            // Name colour: fzf `fg+` on the current row, the
                            // LS_COLORS / list foreground elsewhere.
                            let name_sgr = if selected {
                                th.fg_sgr(th.fg_current)
                            } else {
                                self.palette
                                    .code_for(e.basename(), e.kind, is_exec(&e.path(&root_path)))
                                    .map(str::to_string)
                                    .unwrap_or_else(|| th.fg_sgr(th.fg))
                            };
                            if self.shows_meta() {
                                if let Some(m) = lusty_core::listing::meta_line(
                                    &e.path(&root_path),
                                    self.cols_mask,
                                ) {
                                    cell.push_str(&format!("{esc}[{}m{m} ", th.fg_sgr(th.info)));
                                }
                            }
                            cell.push_str(&format!("{esc}[{name_sgr}m"));
                            if self.icons {
                                // Truecolor icon: the glyph takes the colour of
                                // its extension from theme.yml. On the cursor
                                // row it keeps the row foreground, like the
                                // rest of the line.
                                let tint = if selected {
                                    None
                                } else {
                                    self.icon_rgb(e.basename(), e.kind)
                                };
                                if let Some([r, g, b]) = tint {
                                    cell.push_str(&format!("{esc}[38;2;{r};{g};{b}m"));
                                }
                                cell.push_str(icon_for(&e));
                                if tint.is_some() {
                                    cell.push_str(&format!("{esc}[{name_sgr}m"));
                                }
                                cell.push(' ');
                            }
                            // Terminal-safe display copy: a crafted file name
                            // with ESC must not inject control sequences into
                            // the frame.
                            let label = sanitize_display(&e.label);
                            if let Some((ms, me)) = query_match(&label, &self.query) {
                                let hl = if selected { th.hl_current } else { th.hl };
                                cell.push_str(&label[..ms]);
                                cell.push_str(&format!("{esc}[{}m", th.fg_sgr(hl)));
                                cell.push_str(&label[ms..me]);
                                cell.push_str(&format!("{esc}[{name_sgr}m"));
                                cell.push_str(&label[me..]);
                            } else {
                                cell.push_str(&label);
                            }
                            if e.kind == FileKind::Dir && !self.icons {
                                cell.push('/');
                            }
                        }
                        // Pad first and reset after: a cell keeps the row
                        // background across its whole column.
                        ansi_pad(&mut cell, col_w);
                        cell.push_str(&revert);
                        line.push_str(&cell);
                        if c + 1 < cols {
                            line.push_str("  ");
                        }
                    }
                    self.close_row(&mut line, er, esc, lw, w);
                } else {
                    ansi_pad(&mut line, lw);
                    self.close_row(&mut line, er, esc, lw, w);
                }
            } else if footer_rows == 1 && r == footer_start {
                line = self.footer_line(w);
            }
            ansi_pad(&mut line, w);
            frame.push_str(&line);
            frame.push_str(&format!("{esc}[0m{esc}[K"));
        }
        // Kitty image placement: emitted once per image (the escape sequence is
        // large, so redraws must not resend it). A stale image is deleted when
        // the selection moves to a non-image or the preview closes.
        let emit =
            self.pane_kitty.is_some() && self.kitty_key.as_deref() != self.pane_key.as_deref();
        if emit {
            if self.kitty_drawn {
                frame.push_str("\x1b_Ga=d\x1b\\");
            }
            frame.push_str(&format!("{esc}[{};{}H", top + 1, lw + 2));
            if let Some(seq) = &self.pane_kitty {
                frame.push_str(seq);
            }
            self.kitty_key = self.pane_key.clone();
            self.kitty_drawn = true;
        } else if self.pane_kitty.is_none() && self.kitty_drawn {
            frame.push_str("\x1b_Ga=d\x1b\\");
            self.kitty_drawn = false;
            self.kitty_key = None;
        }
        // Park the terminal cursor at the end of the query, the way fzf shows
        // a real block cursor in its input line.
        let cursor_row = top + 1; // 1-based row of the prompt line
        let cursor_col = 1 + str_width(&th.prompt) + str_width(&self.query);
        frame.push_str(&format!("{esc}[{cursor_row};{cursor_col}H{esc}[?25h"));
        write!(out, "{frame}")?;
        out.flush()?;
        self.drawn = Some((top, bh));
        Ok(())
    }

    /// Erase the band the last frame occupied (used when the picker exits and
    /// by `C-l`). Falls back to the current box when nothing was drawn yet, and
    /// forgets the band so the next `draw` starts from a clean screen.
    fn clear_panel(&mut self, out: &mut io::Stdout) -> io::Result<()> {
        let (top, bh) = self.drawn.unwrap_or((self.pop_top, self.box_h));
        let esc = char::from_u32(0x1b).unwrap();
        let mut s = String::new();
        for r in 0..bh {
            s.push(esc);
            s.push_str(&format!("[{};1H", top + r + 1));
            s.push(esc);
            s.push_str("[K");
        }
        if self.kitty_drawn {
            // Do not leave a placed image behind after the picker exits.
            s.push_str("\x1b_Ga=d\x1b\\");
        }
        write!(out, "{s}")?;
        out.flush()?;
        self.drawn = None;
        Ok(())
    }

    /// Icon colour of a visible row. Directories and links keep the colour the
    /// LS_COLORS palette already gave their name; files take the per-extension
    /// foreground from `theme.yml` (see [`lusty_core::icon_theme`]).
    fn icon_rgb(&self, name: &str, kind: FileKind) -> Option<[u8; 3]> {
        if kind != FileKind::File {
            return None;
        }
        self.icon_theme.as_ref().and_then(|t| t.color_for(name))
    }

    /// fzf prompt row: the `❯  ` glyph and the query. Everything fzf keeps out
    /// of the input (counter, depth, flags) moved to [`Self::info_line`], and
    /// so did the browsed directory.
    fn prompt_line(&self) -> String {
        let esc = char::from_u32(0x1b).unwrap();
        let th = theme();
        let mut out = String::new();
        out.push_str(&format!("{esc}[{}m{}", th.fg_sgr(th.prompt_fg), th.prompt));
        out.push_str(&format!("{esc}[{}m", th.fg_sgr(th.input)));
        out.push_str(&sanitize_display(&self.query));
        out
    }

    /// Status flags, ported from the shell version's info line: H hidden
    /// files, I skipped dirs are being walked, L locked, R newest-first, and
    /// `-N` for the entries the dot rule hides in this directory. Each flag is
    /// a letter, not a colour, so the state survives a monochrome terminal.
    fn status_flags(&self) -> String {
        let mut flags = String::new();
        if self.dots_on {
            flags.push('H');
        }
        if !self.skipped_on {
            flags.push('I');
        }
        if self.locked {
            flags.push('L');
        }
        if self.sort_mode == 3 {
            flags.push('R');
        }
        if !self.show_dots() && self.hidden_shown > 0 {
            if !flags.is_empty() {
                flags.push(' ');
            }
            flags.push_str(&format!("-{}", self.hidden_shown));
        }
        flags
    }

    /// fzf info line under the prompt: the `matched/total` counter with the
    /// mark count fzf appends for `--multi`, the search depth, the status
    /// flags and the one-shot notice on the left, the browsed directory at the
    /// right edge. No rule between them: the panel is frameless, and the gap
    /// itself separates the two blocks.
    fn info_line(&self, w: usize) -> String {
        let esc = char::from_u32(0x1b).unwrap();
        let th = theme();
        let mut text = format!("  {}/{}", self.ranked.len(), self.total);
        if !self.marked.is_empty() {
            text.push_str(&format!(" ({})", self.marked.len()));
        }
        text.push_str(&format!("  d{}", self.opts.depth));
        let flags = self.status_flags();
        if !flags.is_empty() {
            text.push(' ');
            text.push_str(&flags);
        }
        if let Some(notice) = &self.notice {
            text.push_str(&format!("  {notice}"));
        }
        let mut out = format!("{esc}[{}m{text}", th.fg_sgr(th.info));
        let path = self.info_path();
        let room = w.saturating_sub(str_width(&text) + 2);
        if !path.is_empty() && room >= 8 {
            // Two cells of air on both sides of the path, so it reads as the
            // right-hand context and not as another flag.
            let path = fit_left(&path, room.saturating_sub(2));
            let gap = room.saturating_sub(str_width(&path) + 2);
            out.push_str(&" ".repeat(gap + 2));
            out.push_str(&format!("{esc}[{}m{path}", th.fg_sgr(th.info)));
        }
        out
    }

    /// Key hints in fzf's footer shape. Static: the real, remapped key table
    /// is one `?` away (the help overlay prints it live).
    fn footer_text(&self) -> String {
        "[Alt-v] View  [Alt-p] Preview  [C-y] Sort  [C-d] Depth  [C-x] Mark  [?] Help".to_string()
    }

    /// Footer row: the key hints, fitted to the panel width and underlined when
    /// the profile asks for it. A hint that does not fit is dropped whole, so
    /// the row never ends in half a word.
    fn footer_line(&self, w: usize) -> String {
        let esc = char::from_u32(0x1b).unwrap();
        let th = theme();
        let room = w.saturating_sub(2);
        let mut text = String::new();
        for hint in self.footer_text().split("  ") {
            let sep = if text.is_empty() { 0 } else { 2 };
            if str_width(&text) + sep + str_width(hint) > room {
                break;
            }
            if sep > 0 {
                text.push_str("  ");
            }
            text.push_str(hint);
        }
        let mut out = String::from("  ");
        out.push_str(&format!("{esc}[{}m", th.fg_sgr(th.footer_fg)));
        if th.footer_underline {
            out.push_str(&format!("{esc}[4m"));
        }
        out.push_str(&text);
        if th.footer_underline {
            out.push_str(&format!("{esc}[24m"));
        }
        out
    }

    /// Browsed directory for the tail of the info line, in the `prompt_path()`
    /// shape the old prompt used: anchor, separator, subpath.
    fn info_path(&self) -> String {
        let home = std::env::var("HOME").unwrap_or_default();
        let start = paths::tildify(&self.history.session_start().display().to_string(), &home);
        let current = paths::tildify(&self.root.display().to_string(), &home);
        let pp = paths::prompt_path(&start, &current);
        let label = if pp.subpath.is_empty() {
            pp.anchor.clone()
        } else {
            let separator = match pp.rel {
                paths::PromptRel::Same => " \u{276f} ",
                paths::PromptRel::Child => " > ",
                paths::PromptRel::Ancestor | paths::PromptRel::Fork => " *> ",
            };
            format!("{}{}{}", pp.anchor, separator, pp.subpath)
        };
        sanitize_display(&label).to_string()
    }
}

/// Default panel height: the prompt, the info line, the key hints and thirteen
/// entry rows.
const OUTER_ROWS: usize = 16;

/// Default glyphs follow the fzf profile; colours come from neg.nvim's black,
/// steel-blue and spruce palette. The content ramp is ordered by Oklab
/// lightness, not by sRGB channel values, and the tests hold functional text
/// to WCAG AA. `theme.toml` overrides any value; the nvim front-end reads the
/// same file, which keeps one source of truth for both interfaces.
const DEFAULT_PROMPT: &str = "❯  ";
const DEFAULT_POINTER: &str = "▶";
const DEFAULT_MARKER: &str = "✓";
const DEFAULT_BG: [u8; 3] = [0x00, 0x00, 0x00];
const DEFAULT_FG: [u8; 3] = [0x6c, 0x7e, 0x96];
const DEFAULT_FG_CURRENT: [u8; 3] = [0xd1, 0xe5, 0xff];
const DEFAULT_HL: [u8; 3] = [0x70, 0x95, 0xb0];
const DEFAULT_HL_CURRENT: [u8; 3] = [0xa5, 0xc1, 0xe6];
const DEFAULT_BORDER: [u8; 3] = [0x23, 0x3b, 0x58];
const DEFAULT_SEPARATOR: [u8; 3] = [0x1c, 0x33, 0x4e];
const DEFAULT_INFO: [u8; 3] = [0x60, 0x77, 0x94];
const DEFAULT_INPUT: [u8; 3] = [0xd1, 0xe5, 0xff];
const DEFAULT_PROMPT_FG: [u8; 3] = [0x36, 0x7c, 0xb0];
const DEFAULT_POINTER_FG: [u8; 3] = [0x47, 0x79, 0xb3];
const DEFAULT_MARKER_FG: [u8; 3] = [0x00, 0x7a, 0x66];
const DEFAULT_FOOTER_FG: [u8; 3] = [0x73, 0x87, 0xa1];
const DEFAULT_PREVIEW_FG: [u8; 3] = [0x6e, 0x87, 0x9f];

/// Resolved look shared with the nvim front-end: `theme.toml` carries the
/// glyphs ([lusty.profile]) and the neg.nvim palette ([lusty.colors]). Defaults
/// mirror that file, so a missing file does not change the interface.
struct Theme {
    prompt: String,
    pointer: String,
    marker: String,
    footer_underline: bool,
    bg: [u8; 3],
    fg: [u8; 3],
    fg_current: [u8; 3],
    hl: [u8; 3],
    hl_current: [u8; 3],
    /// The nvim picker's split/separator tone. The standalone panel is
    /// frameless and never draws it; the key stays parsed and dumped so
    /// `--theme-map` still mirrors the nvim side value by value.
    border: [u8; 3],
    separator: [u8; 3],
    info: [u8; 3],
    input: [u8; 3],
    prompt_fg: [u8; 3],
    pointer_fg: [u8; 3],
    marker_fg: [u8; 3],
    footer_fg: [u8; 3],
    preview_fg: [u8; 3],
}

impl Theme {
    /// `38;2;r;g;b` for one foreground role.
    fn fg_sgr(&self, color: [u8; 3]) -> String {
        format!("38;2;{};{};{}", color[0], color[1], color[2])
    }

    /// `48;2;r;g;b` for one background role.
    fn bg_sgr(&self, color: [u8; 3]) -> String {
        format!("48;2;{};{};{}", color[0], color[1], color[2])
    }

    /// Keep the text the eye follows legible even in a hand-edited theme: the
    /// current line, the query and the footer fall back to the default when a
    /// custom background would swallow them. The dim tones (`fg`, `hl`, `info`,
    /// `border`, `marker`) are the profile's deliberate low-contrast choices
    /// and are honoured verbatim.
    fn sanitized(mut self) -> Theme {
        let default = theme_default();
        let readable =
            |fg: [u8; 3], bg: [u8; 3]| contrast::contrast_ratio(fg, bg) >= contrast::MIN_TEXT;
        if !readable(self.fg_current, self.bg) {
            self.fg_current = default.fg_current;
        }
        if !readable(self.input, self.bg) {
            self.input = default.input;
        }
        if !readable(self.footer_fg, self.bg) {
            self.footer_fg = default.footer_fg;
        }
        self
    }
}

fn hex3(s: &str) -> Option<[u8; 3]> {
    let s = s.trim_start_matches('#');
    if s.len() != 6 {
        return None;
    }
    Some([
        u8::from_str_radix(&s[0..2], 16).ok()?,
        u8::from_str_radix(&s[2..4], 16).ok()?,
        u8::from_str_radix(&s[4..6], 16).ok()?,
    ])
}

fn theme_default() -> Theme {
    Theme {
        prompt: DEFAULT_PROMPT.to_string(),
        pointer: DEFAULT_POINTER.to_string(),
        marker: DEFAULT_MARKER.to_string(),
        footer_underline: true,
        bg: DEFAULT_BG,
        fg: DEFAULT_FG,
        fg_current: DEFAULT_FG_CURRENT,
        hl: DEFAULT_HL,
        hl_current: DEFAULT_HL_CURRENT,
        border: DEFAULT_BORDER,
        separator: DEFAULT_SEPARATOR,
        info: DEFAULT_INFO,
        input: DEFAULT_INPUT,
        prompt_fg: DEFAULT_PROMPT_FG,
        pointer_fg: DEFAULT_POINTER_FG,
        marker_fg: DEFAULT_MARKER_FG,
        footer_fg: DEFAULT_FOOTER_FG,
        preview_fg: DEFAULT_PREVIEW_FG,
    }
}

/// Theme file resolution shared with the nvim side: `LUSTY_THEME` wins, then
/// the deployed nvim copy, then the standalone one.
fn theme_path() -> String {
    if let Ok(p) = std::env::var("LUSTY_THEME") {
        if !p.trim().is_empty() {
            return p;
        }
    }
    let base = std::env::var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .ok()
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|h| PathBuf::from(h).join(".config"))
        });
    if let Some(base) = base {
        let nvim = base.join("nvim/lua/lusty/theme.toml");
        if nvim.exists() {
            return nvim.display().to_string();
        }
        return base.join("lusty/theme.toml").display().to_string();
    }
    String::new()
}

fn load_theme() -> Theme {
    let path = theme_path();
    let mut t = theme_default();
    let Ok(content) = std::fs::read_to_string(path) else {
        return t;
    };
    let mut section = String::new();
    for raw in content.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix('[') {
            section = rest.trim_end_matches(']').to_string();
            continue;
        }
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim().trim_matches('"');
        match (section.as_str(), key) {
            ("lusty.profile", "prompt") => t.prompt = val.to_string(),
            ("lusty.profile", "pointer") => t.pointer = val.to_string(),
            ("lusty.profile", "marker") => t.marker = val.to_string(),
            ("lusty.profile", "footer_underline") => t.footer_underline = val == "true",
            ("lusty.colors", "bg") => t.bg = hex3(val).unwrap_or(t.bg),
            ("lusty.colors", "fg") => t.fg = hex3(val).unwrap_or(t.fg),
            ("lusty.colors", "fg_current") => t.fg_current = hex3(val).unwrap_or(t.fg_current),
            ("lusty.colors", "hl") => t.hl = hex3(val).unwrap_or(t.hl),
            ("lusty.colors", "hl_current") => t.hl_current = hex3(val).unwrap_or(t.hl_current),
            ("lusty.colors", "border") => t.border = hex3(val).unwrap_or(t.border),
            ("lusty.colors", "separator") => t.separator = hex3(val).unwrap_or(t.separator),
            ("lusty.colors", "info") => t.info = hex3(val).unwrap_or(t.info),
            ("lusty.colors", "input") => t.input = hex3(val).unwrap_or(t.input),
            ("lusty.colors", "prompt") => t.prompt_fg = hex3(val).unwrap_or(t.prompt_fg),
            ("lusty.colors", "pointer") => t.pointer_fg = hex3(val).unwrap_or(t.pointer_fg),
            ("lusty.colors", "marker") => t.marker_fg = hex3(val).unwrap_or(t.marker_fg),
            ("lusty.colors", "footer") => t.footer_fg = hex3(val).unwrap_or(t.footer_fg),
            ("lusty.colors", "preview_fg") => t.preview_fg = hex3(val).unwrap_or(t.preview_fg),
            _ => {}
        }
    }
    t.sanitized()
}

/// Resolved theme as `key\tvalue` lines for `--theme-map` (colours are
/// `#rrggbb`). Both readers resolve every key, so callers can compare them.
pub fn theme_dump() -> Vec<(String, String)> {
    let t = load_theme();
    let hex = |c: [u8; 3]| format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2]);
    vec![
        ("profile.prompt".to_string(), t.prompt),
        ("profile.pointer".to_string(), t.pointer),
        ("profile.marker".to_string(), t.marker),
        (
            "profile.footer_underline".to_string(),
            t.footer_underline.to_string(),
        ),
        ("colors.bg".to_string(), hex(t.bg)),
        ("colors.fg".to_string(), hex(t.fg)),
        ("colors.fg_current".to_string(), hex(t.fg_current)),
        ("colors.hl".to_string(), hex(t.hl)),
        ("colors.hl_current".to_string(), hex(t.hl_current)),
        ("colors.border".to_string(), hex(t.border)),
        ("colors.separator".to_string(), hex(t.separator)),
        ("colors.info".to_string(), hex(t.info)),
        ("colors.input".to_string(), hex(t.input)),
        ("colors.prompt".to_string(), hex(t.prompt_fg)),
        ("colors.pointer".to_string(), hex(t.pointer_fg)),
        ("colors.marker".to_string(), hex(t.marker_fg)),
        ("colors.footer".to_string(), hex(t.footer_fg)),
        ("colors.preview_fg".to_string(), hex(t.preview_fg)),
    ]
}

static THEME: std::sync::OnceLock<Theme> = std::sync::OnceLock::new();
fn theme() -> &'static Theme {
    THEME.get_or_init(load_theme)
}

/// Byte range of the first plain case-insensitive occurrence of `query` in the
/// basename of `label`, or None. Like the nvim float, a query starting with
/// '.' (dot-toggle) is ignored. Matching is ASCII-case-insensitive on the raw
/// bytes: the query is ASCII (the input normalizer drops other scripts) and a
/// match can only start on a char boundary, so non-ASCII labels are fine.
fn query_match(label: &str, query: &str) -> Option<(usize, usize)> {
    if query.is_empty() || query.starts_with('.') {
        return None;
    }
    let base_start = label.rfind('/').map(|i| i + 1).unwrap_or(0);
    let hay = &label.as_bytes()[base_start..];
    let needle = query.as_bytes();
    if needle.is_empty() || needle.len() > hay.len() {
        return None;
    }
    for i in 0..=(hay.len() - needle.len()) {
        if hay[i..i + needle.len()].eq_ignore_ascii_case(needle) {
            return Some((base_start + i, base_start + i + needle.len()));
        }
    }
    None
}

pub const ICON_DIR: &str = "\u{f115}";
pub const ICON_FILE: &str = "\u{f15b}";
pub const ICON_LINK: &str = "\u{f481}";

/// Extension icons, checked in order (first suffix match wins). Must stay in
/// sync with `lusty/icons.lua`; `--icon-map` prints this table for the nvim
/// parity smoke.
pub const ICON_EXTS: &[(&str, &str)] = &[
    (".md", "\u{f48a}"),
    (".rs", "\u{e7a8}"),
    (".lua", "\u{e620}"),
    (".scd", "\u{e620}"),
    (".sc", "\u{e620}"),
    (".jpg", "\u{f1c5}"),
    (".jpeg", "\u{f1c5}"),
    (".png", "\u{f1c5}"),
    (".webp", "\u{f1c5}"),
    (".gif", "\u{f1c5}"),
    (".mp3", "\u{f001}"),
    (".flac", "\u{f001}"),
    (".wav", "\u{f001}"),
    (".mp4", "\u{f03d}"),
    (".mkv", "\u{f03d}"),
    (".webm", "\u{f03d}"),
    (".zip", "\u{f410}"),
    (".tar", "\u{f410}"),
    (".gz", "\u{f410}"),
    (".7z", "\u{f410}"),
];

/// Nerd-font glyph for an entry; falls back to the generic file icon.
fn icon_for(e: &lusty_core::listing::Entry) -> &'static str {
    match e.kind {
        lusty_core::listing::FileKind::Dir => ICON_DIR,
        lusty_core::listing::FileKind::Link => ICON_LINK,
        _ => {
            let low = e.basename().to_ascii_lowercase();
            ICON_EXTS
                .iter()
                .find(|(suffix, _)| low.ends_with(*suffix))
                .map(|(_, glyph)| *glyph)
                .unwrap_or(ICON_FILE)
        }
    }
}

fn is_exec(path: &std::path::Path) -> bool {
    std::fs::metadata(path)
        .map(|m| std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o111 != 0)
        .unwrap_or(false)
}

/// Display width of one character in terminal cells. A compact approximation
/// covering what a picker meets: ASCII/Latin 1, CJK/kana/Hangul and emoji 2,
/// combining marks and joiners 0. The nvim float uses `strdisplaywidth`; this
/// keeps the standalone grid aligned for the same names.
pub(crate) fn char_width(c: char) -> usize {
    let u = c as u32;
    // Zero-width: combining marks, joiners, variation selectors, skin tones.
    if (0x0300..=0x036F).contains(&u)
        || (0x1AB0..=0x1AFF).contains(&u)
        || (0x1DC0..=0x1DFF).contains(&u)
        || (0x20D0..=0x20FF).contains(&u)
        || (0xFE00..=0xFE0F).contains(&u)
        || (0xFE20..=0xFE2F).contains(&u)
        || u == 0x200B
        || u == 0x200C
        || u == 0x200D
        || (0x1F3FB..=0x1F3FF).contains(&u)
    {
        return 0;
    }
    // East Asian Wide/Fullwidth and emoji.
    if (0x1100..=0x115F).contains(&u)
        || (0x2E80..=0xA4CF).contains(&u)
        || (0xAC00..=0xD7A3).contains(&u)
        || (0xF900..=0xFAFF).contains(&u)
        || (0xFE10..=0xFE19).contains(&u)
        || (0xFE30..=0xFE6F).contains(&u)
        || (0xFF00..=0xFF60).contains(&u)
        || (0xFFE0..=0xFFE6).contains(&u)
        || (0x1F300..=0x1FAFF).contains(&u)
        || (0x20000..=0x3FFFD).contains(&u)
    {
        return 2;
    }
    1
}

/// Display width of a string in terminal cells.
pub(crate) fn str_width(s: &str) -> usize {
    s.chars().map(char_width).sum()
}

/// Keep the rightmost part of `s` that fits in `max` cells, prefixed with `…`.
/// The tail of a path is the part that changes while browsing, so it is the
/// part the info line keeps.
fn fit_left(s: &str, max: usize) -> String {
    if max == 0 || s.is_empty() || str_width(s) <= max {
        return s.to_string();
    }
    let mut tail: Vec<char> = Vec::new();
    let mut width = 0usize;
    for ch in s.chars().rev() {
        let w = char_width(ch);
        if width + w + 1 > max {
            break;
        }
        width += w;
        tail.push(ch);
    }
    let mut out = String::from("\u{2026}");
    out.extend(tail.into_iter().rev());
    out
}

pub(crate) fn ansi_pad(line: &mut String, width: usize) {
    let src: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(src.len() + width);
    let mut vis = 0usize;
    let mut in_esc = false;
    for &c in &src {
        if in_esc {
            out.push(c);
            // '[' after ESC is the CSI introducer, not a final byte; the
            // escape ends at the first real final byte (0x40..=0x7e).
            if c == '[' {
                continue;
            }
            if (0x40..=0x7e).contains(&(c as u32)) {
                in_esc = false;
            }
            continue;
        }
        if c == '\x1b' {
            in_esc = true;
            out.push(c);
            continue;
        }
        if vis >= width {
            continue; // truncate visible content past the width
        }
        let w = char_width(c);
        if w == 0 {
            out.push(c); // stays attached to the previous glyph
            continue;
        }
        if vis + w > width {
            continue; // a wide char that does not fit: padding fills the cell
        }
        out.push(c);
        vis += w;
    }
    while vis < width {
        out.push(' ');
        vis += 1;
    }
    *line = out;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ru_layout_maps_to_en() {
        assert_eq!(normalize_query_char('и'), Some('b'));
        assert_eq!(normalize_query_char('ю'), Some('.'));
        assert_eq!(normalize_query_char('б'), Some(','));
        assert_eq!(normalize_query_char('е'), Some('t'));
        // Uppercase RU (Shift) maps to uppercase EN.
        assert_eq!(normalize_query_char('И'), Some('B'));
        // EN letters pass through.
        assert_eq!(normalize_query_char('b'), Some('b'));
        assert_eq!(normalize_query_char('.'), Some('.'));
    }

    #[test]
    fn non_ascii_unmapped_is_dropped() {
        assert_eq!(normalize_query_char('ä'), None);
    }
}

#[cfg(test)]
mod pane_test {
    use super::*;

    fn fixture(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("lusty_async_pane_{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("note.txt"), b"hello async preview\n").unwrap();
        dir
    }

    pub(super) fn app_for(dir: &std::path::Path) -> App {
        let opts = Options {
            depth: 1,
            skip_dirs: vec![],
            follow_mounts: false,
            show_dots: false,
        };
        let mut app = App::new(dir.to_path_buf(), opts);
        app.preview_on = true;
        app.set_ui(Some(14), Some(80));
        app.compute_box();
        app.ensure_ranked();
        app
    }

    #[test]
    fn async_preview_installs_a_pane() {
        let dir = fixture("install");
        let mut app = app_for(&dir);
        assert!(!app.ranked.is_empty(), "fixture listed");
        app.selected = 0;
        app.refresh_pane();
        assert!(app.pane_rx.is_some(), "render spawned on a worker thread");

        let mut landed = false;
        for _ in 0..300 {
            if app.poll_pane() {
                landed = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(landed, "preview result picked up");
        assert!(
            app.pane.iter().any(|l| l.contains("hello async preview")),
            "pane shows the file content: {:?}",
            app.pane
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_pane_drops_the_pending_render() {
        let dir = fixture("clear");
        let mut app = app_for(&dir);
        app.selected = 0;
        app.refresh_pane();
        app.clear_pane();
        assert!(app.pane_rx.is_none(), "receiver dropped");
        assert!(app.pane_key.is_none(), "key dropped");
        assert!(!app.poll_pane(), "nothing to install");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn kitty_env_override() {
        std::env::set_var("LUSTY_KITTY", "0");
        assert!(!kitty_enabled(), "explicit off");
        std::env::set_var("LUSTY_KITTY", "1");
        assert!(kitty_enabled(), "explicit on");
        std::env::remove_var("LUSTY_KITTY");
    }
}

#[cfg(test)]
mod grid_test {
    use super::*;

    #[test]
    fn cells_fill_columns_top_to_bottom() {
        // 3 rows per column: index 1 is below index 0 and index 3 starts the
        // second column at the same row (the fill order `draw` uses).
        assert_eq!(grid_index(0, 3, 0, 0), 0);
        assert_eq!(grid_index(0, 3, 1, 0), 1);
        assert_eq!(grid_index(0, 3, 2, 0), 2);
        assert_eq!(grid_index(0, 3, 0, 1), 3);
        assert_eq!(grid_index(5, 3, 0, 1), 8);
    }

    #[test]
    fn cells_read_down_then_right() {
        // The screen for a..f with 3 rows and 2 columns must read
        //   a  d
        //   b  e
        //   c  f
        // i.e. down the first column first. The transposed layout
        // (a b / c d / e f) is what `draw` used to produce while the arrow
        // keys already moved column-wise.
        let labels = ["a", "b", "c", "d", "e", "f"];
        let (rows, cols) = (3, 2);
        let screen: Vec<String> = (0..rows)
            .map(|r| {
                (0..cols)
                    .map(|c| labels[grid_index(0, rows, r, c)])
                    .collect()
            })
            .collect();
        assert_eq!(screen, ["ad", "be", "cf"]);
    }

    #[test]
    fn column_nav_moves_between_columns_and_wraps() {
        // 7 entries, 3 rows -> 3 columns, the last one short (row 0 only).
        assert_eq!(column_target(0, 1, 7, 3), 3, "right: next column, same row");
        assert_eq!(column_target(1, 1, 7, 3), 4);
        assert_eq!(column_target(3, 1, 7, 3), 6);
        assert_eq!(column_target(6, 1, 7, 3), 0, "right wraps to column 0");
        assert_eq!(
            column_target(0, -1, 7, 3),
            6,
            "left wraps to the last column"
        );
        assert_eq!(column_target(2, 2, 7, 3), 6, "short target column clamps");
        assert_eq!(column_target(0, 1, 0, 3), 0, "empty listing is a no-op");
    }

    #[test]
    fn window_scrolls_by_whole_columns() {
        // 12 entries, 5 rows, 2 visible columns: the first page is 0..10,
        // the second starts at the third column (index 5).
        assert_eq!(grid_offset(5, 0, 12, 5, 2), 0, "second column, same page");
        assert_eq!(
            grid_offset(10, 0, 12, 5, 2),
            5,
            "third column scrolls a page"
        );
        assert_eq!(grid_offset(11, 5, 12, 5, 2), 5, "last entry stays visible");
        assert_eq!(
            grid_offset(3, 5, 12, 5, 2),
            0,
            "scrolls back to the selection"
        );
        assert_eq!(
            grid_offset(11, 0, 12, 5, 8),
            0,
            "everything fits: no scroll"
        );
    }

    #[test]
    fn selection_stays_visible_in_the_window() {
        for n in 1..40 {
            for rows in 1..8 {
                for cols in 1..6 {
                    for selected in 0..n {
                        let offset = grid_offset(selected, 0, n, rows, cols);
                        let rel = selected - offset;
                        assert!(
                            rel < rows * cols,
                            "n={n} rows={rows} cols={cols} selected={selected} offset={offset}"
                        );
                        assert_eq!(
                            grid_offset(selected, offset, n, rows, cols),
                            offset,
                            "idempotent for n={n} rows={rows} cols={cols} selected={selected}"
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod view_test {
    use super::*;

    #[test]
    fn parses_the_cli_spellings() {
        assert_eq!(ViewMode::parse("list"), Some(ViewMode::List));
        assert_eq!(ViewMode::parse("grid"), Some(ViewMode::Grid));
        assert_eq!(ViewMode::parse("long"), Some(ViewMode::Long));
        assert_eq!(ViewMode::parse(" grid "), Some(ViewMode::Grid));
        assert_eq!(ViewMode::parse("fancy"), None);
        assert_eq!(ViewMode::parse(""), None);
    }

    #[test]
    fn the_cycle_visits_every_mode_once() {
        let mut mode = ViewMode::List;
        let seen: Vec<ViewMode> = (0..3)
            .map(|_| {
                let current = mode;
                mode = mode.next();
                current
            })
            .collect();
        assert_eq!(seen, [ViewMode::List, ViewMode::Grid, ViewMode::Long]);
        assert_eq!(mode, ViewMode::List, "the cycle returns to the start");
    }

    #[test]
    fn list_and_long_are_one_column_while_grid_adapts() {
        let dir = std::env::temp_dir().join("lusty_view_cols_test");
        let _ = std::fs::create_dir_all(&dir);
        let mut app = App::new(
            dir.clone(),
            Options {
                depth: 1,
                skip_dirs: vec![],
                follow_mounts: false,
                show_dots: false,
            },
        );
        app.box_w = 120;
        app.box_h = 8;
        app.maxw = 8;
        app.ranked = (0..40usize).collect(); // only the length matters here

        app.view = ViewMode::Grid;
        assert!(
            app.view_cols() > 1,
            "a wide panel with 40 entries packs columns"
        );
        app.view = ViewMode::List;
        assert_eq!(app.view_cols(), 1, "list never splits into columns");
        app.view = ViewMode::Long;
        assert_eq!(app.view_cols(), 1, "long keeps one entry per line");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Escapes of a rendered frame, minus the `ESC[<row>;1H` cursor moves:
    /// the result is one raw string per visual row, styling intact.
    pub(super) fn frame_parts(app: &mut App) -> Vec<String> {
        let mut buf: Vec<u8> = Vec::new();
        app.draw(&mut buf).expect("render into a buffer");
        let text = String::from_utf8_lossy(&buf);
        let esc = char::from_u32(0x1b).unwrap();
        let mut rows: Vec<String> = Vec::new();
        let mut cur = String::new();
        let mut chars = text.chars();
        while let Some(ch) = chars.next() {
            if ch != esc {
                cur.push(ch);
                continue;
            }
            let mut seq = String::from(esc);
            if let Some(n) = chars.next() {
                seq.push(n);
            }
            let mut final_byte = None;
            for n in chars.by_ref() {
                seq.push(n);
                if n.is_ascii_alphabetic() || n == '~' {
                    final_byte = Some(n);
                    break;
                }
            }
            if final_byte == Some('H') {
                if !cur.is_empty() {
                    rows.push(std::mem::take(&mut cur));
                }
            } else {
                cur.push_str(&seq);
            }
        }
        if !cur.is_empty() {
            rows.push(cur);
        }
        rows
    }

    /// Frame rows with the styling stripped.
    pub(super) fn frame_rows(app: &mut App) -> Vec<String> {
        frame_parts(app).iter().map(|r| plain(r)).collect()
    }

    /// Text of `s` with every SGR/erase escape dropped.
    pub(super) fn plain(s: &str) -> String {
        let esc = char::from_u32(0x1b).unwrap();
        let mut out = String::new();
        let mut chars = s.chars();
        while let Some(ch) = chars.next() {
            if ch != esc {
                out.push(ch);
                continue;
            }
            for n in chars.by_ref() {
                if n.is_ascii_alphabetic() || n == '~' {
                    break;
                }
            }
        }
        out
    }

    /// Fixture with 20 entries. The directory is per test (`tag`): the tests
    /// run in parallel, and a shared temp dir had them deleting each other's
    /// listing mid-render.
    fn layout_fixture(tag: &str) -> (App, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("lusty_mode_layout_{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..20 {
            std::fs::write(dir.join(format!("f{i:02}.txt")), b"x").unwrap();
        }
        let mut app = App::new(
            dir.clone(),
            Options {
                depth: 1,
                skip_dirs: vec![],
                follow_mounts: false,
                show_dots: false,
            },
        );
        app.box_w = 60;
        app.box_h = 16; // the default panel height, thirteen entry rows
        app.pop_top = 0;
        app.kitty = false;
        (app, dir)
    }

    #[test]
    fn list_renders_one_entry_per_row() {
        let (mut app, dir) = layout_fixture("list");
        app.view = ViewMode::List;
        let rows = frame_rows(&mut app);
        let hits: Vec<&String> = rows.iter().filter(|r| r.contains(".txt")).collect();
        assert_eq!(hits.len(), 13, "list fills every entry row: {rows:?}");
        for row in hits {
            assert_eq!(
                row.matches(".txt").count(),
                1,
                "one entry per row in list mode: {row:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn grid_packs_several_entries_per_row() {
        let (mut app, dir) = layout_fixture("grid");
        app.view = ViewMode::Grid;
        let rows = frame_rows(&mut app);
        let widest = rows
            .iter()
            .map(|r| r.matches(".txt").count())
            .max()
            .unwrap_or(0);
        assert!(
            widest >= 2,
            "grid must pack columns, widest row had {widest}: {rows:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn long_prepends_the_meta_fields() {
        let (mut app, dir) = layout_fixture("long");
        app.view = ViewMode::Long;
        let rows = frame_rows(&mut app);
        let hit = rows
            .iter()
            .find(|r| r.contains(".txt"))
            .expect("an entry row");
        assert!(
            hit.contains("-rw"),
            "long rows start with a perm field: {hit:?}"
        );
        assert_eq!(hit.matches(".txt").count(), 1, "one entry per line");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_one_row_window_shows_several_results_in_every_mode() {
        for mode in [ViewMode::List, ViewMode::Grid, ViewMode::Long] {
            let tag = format!("strip_{mode:?}");
            let (mut app, dir) = layout_fixture(&tag);
            app.view = mode;
            app.box_h = 2; // the prompt and exactly one entry row
            assert_eq!(app.list_rows(), 1, "{mode:?} has a single entry row");
            // Render first: the ranking (and the widest label) only exist
            // after a draw, and both feed the column math.
            let rows = frame_rows(&mut app);
            assert!(
                app.view_cols() > 1,
                "{mode:?} packs the strip instead of showing one result"
            );
            let entry_row = rows
                .iter()
                .find(|r| r.contains(".txt"))
                .unwrap_or_else(|| panic!("{mode:?} shows no entry: {rows:?}"));
            assert!(
                entry_row.matches(".txt").count() >= 2,
                "{mode:?} shows several results in its single row: {entry_row:?}"
            );
            if mode == ViewMode::Long {
                assert!(
                    !rows.iter().any(|r| r.contains("PERM")),
                    "no header in a one-row window: {rows:?}"
                );
                assert!(
                    !entry_row.contains("-rw"),
                    "no meta columns in the strip: {entry_row:?}"
                );
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn long_keeps_meta_without_header_when_two_rows_fit() {
        let (mut app, dir) = layout_fixture("two_rows");
        app.view = ViewMode::Long;
        app.box_h = 5; // prompt, info line, hints and two entry rows
        assert_eq!(app.list_rows(), 2);
        assert!(app.shows_meta(), "meta columns fit in two rows");
        let rows = frame_rows(&mut app);
        assert!(
            !rows.iter().any(|r| r.contains("PERM")),
            "header needs two entry rows: {rows:?}"
        );
        assert_eq!(
            rows.iter().filter(|r| r.contains("-rw")).count(),
            2,
            "both rows keep their meta: {rows:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn long_prints_a_column_header_aligned_with_the_rows() {
        let (mut app, dir) = layout_fixture("header");
        app.view = ViewMode::Long;
        let rows = frame_rows(&mut app);
        let header = rows
            .iter()
            .find(|r| r.contains("PERM") && r.contains("MODIFIED"))
            .expect("the long-view header row");
        let entry = rows
            .iter()
            .find(|r| r.contains("f00.txt"))
            .expect("an entry row");
        let col = |row: &str, pat: &str| {
            row.find(pat)
                .map(|i| str_width(&row[..i]))
                .expect("the pattern is on the row")
        };
        assert_eq!(
            col(header, "PERM"),
            col(entry, "-rw"),
            "the perm column starts where the perms start"
        );
        assert_eq!(
            col(header, "NAME"),
            col(entry, "f00.txt"),
            "the NAME column starts where the labels start"
        );
        // The header costs one entry row: box_h = 16 leaves twelve, not
        // thirteen.
        assert_eq!(
            rows.iter().filter(|r| r.contains(".txt")).count(),
            12,
            "the header takes one row: {rows:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_current_line_uses_the_fzf_fg_plus_and_pointer() {
        let (mut app, dir) = layout_fixture("sel");
        app.view = ViewMode::List;
        let rows = frame_parts(&mut app);
        let row = rows
            .iter()
            .find(|r| r.contains("f00.txt"))
            .expect("the selected entry row");
        let text = plain(row);
        assert!(
            text.contains("▶ f00.txt"),
            "the current line starts with the pointer and a gap: {text:?}"
        );
        let th = theme_default();
        let esc = char::from_u32(0x1b).unwrap();
        assert!(
            row.contains(&format!("{esc}[{}m", th.fg_sgr(th.fg_current))),
            "the current line takes fzf's fg+ colour"
        );
        assert!(
            !row.contains("48;2;0;95;175"),
            "the current line carries no selection bar"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prompt_counts_matched_over_total() {
        let (mut app, dir) = layout_fixture("count");
        // Empty query: everything matches the listing itself.
        let rows = frame_rows(&mut app);
        assert!(
            rows.iter().any(|r| r.contains("20/20")),
            "prompt shows matched/total: {rows:?}"
        );
        // Nothing matches, but the total stays the listing size.
        app.query = "zzzzz".to_string();
        app.needs_rank = true;
        let rows = frame_rows(&mut app);
        assert!(
            rows.iter().any(|r| r.contains("0/20")),
            "prompt keeps the total while filtering: {rows:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn toggle_mark_collects_paths_and_advances() {
        let (mut app, dir) = layout_fixture("marks");
        let root = app.root.clone();
        let first = app.entry_at(0).path(&root);
        let second = app.entry_at(1).path(&root);

        app.toggle_mark();
        assert_eq!(app.marked, vec![first.clone()], "marking appends");
        assert_eq!(app.selected, 1, "marking steps to the next entry");
        app.toggle_mark();
        assert_eq!(app.marked, vec![first, second.clone()]);
        assert_eq!(app.selected, 2);

        app.selected = 0;
        app.toggle_mark();
        assert_eq!(app.marked, vec![second], "unmarking drops the entry");
        assert_eq!(app.selected, 0, "unmarking keeps the cursor in place");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn selection_paths_follow_the_marks() {
        let (mut app, dir) = layout_fixture("marks_out");
        let root = app.root.clone();
        let cursor = app.entry_at(0);
        assert_eq!(
            app.selection_paths(&cursor),
            vec![cursor.path(&root)],
            "no marks: only the cursor entry"
        );
        app.toggle_mark(); // marks entry 0, cursor moves to 1
        let cursor = app.entry_at(1);
        assert_eq!(
            app.selection_paths(&cursor),
            vec![app.entry_at(0).path(&root)],
            "marks win over the cursor, in mark order"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn selection_prints_one_line_per_path() {
        use std::os::unix::ffi::OsStrExt;
        let paths = vec![
            PathBuf::from("/tmp/plain.txt"),
            PathBuf::from(std::ffi::OsStr::from_bytes(b"/tmp/non\xe9.txt")),
        ];
        let mut out: Vec<u8> = Vec::new();
        write_selection(&mut out, "edit", &paths).expect("write");
        let mut want: Vec<u8> = Vec::new();
        want.extend_from_slice(b"edit\t/tmp/plain.txt\n");
        // Raw bytes: a non-UTF8 name must reach the consumer verbatim.
        want.extend_from_slice(b"edit\t/tmp/non\xe9.txt\n");
        assert_eq!(out, want);
    }

    #[test]
    fn a_marked_entry_carries_the_marker_glyph() {
        let (mut app, dir) = layout_fixture("mark_view");
        app.view = ViewMode::List;
        app.ensure_ranked();
        app.toggle_mark(); // marks f00, cursor steps to f01
        let rows = frame_parts(&mut app);

        let marked = rows
            .iter()
            .find(|r| r.contains("f00.txt"))
            .expect("marked row");
        assert!(
            plain(marked).contains(" ✓f00.txt"),
            "the marker glyph and its blank pointer cell precede a marked row: {:?}",
            plain(marked)
        );

        let cursor_row = rows
            .iter()
            .find(|r| r.contains("f01.txt"))
            .expect("cursor row");
        assert!(
            plain(cursor_row).contains("▶ f01.txt"),
            "the current row keeps the pointer: {:?}",
            plain(cursor_row)
        );

        let info = rows
            .iter()
            .find(|r| plain(r).contains("d1"))
            .expect("info row");
        assert!(
            plain(info).contains("(1)"),
            "the info line counts the marks like fzf --multi: {:?}",
            plain(info)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The panel is drawn from its own first row: no border row above the
    /// prompt, and the terminal cursor lands right after the query.
    #[test]
    fn the_panel_starts_on_its_first_row_and_parks_the_cursor_in_the_prompt() {
        let (mut app, dir) = layout_fixture("origin");
        app.pop_top = 3;
        app.query = "f1".to_string();
        app.needs_rank = true;
        let esc = char::from_u32(0x1b).unwrap();
        let mut buf: Vec<u8> = Vec::new();
        app.draw(&mut buf).expect("render into a buffer");
        let text = String::from_utf8_lossy(&buf);
        assert!(
            text.contains(&format!("{esc}[4;1H")),
            "the prompt row is the first row drawn"
        );
        assert!(
            !text.contains(&format!("{esc}[1;1H")),
            "nothing is drawn above the panel"
        );
        // prompt 3 cells + the two query characters, one-based column.
        assert!(
            text.contains(&format!("{esc}[4;6H{esc}[?25h")),
            "the cursor is parked after the query"
        );
        assert!(
            text.contains(&format!("{esc}[19;1H")),
            "the last row of a sixteen-row panel"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A narrow panel drops whole hints from the footer: a clipped hint reads
    /// as a broken key name.
    #[test]
    fn the_footer_drops_whole_hints_that_do_not_fit() {
        let (mut app, dir) = layout_fixture("footerfit");
        app.box_w = 30;
        let rows = frame_rows(&mut app);
        let footer = rows
            .iter()
            .find(|r| r.contains("[Alt-v]"))
            .expect("the footer row");
        assert!(
            footer.trim_end().ends_with("View"),
            "the footer keeps whole hints only: {footer:?}"
        );
        assert!(
            !footer.contains("[Alt-p]"),
            "the next hint does not fit: {footer:?}"
        );
        // A wide panel shows every hint.
        app.box_w = 120;
        let rows = frame_rows(&mut app);
        let footer = rows
            .iter()
            .find(|r| r.contains("[Alt-v]"))
            .expect("the footer row");
        assert!(footer.contains("[?] Help"), "wide footer: {footer:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The panel is frameless, so a shorter frame has to erase the rows the
    /// taller one used: nothing else covers them.
    #[test]
    fn a_shorter_frame_erases_the_band_the_previous_one_occupied() {
        let (mut app, dir) = layout_fixture("erase");
        app.pop_top = 2;
        let esc = char::from_u32(0x1b).unwrap();
        let mut buf: Vec<u8> = Vec::new();
        app.draw(&mut buf).expect("render the tall frame");
        assert_eq!(app.drawn, Some((2, 16)));

        // The help overlay shrinks back / a resize shrank the panel: the frame
        // now ends at row 2 + 5, so rows 8..18 must be wiped.
        app.box_h = 5;
        let mut buf: Vec<u8> = Vec::new();
        app.draw(&mut buf).expect("render the short frame");
        let text = String::from_utf8_lossy(&buf);
        for row in [7, 12, 18] {
            assert!(
                text.contains(&format!("{esc}[{row};1H{esc}[K")),
                "old row {row} is erased"
            );
        }
        assert_eq!(app.drawn, Some((2, 5)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A resize keeps the panel under the launch command line; only a terminal
    /// too short for the panel pulls it up, and growing again restores it.
    #[test]
    fn a_resize_keeps_the_anchor_until_the_panel_stops_fitting() {
        let (mut app, dir) = layout_fixture("resize");
        app.anchor = 20;
        app.resize_to(80, 40);
        assert_eq!(app.pop_top, 20, "the panel hangs from its anchor");
        app.resize_to(80, 100);
        assert_eq!(app.pop_top, 20, "growing the terminal does not move it");
        app.resize_to(80, 20);
        assert_eq!(app.box_h, 16);
        assert_eq!(app.pop_top, 4, "a short terminal pulls it up");
        app.resize_to(80, 100);
        assert_eq!(app.pop_top, 20, "growing back restores the anchor");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod contrast_invariants {
    use super::*;

    #[test]
    fn the_default_theme_uses_neg_nvim_anchors() {
        // Exact neg.nvim values keep the TUI and the editor in one visual
        // family; the glyphs alone continue to follow FZF_DEFAULT_OPTS.
        let t = theme_default();
        assert_eq!((t.bg, t.fg), ([0x00, 0x00, 0x00], [0x6c, 0x7e, 0x96]));
        assert_eq!(t.fg_current, [0xd1, 0xe5, 0xff]);
        assert_eq!(
            (t.hl, t.hl_current),
            ([0x70, 0x95, 0xb0], [0xa5, 0xc1, 0xe6])
        );
        assert_eq!(t.border, [0x23, 0x3b, 0x58]);
        assert_eq!(t.separator, [0x1c, 0x33, 0x4e]);
        assert_eq!(t.info, [0x60, 0x77, 0x94]);
        assert_eq!(t.input, [0xd1, 0xe5, 0xff]);
        assert_eq!(
            (t.prompt_fg, t.pointer_fg),
            ([0x36, 0x7c, 0xb0], [0x47, 0x79, 0xb3])
        );
        assert_eq!(t.marker_fg, [0x00, 0x7a, 0x66]);
        assert_eq!(t.footer_fg, [0x73, 0x87, 0xa1]);
        assert_eq!(t.preview_fg, [0x6e, 0x87, 0x9f]);
        assert_eq!(t.prompt, "❯  ");
        assert_eq!(t.pointer, "▶");
        assert_eq!(t.marker, "✓");
    }

    #[test]
    fn every_functional_text_role_meets_wcag_aa() {
        let t = theme_default();
        for (name, fg) in [
            ("list text", t.fg),
            ("current line", t.fg_current),
            ("match", t.hl),
            ("current match", t.hl_current),
            ("query", t.input),
            ("prompt", t.prompt_fg),
            ("pointer", t.pointer_fg),
            ("info", t.info),
            ("footer", t.footer_fg),
            ("preview", t.preview_fg),
        ] {
            let ratio = contrast::contrast_ratio(fg, t.bg);
            assert!(
                ratio >= contrast::MIN_TEXT,
                "the {name} tone is {ratio:.2}:1 on the panel, need {}:1",
                contrast::MIN_TEXT
            );
        }
    }

    #[test]
    fn the_content_ramp_is_ordered_in_oklab() {
        let t = theme_default();
        let lightness = |color| contrast::oklab(color)[0];
        let ramp = [t.fg, t.hl, t.hl_current, t.fg_current];
        for pair in ramp.windows(2) {
            assert!(
                lightness(pair[0]) < lightness(pair[1]),
                "the content ramp must get brighter in perceptual order: {pair:?}"
            );
        }

        // All cold roles stay in neg's blue/steel hue family and below the
        // chroma of the old #005faf accent (0.148), so no role is neon.
        for color in [
            t.fg,
            t.fg_current,
            t.hl,
            t.hl_current,
            t.border,
            t.separator,
            t.info,
            t.input,
            t.prompt_fg,
            t.pointer_fg,
            t.footer_fg,
            t.preview_fg,
        ] {
            let [_, a, b] = contrast::oklab(color);
            let chroma = a.hypot(b);
            let hue = b.atan2(a).to_degrees().rem_euclid(360.0);
            assert!(chroma <= 0.12, "cold role {color:?} has chroma {chroma:.3}");
            assert!(
                (225.0..=270.0).contains(&hue),
                "cold role {color:?} has hue {hue:.1}"
            );
        }
    }

    #[test]
    fn the_selection_and_rule_cues_stay_perceivable() {
        let t = theme_default();
        let marker = contrast::contrast_ratio(t.marker_fg, t.bg);
        assert!(
            marker >= contrast::MIN_UI,
            "the marker is {marker:.2}:1 on the panel, need {}:1",
            contrast::MIN_UI
        );
        // The standalone panel is frameless, so `separator` is the only rule it
        // draws; `border` stays in the shared palette for the nvim picker's
        // split and has to clear the same floor there.
        for (name, color) in [("border", t.border), ("separator", t.separator)] {
            let ratio = contrast::contrast_ratio(color, t.bg);
            assert!(
                ratio >= contrast::MIN_DECOR,
                "the {name} is {ratio:.2}:1 on the panel, need {}:1",
                contrast::MIN_DECOR
            );
        }
        assert!(
            contrast::contrast_ratio(t.border, t.bg) > contrast::contrast_ratio(t.separator, t.bg),
            "the shared palette keeps the outer tone above the internal rule"
        );
    }

    #[test]
    fn the_cursor_is_a_glyph_not_only_a_colour() {
        let t = theme_default();
        assert_ne!(t.pointer, t.marker, "pointer and marker stay distinct");
        assert_ne!(t.pointer, "\u{258c}", "the pointer differs from the gutter");
    }

    #[test]
    fn the_sanitizer_rejects_unreadable_text() {
        // The three roles the eye tracks fall back when a hand-edited theme
        // paints them on their own background.
        for broken in [
            Theme {
                fg_current: [0, 0, 0],
                ..theme_default()
            },
            Theme {
                input: [0, 0, 0],
                ..theme_default()
            },
            Theme {
                footer_fg: [0, 0, 0],
                ..theme_default()
            },
        ] {
            let fixed = broken.sanitized();
            assert_ne!(fixed.fg_current, [0, 0, 0]);
            assert_ne!(fixed.input, [0, 0, 0]);
            assert_ne!(fixed.footer_fg, [0, 0, 0]);
        }
        // The dim roles are honoured verbatim: they *are* the profile.
        let dim = Theme {
            fg: [0, 0, 0],
            ..theme_default()
        };
        assert_eq!(dim.sanitized().fg, [0, 0, 0]);
    }
}

#[cfg(test)]
mod width_test {
    use super::*;

    #[test]
    fn display_width_counts_cells() {
        assert_eq!(str_width("abc"), 3);
        assert_eq!(str_width("中"), 2);
        assert_eq!(str_width("中文"), 4);
        assert_eq!(str_width("e\u{301}"), 1, "combining acute is zero-width");
        assert_eq!(str_width("🙂"), 2);
        assert_eq!(char_width('\u{200d}'), 0, "zero-width joiner");
    }

    #[test]
    fn ansi_pad_uses_cells() {
        let mut s = String::from("中中");
        ansi_pad(&mut s, 3); // 4 cells: the second wide char does not fit
        assert_eq!(s, "中 ");
        let mut s = String::from("中");
        ansi_pad(&mut s, 4);
        assert_eq!(s, "中  ");
    }

    #[test]
    fn sanitize_display_strips_controls() {
        // ESC and friends in a file name must never reach the frame.
        assert_eq!(sanitize_display("plain name.txt"), "plain name.txt");
        assert_eq!(sanitize_display("a\u{1b}[2Jb\tc"), "a?[2Jb c");
        assert_eq!(sanitize_display("суб/файл.txt"), "суб/файл.txt");
    }

    #[test]
    fn query_match_handles_non_ascii() {
        let label = "суб/файл.txt";
        let (s, e) = query_match(label, "файл").expect("match in a non-ASCII label");
        assert_eq!(&label[s..e], "файл");

        let ascii = "café.txt";
        let (s, e) = query_match(ascii, "CAF").expect("ASCII case-insensitive");
        assert_eq!(&ascii[s..e], "caf");

        assert!(query_match("a/.hidden", ".").is_none(), "dot query ignored");
        assert!(query_match("abc", "zzz").is_none());
    }

    #[test]
    fn dsr_replies_parse() {
        let s = "\x1b[7;3R\x1b[24;80R";
        let replies: Vec<(usize, usize)> = s.split('R').filter_map(parse_dsr).collect();
        assert_eq!(replies, vec![(7, 3), (24, 80)]);
    }
}

/// Ported-from-`fzf-navigator` behaviour: key routing (so `,`, `.`, `/` stay
/// typeable), directory history, browse-mode toggles, status flags and the `?`
/// overlay.
#[cfg(test)]
mod ported_test {
    use super::pane_test::app_for;
    use super::view_test::{frame_rows, plain};
    use super::*;

    // --- ported from fzf-navigator: key routing and browse state ---

    /// An App on a real directory, without the preview pane (so the tests do
    /// not spawn render threads) and with a small, deterministic box.
    fn quiet_app(dir: &std::path::Path) -> App {
        let mut app = app_for(dir);
        app.preview_on = false;
        app.clear_pane();
        app
    }

    fn nav_fixture(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("lusty_nav_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("file.txt"), b"x").unwrap();
        std::fs::write(dir.join(".hidden"), b"x").unwrap();
        dir
    }

    /// `,` and `.` are plain text and must never be turned into anything else;
    /// `/` is the descend key and types itself only inside `slash_enter`.
    #[test]
    fn comma_dot_and_slash_reach_the_prompt() {
        let km = Keymap::defaults();
        for c in [',', '.', ':', ';', '-', '_', '@', ' '] {
            assert_eq!(route_key(&km, Key::ch(c), ""), None, "{c:?} must type");
            assert_eq!(route_key(&km, Key::ch(c), "ab"), None, "{c:?} must type");
        }
        assert_eq!(
            normalize_query_char(','),
            Some(','),
            "the RU `б` key keeps the comma"
        );
        assert_eq!(normalize_query_char('.'), Some('.'));
        assert_eq!(
            route_key(&km, Key::ch('/'), ""),
            Some(Action::Descend),
            "/ is the descend key on an empty prompt"
        );
        assert_eq!(
            route_key(&km, Key::ch('/'), "ab"),
            Some(Action::Descend),
            "/ decides for itself whether it descends or types a slash"
        );
        // And the descend path really types a literal slash when it cannot
        // descend into anything: `,`/`.`/`/` never collapse into each other.
        let dir = nav_fixture("slash");
        let mut app = quiet_app(&dir);
        app.set_query("file.txt");
        app.ensure_ranked();
        app.slash_enter();
        assert_eq!(app.query, "file.txt/", "no unique dir: the slash is typed");
        app.set_query("sub");
        app.ensure_ranked();
        app.slash_enter();
        assert_eq!(app.root, dir.join("sub"), "a unique prefix descends");
    }

    /// The ported browse keys are shadows of real characters: they act while
    /// the prompt is empty and step aside once there is text to extend.
    #[test]
    fn printable_action_keys_type_once_the_prompt_has_text() {
        let km = Keymap::defaults();
        for (spec, action) in [
            ("[", Action::GoToSessionStart),
            ("\\", Action::GoHome),
            ("?", Action::ToggleHelp),
        ] {
            let key = Key::parse(spec).unwrap();
            assert_eq!(route_key(&km, key, ""), Some(action), "{spec} when empty");
            assert_eq!(
                route_key(&km, key, "q"),
                None,
                "{spec} must type after text"
            );
        }
    }

    /// Modified and named keys keep their action regardless of the query.
    #[test]
    fn modified_keys_always_reach_their_action() {
        let km = Keymap::defaults();
        for (spec, action) in [
            ("alt-p", Action::TogglePreview),
            ("ctrl-r", Action::Reload),
            ("ctrl-x", Action::Mark),
            ("alt-h", Action::ToggleHidden),
            ("alt-y", Action::CopySelection),
            ("ctrl-alt-o", Action::GoBack),
            ("enter", Action::Open),
            ("esc", Action::Cancel),
        ] {
            let key = Key::parse(spec).unwrap();
            assert_eq!(route_key(&km, key, ""), Some(action), "{spec} when empty");
            assert_eq!(
                route_key(&km, key, "typed"),
                Some(action),
                "{spec} keeps working mid-query"
            );
        }
    }

    #[test]
    fn cancel_walks_back_to_the_session_start_before_leaving() {
        let dir = nav_fixture("cancel");
        let mut app = quiet_app(&dir);
        app.navigate(dir.join("sub"));
        assert_eq!(app.history.len(), 2);
        // The first Esc is a jump back, not an exit.
        assert_eq!(app.on_action(Action::Cancel).unwrap(), None);
        assert_eq!(app.root, dir);
        // The second one, on the start directory, leaves with exit code 1.
        assert_eq!(app.on_action(Action::Cancel).unwrap(), Some(1));
    }

    #[test]
    fn back_and_forward_replay_the_directory_history() {
        let dir = nav_fixture("backfwd");
        let mut app = quiet_app(&dir);
        app.navigate(dir.join("sub"));
        assert_eq!(app.on_action(Action::GoBack).unwrap(), None);
        assert_eq!(app.root, dir);
        assert!(app.on_action(Action::GoBack).unwrap().is_none());
        assert_eq!(app.root, dir, "no wrap-around at the oldest entry");
        app.on_action(Action::GoForward).unwrap();
        assert_eq!(app.root, dir.join("sub"));
    }

    #[test]
    fn the_toggles_flip_the_listing_state() {
        let dir = nav_fixture("flags");
        let mut app = quiet_app(&dir);
        assert!(!app.show_dots());
        app.on_action(Action::ToggleHidden).unwrap();
        assert!(app.show_dots(), "H shows hidden files without a dot query");
        app.on_action(Action::ToggleSkipped).unwrap();
        assert!(app.opts.skip_dirs.is_empty(), "I walks the skipped dirs");
        app.on_action(Action::ToggleSkipped).unwrap();
        app.on_action(Action::ToggleRecentFirst).unwrap();
        assert_eq!(app.sort_mode, 3, "R is the newest-first order");
        app.on_action(Action::ToggleLocked).unwrap();
        assert!(app.locked);
        app.on_action(Action::Reload).unwrap();
        assert_eq!(app.notice.as_deref(), Some("reloaded"));
    }

    #[test]
    fn the_prompt_reports_the_ported_flags() {
        let dir = nav_fixture("promptflags");
        let mut app = quiet_app(&dir);
        // The draw pass computes the `-N` counter; nothing else does.
        let _ = frame_rows(&mut app);
        let text = plain(&app.info_line(80));
        assert!(
            text.contains("-1"),
            "the dot rule hides `.hidden`, so -1 must show: {text}"
        );
        app.on_action(Action::ToggleHidden).unwrap();
        app.on_action(Action::ToggleSkipped).unwrap();
        app.on_action(Action::ToggleLocked).unwrap();
        app.on_action(Action::ToggleRecentFirst).unwrap();
        let _ = frame_rows(&mut app);
        let text = plain(&app.info_line(80));
        for flag in ["H", "I", "L", "R"] {
            assert!(text.contains(flag), "flag {flag} missing from {text}");
        }
        assert!(
            !text.contains("-1"),
            "with H on nothing is hidden any more: {text}"
        );
    }

    #[test]
    fn the_help_overlay_lists_the_keymap_and_grows_the_box() {
        let dir = nav_fixture("help");
        let mut app = quiet_app(&dir);
        app.set_ui(Some(8), Some(80));
        app.compute_box();
        let before = app.box_h;
        app.on_action(Action::ToggleHelp).unwrap();
        assert!(app.help_on);
        assert!(
            app.box_h > before,
            "the overlay needs room for every action: {before} -> {}",
            app.box_h
        );
        let frame = frame_rows(&mut app).join("\n");
        assert!(
            frame.contains("enter, tab") && frame.contains("open: enter a directory"),
            "{frame}"
        );
        // The tail of the list — the last action and the built-in block — is a
        // scroll away, not cut off: the overlay is scrollable.
        app.help_offset = app.help_len();
        app.clamp_help();
        let frame = frame_rows(&mut app).join("\n");
        assert!(
            frame.contains("toggle this help"),
            "last action row: {frame}"
        );
        assert!(frame.contains("type into the prompt"), "built-ins: {frame}");
        // The help is the keymap: a rebind shows up on the next frame.
        app.set_keys("alt-z=toggle_help");
        let frame = frame_rows(&mut app).join("\n");
        assert!(frame.contains("alt-z"), "rebound key missing: {frame}");
        // `?` closes it and the box shrinks back to the configured height.
        app.on_action(Action::ToggleHelp).unwrap();
        assert!(!app.help_on);
        assert_eq!(app.box_h, before);
    }

    /// The real input chain, press by press: crossterm event → key → routing →
    /// prompt. This is what the terminal smoke would do, minus the terminal.
    #[test]
    fn the_input_chain_keeps_comma_dot_and_slash_intact() {
        let km = Keymap::defaults();
        let mut query = String::new();
        let press = |query: &mut String, ch: char| {
            let key = key_from_event(KeyCode::Char(ch), KeyModifiers::NONE).unwrap();
            match route_key(&km, key, query) {
                Some(action) => action,
                None => {
                    assert!(type_into(query, ch), "{ch:?} must reach the prompt");
                    Action::Reload // any action: nothing ran
                }
            }
        };
        // `,` and `.` type, and RU `б`/`ю` land on the same two characters.
        for ch in [',', '.'] {
            assert_eq!(press(&mut query, ch), Action::Reload, "{ch:?} typed");
        }
        assert_eq!(query, ",.");
        assert!(type_into(&mut query, 'б'));
        assert!(type_into(&mut query, 'ю'));
        assert!(type_into(&mut query, 'х'), "RU `х` is the [ key");
        assert_eq!(query, ",.,.[", "RU б/ю/х keep comma, dot and bracket");
        // `/` is routed to the descend action even with text, and `slash_enter`
        // is what turns it into a literal slash when nothing descends.
        let slash = key_from_event(KeyCode::Char('/'), KeyModifiers::NONE).unwrap();
        assert_eq!(route_key(&km, slash, &query), Some(Action::Descend));
        // Modified keys never get typed, whatever the query holds.
        let ctrl_r = key_from_event(KeyCode::Char('r'), KeyModifiers::CONTROL).unwrap();
        assert_eq!(route_key(&km, ctrl_r, &query), Some(Action::Reload));
        assert!(!is_printable(ctrl_r));
        // A NUL byte (ctrl-space) is the exit key, not a character.
        let nul = key_from_event(KeyCode::Char('\0'), KeyModifiers::CONTROL).unwrap();
        assert_eq!(route_key(&km, nul, ""), Some(Action::Exit));
        assert_eq!(nul.char(), None);
        // Shift folds into the character, so `P` is a plain printable key.
        let shift_p = key_from_event(KeyCode::Char('P'), KeyModifiers::SHIFT).unwrap();
        assert_eq!(shift_p.char(), Some('P'));
        assert_eq!(route_key(&km, shift_p, ""), None, "P must be typeable");
    }

    /// Whatever reached the query is painted verbatim: the prompt must not
    /// rewrite `,`/`.`/`/` into something else on the way to the screen.
    #[test]
    fn the_prompt_paints_the_query_verbatim() {
        let dir = nav_fixture("promptpaint");
        let mut app = quiet_app(&dir);
        app.set_query("a,b./c,d");
        let text = plain(&app.prompt_line());
        assert!(text.contains("a,b./c,d"), "prompt lost characters: {text}");
        let frame = frame_rows(&mut app).join("\n");
        assert!(frame.contains("a,b./c,d"), "frame lost characters: {frame}");
    }

    /// The info line says where you are *relative to the launch directory*, the
    /// way the shell version's prompt does: anchor, `>` and the subpath, with
    /// `*` when the launch directory sits below the current one.
    #[test]
    fn the_info_line_names_the_launch_anchor_and_the_browsed_subpath() {
        let dir = nav_fixture("anchor");
        let start = dir.clone();
        let mut app = quiet_app(&dir);
        let text = plain(&app.info_path());
        assert!(!text.contains('>'), "no separator at the start dir: {text}");

        app.navigate(start.join("sub"));
        let text = plain(&app.info_path());
        assert!(text.contains(" > sub"), "anchored subpath: {text}");
        assert!(!text.contains("sub/sub"));

        app.navigate(start.parent().unwrap().to_path_buf());
        let text = plain(&app.info_path());
        assert!(text.contains("*>"), "the launch dir is below: {text}");
        assert!(
            text.contains("anchor"),
            "the subpath names the launch dir: {text}"
        );
        // The path reaches the rendered panel, not just the helper.
        let frame = frame_rows(&mut app).join("\n");
        assert!(
            frame.contains("anchor"),
            "the info line lost the path: {frame}"
        );
    }

    /// Icon colours come from `theme.yml`, but a decorative tint must never
    /// land on the cursor row: the selection's own foreground is the one the
    /// WCAG floor is computed for.
    #[test]
    fn the_icon_tint_skips_the_cursor_row() {
        let dir = std::env::temp_dir().join(format!("lusty_icons_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.rs"), b"fn main() {}\n").unwrap();
        std::fs::write(dir.join("z.txt"), b"text\n").unwrap();
        let mut app = quiet_app(&dir);
        app.icons = true;
        app.set_ui(Some(8), Some(80));
        app.compute_box();
        app.ensure_ranked();
        let rows = super::view_test::frame_parts(&mut app);
        let row_of = |needle: &str| {
            rows.iter()
                .find(|r| plain(r).contains(needle))
                .unwrap_or_else(|| panic!("no row with {needle}"))
                .clone()
        };
        // `a.rs` is the cursor row (name order) and keeps the selection colour.
        let selected = row_of("a.rs");
        assert!(
            !selected.contains("38;2;222;165;132"),
            "the rust icon tint must not repaint the cursor row: {selected:?}"
        );
        // The other row shows its own extension colour.
        let other = row_of("z.txt");
        assert!(
            other.contains("38;2;137;224;81"),
            "z.txt should wear its theme colour: {other:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn base64_feeds_the_osc52_clipboard_payload() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foob"), "Zm9vYg==");
        assert_eq!(base64(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert!(osc52("a b").starts_with("\u{1b}]52;c;"));
    }
}
