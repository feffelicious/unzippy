use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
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

    /// Best-effort bounded parser for an untrusted sidecar file.
    /// Any missing file, symlink, oversize file, or malformed payload returns an empty store.
    pub fn load_untrusted(path: &Path) -> Self {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return Self::default();
        };
        if !meta.file_type().is_file() || meta.len() > MAX_SIDECAR_BYTES as u64 {
            return Self::default();
        }
        let Ok(file) = fs::File::open(path) else {
            return Self::default();
        };
        let mut buf = Vec::with_capacity((meta.len() as usize).min(MAX_SIDECAR_BYTES));
        if file
            .take((MAX_SIDECAR_BYTES + 1) as u64)
            .read_to_end(&mut buf)
            .is_err()
        {
            return Self::default();
        }
        if buf.len() > MAX_SIDECAR_BYTES {
            return Self::default();
        }
        Self::decode_bytes(&buf).unwrap_or_default()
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
    /// refusing to overwrite symlinks or directories.
    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        if let Ok(meta) = fs::symlink_metadata(path)
            && !meta.file_type().is_file()
        {
            return Err(UnzippyError::runtime(format!(
                "refusing to overwrite non-regular seek-index target '{}'",
                path.display()
            )));
        }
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

        // Re-check destination immediately before atomic replace.
        if let Ok(meta) = fs::symlink_metadata(path)
            && !meta.file_type().is_file()
        {
            return Err(UnzippyError::runtime(format!(
                "refusing to overwrite non-regular seek-index target '{}'",
                path.display()
            )));
        }
        replace_file_atomic(&tmp_path, path)?;
        cleanup.0 = None;
        Ok(())
    }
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
}
