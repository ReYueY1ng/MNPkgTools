// allow: SIZE_OK — index writer for all three layouts; the block/marker rules are one unit
// and are deliberately kept next to the reader they must stay compatible with.
//! Writing `.pkg` archives back: the three index layouts and the block/direct
//! data stores.
//!
//! `pack` consumes a directory produced by `extract --raw` plus its manifest.
//! Entry names, entry order, and the raw index fields (`hash16`, `hash2`,
//! `flags`) come from the manifest, so a repack restores the archive structure,
//! including names that escape the extraction root such as `../script/...`.
//!
//! Known limits, by design:
//!   * block-layout payload offsets are u32 (the format's own limit) — >4 GiB of
//!     uncompressed payload is rejected;
//!   * block boundaries are chosen by this writer (default 256 KiB, matching
//!     current archives; older wrapped-index archives use 128 KiB), so a repack
//!     is byte-compatible but not byte-identical to the original file;
//!   * `flags` bit 0 is rewritten to say whether the payload really is
//!     `[4B size][LZ4]`; every other flag bit is preserved from the manifest.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TryRecvError};
use std::thread::JoinHandle;

use anyhow::{bail, Context, Result};
use serde_json::json;

use crate::manifest::{
    ExtractOptions, IndexFormat, IndexRaw, Layout, Manifest, ManifestEntry, SourceInfo, Stored,
    MANIFEST_FORMAT,
};
use crate::paths::sanitize;
use crate::report::Reporter;

/// Uncompressed block size used by current block-table archives.
pub const DEFAULT_BLOCK_SIZE: usize = 262_144;
/// Uncompressed block size used by older wrapped-index block archives.
pub const WRAPPED_BLOCK_SIZE: usize = 131_072;
/// Header `pkg_version` used when creating a brand-new archive (`game_script.pkg`'s value).
pub const DEFAULT_PKG_VERSION: u32 = 160_086;
/// Header `pkg_type` used when creating a brand-new archive.
pub const DEFAULT_PKG_TYPE: u32 = 9;
/// `read_entry` refuses LZ4-wrapped payloads whose declared size exceeds this.
const MAX_LZ4_PAYLOAD: usize = 64 * 1024 * 1024;
/// Wrapping tiny payloads in a 4-byte header is never worth it.
const MIN_COMPRESS_LEN: usize = 64;
/// Below this much payload, LZ4 compression is cheap enough that waking a
/// worker pool costs more than it saves (measured on a 384 MiB wrapped archive).
const PARALLEL_PACK_MIN_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct PackSettings {
    pub manifest: Option<PathBuf>,
    pub layout: Option<Layout>,
    pub index_format: Option<IndexFormat>,
    pub pkg_version: Option<u32>,
    pub pkg_type: Option<u32>,
    pub block_size: Option<usize>,
    pub compress: bool,
    pub verify: bool,
    /// Payloads compressed concurrently; 1 keeps a single thread.
    pub jobs: usize,
    /// Build a brand-new archive: synthesise the manifest from the directory
    /// when no manifest exists.
    pub create: bool,
}

