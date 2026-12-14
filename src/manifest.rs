//! The extraction manifest written next to extracted files.
//!
//! The manifest is the contract between `extract` and `pack`: it records the
//! original archive header, the index layout that was read, and for every entry
//! its *original* name (which may contain `..`), its recorded size, and the
//! sanitised path it was written to. Packing reads the same manifest and
//! restores names and order exactly.

use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

/// File name of the manifest inside an extraction directory.
pub const MANIFEST_FILE: &str = "mnpkgtools.manifest.json";
/// Manifest schema version.
pub const MANIFEST_FORMAT: u32 = 1;

/// Index layout variants of MiniWorld `.pkg` archives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Layout {
    /// Block-table layout (`first_res.pkg`, `game_script.pkg`, …). Used by both
    /// older and current clients; only the index encoding differs.
    #[serde(alias = "legacy")]
    Block,
    /// `material_res.pkg`: `[count][28B entries][names]`, data addressed directly.
    Direct28,
    /// `engine_res.pkg`: `[count][44B prelude][28B tail][names]`, data addressed directly.
    Dual44_28,
}

impl Layout {
    pub fn as_str(self) -> &'static str {
        match self {
            Layout::Block => "block",
            Layout::Direct28 => "direct28",
            Layout::Dual44_28 => "dual44_28",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "block" | "blocks" | "legacy" => Some(Layout::Block),
            "direct28" | "28b" | "direct" => Some(Layout::Direct28),
            "dual44_28" | "44_28" | "dual" => Some(Layout::Dual44_28),
            _ => None,
        }
    }
}

/// How the block-table index is encoded inside the archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexFormat {
    /// One LZ4-wrapped index with the block table inside (current clients).
    #[default]
    Inline,
    /// Block table outside the LZ4-wrapped index (older clients, pkg type 0x40..0x7F).
    Wrapped,
}

impl IndexFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            IndexFormat::Inline => "inline",
            IndexFormat::Wrapped => "wrapped",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "inline" | "current" => Some(IndexFormat::Inline),
            "wrapped" | "outer" | "old" => Some(IndexFormat::Wrapped),
            _ => None,
        }
    }
}

/// Block size used by current archives when the manifest does not name one.
pub fn default_block_size() -> u32 {
    262_144
}

/// Header + index facts of the source archive.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceInfo {
    /// Path the archive was read from (as given by the user).
    pub path: String,
    pub file_size: u64,
    #[serde(rename = "pkg_version", alias = "field0")]
    pub pkg_version: u32,
    #[serde(rename = "pkg_type", alias = "version")]
    pub pkg_type: u32,
    pub index_offset: u32,
    pub index_size: u32,
    pub layout: Layout,
    #[serde(default)]
    pub index_format: IndexFormat,
    #[serde(default = "default_block_size")]
    pub block_size: u32,
    pub entry_count: usize,
    /// Block layout: number of compressed blocks in the block table.
    pub block_count: usize,
}

/// Options the extraction ran with.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractOptions {
    /// `true` when entry payloads were written byte-for-byte (repackable).
    pub raw: bool,
    pub decode_textures: bool,
    pub images_only: bool,
    /// `"safe"` — `..`/absolute components stripped, original name kept here.
    pub path_mode: String,
}

/// How one entry's payload was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stored {
    /// Exact archive bytes — the only mode `pack` accepts.
    Raw,
    /// Container header stripped (image/serialized container payload only).
    Stripped,
    /// Decoded to PNG (or container-stripped when decoding was impossible).
    Decoded,
    /// Zero-length entry, written as an empty file (== `Raw`).
    Empty,
    /// Not written at all (only with `--images-only`).
    Skipped,
}

/// Raw index-record fields of one entry, replayed verbatim when repacking.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IndexRaw {
    /// 16-byte hash as 32 hex chars; empty when the layout has none.
    #[serde(rename = "h", default, skip_serializing_if = "String::is_empty")]
    pub hash: String,
    /// Second 16-byte hash (44-byte records only).
    #[serde(rename = "h2", default, skip_serializing_if = "Option::is_none")]
    pub hash2: Option<String>,
    /// Flag word: 44B tail / 28B `flags` / block sec2 `extra`.
    #[serde(rename = "f", default, skip_serializing_if = "is_zero")]
    pub flags: u32,
    /// Block layout only: which table the name pointed at (`"sec1"`).
    #[serde(rename = "t", default, skip_serializing_if = "Option::is_none")]
    pub table: Option<String>,
}

fn is_zero(v: &u32) -> bool {
    *v == 0
}

/// One archive entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestEntry {
    /// Original archive index (defines pack order).
    pub index: usize,
    /// Original archive name, byte-exact (may contain `..`, `\`, ...).
    pub name: String,
    /// Payload bytes written to disk — the size a user sees and the size `pack` checks.
    pub size: u64,
    /// Size field as recorded in the archive index (the stored extent for the
    /// direct layouts, the payload size for the block layout).
    #[serde(default)]
    pub archive_size: u64,
    /// Relative path the payload was written to; empty when nothing was written.
    pub path: String,
    pub stored: Stored,
    /// True when `path` differs from `name` (sanitisation or dedup).
    pub rewritten: bool,
    /// Why the name was rewritten, e.g. `["'..' component"]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// Index-record fields captured at extraction, replayed at pack time.
    #[serde(default)]
    pub idx: IndexRaw,
    /// Payload was stored LZ4-wrapped (`[4B size][LZ4]`) in the source archive.
    #[serde(default)]
    pub compressed: bool,
}

