/*
 * BSD 2-Clause License
 *
 * Copyright (c) 2026, Pedro Giffuni
 *
 * Redistribution and use in source and binary forms, with or without
 * modification, are permitted provided that the following conditions are met:
 *
 * 1. Redistributions of source code must retain the above copyright notice, this
 *    list of conditions and the following disclaimer.
 *
 * 2. Redistributions in binary form must reproduce the above copyright notice,
 *    this list of conditions and the following disclaimer in the documentation
 *    and/or other materials provided with the distribution.
 *
 * THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS"
 * AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
 * IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
 * DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE
 * FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL
 * DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR
 * SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER
 * CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY,
 * OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
 * OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
 */
//! Reading the btrees that say which blocks are free.
//!
//! # What this is
//!
//! A group's free space is not a bitmap.  It is a list of *runs* -- this run of
//! 400 free blocks starting here, that run of 9 starting there -- kept in a
//! B+tree, and there are two of them per group, one keyed by where each run
//! starts and one keyed by how long each run is.  The two answer the two
//! questions an allocation actually asks: "is there a run at or after this
//! block", and "is there a run at least this long".  The group header says where
//! the root of each is.
//!
//! This module reads one node of one of those btrees.  It is the piece that has
//! to be right before a single block can be allocated, because an allocator
//! that misreads a run will hand out a block that is in use, and two files will
//! overwrite each other.
//!
//! # Algorithm reference
//!
//! See `docs/xfs-algorithms.md` section 2 (Free-space management) for the
//! algorithm map with DOCUMENTED/MEASURED/IMPLEMENTED/HYPOTHESIS labels.

use byteorder::{BigEndian, ByteOrder, LittleEndian};
use crc::{Crc, CRC_32_ISCSI};

use super::super::{
    definitions::XfsAgblock,
    error::{FsError, FsResult},
};

/// The magic of a btree of free space, keyed by where a run starts.
pub const XFS_ABTB_MAGIC: u32 = 0x4142_5442; // "ABTB"
/// The magic of a btree of free space, keyed by how long a run is.
pub const XFS_ABTC_MAGIC: u32 = 0x4142_5443; // "ABTC"
/// The version 5 spelling of [`XFS_ABTB_MAGIC`], for a tree that fits in one
/// block.
pub const XFS_AB3B_MAGIC: u32 = 0x4142_3342; // "AB3B"
/// The version 5 spelling of [`XFS_ABTC_MAGIC`], for a tree that fits in one
/// block.
pub const XFS_AB3C_MAGIC: u32 = 0x4142_3343; // "AB3C"

/// The block number that means "no block", which is how a node with no left or
/// right sibling says so.
pub const NULL_AGBLOCK: XfsAgblock = u32::MAX;

/// The bytes of one free space btree node.
mod offset {
    pub const MAGIC: usize = 0;
    pub const LEVEL: usize = 4;
    pub const NUMRECS: usize = 6;
    pub const LEFTSIB: usize = 8;
    pub const RIGHTSIB: usize = 12;
    /// Where the records start on a file system with no checksums.
    pub const RECORDS_NO_CRC: usize = 16;
    pub const LSN: usize = 16;
    pub const OWNER: usize = 24;
    pub const UUID: usize = 32;
    pub const CRC: usize = 52;
    /// Where the records start on a file system with checksums.
    pub const RECORDS: usize = 56;
}

/// The size of a free space record, and of the key that indexes a subtree: both
/// are two 32-bit numbers.
pub const RECORD_LEN: usize = 8;
/// The size of a pointer to a child node, which is a 32-bit block number within
/// the group.
///
/// A short-format tree is laid out as its header, then the key array, then the
/// pointer array, and the two are *not* interleaved into records.  The key
/// identifies the first thing reachable through the matching child, and what
/// that key means differs between the two trees: the tree keyed by start block
/// indexes on where a free run begins, and the tree keyed by size indexes on how
/// long one is.
pub const PTR_LEN: usize = 4;

/// What splitting a node produces: the bytes of the left half, the bytes of the
/// right half, and the separator a parent needs for the right-hand one -- the
/// first record reachable through it, which the parent cannot work out for
/// itself.
pub type Split = (Box<[u8]>, Box<[u8]>, (u32, u32));
/// The size of a key: a run's start and its length, which is also the size of
/// a leaf's record.
pub const KEY_LEN: usize = 8;

/// Which of the two orders a tree keeps its runs in.
///
/// The two free space trees index the same free space in different orders, and
/// the order a node keeps its records in is what a search over it can rely on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Order {
    ByBlock,
    ByLength,
}
/// The number of bytes one entry of a node costs: a key and a pointer.
pub const ENTRY_LEN: usize = RECORD_LEN + PTR_LEN;

/// One run of free blocks within a group.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FreeRun {
    /// The first block of the run.
    pub start: XfsAgblock,
    /// How many blocks it covers.
    pub len:   u32,
}

impl FreeRun {
    /// The block just past the end of the run.
    pub const fn end(&self) -> u64 {
        self.start as u64 + self.len as u64
    }
}

/// One node of a group's free space btree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FreeSpaceNode {
    bytes:     Box<[u8]>,
    records:   usize,
    blocksize: usize,
    numrecs:   u16,
    has_crc:   bool,
    by_block:  bool,
}

impl FreeSpaceNode {
    /// Take ownership of a node's bytes.
    ///
    /// The magic number has to be one of the four the two free space btrees use,
    /// because a block that is not a node of one of them is not something to
    /// read a list of free blocks out of.  `by_block` says which of the two is
    /// expected, so that reading the btree keyed by run length where the one
    /// keyed by start block should have been is caught rather than used.
    pub fn from_bytes(bytes: impl Into<Vec<u8>>, has_crc: bool, by_block: bool) -> FsResult<Self> {
        let bytes = bytes.into();
        if bytes.len() < offset::RECORDS_NO_CRC + RECORD_LEN {
            return Err(FsError::corrupt("free space btree node is too short"));
        }
        let magic = BigEndian::read_u32(&bytes[offset::MAGIC..]);
        let wanted = if by_block {
            [XFS_ABTB_MAGIC, XFS_AB3B_MAGIC]
        } else {
            [XFS_ABTC_MAGIC, XFS_AB3C_MAGIC]
        };
        if !wanted.contains(&magic) {
            return Err(FsError::corrupt(format!(
                "expected the {} free space btree and found magic {magic:#010x}",
                if by_block {
                    "start block"
                } else {
                    "run length"
                }
            )));
        }
        let numrecs = BigEndian::read_u16(&bytes[offset::NUMRECS..]);
        let records = if has_crc {
            offset::RECORDS
        } else {
            offset::RECORDS_NO_CRC
        };
        let blocksize = bytes.len();
        if records + RECORD_LEN * numrecs as usize > blocksize {
            return Err(FsError::corrupt(format!(
                "free space btree node says it holds {numrecs} records but the block is too small"
            )));
        }
        let node = Self {
            bytes: bytes.into_boxed_slice(),
            records,
            blocksize,
            numrecs,
            has_crc,
            by_block,
        };
        // An interior node's pointer array has to fit as well, and where it
        // begins depends on how many entries the block could hold rather than on
        // how many it has.  A leaf has no pointer array, and its capacity is
        // twice an interior node's, so the same arithmetic does not apply to it.
        if !node.is_leaf() {
            let end = node.pointers_offset() + PTR_LEN * node.capacity() as usize;
            if end > blocksize {
                return Err(FsError::corrupt(
                    "free space btree node's pointer array does not fit in the block",
                ));
            }
        }
        Ok(node)
    }

