//! Decryption primitives for legacy PKWARE ZipCrypto and WinZip AES-128/192/256 (AE-1 & AE-2),
//! plus a bounded `RangeReader` over `ArchiveReader`.

use std::io::{self, Read};

use aes::cipher::{BlockEncrypt, KeyInit, generic_array::GenericArray};
use aes::{Aes128, Aes192, Aes256};
use hmac::{Hmac, Mac};
use sha1::Sha1;

use crate::error::{Result, UnzippyError};
use crate::io::ArchiveReader;

/// Per-entry encryption scheme resolved from Central Directory flags & `0x9901` extra field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Encryption {
    #[default]
    None,
    ZipCrypto,
    WinZipAes {
        version: u16,
        strength: u8,
    },
}

impl Encryption {
    #[inline]
    pub fn is_encrypted(self) -> bool {
        !matches!(self, Self::None)
    }

    /// Overhead bytes prepended/appended to the raw compressed stream.
    #[inline]
    pub fn overhead_bytes(self) -> Option<u64> {
        match self {
            Self::None => Some(0),
            Self::ZipCrypto => Some(12),
            Self::WinZipAes { strength, .. } => {
                aes_salt_len(strength).map(|salt| (salt + 2 + 10) as u64)
            }
        }
    }
}

#[inline]
pub fn aes_salt_len(strength: u8) -> Option<usize> {
    match strength {
        1 => Some(8),  // AES-128
        2 => Some(12), // AES-192
        3 => Some(16), // AES-256
        _ => None,
    }
}

#[inline]
pub fn aes_key_len(strength: u8) -> Option<usize> {
    match strength {
        1 => Some(16), // AES-128
        2 => Some(24), // AES-192
        3 => Some(32), // AES-256
        _ => None,
    }
}

#[inline]
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Bounded `std::io::Read` view over a byte range `[offset, offset + remaining)` of `ArchiveReader`.
pub struct RangeReader<'a> {
    reader: &'a ArchiveReader,
    offset: u64,
    remaining: u64,
}

impl<'a> RangeReader<'a> {
    pub fn new(reader: &'a ArchiveReader, offset: u64, len: u64) -> Self {
        Self {
            reader,
            offset,
            remaining: len,
        }
    }

    pub fn remaining(&self) -> u64 {
        self.remaining
    }
}

impl Read for RangeReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 || buf.is_empty() {
            return Ok(0);
        }
        let want = (buf.len() as u64).min(self.remaining) as usize;
        self.reader.read_exact_at(self.offset, &mut buf[..want])?;
        self.offset = self.offset.saturating_add(want as u64);
        self.remaining -= want as u64;
        Ok(want)
    }
}

