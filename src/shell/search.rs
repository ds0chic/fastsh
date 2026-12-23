use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Read, Write};
#[cfg(windows)]
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use aho_corasick::AhoCorasick;
use deno_task_shell::{ExecuteResult, ShellCommand, ShellCommandContext};
use futures::future::LocalBoxFuture;
use futures::FutureExt;
use grep_matcher::Matcher;
use grep_regex::RegexMatcherBuilder;
use grep_searcher::{
    BinaryDetection, SearcherBuilder, Sink, SinkContext, SinkContextKind, SinkFinish, SinkMatch,
};
use ignore::overrides::{Override, OverrideBuilder};
use ignore::{WalkBuilder, WalkState};
use parking_lot::Mutex;

use crate::args::{FlagSpec, ParseOptions, ParsedArgs, ParsedValue, PosixArgParser};
use crate::capture::LineBlocks;
use crate::encoding::{
    fallback_encoding_from_env_map, for_each_decoded_line, for_each_decoded_slice_line,
    is_utf16_encoding, probe_needs_fallback, read_up_to, resolve_encoding_mode, to_grep_encoding,
    BlockDecoder, EncodingMode, FALLBACK_PROBE_BYTES,
};
use crate::workspace_cache::{
    self, CachedFileEntry, DirWatcher, SearchReadResult, TreeBuildGuard, TreeGeneration, TreeLookup,
};

use super::exec::dispatch_subcommand;
use super::fence::{canonicalize_clean, is_null_device, is_stdin, path_starts_with_ci, ExecCtx, PathAccess};
use super::fs_ops::{
    arg_strings, format_path_display, search_reads_stdin, DisplayPrefix, filter_io, IDLE_STDIN_NOTE,
};
use super::text_ops::{bracket_to_rust, ere_to_rust};
use super::ExecStats;

static ACTIVE_WALKS: AtomicUsize = AtomicUsize::new(0);

type CachedByteRecord = (PathBuf, u64, u128, Arc<Vec<u8>>);
type BinaryProbeRecord = (PathBuf, u64, u128);

fn flush_batch<T>(shared: &Mutex<Vec<T>>, local: &mut Vec<T>) {
    if !local.is_empty() {
        shared.lock().append(local);
    }
}

#[derive(Default)]
struct WalkCacheState {
    saw_reparse: AtomicBool,
    fence_filtered: AtomicBool,
}

impl WalkCacheState {
    fn can_publish(&self, aborted: bool, errors: &[String]) -> bool {
        // TreeKey does not include the caller's fence. After the workers
        // join, a single omission rules out every snapshot from this walk.
        !aborted && errors.is_empty() && !self.fence_filtered.load(Ordering::Relaxed)
    }
}

// Keep the generations from *before* the walk with the watcher that owns
// this root. That of the tree does not cover in-place writes.
struct WatchedWalk<'a> {
    root: &'a PathBuf,
    watcher: Arc<DirWatcher>,
    tree: TreeGeneration,
    content_epochs: (u64, u64),
    entries: Vec<CachedFileEntry>,
    bytes: Vec<CachedByteRecord>,
    binaries: Vec<BinaryProbeRecord>,
}

impl<'a> WatchedWalk<'a> {
    fn begin(cache: &workspace_cache::WorkspaceCache, root: &'a PathBuf) -> Option<Self> {
        let (watcher, tree) = cache.begin_watched_walk(root)?;
        Some(Self {
            root,
            content_epochs: watcher.snapshot_epochs(),
            watcher,
            tree,
            entries: Vec::new(),
            bytes: Vec::new(),
            binaries: Vec::new(),
        })
    }

    fn store_tree(
        &mut self,
        cache: &workspace_cache::WorkspaceCache,
        cfg: &WalkConfig<'_>,
        skipped: usize,
        applied_default_noise: bool,
    ) {
        cache.put_tree(
            self.root,
            cfg.hidden,
            cfg.no_ignore,
            cfg.max_depth,
            std::mem::take(&mut self.entries),
            skipped,
            applied_default_noise,
            Some((self.watcher.clone(), self.tree.clone())),
        );
    }

    fn store_preloads(&mut self, cache: &workspace_cache::WorkspaceCache) {
        let (reset, mutation) = self.content_epochs;
        // Both helpers recheck the original generations under each shard lock.
        // Drop stale preloads rather than resnapshotting after a write.
        cache.put_watched_walk_bytes_batch(
            &self.watcher,
            reset,
            mutation,
            std::mem::take(&mut self.bytes),
        );
        cache.put_watched_walk_binary_batch(
            &self.watcher,
            reset,
            mutation,
            std::mem::take(&mut self.binaries),
        );
    }
}

struct WalkPermit;
impl WalkPermit {
    fn acquire() -> Self {
        ACTIVE_WALKS.fetch_add(1, Ordering::Relaxed);
        Self
    }
    fn threads(&self) -> usize {
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let active = ACTIVE_WALKS.load(Ordering::Relaxed).max(1);
        (cpus / active).clamp(1, 16)
    }
}
impl Drop for WalkPermit {
    fn drop(&mut self) {
        ACTIVE_WALKS.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(super) fn is_default_noise_dir(name: &str) -> bool {
    matches!(
        name,
        "target" | "node_modules" | "__pycache__" | ".venv" | ".mypy_cache" | ".pytest_cache"
    )
}

/// Checks whether any root or its ancestor directories contain `.git`, `.gitignore`, or `.ignore`.
pub(super) fn root_has_gitignore(roots: &[PathBuf]) -> bool {
    roots.iter().any(|r| {
        r.ancestors().any(|anc| {
            anc.join(".gitignore").is_file() || anc.join(".git").exists() || anc.join(".ignore").is_file()
        })
    })
}

fn emit_skipped_hint(stats: &ExecStats, skipped: usize, flag_hint: &str) {
    if skipped > 0 {
        stats.meta.lock().hint = Some(format!(
            "{skipped} hidden/ignored skipped (pass {flag_hint} for all)"
        ));
    }
}

fn build_walk(
    roots: &[PathBuf],
    standard_filters: bool,
    hidden: bool,
    no_ignore: bool,
    max_depth: Option<usize>,
    apply_default_noise: bool,
    threads: usize,
) -> WalkBuilder {
    let mut wb = WalkBuilder::new(&roots[0]);
    for r in roots.iter().skip(1) {
        wb.add(r);
    }
    wb.standard_filters(standard_filters)
        .require_git(false)
        .hidden(!hidden)
        .git_ignore(!no_ignore)
        .git_global(!no_ignore)
        .git_exclude(!no_ignore)
        .ignore(!no_ignore)
        .max_depth(max_depth)
        .threads(threads);
    if apply_default_noise {
        let root_set: Vec<PathBuf> = roots.to_vec();
        wb.filter_entry(move |e| {
            if e.depth() > 0 && e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                let name = e.file_name().to_string_lossy();
                if is_default_noise_dir(&name) && !root_set.iter().any(|r| r == e.path()) {
                    return false;
                }
            }
            true
        });
    }
    wb
}

fn type_extensions(ty: &str) -> &'static [&'static str] {
    match ty {
        "rs" | "rust" => &["rs"],
        "py" | "python" => &["py", "pyi", "pyw"],
        "js" | "javascript" => &["js", "mjs", "cjs", "jsx"],
        "ts" | "typescript" => &["ts", "mts", "cts", "tsx"],
        "go" | "golang" => &["go"],
        "java" => &["java"],
        "kt" | "kotlin" => &["kt", "kts"],
        "rb" | "ruby" => &["rb", "rake", "gemspec"],
        "cs" | "csharp" => &["cs", "csx"],
        "php" => &["php", "phtml"],
        "swift" => &["swift"],
        "zig" => &["zig"],
        "scala" => &["scala", "sc"],
        "dart" => &["dart"],
        "elixir" | "ex" => &["ex", "exs"],
        "perl" | "pl" => &["pl", "pm", "t"],
        "luau" | "lua" => &["luau", "lua"],
        "c" => &["c", "h"],
        "cpp" | "cxx" => &["cpp", "cc", "cxx", "hpp", "hh", "hxx", "h"],
        "json" => &["json", "jsonc", "jsonl"],
        "toml" => &["toml"],
        "xml" => &["xml", "xsd", "xsl", "svg"],
        "sql" => &["sql"],
        "proto" | "protobuf" => &["proto"],
        "vue" => &["vue"],
        "svelte" => &["svelte"],
        "tf" | "terraform" => &["tf", "tfvars"],
        "md" | "markdown" => &["md", "mdx", "markdown"],
        "sh" | "shell" | "bash" => &["sh", "bash", "zsh", "ksh"],
        "ps" | "ps1" | "powershell" => &["ps1", "psm1", "psd1"],
        "yaml" | "yml" => &["yaml", "yml"],
        "html" => &["html", "htm"],
        "css" => &["css", "scss", "sass", "less"],
        _ => &[],
    }
}

fn matches_single_type(ext_lower: &str, t: &str) -> bool {
    let exts = type_extensions(t);
    if exts.is_empty() {
        ext_lower == t
    } else {
        exts.contains(&ext_lower)
    }
}

fn matches_types(ext_lower: &str, types: &[String]) -> bool {
    if types.is_empty() {
        return true;
    }
    let mut has_include = false;
    let mut include_matched = false;
    for raw in types {
        if let Some(excluded) = raw.strip_prefix('!') {
            if matches_single_type(ext_lower, excluded) {
                return false;
            }
        } else {
            has_include = true;
            if !include_matched && matches_single_type(ext_lower, raw) {
                include_matched = true;
            }
        }
    }
    !has_include || include_matched
}

/// `grep --include`, `--exclude` and `--exclude-dir`, with the rules of GNU: the last glob
/// that matches a file decides. A file that none matches is searched, unless the first glob
/// was an `--include`.
pub(crate) struct NameFilter {
    /// `true` includes.
    files: Vec<(bool, glob::Pattern)>,
    dirs: Vec<(bool, glob::Pattern)>,
}

impl NameFilter {
    fn from_args(parsed: &ParsedArgs) -> Result<Option<Self>, String> {
        let mut filter = Self { files: Vec::new(), dirs: Vec::new() };
        for (id, value) in parsed.occurrences() {
            let ParsedValue::Str(glob) = value else { continue };
            let (rules, include, glob) = match id {
                "include" => (&mut filter.files, true, glob.as_str()),
                "exclude" => (&mut filter.files, false, glob.as_str()),
                "exclude_dir" => (&mut filter.dirs, false, glob.trim_end_matches('/')),
                _ => continue,
            };
            let pattern = name_pattern(glob)
                .map_err(|e| format!("unsupported --{} glob '{glob}': {e}", id.replace('_', "-")))?;
            rules.push((include, pattern));
        }
        Ok((!filter.files.is_empty() || !filter.dirs.is_empty()).then_some(filter))
    }

    fn admits(&self, is_dir: bool, matches: impl Fn(&glob::Pattern) -> bool) -> bool {
        let rules = if is_dir { &self.dirs } else { &self.files };
        let last = rules.iter().rev().find(|(_, pattern)| matches(pattern));
        match (last, rules.first()) {
            (Some((include, _)), _) => *include,
            (None, first) => first.is_none_or(|(include, _)| !include),
        }
    }

    /// An operand is compared as it was typed, with and without its leading directories.
    fn admits_operand(&self, operand: &str, is_dir: bool) -> bool {
        let operand = crate::shell::display_separators(operand);
        self.admits(is_dir, |pattern| {
            let tails = operand.match_indices('/').map(|(at, _)| &operand[at + 1..]);
            std::iter::once(&*operand)
                .chain(tails.filter(|tail| !tail.is_empty() && !tail.starts_with('/')))
                .any(|name| pattern.matches(name))
        })
    }

    /// `path` holds the names of an entry and of the directories between it and the searched
    /// operand, the entry's own name first.
    fn admits_entry(&self, mut path: impl Iterator<Item = impl AsRef<str>>, is_dir: bool) -> bool {
        path.next().is_none_or(|name| self.admits(is_dir, |pattern| pattern.matches(name.as_ref())))
            && (self.dirs.is_empty() || path.all(|dir| self.admits(true, |pattern| pattern.matches(dir.as_ref()))))
    }
}

/// A glob whose wildcards also match `/` and a leading dot, as in `fnmatch`.
fn name_pattern(text: &str) -> Result<glob::Pattern, String> {
    use super::exec::EvalTextPart::{Expanded, Quoted};
    if text.contains("[:") && text.contains(":]") {
        return Err("character classes are not supported".into());
    }
    let (mut parts, mut plain) = (Vec::new(), String::new());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (c, chars.as_str().chars().next()) {
            // On Windows our shell keeps the backslash in `--include=lib\*.c`, as it could
            // be a path. No name there holds these characters, so they are wildcards.
            ('\\', Some('*' | '?')) if cfg!(windows) => {}
            ('\\', Some(next)) => {
                parts.push(Expanded(std::mem::take(&mut plain).into()));
                parts.push(Quoted(next.to_string().into()));
                chars.next();
            }
            _ => plain.push(c),
        }
    }
    parts.push(Expanded(plain.into()));
    glob::Pattern::new(&super::exec::glob_pattern(&parts)?).map_err(|e| e.to_string())
}

// ============================================================================
// Unified `WorkspaceWalk`
// ============================================================================

/// A single request's projection, never stored on a cached tree. None means the
/// ordinary visitor must run (e.g. a non-canonical display key).
struct FlatListing<'a> {
    accepts: &'a dyn Fn(&CachedFileEntry) -> bool,
    separator: char,
    limit: Option<usize>,
    rendered: Option<(String, usize)>,
}

impl FlatListing<'_> {
    fn render(
        &self,
        entries: &[CachedFileEntry],
        display: &DisplayPrefix,
        abort: &AtomicBool,
        visible: impl Fn(&CachedFileEntry) -> bool,
    ) -> Option<(String, usize)> {
        // None would replay the generic visitor. Consume a cancelled hit;
        // the caller reports the abort separately and drops all output.
        let cancelled = || Some((String::new(), 0));
        if abort.load(Ordering::Relaxed) {
            return cancelled();
        }
        let mut keys = Vec::with_capacity(entries.len());
        {
            let _permit = WalkPermit::acquire();
            for entry in entries {
                if abort.load(Ordering::Relaxed) {
                    return cancelled();
                }
                if !visible(entry) || !(self.accepts)(entry) {
                    continue;
                }
                let key = entry.rel_path.trim_start_matches('/');
                if key.is_empty() || key == "." || entry.file_name.is_empty() {
                    // Use the original display/filename fallback on the very same hit.
                    return None;
                }
                keys.push(key);
            }
        }

        // All display keys have the same prefix, and ties emit identical bytes.
        // Only output keys are shortened; filters always see the original entry.
        if abort.load(Ordering::Relaxed) {
            return cancelled();
        }
        keys.sort_unstable();
        if abort.load(Ordering::Relaxed) {
            return cancelled();
        }
        let total = keys.len();
        if let Some(limit) = self.limit {
            keys.truncate(limit);
        }
        let prefix = match display {
            DisplayPrefix::SameAsCwd => None,
            DisplayPrefix::UnderCwd(s) | DisplayPrefix::External(s) => Some(s.as_str()),
        };
        let overhead = prefix.map_or(0, |p| p.len() + 1) + self.separator.len_utf8();
        let bytes = keys.iter().map(|s| s.len() + overhead).sum();
        if abort.load(Ordering::Relaxed) {
            return cancelled();
        }
        let mut out = String::with_capacity(bytes);
        for key in &keys {
            if abort.load(Ordering::Relaxed) {
                return cancelled();
            }
            if let Some(prefix) = prefix {
                out.push_str(prefix);
                out.push('/');
            }
            out.push_str(key);
            out.push(self.separator);
        }
        Some((out, total - keys.len()))
    }
}

pub(crate) struct WalkConfig<'a> {
    pub roots: &'a [PathBuf],
    pub cwd: &'a Path,
    pub standard_filters: bool,
    pub hidden: bool,
    pub no_ignore: bool,
    pub max_depth: Option<usize>,
    pub globs: &'a [String],
    pub types: &'a [String],
    /// Only `grep` has one. It does not apply to `roots`.
    pub names: Option<&'a NameFilter>,
}

impl WalkConfig<'_> {
    fn apply_default_noise(&self, roots: &[PathBuf]) -> bool {
        self.standard_filters && !self.no_ignore && !root_has_gitignore(roots)
    }
}

pub(crate) struct WalkedFile {
    pub abs_path: PathBuf,
    pub watched: bool,
}

struct WalkedEntryRef<'a> {
    pub abs_path: &'a Path,
    pub rel_path: std::borrow::Cow<'a, str>,
    pub file_name: &'a str,
    pub ext_lower: &'a str,
    pub is_dir: bool,
    pub is_file: bool,
    pub is_symlink: bool,
    pub watched: bool,
}

pub(crate) struct WalkOutcome<T> {
    pub files: Vec<T>,
    pub skipped_ignored: usize,
    pub errors: Vec<String>,
    pub aborted: bool,
}

struct VisitOutcome {
    errors: Vec<String>,
    skipped_ignored: usize,
    aborted: bool,
}

pub(crate) struct WorkspaceWalk;

impl WorkspaceWalk {
    fn roots_overlap(a: &Path, b: &Path) -> bool {
        // canonicalize_clean can strip the verbatim prefix from a short
        // parent while retaining it on a child over 240 UTF-16 units.
        path_starts_with_ci(a, b) || path_starts_with_ci(b, a)
    }

    pub(crate) fn compile_overrides(base: &Path, globs: &[String]) -> Result<Option<Override>, String> {
        if globs.is_empty() {
            return Ok(None);
        }
        let mut ob = OverrideBuilder::new(base);
        for raw in globs {
            let norm = crate::shell::display_separators(raw);
            ob.add(&norm)
                .map_err(|e| format!("invalid glob '{raw}': {e}"))?;
        }
        ob.build().map(Some).map_err(|e| format!("invalid glob: {e}"))
    }

    fn permits_entry(ctx: &ExecCtx, cwd: &Path, path: &Path, symlink: bool) -> bool {
        !symlink
            || ctx.root.as_deref().is_none_or(|root| {
                ctx.checked_fenced_path(root, &cwd.join(path), PathAccess::Read).is_some()
            })
    }

