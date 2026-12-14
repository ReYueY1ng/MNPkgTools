//! Remote-resource downloader.
//!
//! A `.pkg` may contain **zero-length placeholder entries** whose payload is not
//! stored in the archive at all: the engine fetches such a resource on demand
//! from the CDN listed in `devices/game_setting.json` (`m_RemoteUrlList`, e.g.
//! `https://engine.mini1.cn/assets`) and caches it under
//! `m_RemoteDownPath` (`asset_cache`) as `<cache>/<hash[0:2]>/<hash>`.
//!
//! The cache/URL key is the **first 16 bytes of the entry's index record**
//! (the `hash16` field the three layouts all carry), hex-encoded — *not* an md5
//! of the entry name. Verified against the shipping client (2026-10-10):
//!
//! - `common_res.pkg` has 60034 zero-length entries, all under
//!   `resources/minigame/remotes/`; 46718 of their `hash16` values name an
//!   existing file in a real `asset_cache`;
//! - `GET https://engine.mini1.cn/assets/<hash16>` returns HTTP 200 and a body
//!   **byte-identical** to that cached file, and a hash *absent* from the cache
//!   still returns 200 — so gaps can be filled.
//!
//! The CDN body is the entry's **stored form**, so it still carries the two
//! layers `extract` peels apart (verified on real payloads, 2026-10-10):
//!
//! 1. the transport `[4B LE uncompressed size][LZ4 block]` wrapper, present when
//!    index flags bit 0 is set. All `.mat` remotes (flags `0x3E403`) are wrapped;
//!    `3159.png` (flags `0x3E402`) is not. It is always removed — it is only the
//!    entry's compression, never interesting to a caller.
//! 2. the Rainbow asset container — a type-2 **texture** (`u32[0]==2`, magic
//!    `0x59A21C2C`, 107-byte header, e.g. `3159.png` = 256x256) or type-1
//!    **serialized** (`.mat` unwraps to a 1140-byte type-1 container).
//!
//! [`PayloadOptions`] owns the container handling: stripped by default (the
//! resource's own bytes), `--raw` keeps the container, `--decode-textures`
//! decodes texture containers to PNG.
//!
//! No session/authentication is involved: the CDN path is public. (The
//! `Rainbow::RemoteAssetsManager` `/v1/getResID|getMeta|res/download` service
//! that the engine uses for *uploading* UGC assets does need the login session
//! and is deliberately not used here.)
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::json;

use crate::container::{
    decode_texture_with, parse_container, strip_container, DecodeOptions, DecodeSkip,
};
use crate::manifest::{Manifest, Stored, MANIFEST_FILE};
use crate::paths::sanitize;
use crate::pkg::PkgFile;
use crate::report::{Reporter, MAX_WARN_LINES};

/// Default CDN root; matches `m_RemoteUrlList[0].url` in the shipping
/// `devices/game_setting.json`.
pub const DEFAULT_BASE_URL: &str = "https://engine.mini1.cn/assets";

const MAX_PAYLOAD: usize = 512 * 1024 * 1024;

/// How the payloads are laid out under the output directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadLayout {
    /// `<out>/<hash[0:2]>/<hash>` — the game's own `asset_cache` addressing, so
    /// the result can be placed in `m_RemoteDownPath`.
    Cache,
    /// `<out>/<entry name>` — the placeholder's real resource path, so an
    /// extracted tree's zero-length files are materialised in place.
    Mirror,
}

impl DownloadLayout {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "cache" | "asset_cache" => Some(Self::Cache),
            "mirror" | "path" | "tree" => Some(Self::Mirror),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cache => "cache",
            Self::Mirror => "mirror",
        }
    }
}

/// How the payload is handled after the transport wrapper is removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PayloadOptions {
    /// Keep the Rainbow container header — the payload exactly as the archive
    /// stores it.
    pub keep_container: bool,
    /// Decode type-2 texture containers to PNG (implies stripping).
    pub decode_textures: bool,
    /// Keep a uniformly zero alpha channel instead of writing the texture
    /// opaque — see [`crate::container::DecodedTexture::opaque_zero_alpha`].
    pub keep_zero_alpha: bool,
}

impl PayloadOptions {
    /// Payload exactly as the archive stores it, container kept — the form
    /// `extract --raw` writes and `pack` consumes.
    pub fn as_stored() -> Self {
        Self {
            keep_container: true,
            decode_textures: false,
            keep_zero_alpha: false,
        }
    }

    /// Container header stripped (the default): the resource's own bytes.
    pub fn stripped() -> Self {
        Self::default()
    }

    /// Stripped, with texture containers decoded to PNG.
    pub fn decoded() -> Self {
        Self {
            keep_container: false,
            decode_textures: true,
            keep_zero_alpha: false,
        }
    }

    /// The decoder knobs these options imply.
    pub fn decode_options(self) -> DecodeOptions {
        DecodeOptions {
            keep_zero_alpha: self.keep_zero_alpha,
        }
    }
}

