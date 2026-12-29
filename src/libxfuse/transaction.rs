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
//! Transactions: the only way the file system changes the image.
//!
//! # The rule
//!
//! Nothing above this module writes to the device.  A file system operation
//! that needs to change an inode, an extent list, or a file's data says so by
//! asking a [`Transaction`] to do it, and the change becomes real when the
//! transaction commits.  That is what keeps "several blocks change together"
//! from turning into "the first three blocks are on the image and the fourth
//! is not".
//!
//! # The shape of a change
//!
//! ```text
//! let mut tx = Transaction::begin(&mut volume);
//! tx.write_data(ino, offset, data)?;      // file data, via the block cache
//! tx.modify_inode(ino, |raw| { ... })?;   // inode, via the block cache
//! tx.commit()?;                           // now the image has both, together
//! ```
//!
//! # Commit strategies
//!
//! The interface hides *how* a commit becomes durable, because that is expected
//! to change:
//!
//! * [`CommitMode::ReadOnly`] is the default and refuses every change with
//!   `EROFS`.  A read-only mount never writes, whatever the operation asked
//!   for.
//! * [`CommitMode::Direct`] writes the changed blocks straight to the image.
//!   It is **not crash safe**: if the machine loses power in the middle, the
//!   image is left with some of the operation applied and the rest missing.  It
//!   exists so that the operations above this layer can be written and tested
//!   before the journal exists, and it is reachable only behind
//!   `--no-journal`.
//!
//! # Algorithm reference
//!
//! See `docs/xfs-algorithms.md` section 10 (Transactions) for the algorithm
//! map with DOCUMENTED/MEASURED/IMPLEMENTED/HYPOTHESIS labels.
//!
//! # Delayed allocation / deferred freeing
//!
//! When a block is freed, its metadata (the free space trees) is updated
//! immediately in the transaction.  But returning the block to the allocator's
//! free list before the freeing transaction commits would let a crash leave
//! the freed block both on-disk (in the freed transaction) and allocated
//! (in a new allocation) -- a classic overwrite-after-free.
//!
//! The `DeferredFreeList` tracks blocks freed in the current transaction.
//! When the transaction commits, the blocks are returned to the free space
//! trees in a follow-up transaction, ensuring the original transaction's
//! changes are durable first.

use std::sync::Arc;

use tracing::debug;

use super::{
    alloc::{allocator::free_in_group, free_space::FreeRun},
    block_cache::BlockCache,
    block_device::BlockDevice,
    error::{FsError, FsResult},
    log::{LogWriter, XFS_LI_BUF, XFS_LI_EFI, XFS_TRANSACTION, XLOG_COMMIT_TRANS},
    sb::Sb,
};

/// How a committed transaction reaches the image.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommitMode {
    /// Refuse all changes.  This is what a read-only mount uses.
    ReadOnly,
    /// Write the changed blocks straight to the image.  Experimental: this is
    /// not crash safe and must not be described as such.
    Direct,
    /// Write changes first to the log, then to the image.  This is crash safe:
    /// if the system crashes mid-commit, the log can be replayed to restore
    /// consistency.
    Journal,
}

impl CommitMode {
    /// Can this mode change the image at all?
    pub const fn is_writable(self) -> bool {
        matches!(self, CommitMode::Direct | CommitMode::Journal)
    }

    /// Is this mode crash-safe via the journal?
    pub const fn is_journal(self) -> bool {
        matches!(self, CommitMode::Journal)
    }

    /// Is this mode read-only?
    pub const fn is_read_only(self) -> bool {
        matches!(self, CommitMode::ReadOnly)
    }
}

/// A block that was freed during a transaction, to be returned to the
/// allocator only after the transaction commits.
#[derive(Debug, Clone, Copy)]
pub struct DeferredFree {
    /// The allocation group number
    pub agno:  u32,
    /// The starting block number within the allocation group
    pub agbno: u32,
    /// The number of contiguous blocks freed
    pub len:   u32,
}

