//! `xtask kernel-rust TREE OUTDIR [LABEL]`: inventory the Rust code in a
//! Linux kernel source tree.
//!
//! Every `.rs` file is put in a group (a `kernel` crate module, a vendored
//! crate, or a driver/sample/tool directory), measured (lines, code lines,
//! `unsafe` and `bindings::` uses), tagged with its SPDX licence and its
//! MAINTAINERS entry, and scanned for the `kernel` crate modules it uses. The
//! result is a Markdown summary and a per-file TSV, for a person to review
//! when deciding what is worth porting to minimal_os.
//!
//! Everything here is heuristic text scanning, not a Rust parser: comments
//! and string literals are blanked before counting, `use` trees are followed
//! one level deep, and SPDX expressions are read conservatively.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

/// What a group of files is, as far as porting is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    /// A module of the `kernel` crate (`rust/kernel/`): safe wrappers over C.
    Abstraction,
    /// Crate-level glue in `rust/` (bindings, uapi, ffi, build_error, ...).
    Glue,
    /// `rust/macros`: proc macros that run on the build host.
    ProcMacro,
    /// A third-party crate vendored under `rust/` (syn, quote, pin-init, ...).
    Vendored,
    /// A driver under `drivers/`.
    Driver,
    /// Example code under `samples/`.
    Sample,
    /// A program that runs on the build host (`scripts/`, `tools/`, hostprogs).
    HostTool,
    /// Anything else (in-kernel tests and benchmarks in `lib/`, `mm/`, ...).
    Other,
}

impl Kind {
    /// A short name for tables.
    pub fn name(self) -> &'static str {
        match self {
            Kind::Abstraction => "kernel-crate",
            Kind::Glue => "glue",
            Kind::ProcMacro => "proc-macro",
            Kind::Vendored => "vendored",
            Kind::Driver => "driver",
            Kind::Sample => "sample",
            Kind::HostTool => "host-tool",
            Kind::Other => "other",
        }
    }
}

/// Crates vendored under `rust/` that are not kernel code.
const VENDORED: &[&str] = &["syn", "quote", "proc-macro2", "pin-init", "zerocopy", "zerocopy-derive"];

/// Licences that minimal_os (MIT) can take code under, with attribution.
const PERMISSIVE: &[&str] = &["MIT", "Apache-2.0", "BSD-2-Clause", "BSD-3-Clause", "ISC", "Zlib", "0BSD"];

/// The measurements of one source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileInfo {
    /// Path relative to the tree root, with `/` separators.
    pub path: String,
    /// The group the file belongs to (see [`group_of`]).
    pub group: String,
    /// What the group is.
    pub kind: Kind,
    /// Physical lines.
    pub lines: usize,
    /// Lines with code left after comments are removed.
    pub code_lines: usize,
    /// `unsafe` keywords in code.
    pub unsafe_count: usize,
    /// `bindings::` paths in code: direct use of the C API.
    pub bindings_refs: usize,
    /// The SPDX licence expression, or `none`.
    pub spdx: String,
    /// The most specific MAINTAINERS entry, or empty.
    pub maintainers: String,
    /// `kernel` crate modules this file uses.
    pub deps: BTreeSet<String>,
}

/// Blank out comments and the contents of string and char literals, keeping
/// line breaks, so that later scans only see code.
pub fn strip_comments(src: &str) -> String {
    let b: Vec<char> = src.chars().collect();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let next = b.get(i + 1).copied();
        i = if c == '/' && next == Some('/') {
            line_comment(&b, i, &mut out)
        } else if c == '/' && next == Some('*') {
            block_comment(&b, i, &mut out)
        } else if let Some(hashes) = raw_string_at(&b, i) {
            raw_string(&b, i, hashes, &mut out)
        } else if c == '"' {
            string_literal(&b, i, &mut out)
        } else if c == '\'' && is_char_literal(&b, i) {
            char_literal(&b, i, &mut out)
        } else {
            out.push(c);
            i + 1
        };
    }
    out
}

/// Push a blank for `c`: a line break stays one, anything else is a space.
fn blank(out: &mut String, c: char) {
    out.push(if c == '\n' { '\n' } else { ' ' });
}

/// A `//` comment at `b[i]`, blanked to the end of its line: where the scan
/// goes on.
fn line_comment(b: &[char], mut i: usize, out: &mut String) -> usize {
    while i < b.len() && b[i] != '\n' {
        blank(out, b[i]);
        i += 1;
    }
    i
}

/// A `/* */` comment at `b[i]`, nested ones included, blanked: where the
/// scan goes on.
fn block_comment(b: &[char], mut i: usize, out: &mut String) -> usize {
    let mut depth = 0usize;
    while i < b.len() {
        if b[i] == '/' && b.get(i + 1) == Some(&'*') {
            depth += 1;
            out.push_str("  ");
            i += 2;
        } else if b[i] == '*' && b.get(i + 1) == Some(&'/') {
            depth -= 1;
            out.push_str("  ");
            i += 2;
            if depth == 0 {
                break;
            }
        } else {
            blank(out, b[i]);
            i += 1;
        }
    }
    i
}

/// At `b[i]`, an `r` that opens a raw string (not the end of an identifier):
/// the number of `#` it has.
fn raw_string_at(b: &[char], i: usize) -> Option<usize> {
    let opens = b[i] == 'r' && matches!(b.get(i + 1), Some('"') | Some('#')) && !prev_is_ident(b, i);
    if opens { raw_string_hashes(b, i + 1) } else { None }
}

