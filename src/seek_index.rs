use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{Result, UnzippyError};

pub const SEEK_INDEX_MAGIC: [u8; 8] = *b"UZPX0001";
pub const MAX_SIDECAR_BYTES: usize = 128 * 1024 * 1024;
pub const MAX_ENTRIES: usize = 64;
pub const MAX_SPLITS_PER_ENTRY: usize = 4096;
pub const MAX_ENTRY_NAME_BYTES: usize = 4096;
pub const MAX_TAIL_BYTES: usize = 32 * 1024;

static SIDECAR_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Explicit 4-state result of inspecting an optional `--seek-index` path.
/// Only `Missing` and `Loaded` may be written or updated; `BudgetSkipped` and
/// `Unrecognized` must always be preserved byte-for-byte on disk.
#[derive(Debug)]
pub enum SeekIndexLoadState {
    Missing,
    Loaded {
        store: SeekIndexStore,
        live_bytes: usize,
    },
    BudgetSkipped {
        file_bytes: u64,
    },
    Unrecognized {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryKey {
    pub data_offset: u64,
    pub comp_size: u64,
    pub uncomp_size: u64,
    pub crc32: u32,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeekSplit {
    pub start_bit: u64,
    pub tail: Vec<u8>,
}

/// Verified interior DEFLATE split boundaries and 32 KiB sliding-window tails for one entry.
/// When loaded from disk, ALL fields are strictly untrusted speculation hints until every
/// chunk boundary and every dictionary byte is proven against independently decoded predecessors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntrySeekHints {
    pub key: EntryKey,
    pub splits: Vec<SeekSplit>,
}

#[derive(Debug, Default, Clone)]
pub struct SeekIndexStore {
    pub entries: Vec<EntrySeekHints>,
}

impl SeekIndexStore {
    pub fn find(&self, key: &EntryKey) -> Option<&EntrySeekHints> {
        self.entries.iter().find(|e| &e.key == key)
    }

    /// Lightweight pre-LFH check used only for scheduling grants; exact lookup in
    /// `process_entry` always checks full `EntryKey` including verified `data_offset`.
    pub fn has_candidate(&self, comp_size: u64, uncomp_size: u64, crc32: u32, name: &str) -> bool {
        self.entries.iter().any(|e| {
            !e.splits.is_empty()
                && e.key.comp_size == comp_size
                && e.key.uncomp_size == uncomp_size
                && e.key.crc32 == crc32
                && e.key.name == name
        })
    }

    pub fn upsert(&mut self, entry: EntrySeekHints) {
        if let Some(slot) = self.entries.iter_mut().find(|e| e.key == entry.key) {
            *slot = entry;
        } else if self.entries.len() < MAX_ENTRIES {
            self.entries.push(entry);
        }
    }

    pub fn remove(&mut self, key: &EntryKey) -> bool {
        let before = self.entries.len();
        self.entries.retain(|e| &e.key != key);
        self.entries.len() != before
    }

    /// Exact encoded byte length of this store in `UZPX0001` format.
    pub fn encoded_size(&self) -> usize {
        let mut total = 16usize; // 8-byte magic + entry_count + flags
        for entry in self.entries.iter().take(MAX_ENTRIES) {
            total = total.saturating_add(36 + entry.key.name.len());
            for sp in entry.splits.iter().take(MAX_SPLITS_PER_ENTRY) {
                total = total.saturating_add(10 + sp.tail.len());
            }
        }
        total
    }

    /// Conservative live heap memory retained by this decoded store.
    pub fn live_memory_bytes(&self) -> usize {
        let mut total = std::mem::size_of::<Self>()
            + self.entries.capacity().saturating_mul(std::mem::size_of::<EntrySeekHints>());
        for entry in &self.entries {
            total = total
                .saturating_add(entry.key.name.capacity())
                .saturating_add(
                    entry
                        .splits
                        .capacity()
                        .saturating_mul(std::mem::size_of::<SeekSplit>()),
                );
            for sp in &entry.splits {
                total = total.saturating_add(sp.tail.capacity());
            }
        }
        total
    }

    /// Thin a split list in place by keeping every second split (preserving ascending `start_bit`).
    pub fn thin_splits_halve(splits: &mut Vec<SeekSplit>) {
        if splits.len() <= 1 {
            splits.clear();
            return;
        }
        let mut write_idx = 0usize;
        for read_idx in (0..splits.len()).step_by(2) {
            if write_idx != read_idx {
                splits.swap(write_idx, read_idx);
            }
            write_idx += 1;
        }
        splits.truncate(write_idx);
        splits.shrink_to_fit();
    }

    /// Best-effort thinning so the encoded representation fits within
    /// `max_encoded_bytes.min(MAX_SIDECAR_BYTES)`. Returns `true` if the store fits.
    pub fn fit_within_limits(&mut self, max_encoded_bytes: usize) -> bool {
        let cap = max_encoded_bytes.min(MAX_SIDECAR_BYTES);
        if cap < 16 {
            return false;
        }
        if self.entries.len() > MAX_ENTRIES {
            self.entries.truncate(MAX_ENTRIES);
        }
        for entry in &mut self.entries {
            if entry.splits.len() > MAX_SPLITS_PER_ENTRY {
                while entry.splits.len() > MAX_SPLITS_PER_ENTRY {
                    Self::thin_splits_halve(&mut entry.splits);
                }
            }
        }
        while self.encoded_size() > cap {
            let Some((best_idx, best_len)) = self
                .entries
                .iter()
                .enumerate()
                .map(|(i, e)| (i, e.splits.len()))
                .max_by_key(|&(_, len)| len)
            else {
                return false;
            };
            if best_len <= 1 {
                // Drop empty/single-split entries if even minimal entries exceed budget.
                self.entries.remove(best_idx);
                if self.entries.is_empty() {
                    return self.encoded_size() <= cap;
                }
            } else {
                Self::thin_splits_halve(&mut self.entries[best_idx].splits);
            }
        }
        self.entries.retain(|e| !e.splits.is_empty());
        self.encoded_size() <= cap
    }

    /// Bounded 4-state loader for an untrusted sidecar file.
    /// Enforces `max_budget_bytes` (covering raw parse buffer + decoded store concurrently)
    /// and never classifies non-sidecar or unreadable files as `Missing`.
    pub fn load_untrusted_bounded(path: &Path, max_budget_bytes: usize) -> SeekIndexLoadState {
        let meta = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => return SeekIndexLoadState::Missing,
            Err(e) => {
                return SeekIndexLoadState::Unrecognized {
                    reason: format!("cannot stat seek-index: {e}"),
                };
            }
        };
        if !meta.file_type().is_file() {
            return SeekIndexLoadState::Unrecognized {
                reason: "target is not a regular file".to_owned(),
            };
        }
        let mut file = match open_readonly_nofollow(path) {
            Ok(f) => f,
            Err(e) => {
                return SeekIndexLoadState::Unrecognized {
                    reason: format!("cannot open seek-index: {e}"),
                };
            }
        };
        let mut magic = [0u8; 8];
        let mut read_magic = 0usize;
        while read_magic < magic.len() {
            match file.read(&mut magic[read_magic..]) {
                Ok(0) => break,
                Ok(n) => read_magic += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => {
                    return SeekIndexLoadState::Unrecognized {
                        reason: format!("cannot read seek-index header: {e}"),
                    };
                }
            }
        }
        if read_magic < 8 || magic != SEEK_INDEX_MAGIC {
            return SeekIndexLoadState::Unrecognized {
                reason: "existing file does not start with UZPX0001 magic".to_owned(),
            };
        }
        let file_len = meta.len();
        if file_len > MAX_SIDECAR_BYTES as u64 {
            return SeekIndexLoadState::Unrecognized {
                reason: format!("existing sidecar exceeds {MAX_SIDECAR_BYTES}-byte format limit"),
            };
        }
        // Parsing holds both raw `buf` and decoded `SeekIndexStore` concurrently.
        let est_parse_peak = (file_len as usize).saturating_mul(2).saturating_add(4096);
        if est_parse_peak > max_budget_bytes {
            return SeekIndexLoadState::BudgetSkipped {
                file_bytes: file_len,
            };
        }
        let mut buf = Vec::new();
        let cap_hint = (file_len as usize).min(MAX_SIDECAR_BYTES);
        buf.reserve_exact(cap_hint);
        buf.extend_from_slice(&magic);
        let rem_limit = (MAX_SIDECAR_BYTES + 1).saturating_sub(8) as u64;
        if file.take(rem_limit).read_to_end(&mut buf).is_err() {
            return SeekIndexLoadState::Unrecognized {
                reason: "failed reading seek-index payload".to_owned(),
            };
        }
        if buf.len() > MAX_SIDECAR_BYTES {
            return SeekIndexLoadState::Unrecognized {
                reason: format!("existing sidecar exceeds {MAX_SIDECAR_BYTES}-byte format limit"),
            };
        }
        if buf.len().saturating_mul(2) > max_budget_bytes {
            return SeekIndexLoadState::BudgetSkipped {
                file_bytes: buf.len() as u64,
            };
        }
        let Some(store) = Self::decode_bytes(&buf) else {
            return SeekIndexLoadState::Unrecognized {
                reason: "corrupt or unsupported UZPX0001 payload".to_owned(),
            };
        };
        let live_bytes = store.live_memory_bytes();
        if live_bytes > max_budget_bytes {
            return SeekIndexLoadState::BudgetSkipped {
                file_bytes: buf.len() as u64,
            };
        }
        SeekIndexLoadState::Loaded { store, live_bytes }
    }

    /// Best-effort bounded parser for an untrusted sidecar file.
    /// Any missing file, symlink, oversize file, or malformed payload returns an empty store.
    pub fn load_untrusted(path: &Path) -> Self {
        match Self::load_untrusted_bounded(path, usize::MAX) {
            SeekIndexLoadState::Loaded { store, .. } => store,
            _ => Self::default(),
        }
    }

    pub fn decode_bytes(buf: &[u8]) -> Option<Self> {
        let mut cur = 0usize;
        if buf.len() < 16 || buf[0..8] != SEEK_INDEX_MAGIC {
            return None;
        }
        cur += 8;
        let entry_count = read_u32(buf, &mut cur)? as usize;
        let flags = read_u32(buf, &mut cur)?;
        if flags != 0 || entry_count > MAX_ENTRIES {
            return None;
        }

        let mut entries = Vec::with_capacity(entry_count);
        for _ in 0..entry_count {
            let data_offset = read_u64(buf, &mut cur)?;
            let comp_size = read_u64(buf, &mut cur)?;
            let uncomp_size = read_u64(buf, &mut cur)?;
            let crc32 = read_u32(buf, &mut cur)?;
            let name_len = read_u32(buf, &mut cur)? as usize;
            let split_count = read_u32(buf, &mut cur)? as usize;
            if name_len > MAX_ENTRY_NAME_BYTES || split_count > MAX_SPLITS_PER_ENTRY {
                return None;
            }
            let name_bytes = read_slice(buf, &mut cur, name_len)?;
            let name = std::str::from_utf8(name_bytes).ok()?.to_owned();
            let total_comp_bits = comp_size.checked_mul(8)?;

            let mut splits = Vec::with_capacity(split_count);
            let mut prev_bit = 0u64;
            for _ in 0..split_count {
                let start_bit = read_u64(buf, &mut cur)?;
                let tail_len = read_u16(buf, &mut cur)? as usize;
                if start_bit <= prev_bit || start_bit >= total_comp_bits || tail_len > MAX_TAIL_BYTES
                {
                    return None;
                }
                let tail = read_slice(buf, &mut cur, tail_len)?.to_vec();
                prev_bit = start_bit;
                splits.push(SeekSplit { start_bit, tail });
            }

            entries.push(EntrySeekHints {
                key: EntryKey {
                    data_offset,
                    comp_size,
                    uncomp_size,
                    crc32,
                    name,
                },
                splits,
            });
        }

        if cur != buf.len() {
            return None;
        }
        Some(Self { entries })
    }

    pub fn encode_bytes(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        out.extend_from_slice(&SEEK_INDEX_MAGIC);
        let count = self.entries.len().min(MAX_ENTRIES);
        out.extend_from_slice(&(count as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());

        for entry in self.entries.iter().take(count) {
            let name_bytes = entry.key.name.as_bytes();
            if name_bytes.len() > MAX_ENTRY_NAME_BYTES {
                return Err(UnzippyError::runtime("seek-index entry name exceeds limit"));
            }
            let split_count = entry.splits.len().min(MAX_SPLITS_PER_ENTRY);
            out.extend_from_slice(&entry.key.data_offset.to_le_bytes());
            out.extend_from_slice(&entry.key.comp_size.to_le_bytes());
            out.extend_from_slice(&entry.key.uncomp_size.to_le_bytes());
            out.extend_from_slice(&entry.key.crc32.to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u32).to_le_bytes());
            out.extend_from_slice(&(split_count as u32).to_le_bytes());
            out.extend_from_slice(name_bytes);
            for sp in entry.splits.iter().take(split_count) {
                if sp.tail.len() > MAX_TAIL_BYTES {
                    return Err(UnzippyError::runtime("seek-index tail exceeds 32 KiB"));
                }
                out.extend_from_slice(&sp.start_bit.to_le_bytes());
                out.extend_from_slice(&(sp.tail.len() as u16).to_le_bytes());
                out.extend_from_slice(&sp.tail);
            }
            if out.len() > MAX_SIDECAR_BYTES {
                return Err(UnzippyError::runtime(format!(
                    "seek-index exceeds maximum size ({MAX_SIDECAR_BYTES} bytes)"
                )));
            }
        }
        Ok(out)
    }

    /// Write the sidecar atomically via an owner-only sibling temp file (`0600` on Unix),
    /// refusing to overwrite symlinks, directories, or any existing file that does not
    /// start with the `UZPX0001` magic (re-checked immediately before atomic replace).
    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        verify_target_safe_to_replace(path)?;
        let encoded = self.encode_bytes()?;
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let pid = std::process::id();
        let (tmp_path, mut tmp_file) = loop {
            let seq = SIDECAR_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = parent.join(format!(".unzippy-idx.{pid}.{seq}.tmp"));
            match open_temp_owner_only(&candidate) {
                Ok(f) => break (candidate, f),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(UnzippyError::runtime(format!(
                        "cannot create temporary seek-index '{}': {e}",
                        candidate.display()
                    )));
                }
            }
        };

