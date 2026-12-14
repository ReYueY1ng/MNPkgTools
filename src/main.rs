use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use serde_json::json;

use mnpkgtools::container::{decode_texture_with, strip_container, DecodeOptions};
use mnpkgtools::download::{self, DownloadLayout, DownloadSettings, PayloadOptions, RemoteSource};
use mnpkgtools::manifest::{IndexFormat, Layout};
use mnpkgtools::pack::{pack, PackSettings};
use mnpkgtools::pkg::{ExtractSettings, PkgFile};
use mnpkgtools::report::Reporter;

#[derive(Parser)]
#[command(
    name = "mnpkgtools",
    version,
    about = "MNPkgTools - Mini World .pkg resource toolkit (unpack/repack/inspect)"
)]
struct Cli {
    /// Emit machine-readable JSON lines instead of human text
    #[arg(long, global = true)]
    json: bool,
    /// Suppress informational lines (warnings and errors still show)
    #[arg(short, long, global = true)]
    quiet: bool,
    #[command(subcommand)]
    cmd: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show header, index layout and entry statistics
    Info {
        /// Path to the .pkg file
        pkg: String,
        /// Pre-decompressed index file
        #[arg(long)]
        index: Option<String>,
    },
    /// List files in a .pkg archive
    List {
        /// Path to the .pkg file
        pkg: String,
        /// Glob pattern to filter file names
        #[arg(short, long)]
        pattern: Option<String>,
        /// Pre-decompressed index file
        #[arg(long)]
        index: Option<String>,
    },
    /// Extract all files (writes a manifest used by `pack`)
    Extract {
        /// Path to the .pkg file
        pkg: String,
        /// Output directory
        #[arg(short, long, default_value = "pkg_output")]
        output: String,
        /// Pre-decompressed index file
        #[arg(long)]
        index: Option<String>,
        /// Write payloads byte-for-byte (required for later repacking)
        #[arg(long)]
        raw: bool,
        /// Decode ETC2/CRN textures to real PNG
        #[arg(long)]
        decode_textures: bool,
        /// Keep a uniformly zero alpha channel instead of writing the texture opaque
        #[arg(long)]
        keep_zero_alpha: bool,
        /// Only extract image files (png/jpg/jpeg/gif/bmp/webp/tga/dds/ktx/pvr/astc/hdr)
        #[arg(long)]
        images_only: bool,
        /// Do not write mnpkgtools.manifest.json
        #[arg(long)]
        no_manifest: bool,
        /// Fetch zero-length remote resources (e.g. resources/minigame/remotes/*) from the CDN
        #[arg(long)]
        download_remote: bool,
        /// With --download-remote: reuse an existing asset_cache instead of downloading
        #[arg(long)]
        download_from_cache: Option<String>,
        /// With --download-remote: CDN root (default https://engine.mini1.cn/assets)
        #[arg(long)]
        download_base_url: Option<String>,
        /// With --download-remote: concurrent downloads
        #[arg(long, default_value_t = 8)]
        download_jobs: usize,
        /// Entries extracted concurrently (0 = one per available CPU)
        #[arg(short = 'j', long, default_value_t = 0)]
        jobs: usize,
    },
    /// Rebuild a .pkg from a directory extracted with `extract --raw`
    Pack {
        /// Extraction directory (contains mnpkgtools.manifest.json)
        input: String,
        /// Output .pkg path
        #[arg(short, long, default_value = "repacked.pkg")]
        output: String,
        /// Explicit manifest path (defaults to <input>/mnpkgtools.manifest.json)
        #[arg(long)]
        manifest: Option<String>,
        /// Create a brand-new archive: synthesise the manifest from the directory if none exists
        #[arg(long)]
        create: bool,
        /// Index layout to write: block | direct28 | dual44_28
        #[arg(long)]
        layout: Option<String>,
        /// Index encoding to write: inline (current) | wrapped (older clients)
        #[arg(long)]
        index_format: Option<String>,
        /// Header u32[0]: the package version the engine logs (`first package version %d`);
        /// mirror the archive you are replacing. Defaults to the source manifest's value.
        #[arg(long = "pkg-version", visible_alias = "field0")]
        pkg_version: Option<String>,
        /// Header u32[1]: the package type (9/12 on current builds, 73/76 on older ones)
        #[arg(long = "pkg-type", visible_alias = "version")]
        pkg_type: Option<u32>,
        /// Block-layout block size in bytes (262144 current, 131072 older wrapped)
        #[arg(long)]
        block_size: Option<usize>,
        /// Store every payload uncompressed
        #[arg(long)]
        no_compress: bool,
        /// Re-read the written archive and compare every entry
        #[arg(long)]
        verify: bool,
        /// Payloads compressed concurrently (0 = one per available CPU)
        #[arg(short = 'j', long, default_value_t = 0)]
        jobs: usize,
    },
    /// Extract a single file by index or name pattern
    ExtractOne {
        /// Path to the .pkg file
        pkg: String,
        /// Numeric file index or name/glob pattern
        target: String,
        /// Output file path (defaults to the file's base name)
        #[arg(short, long)]
        output: Option<String>,
        /// Pre-decompressed index file
        #[arg(long)]
        index: Option<String>,
        /// Save raw data without stripping container headers
        #[arg(long)]
        raw: bool,
        /// Decode ETC2/CRN textures to real PNG
        #[arg(long)]
        decode_textures: bool,
        /// Keep a uniformly zero alpha channel instead of writing the texture opaque
        #[arg(long)]
        keep_zero_alpha: bool,
    },
    /// Dump the decompressed index block to a file
    DumpIndex {
        /// Path to the .pkg file
        pkg: String,
        /// Output path for the decompressed index
        #[arg(short, long, default_value = "pkg_index.bin")]
        output: String,
    },
    /// Download the zero-length remote resources of a .pkg from the CDN
    Download {
        /// .pkg file, or an extraction directory with mnpkgtools.manifest.json
        input: String,
        /// Output directory
        #[arg(short, long, default_value = "pkg_remote")]
        output: String,
        /// CDN root the hash is appended to
        #[arg(long)]
        base_url: Option<String>,
        /// Read the CDN root from a game_setting.json (`m_RemoteUrlList`)
        #[arg(long)]
        config: Option<String>,
        /// Output layout: mirror (resource paths) | cache (`<h[0:2]>/<h>`)
        #[arg(long, default_value = "mirror")]
        layout: String,
        /// Reuse an existing asset_cache directory instead of re-downloading
        #[arg(long)]
        from_cache: Option<String>,
        /// Concurrent downloads
        #[arg(short, long, default_value_t = 8)]
        jobs: usize,
        /// Glob filter on entry names
        #[arg(short, long)]
        pattern: Option<String>,
        /// Stop after N remote resources
        #[arg(long)]
        limit: Option<usize>,
        /// List what would be fetched without downloading
        #[arg(long)]
        dry_run: bool,
        /// Re-download even when the destination already exists
        #[arg(long)]
        overwrite: bool,
        /// Per-request timeout in seconds
        #[arg(long, default_value_t = 60)]
        timeout: u64,
        /// Retries per resource
        #[arg(long, default_value_t = 3)]
        retries: u32,
        /// Write a JSONL report of every resource
        #[arg(long)]
        report: Option<String>,
        /// Keep the payload exactly as the archive stores it (Rainbow container
        /// header kept) instead of stripping it
        #[arg(long, conflicts_with = "decode_textures")]
        raw: bool,
        /// Decode texture containers to PNG
        #[arg(long, conflicts_with = "raw")]
        decode_textures: bool,
        /// Keep a uniformly zero alpha channel instead of writing the texture opaque
        #[arg(long)]
        keep_zero_alpha: bool,
        /// Pre-decompressed index file (for .pkg input)
        #[arg(long)]
        index: Option<String>,
    },
}

