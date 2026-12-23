//! Clone-aware and hardlink-aware duplicate file scanner.
//!
//! Files are grouped by logical size, deduplicated by hardlink identity `(dev, ino)`, narrowed
//! by 8 KiB prefix SHA-256 and confirmed by full SHA-256 via CommonCrypto. Inside each identical
//! digest group, APFS clones sharing disk extents (`F_LOG2PHYS`) are identified so only truly
//! reclaimable independent copies are counted.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::os::macos::fs::MetadataExt as MacMetadataExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

use crate::packages::is_package_name;
use crate::paths::{is_denied, is_denied_name};
use crate::walk::SF_DATALESS;

const PREFIX_BYTES: usize = 8192;
const CHUNK_BYTES: usize = 65_536;
const F_LOG2PHYS: libc::c_int = 49;

#[repr(C)]
#[derive(Default)]
struct CcSha256Ctx {
    count: [u32; 2],
    hash: [u32; 8],
    wbuf: [u32; 16],
}

#[repr(C, packed(4))]
struct Log2Phys {
    l2p_flags: u32,
    l2p_contigbytes: libc::off_t,
    l2p_devoffset: libc::off_t,
}

unsafe extern "C" {
    fn CC_SHA256_Init(c: *mut CcSha256Ctx) -> libc::c_int;
    fn CC_SHA256_Update(c: *mut CcSha256Ctx, data: *const libc::c_void, len: u32) -> libc::c_int;
    fn CC_SHA256_Final(md: *mut u8, c: *mut CcSha256Ctx) -> libc::c_int;
}

/// Options controlling duplicate file scanning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DuplicateOpts {
    /// Minimum allocated and logical byte size required to consider a file (clamped to >= 1).
    pub min_bytes: u64,
    /// Relative subdirectories under `root` to scan; empty scans `root` itself.
    pub subdirs: Vec<PathBuf>,
    /// Whether to ask LaunchServices/UTType for package types beyond the built-in extension list.
    pub ask_system: bool,
    /// Absolute paths excluded from scanning (such as Tidy's own data, cache, and log directories).
    pub exclude: Vec<PathBuf>,
}

impl Default for DuplicateOpts {
    fn default() -> Self {
        Self {
            min_bytes: 1024 * 1024,
            subdirs: Vec::new(),
            ask_system: false,
            exclude: Vec::new(),
        }
    }
}

/// One physical copy belonging to a verified duplicate group.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuplicateFile {
    pub path: PathBuf,
    pub rel: String,
    pub bytes_alloc: u64,
    pub bytes_logical: u64,
    pub dev: u64,
    pub ino: u64,
    pub physical_offset: Option<i64>,
    pub has_shared_sibling: bool,
    /// True when this inode has hard links outside the scanned tree, so removing it will not free
    /// its disk blocks.
    #[serde(default)]
    pub external_hardlink: bool,
}

/// One set of identical distinct-storage files sharing a SHA-256 digest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuplicateGroup {
    pub sha256: String,
    pub bytes_logical: u64,
    pub bytes_alloc: u64,
    pub reclaimable_bytes: u64,
    pub files: Vec<DuplicateFile>,
}

/// Result of scanning a root directory for duplicate files.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuplicateScan {
    pub root: PathBuf,
    pub min_bytes: u64,
    pub files_scanned: u64,
    pub clones_skipped: u64,
    pub hardlinks_skipped: u64,
    pub reclaimable_bytes: u64,
    pub groups: Vec<DuplicateGroup>,
}

#[derive(Clone, Debug)]
struct Candidate {
    path: PathBuf,
    rel: String,
    bytes_alloc: u64,
    bytes_logical: u64,
    dev: u64,
    ino: u64,
    nlink: u64,
    has_shared_sibling: bool,
    external_hardlink: bool,
}

fn open_verified_regular(path: &Path, expected_dev: u64, expected_ino: u64) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() || meta.dev() != expected_dev || meta.ino() != expected_ino {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "file changed or is not a regular file",
        ));
    }
    Ok(file)
}

