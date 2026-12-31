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
//! One allocation group's free space, held as a plain list while it changes.
//!
//! A change loads the group's free runs, its free list and the blocks its two
//! free space trees occupy, edits the list, and writes both trees out again
//! from it.  Nothing is split or merged in place, so there is no half-updated
//! shape to get wrong: the trees are a function of the list and of where the
//! old nodes began.  Records stay in the node that covered them, and only a
//! node that has become too full or too empty is split or joined, so a small
//! change writes few blocks.
//!
//! The blocks of the trees and of the free list form one pool.  The trees take
//! what they need from it, the rest is the free list, and the pool is topped up
//! from, or drained back into, the free runs to keep a few blocks spare.
//!
//! None of this moves the superblock's free block count.  A block moving between
//! the free runs, the free list and the trees is counted either way, so the
//! count changes only by what the caller takes or gives back.

use std::collections::{BTreeMap, BTreeSet};

use byteorder::{BigEndian, ByteOrder, LittleEndian};
use crc::{Crc, CRC_32_ISCSI};

use super::{
    agf::Agf,
    agfl::Agfl,
    allocator::{read_agf, write_agf, TransactionBlocks},
    free_space::{FreeRun, FreeSpaceNode, GroupBlocks, NULL_AGBLOCK},
};
use crate::libxfuse::{
    error::{FsError, FsResult},
    sb::Sb,
    transaction::Transaction,
};

/// The free list is refilled when it holds fewer blocks than this.  Adding one
/// run can at most split a leaf and grow a level in each tree, four blocks.
const SPARE_LOW: usize = 4;
/// The free list is drained back into free space above this.
const SPARE_HIGH: usize = 12;

const MAX_LEVELS: usize = 8;
const RECORD_LEN: usize = 8;
const PTR_LEN: usize = 4;

/// A record as its tree sorts it: (start, length) in the tree by block, and
/// (length, start) in the tree by size.
type Key = (u32, u32);

/// The nodes of one tree as they were read.
struct Tree {
    by_block: bool,
    /// Each node's block and first key, leaves first and the root's level last,
    /// each level in key order.
    levels:   Vec<Vec<(u32, Key)>>,
    /// The root as it was read: new blocks copy its header.
    header:   Box<[u8]>,
}

/// A node the tree is going to have.
struct Node {
    /// The block it had before, if it is one of the old nodes.
    block: Option<u32>,
    /// How many entries it holds, taken in order from the level below.
    len:   usize,
    first: Key,
}

pub(super) struct AgSpace {
    agno:   u32,
    /// Free runs, start block to length.
    runs:   BTreeMap<u32, u32>,
    /// The free list, oldest first.
    spare:  Vec<u32>,
    /// The free list as it was read, to tell whether it has to be written.
    listed: Vec<u32>,
    trees:  [Tree; 2],
    /// Every block of the trees as it was read.
    images: BTreeMap<u32, Box<[u8]>>,
}

/// Divide one level's sorted `keys` among nodes, leaving each entry in the old
/// node that covered it unless that node would be overfull or under half full.
fn divide(keys: &[Key], old: &[(u32, Key)], room: usize) -> Vec<Node> {
    let mut groups: Vec<(Option<u32>, usize)> = Vec::new();
    let mut next = 0;
    for (i, &(block, _)) in old.iter().enumerate() {
        let end = match old.get(i + 1) {
            Some(&(_, bound)) => next + keys[next..].partition_point(|&k| k < bound),
            None => keys.len(),
        };
        if end > next {
            groups.push((Some(block), end - next));
        }
        next = end;
    }
    // A level the tree did not have before.
    if old.is_empty() && !keys.is_empty() {
        groups.push((None, keys.len()));
    }

    let mut i = 0;
    while groups.len() > 1 && i < groups.len() {
        if groups[i].1 >= room / 2 {
            i += 1;
            continue;
        }
        let right = if i + 1 < groups.len() { i + 1 } else { i };
        let (block, len) = groups.remove(right);
        let left = &mut groups[right - 1];
        left.0 = left.0.or(block);
        left.1 += len;
        i = right - 1;
    }

    let mut nodes = Vec::with_capacity(groups.len());
    let mut at = 0;
    for (block, len) in groups {
        let parts = len.div_ceil(room).max(1);
        for p in 0..parts {
            let n = len / parts + usize::from(p < len % parts);
            nodes.push(Node {
                block: block.filter(|_| p == 0),
                len:   n,
                first: keys[at],
            });
            at += n;
        }
    }
    if nodes.is_empty() {
        nodes.push(Node {
            block: old.first().map(|o| o.0),
            len:   0,
            first: (0, 0),
        });
    }
    nodes
}

