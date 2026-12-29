//! Loading and storing a directory while it is being changed.
//!
//! A small directory lives in its inode (shortform).  When it no longer fits
//! there it moves into a single directory block, and stays in that form.  Both
//! are handled as a [`ShortformDirectory`]: a parent and a list of entries,
//! each with the offset it has (or would have) in a directory block.  That
//! offset is what `readdir` hands back as its cookie, so an entry keeps it for
//! as long as there is room for it.
//!
//! Leaf and node directories, which need more than one block, are not written.

use super::{
    alloc::{allocator::allocate_from, free_space::FreeRun},
    btree::crc32c_without_its_own_field,
    da_btree::hashname,
    definitions::{XFS_DIR2_BLOCK_MAGIC, XFS_DIR3_BLOCK_MAGIC},
    dir3_sf::{SfEntry, ShortformDirectory},
    error::{FsError, FsResult},
    bmbt_rec::BmbtRec,
    inode::RawDinode,
    sb::Sb,
    transaction::Transaction,
};

const FORMAT_LOCAL: u8 = 1;
const FORMAT_EXTENTS: u8 = 2;
/// `XFS_DIR3_FT_DIR`, the type of "." and "..".
const FT_DIR: u8 = 2;
const FREE_TAG: u16 = 0xffff;
const TAIL: usize = 8;
const LEAF: usize = 8;
const CRC_AT: usize = 4;

fn block_size(sb: &Sb) -> usize {
    (sb.sb_blocksize << sb.sb_dirblklog) as usize
}

fn header_size(sb: &Sb) -> usize {
    if sb.has_crc() {
        64
    } else {
        16
    }
}

fn entry_size(namelen: usize, ftype: bool) -> usize {
    (8 + 1 + namelen + usize::from(ftype) + 2).next_multiple_of(8)
}

/// Where the single block of a block-format directory is.
fn extent_of(sb: &Sb, raw: &RawDinode) -> FsResult<BmbtRec> {
    let blocks = u64::from(1u32 << sb.sb_dirblklog);
    match raw.core_extents().as_deref() {
        Some([e])
            if e.br_startoff == 0 &&
                e.br_blockcount == blocks &&
                raw.size() as usize == block_size(sb) =>
        {
            Ok(*e)
        }
        _ => Err(FsError::unsupported(
            "changing a directory of more than one block",
        )),
    }
}

/// Read the directory whose inode is `raw`.
pub fn load(tx: &mut Transaction<'_>, sb: &Sb, raw: &RawDinode) -> FsResult<ShortformDirectory> {
    match raw.format() {
        FORMAT_LOCAL => ShortformDirectory::decode(&raw.data_bytes(), sb.has_ftype()),
        FORMAT_EXTENTS => {
            let e = extent_of(sb, raw)?;
            let bytes = tx.read_bytes(sb.fsb_to_offset(e.br_startblock), block_size(sb))?;
            parse(sb, &bytes)
        }
        f => Err(FsError::unsupported(format!(
            "changing a directory in format {f}"
        ))),
    }
}