/// A raw string at `b[i]` with `hashes` hashes: `r`, the hashes and the
/// quotes are kept, the contents blanked. Where the scan goes on.
fn raw_string(b: &[char], mut i: usize, hashes: usize, out: &mut String) -> usize {
    let open = 2 + hashes;
    out.extend(&b[i..i + open]);
    i += open;
    while i < b.len() {
        if b[i] == '"' && (0..hashes).all(|k| b.get(i + 1 + k) == Some(&'#')) {
            out.extend(&b[i..i + 1 + hashes]);
            return i + 1 + hashes;
        }
        blank(out, b[i]);
        i += 1;
    }
    i
}

/// A `"` string at `b[i]`: the quotes are kept, the contents (escapes
/// included) blanked. Where the scan goes on.
fn string_literal(b: &[char], mut i: usize, out: &mut String) -> usize {
    out.push('"');
    i += 1;
    while i < b.len() && b[i] != '"' {
        if b[i] == '\\' && i + 1 < b.len() {
            blank(out, b[i]);
            i += 1;
        }
        blank(out, b[i]);
        i += 1;
    }
    if i < b.len() {
        out.push('"');
        i += 1;
    }
    i
}

/// A char literal at `b[i]`: the quotes are kept, the contents blanked.
/// Where the scan goes on.
fn char_literal(b: &[char], mut i: usize, out: &mut String) -> usize {
    out.push('\'');
    i += 1;
    while i < b.len() && b[i] != '\'' {
        if b[i] == '\\' {
            out.push(' ');
            i += 1;
        }
        if i < b.len() {
            blank(out, b[i]);
            i += 1;
        }
    }
    if i < b.len() {
        out.push('\'');
        i += 1;
    }
    i
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn prev_is_ident(b: &[char], i: usize) -> bool {
    i > 0 && is_ident(b[i - 1])
}

/// At `b[i]` (just after `r`), `#*"` opens a raw string: the number of `#`.
fn raw_string_hashes(b: &[char], i: usize) -> Option<usize> {
    let n = b[i..].iter().take_while(|&&c| c == '#').count();
    (b.get(i + n) == Some(&'"')).then_some(n)
}

/// A `'` at `b[i]` opens a char literal (`'a'`, `'\n'`), not a lifetime.
fn is_char_literal(b: &[char], i: usize) -> bool {
    match b.get(i + 1) {
        Some('\\') => true,
        Some(_) => b.get(i + 2) == Some(&'\''),
        None => false,
    }
}

/// Positions of `word` in `code` that stand alone (no identifier character
/// on either side).
fn word_positions<'a>(code: &'a str, word: &'a str) -> impl Iterator<Item = usize> + 'a {
    code.match_indices(word).map(|(p, _)| p).filter(move |&p| {
        let before = code[..p].chars().next_back();
        let after = code[p + word.len()..].chars().next();
        !before.is_some_and(is_ident) && !after.is_some_and(is_ident)
    })
}

/// Count stand-alone uses of `word`.
pub fn count_word(code: &str, word: &str) -> usize {
    word_positions(code, word).count()
}

/// Count `bindings::` paths (as `bindings::x` or `kernel::bindings::x`).
pub fn count_bindings(code: &str) -> usize {
    code.match_indices("bindings::").filter(|&(p, _)| !code[..p].chars().next_back().is_some_and(is_ident)).count()
}

/// The modules named right after each `root::` in `code`: `kernel::sync::Arc`
/// gives `sync`, and `kernel::{prelude::*, c_str}` gives `prelude` and `c_str`.
pub fn crate_uses(code: &str, root: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let pat = format!("{root}::");
    for p in word_positions(code, root) {
        let rest = &code[p..];
        let Some(rest) = rest.strip_prefix(&pat) else { continue };
        let rest = rest.trim_start();
        if let Some(list) = rest.strip_prefix('{') {
            // Split the top level of the brace list on commas.
            let mut depth = 0usize;
            let mut item = String::new();
            for c in list.chars() {
                match c {
                    '{' => depth += 1,
                    '}' if depth == 0 => break,
                    '}' => depth -= 1,
                    ',' if depth == 0 => {
                        push_ident(&mut found, &item);
                        item.clear();
                        continue;
                    }
                    _ => {}
                }
                item.push(c);
            }
            push_ident(&mut found, &item);
        } else {
            push_ident(&mut found, rest);
        }
    }
    found
}

/// Record the identifier `s` starts with, if any (but not `self`).
fn push_ident(found: &mut BTreeSet<String>, s: &str) {
    let id: String = s.trim_start().chars().take_while(|&c| is_ident(c)).collect();
    if !id.is_empty() && id != "self" && !id.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        found.insert(id);
    }
}

/// The SPDX licence expression of a file, from its first lines.
pub fn spdx_of(src: &str) -> String {
    for line in src.lines().take(5) {
        if let Some((_, rest)) = line.split_once("SPDX-License-Identifier:") {
            return rest.trim().trim_end_matches("*/").trim().to_string();
        }
    }
    "none".to_string()
}

/// How a file's SPDX expression stands for a permissively licensed project
/// such as minimal_os (MIT).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Licence {
    /// Every alternative is a permissive licence (`MIT`, `Apache-2.0 OR MIT`).
    Permissive,
    /// A permissive licence is one alternative and a copyleft one another
    /// (`GPL-2.0 OR MIT`): usable under the permissive choice.
    Dual,
    /// No permissive alternative (`GPL-2.0`), or no SPDX line at all.
    Restricted,
}