/// The levels of a tree holding `keys`, leaves first.
fn layout(tree: &Tree, keys: &[Key], leaf_room: usize, node_room: usize) -> Vec<Vec<Node>> {
    let empty = Vec::new();
    let mut levels = vec![divide(
        keys,
        tree.levels.first().unwrap_or(&empty),
        leaf_room,
    )];
    while levels.last().unwrap().len() > 1 {
        let below: Vec<Key> = levels.last().unwrap().iter().map(|n| n.first).collect();
        let old = tree.levels.get(levels.len()).unwrap_or(&empty);
        levels.push(divide(&below, old, node_room));
    }
    levels
}

impl AgSpace {
    pub(super) fn load(transaction: &mut Transaction<'_>, sb: &Sb, agno: u32) -> FsResult<Self> {
        let agf = read_agf(transaction, sb, agno)?;
        let mut images = BTreeMap::new();
        let mut store = TransactionBlocks::new(transaction, sb, agno);
        let (bno, by_block) = read_tree(&mut store, sb, agf.block_btree_root(), true, &mut images)?;
        let (cnt, by_size) =
            read_tree(&mut store, sb, agf.extent_btree_root(), false, &mut images)?;

        let mut runs = BTreeMap::new();
        let mut end = 0u64;
        for run in &by_block {
            if run.len == 0
                || u64::from(run.start) < end
                || u64::from(run.start) + u64::from(run.len) > u64::from(sb.sb_agblocks)
            {
                return Err(FsError::corrupt(format!(
                    "group {agno} has an impossible free run {run:?}"
                )));
            }
            end = u64::from(run.start) + u64::from(run.len);
            runs.insert(run.start, run.len);
        }
        let agreed = by_size.len() == runs.len()
            && by_size.iter().all(|r| runs.get(&r.start) == Some(&r.len));
        if !agreed {
            return Err(FsError::corrupt(format!(
                "the two free space trees of group {agno} disagree"
            )));
        }

        let spare = read_free_list(transaction, sb, agno, &agf)?;
        Ok(Self {
            agno,
            runs,
            listed: spare.clone(),
            spare,
            trees: [bno, cnt],
            images,
        })
    }

    /// Take `count` blocks off the start of the shortest run that has them.
    pub(super) fn take(&mut self, count: u32) -> Option<FreeRun> {
        let (len, start) = self
            .runs
            .iter()
            .filter(|(_, &len)| len >= count)
            .map(|(&start, &len)| (len, start))
            .min()?;
        self.runs.remove(&start);
        if len > count {
            self.runs.insert(start + count, len - count);
        }
        Some(FreeRun { start, len: count })
    }

    /// Take the named blocks, which all have to be free.
    pub(super) fn take_at(&mut self, run: FreeRun) -> FsResult<()> {
        let end = u64::from(run.start) + u64::from(run.len);
        let (&start, &len) = self
            .runs
            .range(..=run.start)
            .next_back()
            .filter(|(&start, &len)| u64::from(start) + u64::from(len) >= end)
            .ok_or_else(|| {
                FsError::corrupt(format!(
                    "blocks {run:?} of group {} are not free",
                    self.agno
                ))
            })?;
        self.runs.remove(&start);
        if run.start > start {
            self.runs.insert(start, run.start - start);
        }
        let end = end as u32;
        if start + len > end {
            self.runs.insert(end, start + len - end);
        }
        Ok(())
    }