/// The manifest document.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub tool: String,
    pub tool_version: String,
    pub format: u32,
    pub source: SourceInfo,
    pub extract: ExtractOptions,
    pub entries: Vec<ManifestEntry>,
}

impl Manifest {
    /// Path of the manifest inside extraction directory `dir`.
    pub fn path_in(dir: &Path) -> PathBuf {
        dir.join(MANIFEST_FILE)
    }

    /// Load a manifest, either from an explicit file path or from a directory
    /// that contains [`MANIFEST_FILE`].
    pub fn load(path: &Path) -> Result<Self> {
        let file = if path.is_dir() {
            Self::path_in(path)
        } else {
            path.to_path_buf()
        };
        let text = fs::read_to_string(&file)
            .with_context(|| format!("failed to read manifest {}", file.display()))?;
        let me: Self = serde_json::from_str(&text)
            .with_context(|| format!("failed to parse manifest {}", file.display()))?;
        if me.format != MANIFEST_FORMAT {
            bail!(
                "manifest {} has format {} but this build understands {}",
                file.display(),
                me.format,
                MANIFEST_FORMAT
            );
        }
        Ok(me)
    }

    pub fn write_to(&self, dir: &Path) -> Result<PathBuf> {
        let file = Self::path_in(dir);
        self.write_to_path(&file)?;
        Ok(file)
    }

    /// Write the manifest to an explicit path, streaming the pretty JSON instead
    /// of building a second whole-document string in memory.
    pub fn write_to_path(&self, file: &Path) -> Result<()> {
        if let Some(parent) = file.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("failed to create {}", parent.display()))?;
            }
        }
        let handle = fs::File::create(file)
            .with_context(|| format!("failed to create manifest {}", file.display()))?;
        let mut writer = BufWriter::new(handle);
        serde_json::to_writer_pretty(&mut writer, self)
            .with_context(|| format!("failed to write manifest {}", file.display()))?;
        writer
            .flush()
            .with_context(|| format!("failed to flush manifest {}", file.display()))?;
        Ok(())
    }

    /// Entries that were written to disk in a repackable way.
    pub fn repackable(&self) -> bool {
        self.extract.raw
            && !self.extract.images_only
            && self
                .entries
                .iter()
                .all(|e| matches!(e.stored, Stored::Raw | Stored::Empty))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Manifest {
        Manifest {
            tool: "MNPkgTools".into(),
            tool_version: "0.2.0".into(),
            format: MANIFEST_FORMAT,
            source: SourceInfo {
                path: "game_script.pkg".into(),
                file_size: 34128706,
                pkg_version: 160086,
                pkg_type: 9,
                index_offset: 33824291,
                index_size: 304415,
                layout: Layout::Block,
                index_format: IndexFormat::Inline,
                block_size: default_block_size(),
                entry_count: 1,
                block_count: 1,
            },
            extract: ExtractOptions {
                raw: true,
                decode_textures: false,
                images_only: false,
                path_mode: "safe".into(),
            },
            entries: vec![ManifestEntry {
                index: 0,
                name: "../script/a.lua".into(),
                size: 10,
                path: "script/a.lua".into(),
                stored: Stored::Raw,
                rewritten: true,
                notes: vec!["'..' component".into()],
                idx: IndexRaw {
                    hash: "ab".repeat(16),
                    hash2: None,
                    flags: 1,
                    table: None,
                },
                archive_size: 14,
                compressed: true,
            }],
        }
    }

    #[test]
    fn round_trips_through_json() {
        let m = sample();
        let s = serde_json::to_string(&m).unwrap();
        let back: Manifest = serde_json::from_str(&s).unwrap();
        assert_eq!(back.entries[0].name, "../script/a.lua");
        assert_eq!(back.source.layout, Layout::Block);
        assert_eq!(back.source.pkg_version, 160086);
        assert_eq!(back.source.pkg_type, 9);
        assert_eq!(back.entries[0].idx.hash.len(), 32);
        assert!(back.repackable());
    }

    #[test]
    fn decoded_extraction_is_not_repackable() {
        let mut m = sample();
        m.extract.raw = false;
        m.entries[0].stored = Stored::Stripped;
        assert!(!m.repackable());
    }

    #[test]
    fn layout_names_round_trip() {
        for l in [Layout::Block, Layout::Direct28, Layout::Dual44_28] {
            assert_eq!(Layout::parse(l.as_str()), Some(l));
        }
        assert_eq!(Layout::parse("legacy"), Some(Layout::Block));
        assert_eq!(Layout::parse("nope"), None);
        for f in [IndexFormat::Inline, IndexFormat::Wrapped] {
            assert_eq!(IndexFormat::parse(f.as_str()), Some(f));
        }
    }

    #[test]
    fn old_manifest_field_names_still_load() {
        let text = r#"{
            "tool":"MNPkgTools","tool_version":"0.1","format":1,
            "source":{"path":"x","file_size":0,"field0":72679,"version":73,
                      "index_offset":0,"index_size":0,"layout":"legacy",
                      "entry_count":0,"block_count":0},
            "extract":{"raw":true,"decode_textures":false,"images_only":false,"path_mode":"safe"},
            "entries":[]
        }"#;
        let m: Manifest = serde_json::from_str(text).unwrap();
        assert_eq!(m.source.pkg_version, 72679);
        assert_eq!(m.source.pkg_type, 73);
        assert_eq!(m.source.layout, Layout::Block);
        assert_eq!(m.source.index_format, IndexFormat::Inline);
        assert_eq!(m.source.block_size, default_block_size());
    }
}