/// What a transaction is allowed to touch.
///
/// The transaction borrows the device and the block cache for its lifetime, so
/// that a running operation is the only writer of the block cache.  That is a
/// deliberate simplification: the first version of the write path serialises
/// its transactions rather than interleaving them, and it is much easier to
/// prove correct.
pub struct Transaction<'a> {
    device:         &'a BlockDevice,
    log_device:     Option<&'a BlockDevice>,
    cache:          &'a mut BlockCache,
    sb:             &'a Sb,
    mode:           CommitMode,
    /// Whether the device in use is the real-time device.  Real-time blocks
    /// live on a separate image, so a transaction has to know which one it is
    /// writing to.
    realtime:       bool,
    /// Blocks freed during this transaction, deferred until after commit.
    /// This prevents use-after-free of freed blocks if the system crashes
    /// between the freeing transaction and the reallocation.
    deferred_frees: Vec<DeferredFree>,
    done:           bool,
}

impl<'a> Transaction<'a> {
    /// Begin a transaction.
    pub fn begin(
        device: &'a BlockDevice,
        log_device: Option<&'a BlockDevice>,
        cache: &'a mut BlockCache,
        sb: &'a Sb,
        mode: CommitMode,
    ) -> Self {
        Self {
            device,
            log_device,
            cache,
            sb,
            mode,
            realtime: false,
            deferred_frees: Vec::new(),
            done: false,
        }
    }

    /// A transaction that writes to the real-time device rather than to the
    /// data device.  The block size and the rest of the geometry are the same;
    /// only the image differs, and that difference is in the device handle.
    pub fn begin_realtime(
        device: &'a BlockDevice,
        cache: &'a mut BlockCache,
        sb: &'a Sb,
        mode: CommitMode,
    ) -> Self {
        let mut tx = Self::begin(device, None, cache, sb, mode);
        tx.realtime = true;
        tx
    }

    /// The commit mode this transaction was created with.
    /// Used by the operations that are a later phase, or by the tests below.
    #[allow(dead_code)]
    pub const fn mode(&self) -> CommitMode {
        self.mode
    }

    /// The superblock, so that callers do not have to carry a second reference
    /// to it around.
    /// Used by the operations that are a later phase, or by the tests below.
    #[allow(dead_code)]
    pub const fn sb(&self) -> &Sb {
        self.sb
    }

    /// The size, in bytes, of one file system block.
    pub const fn blocksize(&self) -> u64 {
        self.sb.sb_blocksize as u64
    }

    /// The byte offset within the image at which file system block `block`
    /// starts, taking the real-time device into account.
    /// Used by the operations that are a later phase, or by the tests below.
    #[allow(dead_code)]
    pub fn block_offset(&self, block: u64) -> u64 {
        if self.realtime {
            self.sb.fsb_to_offset_rt(block)
        } else {
            self.sb.fsb_to_offset(block)
        }
    }

    fn refuse(&self, what: &str) -> FsResult<()> {
        if self.mode.is_writable() {
            Ok(())
        } else {
            Err(FsError::read_only(format!(
                "{what} was attempted on a read-only file system"
            )))
        }
    }

    /// Read a file system block's contents, going through the cache.
    /// Used by the operations that are a later phase, or by the tests below.
    #[allow(dead_code)]
    pub fn read_block(&mut self, block: u64) -> FsResult<Vec<u8>> {
        let offset = self.block_offset(block);
        Ok(self.cache.read_block(self.device, offset)?.to_vec())
    }

    /// Get a file system block for modification, together with the byte offset
    /// it lives at, which callers need in order to write into the middle of it.
    /// Used by the operations that are a later phase, or by the tests below.
    #[allow(dead_code)]
    pub fn modify_block(&mut self, block: u64) -> FsResult<(u64, &mut [u8])> {
        self.refuse("modifying a block")?;
        let offset = self.block_offset(block);
        let data = self.cache.modify_block(self.device, offset)?;
        Ok((offset, data))
    }

    /// Get the block that contains byte `offset` in the image, for
    /// modification, together with that byte's offset within the block.
    /// Used by the operations that are a later phase, or by the tests below.
    #[allow(dead_code)]
    pub fn modify_block_at(&mut self, offset: u64) -> FsResult<(u64, u64, &mut [u8])> {
        let bs = self.blocksize();
        let start = offset - (offset % bs);
        let within = offset - start;
        let data = self.cache.modify_block(self.device, start)?;
        Ok((start, within, data))
    }