impl Licence {
    /// A short name for tables.
    pub fn name(self) -> &'static str {
        match self {
            Licence::Permissive => "permissive",
            Licence::Dual => "dual",
            Licence::Restricted => "restricted",
        }
    }
}

/// Classify an SPDX expression. It is split into its `OR` alternatives; an
/// alternative counts as permissive only if it is a single permissive
/// licence, so any `AND` or `WITH` makes it not permissive. This is a
/// screen, not legal advice.
pub fn licence_class(spdx: &str) -> Licence {
    let norm = spdx.replace(['(', ')'], " ");
    let alternatives: Vec<&str> = norm.split(" OR ").flat_map(|s| s.split(" or ")).collect();
    let permissive = |alt: &&&str| {
        let toks: Vec<&str> = alt.split_whitespace().collect();
        toks.len() == 1 && PERMISSIVE.contains(&toks[0])
    };
    match alternatives.iter().filter(permissive).count() {
        0 => Licence::Restricted,
        n if n == alternatives.len() => Licence::Permissive,
        _ => Licence::Dual,
    }
}

/// Whether minimal_os (MIT) could take code under this SPDX expression:
/// [`Licence::Permissive`] or [`Licence::Dual`].
pub fn permits_mit_reuse(spdx: &str) -> bool {
    licence_class(spdx) != Licence::Restricted
}

/// Which files a report covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Filter {
    /// Only files with a permissive or dual licence (the default).
    Permissive,
    /// Every `.rs` file.
    All,
}

/// The group and kind of a file, given its path relative to the tree root and
/// a test for whether a relative path exists in the tree.
///
/// `rust/kernel/x.rs` and `rust/kernel/x/...` are the `kernel` crate module
/// `rust/kernel/x`; vendored crates and `rust/macros` are one group each.
/// Elsewhere a file belongs to its directory, and a directory folds into its
/// parent when it is a Rust submodule of it (the parent holds `dir.rs`, or
/// the directory holds `mod.rs`).
pub fn group_of(path: &str, exists: &dyn Fn(&str) -> bool) -> (String, Kind) {
    let parts: Vec<&str> = path.split('/').collect();
    if parts[0] == "rust" {
        return match parts.as_slice() {
            ["rust", "kernel", m, ..] => (format!("rust/kernel/{}", m.trim_end_matches(".rs")), Kind::Abstraction),
            ["rust", "macros", ..] => ("rust/macros".into(), Kind::ProcMacro),
            ["rust", c, _, ..] if VENDORED.contains(c) => (format!("rust/{c}"), Kind::Vendored),
            _ => ("rust (crate glue)".into(), Kind::Glue),
        };
    }
    let kind = match parts[0] {
        "drivers" => Kind::Driver,
        "samples" if parts.contains(&"hostprogs") => Kind::HostTool,
        "samples" => Kind::Sample,
        "scripts" | "tools" => Kind::HostTool,
        _ => Kind::Other,
    };
    let mut dir: Vec<&str> = parts[..parts.len() - 1].to_vec();
    while dir.len() > 2 {
        let name = dir[dir.len() - 1];
        let parent = dir[..dir.len() - 1].join("/");
        let here = dir.join("/");
        if exists(&format!("{parent}/{name}.rs")) || exists(&format!("{here}/mod.rs")) {
            dir.pop();
        } else {
            break;
        }
    }
    let group = if dir.is_empty() { ".".to_string() } else { dir.join("/") };
    (group, kind)
}

/// One MAINTAINERS entry: its name and its file patterns.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The section title.
    pub name: String,
    /// `F:` patterns.
    pub files: Vec<String>,
    /// `X:` patterns (excluded).
    pub excludes: Vec<String>,
}

/// Parse the entries of a MAINTAINERS file (sections after the preamble).
pub fn parse_maintainers(text: &str) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut cur: Option<Entry> = None;
    for line in text.lines() {
        let field = line.split_once(':').filter(|(k, _)| k.len() == 1 && k.chars().all(|c| c.is_ascii_uppercase()));
        match field {
            Some((k, v)) if cur.is_some() => {
                let e = cur.as_mut().unwrap();
                let v = v.trim().to_string();
                match k {
                    "F" => e.files.push(v),
                    "X" => e.excludes.push(v),
                    _ => {}
                }
            }
            _ if line.trim().is_empty() => entries.extend(cur.take()),
            None if !line.starts_with(char::is_whitespace) => {
                entries.extend(cur.take());
                cur = Some(Entry { name: line.trim().to_string(), ..Entry::default() });
            }
            _ => {}
        }
    }
    entries.extend(cur);
    entries.retain(|e| !e.files.is_empty() && e.name != "THE REST");
    entries
}

/// `get_maintainer.pl` matching: `dir/` covers everything below `dir`, a
/// glob's `*` and `?` stop at `/`, and a plain path covers that file or
/// everything below it as a directory.
pub fn pattern_matches(pat: &str, path: &str) -> bool {
    if pat.contains(['*', '?']) {
        let (glob, dir) = match pat.strip_suffix('/') {
            Some(g) => (g, true),
            None => (pat, false),
        };
        let depth = glob.matches('/').count() + 1;
        let segs: Vec<&str> = path.split('/').collect();
        if segs.len() < depth || (!dir && segs.len() != depth) || (dir && segs.len() == depth) {
            return false;
        }
        glob_match(glob, &segs[..depth].join("/"))
    } else if let Some(d) = pat.strip_suffix('/') {
        path.starts_with(d) && path[d.len()..].starts_with('/')
    } else {
        path == pat || (path.starts_with(pat) && path[pat.len()..].starts_with('/'))
    }
}

