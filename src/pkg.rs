// allow: SIZE_OK — indivisible .pkg parser/extractor: the three index layouts, the
// per-entry storage rules and the manifest/extraction contract are one unit of knowledge
// and are read together (marker kept from the pre-refactor file).
//! PKG container reader: header, the three index layouts, and extraction.
//!
//! Index layouts (verified against real archives, see docs/re/topics/pkg_loader_internals.md):
//!
//! - block (`first_res.pkg`, `game_script.pkg`, `common_res.pkg`, …):
//!   `[sec1_count][44B: hash16|off|size|hash2_16|flags][sec2_count][12B: poff|size|extra]`
//!   `[name_count][len|name|pad4|val][block_count][8B: uncomp|comp]`
//!   Older clients (pkg type 0x40..0x7F) keep the block table outside the
//!   compressed index; [`PkgFile::parse_wrapped_index`] handles that encoding.
//! - direct28 (`material_res.pkg`):
//!   `[count][28B: hash16|off|size|flags][name_count][len|name|val]`
//! - dual44_28 (`engine_res.pkg`):
//!   `[count][44B prelude until flag==0][28B tail][name_count][len|name|val]`
//!
//! Per-entry index fields that are not fully understood (`hash16`, `hash2`,
//! `flags`, block `extra`) are captured verbatim in [`EntryRecord`] so that
//! repacking can write them back unchanged.
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{bail, Context, Result};
use byteorder::{LittleEndian, ReadBytesExt};
use serde_json::json;

use crate::container::parse_container;
use crate::manifest::{
    ExtractOptions, IndexFormat, IndexRaw, Layout, Manifest, ManifestEntry, SourceInfo, Stored,
    MANIFEST_FORMAT,
};
use crate::paths::{PathAllocator, SafeName};
use crate::report::{Reporter, MAX_WARN_LINES};

const ENTRY_INDEX_SEC2_FLAG: u32 = 0x8000_0000;
const DEFAULT_MAX_CACHE: usize = 512 * 1024 * 1024;
/// Blocks decompressed at once by one extraction worker (sequential access
/// never needs more; a 1 MiB cache still covers a 4-block file).
const WORKER_CACHE_BYTES: usize = 1 << 20;
/// Entries handed to one worker before it takes the next chunk: small enough
/// for load balance, large enough that adjacent entries reuse their block.
const EXTRACT_CHUNK: usize = 256;

/// Raw fields of one index entry, kept for lossless repacking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EntryRecord {
    pub hash: [u8; 16],
    pub hash2: [u8; 16],
    pub flags: u32,
    /// Block layout: entry came from the 44-byte (sec1) table.
    pub sec1: bool,
}

fn hex16(bytes: &[u8; 16]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(32);
    for b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0F) as usize] as char);
    }
    s
}

impl EntryRecord {
    pub fn hash_hex(&self) -> String {
        hex16(&self.hash)
    }

    pub fn hash2_hex(&self) -> String {
        hex16(&self.hash2)
    }

    pub fn is_empty(&self) -> bool {
        self.hash == [0; 16] && self.hash2 == [0; 16] && self.flags == 0
    }
}

#[derive(Debug, Clone)]
pub struct FileEntry {
    pub name: String,
    pub uncomp_offset: u32,
    pub uncomp_size: u32,
    /// Bytes the entry occupies in the archive (direct layouts); 0 for block
    /// layouts, where payloads live inside shared compressed blocks.
    pub packed_size: u32,
    /// Direct layouts: payload is stored as `[4B uncompressed size][LZ4]`.
    pub compressed: bool,
    pub record: EntryRecord,
}

pub struct PkgFile {
    path: PathBuf,
    file: Option<File>,
    pub file_size: u64,
    pub pkg_version: u32,
    pub pkg_type: u32,
    pub index_offset: u32,
    pub index_size: u32,

    sec1_entries: Vec<(u32, u32)>,
    sec1_records: Vec<EntryRecord>,
    sec2_entries: Vec<(u32, u32)>,
    sec2_records: Vec<EntryRecord>,
    blocks: Vec<(u32, u32)>,
    block_comp_offsets: Vec<u64>,
    block_uncomp_offsets: Vec<u64>,

    direct_layout: bool,
    layout: Option<Layout>,
    index_format: IndexFormat,
    block_size: u32,

    pub files: Vec<FileEntry>,

    block_cache: BlockCache,
}

/// Decompress LZ4 data that has a 4-byte LE uncompressed-size header prefix.
fn lz4_decompress_with_header(data: &[u8]) -> Result<Vec<u8>> {
    if data.len() < 4 {
        bail!("LZ4 data too short for header");
    }
    let decomp_size = (&data[..4]).read_u32::<LittleEndian>()? as usize;
    let compressed = &data[4..];
    lz4_flex::decompress(compressed, decomp_size)
        .map_err(|e| anyhow::anyhow!("LZ4 decompression failed: {}", e))
}

/// Decompressed blocks shared between entries as `Arc`s: a 256 KiB block is
/// reused by dozens of entries, and copying it per entry dominated block
/// extraction (110k entries × 256 KiB ≈ 28 GiB of memcpy on `common_res.pkg`).
struct BlockCache {
    map: HashMap<usize, Arc<Vec<u8>>>,
    order: VecDeque<usize>,
    bytes: usize,
    max_bytes: usize,
}

impl BlockCache {
    fn new(max_bytes: usize) -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
            max_bytes,
        }
    }

    fn get(&self, bi: usize) -> Option<Arc<Vec<u8>>> {
        self.map.get(&bi).cloned()
    }

    /// Insert in access order; evict the oldest until the cache fits again.
    fn insert(&mut self, bi: usize, block: Arc<Vec<u8>>) {
        let len = block.len();
        if self.map.insert(bi, block).is_none() {
            self.order.push_back(bi);
            self.bytes += len;
        }
        while self.bytes > self.max_bytes {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            if let Some(removed) = self.map.remove(&old) {
                self.bytes = self.bytes.saturating_sub(removed.len());
            }
        }
    }
}

fn read_block(
    file: &mut File,
    blocks: &[(u32, u32)],
    comp_offsets: &[u64],
    cache: &mut BlockCache,
    bi: usize,
) -> Result<Arc<Vec<u8>>> {
    if let Some(cached) = cache.get(bi) {
        return Ok(cached);
    }

    let (uncomp_size, comp_size) = blocks[bi];
    file.seek(SeekFrom::Start(comp_offsets[bi]))?;
    let mut comp_data = vec![0u8; comp_size as usize];
    file.read_exact(&mut comp_data)?;

    let decomp = if comp_size >= uncomp_size {
        comp_data.truncate(uncomp_size as usize);
        comp_data
    } else {
        lz4_flex::decompress(&comp_data, uncomp_size as usize)
            .map_err(|e| anyhow::anyhow!("Block {} decompression failed: {}", bi, e))?
    };

    let block = Arc::new(decomp);
    cache.insert(bi, Arc::clone(&block));
    Ok(block)
}