    /// One block for something other than file data: off the free list if it has
    /// one.
    pub(super) fn take_one(&mut self) -> FsResult<u32> {
        if !self.spare.is_empty() {
            return Ok(self.spare.remove(0));
        }
        self.take(1).map(|r| r.start).ok_or(FsError::NoSpace)
    }

    /// Make the blocks of `run` free, and say how many of them were not already.
    pub(super) fn free(&mut self, run: FreeRun) -> FsResult<u32> {
        let (start, end) = (
            u64::from(run.start),
            u64::from(run.start) + u64::from(run.len),
        );
        if let Some((&s, &l)) = self.runs.range(..=run.start).next_back() {
            if u64::from(s) + u64::from(l) >= end {
                return Ok(0);
            }
        }
        let owned = self
            .spare
            .iter()
            .copied()
            .chain(
                self.trees
                    .iter()
                    .flat_map(|t| t.levels.iter().flatten().map(|n| n.0)),
            )
            .any(|b| u64::from(b) >= start && u64::from(b) < end);
        if owned || run.start == 0 {
            return Err(FsError::corrupt(format!(
                "blocks {run:?} of group {} belong to the group and cannot be freed",
                self.agno
            )));
        }
        Ok(self.insert(run.start, run.len))
    }

    /// Add a range to the runs, joining it to whatever it touches, and return
    /// how many blocks that added.
    fn insert(&mut self, start: u32, len: u32) -> u32 {
        let (mut from, mut to, mut already) = (start, start + len, 0);
        let touching: Vec<(u32, u32)> = self
            .runs
            .range(..=start + len)
            .rev()
            .take_while(|(&s, &l)| s + l >= start)
            .map(|(&s, &l)| (s, l))
            .collect();
        for (s, l) in touching {
            already += (s + l).min(start + len).saturating_sub(s.max(start));
            from = from.min(s);
            to = to.max(s + l);
            self.runs.remove(&s);
        }
        self.runs.insert(from, to - from);
        len - already
    }

    /// The runs in the order each tree keeps them.
    fn keys(&self) -> [Vec<Key>; 2] {
        let by_block: Vec<Key> = self.runs.iter().map(|(&s, &l)| (s, l)).collect();
        let by_size: BTreeSet<Key> = self.runs.iter().map(|(&s, &l)| (l, s)).collect();
        [by_block, by_size.into_iter().collect()]
    }

    /// Lay the trees out, growing or shrinking the pool of blocks until a few
    /// are left over.  Returns the layout, and the blocks no node has claimed.
    #[allow(clippy::type_complexity)]
    fn balance(
        &mut self,
        leaf_room: usize,
        node_room: usize,
    ) -> FsResult<([Vec<Key>; 2], Vec<Vec<Vec<Node>>>, Vec<u32>)> {
        // Old tree blocks that have been given back to free space.
        let mut gone = BTreeSet::new();
        loop {
            let keys = self.keys();
            let mut plan: Vec<_> = self
                .trees
                .iter()
                .zip(&keys)
                .map(|(tree, keys)| layout(tree, keys, leaf_room, node_room))
                .collect();
            let wanted: usize = plan.iter().flatten().map(Vec::len).sum();
            let kept: BTreeSet<u32> = plan
                .iter()
                .flatten()
                .flatten()
                .filter_map(|n| n.block)
                .filter(|b| !gone.contains(b))
                .collect();
            let released: Vec<u32> = self
                .trees
                .iter()
                .flat_map(|t| t.levels.iter().flatten().map(|n| n.0))
                .filter(|b| !kept.contains(b) && !gone.contains(b))
                .collect();
            let pool = kept.len() + released.len() + self.spare.len();

            if pool < wanted + SPARE_LOW {
                match self.take(1) {
                    Some(run) => self.spare.push(run.start),
                    None if pool >= wanted => {}
                    None => return Err(FsError::NoSpace),
                }
                if pool < wanted + SPARE_LOW && !self.runs.is_empty() {
                    continue;
                }
            } else if pool > wanted + SPARE_HIGH {
                let block = match self.spare.pop() {
                    Some(block) => block,
                    None => {
                        let block = *released
                            .last()
                            .ok_or_else(|| FsError::corrupt("a free space pool cannot drain"))?;
                        gone.insert(block);
                        block
                    }
                };
                self.insert(block, 1);
                continue;
            }

            // Every node needs a block: its own if it still has one.
            let mut spare = std::mem::take(&mut self.spare);
            spare.extend(released);
            for node in plan.iter_mut().flatten().flatten() {
                if node.block.is_none_or(|b| !kept.contains(&b)) {
                    if spare.is_empty() {
                        return Err(FsError::NoSpace);
                    }
                    node.block = Some(spare.remove(0));
                }
            }
            return Ok((keys, plan, spare));
        }
    }