impl Default for PackSettings {
    fn default() -> Self {
        Self {
            manifest: None,
            layout: None,
            index_format: None,
            pkg_version: None,
            pkg_type: None,
            block_size: None,
            compress: true,
            verify: false,
            jobs: 1,
            create: false,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct PackStats {
    pub entries: usize,
    pub layout: String,
    pub index_format: String,
    pub data_bytes: u64,
    pub index_bytes: u64,
    pub file_bytes: u64,
    pub blocks: usize,
    pub compressed_entries: usize,
    pub resized: usize,
    pub verified: bool,
}

impl PackStats {
    pub fn to_json(&self) -> serde_json::Value {
        json!({
            "entries": self.entries,
            "layout": self.layout,
            "index_format": self.index_format,
            "data_bytes": self.data_bytes,
            "index_bytes": self.index_bytes,
            "file_bytes": self.file_bytes,
            "blocks": self.blocks,
            "compressed_entries": self.compressed_entries,
            "resized_entries": self.resized,
            "verified": self.verified,
        })
    }
}

fn hex_to_16(hex: &str) -> [u8; 16] {
    let mut out = [0u8; 16];
    let bytes = hex.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() && i / 2 < 16 {
        let hi = (bytes[i] as char).to_digit(16).unwrap_or(0) as u8;
        let lo = (bytes[i + 1] as char).to_digit(16).unwrap_or(0) as u8;
        out[i / 2] = (hi << 4) | lo;
        i += 2;
    }
    out
}

fn push_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn pad_to_4(buf: &mut Vec<u8>) {
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
}

/// Compress the index the way the engine reads it: `[4B LE size][LZ4 block]`.
pub fn compress_index(idx: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(idx.len() / 2 + 4);
    out.extend_from_slice(&(idx.len() as u32).to_le_bytes());
    out.extend_from_slice(&lz4_flex::compress(idx));
    out
}

fn entry_source(input_dir: &Path, e: &ManifestEntry) -> Result<PathBuf> {
    if e.path.is_empty() {
        bail!(
            "entry {} ({}) has no path recorded in the manifest",
            e.index,
            e.name
        );
    }
    let contained = sanitize(&e.path);
    if contained.rel != e.path || contained.rewritten() {
        bail!(
            "manifest path {:?} of entry {} ({}) is not a contained relative path",
            e.path,
            e.index,
            e.name
        );
    }
    Ok(input_dir.join(&e.path))
}

/// Compress a batch of buffers, `jobs` at a time, preserving input order.
fn compress_batch(buffers: &[Vec<u8>], compress: bool, jobs: usize) -> Vec<Option<Vec<u8>>> {
    if !compress {
        return vec![None; buffers.len()];
    }
    if jobs <= 1 || buffers.len() <= 1 {
        return buffers
            .iter()
            .map(|b| Some(lz4_flex::compress(b)))
            .collect();
    }
    let chunk = buffers.len().div_ceil(jobs).max(1);
    let mut out: Vec<Option<Vec<u8>>> = Vec::with_capacity(buffers.len());
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for part in buffers.chunks(chunk) {
            handles.push(scope.spawn(move || {
                part.iter()
                    .map(|b| Some(lz4_flex::compress(b)))
                    .collect::<Vec<_>>()
            }));
        }
        for handle in handles {
            out.extend(handle.join().expect("compression worker panicked"));
        }
    });
    out
}

/// What a layout writer produced, in the form the index writer consumes.
struct Built {
    data_len: u64,
    offsets: Vec<(u32, u32)>,
    flags: Vec<u32>,
    blocks: Vec<(u32, u32)>,
    /// Block layout: whether each entry was stored as `[4B size][LZ4]`.
    compressed: Vec<bool>,
    compressed_entries: usize,
    resized: usize,
}

/// A fixed set of compressor workers shared by one pack run. Blocks are sent
/// to per-worker queues and returned with their original bytes, so the writer
/// can decide `compressed < raw` in submission order without keeping a second
/// copy. At most `jobs * 8` blocks are in flight.
struct BlockCompressor {
    workers: Vec<JoinHandle<()>>,
    job_txs: Vec<Option<SyncSender<(usize, Vec<u8>)>>>,
    res_rx: Receiver<(usize, Vec<u8>, Option<Vec<u8>>)>,
    ready: BTreeMap<usize, (Vec<u8>, Option<Vec<u8>>)>,
    next_in: usize,
    next_out: usize,
    received: usize,
    window: usize,
}

impl BlockCompressor {
    fn new(jobs: usize, compress: bool) -> Self {
        let per_worker = 8usize;
        let mut workers = Vec::with_capacity(jobs);
        let mut job_txs = Vec::with_capacity(jobs);
        let (res_tx, res_rx) = std::sync::mpsc::channel();
        for _ in 0..jobs {
            let (job_tx, job_rx) = sync_channel::<(usize, Vec<u8>)>(per_worker);
            let res_tx = res_tx.clone();
            workers.push(std::thread::spawn(move || {
                while let Ok((seq, block)) = job_rx.recv() {
                    let compressed = compress.then(|| lz4_flex::compress(&block));
                    if res_tx.send((seq, block, compressed)).is_err() {
                        break;
                    }
                }
            }));
            job_txs.push(Some(job_tx));
        }
        Self {
            workers,
            job_txs,
            res_rx,
            ready: BTreeMap::new(),
            next_in: 0,
            next_out: 0,
            received: 0,
            window: (jobs * per_worker).max(1),
        }
    }

    fn submit(&mut self, block: Vec<u8>) -> Result<Vec<(Vec<u8>, Option<Vec<u8>>)>> {
        let seq = self.next_in;
        let tx = self
            .job_txs
            .get(seq % self.job_txs.len())
            .and_then(|tx| tx.as_ref())
            .ok_or_else(|| anyhow::anyhow!("block compressor is closed"))?;
        tx.send((seq, block))
            .map_err(|_| anyhow::anyhow!("block compression worker stopped"))?;
        self.next_in += 1;
        let mut out = Vec::new();
        while self.next_in - self.next_out >= self.window {
            self.receive_one()?;
            out.extend(self.pop_ready());
        }
        out.extend(self.take_ready());
        Ok(out)
    }

    fn receive_one(&mut self) -> Result<()> {
        match self.res_rx.recv() {
            Ok((seq, block, compressed)) => {
                self.ready.insert(seq, (block, compressed));
                self.received += 1;
                Ok(())
            }
            Err(_) => bail!("block compression worker stopped"),
        }
    }

    fn pop_ready(&mut self) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
        let mut out = Vec::new();
        while let Some(item) = self.ready.remove(&self.next_out) {
            self.next_out += 1;
            out.push(item);
        }
        out
    }

    fn take_ready(&mut self) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
        loop {
            match self.res_rx.try_recv() {
                Ok((seq, block, compressed)) => {
                    self.ready.insert(seq, (block, compressed));
                    self.received += 1;
                }
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
            }
        }
        self.pop_ready()
    }

    fn finish(mut self) -> Result<Vec<(Vec<u8>, Option<Vec<u8>>)>> {
        self.job_txs.clear();
        while self.received < self.next_in {
            self.receive_one()?;
        }
        let out = self.take_ready();
        for worker in self.workers.drain(..) {
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("block compression worker panicked"))?;
        }
        Ok(out)
    }
}