#[allow(clippy::too_many_arguments)]
fn read_entry_from(
    file: &mut File,
    direct: bool,
    per_entry_lz4: bool,
    files: &[FileEntry],
    blocks: &[(u32, u32)],
    comp_offsets: &[u64],
    uncomp_offsets: &[u64],
    cache: &mut BlockCache,
    file_idx: usize,
) -> Result<(Vec<u8>, bool)> {
    if file_idx >= files.len() {
        return Ok((Vec::new(), false));
    }
    let entry = &files[file_idx];
    let uncomp_off = entry.uncomp_offset;
    let uncomp_size = entry.uncomp_size;

    if uncomp_size == 0 {
        return Ok((Vec::new(), false));
    }

    if direct {
        file.seek(SeekFrom::Start(uncomp_off as u64))?;
        let mut data = vec![0u8; uncomp_size as usize];
        file.read_exact(&mut data)?;
        // Only a flagged entry is `[4B size][LZ4]`; probing every raw payload
        // wastes a decompression attempt per entry and can misread data whose
        // first four bytes happen to look like a size.
        if entry.compressed && uncomp_size >= 4 {
            let dsz = (&data[..4]).read_u32::<LittleEndian>()? as usize;
            if dsz > 0 && dsz <= 64 * 1024 * 1024 && uncomp_size - 4 >= 8 {
                if let Ok(out) = lz4_flex::decompress(&data[4..], dsz) {
                    return Ok((out, true));
                }
            }
        }
        return Ok((data, false));
    }

    let start = uncomp_off as u64;
    let end = start + uncomp_size as u64;

    let bi_start = uncomp_offsets.partition_point(|&x| x <= start);
    let bi_start = bi_start.saturating_sub(1);

    let mut data = Vec::with_capacity(uncomp_size as usize);
    for bi in bi_start..blocks.len() {
        let bstart = uncomp_offsets[bi];
        let bend = uncomp_offsets[bi + 1];
        if bstart >= end {
            break;
        }
        if bend <= start {
            continue;
        }
        let block = read_block(file, blocks, comp_offsets, cache, bi)?;
        let from = if start > bstart {
            (start - bstart) as usize
        } else {
            0
        };
        let to = std::cmp::min((bend - bstart) as usize, (end - bstart) as usize);
        data.extend_from_slice(&block[from..to]);
    }

    if per_entry_lz4 && entry.compressed {
        if let Ok(out) = lz4_decompress_with_header(&data) {
            return Ok((out, true));
        }
    }

    Ok((data, true))
}

/// One entry's extraction result: the manifest record plus the counters a
/// worker contributes to the run totals.
struct EntryOutcome {
    manifest: ManifestEntry,
    counters: ExtractStats,
    remote: Option<crate::download::RemoteTarget>,
    warning: Option<String>,
}

/// Extract one entry. Every input is read-only except the worker's own file
/// handle, block cache and verified-directory sets, so entries are independent.
#[allow(clippy::too_many_arguments)]
fn extract_entry(
    file: &mut File,
    direct: bool,
    per_entry_lz4: bool,
    files: &[FileEntry],
    blocks: &[(u32, u32)],
    comp_offsets: &[u64],
    uncomp_offsets: &[u64],
    cache: &mut BlockCache,
    i: usize,
    safe: &SafeName,
    output_dir: &Path,
    canon_root: &Path,
    settings: &ExtractSettings,
    verified: &mut HashSet<PathBuf>,
    fresh: &mut HashSet<PathBuf>,
) -> EntryOutcome {
    let entry = &files[i];
    let name = &entry.name;
    let archive_size = entry.uncomp_size as u64;
    let mut counters = ExtractStats::default();
    let mut stored = Stored::Raw;
    let mut rel_path = String::new();
    let mut size = archive_size;
    let mut remote = None;
    let mut warning = None;

    if settings.images_only && !is_image_name(name) {
        stored = Stored::Skipped;
        counters.skipped = 1;
    } else if let Err(e) = contained_target(output_dir, canon_root, &safe.rel, verified, fresh) {
        counters.failed = 1;
        warning = Some(format!("{i} ({name}): {e}"));
    } else if archive_size == 0 {
        let target = output_dir.join(&safe.rel);
        // A remote placeholder may already hold a payload fetched by an
        // earlier run; with --raw --download-remote keep it so a re-run
        // resumes instead of truncating and re-fetching every resource.
        // Only --raw resumes: the stored form is then unambiguous.
        let resume = settings.remote.is_some()
            && settings.raw
            && fs::metadata(&target)
                .map(|m| m.is_file() && m.len() > 0)
                .unwrap_or(false);
        let written = if resume {
            Ok(())
        } else {
            fs::write(&target, [])
        };
        match written {
            Ok(()) => {
                rel_path = safe.rel.clone();
                stored = Stored::Empty;
                size = 0;
                counters.empty = 1;
                counters.extracted = 1;
                if settings.remote.is_some() {
                    let hash = entry.record.hash_hex();
                    if crate::download::is_usable_hash(&hash) {
                        let mut job = crate::download::RemoteTarget::new(
                            i,
                            name.clone(),
                            hash,
                            entry.record.flags & 1 == 1,
                        );
                        job.rel = Some(safe.rel.clone());
                        remote = Some(job);
                    }
                }
            }
            Err(e) => {
                counters.failed = 1;
                warning = Some(format!("{i} ({name}): {e}"));
            }
        }
    } else {
        match read_entry_from(
            file,
            direct,
            per_entry_lz4,
            files,
            blocks,
            comp_offsets,
            uncomp_offsets,
            cache,
            i,
        ) {
            Ok((data, _)) if data.is_empty() => {
                counters.failed = 1;
                warning = Some(format!("{i} ({name}): empty extraction"));
            }
            Ok((data, _)) => {
                // Keep borrowed payloads borrowed: stripping the container header
                // must not memmove the whole entry just to write a suffix of it.
                let final_data: Cow<'_, [u8]> = if settings.raw {
                    Cow::Borrowed(&data)
                } else {
                    match parse_container(&data) {
                        Some((hdr_size, _pay_size, meta)) => {
                            counters.containers = 1;
                            if settings.decode_textures && meta.container_type == 2 {
                                let decode_opts = crate::container::DecodeOptions {
                                    keep_zero_alpha: settings.keep_zero_alpha,
                                };
                                match crate::container::decode_texture_with(&data, decode_opts) {
                                    Ok(tex) => {
                                        stored = Stored::Decoded;
                                        counters.textures = 1;
                                        if tex.opaque_zero_alpha {
                                            counters.zero_alpha_opaque = 1;
                                        }
                                        Cow::Owned(tex.png)
                                    }
                                    Err(skip) => {
                                        stored = Stored::Stripped;
                                        if !skip.is_expected() {
                                            counters.textures_skipped = 1;
                                            warning = Some(format!(
                                                "{i} ({name}): {skip} - wrote the stripped payload"
                                            ));
                                        }
                                        Cow::Borrowed(&data[hdr_size..])
                                    }
                                }
                            } else {
                                stored = Stored::Stripped;
                                Cow::Borrowed(&data[hdr_size..])
                            }
                        }
                        None => Cow::Borrowed(&data),
                    }
                };

                let target = output_dir.join(&safe.rel);
                match write_entry(&target, &final_data) {
                    Ok(()) => {
                        size = final_data.len() as u64;
                        counters.bytes_written = final_data.len() as u64;
                        counters.extracted = 1;
                        rel_path = safe.rel.clone();
                    }
                    Err(e) => {
                        counters.failed = 1;
                        warning = Some(format!("{i} ({name}): {e}"));
                    }
                }
            }
            Err(e) => {
                counters.failed = 1;
                warning = Some(format!("{i} ({name}): {e}"));
            }
        }
    }

    let manifest = ManifestEntry {
        index: i,
        name: name.clone(),
        size,
        path: rel_path,
        stored,
        rewritten: safe.rewritten(),
        notes: safe.reasons.clone(),
        idx: IndexRaw {
            hash: entry.record.hash_hex(),
            hash2: if entry.record.hash2 == [0u8; 16] {
                None
            } else {
                Some(entry.record.hash2_hex())
            },
            flags: entry.record.flags,
            table: if entry.record.sec1 {
                Some("sec1".into())
            } else {
                None
            },
        },
        archive_size,
        compressed: entry.compressed,
    };

    EntryOutcome {
        manifest,
        counters,
        remote,
        warning,
    }
}