    /// Write the trees, the free list and the group header.
    pub(super) fn commit(mut self, transaction: &mut Transaction<'_>, sb: &Sb) -> FsResult<()> {
        let header_len = if sb.has_crc() { 56 } else { 16 };
        let leaf_room = (sb.sb_blocksize as usize - header_len) / RECORD_LEN;
        let node_room = (sb.sb_blocksize as usize - header_len) / (RECORD_LEN + PTR_LEN);
        let (keys, plan, spare) = self.balance(leaf_room, node_room)?;

        for ((tree, keys), levels) in self.trees.iter().zip(&keys).zip(&plan) {
            let blocks = build_tree(sb, self.agno, tree, keys, levels, &self.images);
            let mut store = TransactionBlocks::new(transaction, sb, self.agno);
            for (block, bytes) in blocks {
                if self.images.get(&block) != Some(&bytes) {
                    store.put(block, bytes)?;
                }
            }
        }

        // The group header is read after the trees and the list are written,
        // and written last.
        let window = if spare == self.listed {
            None
        } else {
            let agf = read_agf(transaction, sb, self.agno)?;
            Some(write_free_list(transaction, sb, self.agno, &agf, &spare)?)
        };
        let mut agf = read_agf(transaction, sb, self.agno)?;
        let free: u64 = self.runs.values().map(|&l| u64::from(l)).sum();
        agf.set_free_blocks(
            u32::try_from(free)
                .map_err(|_| FsError::corrupt("a group has too many free blocks"))?,
        );
        agf.set_longest_free(self.runs.values().copied().max().unwrap_or(0));
        let root = |levels: &[Vec<Node>]| {
            (
                levels
                    .last()
                    .and_then(|l| l[0].block)
                    .unwrap_or(NULL_AGBLOCK),
                levels.len() as u32,
            )
        };
        let (block, height) = root(&plan[0]);
        agf.set_block_btree(block, height);
        let (block, height) = root(&plan[1]);
        agf.set_extent_btree(block, height);
        // The count excludes the two roots.
        agf.set_btree_blocks(plan.iter().flatten().map(Vec::len).sum::<usize>() as u32 - 2);
        if let Some((first, last, count)) = window {
            agf.set_free_list_window(first, last, count);
        }
        write_agf(transaction, sb, self.agno, &mut agf)
    }
}