    /// Overwrite a run of bytes in the image.
    ///
    /// `offset` need not be block aligned.  Whole blocks are replaced, and the
    /// blocks at the two ends are read, patched, and written back, so the
    /// bytes outside the range are preserved.  This is the primitive behind
    /// overwriting part of a file.
    pub fn write_bytes(&mut self, offset: u64, data: &[u8]) -> FsResult<()> {
        self.refuse("writing data")?;
        let bs = self.blocksize();
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or_else(|| FsError::invalid(libc::EFBIG, "write runs off the end of the image"))?;
        if end > self.device.size() {
            return Err(FsError::invalid(
                libc::EFBIG,
                format!(
                    "write at {offset} length {} runs past the end of the image",
                    data.len()
                ),
            ));
        }
        if data.is_empty() {
            return Ok(());
        }

        // A write that is not block aligned needs read-modify-write at both
        // ends.  The middle, if any, can go in whole.
        let mut written = 0u64;
        if !offset.is_multiple_of(bs) {
            let first_len = std::cmp::min(bs - (offset % bs), data.len() as u64);
            self.cache
                .write_within_block(self.device, offset, &data[..first_len as usize])?;
            written = first_len;
        }
        while written + bs <= data.len() as u64 {
            let start = offset + written;
            self.cache.write_within_block(
                self.device,
                start,
                &data[written as usize..(written + bs) as usize],
            )?;
            written += bs;
        }
        if (written as usize) < data.len() {
            self.cache.write_within_block(
                self.device,
                offset + written,
                &data[written as usize..],
            )?;
        }
        Ok(())
    }

    /// Overwrite a run of blocks belonging to a file's data, given in image
    /// offsets.  [`write_bytes`](Self::write_bytes) is the general form; this
    /// one says out loud that the bytes belong to file data, and refuses to
    /// write to the real-time device until that device is supported for
    /// writing.
    pub fn write_data(&mut self, offset: u64, data: &[u8]) -> FsResult<()> {
        if self.realtime {
            return Err(FsError::unsupported(
                "writing file data to a real-time device",
            ));
        }
        self.write_bytes(offset, data)
    }