impl PkgFile {
    pub fn new(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            file: None,
            file_size: 0,
            pkg_version: 0,
            pkg_type: 0,
            index_offset: 0,
            index_size: 0,
            sec1_entries: Vec::new(),
            sec1_records: Vec::new(),
            sec2_entries: Vec::new(),
            sec2_records: Vec::new(),
            blocks: Vec::new(),
            block_comp_offsets: Vec::new(),
            block_uncomp_offsets: Vec::new(),
            direct_layout: false,
            layout: None,
            index_format: IndexFormat::Inline,
            block_size: crate::manifest::default_block_size(),
            files: Vec::new(),
            block_cache: BlockCache::new(DEFAULT_MAX_CACHE),
        }
    }

    pub fn open(&mut self) -> Result<()> {
        let f = File::open(&self.path)
            .with_context(|| format!("Failed to open {}", self.path.display()))?;
        self.file_size = f.metadata()?.len();
        self.file = Some(f);
        Ok(())
    }

    pub fn close(&mut self) {
        self.file = None;
    }

    /// Replace the decoded-block cache limit (used by verification, which only
    /// needs the current block and should not retain a whole archive).
    pub fn set_cache_limit(&mut self, bytes: usize) {
        self.block_cache = BlockCache::new(bytes.max(1));
    }

    pub fn layout(&self) -> Option<Layout> {
        self.layout
    }

    pub fn block_count(&self) -> usize {
        self.blocks.len()
    }

    /// Block layout: the `(uncompressed, compressed)` size of every block.
    pub fn blocks(&self) -> &[(u32, u32)] {
        &self.blocks
    }

    /// How the block-table index is stored (inline or wrapped).
    pub fn index_format(&self) -> IndexFormat {
        self.index_format
    }

    /// Block size the archive was written with (0 when it has no block table).
    pub fn block_size(&self) -> u32 {
        self.block_size
    }

    pub fn read_header(&mut self, rep: &Reporter) -> Result<()> {
        let f = self.file.as_mut().context("File not opened")?;
        f.seek(SeekFrom::Start(0))?;
        let mut hdr = [0u8; 16];
        f.read_exact(&mut hdr)?;

        let mut rdr: &[u8] = &hdr;
        self.pkg_version = rdr.read_u32::<LittleEndian>()?;
        self.pkg_type = rdr.read_u32::<LittleEndian>()?;
        self.index_offset = rdr.read_u32::<LittleEndian>()?;
        self.index_size = rdr.read_u32::<LittleEndian>()?;

        rep.line("[Header]");
        rep.line(format!("  pkg version:  {}", self.pkg_version));
        rep.line(format!("  pkg type:     {}", self.pkg_type));
        rep.line(format!(
            "  index_offset: {} (0x{:X})",
            self.index_offset, self.index_offset
        ));
        rep.line(format!(
            "  index_size:   {} (0x{:X})",
            self.index_size, self.index_size
        ));
        rep.line(format!("  file_size:    {}", self.file_size));

        let end = self.index_offset as u64 + self.index_size as u64;
        if end == self.file_size {
            rep.line("  [OK] index_offset + index_size == file_size");
        } else {
            rep.warn(format!(
                "index end != file_size (diff={})",
                self.file_size as i64 - end as i64
            ));
        }
        Ok(())
    }

    pub fn read_and_parse_index(&mut self) -> Result<bool> {
        if self.index_size == 0 {
            return Ok(false);
        }
        let idx_offset = self.index_offset;
        let idx_size = self.index_size;

        let f = self.file.as_mut().context("File not opened")?;
        f.seek(SeekFrom::Start(idx_offset as u64))?;
        let mut raw = vec![0u8; idx_size as usize];
        f.read_exact(&mut raw)?;

        if self.pkg_type & 0xFFFF_FFC0 == 0x40 {
            if self.parse_wrapped_index(&raw)? {
                self.layout = Some(Layout::Block);
                return Ok(true);
            }
            bail!("Unrecognized wrapped pkg index layout");
        }

        let idx = lz4_decompress_with_header(&raw)?;
        self.parse_index(&idx)
    }

    pub fn load_index_from_file(&mut self, index_path: &Path) -> Result<bool> {
        let idx = fs::read(index_path)
            .with_context(|| format!("Failed to read index file {}", index_path.display()))?;
        self.parse_index(&idx)
    }

    fn parse_index(&mut self, idx: &[u8]) -> Result<bool> {
        if self.parse_block(idx).unwrap_or(false) {
            self.layout = Some(Layout::Block);
            self.index_format = IndexFormat::Inline;
            self.block_size = crate::manifest::default_block_size();
            return Ok(true);
        }
        if self.parse_28b_layout(idx)? {
            self.layout = Some(Layout::Direct28);
            self.index_format = IndexFormat::Inline;
            self.block_size = 0;
            return Ok(true);
        }
        if self.parse_44_28_layout(idx)? {
            self.layout = Some(Layout::Dual44_28);
            self.index_format = IndexFormat::Inline;
            self.block_size = 0;
            return Ok(true);
        }
        bail!("Unrecognized pkg index layout")
    }

    /// `engine_res.pkg` (v9) layout:
    /// `[count][44B×N1 (hash16|off|size|flag|hash2)][28B×N2 (off|size|flag|hash12)][name_count][names]`
    /// with `count == N1+N2` and both tables' `off` sequences physically
    /// contiguous (files stored back-to-back, each `[4B size][LZ4]` or raw).
    /// The N1 border is found by scanning the contiguous 44B prefix.
    fn parse_44_28_layout(&mut self, idx: &[u8]) -> Result<bool> {
        let mut off: usize = 0;
        if idx.len() < 8 {
            return Ok(false);
        }
        let count = read_u32_le(idx, &mut off)? as usize;
        if count == 0 || count > (1 << 24) {
            return Ok(false);
        }

        let mut n1 = 0usize;
        let mut entries: Vec<(u32, u32)> = Vec::new();
        let mut records: Vec<EntryRecord> = Vec::new();
        let mut prev_end: Option<u32> = None;
        while off + 44 <= idx.len() && n1 < count {
            let e_off = &idx[off..off + 44];
            let o = u32::from_le_bytes(e_off[16..20].try_into()?);
            let s = u32::from_le_bytes(e_off[20..24].try_into()?);
            let fl = u32::from_le_bytes(e_off[24..28].try_into()?);
            if fl == 0 {
                break;
            }
            if prev_end.is_some() && o != prev_end.unwrap() {
                break;
            }
            let mut rec = EntryRecord::default();
            rec.hash.copy_from_slice(&e_off[0..16]);
            rec.hash2.copy_from_slice(&e_off[28..44]);
            rec.flags = fl;
            rec.sec1 = true;
            entries.push((o, s));
            records.push(rec);
            prev_end = Some(o.saturating_add(s));
            off += 44;
            n1 += 1;
        }
        if n1 == 0 || n1 >= count {
            return Ok(false);
        }

        let n2_alloc = count - n1;
        for _ in 0..n2_alloc {
            if off + 28 > idx.len() {
                return Ok(false);
            }
            let o = u32::from_le_bytes(idx[off + 16..off + 20].try_into()?);
            let s = u32::from_le_bytes(idx[off + 20..off + 24].try_into()?);
            let fl = u32::from_le_bytes(idx[off + 24..off + 28].try_into()?);
            if prev_end.is_some() && o != prev_end.unwrap() {
                return Ok(false);
            }
            let mut rec = EntryRecord::default();
            rec.hash.copy_from_slice(&idx[off..off + 16]);
            rec.flags = fl;
            entries.push((o, s));
            records.push(rec);
            prev_end = Some(o.saturating_add(s));
            off += 28;
        }

        if off + 4 > idx.len() {
            return Ok(false);
        }
        let name_count = read_u32_le(idx, &mut off)? as usize;
        if name_count == 0 || name_count > (1 << 24) {
            return Ok(false);
        }
        let mut name_mappings: Vec<(u32, String)> = Vec::with_capacity(name_count);
        for _ in 0..name_count {
            if off + 4 > idx.len() {
                return Ok(false);
            }
            let name_len = read_u32_le(idx, &mut off)? as usize;
            if name_len == 0 || name_len > 4096 || off + name_len + 4 > idx.len() {
                return Ok(false);
            }
            let name = String::from_utf8_lossy(&idx[off..off + name_len]).into_owned();
            off += name_len;
            let val = read_u32_le(idx, &mut off)?;
            name_mappings.push((val, name));
        }
        if off != idx.len() {
            return Ok(false);
        }

        self.direct_layout = true;
        self.sec1_entries = entries;
        self.sec1_records = records;
        self.blocks.clear();
        self.files = Vec::with_capacity(name_mappings.len());
        for (val, name) in name_mappings {
            let si = (val & 0x7FFF_FFFF) as usize;
            if si >= self.sec1_entries.len() {
                return Ok(false);
            }
            let (uoff, usz) = self.sec1_entries[si];
            let record = self.sec1_records[si];
            self.files.push(FileEntry {
                name,
                uncomp_offset: uoff,
                uncomp_size: usz,
                packed_size: usz,
                compressed: record.flags & 1 == 1,
                record,
            });
        }
        Ok(true)
    }

    /// Older clients store the block table outside the LZ4 index:
    /// `[16B reserved][BE u32 block_count][BE (uncomp,comp) × N]`
    /// `[LE u32 inner_size][LZ4 inner]`.
    ///
    /// The inner index is `[u32 count]`, then per entry
    /// `hash16|off|size|flags` (plus `hash2` when `flags & 0x20`), then
    /// `[u32 name_count][len|name|pad4|val]`. `off` is relative to the data
    /// start at file offset 16; `flags & 1` marks an entry stored as
    /// `[4B size][LZ4]` inside the uncompressed stream.
    fn parse_wrapped_index(&mut self, raw: &[u8]) -> Result<bool> {
        if raw.len() < 20 {
            return Ok(false);
        }
        let block_count = u32::from_be_bytes(raw[16..20].try_into()?) as usize;
        if block_count > (1 << 24) {
            return Ok(false);
        }
        let table_end = 20usize
            .checked_add(
                block_count
                    .checked_mul(8)
                    .context("wrapped block table size overflow")?,
            )
            .context("wrapped block table size overflow")?;
        if table_end + 4 > raw.len() {
            return Ok(false);
        }

        let mut blocks = Vec::with_capacity(block_count);
        for i in 0..block_count {
            let at = 20 + i * 8;
            let uncomp = u32::from_be_bytes(raw[at..at + 4].try_into()?);
            let comp = u32::from_be_bytes(raw[at + 4..at + 8].try_into()?);
            blocks.push((uncomp, comp));
        }

        let inner_size = u32::from_le_bytes(raw[table_end..table_end + 4].try_into()?) as usize;
        let inner = lz4_flex::decompress(&raw[table_end + 4..], inner_size)
            .map_err(|e| anyhow::anyhow!("wrapped index LZ4 decompression failed: {e}"))?;

        let mut off = 0usize;
        let count = read_u32_le(&inner, &mut off)? as usize;
        if count == 0 || count > (1 << 24) {
            return Ok(false);
        }
        let mut records = Vec::with_capacity(count);
        for _ in 0..count {
            if off + 28 > inner.len() {
                return Ok(false);
            }
            let mut record = EntryRecord::default();
            record.hash.copy_from_slice(&inner[off..off + 16]);
            let entry_off = u32::from_le_bytes(inner[off + 16..off + 20].try_into()?);
            let size = u32::from_le_bytes(inner[off + 20..off + 24].try_into()?);
            record.flags = u32::from_le_bytes(inner[off + 24..off + 28].try_into()?);
            off += 28;
            if record.flags & 0x20 != 0 {
                if off + 16 > inner.len() {
                    return Ok(false);
                }
                record.hash2.copy_from_slice(&inner[off..off + 16]);
                off += 16;
            }
            records.push((entry_off, size, record));
        }

        let name_count = read_u32_le(&inner, &mut off)? as usize;
        if name_count > (1 << 24) {
            return Ok(false);
        }
        let mut names: Vec<Option<String>> = (0..count).map(|_| None).collect();
        for _ in 0..name_count {
            let name_len = read_u32_le(&inner, &mut off)? as usize;
            if name_len == 0 || name_len > 4096 || off + name_len + 4 > inner.len() {
                return Ok(false);
            }
            let name = String::from_utf8_lossy(&inner[off..off + name_len]).into_owned();
            off += name_len;
            off = (off + 3) & !3;
            let val = read_u32_le(&inner, &mut off)? as usize;
            if val < count {
                names[val] = Some(name);
            }
        }
        if off != inner.len() {
            return Ok(false);
        }

        self.block_comp_offsets = vec![16];
        self.block_uncomp_offsets = vec![16];
        for &(u, c) in &blocks {
            let last_comp = *self.block_comp_offsets.last().unwrap();
            self.block_comp_offsets.push(last_comp + c as u64);
            let last_uncomp = *self.block_uncomp_offsets.last().unwrap();
            self.block_uncomp_offsets.push(last_uncomp + u as u64);
        }
        self.blocks = blocks;
        self.direct_layout = false;
        self.index_format = IndexFormat::Wrapped;
        self.block_size = crate::pack::WRAPPED_BLOCK_SIZE as u32;
        self.sec1_entries.clear();
        self.sec1_records.clear();
        self.sec2_entries.clear();
        self.sec2_records.clear();

        let mut files = Vec::with_capacity(count);
        for (i, slot) in names.into_iter().enumerate() {
            let Some(name) = slot else { continue };
            let (entry_off, size, record) = records[i];
            files.push(FileEntry {
                name,
                uncomp_offset: entry_off.saturating_add(16),
                uncomp_size: size,
                packed_size: 0,
                compressed: record.flags & 1 == 1,
                record,
            });
        }
        self.files = files;
        Ok(true)
    }

    /// Block layout, verified against `first_res.pkg` and `game_script.pkg`:
    /// `[sec1_count][44B entries][sec2_count][12B entries][sec3_count][names][sec4_count][8B blocks]`.
    fn parse_block(&mut self, idx: &[u8]) -> Result<bool> {
        let mut off: usize = 0;

        if off + 4 > idx.len() {
            return Ok(false);
        }
        let sec1_count = read_u32_le(idx, &mut off)? as usize;
        if sec1_count > (1 << 24) {
            return Ok(false);
        }

        self.sec1_entries = Vec::with_capacity(sec1_count);
        self.sec1_records = Vec::with_capacity(sec1_count);
        for _ in 0..sec1_count {
            if off + 44 > idx.len() {
                return Ok(false);
            }
            let rec = &idx[off..off + 44];
            let mut record = EntryRecord::default();
            record.hash.copy_from_slice(&rec[0..16]);
            record.hash2.copy_from_slice(&rec[24..40]);
            record.flags = u32::from_le_bytes(rec[40..44].try_into()?);
            record.sec1 = true;
            self.sec1_entries.push((
                u32::from_le_bytes(rec[16..20].try_into()?),
                u32::from_le_bytes(rec[20..24].try_into()?),
            ));
            self.sec1_records.push(record);
            off += 44;
        }

        if off + 4 > idx.len() {
            return Ok(false);
        }
        let sec2_count = read_u32_le(idx, &mut off)? as usize;
        if sec2_count > (1 << 24) {
            return Ok(false);
        }

        self.sec2_entries = Vec::with_capacity(sec2_count);
        self.sec2_records = Vec::with_capacity(sec2_count);
        for _ in 0..sec2_count {
            if off + 12 > idx.len() {
                return Ok(false);
            }
            let cumul = read_u32_le(idx, &mut off)?;
            let size = read_u32_le(idx, &mut off)?;
            let extra = read_u32_le(idx, &mut off)?;
            self.sec2_entries.push((cumul, size));
            self.sec2_records.push(EntryRecord {
                flags: extra,
                ..Default::default()
            });
        }

        if off + 4 > idx.len() {
            return Ok(false);
        }
        let sec3_count = read_u32_le(idx, &mut off)? as usize;
        if sec3_count > (1 << 24) {
            return Ok(false);
        }

        let mut name_mappings: Vec<(u32, String)> = Vec::with_capacity(sec3_count);
        let mut sec3_complete = true;
        for _ in 0..sec3_count {
            if off + 4 > idx.len() {
                sec3_complete = false;
                break;
            }
            let name_len = read_u32_le(idx, &mut off)? as usize;
            if name_len == 0 || name_len > 4096 {
                sec3_complete = false;
                break;
            }
            let str_end = off + name_len;
            if str_end > idx.len() {
                sec3_complete = false;
                break;
            }
            let name = String::from_utf8_lossy(&idx[off..str_end]).into_owned();
            off = (str_end + 3) & !3;
            if off + 4 > idx.len() {
                sec3_complete = false;
                break;
            }
            let val = read_u32_le(idx, &mut off)?;
            name_mappings.push((val, name));
        }
        if !sec3_complete || name_mappings.is_empty() {
            return Ok(false);
        }

        if off + 4 > idx.len() {
            return Ok(false);
        }
        let block_count = read_u32_le(idx, &mut off)? as usize;
        if block_count > (1 << 24) {
            return Ok(false);
        }

        self.blocks = Vec::with_capacity(block_count);
        for _ in 0..block_count {
            if off + 8 > idx.len() {
                return Ok(false);
            }
            let u = read_u32_le(idx, &mut off)?;
            let c = read_u32_le(idx, &mut off)?;
            self.blocks.push((u, c));
        }
        if off != idx.len() {
            return Ok(false);
        }

        self.block_comp_offsets = vec![16];
        self.block_uncomp_offsets = vec![16];
        for &(u, c) in &self.blocks {
            let last_comp = *self.block_comp_offsets.last().unwrap();
            self.block_comp_offsets.push(last_comp + c as u64);
            let last_uncomp = *self.block_uncomp_offsets.last().unwrap();
            self.block_uncomp_offsets.push(last_uncomp + u as u64);
        }

        self.direct_layout = false;
        self.files = Vec::with_capacity(name_mappings.len());
        for (val, name) in name_mappings {
            let (offset, size, record) = if val & ENTRY_INDEX_SEC2_FLAG != 0 {
                let si = (val & 0x7FFF_FFFF) as usize;
                if si >= self.sec2_entries.len() {
                    return Ok(false);
                }
                let (o, s) = self.sec2_entries[si];
                (o, s, self.sec2_records[si])
            } else {
                let si = val as usize;
                if si >= self.sec1_entries.len() {
                    return Ok(false);
                }
                let (o, s) = self.sec1_entries[si];
                (o, s, self.sec1_records[si])
            };
            self.files.push(FileEntry {
                name,
                uncomp_offset: offset,
                uncomp_size: size,
                packed_size: 0,
                compressed: true,
                record,
            });
        }
        Ok(true)
    }

    /// Newer layout observed in `material_res.pkg` (v1): `[count][28B entries][name_count][names]`
    /// where entry = 28B `[hash16 | physical_off | size | flags]` and the name table is the final
    /// section: `[name_len][name bytes][val]` with NO 4-byte padding. The name's `val` indexes the
    /// entry table. File data lives contiguously at `physical_off` (either raw or `[4B size][LZ4]`).
    fn parse_28b_layout(&mut self, idx: &[u8]) -> Result<bool> {
        let mut off: usize = 0;

        if off + 8 > idx.len() {
            return Ok(false);
        }
        let count = read_u32_le(idx, &mut off)? as usize;
        if count == 0 || count > (1 << 24) {
            return Ok(false);
        }

        let mut entries: Vec<(u32, u32)> = Vec::with_capacity(count);
        let mut records: Vec<EntryRecord> = Vec::with_capacity(count);
        for _ in 0..count {
            if off + 28 > idx.len() {
                return Ok(false);
            }
            let mut record = EntryRecord::default();
            record.hash.copy_from_slice(&idx[off..off + 16]);
            let physical_off = u32::from_le_bytes(idx[off + 16..off + 20].try_into()?);
            let size = u32::from_le_bytes(idx[off + 20..off + 24].try_into()?);
            record.flags = u32::from_le_bytes(idx[off + 24..off + 28].try_into()?);
            entries.push((physical_off, size));
            records.push(record);
            off += 28;
        }

        if off + 4 > idx.len() {
            return Ok(false);
        }
        let name_count = read_u32_le(idx, &mut off)? as usize;
        if name_count == 0 || name_count > (1 << 24) {
            return Ok(false);
        }

        let mut name_mappings: Vec<(u32, String)> = Vec::with_capacity(name_count);
        for _ in 0..name_count {
            if off + 4 > idx.len() {
                return Ok(false);
            }
            let name_len = read_u32_le(idx, &mut off)? as usize;
            if name_len == 0 || name_len > 4096 || off + name_len + 4 > idx.len() {
                return Ok(false);
            }
            let name = String::from_utf8_lossy(&idx[off..off + name_len]).into_owned();
            off += name_len;
            let val = read_u32_le(idx, &mut off)?;
            name_mappings.push((val, name));
        }

        if off != idx.len() {
            return Ok(false);
        }

        self.direct_layout = true;
        self.sec1_entries = entries;
        self.sec1_records = records;
        self.blocks.clear();
        self.files = Vec::with_capacity(name_mappings.len());
        for (val, name) in name_mappings {
            let si = (val & 0x7FFF_FFFF) as usize;
            if si >= self.sec1_entries.len() {
                return Ok(false);
            }
            let (uoff, usz) = self.sec1_entries[si];
            let record = self.sec1_records[si];
            self.files.push(FileEntry {
                name,
                uncomp_offset: uoff,
                uncomp_size: usz,
                packed_size: usz,
                compressed: record.flags & 1 == 1,
                record,
            });
        }
        Ok(true)
    }

    /// Read one entry's payload; the flag reports whether it was LZ4-wrapped.
    pub fn read_entry(&mut self, file_idx: usize) -> Result<(Vec<u8>, bool)> {
        let f = self.file.as_mut().context("File not opened")?;
        read_entry_from(
            f,
            self.direct_layout,
            self.index_format == IndexFormat::Wrapped,
            &self.files,
            &self.blocks,
            &self.block_comp_offsets,
            &self.block_uncomp_offsets,
            &mut self.block_cache,
            file_idx,
        )
    }

    pub fn extract_file(&mut self, file_idx: usize) -> Result<Vec<u8>> {
        Ok(self.read_entry(file_idx)?.0)
    }

    /// Write every entry to `output_dir` and (unless disabled) a manifest.
    pub fn extract_all(
        &mut self,
        output_dir: &Path,
        settings: &ExtractSettings,
        rep: &Reporter,
    ) -> Result<ExtractStats> {
        fs::create_dir_all(output_dir)?;
        let total = self.files.len();
        let mut alloc = PathAllocator::new();
        if settings.manifest {
            alloc.reserve(crate::manifest::MANIFEST_FILE);
        }

        rep.line(format!(
            "[*] Extracting {} files to {} (raw={}, decode_tex={}, images_only={}, jobs={}) ...",
            total,
            output_dir.display(),
            settings.raw,
            settings.decode_textures,
            settings.images_only,
            settings.jobs
        ));

        // Path allocation stays sequential: duplicate suffixes (`.dup1`) follow
        // archive order, and the manifest records exactly what was allocated.
        let mut targets: Vec<SafeName> = Vec::with_capacity(total);
        for i in 0..total {
            targets.push(alloc.allocate(i, &self.files[i].name));
        }

        let canon_root = fs::canonicalize(output_dir)?;
        let jobs = settings.jobs.max(1).min(total.max(1));
        let chunks = total.div_ceil(EXTRACT_CHUNK);
        let next_chunk = AtomicUsize::new(0);
        let done = AtomicUsize::new(0);
        let outcomes: Mutex<Vec<(usize, EntryOutcome)>> = Mutex::new(Vec::with_capacity(total));

        {
            let mut handles = Vec::with_capacity(jobs);
            for _ in 0..jobs {
                handles.push(
                    File::open(&self.path)
                        .with_context(|| format!("Failed to open {}", self.path.display()))?,
                );
            }

            let files = &self.files;
            let blocks = &self.blocks;
            let comp_offsets = &self.block_comp_offsets;
            let uncomp_offsets = &self.block_uncomp_offsets;
            let direct = self.direct_layout;
            let per_entry_lz4 = self.index_format == IndexFormat::Wrapped;
            let next_chunk = &next_chunk;
            let done = &done;
            let outcomes = &outcomes;
            let targets = &targets;
            let canon_root = &canon_root;

            std::thread::scope(|scope| {
                for file in handles {
                    scope.spawn(move || {
                        let mut file = file;
                        let mut cache = BlockCache::new(WORKER_CACHE_BYTES);
                        let mut verified: HashSet<PathBuf> = HashSet::new();
                        let mut fresh: HashSet<PathBuf> = HashSet::new();
                        let mut local: Vec<(usize, EntryOutcome)> = Vec::new();
                        loop {
                            let chunk = next_chunk.fetch_add(1, Ordering::Relaxed);
                            if chunk >= chunks {
                                break;
                            }
                            let start = chunk * EXTRACT_CHUNK;
                            let end = (start + EXTRACT_CHUNK).min(total);
                            for i in start..end {
                                let outcome = extract_entry(
                                    &mut file,
                                    direct,
                                    per_entry_lz4,
                                    files,
                                    blocks,
                                    comp_offsets,
                                    uncomp_offsets,
                                    &mut cache,
                                    i,
                                    &targets[i],
                                    output_dir,
                                    canon_root,
                                    settings,
                                    &mut verified,
                                    &mut fresh,
                                );
                                local.push((i, outcome));
                                let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                                if n % 2000 == 0 || n == total {
                                    rep.progress_line(format!("  [{n}/{total}] ..."));
                                    rep.progress("extract", n, total);
                                }
                            }
                            if local.len() >= 4096 {
                                outcomes.lock().unwrap().append(&mut local);
                            }
                        }
                        outcomes.lock().unwrap().append(&mut local);
                    });
                }
            });
        }

        let mut stats = ExtractStats {
            total,
            ..Default::default()
        };
        let mut slots: Vec<Option<ManifestEntry>> = (0..total).map(|_| None).collect();
        let mut remote_jobs: Vec<crate::download::RemoteTarget> = Vec::new();
        let mut failed_seen = 0usize;
        let mut skip_seen = 0usize;

        let mut collected = outcomes.into_inner().unwrap();
        collected.sort_by_key(|(i, _)| *i);
        for (i, out) in collected {
            stats.extracted += out.counters.extracted;
            stats.failed += out.counters.failed;
            stats.skipped += out.counters.skipped;
            stats.empty += out.counters.empty;
            stats.containers += out.counters.containers;
            stats.textures += out.counters.textures;
            stats.textures_skipped += out.counters.textures_skipped;
            stats.zero_alpha_opaque += out.counters.zero_alpha_opaque;
            stats.bytes_written += out.counters.bytes_written;
            if let Some(job) = out.remote {
                remote_jobs.push(job);
            }
            if let Some(warning) = out.warning {
                if out.counters.failed > 0 {
                    failed_seen += 1;
                    if failed_seen <= MAX_WARN_LINES {
                        rep.warn(warning);
                    }
                } else if out.counters.textures_skipped > 0 {
                    skip_seen += 1;
                    if skip_seen <= MAX_WARN_LINES {
                        rep.warn(warning);
                    }
                }
            }
            slots[i] = Some(out.manifest);
        }
        let mut manifest_entries: Vec<ManifestEntry> = slots
            .into_iter()
            .enumerate()
            .map(|(i, slot)| {
                slot.unwrap_or_else(|| panic!("entry {i} produced no manifest record"))
            })
            .collect();

        if let Some(source) = &settings.remote {
            if !remote_jobs.is_empty() {
                let payload = if settings.raw {
                    crate::download::PayloadOptions::as_stored()
                } else if settings.decode_textures {
                    crate::download::PayloadOptions::decoded()
                } else {
                    crate::download::PayloadOptions::stripped()
                };
                let payload = crate::download::PayloadOptions {
                    keep_zero_alpha: settings.keep_zero_alpha,
                    ..payload
                };
                rep.line(format!(
                    "[*] Downloading {} remote resources from {} ...",
                    remote_jobs.len(),
                    source.base_url
                ));
                let results =
                    crate::download::fetch_all(&remote_jobs, output_dir, payload, source, rep)?;
                for (job, fetched) in remote_jobs.iter().zip(results.iter()) {
                    let resolved = match fetched.outcome {
                        crate::download::Outcome::Downloaded => {
                            stats.remote_downloaded += 1;
                            stats.bytes_written += fetched.bytes;
                            true
                        }
                        crate::download::Outcome::Copied => {
                            stats.remote_downloaded += 1;
                            true
                        }
                        crate::download::Outcome::Existing => {
                            stats.remote_present += 1;
                            true
                        }
                        _ => {
                            stats.remote_failed += 1;
                            false
                        }
                    };
                    if resolved {
                        match fetched.kind {
                            crate::download::PayloadKind::Decoded => {
                                stats.containers += 1;
                                stats.textures += 1;
                            }
                            crate::download::PayloadKind::Stripped => stats.containers += 1,
                            crate::download::PayloadKind::AsStored => {}
                        }
                        if let Some(skip) = fetched.skip {
                            if !skip.is_expected() {
                                stats.textures_skipped += 1;
                                if stats.textures_skipped <= MAX_WARN_LINES {
                                    rep.warn(format!(
                                        "{} (remote index {}): {skip} - wrote the stripped payload",
                                        job.name, job.index
                                    ));
                                }
                            }
                        }
                        if fetched.zero_alpha_opaque {
                            stats.zero_alpha_opaque += 1;
                        }
                        let entry = &mut manifest_entries[job.index];
                        entry.stored = fetched.kind.stored();
                        entry.size = fetched.bytes;
                        entry.path = job.rel.clone().unwrap_or_default();
                    }
                }
                stats.empty = stats
                    .empty
                    .saturating_sub(stats.remote_downloaded + stats.remote_present);
            }
        }

        if settings.manifest {
            if let Some(layout) = self.layout {
                let manifest = Manifest {
                    tool: "MNPkgTools".into(),
                    tool_version: env!("CARGO_PKG_VERSION").into(),
                    format: MANIFEST_FORMAT,
                    source: SourceInfo {
                        path: self.path.display().to_string(),
                        file_size: self.file_size,
                        pkg_version: self.pkg_version,
                        pkg_type: self.pkg_type,
                        index_offset: self.index_offset,
                        index_size: self.index_size,
                        layout,
                        index_format: self.index_format,
                        block_size: self.block_size,
                        entry_count: total,
                        block_count: self.blocks.len(),
                    },
                    extract: ExtractOptions {
                        raw: settings.raw,
                        decode_textures: settings.decode_textures,
                        images_only: settings.images_only,
                        path_mode: "safe".into(),
                    },
                    entries: manifest_entries,
                };
                let file = manifest.write_to(output_dir)?;
                rep.line(format!("[+] manifest: {}", file.display()));
            }
        }

        if stats.zero_alpha_opaque > 0 {
            rep.line(format!(
                "[*] {} textures carried a uniformly zero alpha channel (an unused channel in an opaque \
                 material); wrote them opaque - --keep-zero-alpha keeps the decoded zeros",
                stats.zero_alpha_opaque
            ));
        }
        rep.line(format!(
            "\n[+] Done: {} extracted ({} empty), {} failed, {} skipped, {} containers, {} textures decoded, {} textures not decoded, {} written opaque, {} remote downloaded, {} remote present, {} remote failed",
            stats.extracted,
            stats.empty,
            stats.failed,
            stats.skipped,
            stats.containers,
            stats.textures,
            stats.textures_skipped,
            stats.zero_alpha_opaque,
            stats.remote_downloaded,
            stats.remote_present,
            stats.remote_failed
        ));
        Ok(stats)
    }

    pub fn list_files(&self, pattern: Option<&str>, rep: &Reporter) {
        for (i, entry) in self.files.iter().enumerate() {
            if let Some(pat) = pattern {
                if !glob_match(pat, &entry.name) {
                    continue;
                }
            }
            if rep.is_json() {
                rep.event(json!({
                    "event": "entry",
                    "index": i,
                    "size": entry.uncomp_size,
                    "name": entry.name,
                }));
            } else {
                rep.out(format!("[{:6}] {:10} {}", i, entry.uncomp_size, entry.name));
            }
        }
    }

    pub fn dump_index(&mut self, output_path: &Path) -> Result<usize> {
        let idx_offset = self.index_offset;
        let idx_size = self.index_size;

        let f = self.file.as_mut().context("File not opened")?;
        f.seek(SeekFrom::Start(idx_offset as u64))?;
        let mut raw = vec![0u8; idx_size as usize];
        f.read_exact(&mut raw)?;

        let idx = lz4_decompress_with_header(&raw)?;
        fs::write(output_path, &idx)?;
        Ok(idx.len())
    }

    /// Machine-readable archive summary.
    pub fn describe(&self) -> serde_json::Value {
        json!({
            "path": self.path.display().to_string(),
            "file_size": self.file_size,
            "pkg_version": self.pkg_version,
            "pkg_type": self.pkg_type,
            "index_offset": self.index_offset,
            "index_size": self.index_size,
            "layout": self.layout.map(|l| l.as_str()),
            "index_format": self.index_format.as_str(),
            "block_size": self.block_size,
            "entries": self.files.len(),
            "blocks": self.blocks.len(),
            "zero_size_entries": self.files.iter().filter(|e| e.uncomp_size == 0).count(),
            "total_uncompressed": self.files.iter().map(|e| e.uncomp_size as u64).sum::<u64>(),
        })
    }
}

