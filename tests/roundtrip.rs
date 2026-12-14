//! Synthetic round-trip tests: build an extraction, pack it into all three
//! layouts, read it back, and check names, order, and payload bytes — plus the
//! containment guarantee for hostile entry names.

use std::fs;
use std::path::{Path, PathBuf};

use mnpkgtools::manifest::{
    ExtractOptions, IndexFormat, IndexRaw, Layout, Manifest, ManifestEntry, SourceInfo, Stored,
    MANIFEST_FILE, MANIFEST_FORMAT,
};
use mnpkgtools::pack::{
    pack, PackSettings, DEFAULT_BLOCK_SIZE, DEFAULT_PKG_VERSION, WRAPPED_BLOCK_SIZE,
};
use mnpkgtools::paths::PathAllocator;
use mnpkgtools::pkg::{ExtractSettings, PkgFile};
use mnpkgtools::report::Reporter;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("mnpkgtools-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn payloads() -> Vec<(String, Vec<u8>)> {
    vec![
        (
            "../script/hello.lua".to_string(),
            b"-- lua\nprint('hi')\n".to_vec(),
        ),
        ("resources/deep/nested/empty.bin".to_string(), Vec::new()),
        (
            "assets/data.json".to_string(),
            (0..5000u32).map(|i| (i % 251) as u8).collect(),
        ),
        (
            "assets/incompressible.bin".to_string(),
            (0..4096u32)
                .map(|i| i.wrapping_mul(2654435761) as u8)
                .collect(),
        ),
        ("ui/panel.fui".to_string(), vec![b'A'; 300]),
    ]
}

fn write_extraction(
    dir: &Path,
    entries: &[(String, Vec<u8>)],
    layout: Layout,
    sec1: &[usize],
) -> Manifest {
    let mut alloc = PathAllocator::new();
    let mut manifest_entries = Vec::new();
    for (i, (name, data)) in entries.iter().enumerate() {
        let safe = alloc.allocate(i, name);
        let path = dir.join(&safe.rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, data).unwrap();
        manifest_entries.push(ManifestEntry {
            index: i,
            name: name.clone(),
            size: data.len() as u64,
            path: safe.rel.clone(),
            stored: if data.is_empty() {
                Stored::Empty
            } else {
                Stored::Raw
            },
            rewritten: safe.rewritten(),
            notes: safe.reasons.clone(),
            idx: IndexRaw {
                hash: format!("{:032x}", i + 1),
                hash2: None,
                flags: 0,
                table: if sec1.contains(&i) {
                    Some("sec1".into())
                } else {
                    None
                },
            },
            archive_size: data.len() as u64,
            compressed: false,
        });
    }
    let manifest = Manifest {
        tool: "MNPkgTools".into(),
        tool_version: "test".into(),
        format: MANIFEST_FORMAT,
        source: SourceInfo {
            path: "synthetic.pkg".into(),
            file_size: 0,
            pkg_version: 4242,
            pkg_type: 9,
            index_offset: 0,
            index_size: 0,
            layout,
            index_format: IndexFormat::Inline,
            block_size: DEFAULT_BLOCK_SIZE as u32,
            entry_count: entries.len(),
            block_count: 0,
        },
        extract: ExtractOptions {
            raw: true,
            decode_textures: false,
            images_only: false,
            path_mode: "safe".into(),
        },
        entries: manifest_entries,
    };
    manifest.write_to(dir).unwrap();
    manifest
}