/// Shape of the bytes that were actually written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayloadKind {
    /// Transport wrapper removed, Rainbow container kept.
    AsStored,
    /// Container header removed (non-decodable container).
    Stripped,
    /// Texture container decoded to PNG.
    Decoded,
}

impl PayloadKind {
    /// The manifest `stored` value this shape corresponds to.
    pub fn stored(self) -> Stored {
        match self {
            Self::Decoded => Stored::Decoded,
            Self::Stripped => Stored::Stripped,
            Self::AsStored => Stored::Raw,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::AsStored => "as_stored",
            Self::Stripped => "stripped",
            Self::Decoded => "decoded",
        }
    }
}

/// One downloadable remote resource: a zero-length entry with a usable hash.
#[derive(Debug, Clone)]
pub struct RemoteTarget {
    /// Archive index, for stable reporting and manifest patching.
    pub index: usize,
    /// Original entry name (may contain `..`, `/`, `\`).
    pub name: String,
    /// 32 lowercase hex chars — the entry's `hash16`.
    pub hash: String,
    /// Index flags bit 0: the CDN body is `[4B size][LZ4]`.
    pub compressed: bool,
    /// Output-relative destination; `None` derives it from
    /// [`DownloadLayout`].
    pub rel: Option<String>,
}

impl RemoteTarget {
    pub fn new(
        index: usize,
        name: impl Into<String>,
        hash: impl Into<String>,
        compressed: bool,
    ) -> Self {
        Self {
            index,
            name: name.into(),
            hash: hash.into(),
            compressed,
            rel: None,
        }
    }

    /// `asset_cache`-relative path for this resource (`<h[0:2]>/<h>`).
    pub fn cache_rel(&self) -> String {
        format!("{}/{}", &self.hash[..2], self.hash)
    }
}

/// Where the bytes come from and how hard to try.
#[derive(Debug, Clone)]
pub struct RemoteSource {
    pub base_url: String,
    /// Pre-existing `asset_cache`; anything found there is copied instead of
    /// re-downloaded.
    pub from_cache: Option<PathBuf>,
    pub jobs: usize,
    pub overwrite: bool,
    pub timeout: Duration,
    pub retries: u32,
}

impl Default for RemoteSource {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_string(),
            from_cache: None,
            jobs: 8,
            overwrite: false,
            timeout: Duration::from_secs(60),
            retries: 3,
        }
    }
}

/// Runtime options for the `download` subcommand.
#[derive(Debug, Clone)]
pub struct DownloadSettings {
    pub source: RemoteSource,
    pub layout: DownloadLayout,
    pub payload: PayloadOptions,
    pub pattern: Option<String>,
    pub limit: Option<usize>,
    pub dry_run: bool,
    /// Optional JSONL file receiving one record per target.
    pub report: Option<PathBuf>,
}

/// Per-target outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Downloaded,
    Copied,
    Existing,
    Missing,
    Failed,
}

/// Result of fetching one resource.
#[derive(Debug, Clone)]
pub struct Fetched {
    pub outcome: Outcome,
    pub detail: String,
    pub bytes: u64,
    pub kind: PayloadKind,
    /// Set when a texture container was written raw anyway — always a reason
    /// [`DecodeSkip::is_expected`] is false for.
    pub skip: Option<DecodeSkip>,
    /// Set when the texture's alpha was 0 on every pixel and was written opaque.
    pub zero_alpha_opaque: bool,
}

impl Fetched {
    fn failed(detail: impl Into<String>) -> Self {
        Self {
            outcome: Outcome::Failed,
            detail: detail.into(),
            bytes: 0,
            kind: PayloadKind::AsStored,
            skip: None,
            zero_alpha_opaque: false,
        }
    }

    pub fn ok(&self) -> bool {
        !matches!(self.outcome, Outcome::Failed | Outcome::Missing)
    }
}

/// Aggregate result of a run.
#[derive(Debug, Default, Clone)]
pub struct DownloadStats {
    pub total: usize,
    pub downloaded: usize,
    pub copied: usize,
    pub existing: usize,
    pub missing: usize,
    pub failed: usize,
    /// Zero-length entries without a usable hash (never downloadable).
    pub no_hash: usize,
    /// Downloaded textures that stayed raw (an unsupported format, a truncated
    /// payload, a decoder refusal).
    pub textures_skipped: usize,
    /// Decoded textures whose alpha channel was 0 on every pixel and was written
    /// opaque instead.
    pub zero_alpha_opaque: usize,
    pub bytes: u64,
}

impl DownloadStats {
    pub fn to_json(&self) -> serde_json::Value {
        json!({
            "total": self.total,
            "downloaded": self.downloaded,
            "copied": self.copied,
            "existing": self.existing,
            "missing": self.missing,
            "failed": self.failed,
            "no_hash": self.no_hash,
            "textures_skipped": self.textures_skipped,
            "zero_alpha_opaque": self.zero_alpha_opaque,
            "bytes": self.bytes,
        })
    }
}