fn main() {
    let cli = Cli::parse();
    let rep = Reporter::new(cli.json).with_quiet(cli.quiet);
    if let Err(e) = run(cli, &rep) {
        rep.error(&format!("{e:#}"));
        std::process::exit(1);
    }
}

fn run(cli: Cli, rep: &Reporter) -> Result<()> {
    match cli.cmd {
        Command::Info { ref pkg, ref index } => cmd_info(pkg, index.as_deref(), rep),
        Command::List {
            ref pkg,
            ref pattern,
            ref index,
        } => cmd_list(pkg, pattern.as_deref(), index.as_deref(), rep),
        Command::Extract {
            ref pkg,
            ref output,
            ref index,
            raw,
            decode_textures,
            keep_zero_alpha,
            images_only,
            no_manifest,
            download_remote,
            ref download_from_cache,
            ref download_base_url,
            download_jobs,
            jobs,
        } => cmd_extract(
            pkg,
            output,
            index.as_deref(),
            raw,
            decode_textures,
            keep_zero_alpha,
            images_only,
            no_manifest,
            download_remote,
            download_from_cache.as_deref(),
            download_base_url.as_deref(),
            download_jobs,
            jobs,
            rep,
        ),
        Command::Pack {
            ref input,
            ref output,
            ref manifest,
            create,
            ref layout,
            ref index_format,
            ref pkg_version,
            pkg_type,
            ref block_size,
            no_compress,
            verify,
            jobs,
        } => cmd_pack(
            input,
            output,
            manifest.as_deref(),
            create,
            layout.as_deref(),
            index_format.as_deref(),
            pkg_version.as_deref(),
            pkg_type,
            *block_size,
            no_compress,
            verify,
            jobs,
            rep,
        ),
        Command::ExtractOne {
            ref pkg,
            ref target,
            ref output,
            ref index,
            raw,
            decode_textures,
            keep_zero_alpha,
        } => cmd_extract_one(
            pkg,
            target,
            output.as_deref(),
            index.as_deref(),
            raw,
            decode_textures,
            keep_zero_alpha,
            rep,
        ),
        Command::DumpIndex {
            ref pkg,
            ref output,
        } => cmd_dump_index(pkg, output, rep),
        Command::Download {
            ref input,
            ref output,
            ref base_url,
            ref config,
            ref layout,
            ref from_cache,
            jobs,
            ref pattern,
            limit,
            dry_run,
            overwrite,
            timeout,
            retries,
            ref report,
            raw,
            decode_textures,
            keep_zero_alpha,
            ref index,
        } => cmd_download(
            input,
            output,
            base_url.as_deref(),
            config.as_deref(),
            layout,
            from_cache.as_deref(),
            jobs,
            pattern.as_deref(),
            limit,
            dry_run,
            overwrite,
            timeout,
            retries,
            report.as_deref(),
            raw,
            decode_textures,
            keep_zero_alpha,
            index.as_deref(),
            rep,
        ),
    }
}