fn roundtrip(tag: &str, layout: Layout, sec1: &[usize]) {
    let tmp = TempDir::new(tag);
    let input = tmp.path().join("in");
    fs::create_dir_all(&input).unwrap();
    let payloads = payloads();
    write_extraction(&input, &payloads, layout, sec1);

    let out = tmp.path().join("out.pkg");
    let settings = PackSettings {
        verify: true,
        ..Default::default()
    };
    let rep = Reporter::new(true);
    let stats = pack(&input, &out, &settings, &rep).unwrap();
    assert_eq!(stats.entries, payloads.len());
    assert_eq!(stats.layout, layout.as_str());
    assert!(stats.verified, "pack --verify did not run");

    let mut pkg = PkgFile::new(&out);
    pkg.open().unwrap();
    pkg.read_header(&rep).unwrap();
    pkg.read_and_parse_index().unwrap();
    assert_eq!(pkg.layout(), Some(layout), "layout probe mismatch");
    assert_eq!(pkg.files.len(), payloads.len());
    for (i, (name, data)) in payloads.iter().enumerate() {
        assert_eq!(&pkg.files[i].name, name, "name mismatch at entry {i}");
        if layout == Layout::Block {
            assert_eq!(
                pkg.files[i].uncomp_size as usize,
                data.len(),
                "size mismatch at entry {i}"
            );
        }
        assert_eq!(
            &pkg.extract_file(i).unwrap(),
            data,
            "payload mismatch at entry {i} ({name})"
        );
    }
}

#[test]
fn block_roundtrip() {
    roundtrip("block", Layout::Block, &[]);
}

#[test]
fn block_pack_parallel_jobs_is_byte_identical() {
    let tmp = TempDir::new("block-jobs");
    let input = tmp.path().join("in");
    fs::create_dir_all(&input).unwrap();
    let mut payloads = payloads();
    payloads.push((
        "assets/big.bin".to_string(),
        (0..1_000_000u32)
            .map(|i| (i.wrapping_mul(31) % 251) as u8)
            .collect(),
    ));
    write_extraction(&input, &payloads, Layout::Block, &[]);

    let rep = Reporter::new(true);
    let one = tmp.path().join("one.pkg");
    let many = tmp.path().join("many.pkg");
    pack(
        &input,
        &one,
        &PackSettings {
            jobs: 1,
            ..Default::default()
        },
        &rep,
    )
    .unwrap();
    pack(
        &input,
        &many,
        &PackSettings {
            jobs: 4,
            ..Default::default()
        },
        &rep,
    )
    .unwrap();
    assert_eq!(fs::read(&one).unwrap(), fs::read(&many).unwrap());
}

#[test]
fn direct_raw_payload_that_looks_lz4_is_not_unwrapped() {
    let tmp = TempDir::new("direct-flag");
    let input = tmp.path().join("in");
    fs::create_dir_all(&input).unwrap();

    let inner = b"this is the inner payload, not the stored one, and it repeats. ".repeat(8);
    let mut payload = (inner.len() as u32).to_le_bytes().to_vec();
    payload.extend_from_slice(&lz4_flex::compress(&inner));
    let payloads = vec![("raw/looks-compressed.bin".to_string(), payload.clone())];
    write_extraction(&input, &payloads, Layout::Direct28, &[]);

    let out = tmp.path().join("raw.pkg");
    let rep = Reporter::new(true);
    pack(
        &input,
        &out,
        &PackSettings {
            compress: false,
            ..Default::default()
        },
        &rep,
    )
    .unwrap();

    let mut pkg = PkgFile::new(&out);
    pkg.open().unwrap();
    pkg.read_header(&rep).unwrap();
    pkg.read_and_parse_index().unwrap();
    assert_eq!(pkg.layout(), Some(Layout::Direct28));
    assert!(!pkg.files[0].compressed, "the fixture must store a raw entry");
    assert_eq!(
        pkg.extract_file(0).unwrap(),
        payload,
        "a raw direct payload must not be probed as LZ4"
    );
}

#[test]
fn block_roundtrip_with_sec1_entries() {
    roundtrip("block-sec1", Layout::Block, &[1, 3]);
}

#[test]
fn direct28_roundtrip() {
    roundtrip("direct28", Layout::Direct28, &[]);
}

#[test]
fn dual44_28_roundtrip() {
    roundtrip("dual44-28", Layout::Dual44_28, &[0, 2]);
}