const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut j = 0;
        while j < 8 {
            if (crc & 1) != 0 {
                crc = 0xEDB8_8320 ^ (crc >> 1);
            } else {
                crc >>= 1;
            }
            j += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

#[derive(Clone)]
pub struct ZipCryptoKeys {
    k0: u32,
    k1: u32,
    k2: u32,
}

impl ZipCryptoKeys {
    pub fn new(password: &[u8]) -> Self {
        let mut keys = Self {
            k0: 0x1234_5678,
            k1: 0x2345_6789,
            k2: 0x3456_7890,
        };
        for &b in password {
            keys.update(b);
        }
        keys
    }

    #[inline]
    fn crc32_byte(crc: u32, b: u8) -> u32 {
        (crc >> 8) ^ CRC32_TABLE[((crc ^ u32::from(b)) & 0xFF) as usize]
    }

    #[inline]
    fn update(&mut self, plaintext: u8) {
        self.k0 = Self::crc32_byte(self.k0, plaintext);
        self.k1 = self
            .k1
            .wrapping_add(self.k0 & 0xFF)
            .wrapping_mul(134_775_813)
            .wrapping_add(1);
        self.k2 = Self::crc32_byte(self.k2, (self.k1 >> 24) as u8);
    }

    #[inline]
    fn stream_byte(&self) -> u8 {
        let temp = (self.k2 | 2) as u16;
        ((temp.wrapping_mul(temp ^ 1)) >> 8) as u8
    }

    #[inline]
    pub fn decrypt_byte(&mut self, cipher: u8) -> u8 {
        let plain = cipher ^ self.stream_byte();
        self.update(plain);
        plain
    }

    #[inline]
    pub fn encrypt_byte(&mut self, plain: u8) -> u8 {
        let cipher = plain ^ self.stream_byte();
        self.update(plain);
        cipher
    }
}

/// Streaming PKWARE traditional ZipCrypto decryptor.
pub struct ZipCryptoReader<R> {
    inner: R,
    keys: ZipCryptoKeys,
}

impl<R: Read> ZipCryptoReader<R> {
    pub fn new(
        mut inner: R,
        password: &[u8],
        expected_check_byte: u8,
        entry_name: &str,
    ) -> Result<Self> {
        let mut hdr = [0u8; 12];
        inner.read_exact(&mut hdr).map_err(|e| {
            UnzippyError::runtime_entry(entry_name, format!("truncated ZipCrypto header: {e}"))
        })?;
        let mut keys = ZipCryptoKeys::new(password);
        for b in &mut hdr {
            *b = keys.decrypt_byte(*b);
        }
        if hdr[11] != expected_check_byte {
            return Err(UnzippyError::runtime_entry(entry_name, "wrong password"));
        }
        Ok(Self { inner, keys })
    }
}

impl<R: Read> Read for ZipCryptoReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        for b in &mut buf[..n] {
            *b = self.keys.decrypt_byte(*b);
        }
        Ok(n)
    }
}

enum AesCipher {
    A128(Box<Aes128>),
    A192(Box<Aes192>),
    A256(Box<Aes256>),
}

impl AesCipher {
    fn new(key: &[u8]) -> Result<Self> {
        match key.len() {
            16 => Ok(Self::A128(Box::new(Aes128::new_from_slice(key).unwrap()))),
            24 => Ok(Self::A192(Box::new(Aes192::new_from_slice(key).unwrap()))),
            32 => Ok(Self::A256(Box::new(Aes256::new_from_slice(key).unwrap()))),
            other => Err(UnzippyError::runtime(format!("unsupported AES key length {other}"))),
        }
    }

    fn encrypt_block(&self, block: &mut [u8; 16]) {
        let ga = GenericArray::from_mut_slice(block);
        match self {
            Self::A128(c) => c.encrypt_block(ga),
            Self::A192(c) => c.encrypt_block(ga),
            Self::A256(c) => c.encrypt_block(ga),
        }
    }
}

/// Streaming WinZip AES-128/192/256 CTR decryptor with HMAC-SHA1-80 verification.
/// Uses WinZip's 128-bit little-endian counter starting at `1`.
pub struct WinZipAesReader<R> {
    inner: R,
    cipher: AesCipher,
    hmac: Hmac<Sha1>,
    counter: [u8; 16],
    keystream: [u8; 16],
    ks_pos: usize,
    remaining_ct: u64,
    entry_name: String,
}

impl<R: Read> WinZipAesReader<R> {
    pub fn new(
        mut inner: R,
        password: &[u8],
        strength: u8,
        total_comp_size: u64,
        entry_name: &str,
    ) -> Result<Self> {
        let salt_len = aes_salt_len(strength)
            .ok_or_else(|| UnzippyError::rejected_entry(entry_name, "invalid AES strength"))?;
        let key_len = aes_key_len(strength)
            .ok_or_else(|| UnzippyError::rejected_entry(entry_name, "invalid AES strength"))?;
        let overhead = (salt_len + 2 + 10) as u64;
        if total_comp_size < overhead {
            return Err(UnzippyError::runtime_entry(
                entry_name,
                "truncated WinZip AES entry",
            ));
        }
        let mut salt = vec![0u8; salt_len];
        inner.read_exact(&mut salt).map_err(|e| {
            UnzippyError::runtime_entry(entry_name, format!("failed reading AES salt: {e}"))
        })?;
        let mut pw_verify = [0u8; 2];
        inner.read_exact(&mut pw_verify).map_err(|e| {
            UnzippyError::runtime_entry(entry_name, format!("failed reading AES verifier: {e}"))
        })?;

        let mut dk = vec![0u8; 2 * key_len + 2];
        pbkdf2::pbkdf2_hmac::<Sha1>(password, &salt, 1000, &mut dk);
        let expected_verify = &dk[2 * key_len..2 * key_len + 2];
        if !ct_eq(&pw_verify, expected_verify) {
            return Err(UnzippyError::runtime_entry(entry_name, "wrong password"));
        }

        let enc_key = &dk[..key_len];
        let mac_key = &dk[key_len..2 * key_len];
        let cipher = AesCipher::new(enc_key)?;
        let hmac = <Hmac<Sha1> as Mac>::new_from_slice(mac_key)
            .map_err(|_| UnzippyError::runtime("invalid HMAC-SHA1 key"))?;
        let mut counter = [0u8; 16];
        counter[0] = 1; // WinZip AES CTR starts at 1, little-endian.
        Ok(Self {
            inner,
            cipher,
            hmac,
            counter,
            keystream: [0u8; 16],
            ks_pos: 16,
            remaining_ct: total_comp_size - overhead,
            entry_name: entry_name.to_owned(),
        })
    }