    /// Read a run of bytes out of the image, going through the block cache.
    ///
    /// A read has to go through the cache, not straight to the device, because
    /// the transaction may already have changed part of the block the bytes are
    /// in.  Reading past the change would make a transaction believe it had
    /// restored a field it meant to keep.
    pub fn read_bytes(&mut self, offset: u64, len: usize) -> FsResult<Vec<u8>> {
        let bs = self.blocksize();
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            let at = offset + out.len() as u64;
            let start = at - (at % bs);
            let within = usize::try_from(at - start).expect("offset within a block");
            let block = self.cache.read_block(self.device, start)?;
            let n = std::cmp::min(bs as usize - within, len - out.len());
            out.extend_from_slice(&block[within..within + n]);
        }
        Ok(out)
    }

    /// Write the changes out.
    pub fn commit(mut self) -> FsResult<()> {
        self.done = true;
        if !self.mode.is_writable() {
            if self.cache.dirty_count() > 0 {
                return Err(FsError::read_only(
                    "a transaction accumulated changes on a read-only file system",
                ));
            }
            return Ok(());
        }
        if self.mode.is_journal() {
            self.commit_journal()?;
        } else {
            self.cache.commit(self.device, self.sb)?;
        }
        self.apply_deferred_frees()
    }

    /// Journal-aware commit.
    ///
    /// This implements the write-ahead logging protocol:
    /// 1. Write dirty blocks to the log (via LogWriter)
    /// 2. Write a COMMIT record to the log
    /// 3. Flush the log to ensure durability
    /// 4. Write dirty blocks to their final locations on the data device
    /// 5. Mark the log space as reusable
    ///
    /// If the system crashes between steps 2 and 4, the log can be replayed
    /// to restore consistency. If it crashes before step 2, the transaction
    /// is discarded (rolled back) during recovery.
    fn commit_journal(&mut self) -> FsResult<()> {
        // Use the external log device if one was configured; otherwise
        // fall back to the main device (internal log).
        let log_dev: &BlockDevice = self.log_device.unwrap_or(self.device);
        let mut writer = LogWriter::new(log_dev, self.sb);
        let tid = writer.begin_transaction();

        // Write each dirty block to the log as a Buf item
        for offset in self.cache.dirty_blocks() {
            let block = self.cache.read_block(self.device, offset)?;
            let data_len = block.len() as u32;
            // Encode the buffer item payload:
            // - 2 bytes: item type code (XFS_LI_BUF)
            // - 8 bytes: target block number (fsbno, big-endian)
            // - 4 bytes: length in bytes (big-endian)
            // - remaining: the block data
            let mut payload = Vec::new();
            let fsbno = offset / u64::from(self.sb.sb_blocksize);
            payload.extend_from_slice(&XFS_LI_BUF.to_be_bytes());
            payload.extend_from_slice(&fsbno.to_be_bytes());
            payload.extend_from_slice(&data_len.to_be_bytes());
            payload.extend_from_slice(block);
            writer.append_op(tid, XFS_TRANSACTION, 0, &payload);
        }

        // Write EFI (extent-freeing intent) items for deferred frees.
        // These log the intent to free blocks so recovery can replay
        // them if the system crashes before the frees are applied.
        for free in &self.deferred_frees {
            let mut payload = Vec::new();
            // Encoding: type code (2B) + agno (4B) + agbno (4B) + len (4B)
            payload.extend_from_slice(&XFS_LI_EFI.to_be_bytes());
            payload.extend_from_slice(&free.agno.to_be_bytes());
            payload.extend_from_slice(&free.agbno.to_be_bytes());
            payload.extend_from_slice(&free.len.to_be_bytes());
            writer.append_op(tid, XFS_TRANSACTION, 0, &payload);
        }

        // Write the COMMIT record to the log
        let commit_payload: Vec<u8> = Vec::new();
        writer.append_op(tid, XFS_TRANSACTION, XLOG_COMMIT_TRANS, &commit_payload);

        // Flush the log record
        let lsn = writer.flush(tid)?;

        // Now write the dirty blocks to their final locations
        self.cache.commit(self.device, self.sb)?;

        // After data is on the device, reclaim log space by
        // advancing the log tail to this transaction's commit point
        writer.reclaim_log(&lsn)?;

        Ok(())
    }

    /// Record a free that should happen after this transaction commits.
    ///
    /// The block range is not returned to the allocator until the transaction
    /// is committed, preventing use-after-free of freed blocks if the system
    /// crashes before the commit is durable.
    pub fn defer_free(&mut self, agno: u32, agbno: u32, len: u32) {
        self.deferred_frees.push(DeferredFree { agno, agbno, len });
    }

    /// Blocks that are pending return to the allocator after the
    /// transaction commits.  In journal mode, the EFI items were already
    /// written to the log during `commit_journal`, so the intent is
    /// durable; here we apply the frees to the free space trees.
    /// In direct mode, the frees are applied directly (the transaction
    /// has already committed).
    fn apply_deferred_frees(&mut self) -> FsResult<()> {
        let frees: Vec<_> = self.deferred_frees.clone();
        for free in &frees {
            free_in_group(
                self,
                self.sb,
                free.agno,
                FreeRun {
                    start: free.agbno,
                    len:   free.len,
                },
            )?;
        }
        // Commit the free space tree changes to the data device
        if !frees.is_empty() {
            self.cache.commit(self.device, self.sb)?;
            self.deferred_frees.clear();
        }
        Ok(())
    }

    /// Throw the changes away.
    pub fn abort(mut self) {
        self.done = true;
        self.cache.abort();
        // Deferred frees are discarded: the transaction did not commit,
        // so no blocks need to be returned to the allocator.
        self.deferred_frees.clear();
    }

    /// Has this transaction been committed or aborted?  A transaction that has
    /// not been finished must not be allowed to commit later by accident.
    /// Used by the operations that are a later phase, or by the tests below.
    #[allow(dead_code)]
    pub const fn is_done(&self) -> bool {
        self.done
    }
}

impl Drop for Transaction<'_> {
    /// A transaction that is dropped without being committed or aborted is a
    /// bug in the caller, and the only safe thing to do is to discard its
    /// changes.
    fn drop(&mut self) {
        if !self.done {
            debug!("dropping an unfinished transaction; discarding its changes");
            self.cache.abort();
        }
    }
}

/// Owns everything a transaction needs, and is shared by the operations that
/// run them.
///
/// A `Volume` keeps one of these.  The device is shared rather than borrowed so
/// that the read path, which has been running since long before the write path
/// existed, and the write path look at the same image.
#[derive(Debug)]
pub struct TransactionContext {
    device:     Arc<BlockDevice>,
    log_device: Option<Arc<BlockDevice>>,
    cache:      BlockCache,
    sb:         Sb,
    mode:       CommitMode,
}