/// True when a hex hash can address a CDN resource (32 hex chars, not all zero).
pub fn is_usable_hash(hash: &str) -> bool {
    hash.len() == 32 && hash.bytes().all(|b| b.is_ascii_hexdigit()) && hash.trim_matches('0') != ""
}

/// Collect the zero-length remote entries of a parsed `.pkg`.
///
/// Returns the downloadable targets together with the count of zero-length
/// entries that carry no usable hash (dropped from the list).
pub fn remote_targets_from_pkg(pkg: &PkgFile) -> (Vec<RemoteTarget>, usize) {
    let mut targets = Vec::new();
    let mut no_hash = 0usize;
    for (i, entry) in pkg.files.iter().enumerate() {
        if entry.uncomp_size != 0 {
            continue;
        }
        let hash = entry.record.hash_hex();
        if is_usable_hash(&hash) {
            targets.push(RemoteTarget::new(
                i,
                &entry.name,
                hash,
                entry.record.flags & 1 == 1,
            ));
        } else {
            no_hash += 1;
        }
    }
    (targets, no_hash)
}

/// Collect the remote entries recorded in an extraction manifest: zero-length
/// entries (`stored == empty`) that carry a usable `idx.h`.
pub fn remote_targets_from_manifest(dir: &Path) -> Result<(Vec<RemoteTarget>, usize)> {
    let path = dir.join(MANIFEST_FILE);
    let text = fs::read_to_string(&path)
        .with_context(|| format!("Failed to read manifest {}", path.display()))?;
    let manifest: Manifest = serde_json::from_str(&text)
        .with_context(|| format!("Failed to parse manifest {}", path.display()))?;

    let mut targets = Vec::new();
    let mut no_hash = 0usize;
    for entry in &manifest.entries {
        if entry.size != 0 || entry.stored != Stored::Empty {
            continue;
        }
        if is_usable_hash(&entry.idx.hash) {
            targets.push(RemoteTarget::new(
                entry.index,
                &entry.name,
                &entry.idx.hash,
                entry.idx.flags & 1 == 1,
            ));
        } else {
            no_hash += 1;
        }
    }
    Ok((targets, no_hash))
}

/// Read the CDN root from a `game_setting.json` (`m_RemoteUrlList[0].url`).
pub fn base_url_from_config(path: &Path) -> Result<String> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("Failed to read config {}", path.display()))?;
    let value: serde_json::Value = serde_json::from_str(&text)
        .with_context(|| format!("Failed to parse config {}", path.display()))?;
    let list = value
        .get("m_RemoteUrlList")
        .and_then(|v| v.as_array())
        .with_context(|| format!("{} has no m_RemoteUrlList array", path.display()))?;
    let mut best: Option<(i64, String)> = None;
    for item in list {
        let url = item.get("url").and_then(|v| v.as_str()).unwrap_or("");
        if url.is_empty() {
            continue;
        }
        let prio = item.get("priority").and_then(|v| v.as_i64()).unwrap_or(0);
        if best.as_ref().map(|(p, _)| prio > *p).unwrap_or(true) {
            best = Some((prio, url.trim_end_matches('/').to_string()));
        }
    }
    best.map(|(_, url)| url)
        .with_context(|| format!("m_RemoteUrlList in {} holds no url", path.display()))
}

/// Apply `--pattern` / `--limit` to a target list.
pub fn filter_targets(
    mut targets: Vec<RemoteTarget>,
    pattern: Option<&str>,
    limit: Option<usize>,
) -> Vec<RemoteTarget> {
    if let Some(pat) = pattern {
        targets.retain(|t| crate::pkg::glob_match(pat, &t.name));
    }
    if let Some(n) = limit {
        targets.truncate(n);
    }
    targets
}

/// Undo the per-entry `[4B LE size][LZ4]` layer; identity when not wrapped.
fn unwrap_lz4(data: Vec<u8>) -> Vec<u8> {
    if data.len() < 8 {
        return data;
    }
    let size = u32::from_le_bytes([data[0], data[1], data[2], data[3]]) as usize;
    if size == 0 || size > MAX_PAYLOAD {
        return data;
    }
    match lz4_flex::decompress(&data[4..], size) {
        Ok(out) if out.len() == size => out,
        _ => data,
    }
}