#[test]
fn dual44_28_boundary_stays_detectable_when_the_first_tail_entry_compresses() {
    let tmp = TempDir::new("dual-boundary");
    let input = tmp.path().join("in");
    fs::create_dir_all(&input).unwrap();
    let payloads = vec![
        (
            "prelude/material.xml".to_string(),
            b"<material name=\"x\"/>\n".to_vec(),
        ),
        ("tail/first.bin".to_string(), vec![b'B'; 4096]),
        ("tail/second.bin".to_string(), vec![b'C'; 4096]),
        (
            "tail/third.bin".to_string(),
            (0..2048u32).map(|i| (i % 239) as u8).collect(),
        ),
    ];
    write_extraction(&input, &payloads, Layout::Dual44_28, &[0]);

    let out = tmp.path().join("out.pkg");
    let rep = Reporter::new(true);
    let stats = pack(&input, &out, &PackSettings::default(), &rep).unwrap();
    assert_eq!(stats.layout, "dual44_28");

    let mut pkg = PkgFile::new(&out);
    pkg.open().unwrap();
    pkg.read_header(&rep).unwrap();
    pkg.read_and_parse_index().unwrap();
    assert_eq!(pkg.layout(), Some(Layout::Dual44_28));
    for (i, (name, data)) in payloads.iter().enumerate() {
        assert_eq!(&pkg.files[i].name, name);
        assert_eq!(
            &pkg.extract_file(i).unwrap(),
            data,
            "payload mismatch at entry {i} ({name})"
        );
    }
}

#[test]
fn hostile_names_never_escape_the_output_directory() {
    let tmp = TempDir::new("containment");
    let input = tmp.path().join("in");
    fs::create_dir_all(&input).unwrap();
    let payloads = vec![
        ("../../evil.txt".to_string(), b"climb".to_vec()),
        ("/abs/evil.txt".to_string(), b"absolute".to_vec()),
        ("C:\\windows\\evil.txt".to_string(), b"drive".to_vec()),
        ("..\\..\\backslash.txt".to_string(), b"backslash".to_vec()),
        ("ok/inside.txt".to_string(), b"fine".to_vec()),
    ];
    write_extraction(&input, &payloads, Layout::Block, &[]);

    let rep = Reporter::new(true);
    let packed = tmp.path().join("hostile.pkg");
    pack(&input, &packed, &PackSettings::default(), &rep).unwrap();

    let sandbox = tmp.path().join("sandbox");
    let extracted = sandbox.join("out");
    fs::create_dir_all(&sandbox).unwrap();
    let mut reader = PkgFile::new(&packed);
    reader.open().unwrap();
    reader.read_header(&rep).unwrap();
    reader.read_and_parse_index().unwrap();
    let settings = ExtractSettings {
        raw: true,
        decode_textures: false,
        images_only: false,
        manifest: true,
        keep_zero_alpha: false,
        jobs: 1,
        remote: None,
    };
    let stats = reader.extract_all(&extracted, &settings, &rep).unwrap();
    assert_eq!(stats.failed, 0);
    assert_eq!(stats.extracted, payloads.len());

    for file in walk(&sandbox) {
        assert!(
            file.starts_with(&extracted),
            "file escaped the extraction directory: {}",
            file.display()
        );
    }
    assert!(extracted.join("evil.txt").is_file());
    assert!(extracted.join("abs/evil.txt").is_file());
    assert!(extracted.join("ok/inside.txt").is_file());
    assert!(!sandbox.join("evil.txt").exists());

    let on_disk = Manifest::load(&extracted).unwrap();
    assert_eq!(on_disk.entries[0].name, "../../evil.txt");
    assert_eq!(on_disk.entries[0].path, "evil.txt");
    assert!(on_disk.entries[0].rewritten);
}

fn walk(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push(path);
            }
        }
    }
    out
}