fn read_retry(file: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match file.read(buf) {
            Ok(n) => return Ok(n),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
}

fn sha256_regular(
    path: &Path,
    dev: u64,
    ino: u64,
    limit: Option<usize>,
    cancel: Option<&AtomicBool>,
) -> io::Result<Option<[u8; 32]>> {
    if is_cancelled(cancel) {
        return Ok(None);
    }
    let mut file = open_verified_regular(path, dev, ino)?;
    let mut ctx = CcSha256Ctx::default();
    unsafe {
        CC_SHA256_Init(&mut ctx);
    }
    let mut buf = vec![0u8; CHUNK_BYTES];
    let mut remaining = limit.unwrap_or(usize::MAX);
    while remaining > 0 {
        if is_cancelled(cancel) {
            return Ok(None);
        }
        let want = remaining.min(buf.len());
        let n = read_retry(&mut file, &mut buf[..want])?;
        if n == 0 {
            break;
        }
        let len = u32::try_from(n).unwrap_or(u32::MAX);
        unsafe {
            CC_SHA256_Update(&mut ctx, buf.as_ptr().cast(), len);
        }
        remaining = remaining.saturating_sub(n);
    }
    let mut out = [0u8; 32];
    unsafe {
        CC_SHA256_Final(out.as_mut_ptr(), &mut ctx);
    }
    Ok(Some(out))
}

fn hex_lower(digest: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn offset_at(file: &mut File, pos: u64) -> Option<i64> {
    if file.seek(SeekFrom::Start(pos)).is_err() {
        return None;
    }
    let mut l2p = Log2Phys {
        l2p_flags: 0,
        l2p_contigbytes: 0,
        l2p_devoffset: 0,
    };
    let rc = unsafe { libc::fcntl(file.as_raw_fd(), F_LOG2PHYS, &mut l2p) };
    if rc == -1 {
        return None;
    }
    let offset = l2p.l2p_devoffset;
    (offset > 0).then_some(offset)
}

fn physical_signature(file: &Candidate) -> Option<(i64, Option<i64>)> {
    let mut handle = open_verified_regular(&file.path, file.dev, file.ino).ok()?;
    let first = offset_at(&mut handle, 0)?;
    let mid_pos = file.bytes_logical / 2;
    let mid = if mid_pos >= 4096 {
        offset_at(&mut handle, mid_pos)
    } else {
        None
    };
    Some((first, mid))
}

fn validate_subdir(
    root: &Path,
    canon_root: &Path,
    root_dev: u64,
    sub: &Path,
    ask_system: bool,
) -> Result<PathBuf, String> {
    if sub.as_os_str().is_empty() {
        return Err("empty subdirectory".into());
    }
    let mut cursor = root.to_path_buf();
    for comp in sub.components() {
        match comp {
            Component::CurDir => continue,
            Component::Normal(name) => {
                if is_denied_name(name) || is_package_name(name, ask_system) {
                    return Err(format!(
                        "folder is inside a denied or package path: {}",
                        sub.display()
                    ));
                }
                cursor.push(name);
                if is_denied(root, &cursor) {
                    return Err(format!("folder is denied: {}", sub.display()));
                }
                let meta = fs::symlink_metadata(&cursor)
                    .map_err(|_| format!("folder does not exist: {}", sub.display()))?;
                if meta.file_type().is_symlink()
                    || !meta.file_type().is_dir()
                    || meta.dev() != root_dev
                {
                    return Err(format!("not a local real directory: {}", sub.display()));
                }
            }
            _ => return Err(format!("invalid relative folder: {}", sub.display())),
        }
    }
    let canon = fs::canonicalize(&cursor)
        .map_err(|_| format!("cannot resolve folder: {}", sub.display()))?;
    if !canon.starts_with(canon_root) || is_denied(canon_root, &canon) {
        return Err(format!(
            "folder escapes or is denied under root: {}",
            sub.display()
        ));
    }
    Ok(canon)
}

fn collect_candidates(
    root: &Path,
    opts: &DuplicateOpts,
    min_bytes: u64,
    cancel: Option<&AtomicBool>,
    progress: Option<&dyn Fn(u64, u64)>,
) -> Result<Option<(PathBuf, u64, Vec<Candidate>)>, String> {
    let root_meta =
        fs::symlink_metadata(root).map_err(|_| format!("cannot read root: {}", root.display()))?;
    if root_meta.file_type().is_symlink() || !root_meta.file_type().is_dir() {
        return Err(format!(
            "root is not a regular directory: {}",
            root.display()
        ));
    }
    let canon_root =
        fs::canonicalize(root).map_err(|_| format!("cannot resolve root: {}", root.display()))?;
    let root_dev = root_meta.dev();

    let mut stack = if opts.subdirs.is_empty() {
        vec![canon_root.clone()]
    } else {
        let mut seen_dirs = HashSet::new();
        let mut validated = Vec::with_capacity(opts.subdirs.len());
        for sub in &opts.subdirs {
            let dir = validate_subdir(root, &canon_root, root_dev, sub, opts.ask_system)?;
            if seen_dirs.insert(dir.clone()) {
                validated.push(dir);
            }
        }
        validated
    };

    let canon_excludes: Vec<PathBuf> = opts
        .exclude
        .iter()
        .filter_map(|p| fs::canonicalize(p).ok())
        .collect();
    let is_excluded = |path: &Path| canon_excludes.iter().any(|ex| path.starts_with(ex));

    let mut files_scanned = 0u64;
    let mut bytes_scanned = 0u64;
    let mut candidates = Vec::new();
    let mut visited_dirs = HashSet::new();

    while let Some(dir) = stack.pop() {
        if is_cancelled(cancel) {
            return Ok(None);
        }
        if is_excluded(&dir) {
            continue;
        }
        let Ok(dir_meta) = fs::symlink_metadata(&dir) else {
            continue;
        };
        if dir_meta.file_type().is_symlink()
            || !dir_meta.file_type().is_dir()
            || dir_meta.dev() != root_dev
            || dir_meta.st_flags() & SF_DATALESS != 0
            || !visited_dirs.insert((dir_meta.dev(), dir_meta.ino()))
        {
            continue;
        }
        if dir != canon_root {
            if is_denied(&canon_root, &dir) {
                continue;
            }
            if let Some(name) = dir.file_name()
                && (is_denied_name(name) || is_package_name(name, opts.ask_system))
            {
                continue;
            }
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if is_cancelled(cancel) {
                return Ok(None);
            }
            let path = entry.path();
            if is_excluded(&path)
                || is_denied(&canon_root, &path)
                || is_denied_name(&entry.file_name())
            {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            let ft = meta.file_type();
            if ft.is_symlink() || meta.dev() != root_dev || meta.st_flags() & SF_DATALESS != 0 {
                continue;
            }
            if ft.is_dir() {
                if !is_package_name(&entry.file_name(), opts.ask_system) {
                    stack.push(path);
                }
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            files_scanned += 1;
            let bytes_alloc = meta.blocks().saturating_mul(512);
            let bytes_logical = meta.len();
            bytes_scanned = bytes_scanned.saturating_add(bytes_alloc);
            if files_scanned.is_multiple_of(256)
                && let Some(cb) = progress
            {
                cb(files_scanned, bytes_scanned);
            }
            if bytes_alloc >= min_bytes && bytes_logical >= min_bytes {
                let rel = path
                    .strip_prefix(&canon_root)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| path.to_string_lossy().into_owned());
                let nlink = meta.nlink();
                candidates.push(Candidate {
                    path,
                    rel,
                    bytes_alloc,
                    bytes_logical,
                    dev: meta.dev(),
                    ino: meta.ino(),
                    nlink,
                    has_shared_sibling: nlink > 1,
                    external_hardlink: nlink > 1,
                });
            }
        }
    }

    if let Some(cb) = progress {
        cb(files_scanned, bytes_scanned);
    }
    Ok(Some((canon_root, files_scanned, candidates)))
}

fn dedup_hardlinks(mut bucket: Vec<Candidate>, hardlinks_skipped: &mut u64) -> Vec<Candidate> {
    bucket.sort_by(|a, b| a.rel.cmp(&b.rel));
    let mut seen: HashMap<(u64, u64), (usize, u64)> = HashMap::new();
    let mut unique: Vec<Candidate> = Vec::with_capacity(bucket.len());
    for item in bucket {
        if let Some((idx, count)) = seen.get_mut(&(item.dev, item.ino)) {
            *count += 1;
            unique[*idx].has_shared_sibling = true;
            *hardlinks_skipped += 1;
        } else {
            seen.insert((item.dev, item.ino), (unique.len(), 1));
            unique.push(item);
        }
    }
    for (&(_, _), &(idx, in_scan)) in &seen {
        unique[idx].external_hardlink = unique[idx].nlink > in_scan;
    }
    unique
}

struct ExtentCluster {
    file: DuplicateFile,
    external_hardlink: bool,
}

fn dedup_clones(files: Vec<Candidate>, clones_skipped: &mut u64) -> Vec<ExtentCluster> {
    let mut seen_extents: HashMap<(u64, i64, Option<i64>), usize> = HashMap::new();
    let mut unique: Vec<ExtentCluster> = Vec::with_capacity(files.len());
    for item in files {
        let sig = physical_signature(&item);
        if let Some((first, mid)) = sig
            && let Some(&idx) = seen_extents.get(&(item.dev, first, mid))
        {
            unique[idx].file.has_shared_sibling = true;
            unique[idx].external_hardlink |= item.external_hardlink;
            *clones_skipped += 1;
            continue;
        }
        if let Some((first, mid)) = sig {
            seen_extents.insert((item.dev, first, mid), unique.len());
        }
        unique.push(ExtentCluster {
            file: DuplicateFile {
                path: item.path,
                rel: item.rel,
                bytes_alloc: item.bytes_alloc,
                bytes_logical: item.bytes_logical,
                dev: item.dev,
                ino: item.ino,
                physical_offset: sig.map(|s| s.0),
                has_shared_sibling: item.has_shared_sibling,
                external_hardlink: item.external_hardlink,
            },
            external_hardlink: item.external_hardlink,
        });
    }
    unique
}

fn group_by_digest(
    unique_inodes: Vec<Candidate>,
    clones_skipped: &mut u64,
    cancel: Option<&AtomicBool>,
    hashed: &mut u64,
    files_scanned: u64,
    progress: Option<&dyn Fn(u64, u64)>,
) -> Option<Vec<([u8; 32], Vec<ExtentCluster>)>> {
    let mut by_prefix: BTreeMap<[u8; 32], Vec<Candidate>> = BTreeMap::new();
    for item in unique_inodes {
        if is_cancelled(cancel) {
            return None;
        }
        match sha256_regular(&item.path, item.dev, item.ino, Some(PREFIX_BYTES), cancel) {
            Ok(Some(prefix)) => {
                *hashed = hashed.saturating_add(1);
                if (*hashed).is_multiple_of(32)
                    && let Some(cb) = progress
                {
                    cb(files_scanned, *hashed);
                }
                by_prefix.entry(prefix).or_default().push(item);
            }
            Ok(None) => return None,
            Err(_) => {}
        }
    }

    let mut out = Vec::new();
    for (_, prefix_bucket) in by_prefix {
        if is_cancelled(cancel) {
            return None;
        }
        if prefix_bucket.len() < 2 {
            continue;
        }
        let mut by_full: BTreeMap<[u8; 32], Vec<Candidate>> = BTreeMap::new();
        for item in prefix_bucket {
            if is_cancelled(cancel) {
                return None;
            }
            match sha256_regular(&item.path, item.dev, item.ino, None, cancel) {
                Ok(Some(full)) => {
                    *hashed = hashed.saturating_add(1);
                    if let Some(cb) = progress {
                        cb(files_scanned, *hashed);
                    }
                    by_full.entry(full).or_default().push(item);
                }
                Ok(None) => return None,
                Err(_) => {}
            }
        }
        for (digest, verified) in by_full {
            if is_cancelled(cancel) {
                return None;
            }
            if verified.len() < 2 {
                continue;
            }
            // Check APFS clones only after full-digest match so diverged clones stay visible.
            let mut distinct = dedup_clones(verified, clones_skipped);
            if distinct.len() < 2 {
                continue;
            }
            distinct.sort_by(|a, b| a.file.rel.cmp(&b.file.rel));
            out.push((digest, distinct));
        }
    }
    Some(out)
}

/// Scans `root` for duplicate regular files with distinct physical disk storage, failing on invalid
/// roots or subdirectories.
pub fn scan_checked(root: &Path, opts: &DuplicateOpts) -> Result<DuplicateScan, String> {
    scan_with_progress(root, opts, None, None)
        .map(|opt| opt.expect("uncancelled duplicate scan always returns Some"))
}

/// Like [`scan_checked`], with cooperative cancellation and progress callbacks (`files`, `bytes`).
/// Returns `Ok(None)` when cancelled.
pub fn scan_with_progress(
    root: &Path,
    opts: &DuplicateOpts,
    cancel: Option<&AtomicBool>,
    progress: Option<&dyn Fn(u64, u64)>,
) -> Result<Option<DuplicateScan>, String> {
    let min_bytes = opts.min_bytes.max(1);
    let Some((canon_root, files_scanned, candidates)) =
        collect_candidates(root, opts, min_bytes, cancel, progress)?
    else {
        return Ok(None);
    };

    let mut by_size: BTreeMap<u64, Vec<Candidate>> = BTreeMap::new();
    for candidate in candidates {
        by_size
            .entry(candidate.bytes_logical)
            .or_default()
            .push(candidate);
    }

    let mut hardlinks_skipped = 0u64;
    let mut clones_skipped = 0u64;
    let mut hashed = 0u64;
    let mut groups = Vec::new();

    for (bytes_logical, bucket) in by_size {
        if is_cancelled(cancel) {
            return Ok(None);
        }
        if bucket.len() < 2 {
            continue;
        }
        let unique_inodes = dedup_hardlinks(bucket, &mut hardlinks_skipped);
        if unique_inodes.len() < 2 {
            continue;
        }
        let Some(digests) = group_by_digest(
            unique_inodes,
            &mut clones_skipped,
            cancel,
            &mut hashed,
            files_scanned,
            progress,
        ) else {
            return Ok(None);
        };
        for (digest, clusters) in digests {
            let max_alloc = clusters
                .iter()
                .map(|c| c.file.bytes_alloc)
                .max()
                .unwrap_or(0);
            let any_external = clusters.iter().any(|c| c.external_hardlink);
            let internal_alloc: u64 = clusters
                .iter()
                .filter(|c| !c.external_hardlink)
                .map(|c| c.file.bytes_alloc)
                .fold(0u64, u64::saturating_add);
            let internal_max = clusters
                .iter()
                .filter(|c| !c.external_hardlink)
                .map(|c| c.file.bytes_alloc)
                .max()
                .unwrap_or(0);
            let reclaimable = if any_external {
                internal_alloc
            } else {
                internal_alloc.saturating_sub(internal_max)
            };
            let files = clusters.into_iter().map(|c| c.file).collect();
            groups.push(DuplicateGroup {
                sha256: hex_lower(&digest),
                bytes_logical,
                bytes_alloc: max_alloc,
                reclaimable_bytes: reclaimable,
                files,
            });
        }
    }

    groups.sort_by(|a, b| {
        b.reclaimable_bytes
            .cmp(&a.reclaimable_bytes)
            .then_with(|| a.sha256.cmp(&b.sha256))
    });
    let reclaimable_bytes = groups
        .iter()
        .map(|g| g.reclaimable_bytes)
        .fold(0u64, u64::saturating_add);

    Ok(Some(DuplicateScan {
        root: canon_root,
        min_bytes,
        files_scanned,
        clones_skipped,
        hardlinks_skipped,
        reclaimable_bytes,
        groups,
    }))
}

#[cfg(test)]
mod tests {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    use super::*;

    unsafe extern "C" {
        fn clonefile(src: *const libc::c_char, dst: *const libc::c_char, flags: u32)
        -> libc::c_int;
    }

    fn sha256_slice(data: &[u8]) -> [u8; 32] {
        let mut ctx = CcSha256Ctx::default();
        let len = u32::try_from(data.len()).unwrap();
        unsafe {
            CC_SHA256_Init(&mut ctx);
            CC_SHA256_Update(&mut ctx, data.as_ptr().cast(), len);
        }
        let mut out = [0u8; 32];
        unsafe {
            CC_SHA256_Final(out.as_mut_ptr(), &mut ctx);
        }
        out
    }

    #[test]
    fn sha256_matches_nist_abc_vector() {
        assert_eq!(
            hex_lower(&sha256_slice(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn finds_true_duplicates_and_ignores_unique_and_small_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        let payload_a = vec![0x41u8; 32_768];
        let mut payload_b = vec![0x42u8; 32_768];
        payload_b[30_000] = 0x99;
        let payload_b_other = vec![0x42u8; 32_768];

        fs::write(root.join("a1.bin"), &payload_a).unwrap();
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub/a2.bin"), &payload_a).unwrap();
        fs::write(root.join("b1.bin"), &payload_b).unwrap();
        fs::write(root.join("b2.bin"), &payload_b_other).unwrap();
        fs::write(root.join("tiny1.bin"), vec![1u8; 512]).unwrap();
        fs::write(root.join("tiny2.bin"), vec![1u8; 512]).unwrap();
        fs::write(root.join("empty1.bin"), b"").unwrap();
        fs::write(root.join("empty2.bin"), b"").unwrap();

        let result = scan_checked(
            root,
            &DuplicateOpts {
                min_bytes: 0,
                ..Default::default()
            },
        )
        .unwrap();
        let large = scan_checked(
            root,
            &DuplicateOpts {
                min_bytes: 16_384,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(result.groups.iter().all(|g| g.bytes_logical > 0));
        assert_eq!(large.groups.len(), 1);
        assert_eq!(large.groups[0].files.len(), 2);
        assert_eq!(
            large.groups[0]
                .files
                .iter()
                .map(|f| f.rel.as_str())
                .collect::<Vec<_>>(),
            ["a1.bin", "sub/a2.bin"]
        );
        assert_eq!(large.groups[0].sha256, hex_lower(&sha256_slice(&payload_a)));
        assert!(large.reclaimable_bytes >= 32_768);
    }

    #[test]
    fn skips_hardlinks_as_zero_reclaimable_and_tracks_shared_siblings() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let original = root.join("orig.bin");
        let linked = root.join("link.bin");
        fs::write(&original, vec![0x33u8; 32_768]).unwrap();
        fs::hard_link(&original, &linked).unwrap();

        let only_links = scan_checked(
            root,
            &DuplicateOpts {
                min_bytes: 16_384,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(only_links.groups.is_empty());
        assert_eq!(only_links.hardlinks_skipped, 1);
        assert_eq!(only_links.reclaimable_bytes, 0);

        let distinct = root.join("z_distinct.bin");
        fs::write(&distinct, vec![0x33u8; 32_768]).unwrap();
        let mixed = scan_checked(
            root,
            &DuplicateOpts {
                min_bytes: 16_384,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(mixed.groups.len(), 1);
        let group = &mixed.groups[0];
        assert_eq!(group.files.len(), 2);
        assert!(group.files[0].has_shared_sibling);
        assert!(!group.files[1].has_shared_sibling);
        assert_eq!(group.reclaimable_bytes, group.files[1].bytes_alloc);
    }

    #[test]
    fn skips_apfs_clones_and_counts_distinct_clone_clusters_as_reclaimable() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let payload = vec![0x77u8; 65_536];
        let src_a = root.join("a.bin");
        let dst_a = root.join("a_clone.bin");
        fs::write(&src_a, &payload).unwrap();

        let clone = |from: &Path, to: &Path| -> Option<()> {
            let c_src = CString::new(from.as_os_str().as_bytes()).unwrap();
            let c_dst = CString::new(to.as_os_str().as_bytes()).unwrap();
            let rc = unsafe { clonefile(c_src.as_ptr(), c_dst.as_ptr(), 0) };
            if rc != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ENOTSUP) {
                return None;
            }
            assert_eq!(rc, 0, "clonefile failed on temp dir");
            Some(())
        };
        if clone(&src_a, &dst_a).is_none() {
            return;
        }

        let single_cluster = scan_checked(
            root,
            &DuplicateOpts {
                min_bytes: 16_384,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(single_cluster.groups.is_empty());
        assert_eq!(single_cluster.clones_skipped, 1);
        assert_eq!(single_cluster.reclaimable_bytes, 0);

        let src_b = root.join("b.bin");
        let dst_b = root.join("b_clone.bin");
        fs::write(&src_b, &payload).unwrap();
        clone(&src_b, &dst_b).unwrap();

        let two_clusters = scan_checked(
            root,
            &DuplicateOpts {
                min_bytes: 16_384,
                subdirs: vec![PathBuf::from(".")],
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(two_clusters.groups.len(), 1);
        assert_eq!(two_clusters.clones_skipped, 2);
        assert_eq!(
            two_clusters.groups[0].reclaimable_bytes,
            two_clusters.groups[0].bytes_alloc
        );
    }

    #[test]
    fn rejects_parent_traversal_and_intermediate_symlink_to_denied_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join(".ssh/sub")).unwrap();
        fs::create_dir_all(root.join("Docs")).unwrap();
        symlink(root.join(".ssh"), root.join("Docs/link")).unwrap();
        fs::create_dir_all(root.join("App.app/Contents")).unwrap();

        for bad in ["..", "does-not-exist", "Docs/link/sub", "App.app/Contents"] {
            let res = scan_checked(
                root,
                &DuplicateOpts {
                    min_bytes: 1,
                    subdirs: vec![PathBuf::from(bad)],
                    ..Default::default()
                },
            );
            assert!(res.is_err(), "expected rejection for {bad}");
        }
    }

    #[test]
    fn respects_denylist_symlinks_and_packages() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let payload = vec![0x5Au8; 32_768];

        fs::write(root.join("keep.bin"), &payload).unwrap();
        fs::create_dir_all(root.join(".ssh")).unwrap();
        fs::write(root.join(".ssh/denied.bin"), &payload).unwrap();
        fs::create_dir_all(root.join("App.app/Contents")).unwrap();
        fs::write(root.join("App.app/Contents/pkg.bin"), &payload).unwrap();
        symlink(root.join("keep.bin"), root.join("sym.bin")).unwrap();

        let result = scan_checked(
            root,
            &DuplicateOpts {
                min_bytes: 16_384,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(result.groups.is_empty());
        assert_eq!(result.files_scanned, 1);
    }

    #[test]
    fn scan_with_progress_stops_when_cancelled() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let payload = vec![0x77u8; 32_768];
        fs::write(root.join("a.bin"), &payload).unwrap();
        fs::write(root.join("b.bin"), &payload).unwrap();

        let cancel = AtomicBool::new(true);
        let res = scan_with_progress(
            root,
            &DuplicateOpts {
                min_bytes: 16_384,
                ..Default::default()
            },
            Some(&cancel),
            None,
        )
        .unwrap();
        assert!(res.is_none());
    }
}