/// Remove the transport wrapper, then apply the requested container handling.
///
/// The third element is the reason a texture container stayed raw, set only when
/// the reason is worth reporting; the fourth says the decoded alpha was 0 on
/// every pixel and was written opaque.
fn apply_payload(
    data: Vec<u8>,
    compressed: bool,
    opts: PayloadOptions,
) -> (Vec<u8>, PayloadKind, Option<DecodeSkip>, bool) {
    let data = if compressed { unwrap_lz4(data) } else { data };
    if opts.keep_container {
        return (data, PayloadKind::AsStored, None, false);
    }
    match parse_container(&data) {
        Some((_hdr, _payload, meta)) => {
            if opts.decode_textures && meta.container_type == 2 {
                match decode_texture_with(&data, opts.decode_options()) {
                    Ok(tex) => return (tex.png, PayloadKind::Decoded, None, tex.opaque_zero_alpha),
                    Err(skip) if !skip.is_expected() => {
                        return (
                            strip_container(&data).to_vec(),
                            PayloadKind::Stripped,
                            Some(skip),
                            false,
                        )
                    }
                    Err(_) => {}
                }
            }
            (
                strip_container(&data).to_vec(),
                PayloadKind::Stripped,
                None,
                false,
            )
        }
        None => (data, PayloadKind::AsStored, None, false),
    }
}

/// The shape a freshly written payload for `opts` is expected to have; used to
/// describe a file that was already present from an earlier run.
fn expected_kind(opts: PayloadOptions) -> PayloadKind {
    if opts.keep_container {
        PayloadKind::AsStored
    } else if opts.decode_textures {
        PayloadKind::Decoded
    } else {
        PayloadKind::Stripped
    }
}

/// Fetch every target into `output`, in parallel, preserving input order.
///
/// `target.rel` must already be set. A per-target failure is recorded in the
/// returned [`Fetched`] and does not abort the run.
pub fn fetch_all(
    targets: &[RemoteTarget],
    output: &Path,
    payload: PayloadOptions,
    source: &RemoteSource,
    rep: &Reporter,
) -> Result<Vec<Fetched>> {
    let total = targets.len();
    fs::create_dir_all(output)
        .with_context(|| format!("Failed to create output dir {}", output.display()))?;
    if total == 0 {
        return Ok(Vec::new());
    }

    let jobs = source.jobs.max(1).min(total);
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let warned = AtomicUsize::new(0);
    let suppressed = AtomicUsize::new(0);
    let collected: Mutex<Vec<(usize, Fetched)>> = Mutex::new(Vec::with_capacity(total));

    std::thread::scope(|scope| {
        for _ in 0..jobs {
            scope.spawn(|| {
                let agent = build_agent(source);
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= total {
                        break;
                    }
                    let target = &targets[i];
                    let fetched = fetch_one(&agent, target, output, payload, source);
                    if fetched.outcome == Outcome::Failed {
                        if warned.fetch_add(1, Ordering::Relaxed) < MAX_WARN_LINES {
                            rep.warn(format!("{} ({})", target.name, fetched.detail));
                        } else {
                            suppressed.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    collected.lock().unwrap().push((i, fetched));

                    let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                    if n % 200 == 0 || n == total {
                        rep.progress_line(format!("  [{n}/{total}] ..."));
                        rep.progress("download", n, total);
                    }
                }
            });
        }
    });

    let mut collected = collected.into_inner().unwrap();
    collected.sort_by_key(|(i, _)| *i);
    let suppressed = suppressed.load(Ordering::Relaxed);
    if suppressed > 0 {
        rep.warn(format!("{suppressed} further failures not shown"));
    }
    Ok(collected.into_iter().map(|(_, f)| f).collect())
}

/// Download (or copy) every target and report aggregate stats.
pub fn download(
    targets: Vec<RemoteTarget>,
    no_hash: usize,
    output: &Path,
    settings: &DownloadSettings,
    rep: &Reporter,
) -> Result<DownloadStats> {
    let total = targets.len();
    let mut stats = DownloadStats {
        total,
        no_hash,
        ..Default::default()
    };

    let mut targets = targets;
    for t in &mut targets {
        if t.rel.is_none() {
            t.rel = Some(dest_rel(t, settings.layout)?);
        }
    }

    if settings.dry_run {
        for t in &targets {
            let dest = t.rel.as_deref().unwrap_or(t.name.as_str());
            rep.out(format!("[dry-run] {}  {dest}", t.hash));
            rep.event(json!({
                "event": "target",
                "index": t.index,
                "name": t.name,
                "hash": t.hash,
                "rel": t.rel,
            }));
        }
        rep.line(format!("[dry-run] {} remote resources", total));
        return Ok(stats);
    }

    let results = fetch_all(&targets, output, settings.payload, &settings.source, rep)?;

    let mut report_lines = String::new();
    let want_report = settings.report.is_some();
    for (target, fetched) in targets.iter().zip(results.iter()) {
        match fetched.outcome {
            Outcome::Downloaded => {
                stats.downloaded += 1;
                stats.bytes += fetched.bytes;
            }
            Outcome::Copied => {
                stats.copied += 1;
                stats.bytes += fetched.bytes;
            }
            Outcome::Existing => stats.existing += 1,
            Outcome::Missing => stats.missing += 1,
            Outcome::Failed => stats.failed += 1,
        }
        if let Some(skip) = fetched.skip {
            if !skip.is_expected() {
                stats.textures_skipped += 1;
                if stats.textures_skipped <= MAX_WARN_LINES {
                    rep.warn(format!(
                        "{} (remote index {}): {skip} - wrote the stripped payload",
                        target.name, target.index
                    ));
                }
            }
        }
        if fetched.zero_alpha_opaque {
            stats.zero_alpha_opaque += 1;
        }
        let make_record = || {
            json!({
                "index": target.index,
                "name": target.name,
                "hash": target.hash,
                "outcome": outcome_word(fetched.outcome),
                "detail": fetched.detail,
                "bytes": fetched.bytes,
                "payload": fetched.kind.as_str(),
            })
        };
        if rep.is_json() {
            rep.event(json!({ "event": "entry", "rel": target.rel, "data": make_record() }));
        }
        if want_report {
            report_lines.push_str(&make_record().to_string());
            report_lines.push('\n');
        }
    }

    if let Some(report) = &settings.report {
        if let Some(parent) = report.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).ok();
            }
        }
        fs::write(report, report_lines)
            .with_context(|| format!("Failed to write report {}", report.display()))?;
        rep.line(format!("[+] report: {}", report.display()));
    }

    if stats.zero_alpha_opaque > 0 {
        rep.line(format!(
            "[*] {} textures carried a uniformly zero alpha channel (an unused channel in an opaque \
             material); wrote them opaque - --keep-zero-alpha keeps the decoded zeros",
            stats.zero_alpha_opaque
        ));
    }
    rep.line(format!(
        "\n[+] Done: {} downloaded, {} copied from cache, {} already present, {} missing (404), {} failed, {} without hash, {} textures not decoded, {} zero-alpha written opaque (--keep-zero-alpha keeps the zeros)",
        stats.downloaded, stats.copied, stats.existing, stats.missing, stats.failed, stats.no_hash, stats.textures_skipped, stats.zero_alpha_opaque
    ));
    Ok(stats)
}