    fn override_allows(ov: &Override, abs_path: &Path, is_dir: bool) -> bool {
        if ov.is_empty() {
            return true;
        }
        if ov.matched(abs_path, is_dir).is_ignore() {
            return false;
        }
        if ov.num_ignores() > 0 {
            let base = ov.path();
            let mut cur = abs_path.parent();
            while let Some(p) = cur {
                if !p.starts_with(base) || p == base {
                    break;
                }
                if ov.matched(p, true).is_ignore() {
                    return false;
                }
                cur = p.parent();
            }
        }
        true
    }

    fn count_skipped_root(roots: &[PathBuf], hidden: bool, no_ignore: bool, apply_default_noise: bool) -> usize {
        if hidden || no_ignore || roots.len() != 1 || !roots[0].is_dir() {
            return 0;
        }
        let mut count = 0usize;
        if let Ok(rd) = fs::read_dir(&roots[0]) {
            for ent in rd.flatten() {
                let n = ent.file_name().to_string_lossy().into_owned();
                if n.starts_with('.') || (apply_default_noise && is_default_noise_dir(&n)) {
                    count += 1;
                }
            }
        }
        count
    }

    fn override_base<'a>(roots: &'a [PathBuf], cwd: &'a Path) -> &'a Path {
        if roots.len() == 1 && roots[0].is_dir() {
            &roots[0]
        } else {
            cwd
        }
    }

    /// Outline needs only absolute paths and watch state, not owned display names.
    pub(crate) fn collect_files(
        cfg: &WalkConfig<'_>,
        ctx: &ExecCtx,
    ) -> Result<WalkOutcome<WalkedFile>, String> {
        Self::collect_projected(cfg, ctx, false, None, |entry| WalkedFile {
            abs_path: entry.abs_path.to_path_buf(),
            watched: entry.watched,
        })
    }