#[test]
#[cfg(unix)]
fn extraction_refuses_to_follow_symlinks() {
    let tmp = TempDir::new("symlink");
    let input = tmp.path().join("in");
    fs::create_dir_all(&input).unwrap();
    let payloads = vec![
        ("evil/pwned.txt".to_string(), b"boom".to_vec()),
        ("ok.txt".to_string(), b"fine".to_vec()),
    ];
    write_extraction(&input, &payloads, Layout::Block, &[]);

    let rep = Reporter::new(true);
    let packed = tmp.path().join("sym.pkg");
    pack(&input, &packed, &PackSettings::default(), &rep).unwrap();

    let outside = tmp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    let out = tmp.path().join("sandbox/out");
    fs::create_dir_all(&out).unwrap();
    std::os::unix::fs::symlink(&outside, out.join("evil")).unwrap();

    let mut reader = PkgFile::new(&packed);
    reader.open().unwrap();
    reader.read_header(&rep).unwrap();
    reader.read_and_parse_index().unwrap();
    let settings = ExtractSettings {
        raw: true,
        decode_textures: false,
        images_only: false,
        manifest: true,
        keep_zero_alpha: false,
        jobs: 1,
        remote: None,
    };
    let stats = reader.extract_all(&out, &settings, &rep).unwrap();
    assert_eq!(stats.failed, 1, "the symlinked entry must be refused");
    assert!(
        !outside.join("pwned.txt").exists(),
        "symlink escape happened"
    );
    assert!(out.join("ok.txt").is_file());
}

#[test]
fn manifest_name_is_reserved_against_entry_collisions() {
    let tmp = TempDir::new("manifest-name");
    let input = tmp.path().join("in");
    fs::create_dir_all(&input).unwrap();
    let payload = b"payload pretending to be the manifest".to_vec();
    fs::write(input.join("payload.bin"), &payload).unwrap();
    let manifest = Manifest {
        tool: "MNPkgTools".into(),
        tool_version: "test".into(),
        format: MANIFEST_FORMAT,
        source: SourceInfo {
            path: "synthetic.pkg".into(),
            file_size: 0,
            pkg_version: 1,
            pkg_type: 1,
            index_offset: 0,
            index_size: 0,
            layout: Layout::Block,
            index_format: IndexFormat::Inline,
            block_size: DEFAULT_BLOCK_SIZE as u32,
            entry_count: 1,
            block_count: 0,
        },
        extract: ExtractOptions {
            raw: true,
            decode_textures: false,
            images_only: false,
            path_mode: "safe".into(),
        },
        entries: vec![ManifestEntry {
            index: 0,
            name: MANIFEST_FILE.to_string(),
            size: payload.len() as u64,
            archive_size: payload.len() as u64,
            path: "payload.bin".into(),
            stored: Stored::Raw,
            rewritten: false,
            notes: Vec::new(),
            idx: IndexRaw::default(),
            compressed: false,
        }],
    };
    manifest.write_to(&input).unwrap();

    let rep = Reporter::new(true);
    let packed = tmp.path().join("m.pkg");
    pack(&input, &packed, &PackSettings::default(), &rep).unwrap();

    let out = tmp.path().join("out");
    let mut reader = PkgFile::new(&packed);
    reader.open().unwrap();
    reader.read_header(&rep).unwrap();
    reader.read_and_parse_index().unwrap();
    let settings = ExtractSettings {
        raw: true,
        decode_textures: false,
        images_only: false,
        manifest: true,
        keep_zero_alpha: false,
        jobs: 1,
        remote: None,
    };
    reader.extract_all(&out, &settings, &rep).unwrap();

    let on_disk = Manifest::load(&out).unwrap();
    assert_eq!(on_disk.entries[0].name, MANIFEST_FILE);
    assert_ne!(on_disk.entries[0].path, MANIFEST_FILE);
    assert_eq!(
        fs::read(out.join(&on_disk.entries[0].path)).unwrap(),
        payload
    );
}