        struct TempCleanup(Option<PathBuf>);
        impl Drop for TempCleanup {
            fn drop(&mut self) {
                if let Some(p) = self.0.take() {
                    let _ = fs::remove_file(p);
                }
            }
        }
        let mut cleanup = TempCleanup(Some(tmp_path.clone()));

        tmp_file
            .write_all(&encoded)
            .and_then(|()| tmp_file.flush())
            .map_err(|e| {
                UnzippyError::runtime(format!(
                    "failed writing seek-index '{}': {e}",
                    path.display()
                ))
            })?;
        drop(tmp_file);

        // Re-check destination immediately before atomic replace (O40 + O46):
        // refuses non-regular files AND any file created mid-run without `UZPX0001` magic.
        verify_target_safe_to_replace(path)?;
        replace_file_atomic(&tmp_path, path)?;
        cleanup.0 = None;
        Ok(())
    }
}

fn verify_target_safe_to_replace(path: &Path) -> Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(UnzippyError::runtime(format!(
                "cannot stat seek-index target '{}': {e}",
                path.display()
            )));
        }
    };
    if !meta.file_type().is_file() {
        return Err(UnzippyError::runtime(format!(
            "refusing to overwrite non-regular seek-index target '{}'",
            path.display()
        )));
    }
    let mut f = open_readonly_nofollow(path).map_err(|e| {
        UnzippyError::runtime(format!(
            "refusing to overwrite unreadable seek-index target '{}': {e}",
            path.display()
        ))
    })?;
    let mut magic = [0u8; 8];
    let mut got = 0usize;
    while got < magic.len() {
        match f.read(&mut magic[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(UnzippyError::runtime(format!(
                    "refusing to overwrite seek-index target '{}': {e}",
                    path.display()
                )));
            }
        }
    }
    if got < 8 || magic != SEEK_INDEX_MAGIC {
        return Err(UnzippyError::runtime(format!(
            "refusing to overwrite non-sidecar file '{}' (missing UZPX0001 magic)",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(unix)]
fn open_readonly_nofollow(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

#[cfg(windows)]
fn open_readonly_nofollow(path: &Path) -> std::io::Result<fs::File> {
    OpenOptions::new().read(true).open(path)
}

#[cfg(unix)]
fn open_temp_owner_only(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

#[cfg(windows)]
fn open_temp_owner_only(path: &Path) -> std::io::Result<fs::File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

#[cfg(unix)]
fn replace_file_atomic(tmp: &Path, dst: &Path) -> Result<()> {
    fs::rename(tmp, dst).map_err(|e| {
        UnzippyError::runtime(format!(
            "failed publishing seek-index '{}': {e}",
            dst.display()
        ))
    })
}

#[cfg(windows)]
fn replace_file_atomic(tmp: &Path, dst: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MoveFileExW};

    let tmp_w: Vec<u16> = tmp.as_os_str().encode_wide().chain(Some(0)).collect();
    let dst_w: Vec<u16> = dst.as_os_str().encode_wide().chain(Some(0)).collect();
    let ok = unsafe { MoveFileExW(tmp_w.as_ptr(), dst_w.as_ptr(), MOVEFILE_REPLACE_EXISTING) };
    if ok == 0 {
        return Err(UnzippyError::runtime(format!(
            "failed publishing seek-index '{}': {}",
            dst.display(),
            std::io::Error::last_os_error()
        )));
    }
    Ok(())
}

fn read_u16(buf: &[u8], cur: &mut usize) -> Option<u16> {
    let s = read_slice(buf, cur, 2)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

fn read_u32(buf: &[u8], cur: &mut usize) -> Option<u32> {
    let s = read_slice(buf, cur, 4)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_u64(buf: &[u8], cur: &mut usize) -> Option<u64> {
    let s = read_slice(buf, cur, 8)?;
    Some(u64::from_le_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

fn read_slice<'a>(buf: &'a [u8], cur: &mut usize, len: usize) -> Option<&'a [u8]> {
    let end = cur.checked_add(len)?;
    let slice = buf.get(*cur..end)?;
    *cur = end;
    Some(slice)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seek_index_encode_decode_and_malformed_rejection() {
        let mut store = SeekIndexStore::default();
        store.upsert(EntrySeekHints {
            key: EntryKey {
                data_offset: 64,
                comp_size: 1024 * 1024,
                uncomp_size: 4 * 1024 * 1024,
                crc32: 0xDEAD_BEEF,
                name: "big.bin".to_owned(),
            },
            splits: vec![
                SeekSplit {
                    start_bit: 100_000,
                    tail: vec![0xAA; 128],
                },
                SeekSplit {
                    start_bit: 250_000,
                    tail: vec![0x55; 32 * 1024],
                },
            ],
        });

        let bytes = store.encode_bytes().unwrap();
        let decoded = SeekIndexStore::decode_bytes(&bytes).unwrap();
        assert_eq!(decoded.entries, store.entries);

        // Truncated payload must fail cleanly.
        assert!(SeekIndexStore::decode_bytes(&bytes[..bytes.len() - 1]).is_none());
        // Trailing byte must fail cleanly.
        let mut with_extra = bytes.clone();
        with_extra.push(0);
        assert!(SeekIndexStore::decode_bytes(&with_extra).is_none());
        // Bad magic must fail cleanly.
        let mut bad_magic = bytes;
        bad_magic[0] = b'X';
        assert!(SeekIndexStore::decode_bytes(&bad_magic).is_none());
    }

    #[test]
    fn seek_index_4096_split_boundary_thins_cleanly_within_max_sidecar_bytes() {
        let mut splits = Vec::with_capacity(MAX_SPLITS_PER_ENTRY);
        for i in 0..MAX_SPLITS_PER_ENTRY {
            splits.push(SeekSplit {
                start_bit: ((i as u64) + 1) * 100_000,
                tail: vec![(i & 0xFF) as u8; MAX_TAIL_BYTES],
            });
        }
        let mut store = SeekIndexStore::default();
        store.upsert(EntrySeekHints {
            key: EntryKey {
                data_offset: 64,
                comp_size: 600_000_000,
                uncomp_size: 20_000_000_000,
                crc32: 0x1234_5678,
                name: "huge_19g.bin".to_owned(),
            },
            splits,
        });
        assert!(
            store.encoded_size() > MAX_SIDECAR_BYTES,
            "4096 full 32 KiB splits must exceed MAX_SIDECAR_BYTES before thinning"
        );
        assert!(store.fit_within_limits(MAX_SIDECAR_BYTES));
        assert!(store.encoded_size() <= MAX_SIDECAR_BYTES);
        assert_eq!(store.entries[0].splits.len(), MAX_SPLITS_PER_ENTRY / 2);
        let encoded = store.encode_bytes().unwrap();
        assert!(encoded.len() <= MAX_SIDECAR_BYTES);
        let decoded = SeekIndexStore::decode_bytes(&encoded).unwrap();
        assert_eq!(decoded.entries[0].splits.len(), MAX_SPLITS_PER_ENTRY / 2);
    }

    #[test]
    fn seek_index_load_states_and_non_destructive_save() {
        let td = std::env::temp_dir().join(format!(
            "unzippy_seek_states_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&td);
        fs::create_dir_all(&td).unwrap();

        // Missing
        let missing = td.join("missing.uzpx");
        assert!(matches!(
            SeekIndexStore::load_untrusted_bounded(&missing, 1024 * 1024),
            SeekIndexLoadState::Missing
        ));

        // Unrecognized: plain text, empty, newer version magic, truncated UZPX0001
        for (name, bytes) in [
            ("notes.txt", b"important notes".as_slice()),
            ("empty.dat", b"".as_slice()),
            ("v2.uzpx", b"UZPX0002\x00\x00\x00\x00\x00\x00\x00\x00".as_slice()),
            ("trunc.uzpx", b"UZPX0001\x01\x00\x00".as_slice()),
        ] {
            let p = td.join(name);
            fs::write(&p, bytes).unwrap();
            assert!(
                matches!(
                    SeekIndexStore::load_untrusted_bounded(&p, 1024 * 1024),
                    SeekIndexLoadState::Unrecognized { .. }
                ),
                "expected Unrecognized for {name}"
            );
            // Save must refuse to overwrite non-UZPX0001 files (and preserve byte-for-byte).
            if !bytes.starts_with(&SEEK_INDEX_MAGIC) {
                let st = SeekIndexStore::default();
                assert!(st.save_atomic(&p).is_err());
                assert_eq!(fs::read(&p).unwrap(), bytes);
            }
        }

        // Valid UZPX0001 -> Loaded under sufficient budget, BudgetSkipped under tiny budget
        let valid_p = td.join("valid.uzpx");
        let mut store = SeekIndexStore::default();
        store.upsert(EntrySeekHints {
            key: EntryKey {
                data_offset: 64,
                comp_size: 200_000,
                uncomp_size: 1_000_000,
                crc32: 0xAA,
                name: "x.bin".to_owned(),
            },
            splits: vec![SeekSplit {
                start_bit: 1024,
                tail: vec![0x42; 32 * 1024],
            }],
        });
        store.save_atomic(&valid_p).unwrap();
        assert!(matches!(
            SeekIndexStore::load_untrusted_bounded(&valid_p, 1024 * 1024),
            SeekIndexLoadState::Loaded { .. }
        ));
        assert!(matches!(
            SeekIndexStore::load_untrusted_bounded(&valid_p, 1024),
            SeekIndexLoadState::BudgetSkipped { .. }
        ));

        let _ = fs::remove_dir_all(&td);
    }
}