/// Write `dir` as the contents of the directory `ino`, updating `raw` to match.
/// The caller still has to write `raw` itself back.
pub fn store(
    tx: &mut Transaction<'_>,
    sb: &Sb,
    raw: &mut RawDinode,
    ino: u64,
    dir: &ShortformDirectory,
) -> FsResult<()> {
    let fsb = match raw.format() {
        FORMAT_LOCAL => {
            // The entry count of a shortform directory is one byte.
            if dir.entries.len() <= usize::from(u8::MAX) &&
                raw.set_data_bytes(&dir.serialize()).is_ok()
            {
                raw.finalise();
                return Ok(());
            }
            None
        }
        FORMAT_EXTENTS => Some(extent_of(sb, raw)?.br_startblock),
        f => {
            return Err(FsError::unsupported(format!(
                "changing a directory in format {f}"
            )))
        }
    };

    let blocks = 1u32 << sb.sb_dirblklog;
    let new = fsb.is_none();
    let fsb = match fsb {
        Some(fsb) => fsb,
        None => {
            let agno = sb.locate_ino(ino).agno;
            let (agno, run): (u32, FreeRun) = allocate_from(tx, sb, agno, blocks)?;
            sb.ag_block_to_fsb(agno, run.start)
        }
    };
    let offset = sb.fsb_to_offset(fsb);
    let bytes = build(sb, ino, offset >> 9, dir)?;
    tx.write_bytes(offset, &bytes)?;

    if new {
        raw.set_format(FORMAT_EXTENTS);
        raw.set_core_extents(&[BmbtRec {
            br_startoff:   0,
            br_startblock: fsb,
            br_blockcount: u64::from(blocks),
            br_flag:       false,
        }])?;
        raw.set_nblocks(u64::from(blocks));
        raw.set_size(block_size(sb) as i64);
    }
    raw.finalise();
    Ok(())
}

/// Decode a directory block.
fn parse(sb: &Sb, b: &[u8]) -> FsResult<ShortformDirectory> {
    let bad = || FsError::corrupt("a directory block is damaged");
    let be16 = |at: usize| u16::from_be_bytes([b[at], b[at + 1]]);
    let be32 = |at: usize| u32::from_be_bytes(b[at..at + 4].try_into().unwrap());

    let magic = if sb.has_crc() {
        XFS_DIR3_BLOCK_MAGIC
    } else {
        XFS_DIR2_BLOCK_MAGIC
    };
    if be32(0) != magic {
        return Err(bad());
    }
    let count = be32(b.len() - TAIL) as usize;
    let end = count
        .checked_mul(LEAF)
        .and_then(|n| (b.len() - TAIL).checked_sub(n))
        .ok_or_else(bad)?;

    let ftype = sb.has_ftype();
    let mut dir = ShortformDirectory {
        parent: 0,
        i8count: false,
        ftype,
        entries: Vec::new(),
    };
    let mut at = header_size(sb);
    while at < end {
        if at + 12 > end {
            return Err(bad());
        }
        if be16(at) == FREE_TAG {
            let len = usize::from(be16(at + 2));
            if len == 0 || len % 8 != 0 || at + len > end {
                return Err(bad());
            }
            at += len;
            continue;
        }
        let inumber = u64::from_be_bytes(b[at..at + 8].try_into().unwrap());
        let namelen = usize::from(b[at + 8]);
        let size = entry_size(namelen, ftype);
        if namelen == 0 || at + size > end {
            return Err(bad());
        }
        let name = b[at + 9..at + 9 + namelen].to_vec();
        match name.as_slice() {
            b"." => (),
            b".." => dir.parent = inumber,
            _ => dir.entries.push(SfEntry {
                name,
                ftype: if ftype { b[at + 9 + namelen] } else { 0 },
                offset: u16::try_from(at).map_err(|_| bad())?,
                inumber,
            }),
        }
        at += size;
    }
    Ok(dir)
}