/// Block store: append payload bytes to a `block_size` window and hand full
/// windows to a small parallel compressor instead of holding the whole archive
/// in memory.
struct BlockSink<'a, W: Write> {
    out: &'a mut W,
    compress: bool,
    compressor: Option<BlockCompressor>,
    blocks: Vec<(u32, u32)>,
    written: u64,
}

impl<'a, W: Write> BlockSink<'a, W> {
    fn new(out: &'a mut W, compress: bool, jobs: usize, parallel: bool) -> Self {
        let compressor = (compress && parallel).then(|| BlockCompressor::new(jobs, compress));
        Self {
            out,
            compress,
            compressor,
            blocks: Vec::new(),
            written: 0,
        }
    }

    fn push(&mut self, block: Vec<u8>) -> Result<()> {
        if let Some(compressor) = &mut self.compressor {
            for (block, compressed) in compressor.submit(block)? {
                self.emit(block, compressed)?;
            }
        } else {
            let compressed = self.compress.then(|| lz4_flex::compress(&block));
            self.emit(block, compressed)?;
        }
        Ok(())
    }

    /// Drain the remaining results and stop the workers.
    fn flush(&mut self) -> Result<()> {
        if let Some(compressor) = self.compressor.take() {
            for (block, compressed) in compressor.finish()? {
                self.emit(block, compressed)?;
            }
        }
        Ok(())
    }

    fn emit(&mut self, block: Vec<u8>, compressed: Option<Vec<u8>>) -> Result<()> {
        match compressed {
            Some(c) if c.len() < block.len() => {
                self.out.write_all(&c)?;
                self.blocks.push((block.len() as u32, c.len() as u32));
                self.written += c.len() as u64;
            }
            _ => {
                self.out.write_all(&block)?;
                self.blocks.push((block.len() as u32, block.len() as u32));
                self.written += block.len() as u64;
            }
        }
        Ok(())
    }
}

/// Block layout: payloads concatenated into LZ4-compressed blocks whose
/// uncompressed offsets and sizes are recorded per entry. Wrapped-index
/// archives additionally store some entries as `[4B size][LZ4]` inside the
/// stream; their index flags say which ones.
fn write_block<W: Write>(
    out: &mut W,
    input_dir: &Path,
    manifest: &Manifest,
    settings: &PackSettings,
    block_size: usize,
    wrapped: bool,
    rep: &Reporter,
) -> Result<Built> {
    let n = manifest.entries.len();
    if n == 0 {
        bail!("nothing to pack: the manifest has no entries");
    }
    if block_size == 0 {
        bail!("--block-size must be greater than 0");
    }

    let mut sink = BlockSink::new(
        out,
        settings.compress,
        settings.jobs,
        settings.jobs > 1
            && manifest.entries.iter().map(|e| e.size).sum::<u64>()
                >= PARALLEL_PACK_MIN_BYTES,
    );
    let mut offsets: Vec<(u32, u32)> = Vec::with_capacity(n);
    let mut compressed = Vec::with_capacity(n);
    let mut pos: u64 = 16;
    let mut cur: Vec<u8> = Vec::with_capacity(block_size);
    let mut resized = 0usize;

    for (done, e) in manifest.entries.iter().enumerate() {
        let path = entry_source(input_dir, e)?;
        let payload = fs::read(&path).with_context(|| {
            format!(
                "failed to read entry {} ({}) at {}",
                e.index,
                e.name,
                path.display()
            )
        })?;
        if payload.len() as u64 != e.size {
            resized += 1;
        }

        let is_compressed = wrapped && e.compressed && !payload.is_empty();
        let stored = if is_compressed {
            let mut v = Vec::with_capacity(payload.len() + 8);
            v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            v.extend_from_slice(&lz4_flex::compress(&payload));
            v
        } else {
            payload
        };
        compressed.push(is_compressed);

        if pos + stored.len() as u64 > u32::MAX as u64 {
            bail!("block layout cannot address more than 4 GiB of payload (payload offset {pos})");
        }
        offsets.push((pos as u32, stored.len() as u32));
        pos += stored.len() as u64;

        // Chunk the stream at exactly `block_size` (262144 for current
        // archives, 131072 for older wrapped-index ones); a payload longer
        // than one block is split across blocks, and a payload may share a
        // block with its neighbours. Oversized blocks are what the engine
        // chokes on.
        let mut rest: &[u8] = &stored;
        while !rest.is_empty() {
            let space = block_size - cur.len();
            if space == 0 {
                sink.push(std::mem::replace(&mut cur, Vec::with_capacity(block_size)))?;
                continue;
            }
            let take = space.min(rest.len());
            cur.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            if cur.len() == block_size {
                sink.push(std::mem::replace(&mut cur, Vec::with_capacity(block_size)))?;
            }
        }

        if (done + 1) % 2000 == 0 || done + 1 == n {
            rep.progress_line(format!("  read {}/{} entries", done + 1, n));
            rep.progress("pack-read", done + 1, n);
        }
    }
    if !cur.is_empty() {
        sink.push(cur)?;
    }
    sink.flush()?;

    Ok(Built {
        data_len: sink.written,
        offsets,
        flags: Vec::new(),
        blocks: sink.blocks,
        compressed_entries: compressed.iter().filter(|&&c| c).count(),
        compressed,
        resized,
    })
}