    #[inline]
    fn next_keystream_block(&mut self) {
        self.keystream = self.counter;
        self.cipher.encrypt_block(&mut self.keystream);
        // Little-endian 128-bit increment.
        for b in &mut self.counter {
            let (next, overflow) = b.overflowing_add(1);
            *b = next;
            if !overflow {
                break;
            }
        }
        self.ks_pos = 0;
    }

    #[inline]
    pub fn remaining_ciphertext(&self) -> u64 {
        self.remaining_ct
    }

    /// Consume any remaining ciphertext bytes into HMAC and verify the trailing 10-byte auth tag.
    pub fn finish_and_verify_mac(mut self) -> Result<()> {
        let mut scratch = [0u8; 4096];
        while self.remaining_ct > 0 {
            let want = (scratch.len() as u64).min(self.remaining_ct) as usize;
            let n = self.inner.read(&mut scratch[..want]).map_err(|e| {
                UnzippyError::runtime_entry(
                    &self.entry_name,
                    format!("failed draining AES ciphertext: {e}"),
                )
            })?;
            if n == 0 {
                return Err(UnzippyError::runtime_entry(
                    &self.entry_name,
                    "truncated WinZip AES ciphertext",
                ));
            }
            self.hmac.update(&scratch[..n]);
            self.remaining_ct -= n as u64;
        }
        let mut tag = [0u8; 10];
        self.inner.read_exact(&mut tag).map_err(|e| {
            UnzippyError::runtime_entry(
                &self.entry_name,
                format!("truncated WinZip AES authentication tag: {e}"),
            )
        })?;
        let computed = self.hmac.finalize().into_bytes();
        if !ct_eq(&tag, &computed[..10]) {
            return Err(UnzippyError::runtime_entry(
                &self.entry_name,
                "wrong password or corrupted AES authentication tag",
            ));
        }
        Ok(())
    }
}

impl<R: Read> Read for WinZipAesReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining_ct == 0 || buf.is_empty() {
            return Ok(0);
        }
        let want = (buf.len() as u64).min(self.remaining_ct) as usize;
        let n = self.inner.read(&mut buf[..want])?;
        if n == 0 {
            return Ok(0);
        }
        self.hmac.update(&buf[..n]);
        for b in &mut buf[..n] {
            if self.ks_pos == 16 {
                self.next_keystream_block();
            }
            *b ^= self.keystream[self.ks_pos];
            self.ks_pos += 1;
        }
        self.remaining_ct -= n as u64;
        Ok(n)
    }
}

/// Shared handle wrapper so `WinZipAesReader` can be handed to a decoder and still verified after.
pub struct AesStreamAdapter<'a, R> {
    reader: &'a mut WinZipAesReader<R>,
}

impl<'a, R: Read> AesStreamAdapter<'a, R> {
    pub fn new(reader: &'a mut WinZipAesReader<R>) -> Self {
        Self { reader }
    }
}

impl<R: Read> Read for AesStreamAdapter<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reader.read(buf)
    }
}
