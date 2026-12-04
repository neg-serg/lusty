//! lusty: native file/buffer picker for Neovim.
//!
//! Three front-ends share the listing stack: `--list` (benchmark/plumbing,
//! depth/skip/mount semantics, ranking, LS_COLORS coloring), `serve` (the
//! headless line-protocol backend for the nvim float) and the standalone
//! raw-mode TUI (fzf-style chrome, list/grid/long views, preview pane, RU/EN
//! layout).

mod contrast;
mod serve;
mod tui;

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::Instant;

use lusty_core::listing::{self, FileKind};
use lusty_core::{cache, colors, rank, text};

/// Refuse to start on a root that is not a directory: an empty listing with
/// exit 0 hides a typo, and every front-end would just show nothing.
fn check_root(root: &std::path::Path) -> Result<(), String> {
    match std::fs::metadata(root) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(format!("lusty: {}: not a directory", root.display())),
        Err(err) => Err(format!("lusty: {}: {err}", root.display())),
    }
}

/// Validate the root or exit with a diagnostic on stderr and code 2, the way
/// the rest of the CLI reports a usage error.
fn require_root(root: &std::path::Path) {
    if let Err(message) = check_root(root) {
        eprintln!("{message}");
        std::process::exit(2);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Debug dumps for the nvim parity smoke: the Lua tables in lusty/ru2en.lua
    // and lusty/icons.lua must match these.
    if args.first().map(|s| s.as_str()) == Some("--ru-map") {
        for code in 0x400u32..=0x4ff {
            if let Some(c) = char::from_u32(code) {
                if let Some(en) = tui::ru_to_en(c) {
                    println!("{c}\t{en}");
                }
            }
        }
        return;
    }
    if args.first().map(|s| s.as_str()) == Some("--fuzzy-vectors") {
        // Golden-vector dump for out-of-process ports of lusty-fuzzy (the
        // quickshell tray menu keeps a JS port; scripts/dev/check-fuzzy-parity.mjs
        // replays this output against it). Reads the corpus from --corpus or stdin.
        let mut opts = lusty_fuzzy::RankOpts::for_menus();
        let mut corpus: Option<String> = None;
        let mut i = 1;
        while i < args.len() {
            match args[i].as_str() {
                "--corpus" => {
                    i += 1;
                    corpus = args.get(i).cloned();
                }
                "--anchor" => {
                    i += 1;
                    opts.anchor = match args.get(i).map(|s| s.as_str()) {
                        Some("prefix-on-first") | Some("prefix") => {
                            lusty_fuzzy::Anchor::PrefixOnFirst
                        }
                        _ => lusty_fuzzy::Anchor::None,
                    };
                }
                "--layout" => {
                    i += 1;
                    opts.layout = match args.get(i).map(|s| s.as_str()) {
                        Some("off") => lusty_fuzzy::Layout::Off,
                        _ => lusty_fuzzy::Layout::RuToEnFallback,
                    };
                }
                _ => {}
            }
            i += 1;
        }
        let text = match corpus {
            Some(path) => match std::fs::read_to_string(&path) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("lusty --fuzzy-vectors: {path}: {e}");
                    std::process::exit(1);
                }
            },
            None => {
                use std::io::Read;
                let mut buf = String::new();
                std::io::stdin().read_to_string(&mut buf).ok();
                buf
            }
        };
        let (labels, queries) = lusty_fuzzy::vectors::parse_corpus(&text);
        print!(
            "{}",
            lusty_fuzzy::vectors::vectors_json(&labels, &queries, opts)
        );
        return;
    }
    if args.first().map(|s| s.as_str()) == Some("--icon-map") {
        println!("dir\t{}", tui::ICON_DIR);
        println!("link\t{}", tui::ICON_LINK);
        println!("file\t{}", tui::ICON_FILE);
        for (suffix, glyph) in tui::ICON_EXTS {
            println!("ext\t{suffix}\t{glyph}");
        }
        return;
    }
    if args.first().map(|s| s.as_str()) == Some("--key-map") {
        // Resolved keymap for the nvim parity smoke: one line per action,
        // "action<TAB>key1 key2". LUSTY_KEYS and any --keys arguments apply
        // first, so the dump shows what the picker would actually do.
        let mut map = lusty_core::keys::Keymap::defaults();
        if let Ok(spec) = std::env::var("LUSTY_KEYS") {
            map.apply(&spec);
        }
        let mut i = 1;
        while i < args.len() {
            if args[i] == "--keys" {
                i += 1;
                if let Some(spec) = args.get(i) {
                    map.apply(spec);
                }
            }
            i += 1;
        }
        for (action, keys) in map.entries() {
            let keys = keys.iter().map(|k| k.spec()).collect::<Vec<_>>().join(" ");
            println!("{}\t{}", action.name(), keys);
        }
        return;
    }
    if args.first().map(|s| s.as_str()) == Some("--icon-color-map") {
        // Icon colours for the nvim parity smoke: "<name>" arguments in, one
        // "name<TAB>rrggbb" line each (an empty second field means "no colour",
        // i.e. keep the LS_COLORS foreground).
        let theme = lusty_core::icon_theme::IconTheme::load();
        for name in args.iter().skip(1) {
            let color = theme
                .color_for(name)
                .map(|[r, g, b]| format!("{r:02x}{g:02x}{b:02x}"))
                .unwrap_or_default();
            println!("{name}\t{color}");
        }
        return;
    }
    if args.first().map(|s| s.as_str()) == Some("--theme-map") {
        // Resolved theme (honours LUSTY_THEME) for the nvim parity smoke.
        for (key, value) in tui::theme_dump() {
            println!("{key}\t{value}");
        }
        return;
    }
    if args.first().map(|s| s.as_str()) == Some("--color-map") {
        // LS_COLORS resolution for the nvim parity smoke: every argument is
        // "<kind>:<name>[:exec]" and the answer is the raw code (empty when no
        // rule matches).
        let palette = colors::load();
        for spec in args.iter().skip(1) {
            let mut parts = spec.splitn(3, ':');
            let kind = match parts.next().unwrap_or("f") {
                "d" => FileKind::Dir,
                "l" => FileKind::Link,
                "s" => FileKind::Socket,
                "p" => FileKind::Pipe,
                "b" => FileKind::Block,
                "c" => FileKind::Char,
                _ => FileKind::File,
            };
            let name = parts.next().unwrap_or("");
            let exec = parts.next() == Some("exec");
            let code = palette.code_for(name, kind, exec).unwrap_or("");
            println!("{spec}\t{code}");
        }
        return;
    }
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!(
            "usage: lusty [root] [--depth N] [--skip a,b] [--rows N] [--width N]
                [--view list|grid|long] [--sort name|ext|size|time] [--reverse]
                [--dirs-first] [--columns perm,user,size,time] [--icons]
                [--query Q]
       lusty serve [root] [--depth N] [--skip a,b] [--dots] [--follow-mounts]
       lusty --list [root] [--depth N] [--skip a,b] [--query Q] [--color]
                [--sort ...] [--reverse] [--dirs-first] [--show-dots]

  root      start directory (default: current)
  --depth N listing depth (default 2)
  --skip a,b  directories skipped (default pic,tmp)
  --rows N  panel height in rows, no frame (default 16, fzf --height)
  --width N panel width in columns, no frame (default: full terminal width)
  --long    same as --view long (eza -l style rows)
  --view M  list (default, one entry per row like fzf), grid (adaptive
            columns), or long;
            also LUSTY_VIEW=list|grid|long, alt-v cycles them in the picker
  --sort S  start order: name (default), ext, size (desc), time (desc)
  --reverse reverse each depth group (eza --reverse)
  --dirs-first  group directories first per depth
  --columns C   long-view fields: perm,user,size,time (default all)
  --icons   nerd-font icons (also LUSTY_ICONS=1)
  --query Q start with Q typed in the prompt
  --locked  start in locked mode: paths stay anchored at the launch dir and
            C-Space prints the cd target (also LUSTY_LOCK_CWD=1)
  --show-hidden  list dot entries from the start (also LUSTY_SHOW_HIDDEN=1)

  serve: line protocol on stdin/stdout for the nvim client (see README)

  --ru-map     print the RU->EN key table (parity smoke)
  --icon-map   print the icon table (parity smoke)
  --key-map    print the resolved action keymap (parity smoke)
  --keys SPEC  rebind actions: key=action,key=action (also LUSTY_KEYS)
  --icon-color-map NAME...  resolve theme.yml icon colours (parity smoke)
  --theme-map  print the resolved theme (parity smoke)
  --color-map  resolve LS_COLORS probes (parity smoke)
  --color-map takes <kind>:<name>[:exec] probes as arguments.
  --fuzzy-vectors  score the corpus read from stdin and print JSON (parity)

Size may also come from LUSTY_ROWS / LUSTY_WIDTH env vars;
command-line flags win.
"
        );
        return;
    }
    if args.first().map(|s| s.as_str()) == Some("--list") {
        run_list(&args);
        return;
    }
    if args.first().map(|s| s.as_str()) == Some("serve") {
        let mut root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let mut depth = 2usize;
        let mut skip = "pic,tmp".to_string();
        let mut show_dots = false;
        let mut follow_mounts = false;
        let mut i = 1;
        while i < args.len() {
            match args[i].as_str() {
                "--depth" => {
                    i += 1;
                    depth = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(2);
                }
                "--skip" => {
                    i += 1;
                    skip = args.get(i).cloned().unwrap_or_default();
                }
                "--dots" | "--show-dots" => show_dots = true,
                "--follow-mounts" => follow_mounts = true,
                other if !other.starts_with("--") => {
                    root = PathBuf::from(other);
                }
                _ => {}
            }
            i += 1;
        }
        require_root(&root);
        let _ = serve::serve(
            root,
            depth,
            skip.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            show_dots,
            follow_mounts,
        );
        return;
    }
    // Interactive picker: lusty [root] [--depth N] [--skip a,b]
    // [--rows N] [--width N]
    let mut root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut depth = 2usize;
    let mut skip = "pic,tmp".to_string();
    let mut rows: Option<usize> = None;
    let mut width: Option<usize> = None;
    let mut view: Option<tui::ViewMode> = None;
    let mut reverse = false;
    let mut dirs_first = false;
    let mut sort_mode = 0u8; // 0 name, 1 ext, 2 size, 3 time
    let mut columns: Option<String> = None;
    let mut icons = false;
    let mut query = String::new();
    let mut key_specs: Vec<String> = Vec::new();
    let mut locked = false;
    let mut show_hidden = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--long" => view = Some(tui::ViewMode::Long),
            "--reverse" => reverse = true,
            "--dirs-first" => dirs_first = true,
            "--icons" => icons = true,
            "--query" => {
                i += 1;
                query = args.get(i).cloned().unwrap_or_default();
            }
            "--sort" => {
                i += 1;
                sort_mode = match args.get(i).map(|s| s.as_str()) {
                    Some("ext") => 1,
                    Some("size") => 2,
                    Some("time") => 3,
                    _ => 0,
                };
            }
            "--view" => {
                i += 1;
                match args.get(i).and_then(|s| tui::ViewMode::parse(s)) {
                    Some(v) => view = Some(v),
                    None => eprintln!("lusty: --view takes list, grid or long"),
                }
            }
            "--depth" => {
                i += 1;
                depth = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(2);
            }
            "--skip" => {
                i += 1;
                skip = args.get(i).cloned().unwrap_or_default();
            }
            "--rows" => {
                i += 1;
                rows = args.get(i).and_then(|s| s.parse().ok());
            }
            "--width" => {
                i += 1;
                width = args.get(i).and_then(|s| s.parse().ok());
            }
            "--columns" => {
                i += 1;
                columns = args.get(i).cloned();
            }
            "--keys" => {
                i += 1;
                if let Some(spec) = args.get(i) {
                    key_specs.push(spec.clone());
                }
            }
            "--locked" => locked = true,
            "--show-hidden" => show_hidden = true,
            other if !other.starts_with("--") => {
                root = PathBuf::from(other);
            }
            _ => {}
        }
        i += 1;
    }
    let opts = listing::Options {
        depth,
        skip_dirs: skip
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        follow_mounts: false,
        show_dots: false,
    };
    // CLI flags win over the environment; the list (one entry per row, like
    // fzf) is the default, grid stays one alt-v away.
    if view.is_none() {
        view = std::env::var("LUSTY_VIEW")
            .ok()
            .and_then(|v| tui::ViewMode::parse(&v));
    }
    require_root(&root);
    let mut app = tui::App::new(root, opts);
    app.set_ui(rows, width);
    // Key overrides: the environment first, then every --keys argument, so a
    // command line can layer on top of the shell config. A bad entry costs one
    // binding and is reported here, before the terminal goes raw.
    if let Ok(spec) = std::env::var("LUSTY_KEYS") {
        for warning in app.set_keys(&spec) {
            eprintln!("lusty: LUSTY_KEYS: {warning}");
        }
    }
    for spec in &key_specs {
        for warning in app.set_keys(spec) {
            eprintln!("lusty: --keys: {warning}");
        }
    }
    if locked {
        app.set_locked(true);
    }
    if show_hidden {
        app.set_hidden(true);
    }
    if let Some(v) = view {
        app.set_view(v);
    }
    app.set_sort(reverse, dirs_first);
    app.set_sort_mode(sort_mode);
    if icons {
        app.set_icons(true);
    }
    if !query.is_empty() {
        app.set_query(&query);
    }
    let cols_spec = columns.unwrap_or_else(|| std::env::var("LUSTY_COLUMNS").unwrap_or_default());
    if !cols_spec.is_empty() {
        app.set_columns(&cols_spec);
    }
    match app.run() {
        Ok(code) => std::process::exit(code),
        Err(err) => {
            eprintln!("lusty: {err}");
            std::process::exit(2);
        }
    }
}