/// Direct layouts: every payload stored at its own physical offset.
///
/// The 44-byte prelude of `dual44_28` is terminated by the first entry whose
/// flag word is zero, so prelude entries always carry the `0x20` bit observed
/// in `engine_res.pkg`, and the first entry after the prelude is stored
/// uncompressed with a zero flag word — exactly the shape the shipping archive
/// has, and what makes the boundary detectable.
fn prelude_flags(original: u32, compressed: bool) -> u32 {
    let f = (original & !1) | u32::from(compressed);
    if f == 0 {
        0x20 | u32::from(compressed)
    } else {
        f
    }
}

#[allow(clippy::too_many_arguments)]
fn flush_direct_batch<W: Write>(
    out: &mut W,
    batch: &mut Vec<(usize, Vec<u8>)>,
    boundary: Option<usize>,
    compress: bool,
    jobs: usize,
    written: &mut u64,
    offsets: &mut [(u32, u32)],
    flags: &mut [u32],
    compressed_entries: &mut usize,
) -> Result<()> {
    if batch.is_empty() {
        return Ok(());
    }
    let taken = std::mem::take(batch);
    let (indices, payloads): (Vec<usize>, Vec<Vec<u8>>) = taken.into_iter().unzip();
    let compressed = compress_batch(&payloads, compress, jobs);

    for ((i, payload), comp) in indices.into_iter().zip(payloads).zip(compressed) {
        let off = 16 + *written;
        if off > u32::MAX as u64 {
            bail!("direct layout cannot address payloads beyond 4 GiB");
        }
        let is_boundary = boundary == Some(i);
        let eligible = !is_boundary
            && payload.len() >= MIN_COMPRESS_LEN
            && payload.len() <= MAX_LZ4_PAYLOAD
            && !payload.is_empty();
        match comp {
            Some(c) if eligible && c.len() + 4 < payload.len() => {
                out.write_all(&(payload.len() as u32).to_le_bytes())?;
                out.write_all(&c)?;
                let stored = 4 + c.len();
                offsets[i] = (off as u32, stored as u32);
                flags[i] = 1;
                *written += stored as u64;
                *compressed_entries += 1;
            }
            _ => {
                out.write_all(&payload)?;
                offsets[i] = (off as u32, payload.len() as u32);
                flags[i] = 0;
                *written += payload.len() as u64;
            }
        }
    }
    Ok(())
}

fn write_direct<W: Write>(
    out: &mut W,
    input_dir: &Path,
    manifest: &Manifest,
    settings: &PackSettings,
    dual: bool,
    rep: &Reporter,
) -> Result<Built> {
    let n = manifest.entries.len();
    if n == 0 {
        bail!("nothing to pack: the manifest has no entries");
    }

    let mut in_sec1 = vec![false; n];
    let mut sec1: Vec<usize> = Vec::new();
    if dual {
        for (i, e) in manifest.entries.iter().enumerate() {
            if e.idx.table.as_deref() == Some("sec1") {
                in_sec1[i] = true;
                sec1.push(i);
            }
        }
    }
    if dual && (sec1.is_empty() || sec1.len() >= n) {
        bail!(
            "dual44_28 layout needs both a 44-byte prelude and a 28-byte tail (prelude={}, total={}); use --layout direct28 instead",
            sec1.len(),
            n
        );
    }

    let order: Vec<usize> = if dual {
        let mut v = sec1.clone();
        v.extend((0..n).filter(|&i| !in_sec1[i]));
        v
    } else {
        (0..n).collect()
    };
    let boundary = if dual {
        order.get(sec1.len()).copied()
    } else {
        None
    };

    let mut offsets = vec![(0u32, 0u32); n];
    let mut flags = vec![0u32; n];
    let mut written: u64 = 0;
    let mut compressed_entries = 0usize;
    let mut resized = 0usize;
    let mut batch: Vec<(usize, Vec<u8>)> = Vec::new();
    let mut batch_bytes = 0usize;

    for (done, &i) in order.iter().enumerate() {
        let e = &manifest.entries[i];
        let path = entry_source(input_dir, e)?;
        let payload = fs::read(&path).with_context(|| {
            format!(
                "failed to read entry {} ({}) at {}",
                e.index,
                e.name,
                path.display()
            )
        })?;
        if payload.len() as u64 != e.size {
            resized += 1;
        }
        batch_bytes += payload.len();
        batch.push((i, payload));
        if batch_bytes >= 64 * 1024 * 1024 || batch.len() >= 1024 || done + 1 == n {
            flush_direct_batch(
                out,
                &mut batch,
                boundary,
                settings.compress,
                settings.jobs,
                &mut written,
                &mut offsets,
                &mut flags,
                &mut compressed_entries,
            )?;
            batch_bytes = 0;
        }

        if (done + 1) % 2000 == 0 || done + 1 == n {
            rep.progress_line(format!("  read {}/{} entries", done + 1, n));
            rep.progress("pack-read", done + 1, n);
        }
    }

    Ok(Built {
        data_len: written,
        offsets,
        flags,
        blocks: Vec::new(),
        compressed: Vec::new(),
        compressed_entries,
        resized,
    })
}