#[test]
fn reserved_device_names_survive_extract_and_repack() {
    let tmp = TempDir::new("reserved");
    let input = tmp.path().join("in");
    fs::create_dir_all(&input).unwrap();
    let payloads = vec![
        ("con.txt".to_string(), b"CON payload".to_vec()),
        ("dir/AUX.dat".to_string(), b"AUX payload".to_vec()),
        ("dir/LPT1.log".to_string(), b"LPT payload".to_vec()),
        ("ok.txt".to_string(), b"fine".to_vec()),
    ];
    write_extraction(&input, &payloads, Layout::Block, &[]);

    let rep = Reporter::new(true);
    let packed = tmp.path().join("reserved.pkg");
    pack(&input, &packed, &PackSettings::default(), &rep).unwrap();

    let out = tmp.path().join("out");
    let mut reader = PkgFile::new(&packed);
    reader.open().unwrap();
    reader.read_header(&rep).unwrap();
    reader.read_and_parse_index().unwrap();
    let settings = ExtractSettings {
        raw: true,
        decode_textures: false,
        images_only: false,
        manifest: true,
        keep_zero_alpha: false,
        jobs: 1,
        remote: None,
    };
    reader.extract_all(&out, &settings, &rep).unwrap();

    let manifest = Manifest::load(&out).unwrap();
    assert_eq!(manifest.entries[0].path, "con_.txt");
    assert_eq!(manifest.entries[1].path, "dir/AUX_.dat");

    let again = tmp.path().join("again.pkg");
    pack(
        &out,
        &again,
        &PackSettings {
            verify: true,
            ..Default::default()
        },
        &rep,
    )
    .expect("a reserved-name extraction must be repackable");

    let mut re = PkgFile::new(&again);
    re.open().unwrap();
    re.read_header(&rep).unwrap();
    re.read_and_parse_index().unwrap();
    for (i, (name, data)) in payloads.iter().enumerate() {
        assert_eq!(&re.files[i].name, name, "name mismatch at entry {i}");
        assert_eq!(
            &re.extract_file(i).unwrap(),
            data,
            "payload mismatch at entry {i}"
        );
    }
}

#[test]
fn pack_create_builds_a_new_archive_from_a_plain_directory() {
    let tmp = TempDir::new("create");
    let src = tmp.path().join("src");
    fs::create_dir_all(src.join("ui/mobile")).unwrap();
    fs::write(src.join("ui/mobile/mymod.lua"), b"print('hi')\n").unwrap();
    fs::write(src.join("config.json"), b"{\"hp\":100}\n").unwrap();
    fs::write(src.join("empty.bin"), b"").unwrap();

    let rep = Reporter::new(true);
    let out = tmp.path().join("new.pkg");
    let settings = PackSettings {
        create: true,
        verify: true,
        ..Default::default()
    };
    let stats = pack(&src, &out, &settings, &rep).unwrap();
    assert_eq!(stats.entries, 3);
    assert_eq!(stats.layout, "block");
    assert!(stats.verified);

    let manifest = Manifest::load(&src).unwrap();
    assert_eq!(manifest.entries.len(), 3);
    assert_eq!(manifest.entries[0].name, "config.json");
    assert_eq!(manifest.entries[1].stored, Stored::Empty);
    assert_eq!(manifest.source.pkg_version, DEFAULT_PKG_VERSION);

    let mut pkg = PkgFile::new(&out);
    pkg.open().unwrap();
    pkg.read_header(&rep).unwrap();
    pkg.read_and_parse_index().unwrap();
    assert_eq!(pkg.layout(), Some(Layout::Block));
    assert_eq!(&pkg.files[0].name, "config.json");
    assert_eq!(&pkg.files[2].name, "ui/mobile/mymod.lua");
    assert_eq!(pkg.extract_file(1).unwrap(), Vec::<u8>::new());
    assert_eq!(pkg.extract_file(2).unwrap(), b"print('hi')\n");
}

#[test]
fn pack_create_honours_requested_layout_and_header() {
    let tmp = TempDir::new("create-layout");
    let src = tmp.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.bin"), vec![b'A'; 512]).unwrap();

    let rep = Reporter::new(true);
    let out = tmp.path().join("new28.pkg");
    let settings = PackSettings {
        create: true,
        verify: true,
        layout: Some(Layout::Direct28),
        pkg_version: Some(1),
        pkg_type: Some(1),
        ..Default::default()
    };
    let stats = pack(&src, &out, &settings, &rep).unwrap();
    assert_eq!(stats.layout, "direct28");

    let mut pkg = PkgFile::new(&out);
    pkg.open().unwrap();
    pkg.read_header(&rep).unwrap();
    pkg.read_and_parse_index().unwrap();
    assert_eq!(pkg.layout(), Some(Layout::Direct28));
    assert_eq!(pkg.pkg_type, 1);
    assert_eq!(pkg.pkg_version, 1);
    assert_eq!(pkg.extract_file(0).unwrap(), vec![b'A'; 512]);
}