fn read_tree(
    store: &mut TransactionBlocks<'_, '_, '_>,
    sb: &Sb,
    root: u32,
    by_block: bool,
    images: &mut BTreeMap<u32, Box<[u8]>>,
) -> FsResult<(Tree, Vec<FreeRun>)> {
    let mut records = Vec::new();
    let mut levels: Vec<Vec<(u32, Key)>> = Vec::new();
    let mut header = None;
    let mut row = vec![root];
    let mut height = None;
    while !row.is_empty() {
        let mut below = Vec::new();
        let mut here = Vec::with_capacity(row.len());
        for &block in &row {
            if block == 0 || block >= sb.sb_agblocks {
                return Err(FsError::corrupt(format!(
                    "a free space tree points at block {block}"
                )));
            }
            let bytes = store.get(block)?;
            let node = FreeSpaceNode::from_bytes(bytes.clone(), sb.has_crc(), by_block)?;
            if !node.verify_crc() {
                return Err(FsError::corrupt(format!(
                    "the free space btree node in block {block} fails its checksum"
                )));
            }
            let level = *height.get_or_insert(node.level());
            if node.level() != level || usize::from(level) >= MAX_LEVELS {
                return Err(FsError::corrupt(
                    "a free space tree has levels out of order",
                ));
            }
            if images.insert(block, bytes.clone()).is_some() {
                return Err(FsError::corrupt(format!(
                    "block {block} is in the free space trees twice"
                )));
            }
            header.get_or_insert(bytes);
            let first = if node.numrecs() == 0 {
                (0, 0)
            } else {
                node.key(0)?
            };
            here.push((block, if by_block { first } else { (first.1, first.0) }));
            if node.is_leaf() {
                records.extend(node.runs()?);
            } else {
                below.extend(node.children()?);
            }
        }
        levels.push(here);
        row = below;
        height = match height {
            Some(0) | None => height,
            Some(h) => Some(h - 1),
        };
    }
    levels.reverse();
    let header = header.ok_or_else(|| FsError::corrupt("a free space tree has no root"))?;
    let tree = Tree {
        by_block,
        levels,
        header,
    };
    Ok((tree, records))
}

/// The bytes of every block of a tree laid out as `levels`.
fn build_tree(
    sb: &Sb,
    agno: u32,
    tree: &Tree,
    keys: &[Key],
    levels: &[Vec<Node>],
    images: &BTreeMap<u32, Box<[u8]>>,
) -> Vec<(u32, Box<[u8]>)> {
    let blocksize = sb.sb_blocksize as usize;
    let crc = sb.has_crc();
    let header_len = if crc { 56 } else { 16 };
    let node_room = (blocksize - header_len) / (RECORD_LEN + PTR_LEN);
    // Both trees store a record as (start, length), whatever order they keep.
    let record = |k: Key| if tree.by_block { k } else { (k.1, k.0) };
    let block_of = |n: &Node| n.block.unwrap_or(NULL_AGBLOCK);
    let mut out = Vec::new();
    for (height, level) in levels.iter().enumerate() {
        let mut next = 0;
        for (i, node) in level.iter().enumerate() {
            let block = block_of(node);
            // Starting from the old bytes leaves an unchanged node unchanged.
            let mut b = images
                .get(&block)
                .map_or_else(|| vec![0u8; blocksize], |old| old.to_vec());
            // The magic number, and the file system's identity where there is
            // one, are this tree's.
            b[..4].copy_from_slice(&tree.header[..4]);
            if crc {
                b[16..header_len].copy_from_slice(&tree.header[16..header_len]);
                if let Some(old) = images.get(&block).filter(|o| o[..4] == tree.header[..4]) {
                    b[24..32].copy_from_slice(&old[24..32]);
                }
            }
            BigEndian::write_u16(&mut b[4..], height as u16);
            BigEndian::write_u16(&mut b[6..], node.len as u16);
            let left = if i == 0 {
                NULL_AGBLOCK
            } else {
                block_of(&level[i - 1])
            };
            let right = level.get(i + 1).map_or(NULL_AGBLOCK, block_of);
            BigEndian::write_u32(&mut b[8..], left);
            BigEndian::write_u32(&mut b[12..], right);
            for k in 0..node.len {
                let child = (height > 0).then(|| &levels[height - 1][next + k]);
                let key = record(child.map_or_else(|| keys[next + k], |c| c.first));
                let at = header_len + RECORD_LEN * k;
                BigEndian::write_u32(&mut b[at..], key.0);
                BigEndian::write_u32(&mut b[at + 4..], key.1);
                if let Some(child) = child {
                    let at = header_len + RECORD_LEN * node_room + PTR_LEN * k;
                    BigEndian::write_u32(&mut b[at..], block_of(child));
                }
            }
            next += node.len;
            if crc {
                let daddr = (u64::from(agno) * u64::from(sb.sb_agblocks) + u64::from(block))
                    * (blocksize as u64 / 512);
                BigEndian::write_u64(&mut b[16..], daddr);
                LittleEndian::write_u32(&mut b[52..], 0);
                let sum = Crc::<u32>::new(&CRC_32_ISCSI).checksum(&b);
                LittleEndian::write_u32(&mut b[52..], sum);
            }
            out.push((block, b.into_boxed_slice()));
        }
    }
    out
}

