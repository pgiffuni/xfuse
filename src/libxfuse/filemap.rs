/*
 * BSD 2-Clause License
 *
 * Copyright (c) 2026, Pedro Giffuni
 */
//! The block map of a regular file, as something that can be changed.
//!
//! A [`FileMap`] is loaded inside a transaction, edited as a plain list of
//! extents -- holes filled, ranges removed, preallocations converted -- and
//! stored back, in the inode if the list fits there and in a B+tree if not.
//! Everything that changes which blocks a file owns goes through it.

use super::{
    alloc::{
        allocator::{allocate_from, free_in_group},
        free_space::FreeRun,
    },
    bmbt_rec::BmbtRec,
    btree::{
        BmbtInteriorBlock,
        BmbtKey,
        BmbtLeafBlock,
        BmbtLeafRecord,
        BtreeLblockHdr,
        BMBT_NULL_PTR,
    },
    error::{FsError, FsResult},
    inode::RawDinode,
    sb::Sb,
    transaction::Transaction,
};

/// The most blocks one extent record can describe.
const MAX_EXTENT: u64 = (1 << 21) - 1;

const FORMAT_EXTENTS: u8 = 2;
const FORMAT_BTREE: u8 = 3;

pub(super) struct FileMap {
    /// In file order, never overlapping.
    extents:  Vec<BmbtRec>,
    /// The blocks the B+tree occupies, if there is one.
    nodes:    Vec<u64>,
    /// How many blocks the map accounted for when it was loaded.
    was:      u64,
    modified: bool,
}

/// One stretch of a file and where it lives.
#[derive(Clone, Copy)]
pub(super) struct Mapped {
    pub startoff:  u64,
    pub fsb:       u64,
    pub count:     u64,
    pub unwritten: bool,
}

fn blocks_of(extents: &[BmbtRec]) -> u64 {
    extents.iter().map(|e| e.br_blockcount).sum()
}

fn piece(e: &BmbtRec, from: u64, to: u64, unwritten: bool) -> BmbtRec {
    BmbtRec {
        br_startoff:   from,
        br_startblock: e.br_startblock + (from - e.br_startoff),
        br_blockcount: to - from,
        br_flag:       unwritten,
    }
}

fn free_blocks(tx: &mut Transaction<'_>, sb: &Sb, fsb: u64, count: u64) -> FsResult<()> {
    let mask = (1u64 << sb.sb_agblklog) - 1;
    free_in_group(
        tx,
        sb,
        (fsb >> sb.sb_agblklog) as u32,
        FreeRun {
            start: (fsb & mask) as u32,
            len:   count as u32,
        },
    )
}

fn zero_blocks(tx: &mut Transaction<'_>, sb: &Sb, fsb: u64, count: u64) -> FsResult<()> {
    let zeroes = vec![0u8; sb.sb_blocksize as usize];
    for i in 0..count {
        tx.write_data(sb.fsb_to_offset(fsb + i), &zeroes)?;
    }
    Ok(())
}

impl FileMap {
    pub fn load(
        tx: &mut Transaction<'_>,
        raw: &RawDinode,
        xfs_ino: u64,
    ) -> FsResult<Self> {
        let (extents, nodes) = match raw.format() {
            FORMAT_EXTENTS => (
                raw.core_extents()
                    .ok_or_else(|| FsError::corrupt("an unreadable extent list"))?,
                Vec::new(),
            ),
            FORMAT_BTREE => {
                let mut root = raw.data_btree_root()?;
                root.set_owner(xfs_ino);
                let (bmx, nodes) = root.all_extents_tx(tx).map_err(|errno| {
                    FsError::invalid(errno, "reading a file's extent b-tree failed")
                })?;
                let mut extents = bmx.extents().to_vec();
                extents.sort_unstable_by_key(|e| e.br_startoff);
                (extents, nodes)
            }
            other => {
                return Err(FsError::unsupported(format!(
                    "changing the data of an inode whose fork is in format {other}"
                )))
            }
        };
        let was = blocks_of(&extents) + nodes.len() as u64;
        Ok(Self {
            extents,
            nodes,
            was,
            modified: false,
        })
    }

    pub const fn is_modified(&self) -> bool {
        self.modified
    }

    /// The mapped parts of file blocks `[first, last)`, in file order.
    pub fn mapped(&self, first: u64, last: u64) -> Vec<Mapped> {
        self.extents
            .iter()
            .filter_map(|e| {
                let from = e.br_startoff.max(first);
                let to = (e.br_startoff + e.br_blockcount).min(last);
                (from < to).then(|| Mapped {
                    startoff:  from,
                    fsb:       e.br_startblock + (from - e.br_startoff),
                    count:     to - from,
                    unwritten: e.br_flag,
                })
            })
            .collect()
    }

