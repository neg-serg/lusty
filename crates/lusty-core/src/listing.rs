//! Directory listing engine: parallel depth-limited walk with mount-point and
//! skip-dir pruning, shallower entries first.
//!
//! Semantics mirror the Lua port: skip-dirs (pic,tmp), mount points and
//! hidden dot-dirs stay visible-but-untraversed (their own entry is listed,
//! their subtree is not walked into the results); hidden entries are dropped
//! when dots are not shown.
//!
//! The walk is breadth-first over depth levels. Every directory of a level is
//! scanned in parallel on the rayon pool (RAYON_NUM_THREADS tunes it), each
//! scan produces the entries of its children plus the next level of
//! directories. Blocked subtrees are simply never queued, so no post-hoc
//! ancestor filtering is needed. Per-depth buckets are sorted by name at the
//! end, which makes the parallel collection order irrelevant.

use std::collections::HashSet;
use std::fs::FileType;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use rayon::prelude::*;

use crate::glob;
use crate::mount;

/// A directory queued for one walk level: its path and the raw bytes of its
/// label relative to the root (empty for the root itself).
type DirTask = (PathBuf, Vec<u8>);

/// Parallelize a level only when it has at least this many directories;
/// smaller trees would pay more rayon scheduling than they gain.
const PAR_MIN_DIRS: usize = 16;

/// Default worker count for the walk pool. Measured on this machine
/// (Ryzen 9 9950X3D): /nix/store depth 2 (617k entries) walks in ~210ms
/// at 16 threads vs ~630ms single-threaded; 32 threads gains another ~3%
/// there but costs slightly more on small trees, so 16 is the default.
/// LUSTY_THREADS or RAYON_NUM_THREADS overrides it.
const DEFAULT_THREADS: usize = 16;

fn walk_pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let n = std::env::var("LUSTY_THREADS")
            .ok()
            .or_else(|| std::env::var("RAYON_NUM_THREADS").ok())
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(DEFAULT_THREADS)
            .max(1);
        rayon::ThreadPoolBuilder::new()
            .num_threads(n)
            .build()
            .expect("walk pool")
    })
}

/// Kind of a listed entry, mirroring what ls --color distinguishes.
/// Socket/Pipe/Block/Char are unreachable with readdir d_type (it only
/// reports dir/file/symlink) but kept so colors.rs can map them if a future
/// backend supplies them.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    File,
    Dir,
    Link,
    Socket,
    Pipe,
    Block,
    Char,
}

#[derive(Debug, Clone)]
pub struct Entry {
    /// Label shown/scored by the picker: the path relative to the root.
    pub label: String,
    /// Raw Unix bytes of the same relative path. `label` is lossy, so a file
    /// name that is not valid UTF-8 cannot be turned back into a path from it;
    /// every filesystem operation goes through `path()`, which uses these
    /// bytes. Display and scoring keep using `label`.
    pub rel_bytes: Vec<u8>,
    pub kind: FileKind,
    /// 1 = direct child of the root, 2 = one level deeper, etc.
    pub depth: u32,
    /// Lowercased first byte of the basename (ranking anchor); precomputed
    /// once so per-keystroke ranking never re-splits every label.
    pub name0: u8,
}

/// Last label component (the bare file/dir name).
pub fn basename(label: &str) -> &str {
    label.rsplit('/').next().unwrap_or(label)
}

impl Entry {
    /// Build an entry from the raw relative-path bytes; the display label is
    /// derived lossily so construction stays in one place.
    pub fn new(rel_bytes: Vec<u8>, kind: FileKind, depth: u32, name0: u8) -> Entry {
        let label = String::from_utf8_lossy(&rel_bytes).into_owned();
        Entry {
            label,
            rel_bytes,
            kind,
            depth,
            name0,
        }
    }

    /// Full path for this entry under `root` (labels are root-relative, so
    /// the path is root.join(label)); built only where actually needed.
    /// Uses the raw bytes, so non-UTF8 names survive the round-trip.
    pub fn path(&self, root: &Path) -> PathBuf {
        use std::os::unix::ffi::OsStrExt;
        root.join(Path::new(std::ffi::OsStr::from_bytes(&self.rel_bytes)))
    }

    /// Raw last component of the relative path (bytes, for the protocol).
    pub fn raw_basename(&self) -> &[u8] {
        match self.rel_bytes.iter().rposition(|&b| b == b'/') {
            Some(i) => &self.rel_bytes[i + 1..],
            None => &self.rel_bytes,
        }
    }