fn outcome_word(o: Outcome) -> &'static str {
    match o {
        Outcome::Downloaded => "downloaded",
        Outcome::Copied => "copied",
        Outcome::Existing => "existing",
        Outcome::Missing => "missing",
        Outcome::Failed => "failed",
    }
}

fn build_agent(source: &RemoteSource) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(source.timeout))
        .build()
        .new_agent()
}

/// Output-relative path for one target under the chosen layout.
fn dest_rel(target: &RemoteTarget, layout: DownloadLayout) -> Result<String> {
    if let Some(rel) = &target.rel {
        return Ok(rel.clone());
    }
    Ok(match layout {
        DownloadLayout::Cache => target.cache_rel(),
        DownloadLayout::Mirror => {
            let safe = sanitize(&target.name);
            if safe.rel.is_empty() {
                anyhow::bail!("entry name {:?} sanitises to nothing", target.name);
            }
            safe.rel
        }
    })
}

/// Fetch one target, honouring the cache reuse and resume rules.
fn fetch_one(
    agent: &ureq::Agent,
    target: &RemoteTarget,
    output: &Path,
    payload: PayloadOptions,
    source: &RemoteSource,
) -> Fetched {
    let Some(rel) = target.rel.clone() else {
        return Fetched::failed("no destination path");
    };
    let dest = output.join(&rel);

    if !source.overwrite {
        if let Ok(md) = fs::metadata(&dest) {
            if md.is_file() && md.len() > 0 {
                return Fetched {
                    outcome: Outcome::Existing,
                    detail: rel,
                    bytes: md.len(),
                    kind: expected_kind(payload),
                    skip: None,
                    zero_alpha_opaque: false,
                };
            }
        }
    }

    if let Some(cache) = &source.from_cache {
        let src = cache.join(target.cache_rel());
        if let Ok(md) = fs::metadata(&src) {
            if md.is_file() && md.len() > 0 {
                return match finish_from_file(&src, &dest, target, payload) {
                    Ok((bytes, kind, skip, opaque)) => Fetched {
                        outcome: Outcome::Copied,
                        detail: rel,
                        bytes,
                        kind,
                        skip,
                        zero_alpha_opaque: opaque,
                    },
                    Err(e) => Fetched::failed(format!("copy: {e}")),
                };
            }
        }
    }

    let url = format!("{}/{}", source.base_url.trim_end_matches('/'), target.hash);
    let mut last = String::new();
    for attempt in 0..=source.retries {
        match agent.get(&url).call() {
            Ok(resp) => match store_response(resp, &dest, target, payload) {
                Ok((bytes, kind, skip, opaque)) => {
                    return Fetched {
                        outcome: Outcome::Downloaded,
                        detail: url,
                        bytes,
                        kind,
                        skip,
                        zero_alpha_opaque: opaque,
                    }
                }
                Err(e) => last = format!("write: {e}"),
            },
            Err(ureq::Error::StatusCode(404)) => {
                return Fetched {
                    outcome: Outcome::Missing,
                    detail: url,
                    bytes: 0,
                    kind: PayloadKind::AsStored,
                    skip: None,
                    zero_alpha_opaque: false,
                }
            }
            Err(ureq::Error::StatusCode(code)) => last = format!("http {code}"),
            Err(e) => last = format!("{e}"),
        }
        if attempt < source.retries {
            std::thread::sleep(Duration::from_millis(200 * (attempt as u64 + 1)));
        }
    }
    Fetched::failed(last)
}