/// Runtime options for extraction.
#[derive(Debug, Clone)]
pub struct ExtractSettings {
    pub raw: bool,
    pub decode_textures: bool,
    pub images_only: bool,
    pub manifest: bool,
    /// Keep a uniformly zero alpha channel instead of writing the texture opaque.
    pub keep_zero_alpha: bool,
    /// Entries processed concurrently; 1 keeps the old single-threaded path.
    pub jobs: usize,
    /// When set, zero-length placeholder entries are fetched from the CDN
    /// instead of being left as empty files.
    pub remote: Option<crate::download::RemoteSource>,
}

#[derive(Debug, Default, Clone)]
pub struct ExtractStats {
    pub total: usize,
    pub extracted: usize,
    pub failed: usize,
    pub skipped: usize,
    pub empty: usize,
    pub containers: usize,
    pub textures: usize,
    /// Texture containers that entered the decoder and stayed raw instead (an
    /// unsupported format, a truncated payload, a decoder refusal).
    pub textures_skipped: usize,
    /// Decoded textures whose alpha channel was 0 on every pixel and was written
    /// opaque instead.
    pub zero_alpha_opaque: usize,
    pub bytes_written: u64,
    /// Zero-length placeholders that were replaced by a downloaded payload.
    pub remote_downloaded: usize,
    /// Placeholders whose payload was already on disk from an earlier run.
    pub remote_present: usize,
    /// Placeholders whose download failed or 404ed (left as empty files).
    pub remote_failed: usize,
}