#[test]
fn pack_create_refuses_names_that_would_be_rewritten() {
    let tmp = TempDir::new("create-bad");
    let src = tmp.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("con.txt"), b"x").unwrap();

    let rep = Reporter::new(true);
    let err = pack(
        &src,
        &tmp.path().join("x.pkg"),
        &PackSettings {
            create: true,
            ..Default::default()
        },
        &rep,
    )
    .unwrap_err();
    assert!(err.to_string().contains("rename them first"), "{err}");
}

#[test]
fn pack_without_manifest_and_without_create_says_what_to_do() {
    let tmp = TempDir::new("no-manifest");
    let src = tmp.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"a").unwrap();

    let rep = Reporter::new(true);
    let err = pack(
        &src,
        &tmp.path().join("x.pkg"),
        &PackSettings::default(),
        &rep,
    )
    .unwrap_err();
    assert!(err.to_string().contains("--create"), "{err}");
}

#[test]
fn block_blocks_never_exceed_the_block_size() {
    let tmp = TempDir::new("block-size");
    let input = tmp.path().join("in");
    fs::create_dir_all(&input).unwrap();
    let payloads = vec![
        (
            "big.bin".to_string(),
            (0..700_000u32).map(|i| (i % 251) as u8).collect(),
        ),
        ("small.bin".to_string(), vec![b'Z'; 1000]),
        (
            "tail.bin".to_string(),
            (0..1234u32).map(|i| (i % 7) as u8).collect(),
        ),
    ];
    write_extraction(&input, &payloads, Layout::Block, &[]);

    let rep = Reporter::new(true);
    let out = tmp.path().join("out.pkg");
    pack(
        &input,
        &out,
        &PackSettings {
            verify: true,
            ..Default::default()
        },
        &rep,
    )
    .unwrap();

    let mut pkg = PkgFile::new(&out);
    pkg.open().unwrap();
    pkg.read_header(&rep).unwrap();
    pkg.read_and_parse_index().unwrap();
    let blocks = pkg.blocks().to_vec();
    assert!(blocks.len() >= 3, "expected several blocks, got {blocks:?}");
    let oversized: Vec<_> = blocks
        .iter()
        .filter(|(u, _)| *u > DEFAULT_BLOCK_SIZE as u32)
        .collect();
    assert!(
        oversized.is_empty(),
        "blocks exceed the block size: {oversized:?}"
    );
    assert_eq!(blocks[0].0, DEFAULT_BLOCK_SIZE as u32);
    for (i, (name, data)) in payloads.iter().enumerate() {
        assert_eq!(&pkg.files[i].name, name);
        assert_eq!(
            &pkg.extract_file(i).unwrap(),
            data,
            "payload mismatch at entry {i}"
        );
    }
}

#[test]
fn block_block_index_field_follows_the_new_data_layout() {
    let tmp = TempDir::new("block-index");
    let input = tmp.path().join("in");
    fs::create_dir_all(&input).unwrap();
    let payloads = vec![
        ("a.bin".to_string(), vec![b'A'; 400_000]),
        ("b.bin".to_string(), vec![b'B'; 100_000]),
        ("c.bin".to_string(), vec![b'C'; 300_000]),
        ("d.bin".to_string(), vec![b'D'; 50]),
    ];
    write_extraction(&input, &payloads, Layout::Block, &[]);

    let rep = Reporter::new(true);
    let out = tmp.path().join("out.pkg");
    pack(
        &input,
        &out,
        &PackSettings {
            verify: true,
            ..Default::default()
        },
        &rep,
    )
    .unwrap();

    let mut pkg = PkgFile::new(&out);
    pkg.open().unwrap();
    pkg.read_header(&rep).unwrap();
    pkg.read_and_parse_index().unwrap();
    let block_size = DEFAULT_BLOCK_SIZE as u32;
    for entry in pkg.files.iter() {
        let expected = (entry.uncomp_offset / block_size) << 6;
        assert_eq!(
            entry.record.flags & !0x3F,
            expected,
            "entry {} ({}) records block {} but starts at offset {}",
            entry.name,
            entry.record.flags >> 6,
            entry.uncomp_offset,
            entry.uncomp_offset
        );
    }
    for (i, (name, data)) in payloads.iter().enumerate() {
        assert_eq!(&pkg.files[i].name, name);
        assert_eq!(&pkg.extract_file(i).unwrap(), data);
    }
}

