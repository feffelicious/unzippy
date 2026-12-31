use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

#[allow(dead_code)]
pub struct SingleDeflateEntry {
    pub name: String,
    pub data_offset: u64,
    pub comp_size: u64,
    pub uncomp_size: u64,
    pub crc32: u32,
    pub comp_data: Vec<u8>,
}

fn read_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}
fn read_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}
fn read_u64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        b[off], b[off + 1], b[off + 2], b[off + 3], b[off + 4], b[off + 5], b[off + 6], b[off + 7],
    ])
}

pub fn load_single_deflate_entry(path: &Path) -> Result<SingleDeflateEntry, String> {
    let mut f = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let file_len = f.metadata().map_err(|e| e.to_string())?.len();
    let tail_len = file_len.min(65536 + 22) as usize;
    let tail_off = file_len - tail_len as u64;
    let mut tail = vec![0u8; tail_len];
    f.seek(SeekFrom::Start(tail_off)).map_err(|e| e.to_string())?;
    f.read_exact(&mut tail).map_err(|e| e.to_string())?;

    let mut eocd_rel = None;
    for i in (0..=tail_len.saturating_sub(22)).rev() {
        if read_u32(&tail, i) == 0x0605_4B50 {
            let comment_len = read_u16(&tail, i + 20) as usize;
            if i + 22 + comment_len == tail_len {
                eocd_rel = Some(i);
                break;
            }
        }
    }
    let eocd_rel = eocd_rel.ok_or("EOCD not found")?;
    let mut cd_offset = read_u32(&tail, eocd_rel + 16) as u64;
    let mut cd_size = read_u32(&tail, eocd_rel + 12) as u64;
    if (cd_offset == 0xFFFF_FFFF || cd_size == 0xFFFF_FFFF) && eocd_rel >= 20 {
        let loc = eocd_rel - 20;
        if read_u32(&tail, loc) == 0x0706_4B50 {
            let eocd64_off = read_u64(&tail, loc + 8);
            let mut e64 = [0u8; 56];
            f.seek(SeekFrom::Start(eocd64_off)).map_err(|e| e.to_string())?;
            f.read_exact(&mut e64).map_err(|e| e.to_string())?;
            if read_u32(&e64, 0) != 0x0606_4B50 {
                return Err("bad ZIP64 EOCD".into());
            }
            cd_size = read_u64(&e64, 40);
            cd_offset = read_u64(&e64, 48);
        }
    }

    let mut cd = vec![0u8; cd_size as usize];
    f.seek(SeekFrom::Start(cd_offset)).map_err(|e| e.to_string())?;
    f.read_exact(&mut cd).map_err(|e| e.to_string())?;
    if cd.len() < 46 || read_u32(&cd, 0) != 0x0201_4B50 {
        return Err("bad CD entry".into());
    }
    let method = read_u16(&cd, 10);
    if method != 8 {
        return Err(format!("entry method {method} != 8 (Deflate)"));
    }
    let crc32 = read_u32(&cd, 16);
    let mut comp_size = read_u32(&cd, 20) as u64;
    let mut uncomp_size = read_u32(&cd, 24) as u64;
    let name_len = read_u16(&cd, 28) as usize;
    let extra_len = read_u16(&cd, 30) as usize;
    let mut lfh_off = read_u32(&cd, 42) as u64;
    let name = String::from_utf8_lossy(&cd[46..46 + name_len]).into_owned();
    let extra = &cd[46 + name_len..46 + name_len + extra_len];
    let mut ep = 0usize;
    while ep + 4 <= extra.len() {
        let id = read_u16(extra, ep);
        let sz = read_u16(extra, ep + 2) as usize;
        ep += 4;
        if ep + sz > extra.len() {
            break;
        }
        if id == 0x0001 {
            let mut p = ep;
            if uncomp_size == 0xFFFF_FFFF && p + 8 <= ep + sz {
                uncomp_size = read_u64(extra, p);
                p += 8;
            }
            if comp_size == 0xFFFF_FFFF && p + 8 <= ep + sz {
                comp_size = read_u64(extra, p);
                p += 8;
            }
            if lfh_off == 0xFFFF_FFFF && p + 8 <= ep + sz {
                lfh_off = read_u64(extra, p);
            }
        }
        ep += sz;
    }

    let mut lfh = [0u8; 30];
    f.seek(SeekFrom::Start(lfh_off)).map_err(|e| e.to_string())?;
    f.read_exact(&mut lfh).map_err(|e| e.to_string())?;
    if read_u32(&lfh, 0) != 0x0403_4B50 {
        return Err("bad LFH".into());
    }
    let lfh_name = read_u16(&lfh, 26) as u64;
    let lfh_extra = read_u16(&lfh, 28) as u64;
    let data_offset = lfh_off + 30 + lfh_name + lfh_extra;

    let mut comp_data = vec![0u8; comp_size as usize];
    f.seek(SeekFrom::Start(data_offset)).map_err(|e| e.to_string())?;
    f.read_exact(&mut comp_data).map_err(|e| e.to_string())?;

    Ok(SingleDeflateEntry {
        name,
        data_offset,
        comp_size,
        uncomp_size,
        crc32,
        comp_data,
    })
}