/// Shell-style glob over one path where `*` and `?` never match `/`.
fn glob_match(glob: &str, s: &str) -> bool {
    let g: Vec<char> = glob.chars().collect();
    let t: Vec<char> = s.chars().collect();
    let (mut gi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if gi < g.len() && (g[gi] == t[ti] || (g[gi] == '?' && t[ti] != '/')) {
            gi += 1;
            ti += 1;
        } else if gi < g.len() && g[gi] == '*' {
            star = Some((gi, ti));
            gi += 1;
        } else if let Some((sg, st)) = star.filter(|&(_, st)| t[st] != '/') {
            gi = sg + 1;
            ti = st + 1;
            star = Some((sg, st + 1));
        } else {
            return false;
        }
    }
    g[gi..].iter().all(|&c| c == '*')
}

/// The name of the MAINTAINERS entry with the most specific pattern that
/// covers `path` (deepest, then longest), or an empty string.
pub fn maintainer_of(entries: &[Entry], path: &str) -> String {
    let mut best: Option<((usize, usize), &str)> = None;
    for e in entries {
        if e.excludes.iter().any(|x| pattern_matches(x, path)) {
            continue;
        }
        for f in e.files.iter().filter(|f| pattern_matches(f, path)) {
            let score = (f.trim_end_matches('/').matches('/').count(), f.len());
            if best.is_none_or(|(s, _)| score > s) {
                best = Some((score, &e.name));
            }
        }
    }
    best.map(|(_, n)| n.to_string()).unwrap_or_default()
}

/// Measure one file. `exists` answers for other relative paths in the tree.
pub fn analyze(path: &str, src: &str, entries: &[Entry], exists: &dyn Fn(&str) -> bool) -> FileInfo {
    let code = strip_comments(src);
    let (group, kind) = group_of(path, exists);
    let mut deps = crate_uses(&code, "kernel");
    if kind == Kind::Abstraction {
        deps.extend(crate_uses(&code, "crate"));
        if let Some(own) = group.strip_prefix("rust/kernel/") {
            deps.remove(own);
        }
    }
    FileInfo {
        path: path.to_string(),
        group,
        kind,
        lines: src.lines().count(),
        code_lines: code.lines().filter(|l| !l.trim().is_empty()).count(),
        unsafe_count: count_word(&code, "unsafe"),
        bindings_refs: count_bindings(&code),
        spdx: spdx_of(src),
        maintainers: maintainer_of(entries, path),
        deps,
    }
}