    /// Bare entry name (last label component).
    pub fn basename(&self) -> &str {
        basename(&self.label)
    }
}

/// Days since 1970-01-01 to (year, month, day) civil date (Howard Hinnant's
/// algorithm). Renders eza-style mtimes without pulling in chrono.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Local (year, month, day, hour, minute) for a Unix timestamp, honoring the
/// process timezone (`TZ`). Falls back to the UTC civil-date math when
/// `localtime_r` fails (out-of-range timestamps). Rendering localtime matters:
/// eza/ls show the wall clock the user expects, and the previous UTC-only math
/// was off by the zone offset (3 h on MSK).
fn local_parts(secs: i64) -> (i64, u32, u32, i64, i64) {
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let t = secs as libc::time_t;
    // SAFETY: localtime_r writes into a valid `tm` and is thread-safe.
    let ok = unsafe { !libc::localtime_r(&t, &mut tm).is_null() };
    if ok {
        return (
            tm.tm_year as i64 + 1900,
            (tm.tm_mon + 1) as u32,
            tm.tm_mday as u32,
            tm.tm_hour as i64,
            tm.tm_min as i64,
        );
    }
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (y, mo, d) = civil_from_days(days);
    (y, mo, d, rem / 3600, (rem % 3600) / 60)
}

/// eza -l style metadata: "rwxr-xr-x   1000   1.2K 2026-09-04 06:40".
///
/// `mask` selects the fields: 1 perm, 2 user (numeric uid), 4 size, 8 time.
/// Returns None when the mask is empty or the stat fails (a broken symlink,
/// a vanished file). Shared by the standalone TUI and the nvim serve
/// backend so both views format rows identically.
pub fn meta_line(path: &Path, mask: u8) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    if mask == 0 {
        return None;
    }
    let md = std::fs::metadata(path).ok()?;
    let mode = md.mode();
    let mut perms = String::with_capacity(10);
    perms.push(if mode & 0o040000 != 0 {
        'd'
    } else if mode & 0o120000 == 0o120000 {
        'l'
    } else {
        '-'
    });
    for (mask, ch) in [
        (0o400, 'r'),
        (0o200, 'w'),
        (0o100, 'x'),
        (0o040, 'r'),
        (0o020, 'w'),
        (0o010, 'x'),
        (0o004, 'r'),
        (0o002, 'w'),
        (0o001, 'x'),
    ] {
        perms.push(if mode & mask != 0 { ch } else { '-' });
    }
    let size = md.size();
    let (hs, unit) = if size >= 1 << 30 {
        (size as f64 / (1 << 30) as f64, 'G')
    } else if size >= 1 << 20 {
        (size as f64 / (1 << 20) as f64, 'M')
    } else if size >= 1 << 10 {
        (size as f64 / (1 << 10) as f64, 'K')
    } else {
        (size as f64, ' ')
    };
    let size_s = if unit == ' ' {
        format!("{size}")
    } else {
        format!("{hs:.1}{unit}")
    };
    let (y, mo, d, hh, mm) = local_parts(md.mtime());
    let mut parts: Vec<String> = Vec::new();
    if mask & 1 != 0 {
        parts.push(perms);
    }
    if mask & 2 != 0 {
        parts.push(format!("{:>5}", md.uid()));
    }
    if mask & 4 != 0 {
        parts.push(format!("{:>7}", size_s));
    }
    if mask & 8 != 0 {
        parts.push(format!("{y:04}-{mo:02}-{d:02} {hh:02}:{mm:02}"));
    }
    Some(parts.join(" "))
}