impl TransactionContext {
    /// Build a context for one image.
    pub fn new(
        device: Arc<BlockDevice>,
        log_device: Option<Arc<BlockDevice>>,
        sb: &Sb,
        mode: CommitMode,
    ) -> Self {
        let limit = default_cache_limit(sb.sb_blocksize);
        Self {
            device,
            log_device,
            cache: BlockCache::new(sb.sb_blocksize as usize, limit),
            sb: *sb,
            mode,
        }
    }

    /// The commit mode that new transactions inherit.
    /// Used by the operations that are a later phase, or by the tests below.
    #[allow(dead_code)]
    pub const fn mode(&self) -> CommitMode {
        self.mode
    }

    /// Start a transaction.
    pub fn begin(&mut self) -> Transaction<'_> {
        Transaction::begin(
            &self.device,
            self.log_device.as_deref(),
            &mut self.cache,
            &self.sb,
            self.mode,
        )
    }

    /// The block cache, for tests and for the invalidation that a commit needs.
    /// Used by the operations that are a later phase, or by the tests below.
    #[allow(dead_code)]
    pub const fn cache(&self) -> &BlockCache {
        &self.cache
    }

    /// The image this context writes to, for the operations that need to push
    /// data out to the underlying storage.
    pub fn device(&self) -> &BlockDevice {
        &self.device
    }

    /// The external log device, if one was configured.
    #[allow(dead_code)]
    pub fn log_device(&self) -> Option<&BlockDevice> {
        self.log_device.as_deref()
    }
}

/// How many blocks a transaction may hold at once, chosen so that a
/// multi-block operation fits comfortably without letting a huge file exhaust
/// memory.  64 MiB of file system blocks.
fn default_cache_limit(blocksize: u32) -> usize {
    const BUDGET: usize = 64 << 20;
    (BUDGET / blocksize as usize).max(8)
}

#[cfg(test)]
mod t {
    use super::*;
    use crate::libxfuse::block_device::Access;

    /// A stand-in superblock for a 512-byte-block file system with two
    /// allocation groups of 1024 blocks each.
    fn sb() -> Sb {
        let mut sb: Sb = unsafe { std::mem::zeroed() };
        // Only the geometry that the transaction actually uses is filled in
        // here; the rest of the superblock is irrelevant to block addressing.
        sb.sb_blocksize = 512;
        sb.sb_blocklog = 9;
        sb.sb_agblocks = 1024;
        sb.sb_agblklog = 10;
        sb
    }

    struct Harness {
        _f:    tempfile::NamedTempFile,
        dev:   BlockDevice,
        cache: BlockCache,
        sb:    Sb,
    }

    fn harness(writable: bool) -> Harness {
        let f = tempfile::NamedTempFile::new().unwrap();
        f.as_file().set_len(512 * 4096).unwrap();
        let access = if writable {
            Access::ReadWrite
        } else {
            Access::ReadOnly
        };
        Harness {
            dev:   BlockDevice::open(f.path(), access).unwrap(),
            cache: BlockCache::new(512, 64),
            sb:    sb(),
            _f:    f,
        }
    }

    /// A write that covers whole blocks must land in the image.
    #[test]
    fn whole_block_write() {
        let mut h = harness(true);
        let mut tx = Transaction::begin(&h.dev, None, &mut h.cache, &h.sb, CommitMode::Direct);
        tx.write_bytes(0, &vec![0xa5u8; 1024]).unwrap();
        tx.commit().unwrap();

        let mut buf = vec![0u8; 1024];
        h.dev.read_at(&mut buf, 0).unwrap();
        assert!(buf.iter().all(|b| *b == 0xa5));
    }

    /// A write that covers parts of blocks must keep the untouched bytes.
    #[test]
    fn partial_block_write() {
        let mut h = harness(true);
        let mut original = vec![0u8; 1024];
        original.fill(0x5a);
        h.dev.write_at(&original, 0).unwrap();
        h.dev.flush().unwrap();

        let mut tx = Transaction::begin(&h.dev, None, &mut h.cache, &h.sb, CommitMode::Direct);
        tx.write_bytes(500, b"hello world").unwrap();
        tx.commit().unwrap();

        let mut buf = vec![0u8; 1024];
        h.dev.read_at(&mut buf, 0).unwrap();
        assert!(buf[..500].iter().all(|b| *b == 0x5a));
        assert_eq!(&buf[500..511], b"hello world");
        assert!(buf[511..].iter().all(|b| *b == 0x5a));
    }