fn open_free_list(transaction: &mut Transaction<'_>, sb: &Sb, agno: u32) -> FsResult<(u64, Agfl)> {
    let at = sb.ag_header_offset(agno, Sb::AGFL_SECTOR);
    // One sector: a whole block could reach past the list into the first tree
    // block, and writing it back would undo changes made there.
    let bytes = transaction
        .read_bytes(at, usize::from(sb.sectsize()))
        .map_err(|_| FsError::corrupt("the group free list could not be read"))?;
    Ok((at, Agfl::from_bytes(bytes, sb.has_crc())?))
}

/// The live entries of the free list.  The window may wrap round the end of the
/// array.
fn read_free_list(
    transaction: &mut Transaction<'_>,
    sb: &Sb,
    agno: u32,
    agf: &Agf,
) -> FsResult<Vec<u32>> {
    let (_, list) = open_free_list(transaction, sb, agno)?;
    let size = list.capacity();
    let (first, count) = (agf.free_list_first(), agf.free_list_count());
    if count > size || (count > 0 && first >= size) {
        return Err(FsError::corrupt(format!(
            "group {agno} has an impossible free list window"
        )));
    }
    let mut seen = BTreeSet::new();
    (0..count)
        .map(|i| {
            let block = list.entry((first + i) % size);
            if block == 0 || block >= sb.sb_agblocks || !seen.insert(block) {
                return Err(FsError::corrupt(format!(
                    "the free list of group {agno} holds a bad block {block}"
                )));
            }
            Ok(block)
        })
        .collect()
}

/// Write the free list, and return the window the header should record.
fn write_free_list(
    transaction: &mut Transaction<'_>,
    sb: &Sb,
    agno: u32,
    agf: &Agf,
    blocks: &[u32],
) -> FsResult<(u32, u32, u32)> {
    let (at, mut list) = open_free_list(transaction, sb, agno)?;
    let size = list.capacity();
    let count = blocks.len() as u32;
    let mut first = agf.free_list_first() % size;
    if first + count > size {
        first = 0;
    }
    for (i, &block) in blocks.iter().enumerate() {
        list.set_entry(first + i as u32, block);
    }
    list.update_crc();
    transaction.write_bytes(at, list.as_bytes())?;
    let last = (first + count + size - 1) % size;
    Ok((first, last, count))
}

#[cfg(test)]
mod t {
    use super::{divide, Key};

    fn sizes(keys: &[Key], old: &[(u32, Key)]) -> Vec<(Option<u32>, usize)> {
        divide(keys, old, 8)
            .iter()
            .map(|n| (n.block, n.len))
            .collect()
    }

    #[test]
    fn records_stay_in_the_node_that_covered_them() {
        let keys: Vec<Key> = (0..12).map(|i| (i * 10, 1)).collect();
        let old = [(7, (0, 1)), (9, (60, 1))];
        assert_eq!(sizes(&keys, &old), [(Some(7), 6), (Some(9), 6)]);
    }

    #[test]
    fn a_node_is_split_or_joined_only_when_it_has_to_be() {
        let keys: Vec<Key> = (0..12).map(|i| (i, 1)).collect();
        assert_eq!(sizes(&keys, &[(7, (0, 1))]), [(Some(7), 6), (None, 6)]);
        let old = [(7, (0, 1)), (9, (2, 1))];
        assert_eq!(sizes(&keys[..8], &old), [(Some(7), 8)]);
        assert_eq!(sizes(&[], &old), [(Some(7), 0)]);
        assert_eq!(sizes(&keys, &[]), [(None, 6), (None, 6)]);
    }
}