    fn collect_projected<T: Send>(
        cfg: &WalkConfig<'_>,
        ctx: &ExecCtx,
        include_root_dir: bool,
        listing: Option<&mut FlatListing<'_>>,
        project: impl Fn(WalkedEntryRef<'_>) -> T + Sync,
    ) -> Result<WalkOutcome<T>, String> {
        let ov_base = Self::override_base(cfg.roots, cfg.cwd);
        let ov = Self::compile_overrides(ov_base, cfg.globs)?;
        let out_entries: Mutex<Vec<T>> = Mutex::new(Vec::new());

        let outcome = Self::visit_entries_parallel(
            cfg,
            ctx,
            ov.as_ref(),
            false,
            true,
            include_root_dir,
            listing,
            Vec::<T>::new,
            |local, entry, _| local.push(project(entry)),
            |mut local| flush_batch(&out_entries, &mut local),
        );

        let files = out_entries.into_inner();
        Ok(WalkOutcome {
            files,
            skipped_ignored: outcome.skipped_ignored,
            errors: outcome.errors,
            aborted: outcome.aborted,
        })
    }

    // Keep the single-root slice borrowed. Multi-root callers resolve their
    // already-deduplicated entries back to the owning tree and display prefix.
    fn visit_cached<'a, T: Sync, S>(
        items: &'a [T],
        abort: &AtomicBool,
        resolve: impl Fn(&'a T) -> (&'a CachedFileEntry, &'a Path, &'a DisplayPrefix) + Sync,
        visible: impl Fn(&CachedFileEntry) -> bool + Sync,
        init_worker: impl Fn() -> S + Sync,
        visit: impl Fn(&mut S, WalkedEntryRef<'_>, Option<Arc<Vec<u8>>>) + Sync,
        flush_worker: impl Fn(S) + Sync,
    ) {
        if items.is_empty() {
            return;
        }
        const STEAL_CHUNK: usize = 16;
        let permit = WalkPermit::acquire();
        let workers = permit.threads().min(items.len());
        let next = AtomicUsize::new(0);
        let worker = || {
            let mut state = init_worker();
            while !abort.load(Ordering::Relaxed) {
                let start = next.fetch_add(STEAL_CHUNK, Ordering::Relaxed);
                if start >= items.len() {
                    break;
                }
                for item in &items[start..(start + STEAL_CHUNK).min(items.len())] {
                    if abort.load(Ordering::Relaxed) {
                        break;
                    }
                    let (entry, root, prefix) = resolve(item);
                    if !visible(entry) {
                        continue;
                    }
                    let rel_path = if entry.rel_path.is_empty() {
                        prefix.format_walk_entry(root, &entry.abs_path, None)
                    } else {
                        prefix.format_rel(&entry.rel_path)
                    };
                    let walked = WalkedEntryRef {
                        abs_path: &entry.abs_path,
                        rel_path,
                        file_name: &entry.file_name,
                        ext_lower: &entry.ext_lower,
                        is_dir: entry.is_dir,
                        is_file: entry.is_file,
                        is_symlink: entry.is_symlink,
                        watched: true,
                    };
                    visit(&mut state, walked, None);
                }
            }
            flush_worker(state);
        };
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(worker);
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn visit_entries_parallel<S, Init, Visit, Flush>(
        cfg: &WalkConfig<'_>,
        ctx: &ExecCtx,
        ov: Option<&Override>,
        cache_small_bytes: bool,
        files_only: bool,
        include_root_dir: bool,
        listing: Option<&mut FlatListing<'_>>,
        init_worker: Init,
        visit: Visit,
        flush_worker: Flush,
    ) -> VisitOutcome
    where
        S: Send,
        Init: Fn() -> S + Sync,
        Visit: Fn(&mut S, WalkedEntryRef<'_>, Option<Arc<Vec<u8>>>) + Sync,
        Flush: Fn(S) + Sync,
    {
        if cfg.roots.is_empty() {
            return VisitOutcome {
                errors: Vec::new(),
                skipped_ignored: 0,
                aborted: false,
            };
        }
        if ctx.stats.abort_flag.load(Ordering::Relaxed) {
            return VisitOutcome {
                errors: Vec::new(),
                skipped_ignored: 0,
                aborted: true,
            };
        }

        let cache = workspace_cache::global();
        let cache_active = !ctx.stats.ephemeral && cache.is_enabled();
        // Cache eligibility is decoupled from walk filter semantics: `grep`
        // walks with hidden+no_ignore always (see run_search_sync), which is
        // exactly the `(hidden=true, no_ignore=true)` tree record shape, so
        // grep reuses the same cached trees as `rg --hidden -u`.
        // Unix validates file descriptors, not directory snapshots. Do not
        // recanonicalize roots or allocate watcher bookkeeping on that path.
        let cache_trees = cfg!(windows) && cache_active && (cfg.standard_filters || cfg.no_ignore);
        // A tree for the cache has to be complete. `--exclude-dir` is there to stay out of
        // large directories, so it uses such a tree but does not build one.
        let prunes = cfg.names.is_some_and(|names| !names.dirs.is_empty());
        let admits_name = |e: &CachedFileEntry| {
            cfg.names.is_none_or(|names| names.admits_entry(e.rel_path.rsplit('/'), e.is_dir))
        };
        let visible = |e: &CachedFileEntry| {
            if files_only && !e.is_file {
                return false;
            }
            if !Self::permits_entry(ctx, cfg.cwd, &e.abs_path, e.is_symlink) {
                return false;
            }
            admits_name(e)
                && matches_types(&e.ext_lower, cfg.types)
                && ov.is_none_or(|rules| {
                    Self::override_allows(rules, &e.abs_path, e.is_dir)
                })
        };

        let mut lead_guard: Option<TreeBuildGuard> = None;
        if cache_trees && cfg.roots.len() == 1 && cfg.roots[0].is_dir() {
            let hot_tree = if prunes {
                cache.get_tree(&cfg.roots[0], cfg.hidden, cfg.no_ignore, cfg.max_depth)
            } else {
                match cache.get_or_lead_tree(
                    &cfg.roots[0],
                    cfg.hidden,
                    cfg.no_ignore,
                    cfg.max_depth,
                    Some(&ctx.stats.abort_flag),
                ) {
                    TreeLookup::Hit(tree) => Some(tree),
                    TreeLookup::Lead(guard) => {
                        lead_guard = Some(guard);
                        None
                    }
                    TreeLookup::Bypass => None,
                }
            };
            if let Some(tree) = hot_tree {
                let entries = &tree.entries;
                let tree_root = tree.root.as_path();
                if !entries.is_empty() {
                    let display_prefix = DisplayPrefix::resolve(cfg.cwd, tree_root);
                    // Use this exact hit. A miss or a concurrent build continues through
                    // the original lead/bypass path without probing the cache twice.
                    // Keep path globs and ancestor exclusions parallel: matching
                    // can cost much more than the projection it would save.
                    if let Some(listing) = listing.filter(|_| ov.is_none()) {
                        listing.rendered = listing.render(
                            entries,
                            &display_prefix,
                            &ctx.stats.abort_flag,
                            visible,
                        );
                        let aborted = ctx.stats.abort_flag.load(Ordering::Relaxed);
                        if aborted || listing.rendered.is_some() {
                            return VisitOutcome {
                                errors: Vec::new(),
                                skipped_ignored: tree.skipped_ignored,
                                aborted,
                            };
                        }
                    }
                    Self::visit_cached(
                        entries,
                        &ctx.stats.abort_flag,
                        |e| (e, tree_root, &display_prefix),
                        visible,
                        init_worker,
                        visit,
                        flush_worker,
                    );
                }
                return VisitOutcome {
                    errors: Vec::new(),
                    skipped_ignored: tree.skipped_ignored,
                    aborted: ctx.stats.abort_flag.load(Ordering::Relaxed),
                };
            }
        }

        // Multi-root hot path: merge per-root cached trees when every root
        // has one. Entries are deduplicated by absolute path so overlapping
        // roots (e.g. `rg pat A A/sub`) count each file once.
        if cache_trees
            && cfg.roots.len() > 1
            && cfg.roots.iter().all(|r| r.is_dir())
        {
            let trees: Option<Vec<Arc<workspace_cache::TreeRecord>>> = cfg
                .roots
                .iter()
                .map(|r| cache.get_tree(r, cfg.hidden, cfg.no_ignore, cfg.max_depth))
                .collect();
            // A mixed call walks every root without the default exclusions. A
            // separately cached, filtered sibling cannot supply those entries.
            if let Some(trees) = trees.filter(|trees| {
                trees.windows(2).all(|pair| {
                    pair[0].applied_default_noise == pair[1].applied_default_noise
                })
            }) {
                let display_prefixes: Vec<DisplayPrefix> = trees
                    .iter()
                    .map(|t| DisplayPrefix::resolve(cfg.cwd, &t.root))
                    .collect();
                let mut seen: HashSet<PathBuf> = HashSet::new();
                let mut merged: Vec<(&CachedFileEntry, usize)> = Vec::new();
                let mut skipped_total = 0usize;
                let mut counted_roots: HashSet<PathBuf> = HashSet::new();
                for (idx, tree) in trees.iter().enumerate() {
                    // Duplicate roots resolve to the same tree; count its
                    // skipped entries only once.
                    if counted_roots.insert(tree.root.clone()) {
                        skipped_total += tree.skipped_ignored;
                    }
                    for e in tree.entries.iter() {
                        // Another root may admit a file that a name rule excludes below this one.
                        if admits_name(e) && seen.insert(e.abs_path.clone()) {
                            merged.push((e, idx));
                        }
                    }
                }
                Self::visit_cached(
                    &merged,
                    &ctx.stats.abort_flag,
                    |&(e, idx)| (e, trees[idx].root.as_path(), &display_prefixes[idx]),
                    visible,
                    init_worker,
                    visit,
                    flush_worker,
                );
                return VisitOutcome {
                    errors: Vec::new(),
                    skipped_ignored: skipped_total,
                    aborted: ctx.stats.abort_flag.load(Ordering::Relaxed),
                };
            }
        }

        let permit = WalkPermit::acquire();
        let walk_ticket = if cache_trees && !prunes && cfg.roots.len() == 1 && cfg.roots[0].is_dir() {
            WatchedWalk::begin(cache, &cfg.roots[0])
        } else {
            None
        };
        let is_filtered = ov.is_some() || cfg.names.is_some();
        // Canonical-dedupe roots for cache bookkeeping. Callers usually pass
        // canonicalized dir roots already, but duplicates (A A) and junction
        // spellings (L -> A) can still arrive. The first spelling wins and
        // keeps walk/output semantics; the deduped list only drives watcher
        // tickets and post-walk bucketing below.
        let (deduped_roots, roots_prefix_related) = if cache_trees && cfg.roots.len() > 1 && !is_filtered {
            let mut seen_keys = HashSet::new();
            let mut roots_out = Vec::with_capacity(cfg.roots.len());
            let mut canon_roots: Vec<PathBuf> = Vec::with_capacity(cfg.roots.len());
            for r in cfg.roots.iter() {
                let canon = canonicalize_clean(r).unwrap_or_else(|_| r.clone());
                #[cfg(unix)]
                let key = canon.clone();
                #[cfg(windows)]
                let key = canon
                    .to_string_lossy()
                    .to_ascii_lowercase()
                    .trim_end_matches('\\')
                    .to_string();
                if seen_keys.insert(key) {
                    roots_out.push(r);
                    canon_roots.push(canon);
                }
            }
            let prefix_related = canon_roots.iter().enumerate().any(|(i, root)| {
                canon_roots[..i].iter().any(|other| Self::roots_overlap(root, other))
            });
            (roots_out, prefix_related)
        } else {
            (Vec::new(), false)
        };
        // Multi-root cold walks record one tree per root (bucketed after the
        // walk) so later multi-root calls can take the merged hot path. This
        // is only safe for disjoint roots: bucketing an entry to exactly one
        // root would leave an ancestor root's tree missing descendant-root
        // files (and duplicate roots an empty tree), poisoning later
        // single-root hits from those incomplete records. Overlapping walks
        // therefore skip recording entirely; their output is unaffected
        // (dedup_paths below), and complete trees recorded by single-root
        // calls still serve the hot merge path.
        let mut multi_tickets: Vec<_> = if deduped_roots.len() > 1
            && !roots_prefix_related
            && deduped_roots.iter().all(|r| r.is_dir())
        {
            deduped_roots
                .iter()
                .filter_map(|root| WatchedWalk::begin(cache, root))
                .collect()
        } else {
            Vec::new()
        };
        // It depends on ignore files, which the tickets watch.
        let apply_default_noise = cfg.apply_default_noise(cfg.roots);
        let record_tree_multi =
            !multi_tickets.is_empty() && multi_tickets.len() == deduped_roots.len();
        // Cache the unfiltered tree when this walk owns the cold-cache build, including globbed walks.
        let record_tree = walk_ticket.is_some() && (!is_filtered || lead_guard.is_some());
        let defer_override = lead_guard.is_some();
        let record_any_tree = record_tree || record_tree_multi;
        let collect_small_bytes = cache_small_bytes && record_any_tree;
        let roots_are_canonical = collect_small_bytes
            && cfg.roots.iter().all(|root| {
                canonicalize_clean(root).is_ok_and(|c| workspace_cache::paths_equal_raw(root, &c))
            });
        let check_multi = record_tree_multi && roots_are_canonical;
        let cache_state = WalkCacheState::default();
        let mut wb = build_walk(
            cfg.roots,
            cfg.standard_filters,
            cfg.hidden,
            cfg.no_ignore,
            cfg.max_depth,
            apply_default_noise,
            permit.threads(),
        );
        if let Some(ov_ref) = ov {
            if !defer_override {
                wb.overrides(ov_ref.clone());
            }
        }

        let mut collected_tree = Mutex::new(Vec::new());
        let mut collected_bytes = Mutex::new(Vec::new());
        let mut collected_binaries = Mutex::new(Vec::new());
        let errors = Mutex::new(Vec::new());
        let base_root = cfg.roots[0].as_path();
        let single_root_display =
            (cfg.roots.len() == 1).then(|| DisplayPrefix::resolve(cfg.cwd, base_root));

        struct WorkerFlush<'a, S, Flush: Fn(S) + Sync> {
            state: Option<S>,
            flush_fn: &'a Flush,
            local_tree: Vec<CachedFileEntry>,
            local_bytes: Vec<CachedByteRecord>,
            local_bytes_total: usize,
            local_binaries: Vec<BinaryProbeRecord>,
            local_errs: Vec<String>,
            shared_tree: &'a Mutex<Vec<CachedFileEntry>>,
            shared_bytes: &'a Mutex<Vec<CachedByteRecord>>,
            shared_binaries: &'a Mutex<Vec<BinaryProbeRecord>>,
            shared_errs: &'a Mutex<Vec<String>>,
        }
        impl<S, Flush: Fn(S) + Sync> Drop for WorkerFlush<'_, S, Flush> {
            fn drop(&mut self) {
                if let Some(s) = self.state.take() {
                    (self.flush_fn)(s);
                }
                flush_batch(self.shared_tree, &mut self.local_tree);
                flush_batch(self.shared_bytes, &mut self.local_bytes);
                flush_batch(self.shared_binaries, &mut self.local_binaries);
                flush_batch(self.shared_errs, &mut self.local_errs);
            }
        }

        // Overlapping roots can visit the same file twice; count it once.
        let dedup_paths = (cfg.roots.len() > 1).then(|| Mutex::new(HashSet::new()));

        wb.build_parallel().run(|| {
            let mut wf = WorkerFlush {
                state: Some(init_worker()),
                flush_fn: &flush_worker,
                local_tree: Vec::new(),
                local_bytes: Vec::new(),
                local_bytes_total: 0,
                local_binaries: Vec::new(),
                local_errs: Vec::new(),
                shared_tree: &collected_tree,
                shared_bytes: &collected_bytes,
                shared_binaries: &collected_binaries,
                shared_errs: &errors,
            };
            let visit_ref = &visit;
            let cache_state = &cache_state;
            let root_disp_ref = single_root_display.as_ref();
            let dedup_ref = dedup_paths.as_ref();

            Box::new(move |entry| {
                if ctx.stats.abort_flag.load(Ordering::Relaxed) {
                    return WalkState::Quit;
                }
                let e = match entry {
                    Ok(e) => e,
                    Err(err) => {
                        wf.local_errs.push(err.to_string());
                        return WalkState::Continue;
                    }
                };
                if !include_root_dir && e.depth() == 0 && e.file_type().is_some_and(|t| t.is_dir()) {
                    return WalkState::Continue;
                }
                if !Self::permits_entry(ctx, cfg.cwd, e.path(), e.path_is_symlink()) {
                    cache_state.fence_filtered.store(true, Ordering::Relaxed);
                    return WalkState::Continue;
                }
                let path = e.path();
                let ft = e.file_type();
                let is_d = ft.map(|t| t.is_dir()).unwrap_or(false);
                let admitted = e.depth() == 0
                    || cfg.names.is_none_or(|names| {
                        names.admits_entry(std::iter::once(e.file_name().to_string_lossy()), is_d)
                    });
                if !admitted && !record_any_tree {
                    return if is_d { WalkState::Skip } else { WalkState::Continue };
                }
                if let Some(seen_set) = dedup_ref {
                    let owned = path.to_path_buf();
                    if !seen_set.lock().insert(owned) {
                        return WalkState::Continue;
                    }
                }
                let is_f = ft.map(|t| t.is_file()).unwrap_or(false);
                let is_l = ft.map(|t| t.is_symlink()).unwrap_or(false);
                if record_any_tree && ((is_d && e.depth() > 0) || is_l || (check_multi && is_f)) {
                    let is_reparse = is_l
                        || e.path_is_symlink()
                        // Directory-entry metadata is already available from the Windows walk.
                        // If uncertain, retain the validated multi-root fallback.
                        || e.metadata().map_or(check_multi, |m| {
                            #[cfg(windows)]
                            {
                                (m.file_attributes() & 0x0400) != 0
                            }
                            #[cfg(not(windows))]
                            {
                                let _ = m;
                                false
                            }
                        });
                    if is_reparse {
                        cache_state.saw_reparse.store(true, Ordering::Relaxed);
                    }
                }
                let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                let ext = if is_f {
                    path.extension().and_then(|x| x.to_str()).unwrap_or("")
                } else {
                    ""
                };
                let lowercase;
                let ext_lower: &str = if ext.bytes().any(|b| b.is_ascii_uppercase()) {
                    lowercase = ext.to_ascii_lowercase();
                    &lowercase
                } else {
                    ext
                };

                // Preserve files, symlinks, and non-root directories in the cached snapshot.
                // Multi-root records get their relative path from the owning root below.
                let rel_from_base: Option<String> = if root_disp_ref.is_some() {
                    Some(if let Ok(r) = path.strip_prefix(base_root) {
                        let s = r.to_string_lossy();
                        if s.is_empty() {
                            ".".to_string()
                        } else if !cfg!(windows) || memchr::memchr(b'\\', s.as_bytes()).is_none() {
                            s.into_owned()
                        } else {
                            s.replace('\\', "/")
                        }
                    } else {
                        format_path_display(base_root, path)
                    })
                } else {
                    None
                };
                if record_any_tree && (is_f || is_l || (is_d && e.depth() > 0)) {
                    wf.local_tree.push(CachedFileEntry {
                        abs_path: path.to_path_buf(),
                        rel_path: rel_from_base.clone().unwrap_or_default(),
                        file_name: file_name.to_owned(),
                        ext_lower: ext_lower.to_owned(),
                        is_dir: is_d,
                        is_file: is_f,
                        is_symlink: is_l,
                    });
                }
                if !admitted || (files_only && !is_f) {
                    return WalkState::Continue;
                }
                if !matches_types(ext_lower, cfg.types) {
                    return WalkState::Continue;
                }
                if let Some(ov_ref) = ov {
                    if !Self::override_allows(ov_ref, path, is_d) {
                        return WalkState::Continue;
                    }
                }

                let preloaded = if collect_small_bytes && is_f {
                    if let Some(cached) = cache.probe_raw_watched_bytes(path) {
                        Some(cached)
                    } else {
                        fs::File::open(path).ok().and_then(|mut f| {
                            let m = f.metadata().ok()?;
                            let is_reparse_file = {
                                #[cfg(windows)]
                                {
                                    (m.file_attributes() & 0x0400) != 0
                                }
                                #[cfg(not(windows))]
                                {
                                    false
                                }
                            };
                            let can_cache_entry = !is_l
                                && !e.path_is_symlink()
                                && !m.file_type().is_symlink()
                                && !is_reparse_file
                                && m.is_file();
                            let (sz, mt) = workspace_cache::metadata_sig(&m);
                            if sz <= workspace_cache::MAX_SINGLE_CACHED_FILE_BYTES as u64 {
                                let mut bytes = Vec::with_capacity(sz as usize);
                                std::io::Read::take(
                                    &mut f,
                                    (workspace_cache::MAX_SINGLE_CACHED_FILE_BYTES + 1) as u64,
                                )
                                .read_to_end(&mut bytes)
                                .ok()?;
                                if bytes.len() > workspace_cache::MAX_SINGLE_CACHED_FILE_BYTES {
                                    return None;
                                }
                                let arc_bytes = Arc::new(bytes);
                                // A short or growing read is not a stable text or binary sample.
                                if can_cache_entry && arc_bytes.len() as u64 == sz {
                                    let sample = &arc_bytes[..arc_bytes.len().min(8192)];
                                    if workspace_cache::is_binary_sample(sample) {
                                        wf.local_binaries.push((path.to_path_buf(), sz, mt));
                                    } else if wf.local_bytes_total < 8 * 1024 * 1024 {
                                        wf.local_bytes_total += arc_bytes.len();
                                        wf.local_bytes.push((
                                            path.to_path_buf(),
                                            sz,
                                            mt,
                                            arc_bytes.clone(),
                                        ));
                                    }
                                }
                                Some(arc_bytes)
                            } else {
                                if can_cache_entry {
                                    let mut probe = [0u8; 8192];
                                    if let Ok(n) = f.read(&mut probe) {
                                        if workspace_cache::is_binary_sample(&probe[..n]) {
                                            wf.local_binaries.push((path.to_path_buf(), sz, mt));
                                        }
                                    }
                                }
                                None
                            }
                        })
                    }
                } else {
                    None
                };

                let rel = match (root_disp_ref, rel_from_base.as_deref()) {
                    (Some(dp), Some(r)) => dp.format_rel(r),
                    _ => std::borrow::Cow::Owned(format_path_display(cfg.cwd, path)),
                };
                let walked = WalkedEntryRef {
                    abs_path: path,
                    rel_path: rel,
                    file_name,
                    ext_lower,
                    is_dir: is_d,
                    is_file: is_f,
                    is_symlink: is_l,
                    // On Unix there are no unchecked directory snapshots. Reuse
                    // the verified descriptor cache for regular search visits.
                    watched: record_any_tree || (cfg!(unix) && cache_active && cache_small_bytes),
                };
                if let Some(ref mut s) = wf.state {
                    visit_ref(s, walked, preloaded);
                }
                if ctx.stats.abort_flag.load(Ordering::Relaxed) {
                    WalkState::Quit
                } else {
                    WalkState::Continue
                }
            })
        });

        let aborted = ctx.stats.abort_flag.load(Ordering::Relaxed);
        let errs = errors.into_inner();
        let skipped_ignored =
            Self::count_skipped_root(cfg.roots, cfg.hidden, cfg.no_ignore, apply_default_noise);

        let mut take_preloads = || (
            std::mem::take(collected_bytes.get_mut()),
            std::mem::take(collected_binaries.get_mut()),
        );
        let can_publish = cache_state.can_publish(aborted, &errs);
        if let Some(mut ticket) = walk_ticket.filter(|_| record_tree && can_publish) {
            ticket.entries = std::mem::take(collected_tree.get_mut());
            ticket.store_tree(cache, cfg, skipped_ignored, apply_default_noise);
            if cache_small_bytes && !ctx.stats.abort_flag.load(Ordering::Relaxed) {
                let (batch_bytes, batch_bins) = take_preloads();
                let (reset, mutation) = ticket.content_epochs;
                let can_fast_insert =
                    roots_are_canonical && !cache_state.saw_reparse.load(Ordering::Relaxed);
                if can_fast_insert && ticket.watcher.is_unchanged(reset, mutation) {
                    ticket.bytes = batch_bytes;
                    ticket.binaries = batch_bins;
                    ticket.store_preloads(cache);
                } else if !can_fast_insert || batch_bytes.len() <= 64 {
                    cache.put_file_bytes_batch(batch_bytes);
                    cache.put_binary_batch(batch_bins);
                }
            }
        }
        if record_tree_multi && can_publish {
            // Roots are disjoint. Use component prefixes, not string prefixes
            // (e.g. "src" cannot own a file under "src-extra").
            let owner = |path: &Path| deduped_roots.iter().position(|r| path.starts_with(r));
            let all_entries = collected_tree.into_inner();
            let mut incomplete = false;
            for mut entry in all_entries {
                let Some(idx) = owner(&entry.abs_path) else {
                    // Never publish a partial tree from an ambiguous walk.
                    incomplete = true;
                    break;
                };
                if ctx.stats.abort_flag.load(Ordering::Relaxed) {
                    incomplete = true;
                    break;
                }
                let ticket = &mut multi_tickets[idx];
                let Ok(rel) = entry.abs_path.strip_prefix(ticket.root) else {
                    incomplete = true;
                    break;
                };
                entry.rel_path = if rel.as_os_str().is_empty() {
                    ".".to_string()
                } else {
                    crate::shell::display_separators(&rel.to_string_lossy())
                };
                ticket.entries.push(entry);
            }
            if !incomplete {
                for ticket in &mut multi_tickets {
                    if ctx.stats.abort_flag.load(Ordering::Relaxed) {
                        break;
                    }
                    let root = std::slice::from_ref(ticket.root);
                    // A sibling with ignore rules can disable the default exclusions
                    // for this walk, but must not change this root's standalone tree.
                    if !apply_default_noise && cfg.apply_default_noise(root) {
                        continue;
                    }
                    let skipped = Self::count_skipped_root(
                        root,
                        cfg.hidden,
                        cfg.no_ignore,
                        apply_default_noise,
                    );
                    ticket.store_tree(cache, cfg, skipped, apply_default_noise);
                }
                if cache_small_bytes && !ctx.stats.abort_flag.load(Ordering::Relaxed) {
                    let (batch_bytes, batch_bins) = take_preloads();
                    if check_multi && !cache_state.saw_reparse.load(Ordering::Relaxed) {
                        for item in batch_bytes {
                            if ctx.stats.abort_flag.load(Ordering::Relaxed) {
                                break;
                            }
                            if let Some(idx) = owner(&item.0) {
                                multi_tickets[idx].bytes.push(item);
                            }
                        }
                        for item in batch_bins {
                            if ctx.stats.abort_flag.load(Ordering::Relaxed) {
                                break;
                            }
                            if let Some(idx) = owner(&item.0) {
                                multi_tickets[idx].binaries.push(item);
                            }
                        }
                        for ticket in &mut multi_tickets {
                            if ctx.stats.abort_flag.load(Ordering::Relaxed) {
                                break;
                            }
                            ticket.store_preloads(cache);
                        }
                    } else {
                        cache.put_file_bytes_batch(batch_bytes);
                        cache.put_binary_batch(batch_bins);
                    }
                }
            }
        }
        #[cfg(windows)]
        drop(lead_guard);

        VisitOutcome {
            errors: errs,
            skipped_ignored,
            aborted: aborted || ctx.stats.abort_flag.load(Ordering::Relaxed),
        }
    }
}

// ============================================================================
// Built-in: `rg` / `grep` (parallel `WorkspaceWalk` + `grep-searcher` + `grep-regex`)
// ============================================================================

// The two dialects share most long options. -I changes meaning, -r and the
// options for file names are grep-only, and -E selects an encoding in rg but
// extended regular expressions in grep.
const fn search_flags(is_rg: bool) -> [FlagSpec; 42] {
    let (recursive, extended, encoding) = if is_rg {
        (None, None, Some('E'))
    } else {
        (Some('r'), Some('E'), None)
    };
    let (include, exclude, exclude_dir) = if is_rg {
        (None, None, None)
    } else {
        (Some("include"), Some("exclude"), Some("exclude-dir"))
    };
    [
        FlagSpec::flag("ignore_case", Some('i'), Some("ignore-case")),
        FlagSpec::flag("smart_case", Some('S'), Some("smart-case")),
        FlagSpec::flag("case_sensitive", Some('s'), Some("case-sensitive")),
        FlagSpec::flag("fixed_strings", Some('F'), Some("fixed-strings")),
        FlagSpec::flag("line_regexp", Some('x'), Some("line-regexp")),
        FlagSpec::flag("word_regexp", Some('w'), Some("word-regexp")),
        FlagSpec::flag("invert_match", Some('v'), Some("invert-match")),
        FlagSpec::flag("line_number", Some('n'), Some("line-number")),
        FlagSpec::flag("no_line_number", Some('N'), Some("no-line-number")),
        FlagSpec::flag("files_with_matches", Some('l'), Some("files-with-matches")),
        FlagSpec::flag("count", Some('c'), Some("count")),
        FlagSpec::flag("counts", None, Some("counts")),
        FlagSpec::flag("files", None, Some("files")),
        FlagSpec::flag("quiet", Some('q'), Some("quiet")),
        FlagSpec::flag("only_matching", Some('o'), Some("only-matching")),
        FlagSpec::flag("hidden", Some('.'), Some("hidden")),
        FlagSpec::flag("no_ignore", Some('u'), Some("no-ignore")).with_aliases(&["no-ignore-vcs"]),
        FlagSpec::flag("with_filename", Some('H'), Some("with-filename")),
        FlagSpec::flag("no_filename", Some('h'), Some("no-filename")),
        FlagSpec::flag(if is_rg { "no_filename" } else { "ignore_binary" }, Some('I'), None),
        FlagSpec::flag("text", Some('a'), Some("text")),
        FlagSpec::flag("recursive", recursive, Some("recursive")),
        FlagSpec::flag("recursive", Some('R'), None),
        FlagSpec::flag("extended_regexp", extended, Some("extended-regexp")),
        FlagSpec::flag("heading", None, Some("heading")),
        FlagSpec::flag("no_heading", None, Some("no-heading")),
        FlagSpec::usize_range("max_columns", Some('M'), Some("max-columns"), 0, usize::MAX),
        FlagSpec::opt_str("color", None, Some("color")),
        FlagSpec::str("glob", Some('g'), Some("glob")),
        FlagSpec::str("type", Some('t'), Some("type")),
        FlagSpec::str("type_not", Some('T'), Some("type-not")),
        FlagSpec::u64_range("max_count", Some('m'), Some("max-count"), 0, u64::MAX),
        FlagSpec::usize_range("max_depth", None, Some("max-depth"), 0, usize::MAX),
        FlagSpec::usize_range("before_context", Some('B'), Some("before-context"), 0, usize::MAX),
        FlagSpec::usize_range("after_context", Some('A'), Some("after-context"), 0, usize::MAX),
        FlagSpec::usize_range("context", Some('C'), Some("context"), 0, usize::MAX),
        FlagSpec::str("regexp", Some('e'), Some("regexp")),
        FlagSpec::str("encoding", encoding, Some("encoding")),
        FlagSpec::flag("no_messages", None, Some("no-messages")),
        FlagSpec::str("include", None, include),
        FlagSpec::str("exclude", None, exclude),
        FlagSpec::str("exclude_dir", None, exclude_dir),
    ]
}

pub(super) const RG_FLAGS: &[FlagSpec] = &search_flags(true);
pub(super) const GREP_FLAGS: &[FlagSpec] = &search_flags(false);

pub(super) struct SearchCommand {
    pub is_rg: bool,
    pub ctx: ExecCtx,
}

impl ShellCommand for SearchCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.stats.used_builtin.store(true, Ordering::Relaxed);
        let is_rg = self.is_rg;
        let ctx = self.ctx.clone();
        async move {
            let args = arg_strings(&context.args);
            let cwd = context.state.cwd().clone();
            let env = context.state.env_vars().clone();
            let offered = context.stdin.clone();
            let (mut stdin, mut stdout) = filter_io(context.stdin, context.stdout, &ctx);
            let mut stderr = context.stderr;

            let code = tokio::task::spawn_blocking(move || {
                let idle = Cell::new(false);
                let result = run_search_sync(
                    is_rg,
                    &args,
                    &cwd,
                    &|| search_reads_stdin(Some(&offered), is_rg, &idle),
                    Some(&mut stdin),
                    Some(&mut stdout),
                    Some(&env),
                    &ctx,
                );
                if idle.get() {
                    let _ = stderr.write_all(IDLE_STDIN_NOTE.as_bytes());
                }
                match result {
                    Ok((code, out, err)) => {
                        if !out.is_empty() {
                            let _ = stdout.write_all(out.as_bytes());
                        }
                        if !err.is_empty() {
                            let _ = stderr.write_all(err.as_bytes());
                        }
                        code
                    }
                    Err((code, err)) => {
                        let _ = stderr.write_line(&err);
                        code
                    }
                }
            })
            .await
            .unwrap_or(2);
            ExecuteResult::from_exit_code(code)
        }
        .boxed_local()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MatchOutput {
    Lines,
    Spans,
    NonEmptySpans,
    /// `grep -ov`: a line that does not match has no matching part.
    Nothing,
}

impl MatchOutput {
    fn from_flags(only_matching: bool, basic_regexp: bool) -> Self {
        match (only_matching, basic_regexp) {
            (false, _) => Self::Lines,
            (true, false) => Self::Spans,
            (true, true) => Self::NonEmptySpans,
        }
    }
}

struct SearchSink<'a> {
    matcher: &'a grep_regex::RegexMatcher,
    /// Finds the spans of `grep -o` in a line that ends in CRLF, where GNU lets `.` match the CR.
    cr_matcher: Option<&'a grep_regex::RegexMatcher>,
    /// Lines keep the CR of their CRLF.
    keep_cr: bool,
    prefix_name: Option<&'a str>,
    heading: bool,
    header_written: bool,
    max_columns: Option<usize>,
    invert_match: bool,
    match_output: MatchOutput,
    quiet: bool,
    count_only: bool,
    files_with_matches: bool,
    line_nums: bool,
    out: &'a mut String,
    count: u64,
    found_any: Option<&'a AtomicBool>,
    abort_flag: Option<&'a AtomicBool>,
    binary_offset: Option<u64>,
}

fn limit_search_columns(text: &str, max_columns: Option<usize>) -> std::borrow::Cow<'_, str> {
    let Some(max_columns) = max_columns else {
        return std::borrow::Cow::Borrowed(text);
    };
    if text.char_indices().nth(max_columns).is_none() {
        return std::borrow::Cow::Borrowed(text);
    }
    if max_columns == 0 {
        return std::borrow::Cow::Borrowed("");
    }
    let end = text
        .char_indices()
        .nth(max_columns - 1)
        .map_or(text.len(), |(index, _)| index);
    std::borrow::Cow::Owned(format!("{}…", &text[..end]))
}