impl ExtractStats {
    pub fn to_json(&self) -> serde_json::Value {
        json!({
            "total": self.total,
            "extracted": self.extracted,
            "failed": self.failed,
            "skipped": self.skipped,
            "empty": self.empty,
            "containers": self.containers,
            "textures": self.textures,
            "textures_skipped": self.textures_skipped,
            "zero_alpha_opaque": self.zero_alpha_opaque,
            "bytes_written": self.bytes_written,
            "remote_downloaded": self.remote_downloaded,
            "remote_present": self.remote_present,
            "remote_failed": self.remote_failed,
        })
    }
}

/// Create the parent directory of a contained entry path and refuse to write
/// through pre-existing symlinks: extraction must never leave `root`, even when
/// the output directory already contains hostile links.
fn contained_target(
    root: &Path,
    canon_root: &Path,
    rel: &str,
    verified: &mut HashSet<PathBuf>,
    fresh: &mut HashSet<PathBuf>,
) -> Result<PathBuf> {
    let target = root.join(rel);
    let parent = target.parent().unwrap_or(root);
    if !verified.contains(parent) {
        let mut existing = parent.to_path_buf();
        while !existing.exists() {
            match existing.parent() {
                Some(up) if up != existing => existing = up.to_path_buf(),
                _ => break,
            }
        }
        let created = existing != parent;
        let canon_existing = fs::canonicalize(&existing)?;
        if !canon_existing.starts_with(canon_root) {
            bail!(
                "refusing to write outside {}: {} resolves to {}",
                root.display(),
                existing.display(),
                canon_existing.display()
            );
        }
        fs::create_dir_all(parent)?;
        let canon_parent = fs::canonicalize(parent)?;
        if !canon_parent.starts_with(canon_root) {
            bail!(
                "refusing to write outside {}: {} resolves to {}",
                root.display(),
                parent.display(),
                canon_parent.display()
            );
        }
        verified.insert(parent.to_path_buf());
        if created {
            fresh.insert(parent.to_path_buf());
        }
    }
    // A directory this run created was empty, so nothing inside it can be a
    // pre-existing symlink; only pre-existing parents need the per-entry lstat.
    if !fresh.contains(parent) {
        if let Ok(md) = fs::symlink_metadata(&target) {
            if md.file_type().is_symlink() {
                bail!("refusing to overwrite symlink {}", target.display());
            }
        }
    }
    Ok(target)
}