/// Store one HTTP response: buffer it, transform it, then write.
fn store_response(
    resp: ureq::http::Response<ureq::Body>,
    dest: &Path,
    target: &RemoteTarget,
    payload: PayloadOptions,
) -> Result<(u64, PayloadKind, Option<DecodeSkip>, bool)> {
    let bytes = resp
        .into_body()
        .with_config()
        .limit(MAX_PAYLOAD as u64)
        .read_to_vec()
        .context("read body")?;
    let (out, kind, skip, opaque) = apply_payload(bytes, target.compressed, payload);
    write_bytes(dest, &out)?;
    Ok((out.len() as u64, kind, skip, opaque))
}

/// Copy a locally cached payload, applying the same transform as a download.
fn finish_from_file(
    src: &Path,
    dest: &Path,
    target: &RemoteTarget,
    payload: PayloadOptions,
) -> Result<(u64, PayloadKind, Option<DecodeSkip>, bool)> {
    let data = fs::read(src).with_context(|| format!("read {}", src.display()))?;
    let (out, kind, skip, opaque) = apply_payload(data, target.compressed, payload);
    write_bytes(dest, &out)?;
    Ok((out.len() as u64, kind, skip, opaque))
}

fn write_bytes(dest: &Path, data: &[u8]) -> Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).with_context(|| format!("mkdir {}", parent.display()))?;
    }
    let tmp = tmp_path(dest);
    fs::write(&tmp, data).with_context(|| format!("write {}", tmp.display()))?;
    fs::rename(&tmp, dest).with_context(|| format!("rename into {}", dest.display()))?;
    Ok(())
}