#[derive(Clone, Copy)]
struct SearchLineFormat<'a> {
    prefix_name: Option<&'a str>,
    heading: bool,
    line_nums: bool,
}

fn append_search_line(
    out: &mut String,
    format: SearchLineFormat<'_>,
    header_written: &mut bool,
    line_number: u64,
    text: &str,
    context: bool,
) {
    if format.heading {
        if !*header_written {
            if let Some(path) = format.prefix_name {
                let _ = writeln!(out, "{path}");
            }
            *header_written = true;
        }
        match (format.line_nums, context) {
            (true, false) => {
                let _ = writeln!(out, "{line_number}:{text}");
            }
            (true, true) => {
                let _ = writeln!(out, "{line_number}-{text}");
            }
            (false, _) => {
                let _ = writeln!(out, "{text}");
            }
        }
        return;
    }
    match (format.prefix_name, format.line_nums, context) {
        (Some(path), true, false) => {
            let _ = writeln!(out, "{path}:{line_number}:{text}");
        }
        (Some(path), false, false) => {
            let _ = writeln!(out, "{path}:{text}");
        }
        (None, true, false) => {
            let _ = writeln!(out, "{line_number}:{text}");
        }
        (None, false, false) => {
            let _ = writeln!(out, "{text}");
        }
        (Some(path), true, true) => {
            let _ = writeln!(out, "{path}-{line_number}-{text}");
        }
        (Some(path), false, true) => {
            let _ = writeln!(out, "{path}-{text}");
        }
        (None, true, true) => {
            let _ = writeln!(out, "{line_number}-{text}");
        }
        (None, false, true) => {
            let _ = writeln!(out, "{text}");
        }
    }
}

fn trim_crlf_bytes(mut s: &[u8]) -> &[u8] {
    while s.last().is_some_and(|&b| b == b'\n' || b == b'\r') {
        s = &s[..s.len() - 1];
    }
    s
}

impl SearchSink<'_> {
    /// A line as it is printed, without its line end.
    fn printed<'b>(&self, line: &'b [u8]) -> &'b [u8] {
        if self.keep_cr {
            line.strip_suffix(b"\n").unwrap_or(line)
        } else {
            trim_crlf_bytes(line)
        }
    }
}

impl Sink for SearchSink<'_> {
    type Error = io::Error;

    fn matched(
        &mut self,
        _searcher: &grep_searcher::Searcher,
        mat: &SinkMatch<'_>,
    ) -> Result<bool, Self::Error> {
        if self.abort_flag.is_some_and(|f| f.load(Ordering::Relaxed)) {
            return Ok(false);
        }
        self.count += 1;
        if let Some(flag) = self.found_any {
            flag.store(true, Ordering::Relaxed);
        }
        if self.quiet || self.files_with_matches {
            return Ok(false);
        }
        if self.count_only || self.match_output == MatchOutput::Nothing {
            return Ok(true);
        }
        let line_bytes = self.printed(mat.bytes());
        let lnum = mat.line_number().unwrap_or(0);
        if self.match_output != MatchOutput::Lines && !self.invert_match {
            // Our `$` also matches before the CR, and GNU's does not. Then only `matcher` finds it;
            // an empty match behind the CR is no reason to stop looking.
            let has_text = |matcher: &grep_regex::RegexMatcher| {
                let mut found = false;
                let _ = matcher.find_iter(line_bytes, |m| {
                    found = !m.is_empty();
                    !found
                });
                found
            };
            let (matcher, line_bytes) = self
                .cr_matcher
                .filter(|matcher| line_bytes.ends_with(b"\r") && has_text(matcher))
                .map_or_else(|| (self.matcher, trim_crlf_bytes(line_bytes)), |matcher| (matcher, line_bytes));
            let prefix_name = self.prefix_name;
            let heading = self.heading;
            let mut header_written = self.header_written;
            let max_columns = self.max_columns;
            let line_nums = self.line_nums;
            let out = &mut *self.out;
            let skip_empty = self.match_output == MatchOutput::NonEmptySpans;
            let _ = matcher.find_iter(line_bytes, |m| {
                // A zero-width BRE still selects the line and sets the exit status.
                // Only suppress its output, including any line number or file prefix.
                if skip_empty && m.is_empty() {
                    return true;
                }
                let snip = String::from_utf8_lossy(&line_bytes[m.start()..m.end()]);
                let snip = limit_search_columns(&snip, max_columns);
                append_search_line(
                    out,
                    SearchLineFormat {
                        prefix_name,
                        heading,
                        line_nums,
                    },
                    &mut header_written,
                    lnum,
                    &snip,
                    false,
                );
                true
            });
            self.header_written = header_written;
        } else {
            let text = String::from_utf8_lossy(line_bytes);
            let text = limit_search_columns(&text, self.max_columns);
            append_search_line(
                self.out,
                SearchLineFormat {
                    prefix_name: self.prefix_name,
                    heading: self.heading,
                    line_nums: self.line_nums,
                },
                &mut self.header_written,
                lnum,
                &text,
                false,
            );
        }
        Ok(true)
    }

    fn context(
        &mut self,
        _searcher: &grep_searcher::Searcher,
        ctx: &SinkContext<'_>,
    ) -> Result<bool, Self::Error> {
        if self.quiet
            || self.count_only
            || self.files_with_matches
            || self.match_output != MatchOutput::Lines
        {
            return Ok(true);
        }
        if !matches!(ctx.kind(), SinkContextKind::Before | SinkContextKind::After) {
            return Ok(true);
        }
        let line_bytes = self.printed(ctx.bytes());
        let text = String::from_utf8_lossy(line_bytes);
        let text = limit_search_columns(&text, self.max_columns);
        let lnum = ctx.line_number().unwrap_or(0);
        append_search_line(
            self.out,
            SearchLineFormat {
                prefix_name: self.prefix_name,
                heading: self.heading,
                line_nums: self.line_nums,
            },
            &mut self.header_written,
            lnum,
            &text,
            true,
        );
        Ok(true)
    }

    fn context_break(&mut self, _searcher: &grep_searcher::Searcher) -> Result<bool, Self::Error> {
        if !self.quiet
            && !self.count_only
            && !self.files_with_matches
            && self.match_output == MatchOutput::Lines
        {
            self.out.push_str("--\n");
        }
        Ok(true)
    }

    fn finish(
        &mut self,
        _searcher: &grep_searcher::Searcher,
        finish: &SinkFinish,
    ) -> Result<(), Self::Error> {
        self.binary_offset = finish.binary_byte_offset();
        Ok(())
    }
}

fn build_searcher(
    bin_det: BinaryDetection,
    invert_match: bool,
    before_ctx: usize,
    after_ctx: usize,
    max_count: Option<u64>,
    grep_encoding: Option<grep_searcher::Encoding>,
    bom_sniffing: bool,
) -> grep_searcher::Searcher {
    let mut b = SearcherBuilder::new();
    b.binary_detection(bin_det)
        .line_terminator(grep_matcher::LineTerminator::crlf())
        .line_number(true)
        .invert_match(invert_match)
        .before_context(before_ctx)
        .after_context(after_ctx)
        .max_matches(max_count)
        .bom_sniffing(bom_sniffing);
    if grep_encoding.is_some() {
        b.encoding(grep_encoding);
    }
    b.build()
}

fn format_count_line(name: &str, count: u64, show_prefix: bool) -> String {
    if show_prefix {
        format!("{name}:{count}\n")
    } else {
        format!("{count}\n")
    }
}

fn search_exit_code(found: bool, quiet: bool, had_error: bool) -> i32 {
    if had_error && !(quiet && found) {
        2
    } else {
        i32::from(!found)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CaseMode {
    Sensitive,
    Insensitive,
    Smart,
}

impl CaseMode {
    fn apply(self, builder: &mut RegexMatcherBuilder) {
        match self {
            Self::Sensitive => {}
            Self::Insensitive => {
                builder.case_insensitive(true);
            }
            Self::Smart => {
                builder.case_smart(true);
            }
        }
    }
}

/// Whether the start of the input shows text in `utf16`, the fallback encoding.
fn is_utf16_text(bytes: &[u8], utf16: Option<&'static encoding_rs::Encoding>, text_mode: bool) -> bool {
    let complete = bytes.len() <= FALLBACK_PROBE_BYTES;
    let head = &bytes[..bytes.len().min(FALLBACK_PROBE_BYTES)];
    utf16.is_some_and(|encoding| probe_needs_fallback(head, complete, encoding, text_mode))
}

fn has_utf16_bom(bytes: &[u8]) -> bool {
    encoding_rs::Encoding::for_bom(bytes).is_some_and(|(encoding, _)| is_utf16_encoding(encoding))
}

/// Decodes a whole file to be searched. `None` leaves it as it is.
fn decode_file(raw: &[u8], lines: Option<&BlockDecoder>) -> Option<String> {
    let lines = lines.filter(|_| !has_utf16_bom(raw) && std::str::from_utf8(raw).is_err())?;
    lines.clone().decode_for_search(raw)
}

/// Input that is decoded piece by piece while it is searched, see [`BlockDecoder`].
/// Each `read` fills its buffer up to the end of the input, as if it came straight from
/// a file, because the searcher looks for NUL bytes read by read.
struct DecodedInput<R> {
    input: R,
    /// `None` hands out the input as it is.
    lines: Option<BlockDecoder>,
    text_mode: bool,
    /// What `read` hands out next.
    block: Vec<u8>,
    pos: usize,
    /// Input after `block` that cannot be decoded yet.
    rest: Vec<u8>,
    /// All input has been read.
    ended: bool,
    /// The input is in the fallback encoding UTF-16, which the searcher has to decode.
    is_utf16: bool,
}

/// Length of the part of `bytes` that can be decoded before the next bytes are known: the
/// whole lines, and the start of another one if that is ASCII.
fn decodable_len(bytes: &[u8]) -> usize {
    let line = memchr::memrchr(b'\n', bytes).map_or(0, |at| at + 1);
    if bytes[line..].is_ascii() { bytes.len() } else { line }
}

impl<R: Read> DecodedInput<R> {
    fn new(
        mut input: R,
        utf16: Option<&'static encoding_rs::Encoding>,
        lines: Option<&BlockDecoder>,
        text_mode: bool,
    ) -> io::Result<Self> {
        let has_fallback = utf16.is_some() || lines.is_some();
        let head_len = if has_fallback { FALLBACK_PROBE_BYTES + 1 } else { 0 };
        let mut head = vec![0; head_len];
        let read = read_up_to(&mut input, &mut head)?;
        head.truncate(read);
        Ok(Self {
            input,
            lines: lines.filter(|_| !has_utf16_bom(&head)).cloned(),
            text_mode,
            block: Vec::new(),
            pos: 0,
            ended: read < head_len,
            is_utf16: is_utf16_text(&head, utf16, text_mode),
            rest: head,
        })
    }

    /// Moves on to the next block, which starts with `rest`.
    fn fill(&mut self) -> io::Result<()> {
        self.pos = 0;
        self.block.clear();
        std::mem::swap(&mut self.block, &mut self.rest);
        // Only new bytes are searched. A block that was read before is part of a line
        // without an end, and not ASCII.
        let mut seen = 0;
        while self.lines.is_some() && !self.ended {
            let len = match memchr::memrchr(b'\n', &self.block[seen..]) {
                Some(at) => seen + at + 1,
                None if seen == 0 => decodable_len(&self.block),
                None => 0,
            };
            if len > 0 {
                self.rest.extend_from_slice(&self.block[len..]);
                self.block.truncate(len);
                break;
            }
            if !self.text_mode && memchr::memchr(0, &self.block[seen..]).is_some() {
                // Binary data without lines. No need to collect it all.
                self.lines = None;
                break;
            }
            seen = self.block.len();
            self.block.resize(seen + FALLBACK_PROBE_BYTES, 0);
            let read = read_up_to(&mut self.input, &mut self.block[seen..])?;
            self.block.truncate(seen + read);
            self.ended = read < FALLBACK_PROBE_BYTES;
        }
        if let Some(text) = self.lines.as_mut().and_then(|lines| lines.decode_for_search(&self.block)) {
            self.block = text.into_bytes();
        }
        Ok(())
    }

    /// Reads straight into `buf`, and returns how much of it need not be decoded. The
    /// other bytes become `block` and `rest`.
    fn read_utf8(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = read_up_to(&mut self.input, buf)?;
        self.ended = read < buf.len();
        let Some(lines) = &mut self.lines else {
            return Ok(read);
        };
        let len = if self.ended { read } else { decodable_len(&buf[..read]) };
        self.rest.extend_from_slice(&buf[len..read]);
        let Some(text) = lines.decode_for_search(&buf[..len]) else {
            return Ok(len);
        };
        self.block = text.into_bytes();
        self.pos = 0;
        Ok(0)
    }
}

impl<R: Read> Read for DecodedInput<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut filled = 0;
        while filled < buf.len() {
            let free = &mut buf[filled..];
            if self.pos < self.block.len() {
                let n = (&self.block[self.pos..]).read(free)?;
                self.pos += n;
                filled += n;
            } else if !self.rest.is_empty() {
                self.fill()?;
            } else if self.ended {
                break;
            } else {
                filled += self.read_utf8(free)?;
            }
        }
        Ok(filled)
    }
}

#[allow(clippy::too_many_arguments)]
fn search_one_file(
    path: &Path,
    display: &str,
    preloaded_bytes: Option<Arc<Vec<u8>>>,
    is_explicit: bool,
    watched: bool,
    matcher: &grep_regex::RegexMatcher,
    cr_matcher: Option<&grep_regex::RegexMatcher>,
    keep_cr: bool,
    active_searcher: &mut grep_searcher::Searcher,
    utf16_searcher: Option<&mut grep_searcher::Searcher>,
    invert_match: bool,
    match_output: MatchOutput,
    quiet: bool,
    count_only: bool,
    files_with_matches: bool,
    show_prefix: bool,
    heading: bool,
    max_columns: Option<usize>,
    line_nums: bool,
    text_mode: bool,
    encoding_mode: EncodingMode,
    utf16: Option<&'static encoding_rs::Encoding>,
    lines: Option<&BlockDecoder>,
    found_any: &AtomicBool,
    abort_flag: &AtomicBool,
) -> Result<Option<String>, io::Error> {
    let mut file_out = String::new();
    let prefix_opt = if show_prefix { Some(display) } else { None };
    let mut sink = SearchSink {
        matcher,
        cr_matcher,
        keep_cr,
        prefix_name: prefix_opt,
        heading,
        header_written: false,
        max_columns,
        invert_match,
        match_output,
        quiet,
        count_only,
        files_with_matches,
        line_nums,
        out: &mut file_out,
        count: 0,
        found_any: Some(found_any),
        abort_flag: Some(abort_flag),
        binary_offset: None,
    };

    let bytes_opt = if let Some(b) = preloaded_bytes {
        Some(b)
    } else if watched {
        match workspace_cache::global().read_or_probe_for_search(path, text_mode)? {
            SearchReadResult::SkipBinary => return Ok(None),
            SearchReadResult::Bytes(b) => Some(b),
            SearchReadResult::StreamFromDisk => None,
        }
    } else {
        None
    };

    if let Some(raw) = bytes_opt {
        let text = decode_file(&raw, lines);
        let is_utf16 = is_utf16_text(&raw, utf16, text_mode);
        let bytes = text.as_ref().map_or(raw.as_slice(), |text| text.as_bytes());
        let can_fast_reject = !is_explicit
            && !invert_match
            && !is_utf16
            && !matches!(encoding_mode, EncodingMode::Explicit(_))
            && !bytes.starts_with(b"\xEF\xBB\xBF")
            && !(encoding_mode.bom_sniffing()
                && (bytes.starts_with(b"\xFF\xFE") || bytes.starts_with(b"\xFE\xFF")));
        if can_fast_reject && !matcher.is_match(bytes).unwrap_or(true) {
            return Ok(None);
        }
        let s = if is_utf16 {
            utf16_searcher.unwrap_or(active_searcher)
        } else {
            active_searcher
        };
        s.search_slice(matcher, bytes, &mut sink)?;
    } else if lines.is_none() && utf16.is_none() {
        active_searcher.search_path(matcher, path, &mut sink)?;
    } else {
        let input = DecodedInput::new(File::open(path)?, utf16, lines, text_mode)?;
        let s = if input.is_utf16 {
            utf16_searcher.unwrap_or(active_searcher)
        } else {
            active_searcher
        };
        s.search_reader(matcher, input, &mut sink)?;
    }

    let count = sink.count;
    let binary_offset = sink.binary_offset;
    if count > 0 {
        if files_with_matches {
            file_out = format!("{display}\n");
        } else if count_only {
            file_out = format_count_line(display, count, show_prefix);
        } else if !text_mode && is_explicit {
            if let Some(off) = binary_offset {
                file_out = if show_prefix {
                    format!("{display}: binary file matches (found \"\\0\" byte around offset {off})\n")
                } else {
                    format!("binary file matches (found \"\\0\" byte around offset {off})\n")
                };
            }
        }
        if !file_out.is_empty() {
            return Ok(Some(file_out));
        }
    }
    Ok(None)
}

const BRE_OPERATORS: [char; 10] = ['(', ')', '{', '}', '+', '?', '|', '^', '$', '*'];