fn build_block_index(
    manifest: &Manifest,
    offsets: &[(u32, u32)],
    blocks: &[(u32, u32)],
    block_size: usize,
) -> Vec<u8> {
    let n = manifest.entries.len();
    let sec1: Vec<usize> = (0..n)
        .filter(|&i| manifest.entries[i].idx.table.as_deref() == Some("sec1"))
        .collect();
    let sec2: Vec<usize> = (0..n)
        .filter(|&i| manifest.entries[i].idx.table.as_deref() != Some("sec1"))
        .collect();

    let mut val_of = vec![0u32; n];
    for (k, &i) in sec2.iter().enumerate() {
        val_of[i] = 0x8000_0000 | k as u32;
    }
    for (j, &i) in sec1.iter().enumerate() {
        val_of[i] = j as u32;
    }

    let mut idx = Vec::new();
    // The block-layout entry records carry the index of the 262144-byte block
    // the entry starts in, packed above the low six bits:
    //   sec1: `flags = (block << 6) | low6`,  sec2: `extra = (block << 6) | low6`
    // (verified on first_res.pkg/core_res.pkg/game_script.pkg: 1930/1930,
    // 7186/7186, 10947/10948). It is positional, so it must be recomputed for
    // the offsets this writer assigns — replaying the source archive's value
    // makes the engine seek to the wrong block.
    let block_bits = |off: u32| ((off as u64 / block_size as u64) as u32) << 6;

    push_u32(&mut idx, sec1.len() as u32);
    for &i in &sec1 {
        let m = &manifest.entries[i];
        idx.extend_from_slice(&hex_to_16(&m.idx.hash));
        push_u32(&mut idx, offsets[i].0);
        push_u32(&mut idx, offsets[i].1);
        idx.extend_from_slice(&hex_to_16(m.idx.hash2.as_deref().unwrap_or("")));
        push_u32(&mut idx, block_bits(offsets[i].0) | (m.idx.flags & 0x3F));
    }
    push_u32(&mut idx, sec2.len() as u32);
    for &i in &sec2 {
        let m = &manifest.entries[i];
        push_u32(&mut idx, offsets[i].0);
        push_u32(&mut idx, offsets[i].1);
        push_u32(&mut idx, block_bits(offsets[i].0) | (m.idx.flags & 0x3F));
    }
    push_u32(&mut idx, n as u32);
    for (i, m) in manifest.entries.iter().enumerate() {
        let name = m.name.as_bytes();
        push_u32(&mut idx, name.len() as u32);
        idx.extend_from_slice(name);
        pad_to_4(&mut idx);
        push_u32(&mut idx, val_of[i]);
    }
    push_u32(&mut idx, blocks.len() as u32);
    for &(u, c) in blocks {
        push_u32(&mut idx, u);
        push_u32(&mut idx, c);
    }
    idx
}

fn push_u32_be(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_be_bytes());
}

/// Older-client block index: the block table sits outside the LZ4-wrapped
/// index, and each entry record is `hash16|off|size|flags` (plus `hash2` when
/// `flags & 0x20`). `off` is relative to the data start at file offset 16.
fn build_wrapped_index(manifest: &Manifest, built: &Built) -> Vec<u8> {
    let n = manifest.entries.len();
    let mut inner = Vec::new();
    push_u32(&mut inner, n as u32);
    for (i, m) in manifest.entries.iter().enumerate() {
        inner.extend_from_slice(&hex_to_16(&m.idx.hash));
        let off = built.offsets[i].0.saturating_sub(16);
        push_u32(&mut inner, off);
        push_u32(&mut inner, built.offsets[i].1);

        let has_hash2 = m.idx.flags & 0x20 != 0
            || m.idx
                .hash2
                .as_deref()
                .map(|s| !s.is_empty())
                .unwrap_or(false);
        let mut flags = m.idx.flags & !1;
        if built.compressed.get(i).copied().unwrap_or(false) {
            flags |= 1;
        }
        if has_hash2 {
            flags |= 0x20;
        } else {
            flags &= !0x20;
        }
        push_u32(&mut inner, flags);
        if has_hash2 {
            inner.extend_from_slice(&hex_to_16(m.idx.hash2.as_deref().unwrap_or("")));
        }
    }
    push_u32(&mut inner, n as u32);
    for (i, m) in manifest.entries.iter().enumerate() {
        let name = m.name.as_bytes();
        push_u32(&mut inner, name.len() as u32);
        inner.extend_from_slice(name);
        pad_to_4(&mut inner);
        push_u32(&mut inner, i as u32);
    }

    let mut wrapper = Vec::with_capacity(20 + built.blocks.len() * 8 + 4 + inner.len());
    wrapper.extend_from_slice(&[0u8; 16]);
    push_u32_be(&mut wrapper, built.blocks.len() as u32);
    for &(u, c) in &built.blocks {
        push_u32_be(&mut wrapper, u);
        push_u32_be(&mut wrapper, c);
    }
    wrapper.extend_from_slice(&(inner.len() as u32).to_le_bytes());
    wrapper.extend_from_slice(&lz4_flex::compress(&inner));
    wrapper
}