/// Column header for `meta_line` with the same mask: every field is padded to
/// the width `meta_line` prints it with, so the header sits exactly above the
/// columns in the long view (and both widths stay in one place).
pub fn meta_header(mask: u8) -> Option<String> {
    if mask == 0 {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    if mask & 1 != 0 {
        parts.push(format!("{:10}", "PERM"));
    }
    if mask & 2 != 0 {
        parts.push(format!("{:>5}", "USER"));
    }
    if mask & 4 != 0 {
        parts.push(format!("{:>7}", "SIZE"));
    }
    if mask & 8 != 0 {
        parts.push(format!("{:<16}", "MODIFIED"));
    }
    Some(parts.join(" "))
}

pub struct Options {
    /// 1 = current directory only, 2 = plus one subdirectory level.
    pub depth: usize,
    pub skip_dirs: Vec<String>,
    pub follow_mounts: bool,
    pub show_dots: bool,
}

fn kind_of(ft: &FileType) -> FileKind {
    if ft.is_dir() {
        FileKind::Dir
    } else if ft.is_symlink() {
        FileKind::Link
    } else {
        // readdir d_type only exposes dir/file/symlink, so sockets/pipes/
        // devices fall through to File. They are unreachable in practice:
        // mount points (which is where such nodes live) are skipped.
        FileKind::File
    }
}

/// Precompiled skip pattern: (has_metachar, pattern) with '~' already
/// expanded. Literal patterns without '/' only need a case-insensitive name
/// compare; everything else falls back to the full path, built lazily.
fn is_skip_dir(name: &str, path: &Path, skip: &[(bool, String)]) -> bool {
    for (glob, pat) in skip {
        if !glob && !pat.contains('/') && name.eq_ignore_ascii_case(pat) {
            return true;
        }
    }
    if !skip.iter().any(|(glob, pat)| *glob || pat.contains('/')) {
        return false;
    }
    let full = path.to_string_lossy();
    for (glob, pat) in skip {
        if *glob {
            if glob::wildcard_match(pat, name) || glob::wildcard_match(pat, &full) {
                return true;
            }
        } else if pat.contains('/') && full.eq_ignore_ascii_case(pat) {
            return true;
        }
    }
    false
}

/// Scan one directory: list its children as entries at `depth` and queue the
/// subdirectories that should be traversed further (skip-dirs, mount points
/// and, when dots are hidden, dot-dirs are listed but not descended into).
fn scan_dir(
    dir: &Path,
    dir_rel: &[u8],
    depth: usize,
    max_depth: usize,
    skip: &[(bool, String)],
    mounts: &HashSet<String>,
    show_dots: bool,
) -> (Vec<Entry>, Vec<DirTask>) {
    use std::os::unix::ffi::OsStrExt;
    let mut entries = Vec::new();
    let mut subdirs: Vec<DirTask> = Vec::new();
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => return (entries, subdirs),
    };
    for item in rd.flatten() {
        let Ok(ft) = item.file_type() else {
            continue;
        };
        let is_dir = ft.is_dir();
        let name_os = item.file_name();
        let name = name_os.to_string_lossy();
        if name.starts_with('.') && !show_dots {
            continue; // dot-dir/dot-file: neither listed nor traversed
        }
        // Raw bytes, not the lossy label: this is what `Entry::path` uses, so
        // a non-UTF8 name still opens instead of turning into U+FFFD.
        let name_bytes = name_os.as_bytes();
        let mut rel_bytes = Vec::with_capacity(dir_rel.len() + 1 + name_bytes.len());
        if !dir_rel.is_empty() {
            rel_bytes.extend_from_slice(dir_rel);
            rel_bytes.push(b'/');
        }
        rel_bytes.extend_from_slice(name_bytes);
        let path = dir.join(&name_os);
        let mut descend = is_dir && depth < max_depth;
        if descend && is_skip_dir(&name, &path, skip) {
            descend = false;
        }
        if descend && !mounts.is_empty() {
            // readdir paths are clean absolute paths, so a direct lookup
            // against the (normalized) mount set suffices.
            if let Some(p) = path.to_str() {
                if mounts.contains(p) {
                    descend = false;
                }
            }
        }
        entries.push(Entry::new(
            rel_bytes.clone(),
            kind_of(&ft),
            depth as u32,
            name_bytes
                .first()
                .copied()
                .unwrap_or(0)
                .to_ascii_lowercase(),
        ));
        if descend {
            subdirs.push((path, rel_bytes));
        }
    }
    (entries, subdirs)
}