/// Translates a POSIX basic regex (`grep`, `sed`) to Rust regex syntax.
/// In basic grep a quantifier at a branch start or after an anchor is a
/// literal, and can itself be repeated. Preserve Rust escapes.
pub(super) fn basic_regex_to_rust(pattern: &str) -> String {
    #[derive(PartialEq)]
    enum Prev {
        BranchStart,
        Anchor,
        Atom,
    }
    use Prev::{Anchor, Atom, BranchStart};

    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    let mut prev = BranchStart;
    let mut interval = false;
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                let Some(escaped) = chars.next() else {
                    out.push('\\');
                    break;
                };
                match escaped {
                    '(' | '|' => prev = BranchStart,
                    ')' => prev = Atom,
                    '+' | '?' if prev == Atom => {}
                    '{' if prev == Atom => interval = true,
                    '}' if interval => interval = false,
                    _ => {
                        out.push('\\');
                        prev = match escaped {
                            'b' | 'B' | 'A' | 'z' | '<' | '>' => Anchor,
                            _ => Atom,
                        };
                    }
                }
                out.push(escaped);
                // Keep Rust's braced properties, code points and word boundaries
                // intact. A boundary is still an anchor, not a repeatable atom.
                let rest = chars.as_str();
                let boundary = escaped == 'b'
                    && ["{start}", "{end}", "{start-half}", "{end-half}"]
                        .iter()
                        .any(|&suffix| rest.starts_with(suffix));
                let braced_atom =
                    matches!(escaped, 'p' | 'P' | 'x' | 'u' | 'U') && rest.starts_with('{');
                if boundary || braced_atom {
                    for c in chars.by_ref() {
                        out.push(c);
                        if c == '}' {
                            break;
                        }
                    }
                }
            }
            '[' => {
                chars = bracket_to_rust(chars.as_str(), false, &mut out).chars();
                prev = Atom;
            }
            '^' if prev == BranchStart => {
                prev = Anchor;
                out.push(ch);
            }
            '$' if chars.as_str().is_empty()
                || chars.as_str().starts_with(r"\|")
                || chars.as_str().starts_with(r"\)") =>
            {
                prev = Anchor;
                out.push(ch);
            }
            '*' if prev == Atom => out.push(ch),
            _ => {
                if BRE_OPERATORS.contains(&ch) {
                    out.push('\\');
                }
                out.push(ch);
                prev = Atom;
            }
        }
    }
    out
}

/// What the reader and the sink of a piped search share.
#[derive(Default)]
struct PipedSearch {
    /// Output that the reader prints before it waits for more input.
    out: RefCell<String>,
    /// Offset of the first NUL that makes the input binary.
    nul: Cell<Option<u64>>,
}

impl PipedSearch {
    fn found_nul(&self, offset: u64) {
        if self.nul.get().is_none() {
            self.nul.set(Some(offset));
            // Only a message is printed for binary input.
            self.out.borrow_mut().clear();
        }
    }
}

/// Piped input for `Searcher::search_reader`, which searches each block of lines
/// as it arrives.
struct PipedInput<'a, R, W> {
    blocks: LineBlocks<R>,
    /// `None` keeps all output for the caller.
    stdout: Option<W>,
    shared: &'a PipedSearch,
    /// The part of the input that `read` hands out next.
    block: Vec<u8>,
    pos: usize,
    /// `block` is the last one.
    ended: bool,
    /// Length of the input before `block`.
    offset: usize,
    /// The searcher looks for NUL bytes itself, and decodes the input or removes its
    /// byte order mark, because of an explicit encoding or such a mark.
    transcode: bool,
    bom_sniffing: bool,
    detection: BinaryDetection,
    /// The fallback encoding if it is UTF-16, else `lines` decodes.
    utf16: Option<&'static encoding_rs::Encoding>,
    lines: Option<BlockDecoder>,
    text_mode: bool,
}

impl<R: Read, W: Write> PipedInput<'_, R, W> {
    /// Moves on to the next block, which is empty at the end of the input.
    fn fill(&mut self) -> io::Result<()> {
        if let Some(stdout) = &mut self.stdout {
            let mut out = self.shared.out.borrow_mut();
            let written = if out.is_empty() { Ok(()) } else { stdout.write_all(out.as_bytes()) };
            written.map_err(|e| io::Error::new(e.kind(), format!("write error: {e}")))?;
            out.clear();
        }
        self.offset += std::mem::take(&mut self.block).len();
        self.pos = 0;
        let read_error = |e: io::Error| io::Error::new(e.kind(), format!("stdin read error: {e}"));
        let Some((block, tail)) = self.blocks.next().map_err(read_error)? else {
            self.ended = true;
            return Ok(());
        };
        if self.offset == 0 && self.bom_sniffing {
            self.transcode |= encoding_rs::Encoding::for_bom(block).is_some();
            if has_utf16_bom(block) {
                self.lines = None;
            }
        }

        // Only the start of the input decides whether it is binary, as in a file.
        // Binary lines further on count when they match.
        let window = FALLBACK_PROBE_BYTES.saturating_sub(self.offset);
        let mut binary_tail = memchr::memchr(0, &tail[..tail.len().min(window.saturating_sub(block.len()))]);
        if let Some(encoding) = self.utf16.filter(|_| !self.transcode) {
            // A block may end within a character.
            self.block = self.blocks.read_rest().map_err(read_error)?;
            binary_tail = None;
            if is_utf16_text(&self.block, self.utf16, self.text_mode) {
                let (text, _) = encoding.decode_without_bom_handling(&self.block);
                self.block = text.into_owned().into_bytes();
            }
        } else {
            let text = self.lines.as_mut().and_then(|lines| lines.decode_for_search(block));
            self.block = text.map_or_else(|| block.to_vec(), String::into_bytes);
        }
        if self.transcode {
            return Ok(());
        }
        if self.detection == BinaryDetection::none() {
            return Ok(());
        }
        let nul = memchr::memchr(0, &self.block[..self.block.len().min(window)]);
        if let Some(at) = nul.or(binary_tail.map(|at| self.block.len() + at)) {
            if self.detection == BinaryDetection::quit(0) {
                self.block.clear();
                self.ended = true;
            } else {
                self.shared.found_nul((self.offset + at) as u64);
            }
        }
        Ok(())
    }
}

impl<R: Read, W: Write> Read for PipedInput<'_, R, W> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos == self.block.len() && !self.ended {
            self.fill()?;
        }
        let n = (&self.block[self.pos..]).read(buf)?;
        self.pos += n;
        Ok(n)
    }
}

/// Hands the lines found by a [`SearchSink`] over to the [`PipedInput`].
struct PipedSink<'a> {
    lines: SearchSink<'a>,
    shared: &'a PipedSearch,
    /// The byte that marks a selected line as binary, unless the searcher looks for it.
    detection: BinaryDetection,
    max_count: Option<u64>,
    after_context: usize,
}

impl PipedSink<'_> {
    /// Looks for a NUL in a selected line. Returns whether the search goes on.
    fn check_binary(&self, offset: u64, line: &[u8]) -> bool {
        if self.detection == BinaryDetection::none() {
            return true;
        }
        if let Some(at) = memchr::memchr(0, line) {
            self.shared.found_nul(offset + at as u64);
            return self.detection != BinaryDetection::quit(0);
        }
        true
    }

    /// Takes over the text of a line. Returns whether the search goes on.
    fn finish_line(&mut self, after_match: bool) -> bool {
        if self.shared.nul.get().is_none() {
            self.shared.out.borrow_mut().push_str(self.lines.out);
        }
        self.lines.out.clear();
        // With `-v`, the searcher itself runs on after the last match and its
        // context, and prints or even panics where it should have stopped.
        if after_match && self.max_count.is_some_and(|max| self.lines.count >= max) {
            if self.after_context == 0 {
                return false;
            }
            self.after_context -= 1;
        }
        true
    }
}