fn build_direct_index(
    manifest: &Manifest,
    offsets: &[(u32, u32)],
    flags: &[u32],
    dual: bool,
) -> Vec<u8> {
    let n = manifest.entries.len();
    let mut in_sec1 = vec![false; n];
    let mut sec1: Vec<usize> = Vec::new();
    if dual {
        for (i, e) in manifest.entries.iter().enumerate() {
            if e.idx.table.as_deref() == Some("sec1") {
                in_sec1[i] = true;
                sec1.push(i);
            }
        }
    }
    let order: Vec<usize> = if dual {
        let mut v = sec1.clone();
        v.extend((0..n).filter(|&i| !in_sec1[i]));
        v
    } else {
        (0..n).collect()
    };
    let boundary = if dual {
        order.get(sec1.len()).copied()
    } else {
        None
    };

    let mut pos_of = vec![0usize; n];
    for (p, &i) in order.iter().enumerate() {
        pos_of[i] = p;
    }

    let mut idx = Vec::new();
    if dual {
        push_u32(&mut idx, n as u32);
        for &i in &sec1 {
            let m = &manifest.entries[i];
            idx.extend_from_slice(&hex_to_16(&m.idx.hash));
            push_u32(&mut idx, offsets[i].0);
            push_u32(&mut idx, offsets[i].1);
            push_u32(&mut idx, prelude_flags(m.idx.flags, flags[i] != 0));
            idx.extend_from_slice(&hex_to_16(m.idx.hash2.as_deref().unwrap_or("")));
        }
        for (i, m) in manifest.entries.iter().enumerate() {
            if in_sec1[i] {
                continue;
            }
            idx.extend_from_slice(&hex_to_16(&m.idx.hash));
            push_u32(&mut idx, offsets[i].0);
            push_u32(&mut idx, offsets[i].1);
            let flag_word = if Some(i) == boundary {
                0
            } else {
                (m.idx.flags & !1) | flags[i]
            };
            push_u32(&mut idx, flag_word);
        }
    } else {
        push_u32(&mut idx, n as u32);
        for (i, m) in manifest.entries.iter().enumerate() {
            idx.extend_from_slice(&hex_to_16(&m.idx.hash));
            push_u32(&mut idx, offsets[i].0);
            push_u32(&mut idx, offsets[i].1);
            push_u32(&mut idx, (m.idx.flags & !1) | flags[i]);
        }
    }
    push_u32(&mut idx, n as u32);
    for (i, m) in manifest.entries.iter().enumerate() {
        let name = m.name.as_bytes();
        push_u32(&mut idx, name.len() as u32);
        idx.extend_from_slice(name);
        push_u32(&mut idx, pos_of[i] as u32);
    }
    idx
}

fn verify_output(
    output: &Path,
    input_dir: &Path,
    manifest: &Manifest,
    rep: &Reporter,
) -> Result<()> {
    let mut pkg = crate::pkg::PkgFile::new(output);
    pkg.open()?;
    // Sequential verification only needs the block being read; keeping the
    // default 512 MiB cache made peak RSS sixteen times the pack itself.
    pkg.set_cache_limit(4 * 1024 * 1024);
    let quiet = rep.silenced();
    pkg.read_header(&quiet)?;
    pkg.read_and_parse_index()
        .context("verification: written index does not parse")?;

    if pkg.files.len() != manifest.entries.len() {
        bail!(
            "verification: wrote {} entries but the manifest has {}",
            pkg.files.len(),
            manifest.entries.len()
        );
    }
    for (i, m) in manifest.entries.iter().enumerate() {
        let entry = &pkg.files[i];
        if entry.name != m.name {
            bail!(
                "verification: entry {i} name {:?} != manifest {:?}",
                entry.name,
                m.name
            );
        }
        let (data, _) = pkg.read_entry(i)?;
        let expected = fs::read(entry_source(input_dir, m)?)
            .with_context(|| format!("verification: failed to re-read entry {i} ({})", m.name))?;
        if data != expected {
            bail!(
                "verification: entry {i} ({}) payload differs after repack",
                m.name
            );
        }
        if (i + 1) % 2000 == 0 || i + 1 == manifest.entries.len() {
            rep.progress_line(format!("  verify {}/{}", i + 1, manifest.entries.len()));
            rep.progress("pack-verify", i + 1, manifest.entries.len());
        }
    }
    Ok(())
}

/// Collect `(relative name, size)` for every regular file under `dir`, sorted by
/// name. Symlinks are skipped (a `.pkg` cannot represent them) and the manifest
/// file itself is ignored.
fn collect_files(root: &Path, dir: &Path, out: &mut Vec<(String, u64)>) -> Result<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_files(root, &path, out)?;
        } else if file_type.is_file() {
            let rel = path
                .strip_prefix(root)?
                .to_string_lossy()
                .replace('\\', "/");
            if rel == crate::manifest::MANIFEST_FILE {
                continue;
            }
            out.push((rel, entry.metadata()?.len()));
        }
    }
    Ok(())
}