pub fn list(root: &Path, opts: &Options) -> Vec<Entry> {
    if opts.depth == 0 || !root.is_dir() {
        return Vec::new();
    }
    let mounts = if opts.follow_mounts {
        HashSet::new()
    } else {
        mount::mount_points()
    };
    // Expand '~' and classify patterns once, not per directory.
    let skip: Vec<(bool, String)> = opts
        .skip_dirs
        .iter()
        .filter(|p| !p.is_empty())
        .map(|p| {
            let expanded = glob::expand_tilde(p);
            (expanded.contains('*') || expanded.contains('?'), expanded)
        })
        .collect();

    // buckets[level - 1] collects the entries of that depth level.
    let mut buckets: Vec<Vec<Entry>> = (0..opts.depth).map(|_| Vec::new()).collect();
    let mut level: Vec<DirTask> = vec![(root.to_path_buf(), Vec::new())];
    let mut depth = 1usize;
    while depth <= opts.depth && !level.is_empty() {
        let results: Vec<(Vec<Entry>, Vec<DirTask>)> = if level.len() >= PAR_MIN_DIRS {
            walk_pool().install(|| {
                level
                    .par_iter()
                    .map(|(p, rel)| {
                        scan_dir(p, rel, depth, opts.depth, &skip, &mounts, opts.show_dots)
                    })
                    .collect()
            })
        } else {
            level
                .iter()
                .map(|(p, rel)| scan_dir(p, rel, depth, opts.depth, &skip, &mounts, opts.show_dots))
                .collect()
        };
        let mut next: Vec<DirTask> = Vec::new();
        let bucket = &mut buckets[depth - 1];
        for (ents, subs) in results {
            bucket.extend(ents);
            next.extend(subs);
        }
        level = next;
        depth += 1;
    }

    // Shallower entries first, ties broken by name: concatenate the depth
    // buckets, each sorted by name. Sorting u32 indices instead of moving
    // whole Entry structs around in the quicksort keeps the partitioning
    // working set small; the permutation is applied once at the end.
    let mut entries: Vec<Entry> = Vec::new();
    for mut bucket in buckets {
        sort_by_name(&mut bucket);
        entries.append(&mut bucket);
    }
    entries
}

/// Lowercased extension ("tar.gz" -> "gz", no dot -> "").
fn ext_of(label: &str) -> &str {
    let base = basename(label);
    match base.rfind('.') {
        Some(i) if i + 1 < base.len() => &base[i + 1..],
        _ => "",
    }
}

fn dummy_entry() -> Entry {
    Entry {
        label: String::new(),
        rel_bytes: Vec::new(),
        kind: FileKind::File,
        depth: 0,
        name0: 0,
    }
}

/// Parallel stat of every entry (via `Entry::path`); size or mtime as i128.
fn meta_keys(root: &Path, entries: &[Entry], by_time: bool) -> Vec<i128> {
    use std::os::unix::fs::MetadataExt;
    walk_pool().install(|| {
        entries
            .par_iter()
            .map(|e| {
                // Raw bytes, not the lossy label: a non-UTF8 name must still
                // stat, otherwise size/time would read as 0 for it.
                std::fs::metadata(e.path(root))
                    .map(|m| {
                        if by_time {
                            m.mtime() as i128
                        } else {
                            m.size() as i128
                        }
                    })
                    .unwrap_or(0)
            })
            .collect()
    })
}

/// eza --sort=size|time: depth ascending, then size/time descending, then name.
pub fn sort_by_meta(root: &Path, entries: &mut Vec<Entry>, by_time: bool) {
    let keys = meta_keys(root, entries, by_time);
    let n = entries.len();
    let mut src = std::mem::take(entries);
    let mut pairs: Vec<(i128, Entry)> = Vec::with_capacity(n);
    for i in 0..n {
        pairs.push((keys[i], std::mem::replace(&mut src[i], dummy_entry())));
    }
    pairs.sort_unstable_by(|a, b| {
        a.1.depth
            .cmp(&b.1.depth)
            .then_with(|| b.0.cmp(&a.0))
            .then_with(|| a.1.basename().cmp(b.1.basename()))
    });
    *entries = pairs.into_iter().map(|(_, e)| e).collect();
}

/// eza --sort=ext: group each depth by extension, then name.
pub fn sort_by_ext(entries: &mut [Entry]) {
    let n = entries.len();
    let mut i = 0;
    while i < n {
        let d = entries[i].depth;
        let mut j = i + 1;
        while j < n && entries[j].depth == d {
            j += 1;
        }
        entries[i..j].sort_unstable_by(|a, b| {
            ext_of(&a.label)
                .cmp(ext_of(&b.label))
                .then_with(|| a.basename().cmp(b.basename()))
        });
        i = j;
    }
}