impl Sink for PipedSink<'_> {
    type Error = io::Error;

    fn matched(&mut self, searcher: &grep_searcher::Searcher, mat: &SinkMatch<'_>) -> io::Result<bool> {
        if !self.check_binary(mat.absolute_byte_offset(), mat.bytes()) {
            return Ok(false);
        }
        let more = self.lines.matched(searcher, mat)? && self.finish_line(true);
        // One match is enough to report binary input.
        Ok(more && (self.lines.count_only || self.shared.nul.get().is_none()))
    }

    fn context(&mut self, searcher: &grep_searcher::Searcher, ctx: &SinkContext<'_>) -> io::Result<bool> {
        if !self.check_binary(ctx.absolute_byte_offset(), ctx.bytes()) {
            return Ok(false);
        }
        Ok(self.lines.context(searcher, ctx)? && self.finish_line(*ctx.kind() == SinkContextKind::After))
    }

    fn context_break(&mut self, searcher: &grep_searcher::Searcher) -> io::Result<bool> {
        self.lines.context_break(searcher)
    }

    fn binary_data(&mut self, _: &grep_searcher::Searcher, offset: u64) -> io::Result<bool> {
        self.shared.found_nul(offset);
        Ok(true)
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_search_sync(
    is_rg: bool,
    args: &[String],
    cwd: &Path,
    reads_stdin: &dyn Fn() -> bool,
    stdin: Option<&mut dyn Read>,
    stdout: Option<&mut dyn Write>,
    env: Option<&HashMap<OsString, OsString>>,
    ctx: &ExecCtx,
) -> Result<(i32, String, String), (i32, String)> {
    let stats = &ctx.stats;
    let cmd_name = if is_rg { "rg" } else { "grep" };
    let specs = if is_rg { RG_FLAGS } else { GREP_FLAGS };
    let parsed = PosixArgParser::parse(cmd_name, specs, args, ParseOptions::default())
        .map_err(|e| (2, e))?;

    let case_mode = match parsed.last_of(&["ignore_case", "case_sensitive", "smart_case"]) {
        Some("ignore_case") => CaseMode::Insensitive,
        Some("smart_case") => CaseMode::Smart,
        _ => CaseMode::Sensitive,
    };
    let fixed_strings = parsed.has("fixed_strings");
    let basic_regexp = !is_rg && !fixed_strings && !parsed.has("extended_regexp");
    let whole_line = parsed.has("line_regexp");
    let word_regexp = !whole_line && parsed.has("word_regexp");
    let invert_match = parsed.has("invert_match");
    let show_line_numbers = match parsed.last_of(&["line_number", "no_line_number"]) {
        Some("line_number") => Some(true),
        Some("no_line_number") => Some(false),
        _ => None,
    };
    let files_with_matches = parsed.has("files_with_matches");
    let count_only = parsed.has("count");
    let per_pattern_counts = parsed.has("counts");
    let files_mode = parsed.has("files");
    let recursive = parsed.has("recursive");
    let quiet = parsed.has("quiet");
    let no_messages = parsed.has("no_messages");
    let mut match_output = MatchOutput::from_flags(parsed.has("only_matching"), basic_regexp);
    if !is_rg && invert_match && match_output != MatchOutput::Lines {
        match_output = MatchOutput::Nothing;
    }
    let binary_mode = parsed.last_of(&["text", "ignore_binary"]);
    let text_mode = binary_mode == Some("text");
    let ignore_binary = !is_rg && binary_mode == Some("ignore_binary");
    let encoding_mode = if let Some(enc_name) = parsed.last_str("encoding") {
        resolve_encoding_mode(enc_name).map_err(|e| (2, format!("{cmd_name}: {e}")))?
    } else {
        EncodingMode::Auto
    };
    let hidden = if is_rg {
        parsed.has("hidden")
    } else {
        true
    };
    let no_ignore = if is_rg {
        parsed.has("no_ignore")
    } else {
        true
    };
    let force_heading = match parsed.last_of(&["with_filename", "no_filename"]) {
        Some("with_filename") => Some(true),
        Some("no_filename") => Some(false),
        _ => None,
    };
    let heading = is_rg && parsed.last_of(&["heading", "no_heading"]) == Some("heading");
    let max_columns = if is_rg {
        parsed.last_usize("max_columns")
    } else {
        None
    };
    let max_count = parsed.last_u64("max_count");
    let max_depth = parsed.last_usize("max_depth");
    let mut before_ctx: usize = 0;
    let mut after_ctx: usize = 0;
    for (id, val) in parsed.occurrences() {
        match (id, val) {
            ("before_context", ParsedValue::Usize(n)) => before_ctx = *n,
            ("after_context", ParsedValue::Usize(n)) => after_ctx = *n,
            ("context", ParsedValue::Usize(n)) => {
                before_ctx = *n;
                after_ctx = *n;
            }
            _ => {}
        }
    }
    let globs: Vec<String> = parsed.strs("glob").into_iter().map(str::to_string).collect();
    let mut types: Vec<String> = parsed
        .strs("type")
        .into_iter()
        .map(|t| t.to_ascii_lowercase())
        .collect();
    for t in parsed.strs("type_not") {
        types.push(format!("!{}", t.to_ascii_lowercase()));
    }
    let mut patterns: Vec<String> = parsed
        .strs("regexp")
        .into_iter()
        .map(str::to_string)
        .collect();
    let names = NameFilter::from_args(&parsed).map_err(|e| (2, format!("{cmd_name}: {e}")))?;
    let positional = parsed.into_positionals();

    let mut pos_iter = positional.into_iter();
    if !files_mode && patterns.is_empty() {
        let pat = pos_iter
            .next()
            .ok_or_else(|| (2, format!("{cmd_name}: missing search pattern")))?;
        patterns.push(pat);
    }
    let path_args: Vec<String> = pos_iter.collect();

    // Null operands are explicit empty files, not an implicit stdin or cwd.
    // Resolve all other paths normally before entering the shared walk.
    let names_stdin = !files_mode && path_args.iter().any(|p| is_stdin(p));
    if names_stdin && !path_args.iter().all(|p| is_stdin(p)) {
        return Err((2, format!("{cmd_name}: cannot search stdin and files in one command")));
    }
    // As in GNU, `grep -r` without a file searches the current directory in any case.
    let grep_cwd = !is_rg && path_args.is_empty() && recursive;
    let use_stdin = names_stdin || (!files_mode && path_args.is_empty() && !grep_cwd && reads_stdin());
    let path_error_code = if is_rg { 2 } else { 1 };
    let roots: Vec<PathBuf> = if use_stdin {
        Vec::new()
    } else if path_args.is_empty() {
        vec![ctx
            .resolve_path(cwd, ".", PathAccess::Read)
            .map_err(|m| (path_error_code, m))?]
    } else {
        path_args
            .iter()
            .filter(|p| !is_null_device(p))
            .map(|p| {
                let path = ctx.resolve_path(cwd, p, PathAccess::Read).map_err(|m| (path_error_code, m))?;
                // One that does not exist gets its error message in any case.
                let admitted = names.as_ref().is_none_or(|names| {
                    fs::metadata(&path).map_or(true, |meta| names.admits_operand(p, meta.is_dir()))
                });
                Ok(admitted.then_some(path))
            })
            .filter_map(Result::transpose)
            .collect::<Result<Vec<_>, _>>()?
    }
    .into_iter()
    .map(|p| if p.is_dir() { canonicalize_clean(&p).unwrap_or(p) } else { p })
    .collect();

    if files_mode {
        let walk_cfg = WalkConfig {
            roots: &roots,
            cwd,
            standard_filters: true,
            hidden,
            no_ignore,
            max_depth,
            globs: &globs,
            types: &types,
            names: names.as_ref(),
        };
        return run_rg_files(&walk_cfg, ctx);
    }

    let fallback_enc = if encoding_mode == EncodingMode::Auto {
        fallback_encoding_from_env_map(env)
    } else {
        None
    };

    // Decodes text that is in the fallback encoding, or mixes it with UTF-8, before the search.
    // UTF-16 cannot be split into lines, so the searcher does that one.
    let lines = fallback_enc.and_then(|_| BlockDecoder::for_search(env, text_mode));
    let utf16 = fallback_enc.filter(|encoding| is_utf16_encoding(encoding));

    // Keep original labels for --counts; plain patterns need no extra copies.
    let translated;
    let matcher_patterns = if basic_regexp && patterns.iter().any(|p| p.contains(BRE_OPERATORS) || p.contains('[')) {
        translated = patterns
            .iter()
            .map(|p| basic_regex_to_rust(p))
            .collect::<Vec<_>>();
        &translated
    } else if !is_rg && !fixed_strings && patterns.iter().any(|p| p.contains('[')) {
        translated = patterns.iter().map(|p| ere_to_rust(p, false)).collect();
        &translated
    } else {
        &patterns
    };
    if per_pattern_counts {
        return run_rg_counts(
            cwd,
            &roots,
            &patterns,
            matcher_patterns,
            fixed_strings,
            case_mode,
            word_regexp,
            whole_line,
            hidden,
            no_ignore,
            text_mode,
            encoding_mode,
            utf16,
            lines.as_ref(),
            no_messages,
            max_depth,
            &globs,
            &types,
            names.as_ref(),
            use_stdin,
            stdin,
            ctx,
        );
    }

    let mut builder = RegexMatcherBuilder::new();
    builder.fixed_strings(fixed_strings).whole_line(whole_line);
    builder.crlf(true);
    // Enable `(?m)` so `^` and `$` match every line boundary rather than whole-buffer ends.
    builder.multi_line(true);
    case_mode.apply(&mut builder);
    if word_regexp {
        builder.word(true);
    }
    let build = |builder: &RegexMatcherBuilder| {
        builder
            .build_many(matcher_patterns)
            .map_err(|e| (2, format!("{cmd_name}: invalid pattern: {e}")))
    };
    let matcher = build(&builder)?;
    let has_spans = match_output != MatchOutput::Lines && !invert_match;
    let cr_matcher = (!is_rg && has_spans)
        .then(|| build(builder.crlf(false)))
        .transpose()?;

    let explicit_grep_enc = match encoding_mode {
        EncodingMode::Explicit(enc) => to_grep_encoding(enc),
        EncodingMode::Auto | EncodingMode::None => None,
    };
    let bom_sniffing = encoding_mode.bom_sniffing();

    // Piped stdin search when no path arguments are given and stdin is connected
    if use_stdin {
        let show_prefix = force_heading == Some(true);
        let name = if is_rg { "<stdin>" } else { "(standard input)" };
        let line_nums = show_line_numbers.unwrap_or(false);
        let bin_det = if text_mode {
            BinaryDetection::none()
        } else if ignore_binary {
            BinaryDetection::quit(b'\x00')
        } else {
            BinaryDetection::convert(b'\x00')
        };
        let shared = PipedSearch::default();
        let mut no_input = io::empty();
        let mut input = PipedInput {
            blocks: LineBlocks::new(stdin.unwrap_or(&mut no_input)),
            stdout,
            shared: &shared,
            block: Vec::new(),
            pos: 0,
            ended: false,
            offset: 0,
            transcode: explicit_grep_enc.is_some(),
            bom_sniffing,
            detection: bin_det.clone(),
            utf16,
            lines,
            text_mode,
        };
        let mut lines = String::new();
        let mut sink = PipedSink {
            lines: SearchSink {
                matcher: &matcher,
                cr_matcher: cr_matcher.as_ref(),
                keep_cr: !is_rg,
                prefix_name: show_prefix.then_some(name),
                heading: false,
                header_written: false,
                max_columns,
                invert_match,
                match_output,
                quiet,
                count_only,
                files_with_matches,
                line_nums,
                out: &mut lines,
                count: 0,
                found_any: None,
                abort_flag: Some(&stats.abort_flag),
                binary_offset: None,
            },
            shared: &shared,
            detection: bin_det,
            max_count,
            after_context: after_ctx,
        };
        let search = || {
            input.fill()?;
            // The searcher waits for three bytes to look for a byte order mark, even
            // if it need not. One line can be shorter, so give it a mark to remove.
            let mut bom: &[u8] = b"\xEF\xBB\xBF";
            let mut detection = BinaryDetection::none();
            if input.transcode {
                bom = b"";
                std::mem::swap(&mut detection, &mut sink.detection);
            }
            let mut searcher = build_searcher(
                detection,
                invert_match,
                before_ctx,
                after_ctx,
                max_count,
                explicit_grep_enc,
                !input.transcode || bom_sniffing,
            );
            searcher.search_reader(&matcher, bom.chain(&mut input), &mut sink)
        };
        match search() {
            Ok(()) => {}
            // A reader that has seen enough (`| head`) is not worth a message.
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => return Ok((1, String::new(), String::new())),
            Err(e) => return Err((2, format!("{cmd_name}: {e}"))),
        }
        let match_count = sink.lines.count;
        let binary_offset = shared.nul.get();
        let mut out = shared.out.take();
        if quiet {
            return Ok((if match_count > 0 { 0 } else { 1 }, String::new(), String::new()));
        }
        if files_with_matches {
            if match_count > 0 {
                out = "(standard input)\n".to_string();
            }
        } else if count_only {
            out = format_count_line(name, match_count, show_prefix);
        } else if !text_mode && match_count > 0 {
            if let Some(off) = binary_offset {
                out = format!("binary file matches (found \"\\0\" byte around offset {off})\n");
            }
        }
        return Ok((if match_count > 0 { 0 } else { 1 }, out, String::new()));
    }

    if !is_rg && path_args.is_empty() && !grep_cwd {
        return Err((2, "grep: no input paths or stdin provided".to_string()));
    }

    let single_file = path_args.len() == 1 && roots.first().is_none_or(|r| r.is_file());
    let show_zero = !is_rg && count_only && !files_with_matches && !quiet;
    let show_prefix = force_heading.unwrap_or(heading || !single_file);
    let line_nums = show_line_numbers.unwrap_or(is_rg);

    let walk_cfg = WalkConfig {
        roots: &roots,
        cwd,
        standard_filters: is_rg,
        hidden,
        no_ignore,
        max_depth,
        globs: &globs,
        types: &types,
        names: names.as_ref(),
    };
    let ov_base = WorkspaceWalk::override_base(&roots, cwd);
    let ov = WorkspaceWalk::compile_overrides(ov_base, &globs).map_err(|e| (2, e))?;

    let results: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
    let search_errors: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let found_any = AtomicBool::new(false);
    let explicit_files: HashSet<PathBuf> = roots.iter().filter(|r| r.is_file()).cloned().collect();

    struct SearchWorkerState {
        local: Vec<(String, String)>,
        local_errs: Vec<String>,
        walk_searcher: grep_searcher::Searcher,
        explicit_searcher: Option<grep_searcher::Searcher>,
        utf16_searcher: Option<grep_searcher::Searcher>,
    }

    let visit_outcome = WorkspaceWalk::visit_entries_parallel(
        &walk_cfg,
        ctx,
        ov.as_ref(),
        !quiet,
        true,
        true,
        None,
        || {
            let walk_bin_det = if text_mode {
                BinaryDetection::none()
            } else {
                BinaryDetection::quit(b'\x00')
            };
            let walk_searcher = build_searcher(
                walk_bin_det.clone(),
                invert_match,
                before_ctx,
                after_ctx,
                max_count,
                explicit_grep_enc.clone(),
                bom_sniffing,
            );
            let explicit_searcher = if !text_mode && !ignore_binary && !explicit_files.is_empty() {
                Some(build_searcher(
                    BinaryDetection::convert(b'\x00'),
                    invert_match,
                    before_ctx,
                    after_ctx,
                    max_count,
                    explicit_grep_enc.clone(),
                    bom_sniffing,
                ))
            } else {
                None
            };
            let utf16_searcher = utf16.and_then(to_grep_encoding).map(|encoding| {
                build_searcher(
                    walk_bin_det,
                    invert_match,
                    before_ctx,
                    after_ctx,
                    max_count,
                    Some(encoding),
                    false,
                )
            });
            SearchWorkerState {
                local: Vec::new(),
                local_errs: Vec::new(),
                walk_searcher,
                explicit_searcher,
                utf16_searcher,
            }
        },
        |ws, entry, preloaded| {
            if quiet && found_any.load(Ordering::Relaxed) {
                return;
            }
            let is_explicit = explicit_files.contains(entry.abs_path);
            let active_searcher = if !text_mode && is_explicit {
                ws.explicit_searcher.as_mut().unwrap_or(&mut ws.walk_searcher)
            } else {
                &mut ws.walk_searcher
            };
            match search_one_file(
                entry.abs_path,
                &entry.rel_path,
                preloaded,
                is_explicit,
                // An explicit binary needs grep's offset report, not a directory
                // walk's SkipBinary sentinel. Preserve forced encoding as well.
                entry.watched
                    && (cfg!(windows)
                        || (!is_explicit && explicit_grep_enc.is_none() && fallback_enc.is_none())),
                &matcher,
                cr_matcher.as_ref(),
                !is_rg,
                active_searcher,
                ws.utf16_searcher.as_mut(),
                invert_match,
                match_output,
                quiet,
                count_only,
                files_with_matches,
                show_prefix,
                heading,
                max_columns,
                line_nums,
                text_mode,
                encoding_mode,
                utf16,
                lines.as_ref(),
                &found_any,
                &stats.abort_flag,
            ) {
                Ok(Some(chunk)) => ws.local.push((entry.rel_path.into_owned(), chunk)),
                Ok(None) if show_zero => {
                    let line = format_count_line(&entry.rel_path, 0, show_prefix);
                    ws.local.push((entry.rel_path.into_owned(), line));
                }
                Ok(None) => {}
                Err(err) => {
                    ws.local_errs.push(format!("{cmd_name}: {}: {err}\n", entry.rel_path));
                }
            }
        },
        |mut ws| {
            flush_batch(&results, &mut ws.local);
            flush_batch(&search_errors, &mut ws.local_errs);
        },
    );

    if visit_outcome.aborted || stats.abort_flag.load(Ordering::Relaxed) {
        return Ok((124, String::new(), String::new()));
    }

    let mut err_out = String::new();
    let mut had_io_error = !visit_outcome.errors.is_empty();
    for e in visit_outcome.errors {
        if !no_messages {
            err_out.push_str(&format!("{cmd_name}: {e}\n"));
        }
    }
    let errors = search_errors.into_inner();
    had_io_error |= !errors.is_empty();
    if !no_messages {
        for error in errors {
            err_out.push_str(&error);
        }
    }
    let code = search_exit_code(
        found_any.load(Ordering::Relaxed),
        quiet,
        had_io_error,
    );
    if quiet {
        let err_out = if is_rg { err_out } else { String::new() };
        return Ok((code, String::new(), err_out));
    }

    let mut collected = results.into_inner();
    if show_zero && roots.len() < path_args.len() {
        let admitted = |name: &str| names.as_ref().is_none_or(|names| names.admits_operand(name, false));
        for name in path_args.iter().filter(|name| is_null_device(name) && admitted(name)) {
            collected.push((name.clone(), format_count_line(name, 0, show_prefix)));
        }
    }
    collected.sort_by(|a, b| a.0.cmp(&b.0));
    let total_len: usize = collected.iter().map(|(_, chunk)| chunk.len()).sum();
    let mut out = String::with_capacity(total_len);
    for (_, chunk) in collected {
        out.push_str(&chunk);
    }

    Ok((code, out, err_out))
}

#[allow(clippy::too_many_arguments)]
fn run_rg_counts(
    cwd: &Path,
    roots: &[PathBuf],
    patterns: &[String],
    matcher_patterns: &[String],
    fixed_strings: bool,
    case_mode: CaseMode,
    word_regexp: bool,
    whole_line: bool,
    hidden: bool,
    no_ignore: bool,
    text_mode: bool,
    encoding_mode: EncodingMode,
    utf16: Option<&'static encoding_rs::Encoding>,
    lines: Option<&BlockDecoder>,
    no_messages: bool,
    max_depth: Option<usize>,
    globs: &[String],
    types: &[String],
    names: Option<&NameFilter>,
    has_stdin: bool,
    stdin: Option<&mut dyn Read>,
    ctx: &ExecCtx,
) -> Result<(i32, String, String), (i32, String)> {
    let mut counts = vec![0usize; patterns.len()];
    let all_lower = !patterns.iter().any(|p| p.chars().any(|c| c.is_uppercase()));
    let all_has_upper = patterns.iter().all(|p| p.chars().any(|c| c.is_uppercase()));
    let ac_ci = match case_mode {
        CaseMode::Insensitive => Some(true),
        CaseMode::Smart => {
            if all_lower {
                Some(true)
            } else if all_has_upper {
                Some(false)
            } else {
                None
            }
        }
        CaseMode::Sensitive => Some(false),
    };
    let all_ascii = patterns.iter().all(|p| p.is_ascii());
    let use_ac =
        fixed_strings && !word_regexp && !whole_line && ac_ci.is_some() && (ac_ci == Some(false) || all_ascii);
    let ac = if use_ac {
        let ci = ac_ci.unwrap();
        Some(
            AhoCorasick::builder()
                .ascii_case_insensitive(ci)
                .build(patterns)
                .map_err(|e| (2, format!("rg: {e}")))?,
        )
    } else {
        None
    };
    let matchers: Vec<grep_regex::RegexMatcher> = if ac.is_none() {
        patterns
            .iter()
            .zip(matcher_patterns)
            .map(|(label, pattern)| {
                let mut b = RegexMatcherBuilder::new();
                b.fixed_strings(fixed_strings).whole_line(whole_line);
                case_mode.apply(&mut b);
                if word_regexp {
                    b.word(true);
                }
                b.build(pattern)
                    .map_err(|e| (2, format!("rg: invalid pattern '{label}': {e}")))
            })
            .collect::<Result<Vec<_>, _>>()?
    } else {
        Vec::new()
    };

    let count_line = |raw_line: &[u8], acc: &mut [usize], seen: &mut [bool]| {
        let line = trim_crlf_bytes(raw_line);
        if let Some(ref automaton) = ac {
            seen.fill(false);
            for m in automaton.find_overlapping_iter(line) {
                let pid = m.pattern().as_usize();
                if !seen[pid] {
                    seen[pid] = true;
                    acc[pid] += 1;
                }
            }
        } else {
            for (idx, rm) in matchers.iter().enumerate() {
                if rm.is_match(line).unwrap_or(false) {
                    acc[idx] += 1;
                }
            }
        }
    };

    let mut err_out = String::new();
    if roots.is_empty() && has_stdin {
        if let Some(stdin) = stdin {
            let mut seen = vec![false; patterns.len()];
            DecodedInput::new(stdin, utf16, lines, text_mode)
                .and_then(|input| {
                    for_each_decoded_line(input, encoding_mode, utf16, text_mode, |line| {
                        count_line(line, &mut counts, &mut seen)
                    })
                })
                .map_err(|e| (2, format!("rg: {e}")))?;
        }
    } else if !roots.is_empty() {
        let walk_cfg = WalkConfig {
            roots,
            cwd,
            standard_filters: true,
            hidden,
            no_ignore,
            max_depth,
            globs,
            types,
            names,
        };
        let ov_base = WorkspaceWalk::override_base(roots, cwd);
        let ov = WorkspaceWalk::compile_overrides(ov_base, globs).map_err(|e| (2, e))?;
        let total_acc = Mutex::new(counts);
        let read_errors = Mutex::new(Vec::<String>::new());
        let n_pats = patterns.len();

        struct CountsWorkerState {
            local: Vec<usize>,
            seen: Vec<bool>,
            local_errs: Vec<String>,
        }

        let visit_outcome = WorkspaceWalk::visit_entries_parallel(
            &walk_cfg,
            ctx,
            ov.as_ref(),
            true,
            true,
            true,
            None,
            || CountsWorkerState {
                local: vec![0usize; n_pats],
                seen: vec![false; n_pats],
                local_errs: Vec::new(),
            },
            |ws, entry, preloaded| {
                let bytes_res = if let Some(b) = preloaded {
                    Ok(SearchReadResult::Bytes(b))
                } else if entry.watched
                    && (cfg!(windows)
                        || (lines.is_none() && utf16.is_none() && !matches!(encoding_mode, EncodingMode::Explicit(_))))
                {
                    workspace_cache::global().read_or_probe_for_search(entry.abs_path, text_mode)
                } else {
                    Ok(SearchReadResult::StreamFromDisk)
                };
                let res = match bytes_res {
                    Ok(SearchReadResult::SkipBinary) => Ok(()),
                    Ok(SearchReadResult::Bytes(raw)) => {
                        let text = decode_file(&raw, lines);
                        for_each_decoded_slice_line(
                            text.as_ref().map_or(raw.as_slice(), |text| text.as_bytes()),
                            encoding_mode,
                            utf16,
                            text_mode,
                            |line| count_line(line, &mut ws.local, &mut ws.seen),
                        );
                        Ok(())
                    }
                    Ok(SearchReadResult::StreamFromDisk) => File::open(entry.abs_path).and_then(|file| {
                        for_each_decoded_line(
                            DecodedInput::new(file, utf16, lines, text_mode)?,
                            encoding_mode,
                            utf16,
                            text_mode,
                            |line| count_line(line, &mut ws.local, &mut ws.seen),
                        )
                    }),
                    Err(err) => Err(err),
                };
                if let Err(err) = res {
                    ws.local_errs
                        .push(format!("rg: {}: {err}\n", entry.rel_path));
                }
            },
            |mut ws| {
                for (dst, src) in total_acc.lock().iter_mut().zip(ws.local) {
                    *dst += src;
                }
                flush_batch(&read_errors, &mut ws.local_errs);
            },
        );

        if visit_outcome.aborted || ctx.stats.abort_flag.load(Ordering::Relaxed) {
            return Ok((124, String::new(), String::new()));
        }
        counts = total_acc.into_inner();
        let mut had_io_error = !visit_outcome.errors.is_empty();
        for e in visit_outcome.errors {
            if !no_messages {
                err_out.push_str(&format!("rg: {e}\n"));
            }
        }
        let errs = read_errors.into_inner();
        if !errs.is_empty() {
            had_io_error = true;
            if !no_messages {
                for e in errs {
                    err_out.push_str(&e);
                }
            }
        }
        if ctx.stats.abort_flag.load(Ordering::Relaxed) {
            return Ok((124, String::new(), String::new()));
        }

        let mut out = String::new();
        let any = counts.iter().any(|&c| c > 0);
        for (pat, c) in patterns.iter().zip(counts.iter()) {
            out.push_str(&format!("{pat}\t{c}\n"));
        }
        return Ok((search_exit_code(any, false, had_io_error), out, err_out));
    }

    if ctx.stats.abort_flag.load(Ordering::Relaxed) {
        return Ok((124, String::new(), String::new()));
    }

    let mut out = String::new();
    let any = counts.iter().any(|&c| c > 0);
    for (pat, c) in patterns.iter().zip(counts.iter()) {
        out.push_str(&format!("{pat}\t{c}\n"));
    }
    Ok((search_exit_code(any, false, !err_out.is_empty()), out, err_out))
}

fn run_rg_files(
    walk_cfg: &WalkConfig<'_>,
    ctx: &ExecCtx,
) -> Result<(i32, String, String), (i32, String)> {
    let mut listing = FlatListing {
        accepts: &|_| true,
        separator: '\n',
        limit: None,
        rendered: None,
    };
    let outcome = WorkspaceWalk::collect_projected(walk_cfg, ctx, true, Some(&mut listing), |entry| {
        entry.rel_path.into_owned()
    })
    .map_err(|e| (2, e))?;
    if outcome.aborted {
        return Ok((124, String::new(), String::new()));
    }
    emit_skipped_hint(&ctx.stats, outcome.skipped_ignored, "--hidden --no-ignore");
    if let Some((out, _)) = listing.rendered {
        return Ok((
            search_exit_code(!out.is_empty(), false, false),
            out,
            String::new(),
        ));
    }
    let mut err_out = String::new();
    for e in outcome.errors {
        err_out.push_str(&format!("rg: {e}\n"));
    }
    let mut list = outcome.files;
    list.sort();
    let code = search_exit_code(!list.is_empty(), false, !err_out.is_empty());
    let mut out = list.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    Ok((code, out, err_out))
}

// ============================================================================
// Built-in: `fd` and `find`
// ============================================================================

pub(super) const FD_FLAGS: &[FlagSpec] = &[
    FlagSpec::flag("hidden", Some('H'), Some("hidden")),
    FlagSpec::flag("no_ignore", Some('I'), Some("no-ignore")),
    FlagSpec::flag("ignore_case", Some('i'), Some("ignore-case")),
    FlagSpec::flag("case_sensitive", Some('s'), Some("case-sensitive")),
    FlagSpec::flag("fixed_strings", Some('F'), Some("fixed-strings")),
    FlagSpec::flag("glob", Some('g'), Some("glob")),
    FlagSpec::flag("full_path", Some('p'), Some("full-path")),
    FlagSpec::flag("absolute_path", Some('a'), Some("absolute-path")),
    FlagSpec::flag("print0", Some('0'), Some("print0")),
    FlagSpec::flag("grouped", None, Some("grouped")),
    FlagSpec::flag("grouped", None, Some("compact")),
    FlagSpec::opt_str("color", None, Some("color")),
    FlagSpec::str("extension", Some('e'), Some("extension")),
    FlagSpec::str("type", Some('t'), Some("type")),
    FlagSpec::usize_range("max_depth", Some('d'), Some("max-depth"), 0, usize::MAX),
    FlagSpec::usize_range("max_results", None, Some("max-results"), 1, usize::MAX),
    FlagSpec::usize_range("limit", None, Some("limit"), 0, usize::MAX),
    FlagSpec::flag("max_one", Some('1'), None),
    FlagSpec::str("exclude", Some('E'), Some("exclude")),
];

pub(super) struct FdCommand {
    pub ctx: ExecCtx,
}

impl ShellCommand for FdCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.stats.used_builtin.store(true, Ordering::Relaxed);
        let ctx = self.ctx.clone();
        async move {
            let args = arg_strings(&context.args);
            let cwd = context.state.cwd().clone();
            let mut stdout = context.stdout;
            let mut stderr = context.stderr;
            let code = tokio::task::spawn_blocking(move || match run_fd_sync(&args, &cwd, &ctx) {
                Ok((code, out, err)) => {
                    if !err.is_empty() { let _ = stderr.write_all(err.as_bytes()); }
                    if !out.is_empty() {
                        let _ = stdout.write_all(out.as_bytes());
                    }
                    code
                }
                Err(e) => {
                    let _ = stderr.write_line(&format!("fd: {e}"));
                    if e.starts_with("[blocked by --root") { 1 } else { 2 }
                }
            })
            .await
            .unwrap_or(2);
            ExecuteResult::from_exit_code(code)
        }
        .boxed_local()
    }
}