/// Encode `dir`, the directory `ino`, as the block at disk address `daddr`.
fn build(sb: &Sb, ino: u64, daddr: u64, dir: &ShortformDirectory) -> FsResult<Vec<u8>> {
    let full = || FsError::fork_full("the directory does not fit in one block");
    let ftype = sb.has_ftype();
    let size = block_size(sb);
    let header = header_size(sb);
    // "." and ".." come first and are 16 bytes each.
    let first = header + 32;
    // The data ends where the hash table, which grows downwards, begins.
    let end = size
        .checked_sub(TAIL + LEAF * (dir.entries.len() + 2))
        .filter(|end| *end >= first)
        .ok_or_else(full)?;

    // (offset, length, name, type, inode), kept in offset order.
    let mut placed: Vec<(usize, usize, &[u8], u8, u64)> = vec![
        (header, 16, &b"."[..], FT_DIR, ino),
        (header + 16, 16, &b".."[..], FT_DIR, dir.parent),
    ];
    let mut entries: Vec<&SfEntry> = dir.entries.iter().collect();
    entries.sort_by_key(|e| e.offset);
    let mut displaced = Vec::new();
    let mut high = first;
    for e in entries {
        let at = usize::from(e.offset);
        let len = entry_size(e.name.len(), ftype);
        if at >= high && at % 8 == 0 && at + len <= end {
            placed.push((at, len, &e.name, e.ftype, e.inumber));
            high = at + len;
        } else {
            displaced.push(e);
        }
    }
    for e in displaced {
        let len = entry_size(e.name.len(), ftype);
        let mut at = first;
        let mut before = 2;
        while before < placed.len() && at + len > placed[before].0 {
            at = placed[before].0 + placed[before].1;
            before += 1;
        }
        if at + len > end {
            return Err(full());
        }
        placed.insert(before, (at, len, &e.name, e.ftype, e.inumber));
    }

    let mut b = vec![0u8; size];
    let mut free = Vec::new();
    let mut leaf = Vec::with_capacity(placed.len());
    let mut at = header;
    for &(off, len, name, kind, inumber) in &placed {
        if off > at {
            free.push((at, off - at));
        }
        b[off..off + 8].copy_from_slice(&inumber.to_be_bytes());
        b[off + 8] = name.len() as u8;
        b[off + 9..off + 9 + name.len()].copy_from_slice(name);
        if ftype {
            b[off + 9 + name.len()] = kind;
        }
        b[off + len - 2..off + len].copy_from_slice(&(off as u16).to_be_bytes());
        leaf.push((
            hashname(std::os::unix::ffi::OsStrExt::from_bytes(name)),
            (off >> 3) as u32,
        ));
        at = off + len;
    }
    if end > at {
        free.push((at, end - at));
    }
    for &(off, len) in &free {
        b[off..off + 2].copy_from_slice(&FREE_TAG.to_be_bytes());
        b[off + 2..off + 4].copy_from_slice(&(len as u16).to_be_bytes());
        b[off + len - 2..off + len].copy_from_slice(&(off as u16).to_be_bytes());
    }

    leaf.sort_unstable();
    for (i, (hash, address)) in leaf.iter().enumerate() {
        let off = end + i * LEAF;
        b[off..off + 4].copy_from_slice(&hash.to_be_bytes());
        b[off + 4..off + 8].copy_from_slice(&address.to_be_bytes());
    }
    b[size - TAIL..size - 4].copy_from_slice(&(leaf.len() as u32).to_be_bytes());

    // The header: magic, on version 5 the block's identity, then the three
    // largest free regions.
    free.sort_by_key(|&(_, len)| std::cmp::Reverse(len));
    let best = if sb.has_crc() { 48 } else { 4 };
    for (i, &(off, len)) in free.iter().take(3).enumerate() {
        let p = best + i * 4;
        b[p..p + 2].copy_from_slice(&(off as u16).to_be_bytes());
        b[p + 2..p + 4].copy_from_slice(&(len as u16).to_be_bytes());
    }
    if sb.has_crc() {
        b[..4].copy_from_slice(&XFS_DIR3_BLOCK_MAGIC.to_be_bytes());
        b[8..16].copy_from_slice(&daddr.to_be_bytes());
        b[24..40].copy_from_slice(&sb.sb_uuid.as_image_bytes());
        b[40..48].copy_from_slice(&ino.to_be_bytes());
        let crc = crc32c_without_its_own_field(&b, CRC_AT);
        b[CRC_AT..CRC_AT + 4].copy_from_slice(&crc.to_le_bytes());
    } else {
        b[..4].copy_from_slice(&XFS_DIR2_BLOCK_MAGIC.to_be_bytes());
    }
    Ok(b)
}