fn open_pkg(pkg_path: &str, index: Option<&str>, rep: &Reporter) -> Result<PkgFile> {
    let mut pkg = PkgFile::new(Path::new(pkg_path));
    pkg.open().context("Failed to open pkg")?;
    pkg.read_header(rep).context("Failed to read header")?;
    if let Some(idx_path) = index {
        pkg.load_index_from_file(Path::new(idx_path))
            .context("Failed to load index file")?;
    } else {
        pkg.read_and_parse_index()
            .context("Failed to parse index")?;
    }
    let layout = pkg.layout().map(|l| l.as_str()).unwrap_or("?");
    rep.line(format!("[*] layout: {layout}"));
    Ok(pkg)
}

fn cmd_info(pkg_path: &str, index: Option<&str>, rep: &Reporter) -> Result<()> {
    let pkg = open_pkg(pkg_path, index, rep)?;
    let info = pkg.describe();
    rep.line(format!(
        "[*] {} entries, {} blocks, {} zero-length",
        info["entries"], info["blocks"], info["zero_size_entries"]
    ));
    rep.result(json!({ "command": "info", "info": info }));
    Ok(())
}

fn cmd_list(
    pkg_path: &str,
    pattern: Option<&str>,
    index: Option<&str>,
    rep: &Reporter,
) -> Result<()> {
    let pkg = open_pkg(pkg_path, index, rep)?;
    pkg.list_files(pattern, rep);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_extract(
    pkg_path: &str,
    output: &str,
    index: Option<&str>,
    raw: bool,
    decode_textures: bool,
    keep_zero_alpha: bool,
    images_only: bool,
    no_manifest: bool,
    download_remote: bool,
    download_from_cache: Option<&str>,
    download_base_url: Option<&str>,
    download_jobs: usize,
    jobs: usize,
    rep: &Reporter,
) -> Result<()> {
    let mut pkg = open_pkg(pkg_path, index, rep)?;
    let remote = if download_remote {
        Some(RemoteSource {
            base_url: download_base_url
                .unwrap_or(download::DEFAULT_BASE_URL)
                .to_string(),
            from_cache: download_from_cache.map(PathBuf::from),
            jobs: download_jobs,
            ..Default::default()
        })
    } else {
        None
    };
    let settings = ExtractSettings {
        raw,
        decode_textures,
        images_only,
        manifest: !no_manifest,
        keep_zero_alpha,
        jobs: resolve_jobs(jobs),
        remote,
    };
    let stats = pkg
        .extract_all(Path::new(output), &settings, rep)
        .context("Extract failed")?;
    rep.result(json!({
        "command": "extract",
        "output": output,
        "raw": raw,
        "stats": stats.to_json(),
    }));
    let mut failures = Vec::new();
    if stats.failed > 0 {
        failures.push(format!("{} entries failed to extract", stats.failed));
    }
    if stats.remote_failed > 0 {
        failures.push(format!(
            "{} remote downloads failed (entries left empty)",
            stats.remote_failed
        ));
    }
    if !failures.is_empty() {
        bail!("{}", failures.join("; "));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_pack(
    input: &str,
    output: &str,
    manifest: Option<&str>,
    create: bool,
    layout: Option<&str>,
    index_format: Option<&str>,
    pkg_version: Option<&str>,
    pkg_type: Option<u32>,
    block_size: Option<usize>,
    no_compress: bool,
    verify: bool,
    jobs: usize,
    rep: &Reporter,
) -> Result<()> {
    let layout = match layout {
        Some(text) => Some(
            Layout::parse(text)
                .with_context(|| format!("unknown layout {text:?} (block|direct28|dual44_28)"))?,
        ),
        None => None,
    };
    let index_format = match index_format {
        Some(text) => Some(
            IndexFormat::parse(text)
                .with_context(|| format!("unknown index format {text:?} (inline|wrapped)"))?,
        ),
        None => None,
    };
    let pkg_version = match pkg_version {
        Some(text) => Some(parse_u32(text).with_context(|| format!("bad --pkg-version {text:?}"))?),
        None => None,
    };
    let settings = PackSettings {
        manifest: manifest.map(Into::into),
        layout,
        index_format,
        pkg_version,
        pkg_type,
        block_size,
        compress: !no_compress,
        verify,
        create,
        jobs: resolve_jobs(jobs),
    };
    let stats = pack(Path::new(input), Path::new(output), &settings, rep)?;
    rep.result(json!({
        "command": "pack",
        "output": output,
        "stats": stats.to_json(),
    }));
    Ok(())
}

fn resolve_jobs(jobs: usize) -> usize {
    if jobs > 0 {
        return jobs;
    }
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(16)
}

fn parse_u32(text: &str) -> Result<u32> {
    let t = text.trim();
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        Ok(u32::from_str_radix(hex, 16)?)
    } else {
        Ok(t.parse::<u32>()?)
    }
}

#[allow(clippy::too_many_arguments)]
fn cmd_extract_one(
    pkg_path: &str,
    target: &str,
    output: Option<&str>,
    index: Option<&str>,
    raw: bool,
    decode_textures: bool,
    keep_zero_alpha: bool,
    rep: &Reporter,
) -> Result<()> {
    let mut pkg = open_pkg(pkg_path, index, rep)?;

    let matches = match_targets(&pkg, target);
    let Some(&file_idx) = matches.first() else {
        bail!(
            "no entry matches {target:?} in {pkg_path}; list candidates with \
             `mnpkgtools list {pkg_path} --pattern '*{target}*'`"
        );
    };

    let name = pkg.files[file_idx].name.clone();
    let archive_size = pkg.files[file_idx].uncomp_size;
    if matches.len() > 1 {
        rep.warn(format!(
            "{} entries match {target:?}; using {file_idx} ({name})",
            matches.len()
        ));
    }

    let data = pkg.extract_file(file_idx).context("Extract failed")?;
    if data.is_empty() {
        let hint = if archive_size == 0 {
            " - the archive stores no payload for it (a remote placeholder?); fetch it with \
             `mnpkgtools download`"
        } else {
            ""
        };
        bail!("entry {file_idx} ({name}) extracted to 0 bytes{hint}");
    }

    let mut promoted = false;
    let mut decoded_name = String::new();
    let data = if raw {
        data
    } else if decode_textures {
        match decode_texture_with(&data, DecodeOptions { keep_zero_alpha }) {
            Ok(tex) => {
                promoted = tex.opaque_zero_alpha;
                decoded_name = name.clone();
                tex.png
            }
            Err(skip) => {
                if !skip.is_expected() {
                    rep.warn(format!(
                        "{name} (index {file_idx}): {skip} - wrote the stripped payload"
                    ));
                }
                strip_container(&data).to_vec()
            }
        }
    } else {
        strip_container(&data).to_vec()
    };
    if promoted {
        rep.line(format!(
            "[*] {decoded_name}: the alpha channel is 0 on every pixel (an unused channel in an \
             opaque material); wrote it opaque - --keep-zero-alpha keeps the decoded zeros"
        ));
    }

    let out_path_owned;
    let out_path = match output {
        Some(p) => p,
        None => {
            out_path_owned = Path::new(&name)
                .file_name()
                .map(|f| f.to_string_lossy().into_owned())
                .unwrap_or_else(|| name.clone());
            &out_path_owned
        }
    };

    let mut f =
        fs::File::create(out_path).with_context(|| format!("Failed to create {out_path}"))?;
    f.write_all(&data)
        .with_context(|| format!("Failed to write {out_path}"))?;

    rep.line(format!(
        "[+] {} -> {} ({} bytes)",
        name,
        out_path,
        data.len()
    ));
    rep.result(json!({
        "command": "extract-one",
        "index": file_idx,
        "name": name,
        "output": out_path,
        "bytes": data.len(),
        "zero_alpha_opaque": promoted,
    }));
    Ok(())
}

fn cmd_dump_index(pkg_path: &str, output: &str, rep: &Reporter) -> Result<()> {
    let mut pkg = PkgFile::new(Path::new(pkg_path));
    pkg.open().context("Failed to open pkg")?;
    pkg.read_header(&rep.silenced())
        .context("Failed to read header")?;
    // dump-index only needs the raw index bytes; parsing the index first would
    // read and decompress it twice.
    let bytes = pkg
        .dump_index(Path::new(output))
        .context("Failed to dump index")?;
    rep.line(format!("[+] {bytes} bytes -> {output}"));
    rep.result(json!({
        "command": "dump-index",
        "output": output,
        "bytes": bytes,
    }));
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_download(
    input: &str,
    output: &str,
    base_url: Option<&str>,
    config: Option<&str>,
    layout: &str,
    from_cache: Option<&str>,
    jobs: usize,
    pattern: Option<&str>,
    limit: Option<usize>,
    dry_run: bool,
    overwrite: bool,
    timeout: u64,
    retries: u32,
    report: Option<&str>,
    raw: bool,
    decode_textures: bool,
    keep_zero_alpha: bool,
    index: Option<&str>,
    rep: &Reporter,
) -> Result<()> {
    let layout = DownloadLayout::parse(layout)
        .with_context(|| format!("unknown layout {layout:?} (mirror|cache)"))?;
    let base_url = match (base_url, config) {
        (Some(url), _) => url.to_string(),
        (None, Some(cfg)) => download::base_url_from_config(Path::new(cfg))?,
        (None, None) => download::DEFAULT_BASE_URL.to_string(),
    };

    let path = Path::new(input);
    let (targets, no_hash) = if path.is_dir() {
        download::remote_targets_from_manifest(path)?
    } else {
        let pkg = open_pkg(input, index, rep)?;
        download::remote_targets_from_pkg(&pkg)
    };
    let available = targets.len();
    let targets = download::filter_targets(targets, pattern, limit);
    rep.line(format!(
        "[*] {} remote resources selected of {} available ({} zero-length without a hash), base {}",
        targets.len(),
        available,
        no_hash,
        base_url
    ));

    let payload = if raw {
        PayloadOptions::as_stored()
    } else if decode_textures {
        PayloadOptions::decoded()
    } else {
        PayloadOptions::stripped()
    };
    let payload = PayloadOptions {
        keep_zero_alpha,
        ..payload
    };
    let settings = DownloadSettings {
        source: RemoteSource {
            base_url,
            from_cache: from_cache.map(PathBuf::from),
            jobs,
            overwrite,
            timeout: Duration::from_secs(timeout),
            retries,
        },
        layout,
        payload,
        pattern: pattern.map(Into::into),
        limit,
        dry_run,
        report: report.map(PathBuf::from),
    };
    let stats = download::download(targets, no_hash, Path::new(output), &settings, rep)?;
    rep.result(json!({
        "command": "download",
        "output": output,
        "layout": layout.as_str(),
        "payload": {
            "raw": payload.keep_container,
            "decode_textures": payload.decode_textures,
            "keep_zero_alpha": payload.keep_zero_alpha,
        },
        "base_url": settings.source.base_url,
        "stats": stats.to_json(),
    }));
    Ok(())
}

/// Entry indices `target` selects, in archive order: one exact numeric index, or
/// every entry whose name matches the glob or contains the text.
fn match_targets(pkg: &PkgFile, target: &str) -> Vec<usize> {
    if let Ok(idx) = target.parse::<usize>() {
        if idx < pkg.files.len() {
            return vec![idx];
        }
    }
    pkg.files
        .iter()
        .enumerate()
        .filter(|(_, entry)| glob_match_simple(target, &entry.name) || entry.name.contains(target))
        .map(|(i, _)| i)
        .collect()
}

fn glob_match_simple(pattern: &str, text: &str) -> bool {
    let (p, t) = (pattern.as_bytes(), text.as_bytes());
    let (mut pi, mut ti) = (0, 0);
    let (mut star_pi, mut star_ti) = (usize::MAX, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_pi = pi;
            star_ti = ti;
            pi += 1;
        } else if star_pi != usize::MAX {
            pi = star_pi + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}
