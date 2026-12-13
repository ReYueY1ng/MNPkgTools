//! Safe mapping of archive entry names to on-disk relative paths.
//!
//! Archive entry names are untrusted data: they may be absolute
//! (`/etc/passwd`), carry Windows drive letters (`C:\x`), or climb out of the
//! extraction root with `..` components — `game_script.pkg` really does name
//! its entries `../script/...`. Every name therefore goes through
//! [`sanitize`], which strips those parts and records *what* it removed, so the
//! original name can be preserved in the manifest for repacking.

use std::collections::HashSet;

/// Maximum length of one path component (bytes). Longer components are
/// truncated; most filesystems reject anything above 255 bytes.
const MAX_COMPONENT_LEN: usize = 255;

/// Outcome of sanitising a single entry name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafeName {
    /// Relative path to write, `/`-separated; never absolute, never contains
    /// `..`, `.` or empty components.
    pub rel: String,
    /// Original name parts that had to be dropped or rewritten.
    pub reasons: Vec<String>,
}

impl SafeName {
    /// True when the on-disk path differs from the archive name.
    pub fn rewritten(&self) -> bool {
        !self.reasons.is_empty()
    }
}

/// Windows reserved device names — writing a file called `CON` fails there, so
/// such components get a `_` suffix.
const RESERVED: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Truncate `s` to at most `max` bytes on a char boundary.
fn truncate_chars(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Fast path for the overwhelming majority of entry names: plain ASCII, no
/// separators that need rewriting, no reserved component. Everything else takes
/// the allocating path below.
fn is_plain(name: &str) -> bool {
    if name.is_empty() || !name.is_ascii() || name.contains('\\') || name.contains(':') {
        return false;
    }
    if name.starts_with('/') {
        return false;
    }
    name.split('/').all(|part| {
        !part.is_empty()
            && part != "."
            && part != ".."
            && part.len() <= MAX_COMPONENT_LEN
            && !part.bytes().any(|c| c < 0x20 || c == 0x7f)
            && !is_reserved(part)
    })
}

fn is_reserved(part: &str) -> bool {
    let head = part.split_once('.').map_or(part, |(head, _)| head);
    RESERVED.iter().any(|r| head.eq_ignore_ascii_case(r))
}

/// Sanitise an archive entry name into a relative, contained path.
///
/// This is the security boundary of extraction: the result is always a
/// relative path whose components are ordinary names, so joining it onto the
/// output directory can never escape that directory. Sanitising an
/// already-sanitised path is a no-op — `pack` re-validates manifest paths with
/// this function, so idempotency is part of the contract.
pub fn sanitize(name: &str) -> SafeName {
    if is_plain(name) {
        return SafeName { rel: name.to_string(), reasons: Vec::new() };
    }
    let mut reasons: Vec<String> = Vec::new();
    let mut parts: Vec<String> = Vec::new();
    let normalized = name.replace('\\', "/");

    if normalized.starts_with('/') {
        reasons.push("absolute path".into());
    }
    if normalized.len() >= 2 {
        let b = normalized.as_bytes();
        if b[0].is_ascii_alphabetic() && b[1] == b':' && !normalized.starts_with("./") {
            reasons.push("drive letter".into());
        }
    }

    for raw in normalized.split('/') {
        if raw.is_empty() {
            continue;
        }
        if raw == "." {
            reasons.push("'.' component".into());
            continue;
        }
        if raw == ".." {
            reasons.push("'..' component".into());
            continue;
        }

        let mut comp = raw.to_string();
        if comp.contains(':') {
            comp = comp.replace(':', "_");
            reasons.push("':' in component".into());
        }
        if comp.chars().any(char::is_control) {
            comp = comp
                .chars()
                .map(|c| if c.is_control() { '_' } else { c })
                .collect();
            reasons.push("control character in component".into());
        }

        // Windows device names (`CON`, `AUX`, `COM1`… are reserved whatever the
        // extension): disambiguate by inserting '_' right after the stem, so the
        // rewrite is detectable on a second pass (idempotent) and survives both
        // `.dupN` suffixes and the length truncation below.
        let (head, tail) = match comp.split_once('.') {
            Some((head, tail)) => (head.to_string(), format!(".{tail}")),
            None => (comp.clone(), String::new()),
        };
        if RESERVED.contains(&head.to_ascii_uppercase().as_str()) {
            comp = format!("{head}_{tail}");
            reasons.push("reserved device name".into());
        }

        if comp.len() > MAX_COMPONENT_LEN {
            comp = truncate_chars(&comp, MAX_COMPONENT_LEN).to_string();
            reasons.push("component longer than 255 bytes".into());
        }

        if comp.is_empty() {
            continue;
        }
        parts.push(comp);
    }

    SafeName {
        rel: parts.join("/"),
        reasons,
    }
}

/// Hands out unique relative paths for a sequence of entry names, so that
/// distinct archive names which sanitise to the same path (or entries that
/// carry no usable name at all) still land in distinct files.
#[derive(Default)]
pub struct PathAllocator {
    used: HashSet<String>,
}

impl PathAllocator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Mark a relative path as taken so entries never collide with it.
    pub fn reserve(&mut self, rel: &str) {
        self.used.insert(rel.to_string());
    }

    /// Map entry `index` with archive `name` to a unique relative path that is
    /// guaranteed to stay inside the output directory.
    pub fn allocate(&mut self, index: usize, name: &str) -> SafeName {
        let mut safe = sanitize(name);
        if safe.rel.is_empty() {
            safe.rel = format!("_unnamed/entry_{index:06}");
            safe.reasons.push("empty name".into());
        }

        let mut candidate = safe.rel.clone();
        if self.used.contains(&candidate) {
            let base = candidate;
            let mut n = 1u32;
            loop {
                candidate = format!("{base}.dup{n}");
                if !self.used.contains(&candidate) {
                    break;
                }
                n += 1;
            }
        }
        self.used.insert(candidate.clone());
        safe.rel = candidate;
        safe
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_names_are_untouched() {
        assert_eq!(sanitize("a/b/c.txt"), SafeName { rel: "a/b/c.txt".into(), reasons: vec![] });
        assert!(!sanitize("a/b/c.txt").rewritten());
    }

    #[test]
    fn parent_traversal_is_stripped() {
        let s = sanitize("../script/miniui/x.lua");
        assert_eq!(s.rel, "script/miniui/x.lua");
        assert!(s.rewritten());

        let s = sanitize("../../../../etc/passwd");
        assert_eq!(s.rel, "etc/passwd");

        let s = sanitize("a/../../b");
        assert_eq!(s.rel, "a/b");
    }

    #[test]
    fn absolute_and_drive_paths_are_stripped() {
        assert_eq!(sanitize("/etc/shadow").rel, "etc/shadow");
        assert_eq!(sanitize("C:\\Windows\\x.dll").rel, "C_/Windows/x.dll");
        assert_eq!(sanitize("\\\\server\\share\\f").rel, "server/share/f");
    }

    #[test]
    fn backslashes_are_separators() {
        assert_eq!(sanitize("a\\b\\c").rel, "a/b/c");
    }

    #[test]
    fn empty_and_dot_names_are_reported() {
        assert_eq!(sanitize("").rel, "");
        assert_eq!(sanitize(".").rel, "");
        assert_eq!(sanitize("././x").rel, "x");
    }

    #[test]
    fn reserved_and_long_components_are_rewritten() {
        assert_eq!(sanitize("dir/CON").rel, "dir/CON_");
        assert_eq!(sanitize("dir/con.txt").rel, "dir/con_.txt");
        assert_eq!(sanitize("com1.dat.dup1").rel, "com1_.dat.dup1");
        let long = "x".repeat(300);
        let s = sanitize(&format!("d/{long}"));
        assert_eq!(s.rel.len(), 2 + 255);
    }

    #[test]
    fn sanitize_is_idempotent() {
        let long_reserved = format!("con.{}", "x".repeat(300));
        let cases = [
            "con.txt",
            "CON",
            "nul.",
            "dir/AUX.dat",
            "com1.dat.dup1",
            "lpt9.log.dup12",
            "../script/x.lua",
            "C:\\windows\\x.dll",
            "a b/c d.txt",
            "dir/con.txt_",
            "über/ä.txt",
            long_reserved.as_str(),
        ];
        for name in cases {
            let once = sanitize(name);
            let twice = sanitize(&once.rel);
            assert_eq!(twice.rel, once.rel, "not idempotent for {name}");
            assert!(!twice.rewritten(), "second pass still rewrites {name}");
        }
    }

    #[test]
    fn allocator_keeps_duplicates_apart() {
        let mut a = PathAllocator::new();
        let one = a.allocate(0, "../script/a.lua");
        let two = a.allocate(1, "script/a.lua");
        let three = a.allocate(2, "");
        assert_eq!(one.rel, "script/a.lua");
        assert_eq!(two.rel, "script/a.lua.dup1");
        assert_eq!(three.rel, "_unnamed/entry_000002");
    }

    #[test]
    fn everything_stays_relative() {
        for name in [
            "../x", "/abs/x", "C:\\x", "..\\..\\x", "a/./../b", "//host/share/x", "C:x",
        ] {
            let s = sanitize(name);
            assert!(!s.rel.starts_with('/'), "{name} -> {}", s.rel);
            assert!(!s.rel.contains(".."), "{name} -> {}", s.rel);
            for part in s.rel.split('/') {
                assert!(!part.is_empty() && part != "." && part != "..", "{name} -> {}", s.rel);
            }
        }
    }
}