/// Synthesise a manifest for a directory that was never extracted from a
/// `.pkg`: entry names are the relative paths (sorted), every payload is raw,
/// and the header fields come from the caller — mirror the archive slot the new
/// file is meant to occupy.
pub fn build_manifest_from_dir(
    dir: &Path,
    layout: Layout,
    pkg_version: u32,
    pkg_type: u32,
    index_format: IndexFormat,
    block_size: usize,
) -> Result<Manifest> {
    let mut files = Vec::new();
    collect_files(dir, dir, &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));
    if files.is_empty() {
        bail!("no files under {} to put into a new archive", dir.display());
    }

    let rejected: Vec<String> = files
        .iter()
        .filter_map(|(name, _)| {
            let safe = sanitize(name);
            if safe.rel == *name && !safe.rewritten() {
                None
            } else if safe.rel.is_empty() {
                Some(format!("{name} -> <empty>"))
            } else {
                Some(format!("{name} -> {}", safe.rel))
            }
        })
        .collect();
    if !rejected.is_empty() {
        bail!(
            "refusing to create an archive from {}: extracting it again would rewrite these names, so rename them first: {}",
            dir.display(),
            rejected.join(", ")
        );
    }

    let entries = files
        .iter()
        .enumerate()
        .map(|(index, (name, size))| ManifestEntry {
            index,
            name: name.clone(),
            size: *size,
            archive_size: *size,
            path: name.clone(),
            stored: if *size == 0 {
                Stored::Empty
            } else {
                Stored::Raw
            },
            rewritten: false,
            notes: Vec::new(),
            idx: IndexRaw::default(),
            compressed: false,
        })
        .collect::<Vec<_>>();

    Ok(Manifest {
        tool: "MNPkgTools".into(),
        tool_version: env!("CARGO_PKG_VERSION").into(),
        format: MANIFEST_FORMAT,
        source: SourceInfo {
            path: dir.display().to_string(),
            file_size: 0,
            pkg_version,
            pkg_type,
            index_offset: 0,
            index_size: 0,
            layout,
            index_format,
            block_size: block_size as u32,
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
    })
}