/// Apply eza-style ordering tweaks on top of the canonical (depth, name)
/// order: optionally keep directories first within each depth and/or reverse
/// each depth group. Deterministic, so on-disk cache reuse stays consistent.
pub fn reorder(entries: &mut [Entry], dirs_first: bool, reverse: bool) {
    if !dirs_first && !reverse {
        return;
    }
    let n = entries.len();
    let mut i = 0;
    while i < n {
        let d = entries[i].depth;
        let mut j = i + 1;
        while j < n && entries[j].depth == d {
            j += 1;
        }
        let g = &mut entries[i..j];
        if dirs_first {
            g.sort_unstable_by(
                |a, b| match (a.kind == FileKind::Dir, b.kind == FileKind::Dir) {
                    (true, false) => std::cmp::Ordering::Less,
                    (false, true) => std::cmp::Ordering::Greater,
                    _ => a.basename().cmp(b.basename()),
                },
            );
        }
        if reverse {
            g.reverse();
        }
        i = j;
    }
}

/// Sort one depth bucket by name (in place) via an index permutation.
fn sort_by_name(bucket: &mut Vec<Entry>) {
    let n = bucket.len();
    if n < 2 {
        return;
    }
    let mut order: Vec<u32> = (0..n as u32).collect();
    order.sort_unstable_by(|&a, &b| {
        basename(&bucket[a as usize].label).cmp(basename(&bucket[b as usize].label))
    });
    let mut src = std::mem::replace(bucket, Vec::with_capacity(n));
    for &i in &order {
        let empty = Entry {
            label: String::new(),
            rel_bytes: Vec::new(),
            kind: FileKind::File,
            depth: 0,
            name0: 0,
        };
        bucket.push(std::mem::replace(&mut src[i as usize], empty));
    }
    // src (now holding only empty placeholders) is dropped here.
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn opts(depth: usize, skip: Vec<String>, show_dots: bool) -> Options {
        Options {
            depth,
            skip_dirs: skip,
            follow_mounts: false,
            show_dots,
        }
    }

    #[test]
    fn depth_one_lists_children() {
        let dir = std::env::temp_dir().join("lusty_native_list_test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("a.txt"), b"x").unwrap();
        fs::write(dir.join("sub/b.txt"), b"y").unwrap();
        let entries = list(&dir, &opts(1, vec![], false));
        let names: Vec<&str> = entries.iter().map(|e| e.basename()).collect();
        assert!(names.contains(&"a.txt"));
        assert!(names.contains(&"sub"));
        assert!(!names.contains(&"b.txt"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn depth_two_includes_subdir_files() {
        let dir = std::env::temp_dir().join("lusty_native_depth2_test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("a.txt"), b"x").unwrap();
        fs::write(dir.join("sub/b.txt"), b"y").unwrap();
        let entries = list(&dir, &opts(2, vec![], false));
        let names: Vec<&str> = entries.iter().map(|e| e.basename()).collect();
        assert!(names.contains(&"b.txt"));
        // shallower first: a.txt (depth 1) before b.txt (depth 2)
        let a = entries
            .iter()
            .position(|e| e.basename() == "a.txt")
            .unwrap();
        let b = entries
            .iter()
            .position(|e| e.basename() == "b.txt")
            .unwrap();
        assert!(a < b);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn skip_dirs_visible_but_not_traversed() {
        let dir = std::env::temp_dir().join("lusty_native_skip_test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("pic")).unwrap();
        fs::write(dir.join("pic/x.txt"), b"x").unwrap();
        let entries = list(&dir, &opts(2, vec!["pic".to_string()], false));
        let names: Vec<&str> = entries.iter().map(|e| e.basename()).collect();
        assert!(names.contains(&"pic"), "skip dir stays visible");
        assert!(!names.contains(&"x.txt"), "skip dir contents not traversed");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dots_hidden_by_default() {
        let dir = std::env::temp_dir().join("lusty_native_dots_test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".hid")).unwrap();
        fs::write(dir.join(".hidden"), b"x").unwrap();
        // A marker inside the hidden dir proves the subtree is not walked:
        // without it the assertion below would pass vacuously.
        fs::write(dir.join(".hid/marker.txt"), b"x").unwrap();
        let entries = list(&dir, &opts(2, vec![], false));
        let names: Vec<&str> = entries.iter().map(|e| e.basename()).collect();
        assert!(!names.contains(&".hidden"));
        assert!(!names.contains(&".hid"));
        assert!(
            !names.contains(&"marker.txt"),
            "hidden dir contents are not traversed"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn labels_are_root_relative() {
        let dir = std::env::temp_dir().join("lusty_native_label_test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub/deep")).unwrap();
        fs::write(dir.join("sub/deep/foo.txt"), b"x").unwrap();
        let entries = list(&dir, &opts(3, vec![], false));
        let labels: Vec<&str> = entries.iter().map(|e| e.label.as_str()).collect();
        assert!(labels.contains(&"sub"));
        assert!(labels.contains(&"sub/deep"));
        assert!(labels.contains(&"sub/deep/foo.txt"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_utf8_name_keeps_a_usable_path() {
        use std::os::unix::ffi::OsStrExt;
        let dir = std::env::temp_dir().join("lusty_native_nonutf8_test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let raw = std::ffi::OsStr::from_bytes(b"caf\xe9.txt");
        let file = dir.join(raw);
        fs::write(&file, b"x").unwrap();

        let entries = list(&dir, &opts(1, vec![], false));
        let e = entries
            .iter()
            .find(|e| e.raw_basename() == &b"caf\xe9.txt"[..])
            .expect("non-UTF8 entry is listed");
        // The lossy label is only for display; `path()` must round-trip the
        // exact bytes so the file can be opened/stat'ed.
        assert_ne!(e.label.as_bytes(), b"caf\xe9.txt");
        assert_eq!(e.path(&dir), file);
        assert!(e.path(&dir).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn meta_sort_stats_non_utf8_names() {
        use std::os::unix::ffi::OsStrExt;
        let dir = std::env::temp_dir().join("lusty_native_meta_nonutf8_test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a-small.txt"), b"x").unwrap();
        fs::write(
            dir.join(std::ffi::OsStr::from_bytes(b"z\xe9-big.bin")),
            vec![0u8; 100],
        )
        .unwrap();

        let mut entries = list(&dir, &opts(1, vec![], false));
        sort_by_meta(&dir, &mut entries, false);
        assert_eq!(
            entries[0].raw_basename(),
            b"z\xe9-big.bin",
            "100-byte non-UTF8 file must outrank the 1-byte one, not stat as 0"
        );
        let line = meta_line(&entries[0].path(&dir), 4).expect("size field");
        assert_eq!(line.trim(), "100");
        let _ = fs::remove_dir_all(&dir);
    }

    extern "C" {
        fn tzset();
    }

    #[test]
    fn meta_line_renders_local_time() {
        // Regression: the long view rendered UTC time-of-day (mtime modulo a
        // day), 3 h behind eza on MSK. Force a fixed zone so the expectation
        // does not depend on the host TZ.
        let saved = std::env::var_os("TZ");
        std::env::set_var("TZ", "UTC-3"); // POSIX: 3 hours east of UTC
                                          // glibc caches the zone at process start; without this the expectation below is UTC.
        unsafe { tzset() };

        let dir = std::env::temp_dir().join("lusty_native_meta_tz_test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("f.txt");
        fs::write(&file, b"x").unwrap();
        // 2026-09-04 03:40 UTC -> 06:40 in UTC-3.
        let secs: i64 = 1_788_493_200;
        let ts = [
            libc::timespec {
                tv_sec: secs as libc::time_t,
                tv_nsec: 0,
            },
            libc::timespec {
                tv_sec: secs as libc::time_t,
                tv_nsec: 0,
            },
        ];
        let c = std::ffi::CString::new(file.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: valid C path and a two-element timespec array.
        assert_eq!(
            unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), ts.as_ptr(), 0) },
            0
        );

        let line = meta_line(&file, 8).expect("time field");

        match saved {
            Some(v) => std::env::set_var("TZ", v),
            None => std::env::remove_var("TZ"),
        }
        unsafe { tzset() };

        assert_eq!(line, "2026-09-04 06:40");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn meta_header_lines_up_with_every_mask() {
        let dir = std::env::temp_dir().join("lusty_native_meta_header_test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("f.txt");
        fs::write(&file, b"x").unwrap();

        for mask in 1u8..=15 {
            let header = meta_header(mask).expect("a header for a non-empty mask");
            let line = meta_line(&file, mask).expect("a row for a non-empty mask");
            assert_eq!(
                header.chars().count(),
                line.chars().count(),
                "mask {mask}: header {header:?} must match row {line:?}"
            );
        }
        assert_eq!(meta_header(0), None, "no columns, no header");
        let _ = fs::remove_dir_all(&dir);
    }
}