#[test]
fn wrapped_block_roundtrip_reads_and_repacks_old_clients() {
    let tmp = TempDir::new("wrapped");
    let input = tmp.path().join("in");
    fs::create_dir_all(&input).unwrap();
    let payloads = payloads();
    let mut manifest = write_extraction(&input, &payloads, Layout::Block, &[]);
    manifest.source.index_format = IndexFormat::Wrapped;
    manifest.source.block_size = WRAPPED_BLOCK_SIZE as u32;
    manifest.source.pkg_type = 73;
    manifest.source.pkg_version = 72_679;
    manifest.entries[0].compressed = true;
    manifest.entries[0].idx.flags |= 1;
    manifest.write_to(&input).unwrap();

    let rep = Reporter::new(true);
    let out = tmp.path().join("old.pkg");
    let stats = pack(
        &input,
        &out,
        &PackSettings {
            verify: true,
            ..Default::default()
        },
        &rep,
    )
    .unwrap();
    assert_eq!(stats.layout, "block");
    assert_eq!(stats.index_format, "wrapped");

    let mut pkg = PkgFile::new(&out);
    pkg.open().unwrap();
    pkg.read_header(&rep).unwrap();
    pkg.read_and_parse_index().unwrap();
    assert_eq!(pkg.layout(), Some(Layout::Block));
    assert_eq!(pkg.index_format(), IndexFormat::Wrapped);
    assert_eq!(pkg.pkg_type, 73);
    assert_eq!(pkg.pkg_version, 72_679);
    assert_eq!(pkg.block_size(), WRAPPED_BLOCK_SIZE as u32);
    for (i, (name, data)) in payloads.iter().enumerate() {
        assert_eq!(&pkg.files[i].name, name);
        assert_eq!(
            &pkg.extract_file(i).unwrap(),
            data,
            "payload mismatch at entry {i}"
        );
    }

    let extracted = tmp.path().join("out");
    let extract = ExtractSettings {
        raw: true,
        decode_textures: false,
        images_only: false,
        manifest: true,
        keep_zero_alpha: false,
        jobs: 1,
        remote: None,
    };
    pkg.extract_all(&extracted, &extract, &rep).unwrap();
    let on_disk = Manifest::load(&extracted).unwrap();
    assert_eq!(on_disk.source.index_format, IndexFormat::Wrapped);
    assert_eq!(on_disk.source.block_size, WRAPPED_BLOCK_SIZE as u32);

    let again = tmp.path().join("again.pkg");
    pack(
        &extracted,
        &again,
        &PackSettings {
            verify: true,
            ..Default::default()
        },
        &rep,
    )
    .expect("an old-client extraction must be repackable");
    let mut re = PkgFile::new(&again);
    re.open().unwrap();
    re.read_header(&rep).unwrap();
    re.read_and_parse_index().unwrap();
    assert_eq!(re.index_format(), IndexFormat::Wrapped);
    for (i, (name, data)) in payloads.iter().enumerate() {
        assert_eq!(&re.files[i].name, name);
        assert_eq!(
            &re.extract_file(i).unwrap(),
            data,
            "repack mismatch at entry {i}"
        );
    }
}

#[test]
fn pack_refuses_a_lossy_extraction() {
    let tmp = TempDir::new("lossy");
    let input = tmp.path().join("in");
    fs::create_dir_all(&input).unwrap();
    let payloads = payloads();
    let mut manifest = write_extraction(&input, &payloads, Layout::Block, &[]);
    manifest.extract.raw = false;
    manifest.entries[2].stored = Stored::Stripped;
    manifest.write_to(&input).unwrap();

    let rep = Reporter::new(true);
    let err = pack(
        &input,
        &tmp.path().join("x.pkg"),
        &PackSettings::default(),
        &rep,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("not a repackable extraction"),
        "{err}"
    );
}