pub fn pack(
    input_dir: &Path,
    output: &Path,
    settings: &PackSettings,
    rep: &Reporter,
) -> Result<PackStats> {
    let manifest_path = settings
        .manifest
        .clone()
        .unwrap_or_else(|| Manifest::path_in(input_dir));
    let manifest = if manifest_path.exists() {
        Manifest::load(&manifest_path)?
    } else if settings.create {
        let layout = settings.layout.unwrap_or(Layout::Block);
        let pkg_version = settings.pkg_version.unwrap_or(DEFAULT_PKG_VERSION);
        let pkg_type =
            settings
                .pkg_type
                .unwrap_or(if settings.index_format == Some(IndexFormat::Wrapped) {
                    73
                } else {
                    DEFAULT_PKG_TYPE
                });
        let index_format = settings.index_format.unwrap_or(if pkg_type & 0xC0 == 0x40 {
            IndexFormat::Wrapped
        } else {
            IndexFormat::Inline
        });
        let block_size = settings
            .block_size
            .unwrap_or(if index_format == IndexFormat::Wrapped {
                WRAPPED_BLOCK_SIZE
            } else {
                DEFAULT_BLOCK_SIZE
            });
        let manifest = build_manifest_from_dir(
            input_dir,
            layout,
            pkg_version,
            pkg_type,
            index_format,
            block_size,
        )?;
        rep.line(format!(
            "[*] No manifest found - building a new archive from {} ({} entries, layout {}, index {}, pkg_version {}, pkg_type {})",
            input_dir.display(),
            manifest.entries.len(),
            layout.as_str(),
            index_format.as_str(),
            pkg_version,
            pkg_type
        ));
        match manifest.write_to_path(&manifest_path) {
            Ok(()) => rep.line(format!("[+] wrote {}", manifest_path.display())),
            Err(e) => rep.warn(format!(
                "could not write {} (continuing in memory): {e}",
                manifest_path.display()
            )),
        }
        manifest
    } else {
        bail!(
            "no manifest at {} - pass --manifest PATH, or --create to build a new archive from the directory",
            manifest_path.display()
        );
    };
    if !manifest.repackable() {
        bail!(
            "{} is not a repackable extraction (raw={}, images_only={}); re-extract with `extract --raw`",
            manifest_path.display(),
            manifest.extract.raw,
            manifest.extract.images_only
        );
    }

    let layout = settings.layout.unwrap_or(manifest.source.layout);
    let source_type = manifest.source.pkg_type;
    let effective_type = settings.pkg_type.unwrap_or(source_type);
    let index_format = if layout == Layout::Block {
        settings.index_format.unwrap_or_else(|| {
            if effective_type & 0xC0 == 0x40 {
                IndexFormat::Wrapped
            } else {
                manifest.source.index_format
            }
        })
    } else {
        if settings.index_format == Some(IndexFormat::Wrapped) {
            bail!("--index-format wrapped is only valid with the block layout");
        }
        IndexFormat::Inline
    };
    let block_size = settings.block_size.unwrap_or_else(|| {
        if layout == Layout::Block && index_format == IndexFormat::Wrapped {
            let recorded = manifest.source.block_size as usize;
            if manifest.source.index_format == IndexFormat::Wrapped && recorded > 0 {
                recorded
            } else {
                WRAPPED_BLOCK_SIZE
            }
        } else {
            DEFAULT_BLOCK_SIZE
        }
    });
    if layout == Layout::Block && block_size == 0 {
        bail!("--block-size must be greater than 0");
    }
    if layout == Layout::Block
        && index_format == IndexFormat::Inline
        && block_size != DEFAULT_BLOCK_SIZE
    {
        rep.warn(format!(
            "current block archives use {DEFAULT_BLOCK_SIZE}-byte blocks; requested {block_size}"
        ));
    }
    let pkg_version = settings.pkg_version.unwrap_or(manifest.source.pkg_version);
    let pkg_type = match settings.pkg_type {
        Some(value) => value,
        None if index_format == IndexFormat::Wrapped && source_type & 0xC0 == 0x40 => source_type,
        None if index_format == IndexFormat::Wrapped => 73,
        None => source_type,
    };

    rep.line(format!(
        "[*] Packing {} entries from {} as {} (index {}, pkg_version={}, pkg_type={}, block_size={}, jobs={}) ...",
        manifest.entries.len(),
        input_dir.display(),
        layout.as_str(),
        index_format.as_str(),
        pkg_version,
        pkg_type,
        block_size,
        settings.jobs
    ));

    let tmp = output.with_extension("pkg.tmp");
    let mut out = BufWriter::with_capacity(
        1 << 20,
        File::create(&tmp).with_context(|| format!("failed to create {}", tmp.display()))?,
    );
    out.write_all(&[0u8; 16])?;

    let built = match layout {
        Layout::Block => write_block(
            &mut out,
            input_dir,
            &manifest,
            settings,
            block_size,
            index_format == IndexFormat::Wrapped,
            rep,
        )?,
        Layout::Direct28 => write_direct(&mut out, input_dir, &manifest, settings, false, rep)?,
        Layout::Dual44_28 => write_direct(&mut out, input_dir, &manifest, settings, true, rep)?,
    };

    let index_bytes = match layout {
        Layout::Block => {
            if index_format == IndexFormat::Wrapped {
                build_wrapped_index(&manifest, &built)
            } else {
                compress_index(&build_block_index(
                    &manifest,
                    &built.offsets,
                    &built.blocks,
                    block_size,
                ))
            }
        }
        Layout::Direct28 => compress_index(&build_direct_index(
            &manifest,
            &built.offsets,
            &built.flags,
            false,
        )),
        Layout::Dual44_28 => compress_index(&build_direct_index(
            &manifest,
            &built.offsets,
            &built.flags,
            true,
        )),
    };
    let index_offset = 16u64 + built.data_len;
    let file_bytes = index_offset + index_bytes.len() as u64;
    if file_bytes > u32::MAX as u64 {
        let _ = fs::remove_file(&tmp);
        bail!(
            "the format cannot address an index beyond 4 GiB (index offset {} + size {})",
            index_offset,
            index_bytes.len()
        );
    }

    out.write_all(&index_bytes)?;
    out.flush()?;
    let mut file = out.into_inner().map_err(|e| e.into_error())?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&pkg_version.to_le_bytes())?;
    file.write_all(&pkg_type.to_le_bytes())?;
    file.write_all(&(index_offset as u32).to_le_bytes())?;
    file.write_all(&(index_bytes.len() as u32).to_le_bytes())?;
    file.flush()?;
    drop(file);

    fs::rename(&tmp, output)
        .with_context(|| format!("failed to move {} into place", output.display()))?;

    let mut stats = PackStats {
        entries: manifest.entries.len(),
        layout: layout.as_str().to_string(),
        index_format: index_format.as_str().to_string(),
        data_bytes: built.data_len,
        index_bytes: index_bytes.len() as u64,
        file_bytes,
        blocks: built.blocks.len(),
        compressed_entries: built.compressed_entries,
        resized: built.resized,
        verified: false,
    };

    if settings.verify {
        verify_output(output, input_dir, &manifest, rep)?;
        stats.verified = true;
    }

    rep.line(format!(
        "[+] Wrote {} ({} entries, layout {}, index {}, {} bytes: {} data + {} index, {} blocks, {} resized)",
        output.display(),
        stats.entries,
        stats.layout,
        stats.index_format,
        stats.file_bytes,
        stats.data_bytes,
        stats.index_bytes,
        stats.blocks,
        stats.resized
    ));
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_blocks(parallel: bool) -> (Vec<u8>, Vec<(u32, u32)>, u64) {
        let payloads = vec![
            vec![b'A'; 200_000],
            (0..200_000u32)
                .map(|i| i.wrapping_mul(2654435761) as u8)
                .collect(),
            vec![0u8; 1],
        ];
        let mut out = Vec::new();
        let (blocks, written) = {
            let mut sink = BlockSink::new(&mut out, true, 4, parallel);
            for payload in &payloads {
                sink.push(payload.clone()).unwrap();
            }
            sink.flush().unwrap();
            (sink.blocks.clone(), sink.written)
        };
        (out, blocks, written)
    }

    #[test]
    fn parallel_block_sink_is_byte_identical_to_serial() {
        let serial = write_blocks(false);
        let parallel = write_blocks(true);
        assert_eq!(serial.0, parallel.0, "compressed data differs");
        assert_eq!(serial.1, parallel.1, "block table differs");
        assert_eq!(serial.2, parallel.2, "written length differs");
    }
}