/// Write one entry, replacing whatever was there. `contained_target` has
/// already refused a symlink at the destination.
fn write_entry(target: &Path, data: &[u8]) -> std::io::Result<()> {
    fs::write(target, data)
}

/// True when a name looks like an image, by extension.
fn is_image_name(name: &str) -> bool {
    let ext = name.rsplit('.').next().unwrap_or("");
    const IMAGE_EXTS: [&str; 12] = [
        "png", "jpg", "jpeg", "gif", "bmp", "webp", "tga", "dds", "ktx", "pvr", "astc",
        "hdr",
    ];
    IMAGE_EXTS
        .iter()
        .any(|known| ext.eq_ignore_ascii_case(known))
}

fn read_u32_le(idx: &[u8], off: &mut usize) -> Result<u32> {
    if *off + 4 > idx.len() {
        bail!("index truncated at offset {}", *off);
    }
    let v = u32::from_le_bytes(idx[*off..*off + 4].try_into()?);
    *off += 4;
    Ok(v)
}

pub fn glob_match(pattern: &str, text: &str) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_glob_match() {
        assert!(glob_match("*.png", "test.png"));
        assert!(glob_match("*", "anything"));
        assert!(glob_match("?.txt", "a.txt"));
        assert!(!glob_match("*.png", "test.jpg"));
        assert!(glob_match("a*b", "aXXXb"));
        assert!(!glob_match("a*b", "aXXX"));
        assert!(glob_match("a?c", "abc"));
        assert!(!glob_match("a?c", "abbc"));
    }

    #[test]
    fn test_pkg_file_new() {
        let p = PkgFile::new(Path::new("/tmp/test.pkg"));
        assert_eq!(p.file_size, 0);
        assert!(p.files.is_empty());
        assert!(p.file.is_none());
        assert_eq!(p.block_cache.max_bytes, 512 * 1024 * 1024);
        assert_eq!(p.pkg_version, 0);
        assert_eq!(p.pkg_type, 0);
        assert_eq!(p.index_offset, 0);
        assert_eq!(p.index_size, 0);
        assert!(p.layout().is_none());
        assert_eq!(p.index_format(), IndexFormat::Inline);
    }

    #[test]
    fn image_name_detection_ignores_archive_prefixes() {
        assert!(is_image_name("a/b.PNG"));
        assert!(is_image_name("resources/minigame/sky/env_skylight.hdr"));
        assert!(!is_image_name("../script/x.lua"));
        assert!(!is_image_name(
            "resources/minigame/blocks/window_stone_base1.blockmesh"
        ));
    }
}