    /// The node's bytes, as they are on the image.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The node's bytes, for writing back to the image.
    pub fn into_bytes(self) -> Box<[u8]> {
        self.bytes
    }

    /// How deep in the tree this node is; 0 means it holds the runs themselves.
    pub fn level(&self) -> u16 {
        BigEndian::read_u16(&self.bytes[offset::LEVEL..])
    }

    /// Is this a leaf, holding the runs of free blocks?
    pub fn is_leaf(&self) -> bool {
        self.level() == 0
    }

    /// How many records the node holds.
    pub const fn numrecs(&self) -> u16 {
        self.numrecs
    }

    /// The block holding the node to the left, or [`NULL_AGBLOCK`].
    pub fn left_sibling(&self) -> XfsAgblock {
        BigEndian::read_u32(&self.bytes[offset::LEFTSIB..])
    }

    /// The block holding the node to the right, or [`NULL_AGBLOCK`].
    pub fn right_sibling(&self) -> XfsAgblock {
        BigEndian::read_u32(&self.bytes[offset::RIGHTSIB..])
    }

    /// Relink this node to the block holding the node on its left.
    pub fn set_left_sibling(&mut self, block: XfsAgblock) {
        BigEndian::write_u32(&mut self.bytes[offset::LEFTSIB..], block);
        self.update_crc();
    }

    /// Set the depth of this node.
    pub fn set_level(&mut self, level: u16) {
        BigEndian::write_u16(&mut self.bytes[offset::LEVEL..], level);
        self.update_crc();
    }

    /// Relink this node to the block holding the node on its right.
    pub fn set_right_sibling(&mut self, block: XfsAgblock) {
        BigEndian::write_u32(&mut self.bytes[offset::RIGHTSIB..], block);
        self.update_crc();
    }

    /// The log sequence number of the last change to this node.
    pub fn lsn(&self) -> u64 {
        if self.has_crc {
            BigEndian::read_u64(&self.bytes[offset::LSN..])
        } else {
            0
        }
    }

    /// Is this the btree keyed by where a run starts?
    pub const fn is_by_block(&self) -> bool {
        self.by_block
    }

    /// Where a run belongs among this node's runs, in this tree's order.
    fn position_for(&self, run: &FreeRun) -> FsResult<usize> {
        let runs = self.runs()?;
        let key = |r: &FreeRun| match self.order() {
            Order::ByBlock => (r.start, r.len),
            Order::ByLength => (r.len, r.start),
        };
        Ok(runs
            .iter()
            .position(|r| key(r) > key(run))
            .unwrap_or(runs.len()))
    }

    /// Take `count` blocks out of the run that starts at `start`.
    ///
    /// Returns the part of the run that is left, or `None` if the whole run was
    /// taken.  Taking from the front of a run leaves the rest where it was, so
    /// its neighbours do not have to move: the only thing that changes is where
    /// the run begins.
    ///
    /// This is the change an allocation makes, and it is the change that must
    /// not be wrong.  A block that is still in a tree after it has been written
    /// to will be handed out a second time, and two files will overwrite each
    /// other.
    pub fn take_from_run(&mut self, start: XfsAgblock, count: u32) -> FsResult<Option<FreeRun>> {
        if !self.is_leaf() {
            return Err(FsError::invalid(
                libc::EINVAL,
                "only a leaf holds runs to take blocks from",
            ));
        }
        // The record the block asked for has to *start* there.  That is xfuse's
        // policy, not a rule about the format: the documentation describes the
        // trees as an index of free extents and does not make an
        // allocation-from-the-head a requirement.  A contiguous subextent would
        // be equally valid on disk, as long as both trees describe the remaining
        // space exactly -- which is why `a_take_leaves_the_rest_described` is
        // the structural assertion and this is the policy.
        let mut runs = self.runs()?;
        let index = runs.iter().position(|r| r.start == start).ok_or_else(|| {
            FsError::invalid(
                libc::ENOENT,
                format!("no free run in this node starts at block {start}"),
            )
        })?;
        if count == 0 || count > runs[index].len {
            return Err(FsError::invalid(
                libc::EINVAL,
                format!(
                    "cannot take {count} blocks from a run of {}",
                    runs[index].len
                ),
            ));
        }
        let left = if count == runs[index].len {
            runs.remove(index);
            None
        } else {
            runs[index].start += count;
            runs[index].len -= count;
            Some(runs[index])
        };
        self.set_runs(&runs)?;
        Ok(left)
    }

    /// Put a run back.
    ///
    /// A node that is full cannot take another run, and saying so is better than
    /// dropping the run: a run that is in a tree but not in the image would be
    /// handed out again.
    pub fn put_run(&mut self, run: FreeRun) -> FsResult<()> {
        if !self.is_leaf() {
            return Err(FsError::invalid(libc::EINVAL, "only a leaf holds runs"));
        }
        if run.len == 0 {
            return Err(FsError::invalid(
                libc::EINVAL,
                "a run of no blocks is not a run",
            ));
        }
        if self.overlaps(&run) {
            return Err(FsError::invalid(
                libc::EINVAL,
                format!(
                    "the run {}..{} overlaps a run already in this node",
                    run.start,
                    run.end()
                ),
            ));
        }
        let at = self.position_for(&run)?;
        let mut runs = self.runs()?;
        if runs.len() as u16 >= self.capacity() {
            return Err(FsError::NoSpace);
        }
        runs.insert(at, run);
        self.set_runs(&runs)?;
        Ok(())
    }

    /// Does this node hold a run that shares a block with `run`?
    fn overlaps(&self, run: &FreeRun) -> bool {
        self.runs()
            .map(|runs| {
                runs.iter()
                    .any(|r| (r.start as u64) < run.end() && (run.start as u64) < r.end())
            })
            .unwrap_or(false)
    }