fn tmp_path(dest: &Path) -> PathBuf {
    let mut name = dest
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_default();
    name.push(".part");
    dest.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{ExtractOptions, IndexRaw, Layout, ManifestEntry, SourceInfo};

    fn entry(
        index: usize,
        name: &str,
        size: u64,
        stored: Stored,
        hash: &str,
        flags: u32,
    ) -> ManifestEntry {
        ManifestEntry {
            index,
            name: name.into(),
            size,
            archive_size: size,
            path: name.into(),
            stored,
            rewritten: false,
            notes: vec![],
            idx: IndexRaw {
                hash: hash.into(),
                hash2: None,
                flags,
                table: Some("sec1".into()),
            },
            compressed: flags & 1 == 1,
        }
    }

    fn manifest(entries: Vec<ManifestEntry>) -> Manifest {
        Manifest {
            tool: "MNPkgTools".into(),
            tool_version: "0".into(),
            format: 1,
            source: SourceInfo {
                path: "x".into(),
                file_size: 0,
                pkg_version: 0,
                pkg_type: 0,
                index_offset: 0,
                index_size: 0,
                layout: Layout::Block,
                index_format: Default::default(),
                block_size: crate::manifest::default_block_size(),
                entry_count: entries.len(),
                block_count: 0,
            },
            extract: ExtractOptions {
                raw: true,
                decode_textures: false,
                images_only: false,
                path_mode: "safe".into(),
            },
            entries,
        }
    }

    /// A minimal type-2 texture container: 107-byte header + RGBA32 payload.
    fn texture_container(w: u32, h: u32) -> Vec<u8> {
        let mut d = vec![0u8; 107];
        let mut put = |off: usize, v: u32| d[off..off + 4].copy_from_slice(&v.to_le_bytes());
        put(0, 2);
        put(4, 0x59A2_1C2C);
        put(8, crate::container::TEXTURE_CLASS);
        put(20, w);
        put(24, h);
        put(32, 0x04);
        put(36, 1);
        for i in 0..(w * h) as usize {
            d.extend_from_slice(&[i as u8, 0x20, 0x30, 0xFF]);
        }
        d
    }

    /// A type-2 container with an explicit `asset_type` and pixel payload.
    fn texture_container_with(asset_type: u32, w: u32, h: u32, payload: &[u8]) -> Vec<u8> {
        let mut d = vec![0u8; 107];
        let mut put = |off: usize, v: u32| d[off..off + 4].copy_from_slice(&v.to_le_bytes());
        put(0, 2);
        put(4, 0x59A2_1C2C);
        put(8, crate::container::TEXTURE_CLASS);
        put(20, w);
        put(24, h);
        put(28, payload.len() as u32);
        put(32, asset_type);
        put(36, 1);
        d.extend_from_slice(payload);
        d
    }

    #[test]
    fn hash_filter_rejects_short_and_zero() {
        assert!(is_usable_hash("62cd42c9c46105b2c2316d4c7b3338fa"));
        assert!(!is_usable_hash(&"0".repeat(32)));
        assert!(!is_usable_hash("abcd"));
        assert!(!is_usable_hash(&"z".repeat(32)));
    }

    #[test]
    fn cache_rel_uses_first_two_hex_chars() {
        let t = RemoteTarget::new(0, "x", "62cd42c9c46105b2c2316d4c7b3338fa", false);
        assert_eq!(t.cache_rel(), "62/62cd42c9c46105b2c2316d4c7b3338fa");
    }

    #[test]
    fn manifest_targets_only_pick_empty_entries_with_hash() {
        let dir = std::env::temp_dir().join(format!("mnpkg-dl-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let m = manifest(vec![
            entry(
                0,
                "resources/minigame/remotes/a.mat",
                0,
                Stored::Empty,
                &"ab".repeat(16),
                0x3E403,
            ),
            entry(
                1,
                "resources/minigame/remotes/b.mat",
                0,
                Stored::Empty,
                &"0".repeat(32),
                1,
            ),
            entry(2, "a/real.bin", 100, Stored::Raw, &"cd".repeat(16), 0),
            entry(
                3,
                "resources/minigame/remotes/c.mat",
                0,
                Stored::Empty,
                &"cd".repeat(16),
                0x3E402,
            ),
        ]);
        m.write_to(&dir).unwrap();

        let (targets, no_hash) = remote_targets_from_manifest(&dir).unwrap();
        assert_eq!(targets.len(), 2);
        assert_eq!(no_hash, 1);
        assert_eq!(targets[0].index, 0);
        assert!(targets[0].compressed);
        assert_eq!(targets[1].index, 3);
        assert!(!targets[1].compressed);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn pattern_matches_across_separators_like_list() {
        let targets = vec![
            RemoteTarget::new(
                0,
                "resources/minigame/remotes/entity/avatar/1000_3159/x.mat",
                "ab".repeat(16),
                false,
            ),
            RemoteTarget::new(
                1,
                "resources/minigame/remotes/entity/weapon/2000_234/y.mat",
                "ab".repeat(16),
                false,
            ),
        ];
        let kept = filter_targets(targets, Some("*1000_3159*"), None);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].index, 0);
    }

    #[test]
    fn mirror_layout_sanitises_names() {
        let t = RemoteTarget::new(0, "../../evil/x.mat", "ab".repeat(16), false);
        let rel = dest_rel(&t, DownloadLayout::Mirror).unwrap();
        assert_eq!(rel, "evil/x.mat");
        assert!(!rel.contains(".."));
    }

    #[test]
    fn explicit_rel_beats_the_layout() {
        let mut t = RemoteTarget::new(0, "a/b.mat", "ab".repeat(16), false);
        t.rel = Some("allocated/dup1.mat".into());
        assert_eq!(
            dest_rel(&t, DownloadLayout::Mirror).unwrap(),
            "allocated/dup1.mat"
        );
        assert_eq!(
            dest_rel(&t, DownloadLayout::Cache).unwrap(),
            "allocated/dup1.mat"
        );
    }

    #[test]
    fn base_url_reads_highest_priority() {
        let dir = std::env::temp_dir().join(format!("mnpkg-cfg-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("game_setting.json");
        fs::write(
            &cfg,
            r#"{"m_RemoteUrlList":[{"url":"https://low/","priority":1},{"url":"https://high","priority":100}]}"#,
        )
        .unwrap();
        assert_eq!(base_url_from_config(&cfg).unwrap(), "https://high");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn lz4_wrapper_is_undone_only_for_compressed_entries() {
        let raw = b"payload bytes that are long enough to compress well well well".to_vec();
        let mut wrapped = (raw.len() as u32).to_le_bytes().to_vec();
        wrapped.extend_from_slice(&lz4_flex::compress(&raw));

        let (out, kind, _, _) = apply_payload(wrapped.clone(), true, PayloadOptions::as_stored());
        assert_eq!(out, raw);
        assert_eq!(kind, PayloadKind::AsStored);

        let (out, kind, _, _) = apply_payload(wrapped.clone(), false, PayloadOptions::as_stored());
        assert_eq!(out, wrapped, "a non-compressed entry must not be unwrapped");
        assert_eq!(kind, PayloadKind::AsStored);

        let (out, kind, _, _) = apply_payload(wrapped.clone(), true, PayloadOptions::stripped());
        assert_eq!(out, raw, "stripping still removes the transport wrapper");
        assert_eq!(kind, PayloadKind::AsStored);
    }

    #[test]
    fn stripping_is_the_default_and_decoding_is_a_separate_switch() {
        let tex = texture_container(2, 2);
        assert!(
            parse_container(&tex).is_some(),
            "fixture must parse as a container"
        );

        let (out, kind, skip, _) = apply_payload(tex.clone(), false, PayloadOptions::stripped());
        assert_eq!(
            kind,
            PayloadKind::Stripped,
            "the container header is stripped by default"
        );
        assert_eq!(out.len(), 16);
        assert!(
            skip.is_none(),
            "nothing to report when decoding was not asked for"
        );

        let (out, kind, _, _) = apply_payload(tex.clone(), false, PayloadOptions::as_stored());
        assert_eq!(kind, PayloadKind::AsStored);
        assert_eq!(out, tex, "--raw keeps the container");

        let (out, kind, skip, _) = apply_payload(tex.clone(), false, PayloadOptions::decoded());
        assert_eq!(kind, PayloadKind::Decoded);
        assert!(skip.is_none(), "a decoded texture has nothing to report");
        assert_eq!(&out[..8], b"\x89PNG\r\n\x1a\n", "must be a real PNG");

        let body = vec![0x4Au8; 40];
        let mut serialized = 1u32.to_le_bytes().to_vec();
        serialized.extend_from_slice(&(body.len() as u32).to_le_bytes());
        serialized.extend_from_slice(&body);
        assert_eq!(
            serialized.len(),
            48,
            "containers are only recognised at >= 48 bytes"
        );
        let (out, kind, _, _) = apply_payload(serialized, false, PayloadOptions::stripped());
        assert_eq!(kind, PayloadKind::Stripped);
        assert_eq!(out, body);

        let plain = b"not a container at all, just bytes".to_vec();
        let (out, kind, _, _) = apply_payload(plain.clone(), false, PayloadOptions::stripped());
        assert_eq!(kind, PayloadKind::AsStored, "nothing to strip");
        assert_eq!(out, plain);
    }

    #[test]
    fn zero_alpha_textures_are_written_opaque_unless_asked_otherwise() {
        // 2x2 RGBA32 (asset_type 0x04) whose alpha is 0 on every pixel, as the
        // shipping CRN textures carry it (a one-entry alpha palette of 0).
        let payload: Vec<u8> = [
            10u8, 20, 30, 0, 40, 50, 60, 0, 70, 80, 90, 0, 100, 110, 120, 0,
        ]
        .to_vec();
        let tex = texture_container_with(0x04, 2, 2, &payload);
        // The stored stream is bottom-up; row order does not matter for alpha.

        let (out, kind, _, opaque) = apply_payload(tex.clone(), false, PayloadOptions::decoded());
        assert_eq!(kind, PayloadKind::Decoded);
        assert!(opaque, "a uniformly zero alpha channel is reported");
        let img = image::load_from_memory(&out).unwrap().to_rgba8();
        assert!(
            img.pixels().all(|p| p.0[3] == 255),
            "the readable form is opaque, not blank"
        );
        let rgb: Vec<[u8; 3]> = img.pixels().map(|p| [p.0[0], p.0[1], p.0[2]]).collect();
        assert!(
            rgb.contains(&[10, 20, 30]) && rgb.contains(&[100, 110, 120]),
            "RGB is untouched"
        );

        let keep = PayloadOptions {
            keep_zero_alpha: true,
            ..PayloadOptions::decoded()
        };
        let (out, _, _, opaque) = apply_payload(tex, false, keep);
        assert!(!opaque);
        let img = image::load_from_memory(&out).unwrap().to_rgba8();
        assert!(
            img.pixels().all(|p| p.0[3] == 0),
            "--keep-zero-alpha keeps the decoded zeros"
        );
    }

    #[test]
    fn a_partly_transparent_texture_keeps_its_alpha() {
        let payload: Vec<u8> = [
            10u8, 20, 30, 0, 40, 50, 60, 128, 70, 80, 90, 255, 100, 110, 120, 0,
        ]
        .to_vec();
        let tex = texture_container_with(0x04, 2, 2, &payload);
        let (out, _, _, opaque) = apply_payload(tex, false, PayloadOptions::decoded());
        assert!(!opaque, "only an all-zero alpha channel is promoted");
        let img = image::load_from_memory(&out).unwrap().to_rgba8();
        let alphas: Vec<u8> = img.pixels().map(|p| p.0[3]).collect();
        assert!(alphas.contains(&0) && alphas.contains(&128) && alphas.contains(&255));
    }

    #[test]
    fn payload_kind_maps_onto_manifest_stored() {
        assert_eq!(PayloadKind::AsStored.stored(), Stored::Raw);
        assert_eq!(PayloadKind::Stripped.stored(), Stored::Stripped);
        assert_eq!(PayloadKind::Decoded.stored(), Stored::Decoded);
    }

    #[test]
    fn expected_kind_describes_what_the_options_produce() {
        assert_eq!(
            expected_kind(PayloadOptions::as_stored()),
            PayloadKind::AsStored
        );
        assert_eq!(
            expected_kind(PayloadOptions::stripped()),
            PayloadKind::Stripped
        );
        assert_eq!(
            expected_kind(PayloadOptions::decoded()),
            PayloadKind::Decoded
        );
    }
}