    /// Give blocks to every hole in `[first, last)`.  Written blocks are
    /// zeroed; unwritten ones read as zeroes without it.
    pub fn allocate(
        &mut self,
        tx: &mut Transaction<'_>,
        sb: &Sb,
        home_agno: u32,
        first: u64,
        last: u64,
        unwritten: bool,
    ) -> FsResult<()> {
        let mut pos = first;
        while pos < last {
            let next = self
                .extents
                .iter()
                .find(|e| e.br_startoff + e.br_blockcount > pos);
            let hole_end = match next {
                Some(e) if e.br_startoff <= pos => {
                    pos = e.br_startoff + e.br_blockcount;
                    continue;
                }
                Some(e) => e.br_startoff.min(last),
                None => last,
            };
            // Stay near the data that comes before.
            let agno = self
                .extents
                .iter()
                .rev()
                .find(|e| e.br_startoff < pos)
                .map_or(home_agno, |e| (e.br_startblock >> sb.sb_agblklog) as u32);
            // Free space may not hold the whole hole in one piece.
            let mut want = (hole_end - pos).min(MAX_EXTENT);
            let (group, run) = loop {
                match allocate_from(tx, sb, agno, want as u32) {
                    Ok(found) => break found,
                    Err(FsError::NoSpace) if want > 1 => want /= 2,
                    Err(e) => return Err(e),
                }
            };
            let fsb = sb.ag_block_to_fsb(group, run.start);
            let count = u64::from(run.len);
            if !unwritten {
                zero_blocks(tx, sb, fsb, count)?;
            }
            let at = self.extents.partition_point(|e| e.br_startoff < pos);
            self.extents.insert(
                at,
                BmbtRec {
                    br_startoff:   pos,
                    br_startblock: fsb,
                    br_blockcount: count,
                    br_flag:       unwritten,
                },
            );
            self.modified = true;
            pos += count;
        }
        Ok(())
    }

    /// Make the preallocated blocks in `[first, last)` ordinary ones, zeroed.
    pub fn set_written(
        &mut self,
        tx: &mut Transaction<'_>,
        sb: &Sb,
        first: u64,
        last: u64,
    ) -> FsResult<()> {
        let mut out = Vec::with_capacity(self.extents.len());
        for e in &self.extents {
            let end = e.br_startoff + e.br_blockcount;
            let from = e.br_startoff.max(first);
            let to = end.min(last);
            if !e.br_flag || from >= to {
                out.push(*e);
                continue;
            }
            if e.br_startoff < from {
                out.push(piece(e, e.br_startoff, from, true));
            }
            let middle = piece(e, from, to, false);
            zero_blocks(tx, sb, middle.br_startblock, middle.br_blockcount)?;
            out.push(middle);
            if to < end {
                out.push(piece(e, to, end, true));
            }
            self.modified = true;
        }
        self.extents = out;
        Ok(())
    }

    /// Take file blocks `[first, last)` out of the file and free them.
    pub fn remove(
        &mut self,
        tx: &mut Transaction<'_>,
        sb: &Sb,
        first: u64,
        last: u64,
    ) -> FsResult<()> {
        let mut out = Vec::with_capacity(self.extents.len() + 1);
        for e in &self.extents {
            let end = e.br_startoff + e.br_blockcount;
            let from = e.br_startoff.max(first);
            let to = end.min(last);
            if from >= to {
                out.push(*e);
                continue;
            }
            if e.br_startoff < from {
                out.push(piece(e, e.br_startoff, from, e.br_flag));
            }
            free_blocks(tx, sb, e.br_startblock + (from - e.br_startoff), to - from)?;
            if to < end {
                out.push(piece(e, to, end, e.br_flag));
            }
            self.modified = true;
        }
        self.extents = out;
        Ok(())
    }

    /// Free everything, the tree included.
    pub fn free_all(mut self, tx: &mut Transaction<'_>, sb: &Sb) -> FsResult<()> {
        self.remove(tx, sb, 0, u64::MAX)?;
        for fsb in self.nodes {
            free_blocks(tx, sb, fsb, 1)?;
        }
        Ok(())
    }

    fn merge_neighbours(&mut self) {
        self.extents.dedup_by(|next, prev| {
            let joins = prev.br_startoff + prev.br_blockcount == next.br_startoff &&
                prev.br_startblock + prev.br_blockcount == next.br_startblock &&
                prev.br_flag == next.br_flag &&
                prev.br_blockcount + next.br_blockcount <= MAX_EXTENT;
            if joins {
                prev.br_blockcount += next.br_blockcount;
            }
            joins
        });
    }