    /// Replace this leaf's records.
    ///
    /// A leaf holds records and nothing else.  A 512-byte block spends its
    /// region on 62 of them, which is as many as fit, so a leaf has no separate
    /// key array to keep in step -- the keys of a tree live in its interior
    /// nodes, where a search descends through them.  A node with room to spare
    /// has the rest of its region left as it found it.
    fn set_runs(&mut self, runs: &[FreeRun]) -> FsResult<()> {
        if runs.len() > self.capacity() as usize {
            return Err(FsError::NoSpace);
        }
        // The count lives in two places -- in the bytes, and in the field this
        // struct was built with -- and they have to move together, or every
        // reader of the node would be reading a different number of records than
        // the one that wrote it.
        self.numrecs = runs.len() as u16;
        BigEndian::write_u16(&mut self.bytes[offset::NUMRECS..], self.numrecs);
        for (i, run) in runs.iter().enumerate() {
            let at = self.records + RECORD_LEN * i;
            BigEndian::write_u32(&mut self.bytes[at..], run.start);
            BigEndian::write_u32(&mut self.bytes[at + 4..], run.len);
        }
        self.update_crc();
        Ok(())
    }

    /// The free runs this node holds.
    ///
    /// Only meaningful for a leaf: in an interior node the same records hold the
    /// blocks holding the children, and are not free runs.
    pub fn runs(&self) -> FsResult<Vec<FreeRun>> {
        if !self.is_leaf() {
            return Err(FsError::invalid(
                libc::EINVAL,
                "this node holds subtrees, not free runs",
            ));
        }
        let mut out = Vec::with_capacity(self.numrecs as usize);
        for i in 0..self.numrecs as usize {
            let at = self.records + RECORD_LEN * i;
            let start = BigEndian::read_u32(&self.bytes[at..]);
            let len = BigEndian::read_u32(&self.bytes[at + 4..]);
            if start == NULL_AGBLOCK {
                return Err(FsError::corrupt("a free run starts at the null block"));
            }
            out.push(FreeRun { start, len });
        }
        Ok(out)
    }

    /// Take `len` blocks starting at `start` out of this leaf's records, wherever
    /// they fall.
    ///
    /// This is the operation that does not depend on an allocator policy.  The
    /// format describes free space as extents and does not say which part of one
    /// an allocation may take, so a leaf has to be able to give up a contiguous
    /// range that crosses record boundaries -- taking the head of a run is a
    /// choice, and one this file system makes, but it is not the only thing the
    /// format allows.
    ///
    /// Records the range cuts through are split around it, so the blocks on
    /// either side are still recorded as free.  Returns the run that is left over
    /// if there is exactly one, which is what a head-of-run take hands back.
    pub fn remove_range(&mut self, start: XfsAgblock, len: u32) -> FsResult<Option<FreeRun>> {
        if !self.is_leaf() {
            return Err(FsError::invalid(
                libc::EINVAL,
                "only a leaf holds free runs",
            ));
        }
        if len == 0 {
            return Err(FsError::invalid(
                libc::EINVAL,
                "a run of no blocks is not a run",
            ));
        }
        let end = u64::from(start) + u64::from(len);
        let runs = self.runs()?;
        let mut out: Vec<FreeRun> = Vec::with_capacity(runs.len() + 1);
        let mut covered = 0u32;
        for r in runs {
            let r_start = u64::from(r.start);
            let r_end = r_start + u64::from(r.len);
            if r_end <= u64::from(start) || r_start >= end {
                out.push(r);
                continue;
            }
            covered += r
                .len
                .min(u32::try_from(r_end - u64::from(start)).unwrap_or(u32::MAX));
            if r_start < u64::from(start) {
                out.push(FreeRun {
                    start: r.start,
                    len:   (u64::from(start) - r_start) as u32,
                });
            }
            if r_end > end {
                out.push(FreeRun {
                    start: end as u32,
                    len:   (r_end - end) as u32,
                });
            }
        }
        if covered < len {
            return Err(FsError::invalid(
                libc::ENOENT,
                format!("only {covered} of {len} blocks are free at {start}"),
            ));
        }
        // A range can split a record in two, so the leaf's own order has to be
        // restored rather than left as the pieces fall out.
        let mut rebuilt = Vec::with_capacity(out.len());
        for r in out {
            let at = rebuilt
                .iter()
                .position(|have| self.orders_before(&r, have))
                .unwrap_or(rebuilt.len());
            rebuilt.insert(at, r);
        }
        self.set_runs(&rebuilt)?;
        let left = rebuilt
            .iter()
            .find(|r| r.start == start && u64::from(r.len) == u64::from(len))
            .copied();
        Ok(left)
    }