/// Every `.rs` file under `root`, as sorted relative paths (`.git` skipped).
pub fn rust_files(root: &Path) -> std::io::Result<Vec<String>> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for ent in std::fs::read_dir(&dir)? {
            let ent = ent?;
            let p = ent.path();
            let ty = ent.file_type()?;
            if ty.is_dir() && ent.file_name() != ".git" {
                stack.push(p);
            } else if ty.is_file() && p.extension().is_some_and(|e| e == "rs") {
                let rel = p.strip_prefix(root).unwrap_or(&p);
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Totals for one group.
#[derive(Debug, Default)]
struct Group {
    kind: Option<Kind>,
    files: usize,
    lines: usize,
    code_lines: usize,
    unsafe_count: usize,
    bindings_refs: usize,
    licences: BTreeSet<String>,
    maintainers: BTreeMap<String, usize>,
    deps: BTreeMap<String, usize>,
}

fn md_cell(s: &str) -> String {
    s.replace('|', "\\|")
}

/// The Markdown summary. `helper_lines` gives, for a `kernel` module name,
/// the line count of its C helper (`rust/helpers/NAME.c`), if any.
pub fn render_markdown(label: &str, files: &[FileInfo], filter: Filter, helper_lines: &dyn Fn(&str) -> Option<usize>) -> String {
    let mut groups: BTreeMap<&str, Group> = BTreeMap::new();
    for f in files {
        let g = groups.entry(&f.group).or_default();
        g.kind = Some(f.kind);
        g.files += 1;
        g.lines += f.lines;
        g.code_lines += f.code_lines;
        g.unsafe_count += f.unsafe_count;
        g.bindings_refs += f.bindings_refs;
        g.licences.insert(f.spdx.clone());
        if !f.maintainers.is_empty() {
            *g.maintainers.entry(f.maintainers.clone()).or_default() += 1;
        }
        for d in &f.deps {
            *g.deps.entry(d.clone()).or_default() += 1;
        }
    }
    // Which groups use each `kernel` module.
    let mut used_by: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
    for (name, g) in &groups {
        for d in g.deps.keys() {
            used_by.entry(format!("rust/kernel/{d}")).or_default().insert(name);
        }
    }

    let mut s = String::new();
    let total_lines: usize = files.iter().map(|f| f.lines).sum();
    let total_code: usize = files.iter().map(|f| f.code_lines).sum();
    let _ = writeln!(s, "# Rust in the Linux kernel: {label}\n");
    let scope = match filter {
        Filter::Permissive => "Only files whose SPDX header offers a permissive licence are listed (run with `--all` for every file)",
        Filter::All => "Every `.rs` file is listed",
    };
    let _ =
        writeln!(s, "Generated by `cargo run -p xtask -- kernel-rust`. {scope}: {} files, {} lines, {} code lines.\n", files.len(), total_lines, total_code);
    let _ = writeln!(
        s,
        "Columns: *code* is lines left after comments are removed; *unsafe* counts the keyword in code; \
*bindings* counts `bindings::` paths (direct calls into the C API); *C helper* is the line count of \
`rust/helpers/<module>.c`; *used by* counts the other groups that import the module; *kernel deps* are \
the `kernel` crate modules the group imports, with how many of its files import each.\n"
    );

    let _ = writeln!(s, "## By kind\n\n| kind | groups | files | code lines | unsafe | bindings |\n|---|---:|---:|---:|---:|---:|");
    let mut kinds: BTreeMap<Kind, (usize, usize, usize, usize, usize)> = BTreeMap::new();
    for g in groups.values() {
        let k = kinds.entry(g.kind.unwrap_or(Kind::Other)).or_default();
        k.0 += 1;
        k.1 += g.files;
        k.2 += g.code_lines;
        k.3 += g.unsafe_count;
        k.4 += g.bindings_refs;
    }
    for (k, v) in &kinds {
        let _ = writeln!(s, "| {} | {} | {} | {} | {} | {} |", k.name(), v.0, v.1, v.2, v.3, v.4);
    }

    let _ = writeln!(
        s,
        "\n## By group\n\n| group | kind | files | code | unsafe | bindings | C helper | used by | licence | MAINTAINERS | kernel deps |\n|---|---|---:|---:|---:|---:|---:|---:|---|---|---|"
    );
    let mut order: Vec<(&&str, &Group)> = groups.iter().collect();
    order.sort_by_key(|(name, g)| (g.kind, **name));
    for (name, g) in order {
        let helper = name.strip_prefix("rust/kernel/").and_then(helper_lines).map(|n| n.to_string()).unwrap_or_default();
        let users = used_by.get(*name).map(|u| u.iter().filter(|&&u| u != *name).count()).unwrap_or(0);
        let mut deps: Vec<(&String, &usize)> = g.deps.iter().collect();
        deps.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
        let deps: Vec<String> = deps.iter().map(|(d, n)| format!("{d}({n})")).collect();
        let maint: Vec<&str> = g.maintainers.keys().map(String::as_str).collect();
        let lic: Vec<&str> = g.licences.iter().map(String::as_str).collect();
        let _ = writeln!(
            s,
            "| `{}` | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            name,
            g.kind.unwrap_or(Kind::Other).name(),
            g.files,
            g.code_lines,
            g.unsafe_count,
            g.bindings_refs,
            helper,
            users,
            md_cell(&lic.join("; ")),
            md_cell(&maint.join("; ")),
            deps.join(" ")
        );
    }

    let _ = writeln!(s, "\n## Licences\n\n| SPDX | files | class |\n|---|---:|---|");
    let mut lic: BTreeMap<&str, usize> = BTreeMap::new();
    for f in files {
        *lic.entry(&f.spdx).or_default() += 1;
    }
    for (l, n) in &lic {
        let _ = writeln!(s, "| {} | {} | {} |", md_cell(l), n, licence_class(l).name());
    }
    let sections = [
        (Licence::Permissive, "Permissive files", "Every alternative in the SPDX header is a permissive licence."),
        (
            Licence::Dual,
            "Dual-licensed files",
            "A permissive licence is one choice and the GPL another; minimal_os would take them under the permissive choice.",
        ),
    ];
    for (class, title, about) in sections {
        let _ = writeln!(s, "\n## {title}\n\n{about}\n");
        let mut any = false;
        for f in files.iter().filter(|f| licence_class(&f.spdx) == class) {
            any = true;
            let _ = writeln!(s, "- `{}` ({}, {} code lines, {} unsafe)", f.path, md_cell(&f.spdx), f.code_lines, f.unsafe_count);
        }
        if !any {
            let _ = writeln!(s, "- none");
        }
    }
    s
}

/// The per-file TSV, with a header row.
pub fn render_tsv(files: &[FileInfo]) -> String {
    let mut s = String::from("path\tgroup\tkind\tlines\tcode_lines\tunsafe\tbindings\tspdx\tlicence_class\tmaintainers\tkernel_deps\n");
    let clean = |t: &str| t.replace(['\t', '\n'], " ");
    for f in files {
        let deps: Vec<&str> = f.deps.iter().map(String::as_str).collect();
        let _ = writeln!(
            s,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            clean(&f.path),
            clean(&f.group),
            f.kind.name(),
            f.lines,
            f.code_lines,
            f.unsafe_count,
            f.bindings_refs,
            clean(&f.spdx),
            licence_class(&f.spdx).name(),
            clean(&f.maintainers),
            deps.join(",")
        );
    }
    s
}

/// Inventory the tree at `root` and write `inventory.md` and `inventory.tsv`
/// to `out`, covering the files `filter` selects. Returns how many files the
/// report lists.
pub fn run(root: &Path, out: &Path, label: &str, filter: Filter) -> Result<usize, String> {
    let err = |p: &Path, e: std::io::Error| format!("{}: {e}", p.display());
    let paths = rust_files(root).map_err(|e| err(root, e))?;
    if paths.is_empty() {
        return Err(format!("{}: no .rs files (is this a kernel tree?)", root.display()));
    }
    let maint_path = root.join("MAINTAINERS");
    let entries = std::fs::read_to_string(&maint_path).map(|t| parse_maintainers(&t)).unwrap_or_default();
    let exists = |rel: &str| root.join(rel).is_file();
    let mut files = Vec::with_capacity(paths.len());
    for p in &paths {
        let full = root.join(p);
        let bytes = std::fs::read(&full).map_err(|e| err(&full, e))?;
        files.push(analyze(p, &String::from_utf8_lossy(&bytes), &entries, &exists));
    }
    if filter == Filter::Permissive {
        files.retain(|f| permits_mit_reuse(&f.spdx));
    }
    let helper_lines = |m: &str| std::fs::read_to_string(root.join(format!("rust/helpers/{m}.c"))).ok().map(|t| t.lines().count());
    std::fs::create_dir_all(out).map_err(|e| err(out, e))?;
    let md = out.join("inventory.md");
    std::fs::write(&md, render_markdown(label, &files, filter, &helper_lines)).map_err(|e| err(&md, e))?;
    let tsv = out.join("inventory.tsv");
    std::fs::write(&tsv, render_tsv(&files)).map_err(|e| err(&tsv, e))?;
    Ok(files.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comments_and_literals_are_blanked_but_lines_kept() {
        let src = "let a = 1; // unsafe here\n/* outer /* inner */ unsafe */ let b = \"kernel::x // no\";\nlet c = '\"'; let d = '\\''; fn f<'a>(x: &'a u8) {}\nlet r = r#\"unsafe \"q\" \"#; unsafe {}\n";
        let out = strip_comments(src);
        assert_eq!(out.lines().count(), src.lines().count());
        assert_eq!(count_word(&out, "unsafe"), 1);
        assert!(!out.contains("kernel::x"));
        assert!(out.contains("fn f<'a>(x: &'a u8) {}"));
        assert!(out.contains("let b = \""));
        // An unterminated literal or comment does not panic.
        let _ = strip_comments("let s = \"open");
        let _ = strip_comments("/* open");
        let _ = strip_comments("let c = 'x");
        let _ = strip_comments("x'");
        let _ = strip_comments("let c = '\\");
        assert_eq!(strip_comments("br\"a\""), "br\" \"");
        assert_eq!(strip_comments("r#\"x\"#"), "r#\" \"#");
        let _ = strip_comments("r\"open");
    }

    #[test]
    fn words_bindings_and_crate_uses_are_found() {
        assert_eq!(count_word("unsafe { x } unsafe_fn() my_unsafe unsafe", "unsafe"), 2);
        assert_eq!(count_bindings("bindings::a(); kernel::bindings::b; mybindings::c"), 2);
        let code = "use kernel::{prelude::*, sync::{Arc, Mutex}, self, c_str};\nuse kernel::device::Device; my_kernel::nope; kernel :: spaced; kernel::{1bad}";
        let got: Vec<String> = crate_uses(code, "kernel").into_iter().collect();
        assert_eq!(got, ["c_str", "device", "prelude", "sync"]);
    }

    #[test]
    fn spdx_lines_are_read_and_screened() {
        assert_eq!(spdx_of("// SPDX-License-Identifier: GPL-2.0\n"), "GPL-2.0");
        assert_eq!(spdx_of("/* SPDX-License-Identifier: Apache-2.0 OR MIT */\n"), "Apache-2.0 OR MIT");
        assert_eq!(spdx_of("fn main() {}\n"), "none");
        assert!(permits_mit_reuse("Apache-2.0 OR MIT"));
        assert!(permits_mit_reuse("GPL-2.0 or MIT"));
        assert!(permits_mit_reuse("(BSD-2-Clause OR Apache-2.0) OR MIT"));
        assert!(permits_mit_reuse("((GPL-2.0 WITH Linux-syscall-note) OR BSD-3-Clause)"));
        assert!(permits_mit_reuse("MIT"));
        assert!(!permits_mit_reuse("GPL-2.0"));
        assert!(!permits_mit_reuse("GPL-2.0-only"));
        assert!(!permits_mit_reuse("GPL-2.0 AND MIT"));
        assert!(!permits_mit_reuse("none"));
        assert_eq!(licence_class("Apache-2.0 OR MIT"), Licence::Permissive);
        assert_eq!(licence_class("(BSD-2-Clause OR Apache-2.0) OR MIT"), Licence::Permissive);
        assert_eq!(licence_class("MIT"), Licence::Permissive);
        assert_eq!(licence_class("GPL-2.0 OR MIT"), Licence::Dual);
        assert_eq!(licence_class("((GPL-2.0 WITH Linux-syscall-note) OR BSD-3-Clause)"), Licence::Dual);
        assert_eq!(licence_class("GPL-2.0"), Licence::Restricted);
        assert_eq!(Licence::Permissive.name(), "permissive");
    }

    #[test]
    fn files_are_grouped_by_module_and_directory() {
        let tree = ["drivers/gpu/nova-core/falcon.rs", "drivers/gpu/nova-core/falcon/hal.rs", "drivers/x/y/sub/mod.rs"];
        let exists = |p: &str| tree.contains(&p);
        let g = |p: &str| group_of(p, &exists);
        assert_eq!(g("rust/kernel/sync.rs"), ("rust/kernel/sync".into(), Kind::Abstraction));
        assert_eq!(g("rust/kernel/sync/arc.rs"), ("rust/kernel/sync".into(), Kind::Abstraction));
        assert_eq!(g("rust/macros/lib.rs"), ("rust/macros".into(), Kind::ProcMacro));
        assert_eq!(g("rust/pin-init/src/lib.rs"), ("rust/pin-init".into(), Kind::Vendored));
        assert_eq!(g("rust/ffi.rs"), ("rust (crate glue)".into(), Kind::Glue));
        assert_eq!(g("rust/uapi/lib.rs"), ("rust (crate glue)".into(), Kind::Glue));
        assert_eq!(g("drivers/gpu/nova-core/falcon/hal/ga102.rs"), ("drivers/gpu/nova-core".into(), Kind::Driver));
        assert_eq!(g("drivers/gpu/drm/nova/driver.rs"), ("drivers/gpu/drm/nova".into(), Kind::Driver));
        assert_eq!(g("drivers/x/y/sub/mod.rs"), ("drivers/x/y".into(), Kind::Driver));
        assert_eq!(g("samples/rust/rust_minimal.rs"), ("samples/rust".into(), Kind::Sample));
        assert_eq!(g("samples/rust/hostprogs/a.rs"), ("samples/rust/hostprogs".into(), Kind::HostTool));
        assert_eq!(g("scripts/generate_rust_target.rs"), ("scripts".into(), Kind::HostTool));
        assert_eq!(g("lib/find_bit_benchmark_rust.rs"), ("lib".into(), Kind::Other));
        assert_eq!(g("top.rs"), (".".into(), Kind::Other));
    }

    const MAINTAINERS: &str = "\
Descriptions of section entries and preferred order
	F: *Files* and directories wildcard patterns.

3C59X NETWORK DRIVER
M:	Someone <a@b>
F:	drivers/net/3c59x.c

RUST
M:	Miguel
F:	rust/
X:	rust/kernel/excluded.rs

RUST [SYNC]
F:	rust/kernel/sync.rs
F:	rust/kernel/sync/

NOVA
F:	drivers/gpu/nova-core/
F:	drivers/gpu/drm/nova/*.rs
F:	samples/rust/rust_dma*
THE REST
F:	*
F:	*/
";

    #[test]
    fn maintainers_entries_parse_and_match_most_specific() {
        let e = parse_maintainers(MAINTAINERS);
        let names: Vec<&str> = e.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["3C59X NETWORK DRIVER", "RUST", "RUST [SYNC]", "NOVA"]);
        assert_eq!(e[1].excludes, ["rust/kernel/excluded.rs"]);
        assert_eq!(maintainer_of(&e, "rust/kernel/sync/arc.rs"), "RUST [SYNC]");
        assert_eq!(maintainer_of(&e, "rust/kernel/sync.rs"), "RUST [SYNC]");
        assert_eq!(maintainer_of(&e, "rust/kernel/str.rs"), "RUST");
        assert_eq!(maintainer_of(&e, "rust/kernel/excluded.rs"), "");
        assert_eq!(maintainer_of(&e, "drivers/gpu/nova-core/a/b.rs"), "NOVA");
        assert_eq!(maintainer_of(&e, "drivers/gpu/drm/nova/file.rs"), "NOVA");
        assert_eq!(maintainer_of(&e, "drivers/gpu/drm/nova/sub/file.rs"), "");
        assert_eq!(maintainer_of(&e, "samples/rust/rust_dma.rs"), "NOVA");
        assert_eq!(maintainer_of(&e, "lib/x.rs"), "");
    }

    #[test]
    fn patterns_follow_get_maintainer_rules() {
        assert!(pattern_matches("rust/", "rust/a/b.rs"));
        assert!(!pattern_matches("rust/", "rustc/a.rs"));
        assert!(pattern_matches("rust/kernel", "rust/kernel/a.rs"));
        assert!(pattern_matches("rust/kernel.rs", "rust/kernel.rs"));
        assert!(!pattern_matches("rust/kernel", "rust/kernelx.rs"));
        assert!(pattern_matches("drivers/*/x?.rs", "drivers/net/x1.rs"));
        assert!(!pattern_matches("drivers/*/x?.rs", "drivers/net/sub/x1.rs"));
        assert!(pattern_matches("drivers/*/", "drivers/net/sub/x1.rs"));
        assert!(!pattern_matches("drivers/*/", "drivers/net"));
        assert!(!pattern_matches("a/*/b", "a"));
        assert!(glob_match("a*c", "abbc"));
        assert!(glob_match("a**", "a"));
        assert!(!glob_match("a*c", "ab/c"));
        assert!(!glob_match("a?c", "a/c"));
        assert!(!glob_match("abc", "abd"));
    }

    fn sample_files() -> Vec<FileInfo> {
        let e = parse_maintainers(MAINTAINERS);
        let none = |_: &str| false;
        vec![
            analyze(
                "rust/kernel/sync.rs",
                "// SPDX-License-Identifier: GPL-2.0\n//! doc kernel::fake\nuse crate::{types::Opaque, sync::lock};\nunsafe { bindings::spin_lock(x) }\n\n",
                &e,
                &none,
            ),
            analyze(
                "drivers/gpu/nova-core/gpu.rs",
                "// SPDX-License-Identifier: GPL-2.0 or MIT\nuse kernel::{sync::Arc, pci};\nuse kernel::pci::Device;\n",
                &e,
                &none,
            ),
            analyze("rust/pin-init/src/lib.rs", "// SPDX-License-Identifier: Apache-2.0 OR MIT\nunsafe fn x() {}\n", &e, &none),
            analyze("rust/kernel/pci.rs", "fn probe() {}\n", &e, &none),
        ]
    }

    #[test]
    fn files_are_measured() {
        let f = sample_files();
        assert_eq!(f[0].lines, 5);
        assert_eq!(f[0].code_lines, 2);
        assert_eq!(f[0].unsafe_count, 1);
        assert_eq!(f[0].bindings_refs, 1);
        assert_eq!(f[0].maintainers, "RUST [SYNC]");
        assert_eq!(f[0].deps.iter().map(String::as_str).collect::<Vec<_>>(), ["types"]);
        assert_eq!(f[1].deps.iter().map(String::as_str).collect::<Vec<_>>(), ["pci", "sync"]);
        assert_eq!(f[1].maintainers, "NOVA");
        assert_eq!(f[3].spdx, "none");
    }

    #[test]
    fn reports_summarise_groups_and_licences() {
        let f = sample_files();
        let md = render_markdown("test", &f, Filter::All, &|m: &str| (m == "sync").then_some(42));
        assert!(md.contains("Every `.rs` file is listed: 4 files"));
        assert!(md.starts_with("# Rust in the Linux kernel: test\n"));
        assert!(md.contains("| `rust/kernel/sync` | kernel-crate | 1 | 2 | 1 | 1 | 42 | 1 | GPL-2.0 | RUST [SYNC] | types(1) |"));
        assert!(md.contains("| `drivers/gpu/nova-core` | driver | 1 |"));
        assert!(md.contains("pci(1) sync(1)"));
        assert!(md.contains("| `rust/kernel/pci` | kernel-crate | 1 | 1 | 0 | 0 |  | 1 | none | RUST |  |"));
        assert!(md.contains("| GPL-2.0 or MIT | 1 | dual |"));
        assert!(md.contains("| GPL-2.0 | 1 | restricted |"));
        let (perm, dual) = md.split_once("## Dual-licensed files").unwrap();
        assert!(perm.contains("- `rust/pin-init/src/lib.rs` (Apache-2.0 OR MIT, 1 code lines, 1 unsafe)"));
        assert!(dual.contains("- `drivers/gpu/nova-core/gpu.rs` (GPL-2.0 or MIT, 2 code lines, 0 unsafe)"));
        assert!(!md.contains("- `rust/kernel/sync.rs`"));
        let only_gpl = render_markdown("gpl", &f[..1], Filter::Permissive, &|_: &str| None);
        assert!(only_gpl.contains("Only files whose SPDX header offers a permissive licence"));
        assert_eq!(only_gpl.matches("- none").count(), 2);
        let tsv = render_tsv(&f);
        assert_eq!(tsv.lines().count(), 5);
        assert!(tsv.contains("drivers/gpu/nova-core/gpu.rs\tdrivers/gpu/nova-core\tdriver\t3\t2\t0\t0\tGPL-2.0 or MIT\tdual\tNOVA\tpci,sync\n"));
        assert_eq!(md_cell("a|b"), "a\\|b");
        assert_eq!(Kind::Glue.name(), "glue");
        assert_eq!(Kind::Other.name(), "other");
    }

    #[test]
    fn trees_on_disk_are_inventoried() {
        let root = std::env::temp_dir().join(format!("mos-kernel-rust-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["rust/kernel/sync", "rust/helpers", "drivers/net/phy", ".git"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("MAINTAINERS"), MAINTAINERS).unwrap();
        std::fs::write(root.join("rust/kernel/sync.rs"), "// SPDX-License-Identifier: GPL-2.0\nmod arc;\n").unwrap();
        std::fs::write(root.join("rust/kernel/sync/arc.rs"), "use crate::alloc::Box;\nunsafe impl Send for X {}\n").unwrap();
        std::fs::write(root.join("rust/helpers/sync.c"), "int a;\nint b;\n").unwrap();
        std::fs::write(root.join("drivers/net/phy/qt.rs"), "use kernel::net::phy;\n").unwrap();
        std::fs::write(root.join("drivers/net/phy/qt.c"), "int x;\n").unwrap();
        std::fs::write(root.join(".git/ignored.rs"), "x").unwrap();
        let out = root.join("out");
        assert_eq!(run(&root, &out, "unit", Filter::All).unwrap(), 3);
        let md = std::fs::read_to_string(out.join("inventory.md")).unwrap();
        assert!(md.contains("| `rust/kernel/sync` | kernel-crate | 2 | 3 | 1 | 0 | 2 |"));
        let tsv = std::fs::read_to_string(out.join("inventory.tsv")).unwrap();
        assert!(tsv.contains("drivers/net/phy/qt.rs\tdrivers/net/phy\tdriver"));
        assert!(!tsv.contains("ignored"));
        // By default only permissively licensed files are listed.
        std::fs::write(
            root.join("drivers/net/phy/mit.rs"),
            "// SPDX-License-Identifier: MIT
fn f() {}
",
        )
        .unwrap();
        assert_eq!(run(&root, &out, "unit", Filter::Permissive).unwrap(), 1);
        let tsv = std::fs::read_to_string(out.join("inventory.tsv")).unwrap();
        assert_eq!(tsv.lines().count(), 2);
        assert!(tsv.contains("drivers/net/phy/mit.rs\t"));

        let empty = root.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(run(&empty, &out, "x", Filter::All).unwrap_err().contains("no .rs files"));
        assert!(run(&root.join("missing"), &out, "x", Filter::All).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