    /// Write the map into `raw`, with its block and extent counts.  The caller
    /// writes the inode itself.
    pub fn store(
        mut self,
        tx: &mut Transaction<'_>,
        sb: &Sb,
        raw: &mut RawDinode,
        xfs_ino: u64,
    ) -> FsResult<()> {
        self.merge_neighbours();
        let mut spare = std::mem::take(&mut self.nodes);
        let mut used = 0u64;

        match raw.set_data_extents_from_tree(&self.extents) {
            Ok(()) => (),
            Err(FsError::ForkFull { .. }) => {
                used = self.store_tree(tx, sb, raw, xfs_ino, &mut spare)?;
            }
            Err(e) => return Err(e),
        }
        for fsb in spare {
            free_blocks(tx, sb, fsb, 1)?;
        }

        // Blocks of the attribute fork are counted too, and stay.
        let others = raw.nblocks().saturating_sub(self.was);
        raw.set_nblocks(others + blocks_of(&self.extents) + used);
        Ok(())
    }

    /// Returns the number of blocks the tree occupies.
    fn store_tree(
        &self,
        tx: &mut Transaction<'_>,
        sb: &Sb,
        raw: &mut RawDinode,
        xfs_ino: u64,
        spare: &mut Vec<u64>,
    ) -> FsResult<u64> {
        let bs = sb.sb_blocksize as usize;
        let count = self.extents.len();
        let too_many = || {
            FsError::fork_full(format!(
                "{count} extents are more than a two-level b-tree of {bs} byte blocks holds"
            ))
        };
        let n = count.div_ceil(BmbtLeafBlock::max_records(bs, sb.has_crc()));
        if n > BmbtInteriorBlock::max_children(bs, sb.has_crc()) {
            return Err(too_many());
        }
        // Spread evenly: no leaf under a parent may be less than half full.
        let mut leaves: Vec<&[BmbtRec]> = Vec::with_capacity(n);
        let mut rest = &self.extents[..];
        for i in 0..n {
            let take = count / n + usize::from(i < count % n);
            let (leaf, tail) = rest.split_at(take);
            leaves.push(leaf);
            rest = tail;
        }

        let home = sb.locate_ino(xfs_ino).agno;
        let mut used = 0u64;
        let mut take_block = |tx: &mut Transaction<'_>| -> FsResult<u64> {
            used += 1;
            if let Some(fsb) = spare.pop() {
                return Ok(fsb);
            }
            let (group, run) = allocate_from(tx, sb, home, 1)?;
            Ok(sb.ag_block_to_fsb(group, run.start))
        };

        let mut leaf_fsb = Vec::with_capacity(n);
        for _ in 0..n {
            leaf_fsb.push(take_block(tx)?);
        }
        for (i, records) in leaves.iter().enumerate() {
            let leftsib = if i == 0 {
                BMBT_NULL_PTR
            } else {
                leaf_fsb[i - 1]
            };
            let rightsib = leaf_fsb.get(i + 1).copied().unwrap_or(BMBT_NULL_PTR);
            let leaf = BmbtLeafBlock {
                level:   0,
                records: records.iter().map(BmbtLeafRecord::from_extent).collect(),
            };
            let block = if sb.has_crc() {
                leaf.to_bytes(
                    &BtreeLblockHdr {
                        blkno: leaf_fsb[i],
                        lsn: 0,
                        leftsib,
                        rightsib,
                        owner: xfs_ino,
                        uuid: sb.uuid(),
                    },
                    bs,
                )
            } else {
                leaf.to_bytes_v4(leftsib, rightsib, bs)
            };
            tx.write_bytes(sb.fsb_to_offset(leaf_fsb[i]), &block)?;
        }

        let keys: Vec<BmbtKey> = leaves
            .iter()
            .map(|l| BmbtKey {
                br_startoff: l[0].br_startoff,
            })
            .collect();
        // Any data fork root has room for two children; more go through an
        // interior block.
        raw.set_data_extents_as_tree(leaf_fsb[0], &self.extents)?;
        let mut root = raw.data_btree_root()?;
        root.set_owner(xfs_ino);
        if n <= 2 {
            root.ptrs = leaf_fsb;
            root.keys = keys;
            root.bmdr.bb_level = 1;
        } else {
            let at = take_block(tx)?;
            let first_key = keys[0].br_startoff;
            let node = BmbtInteriorBlock {
                level: 1,
                keys,
                ptrs: leaf_fsb,
            };
            let block = if sb.has_crc() {
                node.to_bytes(
                    &BtreeLblockHdr::for_single_leaf(at, xfs_ino, sb.uuid()),
                    bs,
                )
            } else {
                node.to_bytes_v4(BMBT_NULL_PTR, BMBT_NULL_PTR, bs)
            };
            tx.write_bytes(sb.fsb_to_offset(at), &block)?;
            root.ptrs = vec![at];
            root.keys = vec![BmbtKey {
                br_startoff: first_key,
            }];
            root.bmdr.bb_level = 2;
        }
        root.bmdr.bb_numrecs = root.ptrs.len() as u16;
        raw.set_data_btree_root(&root)?;
        raw.set_nextents(count as u64);
        Ok(used)
    }
}