    /// Does this leaf already describe every block of a range as free?
    ///
    /// Freeing blocks that are already free is not something the file system
    /// asks for, but it is what happens when a block is freed twice, and the
    /// answer is not to add a second record for it.  A record that already
    /// covers the range says so; adding another says the same blocks are free
    /// twice, and a tree that says that hands them out twice -- which is what
    /// repair reports as `multiply claimed`.
    pub fn covers_range(&self, start: XfsAgblock, len: u32) -> FsResult<bool> {
        if len == 0 {
            return Err(FsError::invalid(
                libc::EINVAL,
                "a run of no blocks is not a run",
            ));
        }
        let end = u64::from(start) + u64::from(len);
        let mut at = u64::from(start);
        for r in self.runs()? {
            let r_start = u64::from(r.start);
            let r_end = r_start + u64::from(r.len);
            if r_end <= at {
                continue;
            }
            if r_start > at {
                // A gap, and the range is not all free.
                return Ok(false);
            }
            at = r_end;
            if at >= end {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// An independent copy of this node, so one can be built from another's
    /// records without disturbing the original.
    pub fn clone_node(&self) -> FsResult<FreeSpaceNode> {
        Self::from_bytes(self.bytes.to_vec(), self.has_crc, self.by_block)
    }

    /// Is this run already recorded here, exactly?
    ///
    /// Freeing blocks that are already free is not a mistake the tree can
    /// absorb by adding a second copy of a run that is already there: the two
    /// copies would both be handed out.
    pub fn holds_run(&self, run: FreeRun) -> FsResult<bool> {
        Ok(self.runs()?.contains(&run))
    }

    /// The record a run sits inside, if it sits inside one.
    ///
    /// Freeing blocks that the tree already records as free is not something
    /// the file system asks for, but it is what happens when a block is freed
    /// twice, and adding a second copy of a run that is already there is how a
    /// tree ends up handing the same block out twice.  So the run has to be put
    /// *into* the record that already covers it, splitting that record in two
    /// around the part being freed.
    pub fn containing_run(&self, run: FreeRun) -> FsResult<Option<FreeRun>> {
        Ok(self
            .runs()?
            .into_iter()
            .find(|r| (u64::from(r.start)) < run.end() && (u64::from(run.start)) < r.end()))
    }

    /// Join a run to the record beside it, if one of them is beside it.
    ///
    /// Two free runs that touch are one free run, and a tree that records them
    /// separately is a tree that will hand out half of a pair and then look for
    /// a home for the other half.  The rule: a run joins the record that ends
    /// where it starts and the record that begins where it ends, and if there
    /// are both then those two and the run become one record.
    ///
    /// Says whether it joined anything.
    pub fn coalesce(&mut self, run: FreeRun) -> FsResult<bool> {
        if !self.is_leaf() {
            return Err(FsError::invalid(
                libc::EINVAL,
                "only a leaf holds free runs",
            ));
        }
        let runs = self.runs()?;
        let end = run.start.checked_add(run.len).ok_or_else(|| {
            FsError::invalid(libc::EINVAL, "a free run runs off the end of a group")
        })?;
        let before = runs
            .iter()
            .position(|r| r.start.checked_add(r.len) == Some(run.start));
        let after = runs.iter().position(|r| r.start == end);
        if before.is_none() && after.is_none() {
            return Ok(false);
        }
        // The merged run reaches from the left neighbour's start, or from the
        // run's own start when there is no left neighbour, to the right
        // neighbour's end, or to the run's own end when there is no right one.
        let first = before.map(|i| runs[i].start).unwrap_or(run.start);
        let last = after
            .map(|i| runs[i].start.checked_add(runs[i].len))
            .unwrap_or(Some(end))
            .ok_or_else(|| {
                FsError::invalid(libc::EINVAL, "a free run runs off the end of a group")
            })?;
        if last < first {
            return Err(FsError::corrupt(
                "two free runs touch in a way that would make one of them shorter",
            ));
        }
        let merged = FreeRun {
            start: first,
            len:   last - first,
        };
        let mut out: Vec<FreeRun> = Vec::with_capacity(runs.len() + 1);
        for (i, r) in runs.iter().enumerate() {
            if Some(i) != before && Some(i) != after {
                out.push(*r);
            }
        }
        // A merged record can be longer than the one it replaces, which in the
        // tree keyed by length moves it, so it goes back in where this tree's
        // order now puts it rather than where the record it replaced was.
        let at = out
            .iter()
            .position(|r| self.orders_before(&merged, r))
            .unwrap_or(out.len());
        out.insert(at, merged);
        self.set_runs(&out)?;
        Ok(true)
    }

    /// How many records this node can hold.
    ///
    /// It depends what kind of node it is.  A leaf spends the whole region on
    /// records, so a 512-byte block holds 62 of them; an interior node spends
    /// eight bytes on a key and four on a pointer for each entry, so it holds
    /// 41.  Getting this backwards would leave a leaf thinking it was full when
    /// it was not, or an interior node pointing its array past the block.
    pub fn capacity(&self) -> u16 {
        let room = self.blocksize.saturating_sub(self.records);
        let per = if self.is_leaf() {
            RECORD_LEN
        } else {
            ENTRY_LEN
        };
        (room / per) as u16
    }

    /// The key of the child at `index`: the first record reachable through it,
    /// in this tree's order.
    ///
    /// The key is the record itself, not a fragment of it, which is why a node
    /// whose child has just been removed has a key describing the wrong child
    /// until that child is read and its new first record put there.
    pub fn key(&self, index: usize) -> FsResult<(u32, u32)> {
        if index > self.numrecs() as usize {
            return Err(FsError::corrupt(format!(
                "the key at {index} is past a node with {} keys",
                self.numrecs()
            )));
        }
        let at = self.records + KEY_LEN * index;
        Ok((
            BigEndian::read_u32(&self.bytes[at..]),
            BigEndian::read_u32(&self.bytes[at + 4..]),
        ))
    }

    /// Replace the key of the child at `index`.
    pub fn set_key(&mut self, index: usize, key: (u32, u32)) -> FsResult<()> {
        if index > self.numrecs() as usize {
            return Err(FsError::corrupt("a key was set past the end of a node"));
        }
        let at = self.records + KEY_LEN * index;
        BigEndian::write_u32(&mut self.bytes[at..], key.0);
        BigEndian::write_u32(&mut self.bytes[at + 4..], key.1);
        self.update_crc();
        Ok(())
    }

    /// The block of the child at `index`.
    pub fn child(&self, index: usize) -> FsResult<XfsAgblock> {
        self.children()?
            .get(index)
            .copied()
            .ok_or_else(|| FsError::corrupt(format!("a node has no child at {index}")))
    }

    /// The first record this node's subtree holds, which is what its own key
    /// says.
    pub fn first_record(&self) -> FsResult<FreeRun> {
        let (start, len) = self.key(0)?;
        Ok(FreeRun { start, len })
    }

    /// Drop the child at `index`.
    ///
    /// The keys and pointers above it move down.  The key that now describes the
    /// child which has taken this one's place is deliberately left alone: it
    /// names the child that used to be there, and only reading that child can
    /// say what its first record is now.  Callers that care must fix it, which
    /// is what `refresh_keys` is for.
    pub fn remove_child(&mut self, index: usize) -> FsResult<()> {
        if self.is_leaf() {
            return Err(FsError::invalid(
                libc::EINVAL,
                "a leaf has no children to remove",
            ));
        }
        if index >= self.numrecs() as usize {
            return Err(FsError::corrupt(
                "a child was removed that the node does not have",
            ));
        }
        let n = self.numrecs() as usize;
        let keys = self.records;
        let ptrs = self.pointers_offset();
        // Everything above the removed child moves down by one: slot *i* takes
        // slot *i+1*.  Shifting the other way -- writing slot i+1 from i+2 --
        // leaves the removed child in place and drops the *last* child instead,
        // which is a tree that still answers with the leaf that should have
        // gone.
        for i in index..n - 1 {
            for b in 0..KEY_LEN {
                self.bytes[keys + KEY_LEN * i + b] = self.bytes[keys + KEY_LEN * (i + 1) + b];
            }
            for b in 0..PTR_LEN {
                self.bytes[ptrs + PTR_LEN * i + b] = self.bytes[ptrs + PTR_LEN * (i + 1) + b];
            }
        }
        self.numrecs -= 1;
        BigEndian::write_u16(&mut self.bytes[offset::NUMRECS..], self.numrecs);
        self.update_crc();
        Ok(())
    }

    /// Take another node's records into this one.
    ///
    /// `after` says whether they belong above this node's records, which is how
    /// a child that sat to the right of its sibling is merged into it.  The
    /// order is kept rather than sorted: the two nodes were adjacent in this
    /// tree's order before either was touched, and putting one after the other
    /// keeps them adjacent now.
    pub fn absorb(&mut self, records: &[FreeRun], after: bool) -> FsResult<()> {
        if !self.is_leaf() {
            return Err(FsError::invalid(
                libc::EINVAL,
                "only a leaf holds records to absorb",
            ));
        }
        if records.is_empty() {
            return Ok(());
        }
        let mut runs = self.runs()?;
        if runs.len() + records.len() > self.capacity() as usize {
            return Err(FsError::NoSpace);
        }
        if after {
            runs.extend_from_slice(records);
        } else {
            let mut merged = records.to_vec();
            merged.extend_from_slice(&runs);
            runs = merged;
        }
        self.set_runs(&runs)
    }

    /// Do runs come in this order in this tree?
    ///
    /// The tree keyed by where a run starts orders by its start, and the tree
    /// keyed by how long a run is orders by its length with the start breaking
    /// ties, so that two runs of the same length have a stable order and a leaf
    /// holding them stays sorted the way a search expects.
    fn orders_before(&self, a: &FreeRun, b: &FreeRun) -> bool {
        if self.by_block {
            (a.start, a.len) < (b.start, b.len)
        } else {
            (a.len, a.start) < (b.len, b.start)
        }
    }

    /// Put a run into this leaf, in the order this tree keeps runs in.
    ///
    /// Refuses a leaf with no room rather than growing past what the block can
    /// hold, because a leaf that held more records than its block can address
    /// would be a leaf whose records run into the space after them.
    pub fn insert_run(&mut self, run: FreeRun) -> FsResult<()> {
        self.set_runs(&self.runs_with(run)?)
    }

    /// This leaf's runs with one more put in, in the order this tree keeps them.
    ///
    /// The list is returned rather than written, because a caller that has to
    /// split a full leaf has to split the list *with the new run already in it*.
    /// Splitting first and inserting afterwards drops the run that caused the
    /// split on the floor, and a tree that has lost a run still looks like a
    /// tree.
    pub fn runs_with(&self, run: FreeRun) -> FsResult<Vec<FreeRun>> {
        if !self.is_leaf() {
            return Err(FsError::invalid(
                libc::EINVAL,
                "only a leaf holds free runs",
            ));
        }
        let mut runs = self.runs()?;
        if runs.len() >= self.capacity() as usize {
            return Err(FsError::NoSpace);
        }
        let at = runs
            .iter()
            .position(|have| self.orders_before(&run, have))
            .unwrap_or(runs.len());
        runs.insert(at, run);
        Ok(runs)
    }

    /// Put a child into this node at `index`, shifting what is there along.
    ///
    /// Refuses a node with no room for one more child, for the same reason a
    /// leaf refuses one more run.
    pub fn insert_child(
        &mut self,
        index: usize,
        key: (u32, u32),
        child: XfsAgblock,
    ) -> FsResult<()> {
        if self.is_leaf() {
            return Err(FsError::invalid(
                libc::EINVAL,
                "a leaf has no children to insert",
            ));
        }
        let n = self.numrecs() as usize;
        if index > n {
            return Err(FsError::corrupt(format!(
                "a child was inserted at {index} in a node with {n} children"
            )));
        }
        if n >= self.capacity() as usize {
            return Err(FsError::NoSpace);
        }
        let keys = self.records;
        let ptrs = self.pointers_offset();
        // Slot *i* moves up to slot *i+1*, so this walks downwards: at each step
        // the slot being read has not been written yet, while the one above it
        // has.  Walking upwards reads a slot that the previous step already
        // overwrote, which quietly turns the shift into a copy of zeroes.
        for i in (index..n).rev() {
            for b in 0..KEY_LEN {
                self.bytes[keys + KEY_LEN * (i + 1) + b] = self.bytes[keys + KEY_LEN * i + b];
            }
            for b in 0..PTR_LEN {
                self.bytes[ptrs + PTR_LEN * (i + 1) + b] = self.bytes[ptrs + PTR_LEN * i + b];
            }
        }
        BigEndian::write_u32(&mut self.bytes[keys + KEY_LEN * index..], key.0);
        BigEndian::write_u32(&mut self.bytes[keys + KEY_LEN * index + 4..], key.1);
        BigEndian::write_u32(&mut self.bytes[ptrs + PTR_LEN * index..], child);
        self.numrecs = (n + 1) as u16;
        BigEndian::write_u16(&mut self.bytes[offset::NUMRECS..], self.numrecs);
        self.update_crc();
        Ok(())
    }

    /// Replace this node's whole list of children and keys.
    fn set_children(&mut self, keys: &[(u32, u32)], children: &[XfsAgblock]) -> FsResult<()> {
        // An interior node has one more key than children: the last key is the
        // upper bound of the last child's keyspace, not a lower bound of a
        // child of its own.  That is why `key(n)` is a legal index on a node
        // with n children.
        if keys.len() != children.len() + 1 {
            return Err(FsError::invalid(
                libc::EINVAL,
                "a node was given a different number of keys and children",
            ));
        }
        // The upper bound needs a key slot of its own, so a node can only hold
        // as many children as it has room for keys *and* that one extra.
        if children.len() + 1 > self.capacity() as usize {
            return Err(FsError::NoSpace);
        }
        for (i, key) in keys.iter().enumerate() {
            let at = self.records + KEY_LEN * i;
            BigEndian::write_u32(&mut self.bytes[at..], key.0);
            BigEndian::write_u32(&mut self.bytes[at + 4..], key.1);
        }
        let ptrs = self.pointers_offset();
        for (i, child) in children.iter().enumerate() {
            BigEndian::write_u32(&mut self.bytes[ptrs + PTR_LEN * i..], *child);
        }
        self.numrecs = children.len() as u16;
        BigEndian::write_u16(&mut self.bytes[offset::NUMRECS..], self.numrecs);
        self.update_crc();
        Ok(())
    }

    /// Split this node in two, and say what the parent needs to know about the
    /// right-hand half.
    ///
    /// Returns the bytes of the left half, the bytes of the right half, and the
    /// separator for the right half: the first record reachable through it.  The
    /// right half is a *new* node, so it starts out pointing at nothing on
    /// either side -- the caller has to put it between its neighbours, and that
    /// is where the sibling chain changes.
    pub fn split(&self) -> FsResult<Split> {
        let n = self.numrecs() as usize;
        if n < 2 {
            return Err(FsError::invalid(
                libc::EINVAL,
                "a node with fewer than two records cannot be split",
            ));
        }
        let half = n / 2;
        let mut left = Self::from_bytes(self.bytes.to_vec(), self.has_crc, self.by_block)?;
        let mut right = Self::from_bytes(self.bytes.to_vec(), self.has_crc, self.by_block)?;
        if self.is_leaf() {
            let runs = self.runs()?;
            left.set_runs(&runs[..half])?;
            right.set_runs(&runs[half..])?;
        } else {
            let mut keys = Vec::with_capacity(n);
            for i in 0..=n {
                keys.push(self.key(i)?);
            }
            let children = self.children()?;
            // The separator is the one key both halves carry: the left half as
            // its upper bound, the right half as the lower bound of its first
            // child.  Handing it to only one of them is how a split ends up
            // claiming a child lives somewhere it does not.
            left.set_children(&keys[..half + 1], &children[..half])?;
            right.set_children(&keys[half..], &children[half..])?;
        }
        // The separator is the first record of the right half, and it is not
        // something the parent can work out on its own: the parent knows the
        // node it is splitting, not what is in the half that is being made.
        let separator =
            Self::from_bytes(right.bytes.to_vec(), self.has_crc, self.by_block)?.first_record()?;
        Ok((
            left.into_bytes(),
            right.into_bytes(),
            (separator.start, separator.len),
        ))
    }

    /// Which child a *block* belongs under: the last one whose first record
    /// starts at or before it.
    ///
    /// This is a descent by position rather than by record.  The tree keyed by
    /// start is ordered by start, so the child's key is enough to place a block;
    /// comparing whole records instead would make a block sort *before* a record
    /// starting at it, because a probe has no length, and the descent would then
    /// go to the child in front of the one holding it.
    pub fn child_index_for_block(&self, start: XfsAgblock) -> FsResult<usize> {
        let mut chosen = 0;
        for i in 0..self.numrecs() as usize {
            let key = self.key(i)?;
            if u64::from(key.0) > u64::from(start) {
                break;
            }
            chosen = i;
        }
        Ok(chosen)
    }

    /// Which child a run belongs under: the last one whose first record does not
    /// come after it in this tree's order.
    ///
    /// A search cannot always be answered this way -- the tree keyed by run
    /// length has to look in the leaves, because its keys do not say which child
    /// holds which run -- but an *insertion* can, because where a record would
    /// go is a question about the order rather than about where one already is.
    pub fn child_index_for(&self, run: &FreeRun) -> FsResult<usize> {
        let mut chosen = 0;
        for i in 0..self.numrecs() as usize {
            let key = self.key(i)?;
            let first = FreeRun {
                start: key.0,
                len:   key.1,
            };
            if self.orders_before(run, &first) {
                break;
            }
            chosen = i;
        }
        Ok(chosen)
    }

    /// Point this node at a set of children, leaving the keys to be filled in
    /// afterwards.
    ///
    /// A node has one more key than children, and the extra one is the upper
    /// bound of the last child's keyspace -- which is only known once the
    /// children are in place, since it comes from their last run.  So building a
    /// node from scratch is pointers first and separators second, and the
    /// separators are filled in by `refresh`-style descent rather than
    /// guessed.
    pub fn set_child_pointers(&mut self, children: &[XfsAgblock]) -> FsResult<()> {
        if self.is_leaf() {
            return Err(FsError::invalid(
                libc::EINVAL,
                "a leaf has no children to point at",
            ));
        }
        if children.len() + 1 > self.capacity() as usize {
            return Err(FsError::NoSpace);
        }
        let ptrs = self.pointers_offset();
        for (i, child) in children.iter().enumerate() {
            BigEndian::write_u32(&mut self.bytes[ptrs + PTR_LEN * i..], *child);
        }
        self.numrecs = children.len() as u16;
        BigEndian::write_u16(&mut self.bytes[offset::NUMRECS..], self.numrecs);
        self.update_crc();
        Ok(())
    }

    /// Where this node's key region ends, which is where an interior node's
    /// pointer array begins.
    ///
    /// The key region is sized for the node's *capacity*, not for the number of
    /// keys in use: a tree that grew or shrank moves its keys within a
    /// fixed-size key region and its pointers after it.
    pub fn pointers_offset(&self) -> usize {
        self.records + self.capacity() as usize * RECORD_LEN
    }

    /// The fewest records a node should hold.
    ///
    /// A node below this is not damaged -- every run in it is still a free run,
    /// and a search still finds it -- but the tree is no longer the shape the
    /// file system keeps, and the next writer will rebalance it.  A node that
    /// drops this far below should be merged with a sibling, or, if it is the
    /// root, collapsed into its only child.
    ///
    /// The rule is half the capacity, and it is visible in what the file system's
    /// own repair says: a 512-byte block holds 62 records, and one holding 30 is
    /// reported as short of the 31 it wants.
    pub fn min_records(&self) -> u16 {
        self.capacity().div_ceil(2)
    }

    /// Is this node short enough to want merging with a sibling?
    pub fn wants_merging(&self) -> bool {
        self.numrecs() < self.min_records()
    }

    /// Which of the two orders this tree keeps its runs in.
    pub fn order(&self) -> Order {
        if self.by_block {
            Order::ByBlock
        } else {
            Order::ByLength
        }
    }

    /// The keys of this node, each a start block and a block count.
    ///
    /// What those two numbers mean depends on which of the two trees this is: for
    /// the tree keyed by start block the first is where a run begins, and for the
    /// tree keyed by size the second is how long a run is.  Nothing in the block
    /// says which, which is why [`FreeSpaceNode::from_bytes`] is told.
    pub fn keys(&self) -> Vec<(u32, u32)> {
        (0..self.numrecs as usize)
            .map(|i| {
                let at = self.records + RECORD_LEN * i;
                (
                    BigEndian::read_u32(&self.bytes[at..]),
                    BigEndian::read_u32(&self.bytes[at + 4..]),
                )
            })
            .collect()
    }

    /// The blocks holding this node's children.
    pub fn children(&self) -> FsResult<Vec<XfsAgblock>> {
        if self.is_leaf() {
            return Err(FsError::invalid(
                libc::EINVAL,
                "a leaf holds free runs, not subtrees",
            ));
        }
        let at0 = self.pointers_offset();
        let mut out = Vec::with_capacity(self.numrecs as usize);
        for i in 0..self.numrecs as usize {
            let at = at0 + PTR_LEN * i;
            if at + PTR_LEN > self.bytes.len() {
                return Err(FsError::corrupt(
                    "free space btree node's pointer array runs past the block",
                ));
            }
            let child = BigEndian::read_u32(&self.bytes[at..]);
            if child == NULL_AGBLOCK {
                return Err(FsError::corrupt(
                    "a free space btree node points at the null block",
                ));
            }
            out.push(child);
        }
        Ok(out)
    }

    /// Is the node's checksum correct?
    ///
    /// A file system without checksums has none to check, and this reports
    /// those as correct rather than as damaged.
    pub fn verify_crc(&self) -> bool {
        if !self.has_crc {
            return true;
        }
        self.stored_crc() == self.computed_crc()
    }

    fn stored_crc(&self) -> u32 {
        LittleEndian::read_u32(&self.bytes[offset::CRC..])
    }

    fn computed_crc(&self) -> u32 {
        const CASTAGNOLI: Crc<u32> = Crc::<u32>::new(&CRC_32_ISCSI);
        let mut copy = self.bytes.to_vec();
        LittleEndian::write_u32(&mut copy[offset::CRC..], 0);
        CASTAGNOLI.checksum(&copy)
    }

    /// Recompute the node's checksum, if it has one.
    pub fn update_crc(&mut self) {
        if !self.has_crc {
            return;
        }
        let crc = self.computed_crc();
        LittleEndian::write_u32(&mut self.bytes[offset::CRC..], crc);
    }
}

/// The most blocks deep a free space btree may be.
///
/// A group is at most a few hundred thousand blocks, so a tree that claims to
/// be deeper than this is damaged, and following it would read blocks that have
/// nothing to do with free space.  The bound is a check on the file system, not
/// a limit on it.
const MAX_TREE_DEPTH: usize = 8;

/// A group's blocks, as the tree operations see them.
///
/// The trees are given this rather than a device, so that a whole allocation --
/// searching, taking blocks out of both trees, and writing the nodes back -- can
/// be exercised without an image, a transaction, or a journal.  The caller that
/// has all three supplies the other implementation of the same two methods, and
/// the code here cannot tell the difference.
pub trait GroupBlocks {
    /// The contents of a block within the group.
    fn get(&mut self, block: XfsAgblock) -> FsResult<Box<[u8]>>;
    /// Replace the contents of a block within the group.
    fn put(&mut self, block: XfsAgblock, bytes: Box<[u8]>) -> FsResult<()>;

    /// A block for a new node of one of the group's *other* trees -- the inode
    /// tree, not the free space ones.
    ///
    /// Accounted differently from a node of one of the free space trees, and the
    /// difference is measured rather than argued:
    ///
    /// ```text
    /// agf_btreeblks 59, counted 58 in ag 1
    /// sb_fdblocks 90368, counted 90367
    /// ```
    ///
    /// `agf_btreeblks` is a count of the blocks the two **free space** trees
    /// hold, less their roots, and a node of the inode tree is not one of those --
    /// so charging it is charging the group for a tree it does not have.  And a
    /// block that has become an inode-tree node is in none of the three places a
    /// free block is accounted for, so the device's free count falls by one: unlike
    /// a node of a free space tree, which trades one term for another and leaves
    /// the total alone, this one simply stops being free.
    ///
    /// Both of those are what `xfs_repair -n` said, on an image where a chunk
    /// insertion had split an inode tree leaf.
    fn take_inode_tree_block(&mut self) -> FsResult<XfsAgblock>;
}

/// Check that every level of a tree is a doubly linked list of exactly the live
/// blocks at that level.
///
/// Run after *every* mutation rather than once at the end: a chain that is only
/// right at the end was wrong along the way.  XFS requires sibling pointers to
/// name valid blocks at the same level, the chain to be bidirectional, and the
/// root to have no siblings of its own.
pub(crate) fn check_sibling_chains(
    blocks: &mut MemoryBlocks,
    root: XfsAgblock,
    geometry: GroupGeometry,
) -> FsResult<()> {
    let read = |blocks: &mut MemoryBlocks, b| {
        FreeSpaceNode::from_bytes(
            blocks.get(b).expect("a node the tree points at"),
            geometry.has_crc,
            geometry.by_block,
        )
        .expect("a readable node")
    };
    let mut at_level: std::collections::BTreeMap<u16, Vec<XfsAgblock>> = Default::default();
    let mut stack = vec![root];
    while let Some(b) = stack.pop() {
        let node = read(blocks, b);
        at_level.entry(node.level()).or_default().push(b);
        if !node.is_leaf() {
            for c in node.children().expect("children") {
                stack.push(c);
            }
        }
    }
    for (level, live) in &at_level {
        let live: std::collections::HashSet<XfsAgblock> = live.iter().copied().collect();
        for &b in live.iter() {
            let node = read(blocks, b);
            for (side, s) in [
                ("leftsib", node.left_sibling()),
                ("rightsib", node.right_sibling()),
            ] {
                if s == NULL_AGBLOCK {
                    continue;
                }
                assert!(
                    live.contains(&s),
                    "level {level}: block {b} has {side} {s}, which is not live at that level"
                );
                let back = if side == "leftsib" {
                    read(blocks, s).right_sibling()
                } else {
                    read(blocks, s).left_sibling()
                };
                assert_eq!(
                    back, b,
                    "level {level}: the link between {b} and {s} is one-way"
                );
            }
        }
        let heads = live
            .iter()
            .filter(|b| read(blocks, **b).left_sibling() == NULL_AGBLOCK)
            .count();
        let tails = live
            .iter()
            .filter(|b| read(blocks, **b).right_sibling() == NULL_AGBLOCK)
            .count();
        assert_eq!(heads, 1, "level {level} has {heads} chain heads");
        assert_eq!(tails, 1, "level {level} has {tails} chain tails");
    }
    let root_node = read(blocks, root);
    assert_eq!(
        root_node.left_sibling(),
        NULL_AGBLOCK,
        "the root has siblings"
    );
    assert_eq!(
        root_node.right_sibling(),
        NULL_AGBLOCK,
        "the root has siblings"
    );
    Ok(())
}

/// A group in memory, which is what the tests use.
#[derive(Debug, Default)]
pub struct MemoryBlocks {
    blocks: std::collections::HashMap<XfsAgblock, Box<[u8]>>,
}

impl MemoryBlocks {
    /// A new, empty group.
    pub fn new() -> Self {
        Self::default()
    }

    /// Install a block's contents.
    pub fn set(&mut self, block: XfsAgblock, bytes: Box<[u8]>) {
        self.blocks.insert(block, bytes);
    }
}

impl GroupBlocks for MemoryBlocks {
    fn get(&mut self, block: XfsAgblock) -> FsResult<Box<[u8]>> {
        self.blocks
            .get(&block)
            .cloned()
            .ok_or_else(|| FsError::Corrupt {
                what: format!("block {block} of the group is not there"),
            })
    }

    fn put(&mut self, block: XfsAgblock, bytes: Box<[u8]>) -> FsResult<()> {
        self.blocks.insert(block, bytes);
        Ok(())
    }

    fn take_inode_tree_block(&mut self) -> FsResult<XfsAgblock> {
        // The same blocks as any other node, and this group has no accounting to
        // keep: a released node comes out of the map, and a taken one goes back
        // into it, which is the whole of what "the group owns it" means here.
        match self.blocks.keys().copied().max() {
            Some(block) => Ok(block),
            None => Err(FsError::NoSpace),
        }
    }
}

/// Read a whole free space btree, and return the free runs it records.
///
/// `fetch` is given a block number within the group and returns that block's
/// bytes.  Passing a closure rather than a device keeps the walk testable and
/// keeps this module free of any knowledge of where blocks come from.
///
/// # What it checks along the way
///
/// The point of a walk like this is that a mistake is silent, so each of these
/// is a hard error rather than a warning:
///
/// * the root and every child must be a node of the *expected* one of the two
///   free space trees, so that the tree keyed by run size cannot be read as the
///   one keyed by start block;
/// * every child must be one level shallower than its parent, and the walk must
///   reach level 0;
/// * every child pointer must be inside the group, and a node must not be
///   visited twice, which is what a corrupt tree that pointed at itself would
///   otherwise do.
///
/// # Order
///
/// The runs come back in the order the leaves are reached, which is the order
/// the tree holds them, and for each of the two trees that is a different order
/// on purpose: the tree keyed by start block is in increasing block order, and
/// the tree keyed by run length is in increasing length order.  A caller
/// searching for a run follows the tree that answers its question.
pub fn walk<F>(root: XfsAgblock, geometry: GroupGeometry, mut fetch: F) -> FsResult<Vec<FreeRun>>
where
    F: FnMut(XfsAgblock) -> FsResult<Box<[u8]>>,
{
    let mut out = Vec::new();
    visit_runs(root, &geometry, &mut fetch, |run| {
        out.push(*run);
        std::ops::ControlFlow::Continue(())
    })?;
    Ok(out)
}

fn visit_runs<F, V>(
    root: XfsAgblock,
    geometry: &GroupGeometry,
    fetch: &mut F,
    mut visit: V,
) -> FsResult<Option<FreeRun>>
where
    F: FnMut(XfsAgblock) -> FsResult<Box<[u8]>>,
    V: FnMut(&FreeRun) -> std::ops::ControlFlow<FreeRun, ()>,
{
    if root == NULL_AGBLOCK || root >= geometry.agblocks {
        return Err(FsError::corrupt(format!(
            "a group's free space btree points outside the group: block {root} of {}",
            geometry.agblocks
        )));
    }
    let mut seen = std::collections::HashSet::new();
    let node = node_at(root, geometry, fetch)?;
    visit_node(root, &node, geometry, fetch, 0, &mut seen, &mut visit)
}

/// Read one node, and check that it is a node of the tree being walked.
fn node_at<F>(block: XfsAgblock, geometry: &GroupGeometry, fetch: &mut F) -> FsResult<FreeSpaceNode>
where
    F: FnMut(XfsAgblock) -> FsResult<Box<[u8]>>,
{
    if block >= geometry.agblocks {
        return Err(FsError::corrupt(format!(
            "a free space btree in a group of {} blocks points at block {block}",
            geometry.agblocks
        )));
    }
    let bytes = fetch(block)?;
    let node = FreeSpaceNode::from_bytes(bytes, geometry.has_crc, geometry.by_block)?;
    if !node.verify_crc() {
        return Err(FsError::corrupt(format!(
            "the free space btree node in block {block} fails its checksum"
        )));
    }
    Ok(node)
}

fn visit_node<F, V>(
    block: XfsAgblock,
    node: &FreeSpaceNode,
    geometry: &GroupGeometry,
    fetch: &mut F,
    depth: usize,
    seen: &mut std::collections::HashSet<XfsAgblock>,
    visit: &mut V,
) -> FsResult<Option<FreeRun>>
where
    F: FnMut(XfsAgblock) -> FsResult<Box<[u8]>>,
    V: FnMut(&FreeRun) -> std::ops::ControlFlow<FreeRun, ()>,
{
    if depth > MAX_TREE_DEPTH {
        return Err(FsError::corrupt(format!(
            "a free space btree is more than {MAX_TREE_DEPTH} levels deep"
        )));
    }
    if !seen.insert(block) {
        return Err(FsError::corrupt(format!(
            "a free space btree visits block {block} twice"
        )));
    }
    let _ = block;
    if node.is_leaf() {
        for run in node.runs()? {
            if let std::ops::ControlFlow::Break(found) = visit(&run) {
                return Ok(Some(found));
            }
        }
        return Ok(None);
    }
    for child in node.children()? {
        // The child about to be descended into has to be one level shallower, and
        // checking it means reading it.  Only the children the walk actually
        // reaches are checked, because a search that stops at its answer should
        // not have read the rest of the tree to get there -- and a child it
        // never reads cannot mislead it.
        {
            let child_node = node_at(child, geometry, fetch)?;
            if child_node.level() + 1 != node.level() {
                return Err(FsError::corrupt(format!(
                    "a free space btree node in block {child} is at level {} under a parent at \
                     level {}",
                    child_node.level(),
                    node.level()
                )));
            }
            if let Some(found) =
                visit_node(child, &child_node, geometry, fetch, depth + 1, seen, visit)?
            {
                return Ok(Some(found));
            }
        }
    }
    Ok(None)
}

/// What a walk needs to know about the group it is walking.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GroupGeometry {
    /// How many blocks the group has, which bounds every pointer.
    pub agblocks: XfsAgblock,
    /// Whether the file system checksums its metadata, which decides the size of a
    /// node's header and so where its keys and pointers begin.
    pub has_crc:  bool,
    /// Which of the two free space trees this is, keyed by start block or by run
    /// length.  The two have different magics and different key meanings, and
    /// reading one as the other is a silent way to search in the wrong order.
    pub by_block: bool,
}

impl GroupGeometry {
    /// The geometry of a group: how big it is, whether its metadata is
    /// checksummed, and which of the two trees this is.
    pub fn new(agblocks: XfsAgblock, has_crc: bool, by_block: bool) -> Self {
        Self {
            agblocks,
            has_crc,
            by_block,
        }
    }

    /// The same group, and the other of its two trees.
    pub fn sibling_tree(self) -> Self {
        Self {
            by_block: !self.by_block,
            ..self
        }
    }
}

fn walk_node<F>(
    block: XfsAgblock,
    geometry: &GroupGeometry,
    fetch: &mut F,
    depth: usize,
    seen: &mut std::collections::HashSet<XfsAgblock>,
    out: &mut Vec<FreeRun>,
) -> FsResult<()>
where
    F: FnMut(XfsAgblock) -> FsResult<Box<[u8]>>,
{
    if depth > MAX_TREE_DEPTH {
        return Err(FsError::corrupt(format!(
            "a free space btree is more than {MAX_TREE_DEPTH} levels deep"
        )));
    }
    if !seen.insert(block) {
        return Err(FsError::corrupt(format!(
            "a free space btree visits block {block} twice"
        )));
    }
    let bytes = fetch(block)?;
    let node = FreeSpaceNode::from_bytes(bytes, geometry.has_crc, geometry.by_block)?;
    if !node.verify_crc() {
        return Err(FsError::corrupt(format!(
            "the free space btree node in block {block} fails its checksum"
        )));
    }
    if node.is_leaf() {
        out.extend(node.runs()?);
        return Ok(());
    }
    let children = node.children()?;
    for child in &children {
        if *child >= geometry.agblocks {
            return Err(FsError::corrupt(format!(
                "a free space btree in a group of {} blocks points at block {child}",
                geometry.agblocks
            )));
        }
    }
    // Every child has to be one level shallower, and that means reading each of
    // them before deciding to descend.  A tree that is not consistent is damaged,
    // and an allocator that walked it anyway would be reading free space out of
    // whatever happened to be in those blocks.
    for child in &children {
        let bytes = fetch(*child)?;
        let child_node = FreeSpaceNode::from_bytes(bytes, geometry.has_crc, geometry.by_block)?;
        if child_node.level() + 1 != node.level() {
            return Err(FsError::corrupt(format!(
                "a free space btree node in block {child} is at level {} under a parent at level \
                 {}",
                child_node.level(),
                node.level()
            )));
        }
    }
    for child in children {
        walk_node(child, geometry, fetch, depth + 1, seen, out)?;
    }
    Ok(())
}