pub(super) fn run_fd_sync(
    args: &[String],
    cwd: &Path,
    ctx: &ExecCtx,
) -> Result<(i32, String, String), String> {
    let parsed = PosixArgParser::parse("fd", FD_FLAGS, args, ParseOptions::default())
        .map_err(|e| e.strip_prefix("fd: ").unwrap_or(&e).to_string())?;

    let hidden = parsed.has("hidden");
    let no_ignore = parsed.has("no_ignore");
    let case_mode = match parsed.last_of(&["ignore_case", "case_sensitive"]) {
        Some("ignore_case") => CaseMode::Insensitive,
        Some("case_sensitive") => CaseMode::Sensitive,
        _ => CaseMode::Smart,
    };
    let fixed_strings = parsed.has("fixed_strings");
    let glob_mode = parsed.has("glob");
    let full_path = parsed.has("full_path");
    let absolute_path = parsed.has("absolute_path");
    let null_sep = parsed.has("print0");
    let grouped = parsed.has("grouped");
    let limit_won = matches!(
        parsed.last_of(&["max_results", "max_one", "limit"]),
        Some("limit")
    );
    let max_depth = parsed.last_usize("max_depth");
    let max_results = match parsed.last_of(&["max_results", "max_one", "limit"]) {
        Some("max_results") => parsed.last_usize("max_results"),
        Some("limit") => parsed.last_usize("limit"),
        Some("max_one") => Some(1),
        _ => None,
    };
    let exts: Vec<String> = parsed
        .strs("extension")
        .into_iter()
        .map(|v| v.trim_start_matches('.').to_ascii_lowercase())
        .collect();
    let mut types = Vec::new();
    for v in parsed.strs("type") {
        let Some(c) = v.chars().next().filter(|c| matches!(c, 'f' | 'd' | 'l')) else {
            return Err(format!("invalid --type '{v}' (expected f, d, or l)"));
        };
        if v.len() > 1 {
            return Err(format!("invalid --type '{v}' (expected f, d, or l)"));
        }
        types.push(c);
    }
    let excludes: Vec<String> = parsed
        .strs("exclude")
        .into_iter()
        .map(|v| {
            let norm = crate::shell::display_separators(v);
            if norm.starts_with('!') {
                norm
            } else {
                format!("!{norm}")
            }
        })
        .collect();
    let positional = parsed.into_positionals();

    let mut errors = String::new();
    let (pattern_opt, roots): (Option<String>, Vec<PathBuf>) = if positional.is_empty() {
        (None, vec![ctx.resolve_path(cwd, ".", PathAccess::Read)?])
    } else {
        let mut iter = positional.into_iter();
        let pat = iter.next().unwrap();
        let rest: Vec<PathBuf> = iter
            .filter_map(|p| match ctx.resolve_path(cwd, &p, PathAccess::Read) {
                Ok(path) => Some(path),
                Err(e) => { let _ = writeln!(errors, "fd: {e}"); None }
            }).collect();
        if rest.is_empty() && !errors.is_empty() { return Ok((1, String::new(), errors)); }
        let lone_dir_root: Option<PathBuf> = if rest.is_empty() {
            match ctx.resolve_path(cwd, &pat, PathAccess::Read) {
                Ok(p) if p.is_dir() => Some(p),
                _ => None,
            }
        } else {
            None
        };
        if let Some(dir_root) = lone_dir_root {
            (None, vec![dir_root])
        } else if rest.is_empty() {
            (Some(pat), vec![ctx.resolve_path(cwd, ".", PathAccess::Read)?])
        } else {
            (Some(pat), rest)
        }
    };
    let roots: Vec<PathBuf> = roots
        .into_iter()
        .map(|p| if p.is_dir() { canonicalize_clean(&p).unwrap_or(p) } else { p })
        .collect();

    let glob_ov = if glob_mode {
        if let Some(p) = &pattern_opt {
            let mut ob = OverrideBuilder::new("");
            ob.add(&crate::shell::display_separators(p))
                .map_err(|e| format!("invalid glob '{p}': {e}"))?;
            Some(ob.build().map_err(|e| format!("invalid glob '{p}': {e}"))?)
        } else {
            None
        }
    } else {
        None
    };

    let regex_matcher = if !glob_mode {
        if let Some(p) = &pattern_opt {
            let mut b = RegexMatcherBuilder::new();
            b.fixed_strings(fixed_strings);
            case_mode.apply(&mut b);
            Some(b.build(p).map_err(|e| format!("invalid pattern '{p}': {e}"))?)
        } else {
            None
        }
    } else {
        None
    };

    let walk_cfg = WalkConfig {
        roots: &roots,
        cwd,
        standard_filters: true,
        hidden,
        no_ignore,
        max_depth,
        globs: &excludes,
        types: &[],
        names: None,
    };
    let ov_base = WorkspaceWalk::override_base(&roots, cwd);
    let ov = WorkspaceWalk::compile_overrides(ov_base, &excludes)?;
    let matches = |target: &str, ext: &str, file: bool, dir: bool, link: bool| {
        if !types.is_empty()
            && !types.iter().any(|t| match t {
                'f' => file,
                'd' => dir,
                'l' => link,
                _ => false,
            })
        {
            return false;
        }
        if !exts.is_empty() && (!file || !exts.iter().any(|e| e == ext)) {
            return false;
        }
        if let Some(ref gp) = glob_ov {
            if !gp.matched(target, false).is_whitelist() {
                return false;
            }
        }
        regex_matcher
            .as_ref()
            .is_none_or(|rm| matches!(rm.is_match(target.as_bytes()), Ok(true)))
    };
    let terminator = if null_sep { '\0' } else { '\n' };
    let mut listing = FlatListing {
        accepts: &|e| {
            matches(
                &e.file_name,
                &e.ext_lower,
                e.is_file,
                e.is_dir,
                e.is_symlink,
            )
        },
        separator: terminator,
        limit: max_results,
        rendered: None,
    };
    // Full-path matching must see the rendered prefix. Absolute and grouped
    // output use different projections and stay on the general path too.
    // Filename glob/regex work also benefits from the existing parallel scan.
    let allow_flat = !full_path && !absolute_path && !grouped && pattern_opt.is_none();
    let matched: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let outcome = WorkspaceWalk::visit_entries_parallel(
        &walk_cfg,
        ctx,
        ov.as_ref(),
        false,
        false,
        false,
        allow_flat.then_some(&mut listing),
        Vec::<String>::new,
        |local, entry, _bytes| {
            let target = if full_path || entry.file_name.is_empty() {
                entry.rel_path.as_ref()
            } else {
                entry.file_name
            };
            if !matches(
                target,
                entry.ext_lower,
                entry.is_file,
                entry.is_dir,
                entry.is_symlink,
            ) {
                return;
            }
            local.push(if absolute_path {
                crate::shell::display_separators(&entry.abs_path.to_string_lossy())
            } else {
                entry.rel_path.into_owned()
            });
        },
        |mut local| flush_batch(&matched, &mut local),
    );
    if outcome.aborted {
        return Ok((124, String::new(), String::new()));
    }
    emit_skipped_hint(&ctx.stats, outcome.skipped_ignored, "-HI");
    let (mut out, more) = if let Some(rendered) = listing.rendered {
        rendered
    } else {
        let mut list = matched.into_inner();
        list.sort();
        let more = if let Some(limit) = max_results {
            let more = list.len().saturating_sub(limit);
            list.truncate(limit);
            more
        } else {
            0
        };
        let mut out = if grouped && !null_sep {
            let mut groups: std::collections::BTreeMap<&str, Vec<&str>> =
                std::collections::BTreeMap::new();
            for path in &list {
                let (dir, file) = path.rsplit_once('/').unwrap_or((".", path.as_str()));
                groups.entry(dir).or_default().push(file);
            }
            let mut out = String::new();
            for (dir, files) in groups {
                let _ = writeln!(out, "{dir}/: {}", files.join(", "));
            }
            out
        } else if null_sep {
            list.join("\0")
        } else {
            list.join("\n")
        };
        if !out.is_empty() && !out.ends_with(terminator) {
            out.push(terminator);
        }
        (out, more)
    };
    if more > 0 && limit_won {
        if null_sep {
            let _ = write!(out, "... (+{more} more)\0");
        } else {
            let _ = writeln!(out, "... (+{more} more)");
        }
    }
    for e in outcome.errors { let _ = writeln!(errors, "fd: {e}"); }
    Ok((i32::from(!errors.is_empty()), out, errors))
}

pub(super) struct FindCommand {
    pub ctx: ExecCtx,
}

impl ShellCommand for FindCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.stats.used_builtin.store(true, Ordering::Relaxed);
        let ctx = self.ctx.clone();
        async move {
            let args = arg_strings(&context.args);
            let cwd = context.state.cwd().clone();
            let env = context.state.env_vars().clone();
            let mut stdout = context.stdout;
            let mut stderr = context.stderr;
            let code = tokio::task::spawn_blocking(move || {
                match run_find_sync(&args, &cwd, &env, &ctx) {
                    Ok((code, out, err)) => {
                        if !out.is_empty() {
                            let _ = stdout.write_all(&out);
                        }
                        if !err.is_empty() {
                            let _ = stderr.write_all(&err);
                        }
                        code
                    }
                    Err(e) => {
                        let _ = stderr.write_line(&format!("find: {e}"));
                        if e.starts_with("[blocked by --root") { 1 } else { 2 }
                    }
                }
            })
            .await
            .unwrap_or(2);
            ExecuteResult::from_exit_code(code)
        }
        .boxed_local()
    }
}

/// Pre-scans `find` arguments for unsupported predicates so external fallback can run
/// before the built-in walks the filesystem.
pub(super) fn check_find_unsupported_expr(args: &[String]) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a.starts_with('-') || a == "!" {
            break;
        }
        i += 1;
    }
    // The built-in tests every entry before it acts on it.
    let (mut acted, mut negated) = (false, false);
    while i < args.len() {
        match args[i].as_str() {
            "!" | "-not" => {
                negated = !negated;
                i += 1;
            }
            "-a" | "-and" => i += 1,
            "-maxdepth" | "-mindepth" => i += 2,
            test @ ("-type" | "-name" | "-iname" | "-path") => {
                if acted {
                    return Some(format!("find: unsupported test '{test}' after an action"));
                }
                negated = false;
                i += 2;
            }
            action @ ("-print" | "-exec") if negated => {
                return Some(format!("find: unsupported negated action '{action}'"));
            }
            "-print" => {
                acted = true;
                i += 1;
            }
            "-exec" => {
                acted = true;
                i += 1;
                while i < args.len() && args[i] != ";" && args[i] != "+" {
                    i += 1;
                }
                i += 1;
            }
            other => return Some(format!("find: unsupported flag/expression '{other}'")),
        }
    }
    None
}

/// The pattern of `find -path`. On Windows `\` separates path components in it.
fn find_path_pattern(text: &str) -> Result<glob::Pattern, String> {
    if cfg!(unix) {
        return name_pattern(text);
    }
    let pattern = super::exec::glob_pattern(&[super::exec::EvalTextPart::Expanded(text.into())])?;
    glob::Pattern::new(&pattern).map_err(|e| e.to_string())
}

/// What `find` does with an entry that passed the tests. An action that fails for an
/// entry keeps the later ones from it.
enum FindAction {
    Print,
    /// `-exec prog args ;`
    Exec(String, Vec<String>),
    /// `-exec prog args +`
    ExecBatch(String, Vec<String>),
}

pub(super) fn run_find_sync(
    args: &[String],
    cwd: &Path,
    env: &HashMap<OsString, OsString>,
    ctx: &ExecCtx,
) -> Result<(i32, Vec<u8>, Vec<u8>), String> {
    if let Some(reason) = check_find_unsupported_expr(args) {
        return Err(reason.trim_start_matches("find: ").to_string());
    }
    let stats = &ctx.stats;
    let mut i = args.iter().position(|a| a.starts_with('-') || a == "!").unwrap_or(args.len());
    let start_points = &args[..i];
    let roots: Vec<&str> = if start_points.is_empty() { vec!["."] }
        else { start_points.iter().map(String::as_str).collect() };
    let mut max_depth: Option<usize> = None;
    let mut min_depth: usize = 0;
    let mut type_filter: Option<(bool, char)> = None;
    let mut name_filters: Vec<(bool, bool, glob::Pattern)> = Vec::new();
    let mut path_filters: Vec<(bool, glob::Pattern)> = Vec::new();
    let mut actions = Vec::new();

    let mut next_negated = false;
    while i < args.len() {
        let a = &args[i];
        match a.as_str() {
            "!" | "-not" => {
                next_negated = !next_negated;
                i += 1;
            }
            "-maxdepth" => {
                i += 1;
                let v = args.get(i).ok_or("-maxdepth requires a value")?;
                max_depth = Some(v.parse().map_err(|_| format!("invalid -maxdepth '{v}'"))?);
                next_negated = false;
                i += 1;
            }
            "-mindepth" => {
                i += 1;
                let v = args.get(i).ok_or("-mindepth requires a value")?;
                min_depth = v.parse().map_err(|_| format!("invalid -mindepth '{v}'"))?;
                next_negated = false;
                i += 1;
            }
            "-type" => {
                i += 1;
                let v = args.get(i).ok_or("-type requires a value")?;
                let c = v.chars().next().ok_or("empty -type")?;
                type_filter = Some((next_negated, c));
                next_negated = false;
                i += 1;
            }
            "-name" => {
                i += 1;
                let v = args.get(i).ok_or("-name requires a pattern")?;
                let pat =
                    name_pattern(v).map_err(|e| format!("invalid -name '{v}': {e}"))?;
                name_filters.push((next_negated, false, pat));
                next_negated = false;
                i += 1;
            }
            "-iname" => {
                i += 1;
                let v = args.get(i).ok_or("-iname requires a pattern")?;
                let pat = name_pattern(&v.to_ascii_lowercase())
                    .map_err(|e| format!("invalid -iname '{v}': {e}"))?;
                name_filters.push((next_negated, true, pat));
                next_negated = false;
                i += 1;
            }
            "-path" => {
                i += 1;
                let v = args.get(i).ok_or("-path requires a pattern")?;
                let pat =
                    find_path_pattern(v).map_err(|e| format!("invalid -path '{v}': {e}"))?;
                path_filters.push((next_negated, pat));
                next_negated = false;
                i += 1;
            }
            "-exec" => {
                i += 1;
                let mut cmd_parts = Vec::new();
                let mut batch_plus = false;
                while i < args.len() {
                    if args[i] == ";" {
                        break;
                    }
                    if args[i] == "+" {
                        batch_plus = true;
                        break;
                    }
                    cmd_parts.push(args[i].clone());
                    i += 1;
                }
                if i >= args.len() {
                    return Err("-exec missing ';' or '+' terminator".to_string());
                }
                if cmd_parts.is_empty() {
                    return Err("-exec missing command".to_string());
                }
                let prog = cmd_parts.remove(0);
                actions.push(if batch_plus {
                    FindAction::ExecBatch(prog, cmd_parts)
                } else {
                    FindAction::Exec(prog, cmd_parts)
                });
                i += 1;
            }
            "-print" => {
                actions.push(FindAction::Print);
                i += 1;
            }
            "-a" | "-and" => i += 1,
            other => return Err(format!("unsupported expression '{other}'")),
        }
    }

    // Unlike search, find must preserve repeated roots, emit depth-zero
    // directories, and honor -mindepth before -exec. Reuse the walker and
    // symlink fence, but not deduplicated or root-less directory snapshots.
    let permit = WalkPermit::acquire();
    let select = |entry: &ignore::DirEntry, root: &Path, spelling: &str| {
        let path = entry.path();
        if entry.depth() < min_depth
            || !WorkspaceWalk::permits_entry(ctx, cwd, path, entry.path_is_symlink())
        {
            return None;
        }
        if let Some((neg, kind)) = type_filter {
            let matched = entry.file_type().is_some_and(|ty| match kind {
                'f' => ty.is_file(),
                'd' => ty.is_dir(),
                'l' => ty.is_symlink(),
                _ => false,
            });
            if matched == neg {
                return None;
            }
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let mut lowercase = None;
        for (neg, insensitive, pattern) in &name_filters {
            let target: &str = if *insensitive {
                lowercase.get_or_insert_with(|| name.to_ascii_lowercase())
            } else {
                name
            };
            if pattern.matches(target) == *neg {
                return None;
            }
        }
        let suffix = crate::shell::display_separators(&path.strip_prefix(root).ok()?.to_string_lossy());
        let rel = if suffix.is_empty() { spelling.to_owned() }
            else { format!("{spelling}{}{suffix}", if spelling.ends_with('/') { "" } else { "/" }) };
        path_filters.iter().all(|(neg, pat)| pat.matches(&rel) != *neg).then_some(rel)
    };

    struct FlushFind<'a> {
        local: Vec<String>,
        shared: &'a Mutex<Vec<String>>,
    }
    impl Drop for FlushFind<'_> {
        fn drop(&mut self) {
            flush_batch(self.shared, &mut self.local);
        }
    }

    let out_paths = Mutex::new(Vec::new());
    let errors = Mutex::new(String::new());
    for raw in roots {
        if stats.abort_flag.load(Ordering::Relaxed) { break; }
        let root = match ctx.resolve_path(cwd, raw, PathAccess::Read) {
            Ok(path) => path,
            Err(e) => { let _ = writeln!(*errors.lock(), "find: {e}"); continue; }
        };
        let spelling = crate::shell::display_separators(raw);
        let wb = build_walk(std::slice::from_ref(&root), false, true, true, max_depth, false, permit.threads());
        wb.build_parallel().run(|| {
            let (select, root, spelling, errors) = (&select, &root, &spelling, &errors);
            let mut flush = FlushFind { local: Vec::new(), shared: &out_paths };
            Box::new(move |entry| {
                if stats.abort_flag.load(Ordering::Relaxed) { return WalkState::Quit; }
                match entry {
                    Ok(entry) => if let Some(path) = select(&entry, root, spelling) { flush.local.push(path); },
                    Err(e) => { let _ = writeln!(*errors.lock(), "find: {e}"); }
                }
                WalkState::Continue
            })
        });
    }
    let walk_err = errors.into_inner();
    let walk_code = i32::from(!walk_err.is_empty());
    drop(permit);

    if stats.abort_flag.load(Ordering::Relaxed) {
        return Ok((124, Vec::new(), Vec::new()));
    }
    let mut list = out_paths.into_inner();
    list.sort();

    if !matches!(actions.as_slice(), [] | [FindAction::Print]) {
        let mut overall_code = walk_code;
        let mut all_out = Vec::new();
        let mut all_err = walk_err.into_bytes();
        let mut run = |prog: &str, args: &[String], all_out: &mut Vec<u8>| {
            let (code, o, e, used_ext) = dispatch_subcommand(prog, args, cwd, env, ctx, None);
            if used_ext {
                stats.used_external.store(true, Ordering::Relaxed);
            }
            all_out.extend_from_slice(&o);
            all_err.extend_from_slice(&e);
            code
        };
        let mut batches = vec![Vec::new(); actions.len()];
        'entries: for item in &list {
            for (n, action) in actions.iter().enumerate() {
                if stats.abort_flag.load(Ordering::Relaxed) {
                    return Ok((124, all_out, all_err));
                }
                match action {
                    FindAction::Print => {
                        all_out.extend_from_slice(item.as_bytes());
                        all_out.push(b'\n');
                    }
                    FindAction::Exec(prog, tpl) => {
                        let full_args: Vec<String> = tpl.iter().map(|t| t.replace("{}", item)).collect();
                        let code = run(prog, &full_args, &mut all_out);
                        if code != 0 {
                            // Followed by another action, it is a test.
                            if n + 1 == actions.len() {
                                overall_code = code;
                            }
                            continue 'entries;
                        }
                    }
                    FindAction::ExecBatch(..) => batches[n].push(item.clone()),
                }
            }
        }
        for (action, list) in actions.iter().zip(&batches) {
            let FindAction::ExecBatch(prog, tpl) = action else { continue };
            const FIND_BATCH_CMD_BUDGET: usize = 16_384;
            let tpl_fixed_bytes: usize = tpl
                .iter()
                .filter(|t| t.as_str() != "{}")
                .map(|t| t.len() + 3)
                .sum::<usize>()
                + prog.len()
                + 16;
            let has_placeholder = tpl.iter().any(|t| t == "{}");
            let mut offset = 0usize;
            while offset < list.len() {
                if stats.abort_flag.load(Ordering::Relaxed) {
                    return Ok((124, all_out, all_err));
                }
                let mut used_bytes = tpl_fixed_bytes;
                let mut end = offset;
                while end < list.len() {
                    let arg_cost = list[end].len() + 3;
                    if end > offset && used_bytes.saturating_add(arg_cost) > FIND_BATCH_CMD_BUDGET {
                        break;
                    }
                    used_bytes = used_bytes.saturating_add(arg_cost);
                    end += 1;
                }
                let chunk = &list[offset..end];
                offset = end;

                let mut full_args = Vec::with_capacity(tpl.len() + chunk.len());
                if has_placeholder {
                    for t in tpl {
                        if t == "{}" {
                            full_args.extend(chunk.iter().cloned());
                        } else {
                            full_args.push(t.clone());
                        }
                    }
                } else {
                    full_args.extend(tpl.iter().cloned());
                    full_args.extend(chunk.iter().cloned());
                }
                let code = run(prog, &full_args, &mut all_out);
                if code != 0 {
                    overall_code = code;
                }
            }
        }
        return Ok((overall_code, all_out, all_err));
    }

    let mut out = list.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    Ok((walk_code, out.into_bytes(), walk_err.into_bytes()))
}