    /// The same bytes written twice through one transaction must be seen twice,
    /// because the cache holds the first version.
    #[test]
    fn repeated_writes_are_serialized() {
        let mut h = harness(true);
        let mut tx = Transaction::begin(&h.dev, None, &mut h.cache, &h.sb, CommitMode::Direct);
        tx.write_bytes(0, b"aaaa").unwrap();
        tx.write_bytes(0, b"bbbb").unwrap();
        tx.commit().unwrap();

        let mut buf = vec![0u8; 512];
        h.dev.read_at(&mut buf, 0).unwrap();
        assert_eq!(&buf[..4], b"bbbb");
    }

    /// A read-only transaction must refuse every change.
    #[test]
    fn read_only_refuses() {
        let mut h = harness(false);
        let mut tx = Transaction::begin(&h.dev, None, &mut h.cache, &h.sb, CommitMode::ReadOnly);
        let err = tx.write_bytes(0, b"nope").unwrap_err();
        assert_eq!(err.errno(), libc::EROFS);
        assert!(tx.read_block(0).is_ok());
        tx.abort();
    }

    /// An aborted transaction must leave the image untouched.
    #[test]
    fn abort_leaves_image_alone() {
        let mut h = harness(true);
        let mut original = vec![0u8; 512];
        original.fill(0x11);
        h.dev.write_at(&original, 0).unwrap();
        h.dev.flush().unwrap();

        let mut tx = Transaction::begin(&h.dev, None, &mut h.cache, &h.sb, CommitMode::Direct);
        tx.write_bytes(0, b"junkjunk").unwrap();
        tx.abort();

        let mut buf = vec![0u8; 512];
        h.dev.read_at(&mut buf, 0).unwrap();
        assert!(buf.iter().all(|b| *b == 0x11));
    }

    /// Aborting a journal-mode transaction must not write anything to the log
    /// or the data device.
    #[test]
    fn journal_abort_leaves_image_alone() {
        let mut h = harness(true);
        let mut original = vec![0u8; 512];
        original.fill(0x11);
        h.dev.write_at(&original, 0).unwrap();
        h.dev.flush().unwrap();

        let mut tx = Transaction::begin(&h.dev, None, &mut h.cache, &h.sb, CommitMode::Journal);
        tx.write_bytes(0, b"junkjunk").unwrap();
        tx.abort();

        let mut buf = vec![0u8; 512];
        h.dev.read_at(&mut buf, 0).unwrap();
        assert!(buf.iter().all(|b| *b == 0x11));
    }

    /// Dropping a transaction without committing must also leave the image
    /// alone, because the caller may have lost track of it.
    #[test]
    fn drop_discards() {
        let mut h = harness(true);
        let mut original = vec![0u8; 512];
        original.fill(0x22);
        h.dev.write_at(&original, 0).unwrap();
        h.dev.flush().unwrap();

        {
            let mut tx = Transaction::begin(&h.dev, None, &mut h.cache, &h.sb, CommitMode::Direct);
            tx.write_bytes(0, b"junkjunk").unwrap();
        }
        let mut buf = vec![0u8; 512];
        h.dev.read_at(&mut buf, 0).unwrap();
        assert!(buf.iter().all(|b| *b == 0x22));
        assert_eq!(h.cache.dirty_count(), 0);
    }

    /// The image's block numbering must be translated the same way the read
    /// path translates it.
    #[test]
    fn block_addressing_matches_read_path() {
        let mut h = harness(true);
        let mut tx = Transaction::begin(&h.dev, None, &mut h.cache, &h.sb, CommitMode::Direct);
        // Block 1024 is the first block of allocation group 1.
        assert_eq!(tx.block_offset(1024), h.sb.fsb_to_offset(1024));
        assert_eq!(tx.block_offset(0), 0);
        tx.write_bytes(tx.block_offset(1024), b"ag1").unwrap();
        tx.commit().unwrap();

        let mut buf = vec![0u8; 512];
        h.dev.read_at(&mut buf, h.sb.fsb_to_offset(1024)).unwrap();
        assert_eq!(&buf[..3], b"ag1");
    }