fn run_list(args: &[String]) {
    let mut root: Option<PathBuf> = None;
    let mut depth = 2usize;
    let mut show_dots = false;
    let mut color = false;
    let mut skip = "pic,tmp".to_string();
    let mut query = String::new();
    let mut reverse = false;
    let mut dirs_first = false;
    let mut sort_mode = 0u8; // 0 name, 1 ext, 2 size, 3 time

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--depth" => {
                i += 1;
                depth = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(2);
            }
            "--show-dots" => show_dots = true,
            "--color" => color = true,
            "--query" => {
                i += 1;
                query = args.get(i).cloned().unwrap_or_default();
            }
            "--skip" => {
                i += 1;
                skip = args.get(i).cloned().unwrap_or_default();
            }
            "--reverse" => reverse = true,
            "--dirs-first" => dirs_first = true,
            "--sort" => {
                i += 1;
                sort_mode = match args.get(i).map(|s| s.as_str()) {
                    Some("ext") => 1,
                    Some("size") => 2,
                    Some("time") => 3,
                    _ => 0,
                };
            }
            other if !other.starts_with("--") && root.is_none() => {
                root = Some(PathBuf::from(other));
            }
            _ => {}
        }
        i += 1;
    }

    let root = root.unwrap_or_else(|| PathBuf::from("."));
    require_root(&root);
    let opts = listing::Options {
        depth,
        skip_dirs: skip
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        follow_mounts: false,
        show_dots,
    };

    let t0 = Instant::now();
    let mut entries = cache::cached_list(&root, &opts);
    match sort_mode {
        1 => listing::sort_by_ext(&mut entries),
        2 => listing::sort_by_meta(&root, &mut entries, false),
        3 => listing::sort_by_meta(&root, &mut entries, true),
        _ => listing::reorder(&mut entries, dirs_first, reverse),
    }
    let dt_list = t0.elapsed();
    let total = entries.len();

    let idxs: Vec<usize> = if query.is_empty() {
        eprintln!("{} entries in {:?}", total, dt_list);
        (0..total).collect()
    } else {
        let t1 = Instant::now();
        let idxs = rank::rank_indices(&entries, &query);
        eprintln!(
            "{} of {} entries in {:?} (list) + {:?} (rank)",
            idxs.len(),
            total,
            dt_list,
            t1.elapsed()
        );
        idxs
    };

    let palette = if color { Some(colors::load()) } else { None };
    let esc = char::from_u32(0x1b).unwrap();

    let mut out = String::new();
    for &i in &idxs {
        let e = &entries[i];
        let code = palette.as_ref().and_then(|p| {
            let exec = e.kind == FileKind::File && is_exec(&e.path(&root));
            p.code_for(e.basename(), e.kind, exec)
        });
        push_label(&mut out, e, code, esc);
    }
    print!("{out}");
}

fn is_exec(path: &std::path::Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn push_label(out: &mut String, e: &listing::Entry, code: Option<&str>, esc: char) {
    if let Some(code) = code {
        out.push(esc);
        out.push('[');
        out.push_str(code);
        out.push('m');
    }
    // Plumbing output still ends up on a terminal often enough: a control byte
    // in a file name must not reach it.
    out.push_str(&text::sanitize_display(&e.label));
    if e.kind == FileKind::Dir {
        out.push('/');
    }
    if code.is_some() {
        out.push(esc);
        out.push_str("[0m");
    }
    out.push('\n');
}