#[cfg(test)]
mod walk_cache_tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn fenced_walk_keeps_native_name_bytes() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let root = canonicalize_clean(Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap();
        let ctx = ExecCtx {
            stats: Arc::new(ExecStats::default()),
            root: Some(root.clone()),
            abort_event: None,
            allowed_read_files: Arc::new(Vec::new()),
            wrappers: 0,
        };
        let name = Path::new(OsStr::from_bytes(b"fastsh-fixture/walk-\xff"));
        let candidate = root.join(name);
        assert_eq!(
            ctx.checked_fenced_path(&root, &candidate, PathAccess::Read).as_deref(),
            Some(candidate.as_path())
        );
        assert!(WorkspaceWalk::permits_entry(&ctx, &root, name, true));
        assert!(WorkspaceWalk::permits_entry(&ctx, &root, &candidate, true));
    }

    #[cfg(windows)]
    #[test]
    fn component_comparison_preserves_native_wide_units() {
        use std::os::windows::ffi::OsStringExt;
        use crate::shell::fence::paths_equal_ci;

        let first = PathBuf::from(OsString::from_wide(&[0xd800]));
        let second = PathBuf::from(OsString::from_wide(&[0xd801]));
        assert!(paths_equal_ci(&first, &first));
        assert!(!paths_equal_ci(&first, &second));
    }

    #[cfg(windows)]
    #[test]
    fn nested_roots_overlap_across_the_verbatim_prefix_threshold() {
        for len in [239, 240] {
            let parent = format!(r"C:\{}", "x".repeat(len - 3));
            assert_eq!(parent.encode_utf16().count(), len);
            let child = format!(r"{parent}\y");
            assert!(child.encode_utf16().count() > 240);
            let extended = PathBuf::from(format!(r"\\?\{child}"));
            let sibling = PathBuf::from(format!(r"\\?\{parent}-peer"));
            let root = Path::new(&parent);
            assert!(WorkspaceWalk::roots_overlap(root, &extended));
            assert!(WorkspaceWalk::roots_overlap(&extended, root));
            assert!(!WorkspaceWalk::roots_overlap(root, &sibling));
        }

        let share = Path::new(r"\\server\share\src");
        assert!(WorkspaceWalk::roots_overlap(share, Path::new(r"\\?\UNC\SERVER\SHARE\Src\sub")));
        assert!(!WorkspaceWalk::roots_overlap(share, Path::new(r"\\?\UNC\server\other\src\sub")));
    }

    #[test]
    fn a_fence_omission_disqualifies_the_entire_walk_but_not_the_next_walk() {
        let state = WalkCacheState::default();
        assert!(state.can_publish(false, &[]));
        assert!(!state.can_publish(true, &[]));
        assert!(!state.can_publish(false, &["walk error".into()]));

        // A denied entry is skipped before recording any reparse metadata.
        std::thread::scope(|scope| {
            scope.spawn(|| state.fence_filtered.store(true, Ordering::Relaxed));
        });
        assert!(!state.can_publish(false, &[]));

        // A permitted link only rules out fast preloads, not tree reuse.
        let next = WalkCacheState::default();
        next.saw_reparse.store(true, Ordering::Relaxed);
        assert!(next.can_publish(false, &[]));
    }
}

#[cfg(test)]
mod flat_listing_tests {
    use super::*;

    fn entry(rel: &str) -> CachedFileEntry {
        CachedFileEntry {
            abs_path: PathBuf::from(rel),
            rel_path: rel.to_owned(),
            file_name: rel.rsplit('/').next().unwrap().to_owned(),
            ext_lower: "rs".into(),
            is_dir: false,
            is_file: true,
            is_symlink: false,
        }
    }

    #[test]
    fn grep_count_lines_keep_the_full_counter_width() {
        assert_eq!(format_count_line("log", u64::MAX, true), "log:18446744073709551615\n");
        assert_eq!(format_count_line("log", 1_u64 << 32, false), "4294967296\n");
    }

    #[test]
    fn borrowed_keys_match_formatted_stable_sort_and_limits() {
        let entries = [
            "z/x.rs",
            "naïve.rs",
            "a.rs",
            "/a.rs",
            "目录/b.rs",
            "a/foo.rs",
        ]
        .map(entry);
        for display in [
            DisplayPrefix::SameAsCwd,
            DisplayPrefix::UnderCwd("src/sub".into()),
            DisplayPrefix::External("C:/other".into()),
            DisplayPrefix::External("D:".into()),
        ] {
            for separator in ['\n', '\0'] {
                for limit in [None, Some(0), Some(1), Some(2), Some(100)] {
                    let listing = FlatListing {
                        accepts: &|e| e.file_name != "x.rs",
                        separator,
                        limit,
                        rendered: None,
                    };
                    let mut expected: Vec<_> = entries
                        .iter()
                        .filter(|e| (listing.accepts)(e))
                        .map(|e| display.format_rel(&e.rel_path).into_owned())
                        .collect();
                    expected.sort();
                    let n = expected.len();
                    expected.truncate(limit.unwrap_or(n));
                    let mut body = expected.join(&separator.to_string());
                    if !body.is_empty() {
                        body.push(separator);
                    }
                    let result =
                        listing.render(&entries, &display, &AtomicBool::new(false), |_| true);
                    assert_eq!(result, Some((body, n - expected.len())));
                }
            }
        }
    }

    #[test]
    fn unusual_keys_defer_to_original_visitor_and_abort_never_returns_partial_data() {
        let listing = FlatListing {
            accepts: &|_| true,
            separator: '\n',
            limit: None,
            rendered: None,
        };
        let abort = AtomicBool::new(false);
        let display = DisplayPrefix::SameAsCwd;
        for key in ["", ".", "/", "/."] {
            assert!(listing
                .render(&[entry(key)], &display, &abort, |_| true)
                .is_none());
        }
        let mut missing_name = entry("file");
        missing_name.file_name.clear();
        assert!(listing
            .render(&[missing_name], &display, &abort, |_| true)
            .is_none());
        assert_eq!(
            listing.render(&[], &display, &abort, |_| true),
            Some((String::new(), 0))
        );
        let result = listing.render(&[entry("a"), entry("b")], &display, &abort, |_| {
            abort.store(true, Ordering::Relaxed);
            true
        });
        assert_eq!(result, Some((String::new(), 0)));
    }

    #[test]
    fn abort_on_last_entry_does_not_return_a_truncation_note_or_trigger_fallback() {
        let abort = AtomicBool::new(false);
        let listing = FlatListing {
            accepts: &|_| true,
            separator: '\n',
            limit: Some(0),
            rendered: None,
        };
        let result = listing.render(&[entry("a")], &DisplayPrefix::SameAsCwd, &abort, |_| {
            abort.store(true, Ordering::Relaxed);
            true
        });
        assert_eq!(result, Some((String::new(), 0)));
    }

    #[test]
    fn cancelled_metadata_commands_report_timeout() {
        let ctx = ExecCtx {
            stats: Arc::new(ExecStats::default()),
            root: None,
            abort_event: None,
            allowed_read_files: Arc::new(Vec::new()),
            wrappers: 0,
        };
        ctx.stats.abort_flag.store(true, Ordering::Relaxed);
        let cwd = std::env::current_dir().unwrap();
        let fd = run_fd_sync(&[], &cwd, &ctx).unwrap();
        assert_eq!(fd, (124, String::new(), String::new()));
        let rg = run_search_sync(true, &["--files".into()], &cwd, &|| false, None, None, None, &ctx).unwrap();
        assert_eq!(rg, (124, String::new(), String::new()));
    }
}

#[cfg(test)]
mod mixed_encoding_tests {
    use super::*;

    /// Hands out at most `1` bytes per read, like a pipe.
    struct Pieces<'a>(&'a [u8], usize);
    impl Read for Pieces<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let len = buf.len().min(self.1);
            self.0.read(&mut buf[..len])
        }
    }

    fn run(argv: &[&str], cwd: &Path, input: Option<&mut dyn Read>, fallback: &str) -> String {
        let mut out = Vec::new();
        run_to(argv, cwd, input, fallback, &mut out);
        String::from_utf8(out).unwrap()
    }

    fn run_to(argv: &[&str], cwd: &Path, input: Option<&mut dyn Read>, fallback: &str, out: &mut dyn Write) {
        let ctx = ExecCtx {
            stats: Default::default(),
            root: None,
            abort_event: None,
            allowed_read_files: Default::default(),
            wrappers: 0,
        };
        let args: Vec<String> = argv[1..].iter().map(|arg| arg.to_string()).collect();
        let env = HashMap::from([("FASTSH_FALLBACK_ENCODING".into(), fallback.into())]);
        let (has_stdin, is_rg) = (input.is_some(), argv[0] == "rg");
        let (_, rest, err) =
            run_search_sync(is_rg, &args, cwd, &|| has_stdin, input, Some(&mut *out), Some(&env), &ctx).unwrap();
        assert_eq!(err, "", "{argv:?}");
        out.write_all(rest.as_bytes()).unwrap();
    }

    /// Lines with `@` are to be in GBK.
    fn encode(text: &str) -> Vec<u8> {
        text.split_inclusive('\n')
            .flat_map(|line| match line.strip_prefix('@') {
                Some(line) => encoding_rs::GBK.encode(line).0.into_owned(),
                None => line.as_bytes().to_vec(),
            })
            .collect()
    }

    #[test]
    fn search_decodes_only_the_lines_that_are_not_utf8() {
        let dir = std::env::temp_dir().join(format!("fastsh_mixed_search_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let utf8 = "构建模块 ok 12\nplain\n".repeat(3_000);
        let french = "le café a été fermé\nplain\n".repeat(5_000); // Without proof up to 64 KiB.
        let gbk = "@拒绝访问 ok\nplain\n".repeat(5_000);
        for text in [
            "构建完成 utf8\n@错误 gbk\n警告 target\n".to_string(),
            "@错误 gbk\r\n警告: 构建完成\r\n\r\n@文件 target".to_string(),
            "\u{FEFF}head\n@错误 target\n".to_string(),
            format!("{utf8}@错误 target\n构建\n"),
            format!("{french}@错误 target\nfermé\n"),
            format!("{gbk}警告: 构建完成 target\n@错误\n"),
        ] {
            let start: String = text.chars().take(9).collect();
            std::fs::write(dir.join("mixed"), encode(&text)).unwrap();
            std::fs::write(dir.join("utf8"), text.replace('@', "")).unwrap();
            let raw = std::fs::read(dir.join("mixed")).unwrap();
            let decoded = std::fs::read(dir.join("utf8")).unwrap();
            for argv in [
                &["grep", "target"][..],
                &["grep", "-n", "错误"],
                &["grep", "-c", "构建"],
                &["grep", "-n", "-C1", "target"],
                &["grep", "-a", "-m2", "构建"],
                &["rg", "-n", "."],
                &["rg", "-n", "-o", "[a-z]+ .*"],
                &["rg", "-v", "ok"],
                &["rg", "--counts", "-e", "错误", "-e", "构建", "-e", "é"],
            ] {
                let in_file = |name| run(&[argv, &[name]].concat(), &dir, None, "gbk");
                assert!(in_file("mixed") == in_file("utf8"), "{argv:?} in a file, {start}");
                let want = run(argv, &dir, Some(&mut &decoded[..]), "none");
                for size in [7, 1000, usize::MAX] {
                    if size < 1000 && raw.len() > 1000 {
                        continue;
                    }
                    let got = run(argv, &dir, Some(&mut Pieces(&raw, size)), "gbk");
                    assert!(got == want, "{argv:?} piped by {size}, {start}");
                }
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Every read must not search the whole line again.
    #[test]
    fn one_long_line_takes_time_in_proportion_to_its_length() {
        let file = std::env::temp_dir().join(format!("fastsh_long_line_{}", std::process::id()));
        let text = format!("构建{} target", "-".repeat(32 << 20));
        std::fs::write(&file, &text).unwrap();
        let started = std::time::Instant::now();
        let out = run(&["grep", "-c", "target", file.to_str().unwrap()], Path::new("."), None, "gbk");
        assert_eq!(out, "1\n");
        let elapsed = started.elapsed();
        std::fs::remove_file(&file).unwrap();
        assert!(elapsed.as_secs() < 10, "{elapsed:?}");
    }

    /// The form that a file takes when it comes from the workspace cache.
    #[test]
    fn cached_files_are_decoded_only_if_needed() {
        let env = HashMap::from([("FASTSH_FALLBACK_ENCODING".into(), "gbk".into())]);
        let lines = BlockDecoder::for_search(Some(&env), false);
        let decode = |raw: &[u8]| decode_file(raw, lines.as_ref());
        assert_eq!(decode(&encode("构建完成\n@错误\n")).as_deref(), Some("构建完成\n错误\n"));
        assert_eq!(decode(&encode("@错误\n@拒绝访问\n")).as_deref(), Some("错误\n拒绝访问\n"));
        assert_eq!(decode("构建完成\n".as_bytes()), None);
        assert_eq!(decode(&[&b"\0"[..], &encode("@错误\n")].concat()), None);
        assert_eq!(decode(b"\xFF\xFE\x22\x6F"), None);
    }

    #[test]
    fn piped_mixed_text_is_printed_before_more_is_awaited() {
        type Shared = std::rc::Rc<RefCell<Vec<u8>>>;
        const LINES: [&str; 4] = ["错误 1\n", "构建完成 2\n", "拒绝 3\n", "警告: 目录 4\n"];
        /// Lines in GBK and UTF-8 by turns. Each must be out before the next is read.
        struct Input(Shared, usize);
        impl Read for Input {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                assert_eq!(String::from_utf8_lossy(&self.0.borrow()), LINES[..self.1].concat());
                let Some(line) = LINES.get(self.1) else { return Ok(0) };
                self.1 += 1;
                let bytes = if self.1 % 2 == 1 { encode(&format!("@{line}")) } else { line.as_bytes().to_vec() };
                bytes.as_slice().read(buf)
            }
        }
        struct Out(Shared);
        impl Write for Out {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0.borrow_mut().write(data)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let out = Shared::default();
        let mut input = Input(out.clone(), 0);
        run_to(&["grep", "."], Path::new("."), Some(&mut input), "gbk", &mut Out(out.clone()));
        assert_eq!(String::from_utf8_lossy(&out.borrow()), LINES.concat());
    }
}