    /// Writing past the end of the image must be refused.
    #[test]
    fn write_past_end_refused() {
        let mut h = harness(true);
        let mut tx = Transaction::begin(&h.dev, None, &mut h.cache, &h.sb, CommitMode::Direct);
        let err = tx.write_bytes(h.dev.size(), b"x").unwrap_err();
        assert_eq!(err.errno(), libc::EFBIG);
    }

    /// The real-time device cannot be written to yet, and saying so is better
    /// than writing to the wrong image.
    #[test]
    fn realtime_writes_refused() {
        let mut h = harness(true);
        let mut tx = Transaction::begin_realtime(&h.dev, &mut h.cache, &h.sb, CommitMode::Direct);
        let err = tx.write_data(0, b"x").unwrap_err();
        assert_eq!(err.errno(), libc::ENOSYS);
    }

    /// Journal mode is writable but not yet crash-safe.
    #[test]
    fn journal_mode_is_writable() {
        assert!(CommitMode::Journal.is_writable());
        assert!(CommitMode::Journal.is_journal());
        assert!(!CommitMode::Journal.is_read_only());
    }

    /// Read-only mode refuses changes and is not a journal.
    #[test]
    fn readonly_mode_is_not_writable() {
        assert!(!CommitMode::ReadOnly.is_writable());
        assert!(!CommitMode::ReadOnly.is_journal());
    }

    /// A write-through-journal transaction writes to the device today.
    /// When the log writer lands, the journal commit path will change, but
    /// the transaction's API stays the same.
    #[test]
    fn journal_commit_writes_to_device() {
        let mut h = harness(true);
        // Give the fixture superblock a log region so the journal has somewhere
        // to write; otherwise there is no log and the commit is refused.
        h.sb.sb_logblocks = 4;
        let mut tx = Transaction::begin(&h.dev, None, &mut h.cache, &h.sb, CommitMode::Journal);
        tx.write_bytes(0, b"journal").unwrap();
        tx.commit().unwrap();

        let mut buf = vec![0u8; 512];
        h.dev.read_at(&mut buf, 0).unwrap();
        assert_eq!(&buf[..7], b"journal");
    }

    /// Deferred frees are cleared on abort but not applied.
    #[test]
    fn deferred_frees_cleared_on_abort() {
        let mut h = harness(true);
        let mut tx = Transaction::begin(&h.dev, None, &mut h.cache, &h.sb, CommitMode::Direct);
        tx.defer_free(0, 100, 4);
        tx.abort();
        // After abort, the deferred frees are discarded (no panics)
    }

    /// A committed transaction's deferred frees are ready to apply.
    #[test]
    fn deferred_frees_present_before_commit() {
        let mut h = harness(true);
        let mut tx = Transaction::begin(&h.dev, None, &mut h.cache, &h.sb, CommitMode::Direct);
        tx.defer_free(0, 200, 8);
        // The deferred free is tracked internally
        assert_eq!(tx.deferred_frees.len(), 1);
        // Abort so we don't try to apply on a fixture with no real AGF
        tx.abort();
    }
    /// An aborted transaction in journal mode must not write anything to
    /// the log region: the WAL protocol requires that a crash at any
    /// point before the COMMIT record cannot produce a replayable record.
    #[test]
    fn journal_abort_writes_no_log_records() {
        let mut h = harness(true);

        // Record the log region state before the aborted transaction
        let log_start = h.sb.log_start_bytes();
        let log_size = h.sb.log_blocks_len() * u64::from(h.sb.sb_blocksize);
        let mut before_log = vec![0u8; log_size as usize];
        h.dev.read_at(&mut before_log, log_start).unwrap();

        // Start a journal transaction, write data, but abort
        let mut tx = Transaction::begin(&h.dev, None, &mut h.cache, &h.sb, CommitMode::Journal);
        tx.write_bytes(0, b"should not persist").unwrap();
        tx.abort();

        // The log region must be unchanged -- no log records were written
        let mut after_log = vec![0u8; log_size as usize];
        h.dev.read_at(&mut after_log, log_start).unwrap();
        assert_eq!(
            &before_log[..],
            &after_log[..],
            "aborted journal transaction wrote records to the log"
        );

        // The data region must also be unchanged
        let mut data = vec![0u8; 512];
        h.dev.read_at(&mut data, 0).unwrap();
        assert!(
            data.iter().all(|b| *b == 0),
            "aborted transaction modified data"
        );
    }
}
